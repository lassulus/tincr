//! Sleeper side of the `OnDemand` doorbell: feeds `crate::sleeper` with
//! events and runs its actions. The relay side is `doorbell.rs`.

#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};
use std::str;
use std::time::{Duration, Instant};

use rand_core::Rng;
use tinc_conf::hostdirs::rebase_path;
use tinc_crypto::os_rng;
use tinc_proto::Request;

use super::ondemand::LOG_TARGET;
use super::{ConnId, Daemon, DaemonSettings, TimerWhat};
use crate::addrcache::cache_dir;
use crate::dispatch::send_deferred_ack;
use crate::event::TimerHandle;
use crate::keepalive::Keepalive;
use crate::outgoing::{OutOrigin, OutState, Outgoing, OutgoingId};
use crate::scriptworker::Job;
use crate::sleeper::{Action, Answer, Bell, Ctx, Event, Sleeper, State};

/// Keeps `DORMANT` below `MAXBUFSIZE`, the longest request a peer takes.
const MAX_SUBNETS: usize = 32;

/// In the address cache, the one directory a sandboxed daemon may write.
/// No node can have this name.
const LEARNED_FILE: &str = "doorbell-intervals";

pub(crate) struct SleeperShell {
    pub(super) machine: Sleeper<ConnId, String>,
    timer: Option<TimerHandle>,
    learned_file: PathBuf,
    /// Events raised while the actions of an earlier one run.
    inbox: VecDeque<Event<ConnId, String>>,
    stepping: bool,
}

impl SleeperShell {
    pub(super) fn new(settings: &DaemonSettings, confbase: &Path, now: Instant) -> Self {
        let mut keepalive = Keepalive::new(settings.doorbell_keepalive);
        let learned_file = cache_dir(confbase).join(LEARNED_FILE);
        if let Ok(text) = fs::read_to_string(&learned_file) {
            keepalive.restore(&text);
        }
        keepalive.network_changed(settings.network_id.as_deref());
        Self {
            machine: Sleeper::new(keepalive, now),
            timer: None,
            learned_file,
            inbox: VecDeque::new(),
            stepping: false,
        }
    }

    pub(super) fn rebase(&mut self, root: &Path) {
        self.learned_file = rebase_path(&self.learned_file, root);
    }
}

/// Held needs an interval: without one the relay does not probe.
fn parse_answer(body: &[u8]) -> Answer {
    let mut fields = body
        .split(u8::is_ascii_whitespace)
        .filter(|t| !t.is_empty())
        .skip(1)
        .map(|t| str::from_utf8(t).ok().and_then(|s| s.parse::<u32>().ok()));
    match (fields.next(), fields.next()) {
        (Some(Some(0)), Some(Some(_))) => Answer::Held,
        _ => Answer::Refused,
    }
}

impl Daemon {
    /// An `OnDemand` node starts asleep and looks for a doorbell at once.
    pub(super) fn sleeper_start(&mut self) {
        if self.ondemand.is_none() {
            return;
        }
        self.timers.suspend(TimerWhat::runs_asleep);
        self.sleeper_rearm();
    }

    fn connect_to(&self, name: &str) -> Option<OutgoingId> {
        self.outgoings
            .iter()
            .find(|(_, o)| o.origin == OutOrigin::ConfigConnectTo && o.node_name == name)
            .map(|(oid, _)| oid)
    }

    /// An event raised by an action waits until all actions ran.
    pub(super) fn sleeper_step(&mut self, event: Event<ConnId, String>) {
        let Some(od) = self.ondemand.as_mut() else {
            return;
        };
        od.sleeper.inbox.push_back(event);
        if mem::replace(&mut od.sleeper.stepping, true) {
            return;
        }
        let peers: Vec<String> = self
            .outgoings
            .values()
            .filter(|o| o.origin == OutOrigin::ConfigConnectTo)
            .map(|o| o.node_name.clone())
            .collect();
        let pong_timeout = Duration::from_secs(u64::from(self.settings.pingtimeout));
        loop {
            let now = self.timers.now();
            let Some(od) = self.ondemand.as_mut() else {
                return;
            };
            let Some(event) = od.sleeper.inbox.pop_front() else {
                od.sleeper.stepping = false;
                break;
            };
            let ctx = Ctx {
                now,
                peers: &peers,
                jitter: 0.5 + f64::from(os_rng().next_u32()) / f64::from(u32::MAX),
                pong_timeout,
            };
            let machine = &mut od.sleeper.machine;
            let searching = matches!(machine.state(), State::Racing { .. } | State::Asking { .. });
            let hopeless = matches!(machine.state(), State::NoDoorbell { retry_at: None });
            let was = machine.doorbell().cloned();
            let actions = machine.step(&ctx, event);
            self.sleeper_log(searching, hopeless, was.as_ref());
            for action in actions {
                self.sleeper_act(action);
            }
        }
        if let Some(od) = self.ondemand.as_mut()
            && let Some(text) = od.sleeper.machine.take_unsaved()
        {
            self.script_worker.submit(Job::WriteFile {
                path: od.sleeper.learned_file.clone(),
                bytes: text.into_bytes(),
            });
        }
        self.sleeper_rearm();
        self.maybe_set_write_any();
    }

    fn sleeper_log(&self, searching: bool, hopeless: bool, was: Option<&Bell<ConnId, String>>) {
        let Some(od) = &self.ondemand else {
            return;
        };
        let machine = &od.sleeper.machine;
        let is = machine.doorbell();
        if was != is {
            // A front end waits for the second line, also when the
            // doorbell moved to a new connection at the same relay.
            if let Some(bell) = was.filter(|w| is.is_none_or(|b| b.peer != w.peer)) {
                log::info!(target: LOG_TARGET, "Left the doorbell at {}", bell.peer);
            }
            if let Some(bell) = is {
                log::info!(target: LOG_TARGET, "{} holds our doorbell", bell.peer);
            }
            return;
        }
        match machine.state() {
            State::NoDoorbell { retry_at: Some(at) } if searching => log::info!(target: LOG_TARGET,
                "No doorbell, trying again in {} s",
                at.saturating_duration_since(self.timers.now()).as_secs()),
            // Without a ConnectTo there is no search before this.
            State::NoDoorbell { retry_at: None } if !hopeless => log::info!(target: LOG_TARGET,
                "No doorbell: no ConnectTo peer holds one"),
            _ => {}
        }
    }

    fn sleeper_act(&mut self, action: Action<ConnId, String>) {
        let now = self.timers.now();
        match action {
            Action::Dial(peer) => self.sleeper_dial(&peer, true),
            Action::Ask {
                conn,
                secs,
                with_ack,
            } => {
                let subnets = self.subnets.owned_by(&self.name);
                let Some(c) = self.conns.get_mut(conn) else {
                    return;
                };
                log::info!(target: LOG_TARGET,
                    "Asking {} to hold our doorbell, keepalive {secs} s", c.name);
                if subnets.len() > MAX_SUBNETS {
                    log::error!(target: LOG_TARGET,
                        "Only the first {MAX_SUBNETS} of our {} subnets are reachable while we sleep",
                        subnets.len());
                }
                let mut dormant = format!("{} {secs}", Request::Dormant);
                for subnet in subnets.iter().take(MAX_SUBNETS) {
                    let _ = write!(dormant, " {subnet}");
                }
                // Flushed by the caller.
                let _ = c.send(format_args!("{dormant}"));
                if with_ack {
                    let _ = send_deferred_ack(
                        c,
                        self.my_udp_port,
                        self.myself_options,
                        self.settings.global_weight,
                        now,
                    );
                } else if c.active {
                    // The relay drops its edge to us on `DORMANT`.
                    self.park(conn);
                }
            }
            Action::Ping(conn) => {
                if let Some(c) = self.conns.get_mut(conn) {
                    let _ = c.send(format_args!("{}", Request::Ping));
                }
            }
            Action::Awake(conn) => {
                let Some(c) = self.conns.get_mut(conn) else {
                    return;
                };
                let _ = c.send(format_args!("{}", Request::Awake));
                // The doorbell may have died unnoticed: the ping sweep
                // closes it unless it answers within `PingTimeout`.
                let _ = c.send(format_args!("{}", Request::Ping));
                c.pinged = true;
                c.last_ping_time = now;
                c.last_ping_sent = Some(now);
                // Awake the slot owns its connection: losing it redials.
                let name = c.name.clone();
                if let Some(oid) = self.connect_to(&name)
                    && let Some(o) = self.outgoings.get_mut(oid)
                    && matches!(o.state, OutState::Idle)
                {
                    o.state = OutState::Connected(conn);
                    self.conn_mut(conn).outgoing = Some(oid);
                }
                let _ = self.activate(conn);
            }
            Action::Close(conn) => self.sleeper_close(conn),
            Action::CloseAllBut(keep) => {
                let close: Vec<ConnId> = self
                    .conns
                    .iter()
                    .filter(|&(id, c)| !c.control && !keep.contains(&id))
                    .map(|(id, _)| id)
                    .collect();
                for id in close {
                    self.sleeper_close(id);
                }
            }
        }
    }

    fn sleeper_close(&mut self, id: ConnId) {
        let now = self.timers.now();
        let timeout = Duration::from_secs(u64::from(self.settings.pingtimeout));
        // Not a dial that failed: no next address, no slot to redial.
        if let Some(c) = self.conns.get_mut(id)
            && let Some(oid) = c.outgoing.take()
            && let Some(o) = self.outgoings.get_mut(oid)
        {
            // Only a connect that hung costs its address its turn.
            let hung = c.connecting && now.saturating_duration_since(c.last_ping_time) >= timeout;
            if !hung {
                o.addr_cache.reset();
            }
        }
        self.terminate(id);
    }

    /// Dial a candidate's next address. `fresh`: for a new search. The
    /// `ConnectTo` slot stays idle and only lends its addresses.
    fn sleeper_dial(&mut self, peer: &str, fresh: bool) {
        let dialled = self.connect_to(peer).is_some_and(|oid| {
            if fresh {
                // The periodic drain does not run asleep.
                self.drain_dns_worker();
            }
            // A search that hung on one address goes on with the next:
            // asleep nothing else moves a connect along.
            let mid_round = |o: &Outgoing| o.addr_cache.mid_round();
            if fresh && !self.outgoings.get(oid).is_some_and(mid_round) {
                self.refresh_dial_addrs(oid);
            }
            self.dial_next(oid).is_some()
        });
        if !dialled {
            self.sleeper_step(Event::DialFailed(peer.to_owned()));
        }
    }

    /// `dialled`: an outgoing connection nobody had given up.
    pub(super) fn sleeper_conn_closed(
        &mut self,
        id: ConnId,
        name: &str,
        dialled: bool,
        dead: bool,
    ) {
        let Some(od) = &self.ondemand else {
            return;
        };
        let machine = &od.sleeper.machine;
        // A dial of the running race died before its `ACK`.
        let redial = dialled && !machine.names(id) && machine.is_candidate(&name.to_owned());
        self.sleeper_step(Event::Closed { conn: id, dead });
        if redial {
            self.sleeper_dial(name, false);
        }
    }

    pub(super) fn on_dormant_answer(&mut self, id: ConnId, body: &[u8]) {
        let answer = parse_answer(body);
        if answer == Answer::Refused {
            log::info!(target: LOG_TARGET,
                "{} does not hold our doorbell", self.conn(id).name);
        }
        self.sleeper_step(Event::Answer { conn: id, answer });
    }

    /// The relay has to know new subnets. A new `ConnectTo` may hold a
    /// doorbell where the old ones could not.
    pub(super) fn sleeper_reloaded(&mut self, subnets_changed: bool) {
        if subnets_changed {
            self.sleeper_step(Event::SubnetsChanged);
        }
        let searching = self
            .ondemand
            .as_ref()
            .is_some_and(|od| matches!(od.sleeper.machine.state(), State::NoDoorbell { .. }));
        if searching {
            self.sleeper_step(Event::NetworkChanged(None));
        }
    }

    /// Seconds until the next check, 0 if none is planned, -1 without
    /// `OnDemand`.
    pub(super) fn sleeper_keepalive(&mut self) -> i32 {
        self.sleeper_step(Event::Check);
        let now = self.timers.now();
        let Some(od) = &self.ondemand else {
            return -1;
        };
        od.sleeper.machine.next_check(now).map_or(0, |d| {
            let secs = d.as_secs() + u64::from(d.subsec_nanos() > 0);
            i32::try_from(secs).unwrap_or(i32::MAX)
        })
    }

    fn sleeper_rearm(&mut self) {
        let now = self.timers.now();
        let Some(od) = self.ondemand.as_mut() else {
            return;
        };
        let machine = &od.sleeper.machine;
        let after = machine
            .deadline()
            .map(|at| at.saturating_duration_since(now));
        od.sleeper.timer = after.map(|d| self.timers.add_after(TimerWhat::Sleeper, d));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_answer_with_an_interval_is_held() {
        assert_eq!(parse_answer(b"66 0 540"), Answer::Held);
        assert_eq!(parse_answer(b"66 0"), Answer::Refused);
        assert_eq!(parse_answer(b"66 1"), Answer::Refused);
        assert_eq!(parse_answer(b"66"), Answer::Refused);
    }
}
