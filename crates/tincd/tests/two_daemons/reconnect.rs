//! When a node that lost its peers dials again.

use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::thread;
use std::time::{Duration, Instant};

use super::common::node::Node;
use super::common::{TmpGuard, backoffs, poll_until, refusing_port};
use super::fd_tunnel::{mk_ipv4_pkt, sockpair_datagram, write_fd};

const SECOND: Duration = Duration::from_secs(1);
/// Only so that a broken daemon does not hang the test.
const LIMIT: Duration = Duration::from_mins(1);

struct Alice {
    node: Node,
    dev: OwnedFd,
}

impl Alice {
    fn start(tmp: &TmpGuard, conf: &str, peers: &[&Node]) -> Self {
        let (dev, daemon_end) = sockpair_datagram();
        let mut node = Node::new(tmp.path(), "alice", 0xAA)
            .subnet("10.0.0.1/32")
            .fd(daemon_end.as_raw_fd())
            .with_conf(conf);
        node.write_config_multi(peers, peers);
        node.start_with_fd(&daemon_end);
        Self { node, dev }
    }

    fn dials(&self, peer: &str) -> usize {
        let line = format!("Trying to connect to {peer} ");
        self.node.log().matches(&line).count()
    }

    /// The `n`th wait alice announces after failed dials, with a time
    /// shortly before it started.
    fn wait_number(&self, n: usize) -> (Instant, Duration) {
        let mut before = Instant::now();
        poll_until(LIMIT, || {
            let looked = Instant::now();
            let waits = backoffs(&self.node.log());
            if let Some(&secs) = waits.get(n - 1) {
                return Some((before, Duration::from_secs_f64(secs)));
            }
            before = looked;
            None
        })
    }

    fn send(&self) {
        let (alice, bob) = (Ipv4Addr::new(10, 0, 0, 1), Ipv4Addr::new(10, 0, 0, 2));
        write_fd(&self.dev, &mk_ipv4_pkt(alice.octets(), bob.octets(), b"x"));
    }
}

/// A peer that refuses every connection while the socket lives.
fn refusing(tmp: &TmpGuard, name: &str, seed: u8) -> (Node, socket2::Socket) {
    let (socket, port) = refusing_port();
    let mut node = Node::new(tmp.path(), name, seed);
    node.port = port;
    (node, socket)
}

/// While bob is there, the wait for carol grows. Once he is gone, carol is
/// tried early and no wait is longer than `PingInterval` for each of the
/// two.
#[test]
fn without_a_connection_no_long_waits() {
    let tmp = tmp!("cutoff");
    let (carol, _socket) = refusing(&tmp, "carol", 0xCC);
    let mut bob = Node::new(tmp.path(), "bob", 0xBB);
    bob.write_config(&Node::new(tmp.path(), "alice", 0xAA), false);
    bob.start();
    // A `PingTimeout` of 1 s would lose bob early on a busy machine.
    let conf = "PingInterval = 5\nPingTimeout = 5\n";
    let alice = Alice::start(&tmp, conf, &[&bob, &carol]);

    // Bob does not fail yet, so all waits are for carol. The third is 11 to
    // 15 s, an early dial comes within 5.
    let (since, wait) = alice.wait_number(3);
    let dials = alice.dials("carol");
    bob.stop();
    poll_until(LIMIT, || (alice.dials("carol") > dials).then_some(()));
    let waited = since.elapsed();
    assert!(waited + 2 * SECOND < wait, "{waited:?} of {wait:?}");

    // Bob's first two and carol's next, which would be 15 to 20 s.
    alice.wait_number(6);
    let waits = backoffs(&alice.node.log());
    let limited = 3.7..=10.0;
    assert!(waits[3..].iter().all(|w| limited.contains(w)), "{waits:?}");
}

/// Traffic that starts makes alice dial early, once.
#[test]
fn starting_traffic_dials_early() {
    let tmp = tmp!("demand");
    let (bob, _socket) = refusing(&tmp, "bob", 0xBB);
    let alice = Alice::start(&tmp, "", &[&bob]);
    let (since, wait) = alice.wait_number(3);
    let dials = alice.dials("bob");
    poll_until(LIMIT, || {
        alice.send();
        (alice.dials("bob") > dials).then_some(())
    });
    let waited = since.elapsed();
    assert!(waited + 2 * SECOND < wait, "{waited:?} of {wait:?}");

    // The next wait is 15 to 20 s. The same traffic going on does not cut it
    // to 5.
    alice.wait_number(4);
    let end = Instant::now() + 7 * SECOND;
    while Instant::now() < end {
        alice.send();
        thread::sleep(SECOND / 2);
    }
    assert_eq!(alice.dials("bob"), dials + 1);
}
