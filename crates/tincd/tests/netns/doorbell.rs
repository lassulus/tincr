//! The doorbell end to end (`docs/design/ondemand.md`): alice sleeps
//! with `OnDemand = yes`, real relays hold her doorbell, and bob is a
//! third node that only reaches her through them.

use std::fmt::Write as _;
use std::process::Command;
use std::thread;
use std::time::Duration;

use nix::sys::signal::Signal;

use super::common::{TmpGuard, try_poll};
use super::rig::{NetNs, Node, TunPair, enter_netns, iptables};

/// `dump connections` status bit of a held doorbell.
const HELD: u32 = 1 << 20;
const ACTIVE: u32 = 1 << 1;

struct Mesh {
    pair: TunPair,
    relays: Vec<Node>,
}

/// alice with `ConnectTo` every relay, bob connected to every relay,
/// and no connection between alice and bob.
fn mesh(netns: NetNs, tmp: &TmpGuard, relays: usize, alice_conf: &str) -> Mesh {
    let quiet = "AutoConnect = no\n";
    let mut pair = TunPair::new(netns, tmp, quiet);
    pair.alice = pair
        .alice
        .with_conf("OnDemand = yes\nIdleTimeout = 2\n")
        .with_conf(alice_conf);
    let mut relays: Vec<Node> = (1..=relays)
        .map(|i| {
            let seed = 0xD0 + u8::try_from(i).unwrap();
            // A state dump far larger than `MaxOutputBufferSize`.
            let mut dump = String::new();
            for n in 0..500 {
                writeln!(dump, "Subnet = 10.{}.{}.{}/32", 100 + i, n / 250, n % 250).unwrap();
            }
            Node::new(tmp.path(), &format!("r{i}"), seed)
                .with_conf(quiet)
                .with_conf(&dump)
        })
        .collect();
    for relay in &mut relays {
        relay.write_config_multi(&[&pair.alice, &pair.bob], &[]);
        relay.start();
    }
    let all: Vec<&Node> = relays.iter().collect();
    let mut bob_peers = all.clone();
    bob_peers.push(&pair.alice);
    pair.bob.write_config_multi(&bob_peers, &all);
    pair.bob.start();
    for relay in &relays {
        relay.wait_for_peer("bob", true, Duration::from_secs(5));
    }
    let mut alice_peers = all.clone();
    alice_peers.push(&pair.bob);
    pair.alice.write_config_multi(&alice_peers, &all);
    pair.alice.start();
    pair.netns.place_devices();
    Mesh { pair, relays }
}

/// Status word of `node`'s connection to `peer`, if there is one.
fn status(node: &Node, peer: &str) -> Option<u32> {
    node.ctl().dump(6).iter().find_map(|row| {
        let mut fields = row.strip_prefix("18 6 ")?.split_whitespace();
        (fields.next() == Some(peer))
            .then(|| u32::from_str_radix(fields.last()?, 16).ok())
            .flatten()
    })
}

impl Mesh {
    fn logs(&self) -> String {
        let mut logs = format!(
            "=== alice ===\n{}\n=== bob ===\n{}",
            self.pair.alice.log(),
            self.pair.bob.log()
        );
        for relay in &self.relays {
            write!(logs, "\n=== {} ===\n{}", relay.name, relay.log()).unwrap();
        }
        logs
    }

    /// Index of the relay that holds alice's doorbell, once she is
    /// parked there and connected to nobody else.
    fn wait_parked(&self) -> usize {
        let parked = try_poll(Duration::from_secs(8), || {
            let held: Vec<usize> = (0..self.relays.len())
                .filter(|&i| status(&self.relays[i], "alice").is_some_and(|s| s & HELD != 0))
                .collect();
            let conns = self.pair.alice.ctl().dump(6).len();
            // Her own row is the control connection asking.
            (held.len() == 1 && conns == 2).then(|| held[0])
        });
        parked.unwrap_or_else(|| panic!("alice not parked at one relay\n{}", self.logs()))
    }

    /// One echo request from bob, no retries: the relay holds it while
    /// alice wakes, so the first packet has to arrive.
    fn bob_pings_alice(&self) {
        let out = Command::new("ip")
            .args(["netns", "exec", "bobside"])
            .args(["ping", "-c", "1", "-W", "5", "10.42.0.1"])
            .output()
            .expect("spawn ping");
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            self.logs()
        );
    }

    fn alice_log_count(&self, needle: &str) -> usize {
        self.pair.alice.log().matches(needle).count()
    }

    fn finish(mut self) {
        for relay in &mut self.relays {
            relay.stop();
        }
        self.pair.finish();
    }
}

/// Alice parks right after start and runs nothing but her doorbell
/// check. A third node's first packet wakes her over the doorbell and
/// is delivered, without a second handshake. Idle again, she asks on
/// the connection she has and can be woken once more.
#[test]
fn third_node_wakes_the_sleeper() {
    let Some(netns) = enter_netns("doorbell::third_node_wakes_the_sleeper") else {
        return;
    };
    let tmp = tmp!("doorbell-wake");
    // Checked every 1.5 s.
    let mesh = mesh(netns, &tmp, 1, "DoorbellKeepalive = 1\n");
    assert_eq!(mesh.wait_parked(), 0);
    assert_eq!(status(&mesh.pair.alice, "r1").map(|s| s & ACTIVE), Some(0));
    thread::sleep(Duration::from_millis(3500));

    mesh.bob_pings_alice();
    // Logged once per wake, and by the time she answers a second ping.
    mesh.bob_pings_alice();
    assert_eq!(mesh.alice_log_count("Traffic flows both ways"), 1);
    let log = mesh.pair.alice.log();
    assert!(log.contains("Waking up: WAKE from r1"), "{}", mesh.logs());
    let first = "First packet: ICMP 10.42.0.2 -> 10.42.0.1 type 8";
    assert_eq!(mesh.alice_log_count(first), 1, "{}", mesh.logs());
    assert!(log.contains("Left the doorbell at r1"), "{}", mesh.logs());
    assert_eq!(
        mesh.alice_log_count("SPTPS handshake completed with r1"),
        1,
        "{}",
        mesh.logs()
    );
    assert!(mesh.pair.alice.has_active_peer("r1"), "{}", mesh.logs());

    // IdleTimeout = 2: `DORMANT` on the active connection this time.
    assert_eq!(mesh.wait_parked(), 0);
    mesh.bob_pings_alice();
    mesh.bob_pings_alice();
    assert_eq!(mesh.alice_log_count("Waking up: WAKE from r1"), 2);
    assert_eq!(mesh.alice_log_count("Traffic flows both ways"), 2);
    assert_eq!(mesh.alice_log_count("SPTPS handshake completed with r1"), 1);
    mesh.finish();
}

/// The relay stops answering without closing anything, as behind a NAT
/// that forgot the mapping. Only the check can notice. Alice then
/// parks at the other relay.
#[test]
fn check_finds_a_silent_relay() {
    let Some(netns) = enter_netns("doorbell::check_finds_a_silent_relay") else {
        return;
    };
    let tmp = tmp!("doorbell-silent");
    let mut mesh = mesh(netns, &tmp, 2, "DoorbellKeepalive = 1\n");
    let first = mesh.wait_parked();
    let other = 1 - first;
    // Stopped, its kernel still acknowledges what alice sends.
    mesh.relays[first].signal(Signal::SIGSTOP);
    let moved = try_poll(Duration::from_secs(8), || {
        status(&mesh.relays[other], "alice")
            .is_some_and(|s| s & HELD != 0)
            .then_some(())
    });
    assert!(moved.is_some(), "no new doorbell\n{}", mesh.logs());
    let lost = format!("Left the doorbell at {}", mesh.relays[first].name);
    assert_eq!(mesh.alice_log_count(&lost), 1, "{}", mesh.logs());
    assert_eq!(mesh.alice_log_count("Waking up"), 0, "{}", mesh.logs());
    mesh.relays[first].signal(Signal::SIGCONT);
    mesh.relays.swap_remove(first).stop();
    mesh.finish();
}

/// `REQ_RETRY` moves the doorbell to a new connection, and the relay
/// never stops standing in for alice. While a search hangs, the old
/// doorbell still rings.
#[test]
fn network_change_keeps_the_old_doorbell() {
    let Some(netns) = enter_netns("doorbell::network_change_keeps_the_old_doorbell") else {
        return;
    };
    let tmp = tmp!("doorbell-retry");
    let mesh = mesh(netns, &tmp, 1, "");
    mesh.wait_parked();
    assert_eq!(mesh.pair.alice.ctl().request_line("18 10 wifi"), "18 10 0");
    let moved = try_poll(Duration::from_secs(5), || {
        (mesh.alice_log_count("r1 holds our doorbell") == 2).then_some(())
    });
    assert!(moved.is_some(), "{}", mesh.logs());
    mesh.wait_parked();
    let relay_log = mesh.relays[0].log();
    assert!(
        relay_log.contains("alice moved its doorbell"),
        "{relay_log}"
    );
    assert!(!relay_log.contains("No longer holding"), "{relay_log}");

    // New connections to the relay go nowhere, the old one works.
    let port = mesh.relays[0].port.to_string();
    let syn = ["-p", "tcp", "--syn", "--dport", port.as_str()];
    if !iptables(&[&["-I", "INPUT"][..], &syn, &["-j", "DROP"]].concat()) {
        return mesh.finish();
    }
    assert_eq!(mesh.pair.alice.ctl().retry(), 0);
    mesh.bob_pings_alice();
    assert_eq!(
        mesh.alice_log_count("Waking up: WAKE from r1"),
        1,
        "{}",
        mesh.logs()
    );
    mesh.finish();
}

/// The doorbell died unnoticed, and a packet from her own device wakes
/// alice onto it. She has to find that out at once, not a ping interval
/// later.
#[test]
fn wake_onto_a_dead_doorbell() {
    let Some(netns) = enter_netns("doorbell::wake_onto_a_dead_doorbell") else {
        return;
    };
    let tmp = tmp!("doorbell-dead");
    let mesh = mesh(netns, &tmp, 2, "");
    let first = mesh.wait_parked();
    let other = mesh.relays[1 - first].name.clone();
    mesh.relays[first].signal(Signal::SIGSTOP);
    let connected = try_poll(Duration::from_secs(10), || {
        // Also keeps her awake.
        let _ = Command::new("ping")
            .args(["-c", "1", "-W", "1", "10.42.0.2"])
            .output();
        mesh.pair.alice.has_active_peer(&other).then_some(())
    });
    assert!(connected.is_some(), "{}", mesh.logs());
    mesh.relays[first].signal(Signal::SIGCONT);
    mesh.finish();
}
