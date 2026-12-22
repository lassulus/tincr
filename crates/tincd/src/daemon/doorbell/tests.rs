use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;

use slotmap::SlotMap;

use super::*;

fn conns(n: usize) -> Vec<ConnId> {
    let mut map: SlotMap<ConnId, ()> = SlotMap::with_key();
    (0..n).map(|_| map.insert(())).collect()
}

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

/// The cap counts sleepers, not connections: a held sleeper that
/// comes back on a new connection is not refused by a full relay.
#[test]
fn cap_counts_distinct_sleepers() {
    let c = conns(MAX_SLEEPERS + 1);
    let now = Instant::now();
    let mut d = Doorbells::default();
    for (i, conn) in c[..MAX_SLEEPERS].iter().enumerate() {
        let name = format!("s{i}");
        assert!(d.admits(&name));
        assert_eq!(d.insert(&name, *conn, now), Parked::New);
    }
    assert!(!d.admits("late"));
    assert!(d.admits("s0"));
    let moved = Parked::Moved {
        old: c[0],
        rung: false,
    };
    assert_eq!(d.insert("s0", c[MAX_SLEEPERS], now), moved);
    assert_eq!(d.sleepers.len(), MAX_SLEEPERS);
}

/// `WAKE` goes out with the first packet and again only after
/// `WAKE_REPEAT`. The repeats do not move the cutoff.
#[test]
fn repeats_do_not_restart_the_cutoff() {
    let c = conns(1);
    let t0 = Instant::now();
    let mut d = Doorbells::default();
    d.insert("a", c[0], t0);
    assert_eq!(d.ring("a", t0), Some(c[0]));
    assert_eq!(d.ring("a", t0 + secs(1)), None);
    assert_eq!(d.ring("a", t0 + secs(3)), Some(c[0]));
    assert_eq!(d.ring("a", t0 + secs(5)), None);
    assert_eq!(d.ring("a", t0 + secs(9)), Some(c[0]));
    assert_eq!(d.overdue(t0 + secs(9)), Vec::new());
    assert_eq!(d.next_deadline(), Some(t0 + WAKE_CUTOFF));
    assert_eq!(d.overdue(t0 + WAKE_CUTOFF), vec![c[0]]);
    assert_eq!(d.ring("nobody", t0), None);
}

/// A sleeper that is not rung has no cutoff.
#[test]
fn no_cutoff_without_wake() {
    let c = conns(1);
    let t0 = Instant::now();
    let mut d = Doorbells::default();
    d.insert("a", c[0], t0);
    assert_eq!(d.overdue(t0 + secs(3600)), Vec::new());
    assert_eq!(d.next_deadline(), None);
}

/// A newer connection of a rung sleeper is rung at once and inherits
/// the time already run. Asking again on the held connection is not a
/// replacement.
#[test]
fn replacement_inherits_the_ring() {
    let c = conns(2);
    let t0 = Instant::now();
    let mut d = Doorbells::default();
    d.insert("a", c[0], t0);
    assert_eq!(d.insert("a", c[0], t0), Parked::Same);
    d.ring("a", t0);
    assert_eq!(d.insert("a", c[0], t0 + secs(1)), Parked::Same);
    let moved = Parked::Moved {
        old: c[0],
        rung: true,
    };
    assert_eq!(d.insert("a", c[1], t0 + secs(8)), moved);
    // Rung at 8 s by the replacement, so the next packet does not ring.
    assert_eq!(d.ring("a", t0 + secs(9)), None);
    assert_eq!(d.overdue(t0 + WAKE_CUTOFF), vec![c[1]]);
}

#[test]
fn hold_queue_is_bounded_per_sleeper() {
    let now = Instant::now();
    let mut d = Doorbells::default();
    for _ in 0..HOLD_PACKETS {
        assert!(d.hold("a", &[0; 60], None, now));
    }
    assert!(!d.hold("a", &[0; 60], None, now));
    assert!(d.hold("b", &[0; 1500], None, now));
    let big = vec![0; HOLD_BYTES];
    assert!(!d.hold("b", &big, None, now));
    assert_eq!(d.next_deadline(), Some(now + RELAY_HOLD));
}

#[test]
fn dormant_arguments() {
    let interval = |body: &[u8]| parse_dormant(body).map(|(secs, _)| secs);
    assert_eq!(interval(b"66").unwrap(), KEEPALIVE_DEFAULT);
    assert_eq!(interval(b"66 300").unwrap(), 300);
    assert_eq!(interval(b"66 1").unwrap(), KEEPALIVE_MIN);
    assert_eq!(interval(b"66 0").unwrap(), KEEPALIVE_MIN);
    assert_eq!(interval(b"66 999999").unwrap(), KEEPALIVE_MAX);
    assert!(interval(b"66 soon").is_none());
    assert!(interval(b"66 -5").is_none());

    let (_, subnets) = parse_dormant(b"66 300 10.0.0.1 fd00::/64#5 10.0.0.1").unwrap();
    let want = ["10.0.0.1/32#10", "fd00::/64#5"].map(|s| s.parse().unwrap());
    assert_eq!(subnets, HashSet::from(want));
    // One bad entry spoils the list.
    assert!(parse_dormant(b"66 300 10.0.0.1 10.0.0.0/99").is_none());
    assert!(parse_dormant(b"66 300 \xff").is_none());
}

/// The kernel takes the interval the sleeper asked for, then 5 probes
/// 15 s apart.
#[test]
fn keepalive_is_set_on_a_tcp_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    set_keepalive(&stream, 300).unwrap();
    let sock = SockRef::from(&stream);
    assert!(sock.keepalive().unwrap());
    assert_eq!(sock.tcp_keepalive_time().unwrap(), secs(300));
    assert_eq!(sock.tcp_keepalive_interval().unwrap(), secs(15));
    assert_eq!(sock.tcp_keepalive_retries().unwrap(), 5);
    // A second `DORMANT` changes the interval.
    set_keepalive(&stream, 60).unwrap();
    assert_eq!(sock.tcp_keepalive_time().unwrap(), secs(60));
}

/// `Proxy = exec` hands us a socketpair. Nothing can probe it, so the
/// relay must be told to refuse.
#[test]
fn keepalive_fails_without_a_tcp_socket() {
    let (a, _b) = UnixStream::pair().unwrap();
    assert!(set_keepalive(&a, 300).is_err());
}
