//! The scenarios of the design's model, as steps of the state machine.

use super::*;

type A = Action<u32, &'static str>;
type E = Event<u32, &'static str>;

const PONG: Duration = Duration::from_secs(5);

fn bell(conn: u32, peer: &'static str) -> Bell<u32, &'static str> {
    Bell { conn, peer }
}

fn dials(peers: &[&'static str]) -> Vec<A> {
    peers.iter().map(|p| Action::Dial(*p)).collect()
}

fn ask(conn: u32, secs: u32, with_ack: bool) -> A {
    Action::Ask {
        conn,
        secs,
        with_ack,
    }
}

fn held(conn: u32) -> E {
    Event::Answer {
        conn,
        answer: Answer::Held,
    }
}

fn refused(conn: u32) -> E {
    Event::Answer {
        conn,
        answer: Answer::Refused,
    }
}

/// A sleeper with `ConnectTo` r1 and r2, both known to hold doorbells.
struct Rig {
    s: Sleeper<u32, &'static str>,
    now: Instant,
    peers: Vec<&'static str>,
    jitter: f64,
}

impl Rig {
    fn new() -> Self {
        let now = Instant::now();
        let mut s = Sleeper::new(Keepalive::new(None), now);
        s.learn("r1", true);
        s.learn("r2", true);
        Self {
            s,
            now,
            peers: vec!["r1", "r2"],
            jitter: 1.0,
        }
    }

    fn step(&mut self, event: E) -> Vec<A> {
        let ctx = Ctx {
            now: self.now,
            peers: &self.peers,
            jitter: self.jitter,
            pong_timeout: PONG,
        };
        self.s.step(&ctx, event)
    }

    fn after(&mut self, secs: u64, event: E) -> Vec<A> {
        self.now += Duration::from_secs(secs);
        self.step(event)
    }

    /// From any searching state to parked on `conn` at `peer`.
    fn park(&mut self, conn: u32, peer: &'static str) {
        if !matches!(self.s.state(), State::Racing { .. }) {
            self.step(Event::Timer);
        }
        self.step(Event::Ack(bell(conn, peer)));
        self.step(held(conn));
        assert!(self.parked_at(conn), "{:?}", self.s.state());
    }

    fn parked_at(&self, conn: u32) -> bool {
        matches!(self.s.state(), State::Parked { bell, .. } if bell.conn == conn)
    }

    fn retry_in(&self) -> Option<u64> {
        match self.s.state() {
            State::NoDoorbell { retry_at } => {
                retry_at.map(|at| at.duration_since(self.now).as_secs())
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn starts_asleep_and_parks_at_the_first_capable_ack() {
    let mut r = Rig::new();
    assert!(r.s.asleep());
    assert_eq!(r.s.deadline(), Some(r.now), "the first search is due");
    let mut want = vec![Action::CloseAllBut(vec![])];
    want.extend(dials(&["r1", "r2"]));
    assert_eq!(r.step(Event::Timer), want);
    assert_eq!(r.s.deadline(), Some(r.now + DEADLINE));

    // Our ACK goes out with the DORMANT, and the other dial is closed.
    assert_eq!(
        r.step(Event::Ack(bell(1, "r1"))),
        [ask(1, 810, true), Action::CloseAllBut(vec![1])]
    );
    assert_eq!(r.s.deadline(), Some(r.now + DEADLINE));
    assert_eq!(r.step(held(1)), []);
    assert!(r.parked_at(1));
    // We check first, the relay at 1.5 times the interval.
    assert_eq!(r.s.deadline(), Some(r.now + Duration::from_secs(540)));
}

#[test]
fn only_an_ack_with_the_bit_makes_a_peer_capable() {
    let mut r = Rig::new();
    r.s = Sleeper::new(Keepalive::new(None), r.now);
    // Nothing known: both are dialled, none is asked blindly.
    assert_eq!(r.step(Event::Timer)[1..], dials(&["r1", "r2"]));
    r.s.learn("r1", false);
    assert_eq!(r.step(Event::Ack(bell(1, "r1"))), [Action::Close(1)]);
    assert!(matches!(r.s.state(), State::Racing { candidates, .. } if candidates == &["r2"]));
    assert_eq!(
        r.step(Event::DialFailed("r2")),
        [Action::CloseAllBut(vec![])]
    );
    assert_eq!(r.retry_in(), Some(5));

    // r1 is not dialled again. Once r2 says no as well, nothing is.
    assert_eq!(r.after(5, Event::Timer)[1..], dials(&["r2"]));
    r.s.learn("r2", false);
    r.step(Event::Ack(bell(2, "r2")));
    assert_eq!(r.retry_in(), None);
    assert_eq!(r.s.deadline(), None);
    assert_eq!(r.step(Event::Check), []);
}

#[test]
fn going_idle_asks_an_active_capable_peer() {
    let mut r = Rig::new();
    r.s.learn("r1", false);
    r.step(Event::Traffic);
    assert!(!r.s.asleep());
    let active = vec![bell(1, "r1"), bell(2, "r2"), bell(3, "unknown")];
    assert_eq!(
        r.step(Event::Idle { active }),
        [ask(2, 810, false), Action::CloseAllBut(vec![2])]
    );

    // Without one everything is closed and the capable peers race.
    let mut r = Rig::new();
    r.step(Event::Traffic);
    let active = vec![bell(3, "unknown")];
    let mut want = vec![Action::CloseAllBut(vec![])];
    want.extend(dials(&["r1", "r2"]));
    assert_eq!(r.step(Event::Idle { active }), want);
}

/// Wake and sleep again before the first answer came: that answer is
/// not about the second `DORMANT`.
#[test]
fn only_the_last_reply_counts() {
    let mut r = Rig::new();
    r.step(Event::Timer);
    r.step(Event::Ack(bell(1, "r1")));
    assert_eq!(
        r.step(Event::Traffic),
        [Action::CloseAllBut(vec![1]), Action::Awake(1)]
    );
    let active = vec![bell(1, "r1")];
    r.step(Event::Idle { active });
    assert_eq!(r.step(held(1)), []);
    assert!(matches!(r.s.state(), State::Asking { .. }), "stale answer");
    let mut want = vec![Action::CloseAllBut(vec![])];
    want.extend(dials(&["r2"]));
    assert_eq!(r.step(refused(1)), want);

    // Awake, an answer changes nothing.
    let mut r = Rig::new();
    r.step(Event::Timer);
    r.step(Event::Ack(bell(1, "r1")));
    r.step(Event::Traffic);
    assert_eq!(r.step(refused(1)), []);
    assert_eq!(r.s.state(), &State::Awake);
}

#[test]
fn refusal_moves_on_and_a_retry_forgets_it() {
    let mut r = Rig::new();
    r.step(Event::Timer);
    r.step(Event::Ack(bell(1, "r1")));
    let mut want = vec![Action::CloseAllBut(vec![])];
    want.extend(dials(&["r2"]));
    assert_eq!(r.step(refused(1)), want);
    r.step(Event::DialFailed("r2"));
    assert_eq!(r.retry_in(), Some(5));
    assert_eq!(r.after(5, Event::Timer)[1..], dials(&["r1", "r2"]));
}

#[test]
fn stalled_race_and_unanswered_ask_end_at_the_deadline() {
    let mut r = Rig::new();
    r.step(Event::Timer);
    assert_eq!(r.after(10, Event::Timer), [Action::CloseAllBut(vec![])]);
    assert_eq!(r.retry_in(), Some(5));

    r.after(5, Event::Timer);
    r.step(Event::Ack(bell(1, "r1")));
    assert_eq!(r.after(10, Event::Timer), [Action::CloseAllBut(vec![])]);
    // The backoff doubles, with the jitter applied to each delay.
    assert_eq!(r.retry_in(), Some(10));
    r.jitter = 1.5;
    for want in [30, 60, 120, 240, 450, 450] {
        r.after(1000, Event::Timer);
        r.after(10, Event::Timer);
        assert_eq!(r.retry_in(), Some(want));
    }
    // A network change starts it over.
    r.jitter = 0.5;
    r.step(Event::NetworkChanged(None));
    r.after(10, Event::Timer);
    assert_eq!(r.retry_in(), Some(2));
}

#[test]
fn check_pings_and_a_missing_pong_loses_the_doorbell() {
    let mut r = Rig::new();
    r.park(1, "r1");
    assert_eq!(r.s.next_check(r.now), Some(Duration::from_secs(540)));
    assert_eq!(r.after(540, Event::Timer), [Action::Ping(1)]);
    assert_eq!(r.s.deadline(), Some(r.now + PONG));
    assert_eq!(r.after(1, Event::Pong(1)), []);
    assert_eq!(r.s.deadline(), Some(r.now + Duration::from_secs(540)));

    // `REQ_KEEPALIVE` runs the check now, once.
    assert_eq!(r.after(60, Event::Check), [Action::Ping(1)]);
    assert_eq!(r.step(Event::Check), []);
    assert_eq!(r.s.next_check(r.now), Some(Duration::from_secs(540)));

    // No PONG: raced for at once, also at the relay that held it.
    let mut want = vec![Action::CloseAllBut(vec![])];
    want.extend(dials(&["r1", "r2"]));
    assert_eq!(r.after(5, Event::Timer), want);
}

/// The first check finds the doorbell dead: the next one is asked for
/// with a shorter interval. A FIN from the relay says nothing.
#[test]
fn loss_at_the_first_check_shrinks_the_interval() {
    let mut r = Rig::new();
    r.park(1, "r1");
    r.step(Event::Closed {
        conn: 1,
        dead: false,
    });
    assert_eq!(r.step(Event::Ack(bell(2, "r1")))[0], ask(2, 810, true));
    r.step(held(2));

    r.after(540, Event::Timer);
    r.after(5, Event::Timer);
    assert_eq!(r.step(Event::Ack(bell(3, "r1")))[0], ask(3, 240, true));
    r.step(held(3));
    // A reset once the relay has probed.
    let reset = Event::Closed {
        conn: 3,
        dead: true,
    };
    r.after(240, reset);
    assert_eq!(r.step(Event::Ack(bell(4, "r1")))[0], ask(4, 168, true));
}

/// After three checks a longer interval is asked for on the held
/// connection. A relay that cannot apply it refuses and is left.
#[test]
fn grown_interval_is_asked_again_on_the_doorbell() {
    let mut r = Rig::new();
    r.park(1, "r1");
    for _ in 0..2 {
        r.after(540, Event::Timer);
        assert_eq!(r.after(1, Event::Pong(1)), []);
    }
    r.after(540, Event::Timer);
    assert_eq!(r.after(1, Event::Pong(1)), [ask(1, 1215, false)]);
    // Until the relay confirms, it probes at the old interval.
    assert_eq!(r.s.deadline(), Some(r.now + Duration::from_secs(540)));
    assert_eq!(r.step(held(1)), []);
    assert!(r.parked_at(1));
    assert_eq!(r.s.deadline(), Some(r.now + Duration::from_secs(810)));

    for _ in 0..3 {
        r.after(810, Event::Timer);
        r.after(1, Event::Pong(1));
    }
    assert_eq!(r.step(refused(1))[1..], dials(&["r2"]));
}

#[test]
fn network_change_keeps_the_old_doorbell_until_the_new_is_held() {
    let mut r = Rig::new();
    r.park(1, "r1");
    let mut want = vec![Action::CloseAllBut(vec![1])];
    want.extend(dials(&["r1", "r2"]));
    assert_eq!(r.step(Event::NetworkChanged(Some("lte".into()))), want);
    // Also when the new one is at the relay that holds the old one.
    assert_eq!(
        r.step(Event::Ack(bell(2, "r1"))),
        [ask(2, 810, true), Action::CloseAllBut(vec![1, 2])]
    );
    assert_eq!(r.step(held(2)), [Action::Close(1)]);
    assert!(r.parked_at(2));
}

#[test]
fn old_doorbell_still_rings_during_the_search() {
    // Racing: AWAKE goes out on the old doorbell itself.
    let mut r = Rig::new();
    r.park(1, "r1");
    r.step(Event::NetworkChanged(None));
    assert_eq!(r.step(Event::Rung(7)), [], "not our doorbell");
    assert_eq!(
        r.step(Event::Rung(1)),
        [Action::CloseAllBut(vec![1]), Action::Awake(1)]
    );
    assert_eq!(r.step(Event::Rung(1)), [], "the repeat finds us awake");

    // Asking: on the connection being asked, the old one is closed.
    let mut r = Rig::new();
    r.park(1, "r1");
    r.step(Event::NetworkChanged(None));
    r.step(Event::Ack(bell(2, "r2")));
    assert_eq!(
        r.step(Event::Rung(1)),
        [Action::CloseAllBut(vec![2]), Action::Awake(2)]
    );
}

#[test]
fn failed_move_returns_to_the_old_doorbell_and_checks_it() {
    let mut r = Rig::new();
    r.park(1, "r1");
    r.step(Event::NetworkChanged(None));
    r.step(Event::DialFailed("r1"));
    assert_eq!(
        r.step(Event::DialFailed("r2")),
        [Action::CloseAllBut(vec![1])]
    );
    assert!(r.parked_at(1));
    assert_eq!(r.s.deadline(), Some(r.now));
    assert_eq!(r.step(Event::Timer), [Action::Ping(1)]);
    // Dead on a network that changed: the interval is not blamed.
    r.after(5, Event::Timer);
    assert_eq!(r.step(Event::Ack(bell(2, "r1")))[0], ask(2, 810, true));
}

/// A `DORMANT` reply from the old network does not move the check.
#[test]
fn late_dormant_reply_keeps_the_check() {
    let mut r = Rig::new();
    r.park(1, "r1");
    for _ in 0..2 {
        r.after(540, Event::Timer);
        r.after(1, Event::Pong(1));
    }
    r.after(540, Event::Timer);
    assert_eq!(r.after(1, Event::Pong(1)), [ask(1, 1215, false)]);
    r.step(Event::NetworkChanged(Some("home".into())));
    r.step(Event::DialFailed("r1"));
    r.step(Event::DialFailed("r2"));
    assert_eq!(r.step(held(1)), []);
    assert_eq!(r.s.deadline(), Some(r.now));
    assert_eq!(r.step(Event::Timer), [Action::Ping(1)]);
    assert_eq!(r.after(1, Event::Pong(1)), [ask(1, 810, false)]);
}

/// The old doorbell is still probed at the interval of the network it
/// was asked on. Its first check asks for the new network's.
#[test]
fn old_doorbell_kept_on_a_new_network_is_asked_again() {
    let mut r = Rig::new();
    r.park(1, "r1");
    // Lost at the first check: 240 s from now on.
    r.after(540, Event::Timer);
    r.after(5, Event::Timer);
    r.step(Event::Ack(bell(2, "r1")));
    r.step(held(2));
    assert!(r.parked_at(2));

    r.step(Event::NetworkChanged(Some("home".into())));
    r.step(Event::DialFailed("r1"));
    r.step(Event::DialFailed("r2"));
    assert_eq!(r.step(Event::Timer), [Action::Ping(2)]);
    assert_eq!(r.after(1, Event::Pong(2)), [ask(2, 810, false)]);
    assert_eq!(r.step(held(2)), []);
    assert_eq!(r.s.deadline(), Some(r.now + Duration::from_secs(540)));
}

/// Two network changes, the second while asking on a redial of the
/// same relay, then a packet: `AWAKE` on the old doorbell.
#[test]
fn two_network_changes_then_a_wake() {
    let mut r = Rig::new();
    r.park(1, "r1");
    r.step(Event::NetworkChanged(None));
    r.step(Event::Ack(bell(2, "r1")));
    assert_eq!(
        r.step(Event::NetworkChanged(None))[0],
        Action::CloseAllBut(vec![1])
    );
    assert_eq!(
        r.step(Event::Traffic),
        [Action::CloseAllBut(vec![1]), Action::Awake(1)]
    );
}

/// The relay closed the old doorbell when it took the new connection.
/// A timeout on the new one must not fall back to it.
#[test]
fn closed_old_doorbell_is_not_returned_to() {
    let mut r = Rig::new();
    r.park(1, "r1");
    r.step(Event::NetworkChanged(None));
    r.step(Event::Ack(bell(2, "r1")));
    assert_eq!(
        r.step(Event::Closed {
            conn: 1,
            dead: false
        }),
        []
    );
    r.after(10, Event::Timer);
    assert_eq!(r.retry_in(), Some(5));

    // Neither is a relay asked again at once that closes when asked.
    r.after(5, Event::Timer);
    r.step(Event::Ack(bell(3, "r1")));
    let closed = Event::Closed {
        conn: 3,
        dead: false,
    };
    assert_eq!(r.step(closed)[1..], dials(&["r2"]));
}

#[test]
fn doorbell_lost_to_a_network_change_while_awake_blames_nothing() {
    let mut r = Rig::new();
    r.park(1, "r1");
    r.after(600, Event::Traffic);
    r.step(Event::NetworkChanged(None));
    r.step(Event::Closed {
        conn: 1,
        dead: true,
    });
    let active = vec![bell(2, "r1")];
    assert_eq!(r.step(Event::Idle { active })[0], ask(2, 810, false));
}

/// A packet from the device wakes onto the doorbell unchecked. If it
/// turns out dead its interval is blamed, unless a `PONG` came first.
#[test]
fn doorbell_found_dead_on_waking_shrinks_the_interval() {
    let dead = |conn| Event::Closed { conn, dead: true };
    let mut r = Rig::new();
    r.park(1, "r1");
    r.after(600, Event::Traffic);
    r.step(Event::Pong(1));
    r.step(dead(1));
    assert_eq!(
        r.step(Event::Idle {
            active: vec![bell(2, "r1")]
        })[0],
        ask(2, 810, false)
    );
    r.step(held(2));

    r.after(600, Event::Traffic);
    r.step(dead(2));
    assert_eq!(
        r.step(Event::Idle {
            active: vec![bell(3, "r1")]
        })[0],
        ask(3, 240, false)
    );
}
