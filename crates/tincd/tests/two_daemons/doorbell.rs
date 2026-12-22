//! Doorbell relay (`docs/design/ondemand.md`): one real `tincd` as the
//! relay, and this process as the sleepers, speaking the meta protocol
//! by hand so every step of the relay's side can be placed. Real
//! sleepers are in `netns/doorbell.rs`.

use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use tinc_crypto::sign::SigningKey;
use tinc_sptps::{Framing, Output, Role, Sptps};

use super::common::node::{Node, has_active_peer, has_subnet};
use super::common::{NoRng, TmpGuard, is_timeout, poll_until, read_line_unbuffered};
use super::fd_tunnel::{mk_ipv4_pkt, read_fd_nb, sockpair_datagram, write_fd};

/// `dump connections` status bit of a held doorbell.
const HELD: u32 = 1 << 20;
/// `ConnOptions::DOORBELL` in the relay's `ACK`.
const OPTION_DOORBELL: u32 = 0x0080_0000;
/// Our `ACK`: UDP port 0, weight 1, PMTU | CLAMP, protocol minor 7.
const ACK: &str = "4 0 1 700000c";
const SECOND: Duration = Duration::from_secs(1);

/// One meta connection to the relay, past the SPTPS handshake.
struct Peer {
    name: String,
    subnets: Vec<String>,
    stream: TcpStream,
    sptps: Sptps,
    pending: Vec<u8>,
    inbox: VecDeque<Vec<u8>>,
    closed: bool,
    /// Options of the relay's `ACK`.
    relay_options: u32,
}

impl Peer {
    /// Dial the relay as `me`.
    fn dial(relay: &Node, me: &Node) -> Self {
        let stream = TcpStream::connect(relay.tcp_addr()).expect("TCP connect");
        Self::handshake(relay, me, stream, Role::Initiator)
    }

    fn handshake(relay: &Node, me: &Node, stream: TcpStream, role: Role) -> Self {
        stream.set_read_timeout(Some(5 * SECOND)).unwrap();
        writeln!(&stream, "0 {} 17.7", me.name).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&read_line_unbuffered(&stream)),
            format!("0 {} 17.7\n", relay.name)
        );
        // The label names the initiator first and ends in a NUL.
        let (first, second) = match role {
            Role::Initiator => (&me.name, &relay.name),
            Role::Responder => (&relay.name, &me.name),
        };
        let label = format!("tinc TCP key expansion {first} {second}\0");
        let (sptps, init) = Sptps::start(
            role,
            Framing::Stream,
            SigningKey::from_seed(&me.seed),
            relay.pubkey(),
            label.into_bytes(),
            0,
            &mut tinc_crypto::os_rng(),
        );
        for output in init {
            if let Output::Wire { bytes, .. } = output {
                (&stream).write_all(&bytes).expect("send KEX");
            }
        }
        let mut peer = Self {
            name: me.name.clone(),
            subnets: me.subnets.clone(),
            stream,
            sptps,
            pending: Vec::new(),
            inbox: VecDeque::new(),
            closed: false,
            relay_options: 0,
        };
        // The first record after the handshake is the relay's ACK.
        let ack = peer.expect(|f| f[0] == "4");
        peer.relay_options = u32::from_str_radix(ack.split(' ').nth(3).unwrap(), 16).unwrap();
        peer
    }

    fn send(&mut self, lines: &[&str]) {
        let mut wire = Vec::new();
        for line in lines {
            let record = format!("{line}\n");
            for output in self.sptps.send_record(0, record.as_bytes()).unwrap() {
                if let Output::Wire { bytes, .. } = output {
                    wire.extend_from_slice(&bytes);
                }
            }
        }
        (&self.stream).write_all(&wire).expect("send");
    }

    /// `DORMANT` right before our `ACK`, as a sleeper that dials for a
    /// doorbell sends them.
    fn ask(&mut self, secs: u32) {
        self.send(&[&self.dormant(secs), ACK]);
    }

    fn dormant(&self, secs: u32) -> String {
        format!("66 {secs} {}", self.subnets.join(" "))
    }

    /// Become an ordinary active peer: `ACK` plus the reverse edge a
    /// real node would announce.
    fn activate(&mut self) {
        let edge = self.edge();
        self.send(&[ACK, &edge]);
    }

    fn edge(&self) -> String {
        let nonce = u32::from_ne_bytes(*b"edge") ^ u32::from(self.name.as_bytes()[0]);
        format!("12 {nonce:x} {} relay 127.0.0.1 655 700000c 1", self.name)
    }

    /// Next record, or `None` after `timeout` or once the relay closed.
    fn recv(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 4096];
        loop {
            if let Some(record) = self.inbox.pop_front() {
                return Some(record);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if self.closed || left.is_zero() {
                return None;
            }
            self.stream.set_read_timeout(Some(left)).unwrap();
            match (&self.stream).read(&mut buf) {
                Ok(0) => self.closed = true,
                Ok(n) => {
                    self.pending.extend_from_slice(&buf[..n]);
                    self.decode();
                }
                Err(e) if is_timeout(&e) => return None,
                Err(_) => self.closed = true,
            }
        }
    }

    fn decode(&mut self) {
        while !self.pending.is_empty() {
            let (n, outputs) = self
                .sptps
                .receive(&self.pending, &mut NoRng)
                .expect("SPTPS receive");
            if n == 0 {
                break;
            }
            self.pending.drain(..n);
            for output in outputs {
                match output {
                    Output::Wire { bytes, .. } => {
                        (&self.stream).write_all(&bytes).expect("send handshake");
                    }
                    Output::Record { bytes, .. } => self.inbox.push_back(bytes),
                    Output::HandshakeDone => {}
                }
            }
        }
    }

    /// Text records until quiet for `quiet`.
    fn lines(&mut self, quiet: Duration) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(record) = self.recv(quiet) {
            lines.push(String::from_utf8_lossy(&record).trim_end().to_owned());
        }
        lines
    }

    /// The next line whose space-separated fields satisfy `want`.
    /// Everything before it is dropped.
    fn expect(&mut self, want: impl Fn(&[&str]) -> bool) -> String {
        let deadline = Instant::now() + 5 * SECOND;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let record = self
                .recv(left)
                .unwrap_or_else(|| panic!("{}: expected record did not arrive", self.name));
            let line = String::from_utf8_lossy(&record).trim_end().to_owned();
            if want(&line.split(' ').collect::<Vec<_>>()) {
                return line;
            }
        }
    }

    /// The relay's answer to a `DORMANT`.
    fn answer(&mut self) -> String {
        self.expect(|f| f[0] == "66")
    }

    /// `ADD_SUBNET` (10) or `DEL_SUBNET` (11) for `subnet` of `owner`.
    fn expect_subnet(&mut self, request: &str, owner: &str, subnet: &str) {
        self.expect(|f| f.len() == 4 && f[0] == request && f[2] == owner && f[3] == subnet);
    }

    /// True once the relay closed the connection.
    fn wait_closed(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.closed && Instant::now() < deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            let _ = self.recv(left);
        }
        self.closed
    }
}

/// A sleeper's identity. The relay learns `subnets` from `DORMANT`.
fn sleeper(tmp: &TmpGuard, name: &str, seed: u8, subnets: &[&str]) -> Node {
    let mut node = Node::new(tmp.path(), name, seed);
    for subnet in subnets {
        node = node.subnet(subnet);
    }
    node
}

struct Rig {
    relay: Node,
    /// The relay's device: what we write, its kernel "sends".
    dev: OwnedFd,
    /// An awake peer that sees the relay's gossip.
    watcher: Peer,
}

/// A router-mode relay `10.9.0.1` that knows `peers` and has
/// `ConnectTo` for each of `dial`.
fn rig(tmp: &TmpGuard, peers: &[&Node], dial: &[&Node], conf: &str) -> Rig {
    let (dev, daemon_end) = sockpair_datagram();
    let watcher = sleeper(tmp, "watcher", 0xE2, &[]);
    let mut relay = Node::new(tmp.path(), "relay", 0xE1)
        .fd(daemon_end.as_raw_fd())
        .subnet("10.9.0.1/32")
        .with_conf(conf)
        // Longer than any step here, shorter than the waits that show a
        // held connection is exempt from it.
        .with_conf("PingTimeout = 3\nMaxConnectionBurst = 1000\n");
    let mut all: Vec<&Node> = peers.to_vec();
    all.push(&watcher);
    relay.write_config_multi(&all, dial);
    relay.start_with_fd(&daemon_end);
    let mut watcher = Peer::dial(&relay, &watcher);
    watcher.activate();
    relay.wait_for_peer("watcher", true, 5 * SECOND);
    let _ = watcher.lines(Duration::from_millis(200));
    Rig {
        relay,
        dev,
        watcher,
    }
}

impl Rig {
    /// A packet from the relay's own kernel to `dst`.
    fn send_to(&self, dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let packet = mk_ipv4_pkt([10, 9, 0, 1], dst, payload);
        write_fd(&self.dev, &packet);
        packet
    }

    /// Status word of every connection to `peer`.
    fn status(&self, peer: &str) -> Vec<u32> {
        let rows = self.relay.ctl().dump(6);
        rows.iter()
            .filter_map(|row| {
                let mut fields = row.strip_prefix("18 6 ")?.split_whitespace();
                (fields.next() == Some(peer))
                    .then(|| u32::from_str_radix(fields.last()?, 16).ok())
                    .flatten()
            })
            .collect()
    }

    fn held(&self, peer: &str) -> bool {
        self.status(peer).iter().any(|s| s & HELD != 0)
    }

    fn stands_in(&self, subnet: &str) -> bool {
        has_subnet(&self.relay.ctl().dump(5), subnet, "relay")
    }
}

fn is_wake(line: &str) -> bool {
    line == "67"
}

/// A sleeper that asks before its `ACK` is held and never active. Its
/// subnet shows up as the relay's at weight + 1000, in `dump subnets`
/// and in gossip, and goes away with the connection. The held
/// connection is neither pinged nor timed out.
#[test]
fn hold_announces_stand_in() {
    let tmp = TmpGuard::new("doorbell", "hold");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    assert_ne!(rig.watcher.relay_options & OPTION_DOORBELL, 0);

    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");
    assert!(rig.stands_in("10.9.0.2#1010"));
    assert!(rig.held("alice"));
    assert!(!has_active_peer(&rig.relay.ctl().dump(6), "alice"));

    // Past PingTimeout: no PING, no authentication timeout, no edge.
    let seen = a.lines(4 * SECOND);
    assert_eq!(seen, Vec::<String>::new(), "relay talked to a sleeper");
    assert!(rig.held("alice"));
    let gossip = rig.watcher.lines(Duration::from_millis(100));
    assert!(
        !gossip.iter().any(|l| l.contains(" relay alice ")),
        "edge to a sleeper: {gossip:?}"
    );

    drop(a);
    rig.watcher.expect_subnet("11", "relay", "10.9.0.2#1010");
    assert!(!rig.stands_in("10.9.0.2#1010"));
    assert_eq!(rig.status("alice"), Vec::<u32>::new());
}

/// Peers echo our stand-in back with every new connection. That must
/// not be answered with `DEL_SUBNET`, and a peer that tells us to drop
/// it is corrected like for any subnet of ours.
#[test]
fn echoed_stand_in_is_not_withdrawn() {
    let tmp = TmpGuard::new("doorbell", "echo");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");

    rig.watcher.send(&["10 e0e0e0e0 relay 10.9.0.2/32#1010"]);
    let reply = rig.watcher.lines(Duration::from_millis(300));
    assert_eq!(reply, Vec::<String>::new());
    assert!(rig.stands_in("10.9.0.2#1010"));

    rig.watcher.send(&["11 e1e1e1e1 relay 10.9.0.2/32#1010"]);
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");

    // A subnet we stand in for at no weight is still not ours.
    rig.watcher.send(&["10 e2e2e2e2 relay 10.9.0.2/32#10"]);
    rig.watcher.expect_subnet("11", "relay", "10.9.0.2");
}

/// The relay stands in for what the last `DORMANT` lists and nothing
/// else. Gossip on a doorbell is ignored. Only differences are announced.
#[test]
fn stand_ins_are_what_dormant_lists() {
    let tmp = TmpGuard::new("doorbell", "list");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32", "10.9.0.3/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert_eq!(gossip.len(), 2, "{gossip:?}");
    assert!(rig.stands_in("10.9.0.2#1010") && rig.stands_in("10.9.0.3#1010"));

    a.send(&["10 abababab alice 10.9.0.88/32#5"]);
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert_eq!(gossip, Vec::<String>::new());

    a.send(&["66 300 10.9.0.3/32 10.9.0.4/32"]);
    assert_eq!(a.answer(), "66 0 300");
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    let changes: Vec<&str> = gossip
        .iter()
        .map(|l| l.split_once(" relay ").unwrap().1)
        .collect();
    assert_eq!(changes, ["10.9.0.4#1010", "10.9.0.2#1010"], "{gossip:?}");
}

/// `StrictSubnets`: the relay's hosts/ file bounds what it stands in for.
#[test]
fn strict_relay_stands_in_for_granted_subnets_only() {
    let tmp = TmpGuard::new("doorbell", "strict");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32", "10.9.0.3/32"])
        .with_host_conf("Subnet = 10.9.0.2/32\n");
    let rig = rig(&tmp, &[&alice], &[], "StrictSubnets = yes\n");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");
    assert!(rig.stands_in("10.9.0.2#1010"));
    assert!(!rig.stands_in("10.9.0.3#1010"));
}

/// `DORMANT` on an active connection parks it. The interval is
/// optional, clamped to 60 s..1 h, echoed, and a second `DORMANT`
/// changes it. `AWAKE` makes the connection active again.
#[test]
fn dormant_on_active_connection_and_interval() {
    let tmp = TmpGuard::new("doorbell", "interval");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.activate();
    rig.relay.wait_for_peer("alice", true, 5 * SECOND);

    a.send(&[&a.dormant(540)]);
    assert_eq!(a.answer(), "66 0 540");
    assert!(rig.held("alice"));
    assert!(!has_active_peer(&rig.relay.ctl().dump(6), "alice"));
    rig.watcher
        .expect(|f| f[0] == "13" && f[2] == "relay" && f[3] == "alice");
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");

    a.send(&[&a.dormant(30)]);
    assert_eq!(a.answer(), "66 0 60");
    a.send(&[&a.dormant(86400)]);
    assert_eq!(a.answer(), "66 0 3600");
    assert!(rig.held("alice"));

    // The relay stands in until alice's edge makes her reachable.
    let withdrawn = |l: &String| l.starts_with("11 ") && l.ends_with(" relay 10.9.0.2#1010");
    a.send(&["68"]);
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert!(!gossip.iter().any(withdrawn), "{gossip:?}");
    assert!(!rig.held("alice"));
    a.send(&[&a.edge()]);
    rig.relay.wait_for_peer("alice", true, 5 * SECOND);
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert!(gossip.iter().any(withdrawn), "{gossip:?}");
}

/// A node that is not a router, or does not forward, holds no doorbells
/// and says so: no option bit, `DORMANT 1`. The refused connection is not active until
/// the sleeper says it is awake.
#[test]
fn switch_mode_relay_refuses() {
    let tmp = TmpGuard::new("doorbell", "switch");
    let alice = sleeper(&tmp, "alice", 0xA1, &[]);
    let rig = rig(&tmp, &[&alice], &[], "Mode = switch\n");
    assert_eq!(rig.watcher.relay_options & OPTION_DOORBELL, 0);

    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 1");
    thread::sleep(Duration::from_millis(200));
    let status = rig.status("alice");
    assert!(
        matches!(status[..], [s] if s & (HELD | 0x2) == 0),
        "{status:x?}"
    );

    // Asked again, answered again.
    a.send(&["66 300"]);
    assert_eq!(a.answer(), "66 1");

    let edge = a.edge();
    a.send(&["68", &edge]);
    rig.relay.wait_for_peer("alice", true, 5 * SECOND);

    let tmp = TmpGuard::new("doorbell", "forwarding-off");
    let rig = self::rig(&tmp, &[], &[], "Forwarding = off\n");
    assert_eq!(rig.watcher.relay_options & OPTION_DOORBELL, 0);
}

/// The relay holds 100 sleepers and refuses the next. The cap counts
/// sleepers: one that is held gets through on a new connection, and a
/// place frees up when one leaves.
#[test]
fn refuses_past_the_cap() {
    let tmp = TmpGuard::new("doorbell", "cap");
    let nodes: Vec<Node> = (0..=100u8)
        .map(|i| sleeper(&tmp, &format!("s{i:03}"), i, &[]))
        .collect();
    let refs: Vec<&Node> = nodes.iter().collect();
    // The refused connection must outlive the test's last step.
    let rig = rig(&tmp, &refs, &[], "PingTimeout = 20\n");

    let mut held: Vec<Peer> = Vec::new();
    for node in &nodes[..100] {
        let mut p = Peer::dial(&rig.relay, node);
        p.ask(600);
        assert_eq!(p.answer(), "66 0 600", "{}", node.name);
        held.push(p);
    }
    let mut last = Peer::dial(&rig.relay, &nodes[100]);
    last.ask(600);
    assert_eq!(last.answer(), "66 1");

    let mut again = Peer::dial(&rig.relay, &nodes[0]);
    again.ask(600);
    assert_eq!(again.answer(), "66 0 600");
    assert!(
        held[0].wait_closed(5 * SECOND),
        "older doorbell stayed open"
    );

    last.send(&["66 600"]);
    assert_eq!(last.answer(), "66 1");
    drop(held.pop());
    poll_until(5 * SECOND, || rig.status("s099").is_empty().then_some(()));
    last.send(&["66 600"]);
    assert_eq!(last.answer(), "66 0 600");
    assert!(rig.held("s100"));
}

/// A real sleeper at a full relay closes the refused connection and
/// does not come back by itself at once. A network change makes it ask
/// again, and by then a place is free.
#[test]
fn full_relay_refuses_a_real_sleeper() {
    let tmp = TmpGuard::new("doorbell", "full");
    let nodes: Vec<Node> = (0..100u8)
        .map(|i| sleeper(&tmp, &format!("s{i:03}"), i, &[]))
        .collect();
    let mut alice = Node::new(tmp.path(), "alice", 0xA1).with_conf("OnDemand = yes\n");
    let mut refs: Vec<&Node> = nodes.iter().collect();
    refs.push(&alice);
    let rig = rig(&tmp, &refs, &[], "PingTimeout = 20\n");
    let mut held: Vec<Peer> = Vec::new();
    for node in &nodes {
        let mut p = Peer::dial(&rig.relay, node);
        p.ask(600);
        assert_eq!(p.answer(), "66 0 600", "{}", node.name);
        held.push(p);
    }

    alice.write_config(&rig.relay, true);
    alice.start();
    poll_until(5 * SECOND, || {
        let retrying = alice.log().contains("No doorbell, trying again in");
        (retrying && rig.status("alice").is_empty()).then_some(())
    });
    assert!(alice.log().contains("relay does not hold our doorbell"));

    drop(held.pop());
    poll_until(5 * SECOND, || rig.status("s099").is_empty().then_some(()));
    assert_eq!(alice.ctl().retry(), 0);
    poll_until(5 * SECOND, || {
        let parked = alice.log().contains("relay holds our doorbell");
        (parked && rig.held("alice")).then_some(())
    });
}

/// A relay that never heard of the sleeper, as after a restart, learns
/// its subnets, and later a change to them, while it stays asleep.
#[test]
fn reload_of_a_sleeper_updates_the_relay() {
    let tmp = TmpGuard::new("doorbell", "resubnet");
    let mut alice = Node::new(tmp.path(), "alice", 0xA1)
        .subnet("10.9.0.2/32")
        .with_conf("OnDemand = yes\n");
    let rig = rig(&tmp, &[&alice], &[], "");
    alice.write_config(&rig.relay, true);
    alice.start();
    poll_until(10 * SECOND, || rig.stands_in("10.9.0.2#1010").then_some(()));

    let host = alice.confbase.join("hosts/alice");
    let conf = fs::read_to_string(&host).unwrap();
    fs::write(&host, conf.replace("10.9.0.2", "10.9.0.3")).unwrap();
    assert_eq!(alice.ctl().reload(), 0);
    poll_until(5 * SECOND, || rig.stands_in("10.9.0.3#1010").then_some(()));
    assert!(!rig.stands_in("10.9.0.2#1010"));

    // More subnets than one request can hold, each as long as possible.
    let long: Vec<String> = (10..50)
        .map(|i| format!("Subnet = fdff:ffff:ffff:ffff:ffff:ffff:ffff:10{i}/128#-2147483648\n"))
        .collect();
    fs::write(&host, format!("{conf}{}", long.concat())).unwrap();
    assert_eq!(alice.ctl().reload(), 0);
    poll_until(5 * SECOND, || {
        let rows = rig.relay.ctl().dump(5);
        (rows
            .iter()
            .filter(|r| r.contains("#-2147482648 relay"))
            .count()
            == 31)
            .then_some(())
    });
    assert!(!alice.log().contains("Waking up"), "{}", alice.log());
}

/// A relay known by host name only: the lookup's result is picked up
/// although the timer that usually collects it is suspended.
#[test]
fn sleeper_dials_a_relay_by_host_name() {
    let tmp = TmpGuard::new("doorbell", "dns");
    let mut alice = Node::new(tmp.path(), "alice", 0xA1).with_conf("OnDemand = yes\n");
    let rig = rig(&tmp, &[&alice], &[], "");
    alice.write_config(&rig.relay, true);
    let host = alice.confbase.join("hosts/relay");
    let conf = fs::read_to_string(&host).unwrap();
    fs::write(&host, conf.replace("127.0.0.1", "localhost")).unwrap();

    alice.start();
    poll_until(20 * SECOND, || rig.held("alice").then_some(()));
}

/// Only directed unicast rings: not multicast, not the broadcast
/// address of the sleeper's subnet. `WAKE` is repeated after 3 s while
/// the packet waits, not before and not for new traffic.
#[test]
fn rings_on_unicast_only() {
    let tmp = TmpGuard::new("doorbell", "ring");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.1.0/24"]);
    let rig = rig(&tmp, &[&alice], &[], "");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");

    rig.send_to([224, 0, 0, 251], b"mdns");
    rig.send_to([10, 9, 1, 255], b"broadcast");
    let seen = a.lines(Duration::from_millis(500));
    assert_eq!(seen, Vec::<String>::new());

    let rung = Instant::now();
    rig.send_to([10, 9, 1, 7], b"first");
    assert!(is_wake(&a.expect(|_| true)));
    rig.send_to([10, 9, 1, 7], b"second");
    let seen = a.lines(Duration::from_millis(500));
    assert_eq!(seen, Vec::<String>::new());

    assert!(is_wake(&a.expect(|_| true)));
    assert!(rung.elapsed() >= 3 * SECOND, "{:?}", rung.elapsed());
    assert!(rig.held("alice"));
}

/// `AWAKE` turns the doorbell into the meta connection again, without
/// a handshake, and the packet that rang arrives over it.
#[test]
fn awake_delivers_the_held_packet() {
    let tmp = TmpGuard::new("doorbell", "awake");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");

    let packet = rig.send_to([10, 9, 0, 2], b"knock knock");
    assert!(is_wake(&a.expect(|_| true)));

    let edge = a.edge();
    a.send(&["68", &edge, "10 a0a0a0a0 alice 10.9.0.2/32#10"]);
    // `PACKET LEN`, then the frame in a record of its own.
    a.expect(|f| f[0] == "17");
    let frame = a.recv(5 * SECOND).expect("frame after PACKET");
    assert!(frame.ends_with(&packet), "{frame:02x?}");
    assert!(has_active_peer(&rig.relay.ctl().dump(6), "alice"));
    rig.watcher.expect_subnet("11", "relay", "10.9.0.2#1010");
    assert!(!rig.stands_in("10.9.0.2#1010"));
}

/// A newer connection that asks replaces the doorbell: the relay closes
/// the older one, keeps the stand-in, and rings the new one at once if
/// the sleeper was being rung. A connection that closes without asking
/// changes nothing.
#[test]
fn newer_connection_replaces_the_doorbell() {
    let tmp = TmpGuard::new("doorbell", "replace");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut old = Peer::dial(&rig.relay, &alice);
    old.ask(300);
    assert_eq!(old.answer(), "66 0 300");
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");

    let idle = Peer::dial(&rig.relay, &alice);
    drop(idle);
    thread::sleep(Duration::from_millis(300));
    assert!(!old.wait_closed(Duration::from_millis(200)));
    assert!(rig.held("alice"));

    rig.send_to([10, 9, 0, 2], b"ring");
    assert!(is_wake(&old.expect(|_| true)));

    let mut new = Peer::dial(&rig.relay, &alice);
    new.ask(120);
    assert_eq!(new.answer(), "66 0 120");
    assert!(is_wake(&new.expect(|_| true)), "not rung at once");
    assert!(old.wait_closed(5 * SECOND), "older doorbell stayed open");
    assert!(rig.held("alice"));
    assert!(rig.stands_in("10.9.0.2#1010"));
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert_eq!(gossip, Vec::<String>::new(), "stand-in flapped");
}

/// A normal connection closes the doorbell left on an older one and
/// withdraws the stand-in.
#[test]
fn active_connection_ends_the_doorbell() {
    let tmp = TmpGuard::new("doorbell", "superseded");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut old = Peer::dial(&rig.relay, &alice);
    old.ask(540);
    assert_eq!(old.answer(), "66 0 540");
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");

    let mut new = Peer::dial(&rig.relay, &alice);
    new.activate();
    rig.relay.wait_for_peer("alice", true, 5 * SECOND);
    assert!(old.wait_closed(5 * SECOND), "doorbell stayed open");
    rig.watcher.expect_subnet("11", "relay", "10.9.0.2#1010");
    assert!(!rig.held("alice"));
    assert!(has_active_peer(&rig.relay.ctl().dump(6), "alice"));
    assert!(!new.wait_closed(Duration::from_millis(300)));
}

/// A sleeper that does not answer `WAKE` loses its doorbell 10 s after
/// the first one. A repeated `WAKE` does not restart that. The packet
/// that rang is answered with ICMP unreachable once it has waited 15 s.
#[test]
fn unanswered_wake_cuts_the_doorbell() {
    let tmp = TmpGuard::new("doorbell", "cutoff");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice], &[], "");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");

    let rung = Instant::now();
    rig.send_to([10, 9, 0, 2], b"anyone?");
    assert!(is_wake(&a.expect(|_| true)));
    thread::sleep(4 * SECOND);
    rig.send_to([10, 9, 0, 2], b"still there?");
    assert!(is_wake(&a.expect(|_| true)));

    assert!(a.wait_closed(8 * SECOND), "doorbell still open");
    let cut = rung.elapsed();
    assert!(
        (9 * SECOND..12 * SECOND).contains(&cut),
        "cut after {cut:?}"
    );
    rig.watcher.expect_subnet("11", "relay", "10.9.0.2#1010");
    assert_eq!(rig.status("alice"), Vec::<u32>::new());

    let icmp = poll_until(8 * SECOND, || read_fd_nb(&rig.dev));
    assert_eq!((icmp[9], icmp[20]), (1, 3), "not ICMP unreachable");
    let waited = rung.elapsed();
    assert!(waited >= 14 * SECOND, "packet dropped after {waited:?}");
}

/// Two sleepers with one subnet are both held behind one stand-in. The
/// first in tree order is rung. When it leaves, the stand-in stays and
/// the waiting packet rings the second.
#[test]
fn two_sleepers_share_a_subnet() {
    let tmp = TmpGuard::new("doorbell", "shared");
    let alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    let bob = sleeper(&tmp, "bob", 0xB1, &["10.9.0.2/32"]);
    let mut rig = rig(&tmp, &[&alice, &bob], &[], "");
    let mut b = Peer::dial(&rig.relay, &bob);
    b.ask(300);
    assert_eq!(b.answer(), "66 0 300");
    rig.watcher.expect_subnet("10", "relay", "10.9.0.2#1010");
    let mut a = Peer::dial(&rig.relay, &alice);
    a.ask(300);
    assert_eq!(a.answer(), "66 0 300");
    assert!(rig.held("alice") && rig.held("bob"));
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert_eq!(gossip, Vec::<String>::new(), "announced twice");
    let rows = rig.relay.ctl().dump(5);
    assert_eq!(
        rows.iter().filter(|r| r.contains("10.9.0.2#1010")).count(),
        1,
        "{rows:?}"
    );

    rig.send_to([10, 9, 0, 2], b"who is it");
    assert!(is_wake(&a.expect(|_| true)));
    let seen = b.lines(Duration::from_millis(300));
    assert_eq!(seen, Vec::<String>::new());

    drop(a);
    assert!(is_wake(&b.expect(|_| true)));
    let gossip = rig.watcher.lines(Duration::from_millis(300));
    assert_eq!(gossip, Vec::<String>::new(), "withdrawn with a holder left");
    assert!(rig.stands_in("10.9.0.2#1010"));
}

/// Behind `Proxy = exec` there is no TCP socket to probe, so the relay
/// refuses to hold that connection. The doorbell the sleeper already
/// has on another connection is left alone, also when the refused one
/// closes.
#[test]
fn refused_newer_connection_keeps_the_old() {
    if Command::new("socat").arg("-V").output().is_err() {
        eprintln!("SKIP: socat not found");
        return;
    }
    let tmp = TmpGuard::new("doorbell", "proxy");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut alice = sleeper(&tmp, "alice", 0xA1, &["10.9.0.2/32"]);
    alice.port = listener.local_addr().unwrap().port();
    let rig = rig(
        &tmp,
        &[&alice],
        &[&alice],
        "Proxy = exec socat - TCP:$REMOTEADDRESS:$REMOTEPORT\nPingTimeout = 20\n",
    );

    let mut direct = Peer::dial(&rig.relay, &alice);
    direct.ask(300);
    assert_eq!(direct.answer(), "66 0 300");

    let (stream, _) = listener.accept().expect("relay dials through the proxy");
    let mut proxied = Peer::handshake(&rig.relay, &alice, stream, Role::Responder);
    proxied.ask(300);
    assert_eq!(proxied.answer(), "66 1");
    assert!(!direct.wait_closed(Duration::from_millis(500)));
    assert!(rig.held("alice"));
    assert!(rig.stands_in("10.9.0.2#1010"));

    drop(proxied);
    assert!(
        !direct.wait_closed(SECOND),
        "doorbell closed with the refused connection"
    );
    assert!(rig.held("alice"));
    let log = rig.relay.log();
    assert!(log.contains("no TCP keepalive"), "{log}");
}
