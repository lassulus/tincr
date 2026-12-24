//! The doorbell of an `OnDemand` node as a state machine
//! (`docs/design/ondemand.md`). The daemon feeds [`Sleeper::step`] with
//! events, runs its actions and arms a timer for [`Sleeper::deadline`].

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use std::hash::Hash;
use std::time::{Duration, Instant};

use crate::keepalive::{Interval, Keepalive, Watch};

/// For a race to its first capable `ACK`, and for a relay's answer.
pub(crate) const DEADLINE: Duration = Duration::from_secs(10);
/// Retry backoff without a doorbell.
const BACKOFF_START: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bell<C, P> {
    pub(crate) conn: C,
    pub(crate) peer: P,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    /// `PING` goes out then.
    Due(Instant),
    /// `PING` sent, the doorbell is dead without a `PONG` by then.
    Sent(Instant),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State<C, P> {
    Awake,
    /// No relay took us. `None`: no peer is left that could.
    NoDoorbell {
        retry_at: Option<Instant>,
    },
    /// Dialling `candidates`, the first capable `ACK` is asked.
    Racing {
        candidates: Vec<P>,
        deadline: Instant,
        /// The doorbell that serves until a new one is held.
        old: Option<Bell<C, P>>,
    },
    /// `DORMANT` sent, no answer yet.
    Asking {
        bell: Bell<C, P>,
        deadline: Instant,
        old: Option<Bell<C, P>>,
    },
    Parked {
        bell: Bell<C, P>,
        check: Check,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    Held,
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Event<C, P> {
    /// `IdleTimeout`. `active`: the meta connections, best first.
    Idle {
        active: Vec<Bell<C, P>>,
    },
    /// A packet from the device.
    Traffic,
    /// `WAKE` on this connection.
    Rung(C),
    /// The `ACK` of a peer dialled while asleep. Ours is still unsent.
    Ack(Bell<C, P>),
    /// No address of this candidate got as far as its `ACK`.
    DialFailed(P),
    Answer {
        conn: C,
        answer: Answer,
    },
    Pong(C),
    /// The connection is gone. `dead`: reset, timed out or silent, so
    /// the path forgot it. Closed in order says nothing about the path.
    Closed {
        conn: C,
        dead: bool,
    },
    /// [`Sleeper::deadline`] passed.
    Timer,
    SubnetsChanged,
    /// `REQ_KEEPALIVE`, or the clock that counts suspend: check now.
    Check,
    NetworkChanged(Option<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action<C, P> {
    /// Dial this peer.
    Dial(P),
    /// Send `DORMANT secs` and our subnets, with our deferred `ACK` if `with_ack`.
    Ask {
        conn: C,
        secs: u32,
        with_ack: bool,
    },
    Ping(C),
    /// Send `AWAKE`: this is the meta connection now.
    Awake(C),
    Close(C),
    CloseAllBut(Vec<C>),
}

fn close_all_but<C: Copy, P>(keep: Option<&Bell<C, P>>) -> Action<C, P> {
    Action::CloseAllBut(keep.into_iter().map(|b| b.conn).collect())
}

pub(crate) struct Ctx<'a, P> {
    pub(crate) now: Instant,
    /// The `ConnectTo` peers.
    pub(crate) peers: &'a [P],
    /// Factor on the retry delay, 0.5 to 1.5.
    pub(crate) jitter: f64,
    /// `PingTimeout`.
    pub(crate) pong_timeout: Duration,
}

/// A connection on which we sent `DORMANT`.
struct Link {
    /// Only the last reply counts.
    pending_replies: u32,
    /// Sent with the last `DORMANT`.
    interval: Interval,
    /// What the doorbell has shown about its interval while held.
    watch: Option<Watch>,
}

pub(crate) struct Sleeper<C, P> {
    state: State<C, P>,
    links: HashMap<C, Link>,
    /// Peers that refused since the last retry or network change.
    refused: HashSet<P>,
    /// From each peer's last `ACK`.
    capable: HashMap<P, bool>,
    backoff: Duration,
    keepalive: Keepalive,
}

impl<C, P> Sleeper<C, P>
where
    C: Copy + Eq + Hash + Debug,
    P: Clone + Eq + Hash + Debug,
{
    /// Asleep, with the first search due at `now`.
    pub(crate) fn new(keepalive: Keepalive, now: Instant) -> Self {
        Self {
            state: State::NoDoorbell {
                retry_at: Some(now),
            },
            links: HashMap::new(),
            refused: HashSet::new(),
            capable: HashMap::new(),
            backoff: BACKOFF_START,
            keepalive,
        }
    }

    pub(crate) const fn state(&self) -> &State<C, P> {
        &self.state
    }

    pub(crate) const fn asleep(&self) -> bool {
        !matches!(self.state, State::Awake)
    }

    /// When [`Event::Timer`] is due.
    pub(crate) const fn deadline(&self) -> Option<Instant> {
        match &self.state {
            State::Awake => None,
            State::NoDoorbell { retry_at } => *retry_at,
            State::Racing { deadline, .. } | State::Asking { deadline, .. } => Some(*deadline),
            State::Parked {
                check: Check::Due(at) | Check::Sent(at),
                ..
            } => Some(*at),
        }
    }

    /// Time until the next check of the doorbell, or the next search
    /// for one. `None`: neither is planned.
    pub(crate) fn next_check(&self, now: Instant) -> Option<Duration> {
        match &self.state {
            State::Parked {
                bell,
                check: Check::Sent(_),
            } => {
                let watch = self.links.get(&bell.conn)?.watch.as_ref()?;
                Some(watch.check_after())
            }
            State::Parked { .. } | State::NoDoorbell { .. } => {
                self.deadline().map(|at| at.saturating_duration_since(now))
            }
            State::Awake | State::Racing { .. } | State::Asking { .. } => None,
        }
    }

    /// See [`Keepalive::take_unsaved`].
    pub(crate) fn take_unsaved(&mut self) -> Option<String> {
        self.keepalive.take_unsaved()
    }

    /// The doorbell that rings. Not the connection still being asked.
    pub(crate) const fn doorbell(&self) -> Option<&Bell<C, P>> {
        match &self.state {
            State::Parked { bell, .. } => Some(bell),
            State::Racing { old, .. } | State::Asking { old, .. } => old.as_ref(),
            State::Awake | State::NoDoorbell { .. } => None,
        }
    }

    /// The connection being asked and the doorbell.
    fn asked_or_held(&self) -> impl Iterator<Item = C> {
        let asked = match &self.state {
            State::Asking { bell, .. } => Some(bell),
            _ => None,
        };
        asked.into_iter().chain(self.doorbell()).map(|b| b.conn)
    }

    pub(crate) fn names(&self, conn: C) -> bool {
        self.asked_or_held().any(|c| c == conn)
    }

    pub(crate) fn is_candidate(&self, peer: &P) -> bool {
        matches!(&self.state, State::Racing { candidates, .. } if candidates.contains(peer))
    }

    pub(crate) fn rings(&self, conn: C) -> bool {
        self.doorbell().is_some_and(|b| b.conn == conn)
    }

    /// A peer never heard from is dialled and asked.
    pub(crate) fn learn(&mut self, peer: P, capable: bool) {
        self.capable.insert(peer, capable);
    }

    pub(crate) fn step(&mut self, ctx: &Ctx<'_, P>, event: Event<C, P>) -> Vec<Action<C, P>> {
        let mut out = Vec::new();
        match event {
            Event::Idle { active } => self.idle(ctx, active, &mut out),
            Event::Traffic => self.wake(&mut out),
            Event::Rung(conn) => {
                if self.rings(conn) {
                    // The ring shows the doorbell works.
                    self.take_watch(conn);
                    self.wake(&mut out);
                }
            }
            Event::Ack(bell) => self.ack(ctx, bell, &mut out),
            Event::DialFailed(peer) => self.drop_candidate(ctx, &peer, &mut out),
            Event::Answer { conn, answer } => self.answer(ctx, conn, answer, &mut out),
            Event::Pong(conn) => self.pong(ctx, conn, &mut out),
            Event::Closed { conn, dead } => self.closed(ctx, conn, dead, &mut out),
            // A timer armed for an earlier state may still fire.
            Event::Timer if self.deadline().is_some_and(|at| ctx.now < at) => {}
            Event::Timer => self.timer(ctx, &mut out),
            Event::Check => {
                let due = matches!(
                    self.state,
                    State::Parked {
                        check: Check::Due(_),
                        ..
                    } | State::NoDoorbell { retry_at: Some(_) }
                );
                if due {
                    self.timer(ctx, &mut out);
                }
            }
            Event::SubnetsChanged => {
                for conn in self.asked_or_held().collect::<Vec<_>>() {
                    self.ask(conn, false, &mut out);
                }
            }
            Event::NetworkChanged(id) => {
                self.keepalive.network_changed(id.as_deref());
                let old = match &self.state {
                    State::Awake => return out,
                    State::NoDoorbell { .. } => None,
                    State::Racing { old, .. } | State::Asking { old, .. } => old.clone(),
                    State::Parked { bell, .. } => Some(bell.clone()),
                };
                self.reset_search();
                self.race(ctx, old, &mut out);
            }
        }
        out
    }

    fn take_watch(&mut self, conn: C) -> Option<Watch> {
        self.links.get_mut(&conn)?.watch.take()
    }

    fn reset_search(&mut self) {
        self.refused.clear();
        self.backoff = BACKOFF_START;
    }

    fn ask(&mut self, conn: C, with_ack: bool, out: &mut Vec<Action<C, P>>) {
        let interval = self.keepalive.interval();
        let link = self.links.entry(conn).or_insert(Link {
            pending_replies: 0,
            interval,
            watch: None,
        });
        link.pending_replies += 1;
        link.interval = interval;
        out.push(Action::Ask {
            conn,
            secs: interval.relay_secs(),
            with_ack,
        });
    }

    fn idle(&mut self, ctx: &Ctx<'_, P>, active: Vec<Bell<C, P>>, out: &mut Vec<Action<C, P>>) {
        if self.asleep() {
            return;
        }
        self.reset_search();
        let keep = active
            .into_iter()
            .find(|b| self.capable.get(&b.peer) == Some(&true));
        let Some(bell) = keep else {
            return self.race(ctx, None, out);
        };
        self.ask(bell.conn, false, out);
        out.push(Action::CloseAllBut(vec![bell.conn]));
        self.state = State::Asking {
            bell,
            deadline: ctx.now + DEADLINE,
            old: None,
        };
    }

    /// Dial every peer that may hold a doorbell. `old` keeps serving.
    fn race(&mut self, ctx: &Ctx<'_, P>, old: Option<Bell<C, P>>, out: &mut Vec<Action<C, P>>) {
        let candidates: Vec<P> = ctx
            .peers
            .iter()
            .filter(|p| !self.refused.contains(p) && self.capable.get(p) != Some(&false))
            .cloned()
            .collect();
        if candidates.is_empty() {
            return self.give_up(ctx, old, out);
        }
        // Dials of an earlier race may hang on a network that is gone.
        out.push(close_all_but(old.as_ref()));
        out.extend(candidates.iter().cloned().map(Action::Dial));
        self.state = State::Racing {
            candidates,
            deadline: ctx.now + DEADLINE,
            old,
        };
    }

    /// The search found nothing: back to the old doorbell, or retry.
    fn give_up(&mut self, ctx: &Ctx<'_, P>, old: Option<Bell<C, P>>, out: &mut Vec<Action<C, P>>) {
        out.push(close_all_but(old.as_ref()));
        if let Some(bell) = old {
            // Whether it survived what made us search is not known.
            self.state = State::Parked {
                bell,
                check: Check::Due(ctx.now),
            };
            return;
        }
        let hopeless = ctx
            .peers
            .iter()
            .all(|p| self.capable.get(p) == Some(&false));
        let retry_at = (!hopeless).then(|| {
            let after = self.backoff.mul_f64(ctx.jitter);
            self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
            ctx.now + after
        });
        self.state = State::NoDoorbell { retry_at };
    }

    fn wake(&mut self, out: &mut Vec<Action<C, P>>) {
        // On the connection being asked if there is one: the relay moves
        // the doorbell there and closes the old one.
        let bell = match &self.state {
            State::Awake => return,
            State::NoDoorbell { .. } => None,
            State::Racing { old, .. } => old.clone(),
            State::Asking { bell, .. } | State::Parked { bell, .. } => Some(bell.clone()),
        };
        self.state = State::Awake;
        out.push(close_all_but(bell.as_ref()));
        if let Some(bell) = bell {
            out.push(Action::Awake(bell.conn));
        }
    }

    fn ack(&mut self, ctx: &Ctx<'_, P>, bell: Bell<C, P>, out: &mut Vec<Action<C, P>>) {
        let old = match &self.state {
            State::Racing {
                candidates, old, ..
            } if candidates.contains(&bell.peer) => old.clone(),
            // Not a candidate of this race.
            _ => return out.push(Action::Close(bell.conn)),
        };
        if self.capable.get(&bell.peer) != Some(&true) {
            out.push(Action::Close(bell.conn));
            return self.drop_candidate(ctx, &bell.peer, out);
        }
        self.ask(bell.conn, true, out);
        let keep = old.iter().map(|o| o.conn).chain([bell.conn]).collect();
        out.push(Action::CloseAllBut(keep));
        self.state = State::Asking {
            bell,
            deadline: ctx.now + DEADLINE,
            old,
        };
    }

    fn drop_candidate(&mut self, ctx: &Ctx<'_, P>, peer: &P, out: &mut Vec<Action<C, P>>) {
        let State::Racing {
            candidates, old, ..
        } = &mut self.state
        else {
            return;
        };
        candidates.retain(|p| p != peer);
        if candidates.is_empty() {
            let old = old.take();
            self.give_up(ctx, old, out);
        }
    }

    fn answer(&mut self, ctx: &Ctx<'_, P>, conn: C, answer: Answer, out: &mut Vec<Action<C, P>>) {
        let Some(link) = self.links.get_mut(&conn).filter(|l| l.pending_replies > 0) else {
            return;
        };
        link.pending_replies -= 1;
        if link.pending_replies > 0 {
            return;
        }
        let (bell, old) = match &self.state {
            State::Asking { bell, old, .. } if bell.conn == conn => (bell.clone(), old.clone()),
            // The answer to a changed interval or subnet list.
            State::Parked { bell, .. } if bell.conn == conn => (bell.clone(), None),
            // Awake by now: our `AWAKE` settles it.
            _ => return,
        };
        if answer == Answer::Refused {
            self.refused.insert(bell.peer);
            return self.race(ctx, old, out);
        }
        let Some(watch) = self.keepalive.held(link.interval, ctx.now) else {
            return;
        };
        out.extend(old.iter().map(|o| Action::Close(o.conn)));
        self.backoff = BACKOFF_START;
        self.state = State::Parked {
            bell,
            check: Check::Due(ctx.now + watch.check_after()),
        };
        link.watch = Some(watch);
    }

    fn pong(&mut self, ctx: &Ctx<'_, P>, conn: C, out: &mut Vec<Action<C, P>>) {
        if self.state == State::Awake {
            self.take_watch(conn);
            return;
        }
        let State::Parked {
            bell,
            check: check @ Check::Sent(_),
        } = &mut self.state
        else {
            return;
        };
        if bell.conn != conn {
            return;
        }
        let Some(watch) = self.links.get_mut(&conn).and_then(|l| l.watch.as_mut()) else {
            return;
        };
        let changed = self.keepalive.passed(watch, ctx.now);
        *check = Check::Due(ctx.now + watch.check_after());
        if changed {
            self.ask(conn, false, out);
        }
    }

    fn closed(&mut self, ctx: &Ctx<'_, P>, conn: C, dead: bool, out: &mut Vec<Action<C, P>>) {
        let watch = self.links.remove(&conn).and_then(|l| l.watch);
        match &mut self.state {
            State::Racing { old, .. } | State::Asking { old, .. }
                if old.as_ref().is_some_and(|o| o.conn == conn) =>
            {
                *old = None;
            }
            State::Asking { bell, old, .. } if bell.conn == conn => {
                // Else a relay that closes on `DORMANT` is redialled at once.
                self.refused.insert(bell.peer.clone());
                let old = old.take();
                self.race(ctx, old, out);
            }
            State::Parked { bell, .. } if bell.conn == conn => {
                if let Some(watch) = watch.filter(|_| dead) {
                    self.keepalive.lost(&watch, ctx.now);
                }
                self.race(ctx, None, out);
            }
            // We woke on a doorbell that had died unnoticed.
            State::Awake if dead => {
                if let Some(watch) = watch {
                    self.keepalive.lost(&watch, ctx.now);
                }
            }
            _ => {}
        }
    }

    fn timer(&mut self, ctx: &Ctx<'_, P>, out: &mut Vec<Action<C, P>>) {
        match &mut self.state {
            State::Awake | State::NoDoorbell { retry_at: None } => {}
            State::NoDoorbell { retry_at: Some(_) } => {
                self.refused.clear();
                self.race(ctx, None, out);
            }
            State::Racing { old, .. } | State::Asking { old, .. } => {
                let old = old.take();
                self.give_up(ctx, old, out);
            }
            State::Parked { bell, check } => match *check {
                Check::Due(_) => {
                    out.push(Action::Ping(bell.conn));
                    *check = Check::Sent(ctx.now + ctx.pong_timeout);
                }
                Check::Sent(_) => {
                    let conn = bell.conn;
                    if let Some(watch) = self.take_watch(conn) {
                        self.keepalive.lost(&watch, ctx.now);
                    }
                    self.race(ctx, None, out);
                }
            },
        }
    }
}

#[cfg(test)]
mod tests;
