//! Who gets an invitation, step by step: a real `tincd` and this process
//! as the joiner. Whole joins with `tinc join` are in `reload.rs`.

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use tinc_crypto::b64;
use tinc_crypto::invite::parse_slug;
use tinc_crypto::sign::SigningKey;
use tinc_sptps::{Framing, Output, Role, Sptps};
use tinc_tools::cmd::join::join;

use super::common::{Node, poll_until, read_line_unbuffered};
use super::reload::{cli_paths, full, invite_bob};

struct Joiner {
    stream: TcpStream,
    sptps: Sptps,
}

impl Joiner {
    /// Connect with `key` and show the cookie of `url`. `None`: refused.
    fn fetch(alice: &Node, url: &str, key: &SigningKey) -> Option<Self> {
        let (_, cookie) = parse_slug(url.rsplit_once('/').unwrap().1).unwrap();
        let mut stream = TcpStream::connect(alice.tcp_addr()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(stream, "0 ?{} 17.1", b64::encode(key.public_key())).unwrap();
        read_line_unbuffered(&stream);
        let line = String::from_utf8(read_line_unbuffered(&stream)).unwrap();
        let inviter = b64::decode(line.trim().strip_prefix("4 ").unwrap()).unwrap();
        let (sptps, init) = Sptps::start(
            Role::Initiator,
            Framing::Stream,
            SigningKey::from_blob(&key.to_blob()),
            inviter.try_into().unwrap(),
            b"tinc invitation",
            0,
            &mut tinc_crypto::os_rng(),
        );
        let mut joiner = Self { stream, sptps };
        joiner.write(init);
        assert!(joiner.read_until(|o| matches!(o, Output::HandshakeDone)));
        joiner.send(0, &cookie);
        let served = joiner.read_until(|o| matches!(o, Output::Record { record_type: 1, .. }));
        served.then_some(joiner)
    }

    /// Whether alice confirms `key` as bob's node key.
    fn register(mut self, key: &SigningKey) -> bool {
        self.send(1, b64::encode(key.public_key()).as_bytes());
        self.read_until(|o| matches!(o, Output::Record { record_type: 2, .. }))
    }

    fn send(&mut self, record_type: u8, body: &[u8]) {
        let outputs = self.sptps.send_record(record_type, body).unwrap();
        self.write(outputs);
    }

    fn write(&mut self, outputs: Vec<Output>) {
        for output in outputs {
            if let Output::Wire { bytes, .. } = output {
                self.stream.write_all(&bytes).unwrap();
            }
        }
    }

    /// False if alice closed first.
    fn read_until(&mut self, want: impl Fn(&Output) -> bool) -> bool {
        let mut pending = Vec::new();
        let mut buf = [0; 4096];
        loop {
            let (n, outputs) = self
                .sptps
                .receive(&pending, &mut tinc_crypto::os_rng())
                .unwrap();
            pending.drain(..n);
            let found = outputs.iter().any(&want);
            self.write(outputs);
            if found {
                return true;
            }
            if n == 0 {
                match self.stream.read(&mut buf).unwrap() {
                    0 => return false,
                    n => pending.extend_from_slice(&buf[..n]),
                }
            }
        }
    }
}

/// Writes a line to `hook.out` for each accepted invitation.
fn count_accepted(alice: &Node) -> impl Fn() -> usize + use<> {
    let hook = alice.confbase.join("invitation-accepted");
    let out = alice.confbase.join("hook.out");
    fs::write(
        &hook,
        format!("#!/bin/sh\necho \"$NODE\" >> '{}'\n", out.display()),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    move || fs::read_to_string(&out).map_or(0, |s| s.lines().count())
}

fn start_alice(dir: &Path) -> Node {
    let mut alice = Node::new(dir, "alice", 0xAA);
    alice.write_config_multi(&[], &[]);
    alice.start();
    alice
}

/// The invitation belongs to the first device that shows the cookie. It
/// can start over at any point, and other devices are turned away. Once
/// the member is removed again, the invitation does not bring it back.
#[test]
fn only_the_first_device_can_come_back() {
    let tmp = tmp!("invfirst");
    let mut alice = start_alice(tmp.path());
    let accepted = count_accepted(&alice);
    let (url, _) = invite_bob(&alice);
    let hosts_bob = alice.confbase.join("hosts/bob");
    let bob = SigningKey::from_seed(&[1; 32]);
    let thief = SigningKey::from_seed(&[2; 32]);
    let fetch = |alice: &Node, key| Joiner::fetch(alice, &url, key);

    drop(fetch(&alice, &bob).unwrap());
    alice.stop();
    alice.start();
    assert!(fetch(&alice, &thief).is_none());

    let slow = fetch(&alice, &bob).unwrap();
    assert!(fetch(&alice, &bob).unwrap().register(&bob));
    // Bob missed the confirmation. Two connections do not make two members.
    assert!(slow.register(&bob));
    poll_until(Duration::from_secs(5), || (accepted() == 1).then_some(()));
    assert!(fetch(&alice, &bob).unwrap().register(&bob));
    assert!(fetch(&alice, &thief).is_none());

    let late = fetch(&alice, &bob).unwrap();
    fs::remove_file(&hosts_bob).unwrap();
    assert!(!late.register(&bob));
    assert!(fetch(&alice, &bob).is_none());
    assert!(!hosts_bob.exists());
    assert_eq!(accepted(), 1);
}

/// Alice stopped after she wrote the host file and before anything else.
#[test]
fn join_goes_on_after_the_inviter_crashed() {
    let tmp = tmp!("invcrash");
    let alice = start_alice(tmp.path());
    let accepted = count_accepted(&alice);
    let (url, _) = invite_bob(&alice);
    let bob = SigningKey::from_seed(&[1; 32]);
    let joiner = Joiner::fetch(&alice, &url, &bob).unwrap();
    let host = format!("Ed25519PublicKey = {}\n", b64::encode(bob.public_key()));
    fs::write(alice.confbase.join("hosts/bob"), host).unwrap();
    assert!(joiner.register(&bob));
    poll_until(Duration::from_secs(5), || (accepted() == 1).then_some(()));
}

/// A name somebody else has by now is refused before the config goes out,
/// also once it is free again.
#[test]
fn taken_name_is_refused_at_once() {
    let tmp = tmp!("invtaken");
    let alice = start_alice(tmp.path());
    let (url, _) = invite_bob(&alice);
    let other = b64::encode(SigningKey::from_seed(&[2; 32]).public_key());
    let host = format!("Ed25519PublicKey = {other}\n");
    let hosts_bob = alice.confbase.join("hosts/bob");
    fs::write(&hosts_bob, host).unwrap();
    let bob = SigningKey::from_seed(&[1; 32]);
    assert!(Joiner::fetch(&alice, &url, &bob).is_none());
    fs::remove_file(&hosts_bob).unwrap();
    assert!(Joiner::fetch(&alice, &url, &bob).is_none());
}

/// Joining works with C tinc on either end. C connects with a key it throws
/// away, so nothing is kept for it.
#[test]
fn join_with_c_tinc() {
    let Some(c_tincd) = env::var_os("TINC_C_TINCD").map(PathBuf::from) else {
        eprintln!("SKIP: TINC_C_TINCD not set (nix develop sets it)");
        return;
    };
    let tmp = tmp!("invc");
    let c_tinc = c_tincd.with_file_name("tinc");

    let alice = start_alice(tmp.path());
    let (url, invitation) = invite_bob(&alice);
    let bob = tmp.path().join("bob");
    let out = Command::new(&c_tinc)
        .args(["--batch", "-c"])
        .args([&bob, Path::new("join"), Path::new(&url)])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(bob.join("tinc.conf").exists());
    assert!(alice.confbase.join("hosts/bob").exists());
    let left = fs::read_dir(invitation.parent().unwrap()).unwrap().count();
    assert_eq!(left, 1, "more than the invitation key");

    let mut carol = Node::new(tmp.path(), "carol", 0xCC).c_tincd(c_tincd);
    carol.write_config_multi(&[], &[]);
    carol.start();
    let (url, _) = invite_bob(&carol);
    let paths = cli_paths(tmp.path().join("bob2"));
    join(&url, &full(&paths)).unwrap();
    assert!(paths.tinc_conf().exists());
    assert!(carol.confbase.join("hosts/bob").exists());
}
