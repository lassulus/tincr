//! `OnDemand = yes`: asleep until the device has a packet for the VPN or
//! the doorbell rings (`sleeper.rs`). Without a doorbell that packet
//! races all `ConnectTo` candidates and keeps the first to ACK. Packets
//! without a route or key yet are held and replayed. After `IdleTimeout`
//! seconds without directed unicast every connection but the doorbell
//! is closed and the timers are suspended.
//!
//! Sleep and wake lines log under [`LOG_TARGET`].

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::mem;
use std::time::{Duration, Instant};

use super::net::devio::DeviceIo;
use super::sleeper::SleeperShell;
use super::{ConnId, Daemon, DaemonSettings, TimerWhat};
use crate::event::{TimerHandle, Timers};
use crate::graph::NodeId;
use crate::outgoing::{OutOrigin, OutState, Outgoing, OutgoingId};
use crate::packet::{ETH_P_IP, ETH_P_IPV6, ethertype};
use crate::route_decide::RouteResult;
use crate::sleeper::{Bell, Event};
use crate::tcp_tunnel::below_early_drop;
use crate::tunnel::TunnelState;
use slotmap::SlotMap;
use std::net::{IpAddr, SocketAddr};
use std::ops::Range;
use std::path::Path;

/// Log target of the sleep/wake lines.
pub(crate) const LOG_TARGET: &str = "tincd::ondemand";

/// How long a packet waits for its route and tunnel key. Covers a meta
/// handshake plus `REQ_KEY` over a slow mobile link; past it the packet
/// takes the normal path (ICMP unreachable or drop).
pub(crate) const HOLD_TIMEOUT: Duration = Duration::from_secs(10);

/// Held-packet cap; beyond it packets take the normal path.
const HOLD_MAX: usize = 128;

struct Held {
    deadline: Instant,
    frame: Box<[u8]>,
}

/// Sleep/wake state. `Some` on the daemon iff `OnDemand = yes`.
pub(crate) struct OnDemand {
    pub(super) sleeper: SleeperShell,
    idle_timer: TimerHandle,
    /// Armed while packets are held.
    hold_timer: Option<TimerHandle>,
    /// When the idle check last saw directed unicast.
    last_active: Instant,
    /// Start of the window in which unroutable packets are held.
    woke_at: Instant,
    /// Woken by a packet that has not been answered yet.
    unanswered: bool,
    held: VecDeque<Held>,
}

impl OnDemand {
    pub(crate) fn new(
        timers: &mut Timers<TimerWhat>,
        settings: &DaemonSettings,
        confbase: &Path,
    ) -> Self {
        let now = timers.now();
        Self {
            sleeper: SleeperShell::new(settings, confbase, now),
            idle_timer: timers.add(TimerWhat::OnDemandIdle),
            hold_timer: None,
            last_active: now,
            woke_at: now,
            unanswered: false,
            held: VecDeque::new(),
        }
    }

    pub(crate) fn has_held(&self) -> bool {
        !self.held.is_empty()
    }

    pub(crate) const fn asleep(&self) -> bool {
        self.sleeper.machine.asleep()
    }
}

/// `TCP 10.0.0.1:40000 -> 10.0.0.2:22` for the wake log: what woke the daemon.
pub(crate) fn describe(data: &[u8]) -> String {
    let v6 = |r: Range<usize>| {
        let b: [u8; 16] = data.get(r)?.try_into().ok()?;
        Some(IpAddr::from(b))
    };
    let (src, dst, proto, l4) = match (ethertype(data), data.get(14..)) {
        (
            Some(ETH_P_IP),
            Some(
                &[
                    vihl,
                    _,
                    _,
                    _,
                    _,
                    _,
                    _,
                    _,
                    _,
                    proto,
                    _,
                    _,
                    s0,
                    s1,
                    s2,
                    s3,
                    d0,
                    d1,
                    d2,
                    d3,
                    ..,
                ],
            ),
        ) => (
            IpAddr::from([s0, s1, s2, s3]),
            IpAddr::from([d0, d1, d2, d3]),
            proto,
            14 + usize::from(vihl & 0x0f) * 4,
        ),
        (Some(ETH_P_IPV6), _) => match (data.get(20), v6(22..38), v6(38..54)) {
            (Some(&nh), Some(src), Some(dst)) => (src, dst, nh, 54),
            _ => return "truncated IPv6 frame".into(),
        },
        (other, _) => return format!("non-IP or truncated frame (ethertype {other:04x?})"),
    };
    let name = match proto {
        1 => "ICMP",
        6 => "TCP",
        17 => "UDP",
        58 => "ICMPv6",
        _ => return format!("IP proto {proto} {src} -> {dst}"),
    };
    match data.get(l4..l4 + 4) {
        Some(&[a, b, c, d]) if proto == 6 || proto == 17 => {
            let sport = u16::from_be_bytes([a, b]);
            let dport = u16::from_be_bytes([c, d]);
            format!(
                "{name} {} -> {}",
                SocketAddr::new(src, sport),
                SocketAddr::new(dst, dport)
            )
        }
        Some(&[t, ..]) if proto == 1 || proto == 58 => format!("{name} {src} -> {dst} type {t}"),
        _ => format!("{name} {src} -> {dst}"),
    }
}

impl Daemon {
    /// A directed unicast frame came from the device.
    pub(in crate::daemon) fn ondemand_wake(&mut self, frame: &[u8]) {
        if self.ondemand.as_ref().is_some_and(OnDemand::asleep) {
            let why = format!("packet from the device: {}", describe(frame));
            self.wake_up(Event::Traffic, &why);
        }
    }

    /// `WAKE` on `id`: a relay holds a packet for us.
    pub(super) fn ondemand_rung(&mut self, id: ConnId) {
        let rings = |od: &OnDemand| od.sleeper.machine.rings(id);
        if self.ondemand.as_ref().is_some_and(rings) {
            let why = format!("WAKE from {}", self.conn(id).name);
            self.wake_up(Event::Rung(id), &why);
        }
    }

    /// Resume the timers and wake over the doorbell or by dialling.
    fn wake_up(&mut self, event: Event<ConnId, String>, why: &str) {
        // First: the Android app takes its wake lock on this line.
        log::info!(target: LOG_TARGET, "Waking up: {why}");
        let now = self.timers.now();
        if let Some(od) = self.ondemand.as_mut() {
            od.woke_at = now;
            od.last_active = now;
            od.unanswered = true;
        }
        self.device.start_exchange(matches!(event, Event::Traffic));
        self.timers.resume();
        let check = self.idle_check_interval();
        if let Some(od) = &self.ondemand {
            self.timers.set(&od.idle_timer, check);
        }
        self.sleeper_step(event);
        self.ondemand_conn_lost();
    }

    /// Log when the packet that woke us and an answer to it have gone
    /// through. Runs after each loop turn.
    pub(super) fn ondemand_answered(&mut self) {
        if let Some(od) = self.ondemand.as_mut()
            && od.unanswered
            && od.held.is_empty()
            && self.device.both_ways()
        {
            od.unanswered = false;
            // The Android app releases its wake lock on this line.
            log::info!(target: LOG_TARGET, "Traffic flows both ways");
        }
    }

    /// Dial every idle `ConnectTo` slot at once. The first to reach
    /// ACK is the closest by handshake RTT (a LAN peer beats a far
    /// hub) and `ondemand_race_won` cancels the rest.
    fn ondemand_race(&mut self) {
        let oids: Vec<_> = self
            .outgoings
            .iter()
            .filter(|(_, o)| o.origin == OutOrigin::ConfigConnectTo)
            .map(|(oid, _)| oid)
            .collect();
        for oid in oids {
            if let Some(o) = self.outgoings.get_mut(oid) {
                o.timeout = 0;
            }
            self.setup_outgoing_connection(oid);
        }
    }

    /// `id` (a `ConnectTo` conn) just reached ACK: drop the other
    /// candidates, dialling or connected, and park their slots. One
    /// meta connection is enough; data goes direct over UDP.
    pub(super) fn ondemand_race_won(&mut self, id: ConnId) {
        if self.ondemand.as_ref().is_none_or(OnDemand::asleep) {
            return;
        }
        let is_connect_to = |o: Option<OutgoingId>, outgoings: &SlotMap<OutgoingId, Outgoing>| {
            o.and_then(|oid| outgoings.get(oid))
                .is_some_and(|o| o.origin == OutOrigin::ConfigConnectTo)
        };
        if !self
            .conns
            .get(id)
            .is_some_and(|c| is_connect_to(c.outgoing, &self.outgoings))
        {
            return;
        }
        let losers: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|&(cid, c)| cid != id && is_connect_to(c.outgoing, &self.outgoings))
            .map(|(cid, _)| cid)
            .collect();
        for o in self.outgoings.values_mut() {
            if o.origin == OutOrigin::ConfigConnectTo && o.state.conn() != Some(id) {
                o.state = OutState::Idle;
            }
        }
        for cid in losers {
            // Cleared so `terminate` does not redial the slot.
            if let Some(c) = self.conns.get_mut(cid) {
                c.outgoing = None;
            }
            self.terminate(cid);
        }
        if let Some(c) = self.conns.get(id) {
            log::info!(target: LOG_TARGET, "Using {} for meta traffic", c.name);
        }
    }

    /// `IdleTimeout` may have changed: check now and schedule by the new
    /// value.
    pub(super) fn ondemand_reloaded(&mut self) {
        if self.ondemand.as_ref().is_some_and(|od| !od.asleep()) {
            self.on_ondemand_idle();
        }
    }

    /// The last `ConnectTo` conn died while awake, or we woke without
    /// one: race all candidates instead of retrying only one.
    pub(super) fn ondemand_conn_lost(&mut self) {
        if self.ondemand.as_ref().is_none_or(OnDemand::asleep) {
            return;
        }
        // Only an ACKed conn counts: `terminate` may have redialled
        // the failed slot, which must not stop the race.
        let any_left = self.conns.values().any(|c| {
            c.active
                && c.outgoing
                    .and_then(|oid| self.outgoings.get(oid))
                    .is_some_and(|o| o.origin == OutOrigin::ConfigConnectTo)
        });
        if !any_left {
            self.ondemand_race();
        }
    }

    /// Ask for a doorbell, close every other peer connection and suspend
    /// the timers.
    fn ondemand_sleep(&mut self) {
        log::info!(target: LOG_TARGET,
                   "No traffic for {} seconds, going to sleep", self.settings.idle_timeout);
        let connect_to = |oid: Option<OutgoingId>| {
            oid.and_then(|oid| self.outgoings.get(oid))
                .is_some_and(|o| o.origin == OutOrigin::ConfigConnectTo)
        };
        // `ConnectTo` peers first: they can be dialled again.
        let mut active: Vec<_> = self.conns.iter().filter(|(_, c)| c.active).collect();
        active.sort_by_key(|(_, c)| !connect_to(c.outgoing));
        let active = active
            .into_iter()
            .map(|(conn, c)| Bell {
                conn,
                peer: c.name.clone(),
            })
            .collect();
        // Idle slots do not redial; dropping a `Backoff` handle cancels
        // its timer.
        for o in self.outgoings.values_mut() {
            o.state = OutState::Idle;
        }
        self.sleeper_step(Event::Idle { active });
        if let Some(od) = self.ondemand.as_mut() {
            od.unanswered = false;
            od.held.clear();
            od.hold_timer = None;
        }
        self.timers.suspend(TimerWhat::runs_asleep);
    }

    /// A quarter of `IdleTimeout`, at least 1s: sleep starts at most
    /// 25% late, and an awake daemon checks rarely.
    fn idle_check_interval(&self) -> Duration {
        Duration::from_secs(u64::from(self.settings.idle_timeout / 4).max(1))
    }

    /// Sleep after `IdleTimeout` without directed unicast in either
    /// direction. Multicast and broadcast (discovery beacons, MLD, SSDP)
    /// never count, so a chatty mesh cannot keep the radio up.
    pub(super) fn on_ondemand_idle(&mut self) {
        let now = self.timers.now();
        let idle = Duration::from_secs(u64::from(self.settings.idle_timeout));
        let check = self.idle_check_interval();
        let active = self.device.take_activity();
        let Some(od) = self.ondemand.as_mut() else {
            return;
        };
        if active || od.has_held() {
            od.last_active = now;
        }
        let quiet = now.saturating_duration_since(od.last_active);
        let Some(left) = idle.checked_sub(quiet).filter(|d| !d.is_zero()) else {
            self.ondemand_sleep();
            return;
        };
        let next = check.min(left);
        self.timers.set(&od.idle_timer, next);
    }

    /// Whether a device packet with this route must wait. A packet to a
    /// remote owner waits for the tunnel key unless it can ride the
    /// direct meta connection (the `PACKET 17` path in
    /// `send_sptps_packet`) without meeting random early drop: right
    /// after activation that connection is full of the state dump. An
    /// unroutable packet waits only while the first connection after
    /// waking comes up.
    pub(super) fn must_wait(
        &self,
        result: &RouteResult<NodeId>,
        len: usize,
        unroutable_ok: bool,
    ) -> bool {
        match *result {
            RouteResult::Forward { to } if to != self.myself => {
                let tunnel = self.dp.tunnels.get(&to);
                if tunnel.is_some_and(|t| t.status.validkey) {
                    return false;
                }
                let direct = self
                    .nodes
                    .get(&to)
                    .and_then(|ns| self.conns.get(ns.conn?))
                    .is_some_and(|c| {
                        below_early_drop(c.outbuf.live_len(), self.settings.maxoutbufsize)
                    });
                !(direct && len > usize::from(tunnel.map_or(0, TunnelState::minmtu)))
            }
            RouteResult::Unreachable { .. } => unroutable_ok,
            _ => false,
        }
    }

    /// Kick the key exchange a waiting packet needs.
    pub(super) fn kick_tunnel(&mut self, result: &RouteResult<NodeId>) -> bool {
        match *result {
            RouteResult::Forward { to } => self.try_tx(to, true),
            _ => false,
        }
    }

    /// A routed device packet: `true` means it was held until its route
    /// or tunnel key shows up.
    pub(super) fn ondemand_hold(
        &mut self,
        result: &RouteResult<NodeId>,
        data: &[u8],
        nw: &mut bool,
    ) -> bool {
        let now = self.timers.now();
        let Some(od) = self.ondemand.as_ref().filter(|od| !od.asleep()) else {
            return false;
        };
        let in_window = now < od.woke_at + HOLD_TIMEOUT;
        // A held packet counts as activity, so only what may keep us awake.
        if od.held.len() >= HOLD_MAX
            || !self.must_wait(result, data.len(), in_window)
            || !DeviceIo::is_directed(data, &self.subnets, self.dns.as_ref())
        {
            return false;
        }
        *nw |= self.kick_tunnel(result);
        let deadline = now + HOLD_TIMEOUT;
        if let Some(od) = self.ondemand.as_mut() {
            if od.held.is_empty() {
                od.hold_timer = Some(self.timers.add_after(TimerWhat::OnDemandHold, HOLD_TIMEOUT));
            }
            od.held.push_back(Held {
                deadline,
                frame: data.into(),
            });
        }
        true
    }

    /// Re-route held packets: send what can go, keep what still waits,
    /// and give expired ones the normal (ICMP/drop) treatment. Runs
    /// after each loop turn while anything is held, and on the hold
    /// timer.
    pub(super) fn ondemand_flush(&mut self) {
        let Some(od) = self.ondemand.as_mut() else {
            return;
        };
        let held = mem::take(&mut od.held);
        let now = self.timers.now();
        let mut keep = VecDeque::new();
        let mut nw = false;
        for mut h in held {
            let result = self.route_ip(&h.frame);
            if now < h.deadline && self.must_wait(&result, h.frame.len(), true) {
                nw |= self.kick_tunnel(&result);
                keep.push_back(h);
            } else {
                nw |= self.dispatch_route_result(result, &mut h.frame, None);
            }
        }
        if let Some(od) = self.ondemand.as_mut() {
            match (keep.front(), &od.hold_timer) {
                (Some(h), Some(timer)) => self
                    .timers
                    .set(timer, h.deadline.saturating_duration_since(now)),
                _ => od.hold_timer = None,
            }
            od.held = keep;
        }
        if nw {
            self.maybe_set_write_any();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_names_the_flow() {
        let mut f = vec![0u8; 38];
        f[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
        f[14] = 0x45;
        f[23] = 6;
        f[26..30].copy_from_slice(&[10, 243, 0, 113]);
        f[30..34].copy_from_slice(&[10, 243, 0, 1]);
        f[34..38].copy_from_slice(&[0xa1, 0xc1, 0, 22]);
        assert_eq!(describe(&f), "TCP 10.243.0.113:41409 -> 10.243.0.1:22");
        f[23] = 1;
        f[34] = 8;
        assert_eq!(describe(&f), "ICMP 10.243.0.113 -> 10.243.0.1 type 8");
        let mut g = vec![0u8; 58];
        g[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        g[20] = 17;
        g[37] = 1;
        g[38] = 0x20;
        g[39] = 0x01;
        g[54..58].copy_from_slice(&[0x14, 0xe9, 0, 53]);
        assert_eq!(describe(&g), "UDP [::1]:5353 -> [2001::]:53");
    }
}
