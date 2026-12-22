//! Relay side of the `OnDemand` doorbell (`docs/design/ondemand.md`).
//!
//! While we hold a sleeper's dormant meta connection the subnet tree
//! has a `HeldFor` entry for each of its subnets, which the mesh sees
//! as our subnet at a worse weight. Directed unicast for them is held
//! and rings `WAKE`.

#![forbid(unsafe_code)]

use std::collections::{HashMap, VecDeque};
use std::io;
use std::mem;
use std::os::fd::AsFd;
use std::str;
use std::time::{Duration, Instant};

use socket2::SockRef;
#[cfg(not(target_os = "openbsd"))]
use socket2::TcpKeepalive;
use tinc_proto::{Request, Subnet};

use super::net::directed;
use super::ondemand::{LOG_TARGET, describe};
use super::{ConnId, Daemon, TimerWhat, parse_subnets_from_config};
use crate::conn::Doorbell;
use crate::dispatch::{ConnOptions, DispatchError};
use crate::event::TimerHandle;
use crate::graph::NodeId;
use crate::keys;
use crate::packet::{ETH_P_IPV6, ethertype};
use crate::route_decide::{
    ICMP_DEST_UNREACH, ICMP_NET_UNREACH, ICMP6_DST_UNREACH, ICMP6_DST_UNREACH_NOROUTE, RouteResult,
};
use crate::subnet_tree::{is_multicast_subnet, stand_in};

/// Sleepers one relay holds. Each costs a socket, SPTPS state and a
/// bounded hold queue. Past it `DORMANT` is refused.
const MAX_SLEEPERS: usize = 100;

/// Per-sleeper hold bounds. Beyond them packets get ICMP unreachable.
const HOLD_PACKETS: usize = 64;
const HOLD_BYTES: usize = 128 * 1024;

/// `WAKE` is sent again this often while packets wait. A TCP ACK does
/// not show that the sleeper read it: a phone can suspend again first.
const WAKE_REPEAT: Duration = Duration::from_secs(3);

/// A sleeper that has not answered this long after the first `WAKE` is
/// gone: its entry attracts traffic that a live relay could deliver.
const WAKE_CUTOFF: Duration = Duration::from_secs(10);

/// How long a packet waits for its sleeper. Longer than [`WAKE_CUTOFF`]
/// so a packet held for a dead doorbell is still there to be re-routed
/// to the relay that holds the live one.
const RELAY_HOLD: Duration = Duration::from_secs(15);
const _: () = assert!(RELAY_HOLD.as_secs() > WAKE_CUTOFF.as_secs());

/// Bounds of the keepalive interval a sleeper may ask for, in seconds.
/// The floor keeps one sleeper from making us probe every second.
const KEEPALIVE_MIN: u32 = 60;
const KEEPALIVE_MAX: u32 = 3600;
/// Interval for a `DORMANT` that names none.
const KEEPALIVE_DEFAULT: u32 = 540;

/// `DORMANT` answer codes.
const DORMANT_HELD: u32 = 0;
const DORMANT_REFUSED: u32 = 1;

/// Let the kernel probe an idle held connection, so a sleeper whose
/// path died without a FIN does not keep its entry forever. Fails where
/// there is no TCP socket (`Proxy = exec`) or no per-socket keepalive.
#[cfg(not(target_os = "openbsd"))]
fn set_keepalive(fd: impl AsFd, interval: u32) -> io::Result<()> {
    // After the idle interval: 5 probes 15 s apart, then a reset.
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(u64::from(interval)))
        .with_interval(Duration::from_secs(15))
        .with_retries(5);
    SockRef::from(&fd).set_tcp_keepalive(&keepalive)
}

/// OpenBSD has no per-socket keepalive times.
#[cfg(target_os = "openbsd")]
fn set_keepalive(_fd: impl AsFd, _interval: u32) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The optional interval argument of `DORMANT`, clamped.
fn parse_interval(body: &[u8]) -> Result<u32, DispatchError> {
    let arg = body
        .split(u8::is_ascii_whitespace)
        .filter(|t| !t.is_empty())
        .nth(1);
    let Some(arg) = arg else {
        return Ok(KEEPALIVE_DEFAULT);
    };
    str::from_utf8(arg)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .map(|secs| secs.clamp(KEEPALIVE_MIN, KEEPALIVE_MAX))
        .ok_or(DispatchError::UnknownRequest)
}

/// What `route()` says for an unreachable owner.
fn unreachable(data: &[u8]) -> RouteResult<NodeId> {
    if ethertype(data) == Some(ETH_P_IPV6) {
        RouteResult::Unreachable {
            icmp_type: ICMP6_DST_UNREACH,
            icmp_code: ICMP6_DST_UNREACH_NOROUTE,
        }
    } else {
        RouteResult::Unreachable {
            icmp_type: ICMP_DEST_UNREACH,
            icmp_code: ICMP_NET_UNREACH,
        }
    }
}

struct Sleeper {
    conn: ConnId,
    /// Subnets our own `hosts/` file gives it. They stay when gossip
    /// withdraws the sleeper's subnets, as a purge elsewhere does.
    granted: Vec<Subnet>,
    /// First and latest `WAKE` since the sleeper last answered.
    rung: Option<(Instant, Instant)>,
}

struct Held {
    deadline: Instant,
    from: Option<NodeId>,
    frame: Box<[u8]>,
}

/// What [`Doorbells::insert`] did.
#[derive(Debug, PartialEq, Eq)]
enum Parked {
    New,
    /// The sleeper asked again on the connection we hold.
    Same,
    /// `rung`: the new connection has to be rung at once.
    Moved {
        old: ConnId,
        rung: bool,
    },
}

/// The sleepers whose doorbell we hold and the packets waiting for them.
#[derive(Default)]
pub(crate) struct Doorbells {
    sleepers: HashMap<String, Sleeper>,
    /// Outlives the doorbell: after `AWAKE` the packets wait for the
    /// sleeper's route and key, after a cutoff for another relay.
    held: HashMap<String, VecDeque<Held>>,
    /// Earliest packet deadline or cutoff, while there is one.
    timer: Option<TimerHandle>,
}

impl Doorbells {
    pub(crate) fn has_held(&self) -> bool {
        !self.held.is_empty()
    }

    /// The cap counts sleepers, so one that moves to a new connection
    /// always has room.
    fn admits(&self, name: &str) -> bool {
        self.sleepers.contains_key(name) || self.sleepers.len() < MAX_SLEEPERS
    }

    /// Record that `conn` is now `name`'s doorbell. A replacement
    /// inherits the time since the first `WAKE`: a sleeper must not buy
    /// itself another cutoff by reconnecting.
    fn insert(&mut self, name: &str, conn: ConnId, now: Instant) -> Parked {
        let Some(s) = self.sleepers.get_mut(name) else {
            let sleeper = Sleeper {
                conn,
                granted: Vec::new(),
                rung: None,
            };
            self.sleepers.insert(name.to_owned(), sleeper);
            return Parked::New;
        };
        if s.conn == conn {
            return Parked::Same;
        }
        let old = mem::replace(&mut s.conn, conn);
        if let Some((_, latest)) = s.rung.as_mut() {
            *latest = now;
        }
        Parked::Moved {
            old,
            rung: s.rung.is_some(),
        }
    }

    /// A packet for `name` arrived. Returns the connection to send
    /// `WAKE` on, unless one went out less than [`WAKE_REPEAT`] ago.
    fn ring(&mut self, name: &str, now: Instant) -> Option<ConnId> {
        let s = self.sleepers.get_mut(name)?;
        match s.rung.as_mut() {
            None => s.rung = Some((now, now)),
            Some((_, latest)) if now.saturating_duration_since(*latest) >= WAKE_REPEAT => {
                *latest = now;
            }
            Some(_) => return None,
        }
        Some(s.conn)
    }

    /// Sleepers whose first `WAKE` is a cutoff old.
    fn overdue(&self, now: Instant) -> Vec<ConnId> {
        self.sleepers
            .values()
            .filter(|s| {
                s.rung
                    .is_some_and(|(first, _)| now.saturating_duration_since(first) >= WAKE_CUTOFF)
            })
            .map(|s| s.conn)
            .collect()
    }

    /// When [`Daemon::doorbell_tick`] has to run next.
    fn next_deadline(&self) -> Option<Instant> {
        let cutoffs = self
            .sleepers
            .values()
            .filter_map(|s| s.rung.map(|(first, _)| first + WAKE_CUTOFF));
        let repeats = self.held.keys().filter_map(|name| {
            let (_, latest) = self.sleepers.get(name)?.rung?;
            Some(latest + WAKE_REPEAT)
        });
        let packets = self
            .held
            .values()
            .filter_map(|q| q.front().map(|h| h.deadline));
        cutoffs.chain(repeats).chain(packets).min()
    }

    /// Queue a packet for `name`. False if its queue is full.
    fn hold(&mut self, name: &str, frame: &[u8], from: Option<NodeId>, now: Instant) -> bool {
        let queue = self.held.entry(name.to_owned()).or_default();
        let bytes: usize = queue.iter().map(|h| h.frame.len()).sum();
        if queue.len() >= HOLD_PACKETS || bytes + frame.len() > HOLD_BYTES {
            return false;
        }
        queue.push_back(Held {
            deadline: now + RELAY_HOLD,
            from,
            frame: frame.into(),
        });
        true
    }
}

impl Daemon {
    /// `DORMANT [INTERVAL]`: a peer asks us to hold this connection as
    /// its doorbell. Every one is answered, whatever state the
    /// connection is in, because the sleeper counts the answers.
    pub(super) fn on_dormant(&mut self, id: ConnId, body: &[u8]) -> Result<bool, DispatchError> {
        let interval = parse_interval(body)?;
        let name = self.conn(id).name.clone();
        let why = if !self.myself_options.contains(ConnOptions::DOORBELL) {
            Some("this node holds no doorbells".to_owned())
        } else if !self.doorbells.admits(&name) {
            Some(format!("{} held", self.doorbells.sleepers.len()))
        } else {
            set_keepalive(self.conn(id).owned_fd(), interval)
                .err()
                .map(|e| format!("no TCP keepalive: {e}"))
        };
        if let Some(why) = why {
            log::info!(target: LOG_TARGET, "Refusing to hold a doorbell for {name} ({why})");
            return Ok(self.doorbell_refuse(id, &name));
        }
        Ok(self.doorbell_hold(id, &name, interval))
    }

    fn doorbell_refuse(&mut self, id: ConnId, name: &str) -> bool {
        let conn = self.conn_mut(id);
        let was_held = conn.doorbell == Doorbell::Held;
        // An active connection stays what it is. One that asked before
        // its `ACK` must not become active by that `ACK`.
        if !conn.active {
            conn.doorbell = Doorbell::Refused;
        }
        let nw = conn.send(format_args!("{} {DORMANT_REFUSED}", Request::Dormant));
        if was_held {
            self.doorbell_closed(id, name);
        }
        nw
    }

    fn doorbell_hold(&mut self, id: ConnId, name: &str, interval: u32) -> bool {
        let now = self.timers.now();
        if self.conn(id).active {
            self.park(id);
        }
        let conn = self.conn_mut(id);
        conn.doorbell = Doorbell::Held;
        if mem::take(&mut conn.counted_pending) {
            self.pending_meta = self.pending_meta.saturating_sub(1);
        }
        let mut nw = self.conn_mut(id).send(format_args!(
            "{} {DORMANT_HELD} {interval}",
            Request::Dormant
        ));

        match self.doorbells.insert(name, id, now) {
            Parked::New => {}
            Parked::Same => return nw,
            Parked::Moved { old, rung } => {
                log::info!(target: LOG_TARGET, "{name} moved its doorbell to a newer connection");
                // The entry already names `id`, so this does not release it.
                self.terminate(old);
                if rung {
                    nw |= self.conn_mut(id).send(format_args!("{}", Request::Wake));
                }
                return nw;
            }
        }

        // The graph's view of the sleeper plus what our own hosts/ file
        // grants it: a sleeper that has not been active since we came up
        // has gossiped nothing. Never what the sleeper claims.
        let granted: Vec<Subnet> =
            parse_subnets_from_config(&keys::read_host_config(&self.hosts, name), name)
                .into_iter()
                .collect();
        let mut subnets = self.subnets.owned_by(name);
        subnets.extend(&granted);
        if let Some(s) = self.doorbells.sleepers.get_mut(name) {
            s.granted = granted;
        }
        for subnet in subnets {
            nw |= self.doorbell_stand_in(name, subnet);
        }
        log::info!(target: LOG_TARGET,
                   "Holding a doorbell for {name}, standing in for {} subnets, \
                    keepalive {interval} s",
                   self.subnets.held_for(name).len());
        nw
    }

    /// Stand in for `subnet` of the held sleeper `name` and announce it
    /// unless another sleeper's stand-in already is.
    fn doorbell_stand_in(&mut self, name: &str, subnet: Subnet) -> bool {
        let Some(wire) = stand_in(&subnet) else {
            return false;
        };
        // What we own at that weight ourselves would be withdrawn from
        // the mesh together with the stand-in.
        if is_multicast_subnet(&subnet) || self.subnets.contains(&wire, &self.name) {
            return false;
        }
        let announce = self.subnets.hold(subnet, name);
        self.tx_snap_refresh_subnets();
        announce.is_some_and(|wire| self.doorbell_gossip(Request::AddSubnet, &wire))
    }

    fn doorbell_gossip(&mut self, which: Request, wire: &Subnet) -> bool {
        let myname = self.name.clone();
        // A reload gave us this very subnet since the stand-in went up.
        if self.subnets.contains(wire, &myname) {
            return false;
        }
        let mut nw = false;
        for cid in self.broadcast_targets(None) {
            nw |= self.send_subnet(cid, which, &myname, wire);
        }
        nw
    }

    /// The connection `id` of `name` is no longer its doorbell (`AWAKE`
    /// or close): withdraw the stand-ins. A no-op for any connection but
    /// the one we hold. Held packets stay and follow the new route.
    pub(super) fn doorbell_closed(&mut self, id: ConnId, name: &str) {
        if self
            .doorbells
            .sleepers
            .get(name)
            .is_none_or(|s| s.conn != id)
        {
            return;
        }
        self.doorbells.sleepers.remove(name);
        log::info!(target: LOG_TARGET, "No longer holding a doorbell for {name}");
        let mut nw = false;
        for subnet in self.subnets.held_for(name) {
            if let Some(wire) = self.subnets.release(&subnet, name) {
                nw |= self.doorbell_gossip(Request::DelSubnet, &wire);
            }
        }
        self.tx_snap_refresh_subnets();
        self.doorbell_rearm();
        if nw {
            self.maybe_set_write_any();
        }
    }

    /// `name` is reachable: withdraw the stand-in. Any earlier and third
    /// nodes have no route until its edge arrives. A doorbell still held
    /// is a stale connection.
    pub(in crate::daemon) fn doorbell_reachable(&mut self, name: &str) {
        let Some(conn) = self.doorbells.sleepers.get(name).map(|s| s.conn) else {
            return;
        };
        if self
            .conns
            .get(conn)
            .is_some_and(|c| c.doorbell == Doorbell::Held)
        {
            log::info!(target: LOG_TARGET, "{name} connected, dropping its old doorbell");
            self.terminate(conn);
        } else {
            self.doorbell_closed(conn, name);
        }
    }

    /// `AWAKE`: the connection is an ordinary meta connection again.
    pub(super) fn on_awake(&mut self, id: ConnId) -> bool {
        let now = self.timers.now();
        let conn = self.conn_mut(id);
        if mem::take(&mut conn.doorbell) == Doorbell::No {
            return false;
        }
        // Until its `ACK` it is a connection in authentication again.
        conn.last_ping_time = now;
        let name = conn.name.clone();
        // The ping sweep takes over. Not fatal: the probes are harmless.
        if let Err(e) = SockRef::from(conn.owned_fd()).set_keepalive(false) {
            log::debug!(target: LOG_TARGET, "Clearing keepalive for {name}: {e}");
        }
        log::info!(target: LOG_TARGET, "{name} is awake");
        self.activate(id)
    }

    /// Gossip added `subnet` for `owner`: stand in for it too while we
    /// hold `owner`'s doorbell. After a restart we learn a sleeper's
    /// subnets only after it parked here.
    pub(super) fn doorbell_subnet_added(&mut self, owner: &str, subnet: Subnet) -> bool {
        self.doorbells.sleepers.contains_key(owner) && self.doorbell_stand_in(owner, subnet)
    }

    /// Gossip removed `subnet` from `owner`: so do we, unless our own
    /// hosts/ file gives it to `owner`.
    pub(super) fn doorbell_subnet_removed(&mut self, owner: &str, subnet: &Subnet) -> bool {
        if self
            .doorbells
            .sleepers
            .get(owner)
            .is_none_or(|s| s.granted.contains(subnet))
        {
            return false;
        }
        let withdraw = self.subnets.release(subnet, owner);
        self.tx_snap_refresh_subnets();
        withdraw.is_some_and(|wire| self.doorbell_gossip(Request::DelSubnet, &wire))
    }

    /// A packet whose destination sleeps behind a doorbell we hold.
    /// Directed unicast is held and rings. Anything else is dropped:
    /// broadcast into a sleeper's subnet must not wake it.
    pub(super) fn doorbell_ring(
        &mut self,
        sleeper: &str,
        data: &mut [u8],
        from: Option<NodeId>,
    ) -> bool {
        if !directed(data, &self.subnets, None, None) {
            return false;
        }
        let now = self.timers.now();
        if !self.doorbells.sleepers.contains_key(sleeper)
            || !self.doorbells.hold(sleeper, data, from, now)
        {
            return self.dispatch_route_result(unreachable(data), data, from);
        }
        let nw = self.doorbell_wake(sleeper, data, now);
        self.doorbell_rearm();
        nw
    }

    fn doorbell_wake(&mut self, sleeper: &str, frame: &[u8], now: Instant) -> bool {
        let Some(id) = self.doorbells.ring(sleeper, now) else {
            return false;
        };
        log::info!(target: LOG_TARGET, "Waking {sleeper}: {}", describe(frame));
        self.conn_mut(id).send(format_args!("{}", Request::Wake))
    }

    fn doorbell_rearm(&mut self) {
        let now = self.timers.now();
        let after = self
            .doorbells
            .next_deadline()
            .map(|t| t.saturating_duration_since(now));
        match (after, &self.doorbells.timer) {
            (Some(after), Some(timer)) => self.timers.set(timer, after),
            (Some(after), None) => {
                self.doorbells.timer = Some(self.timers.add_after(TimerWhat::Doorbell, after));
            }
            (None, _) => self.doorbells.timer = None,
        }
    }

    /// Close the doorbells of sleepers that did not answer `WAKE` and
    /// re-route held packets. Runs after each loop turn while anything
    /// is held, and on the timer.
    pub(super) fn doorbell_tick(&mut self) {
        let now = self.timers.now();
        for id in self.doorbells.overdue(now) {
            if let Some(conn) = self.conns.get(id) {
                log::info!(target: LOG_TARGET,
                           "{} did not answer WAKE within {} s, dropping its doorbell",
                           conn.name, WAKE_CUTOFF.as_secs());
            }
            self.terminate(id);
        }

        let held = mem::take(&mut self.doorbells.held);
        let mut keep: HashMap<String, VecDeque<Held>> = HashMap::new();
        let mut nw = false;
        for (name, queue) in held {
            for mut h in queue {
                let result = self.route_ip(&h.frame);
                let live = now < h.deadline;
                match result {
                    // Parked behind a doorbell we hold. That is another
                    // sleeper's once the first of two with one subnet left.
                    RouteResult::Held { sleeper } if live => {
                        nw |= self.doorbell_wake(&sleeper, &h.frame, now);
                        keep.entry(sleeper.into()).or_default().push_back(h);
                    }
                    RouteResult::Held { .. } => {
                        let result = unreachable(&h.frame);
                        nw |= self.dispatch_route_result(result, &mut h.frame, h.from);
                    }
                    result if live && self.must_wait(&result, h.frame.len(), true) => {
                        nw |= self.kick_tunnel(&result);
                        keep.entry(name.clone()).or_default().push_back(h);
                    }
                    result => nw |= self.dispatch_route_result(result, &mut h.frame, h.from),
                }
            }
        }
        // Dispatching holds nothing: a parked packet took the ICMP branch.
        self.doorbells.held = keep;
        self.doorbell_rearm();
        if nw {
            self.maybe_set_write_any();
        }
    }
}

#[cfg(test)]
mod tests;
