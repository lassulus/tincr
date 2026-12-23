use nix::sys::signal::Signal;
use std::time::{Duration, Instant, SystemTime};

use super::common::node::has_subnet;
use super::common::{
    Ctl, Node, poll_until, pubkey_from_seed, wait_for_file, write_ed25519_privkey,
};
use std::fmt::Write;
use std::fs;
use std::io::{self, Read, Write as _};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use tinc_crypto::invite::{build_slug, cookie_filename};
use tinc_crypto::sign::SigningKey;
use tinc_tools::cmd::invite::invite;
use tinc_tools::cmd::join::{Mode, join};
use tinc_tools::cmd::{CmdError, fsck};
use tinc_tools::names::{Paths, PathsInput};

/// Rewrite `hosts/SELF` with `subnets` and SIGHUP. The sleep is for
/// the reload's `mtime > last_check` comparison at second granularity.
fn reload_with_subnets(node: &Node, subnets: &[&str]) {
    thread::sleep(Duration::from_millis(1100));
    let mut host = format!("Port = {}\n", node.port);
    for subnet in subnets {
        writeln!(host, "Subnet = {subnet}").unwrap();
    }
    fs::write(node.confbase.join("hosts").join(&node.name), host).unwrap();
    node.signal(Signal::SIGHUP);
}

fn wait_for_subnets(ctl: &mut Ctl, owner: &str, present: &[&str], absent: &[&str]) {
    poll_until(Duration::from_secs(10), || {
        let subnets = ctl.dump(5);
        (present.iter().all(|s| has_subnet(&subnets, s, owner))
            && absent.iter().all(|s| !has_subnet(&subnets, s, owner)))
        .then_some(())
    });
}

/// SIGHUP → re-read own subnets → diff → `ADD_SUBNET`/`DEL_SUBNET` to the peer.
/// The DEL half also guards the `on_del_subnet` lookup-before-owner
/// reorder from security fix 2f72c2ba.
#[test]
fn sighup_subnet_changes_reach_peer() {
    let tmp = tmp!("reload");
    let mut alice = Node::new(tmp.path(), "alice", 0xAA).subnet("10.0.0.0/24");
    let mut bob = Node::new(tmp.path(), "bob", 0xBB);
    bob.start_dialing(&mut alice);
    let mut bob_ctl = bob.ctl();
    wait_for_subnets(&mut bob_ctl, "alice", &["10.0.0.0/24"], &["10.1.0.0/24"]);

    reload_with_subnets(&alice, &["10.0.0.0/24", "10.1.0.0/24"]);
    wait_for_subnets(&mut bob_ctl, "alice", &["10.0.0.0/24", "10.1.0.0/24"], &[]);
    assert!(has_subnet(&alice.ctl().dump(5), "10.1.0.0/24", "alice"));

    reload_with_subnets(&alice, &["10.0.0.0/24"]);
    wait_for_subnets(&mut bob_ctl, "alice", &["10.0.0.0/24"], &["10.1.0.0/24"]);
}

/// Plant an invitation for bob on a running `alice` and return
/// `(url, invitation_file)`.
pub(super) fn invite_bob(alice: &Node) -> (String, PathBuf) {
    let invitations = alice.confbase.join("invitations");
    fs::create_dir_all(&invitations).unwrap();
    let invitation_key = SigningKey::from_seed(&[0x11; 32]);
    write_ed25519_privkey(&invitations, &[0x11; 32]);
    let cookie: [u8; 18] = *b"test-cookie-18bxxx";
    let invitation_file = invitations.join(cookie_filename(&cookie, invitation_key.public_key()));
    fs::write(
        &invitation_file,
        format!(
            "Name = bob\nConnectTo = alice\n\
             #---------------------------------------------------------------#\n\
             Name = alice\nEd25519PublicKey = {}\nAddress = 127.0.0.1 {}\n",
            tinc_crypto::b64::encode(&alice.pubkey()),
            alice.port
        ),
    )
    .unwrap();
    // The daemon loads the invitation key at startup/reload only.
    assert_eq!(alice.ctl().reload(), 0);
    let url = format!(
        "127.0.0.1:{}/{}",
        alice.port,
        build_slug(invitation_key.public_key(), &cookie)
    );
    (url, invitation_file)
}

pub(super) fn full(paths: &Paths) -> Mode<'_> {
    Mode::Full {
        paths,
        force: false,
    }
}

pub(super) fn cli_paths(confbase: PathBuf) -> Paths {
    Paths::for_cli(&PathsInput {
        confbase: Some(confbase),
        ..Default::default()
    })
}

/// Real `tinc invite`, `tinc join` and daemon. What the inviter sends takes
/// several records.
#[test]
fn tinc_join_consumes_invitation() {
    let tmp = tmp!("join");
    let padding = format!("# {}\n", "x".repeat(3000));
    let mut alice = Node::new(tmp.path(), "alice", 0xAA)
        .with_conf("Broadcast = no\n")
        .with_host_conf(&padding);
    alice.write_config_multi(&[], &[]);
    alice.start();
    let hosts_alice = alice.confbase.join("hosts/alice");
    let address = format!("Address = 127.0.0.1 {}\n", alice.port);
    fs::write(&hosts_alice, format!("{padding}{address}")).unwrap();
    let alice_paths = cli_paths(alice.confbase.clone());
    let now = SystemTime::now();
    let url = invite(&alice_paths, Some("acme"), "bob", false, &[], now)
        .unwrap()
        .url;
    assert_eq!(alice.ctl().reload(), 0);

    let bob = cli_paths(tmp.path().join("bob"));
    if let Err(err) = join(&url, &full(&bob)) {
        panic!("join: {err:?}\nalice:\n{}", alice.stop());
    }
    assert_eq!(
        fs::read_to_string(bob.tinc_conf()).unwrap(),
        "Name = bob\nConnectTo = alice\nBroadcast = no\n"
    );
    assert_eq!(
        fs::read_to_string(bob.host_file("alice")).unwrap(),
        format!("{padding}{address}")
    );
    let report = fsck::run(&bob, false).unwrap();
    assert!(report.ok, "{:?}", report.findings);
    let key = fs::metadata(bob.ed25519_private()).unwrap();
    assert_eq!(key.permissions().mode() & 0o777, 0o600);
    // Alice has the key fsck just matched with bob's private one.
    assert_eq!(
        fs::read_to_string(alice.confbase.join("hosts/bob")).unwrap(),
        fs::read_to_string(bob.host_file("bob")).unwrap()
    );

    let err = join(&url, &full(&cli_paths(tmp.path().join("bob2")))).unwrap_err();
    assert_eq!(err.exit_status(), 3, "{err:?}");
}

/// `tinc join` through a proxy that drops the connection instead of
/// passing on a whole record once `cut` holds.
fn join_cut_off(alice: &Node, url: &str, paths: &Paths, cut: impl Fn() -> bool) -> CmdError {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = url.replace(&format!(":{}/", alice.port), &format!(":{port}/"));
    let err = thread::scope(|scope| {
        let joined = scope.spawn(|| join(&url, &full(paths)));
        let (client, _) = listener.accept().unwrap();
        let server = TcpStream::connect(alice.tcp_addr()).unwrap();
        let (mut from, mut to) = (client.try_clone().unwrap(), server.try_clone().unwrap());
        scope.spawn(move || io::copy(&mut from, &mut to));
        let mut buf = [0u8; 4096];
        loop {
            let n = (&server).read(&mut buf).unwrap();
            if n == 0 || cut() {
                (&client).write_all(&buf[..n.min(10)]).unwrap();
                break;
            }
            (&client).write_all(&buf[..n]).unwrap();
        }
        let _ = client.shutdown(Shutdown::Both);
        let _ = server.shutdown(Shutdown::Both);
        joined.join().unwrap().expect_err("the cut came too late")
    });
    assert!(cut(), "alice closed before the cut");
    err
}

/// First bob misses the config, then that alice has registered him. The same
/// device can finish the join, another one with the same link cannot.
#[test]
fn join_cut_off_twice_goes_on() {
    let tmp = tmp!("cutack");
    let mut alice = Node::new(tmp.path(), "alice", 0xAA);
    alice.write_config_multi(&[], &[]);
    alice.start();
    let (url, invitation_file) = invite_bob(&alice);
    let hosts_bob = alice.confbase.join("hosts/bob");
    let bob = cli_paths(tmp.path().join("bob"));
    let thief = cli_paths(tmp.path().join("thief"));

    let err = join_cut_off(&alice, &url, &bob, || !invitation_file.exists());
    assert_eq!(err.exit_status(), 1, "not a refusal: {err}");
    let err = join_cut_off(&alice, &url, &bob, || hosts_bob.exists());
    assert_eq!(err.exit_status(), 1, "not a refusal: {err}");
    assert!(!bob.tinc_conf().exists());
    assert!(join(&url, &full(&thief)).is_err());
    if let Err(err) = join(&url, &full(&bob)) {
        panic!("second try: {err}\nalice:\n{}", alice.stop());
    }
}

/// What a caller may conclude from a failed join: whether the invitation is
/// still good. Nothing but the key is on disk, and the next try uses it.
#[test]
fn failed_join_tells_what_became_of_the_invitation() {
    let tmp = tmp!("joinfail");
    let mut alice = Node::new(tmp.path(), "alice", 0xAA);
    alice.write_config_multi(&[], &[]);
    alice.start();
    let (url, invitation_file) = invite_bob(&alice);
    let paths = cli_paths(tmp.path().join("bob"));

    let slug = url.rsplit_once('/').unwrap().1;
    let other_key = format!("127.0.0.1:{}/{}{}", alice.port, "A".repeat(24), &slug[24..]);
    let err = join(&other_key, &full(&paths)).unwrap_err();
    assert_eq!(err.exit_status(), 3, "{err:?}");
    assert!(invitation_file.exists());

    let pending_key = paths.ed25519_private().with_added_extension("pending");
    let pending = fs::read(&pending_key).unwrap();

    // The name is taken.
    fs::write(alice.confbase.join("hosts/bob"), "").unwrap();
    let err = join(&url, &full(&paths)).unwrap_err();
    assert_eq!(err.exit_status(), 3, "{err:?}");
    assert!(!invitation_file.exists());
    assert_eq!(fs::read(&pending_key).unwrap(), pending);
    assert!(!paths.tinc_conf().exists() && !paths.hosts_dir().exists());
}

/// With `HostsOverlayDirectory` set, the invited node's key is written to
/// the overlay rather than the deploy-managed `hosts/`, and the daemon
/// then authenticates bob from there.
#[test]
fn join_with_overlay_writes_there_and_peer_connects() {
    let tmp = tmp!("joinov");
    let mut alice =
        Node::new(tmp.path(), "alice", 0xAA).with_conf("HostsOverlayDirectory = hosts.local\n");
    alice.write_config_multi(&[], &[]);
    // The hook must learn where the file went. It cannot assume hosts/$NODE.
    let hook = alice.confbase.join("invitation-accepted");
    let hook_out = alice.confbase.join("hook.out");
    fs::write(
        &hook,
        format!(
            // A slow hook must not delay the joiner's ACK.
            "#!/bin/sh\nsleep 3\necho \"$NODE $HOST_FILE\" > '{0}.tmp'\nmv '{0}.tmp' '{0}'\n",
            hook_out.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    alice.start();
    let (url, _) = invite_bob(&alice);

    let bob_confbase = tmp.path().join("bob");
    let t0 = Instant::now();
    if let Err(err) = join(&url, &full(&cli_paths(bob_confbase.clone()))) {
        panic!("join: {err:?}\nalice:\n{}", alice.stop());
    }
    assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
    let overlay_bob = alice.confbase.join("hosts.local/bob");
    assert!(wait_for_file(&overlay_bob));
    assert!(!alice.confbase.join("hosts/bob").exists());
    assert!(wait_for_file(&hook_out));
    assert_eq!(
        fs::read_to_string(&hook_out).unwrap().trim(),
        format!("bob {}", overlay_bob.display())
    );

    // bob dials alice with the joined config. His key exists only in
    // alice's overlay.
    let append = |p: &str, s: &str| {
        let p = bob_confbase.join(p);
        fs::write(&p, fs::read_to_string(&p).unwrap() + s).unwrap();
    };
    append(
        "tinc.conf",
        "DeviceType = dummy\nAddressFamily = ipv4\nPingTimeout = 1\n",
    );
    append("hosts/bob", "Port = 0\n");
    let mut bob = Node::new(tmp.path(), "bob", 0xBB);
    bob.start();
    alice.wait_for_peer("bob", true, Duration::from_secs(10));
}

/// `--identity-only`: bob's config is deployed out of band (here: written
/// by the test), the join only registers a key with alice and hands bob
/// the private half via `Ed25519PrivateKeyFile`.
#[test]
fn identity_only_join_registers_key_and_peer_connects() {
    let tmp = tmp!("joinid");
    let mut alice = Node::new(tmp.path(), "alice", 0xAA);
    alice.write_config_multi(&[], &[]);
    alice.start();
    let (url, _) = invite_bob(&alice);

    let key = tmp.path().join("vault/bob.priv");
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    if let Err(err) = join(&url, &Mode::IdentityOnly(Some(key.clone()))) {
        panic!("join: {err:?}\nalice:\n{}", alice.stop());
    }
    assert!(key.exists());
    assert!(
        !tmp.path().join("bob").exists(),
        "identity-only wrote a confbase"
    );
    let alice_hosts_bob = alice.confbase.join("hosts/bob");
    assert!(wait_for_file(&alice_hosts_bob));

    // The "deploy": bob's confbase from the registry, key from the vault.
    let mut bob = Node::new(tmp.path(), "bob", 0xBB)
        .with_conf(&format!("Ed25519PrivateKeyFile = {}\n", key.display()));
    bob.write_config_multi(&[&alice], &[&alice]);
    // Not the harness key: the one the join generated.
    fs::remove_file(bob.confbase.join("ed25519_key.priv")).unwrap();
    bob.start();
    alice.wait_for_peer("bob", true, Duration::from_secs(10));
}

/// `tinc invite --replace bob` on alice while the old bob is connected.
/// A new device joins under bob's name. Alice keeps bob's Subnet and
/// swaps the key in the overlay, leaving `hosts/` untouched. The old bob
/// is kicked and stays out, the new key gets in.
#[test]
fn replace_invite_rekeys_node_and_drops_old_device() {
    let tmp = tmp!("replace");
    let mut alice =
        Node::new(tmp.path(), "alice", 0xAA).with_conf("HostsOverlayDirectory = hosts.local\n");
    let mut bob = Node::new(tmp.path(), "bob", 0xBB);
    bob.start_dialing(&mut alice);
    let hosts_bob = alice.confbase.join("hosts/bob");
    fs::write(
        &hosts_bob,
        fs::read_to_string(&hosts_bob).unwrap() + "Subnet = 10.0.0.7/32\n",
    )
    .unwrap();
    let hook = alice.confbase.join("invitation-accepted");
    let hook_out = alice.confbase.join("hook.out");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho \"$REPLACE $KARTEI_NS\" > '{0}.tmp'\nmv '{0}.tmp' '{0}'\n",
            hook_out.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    // Real `tinc invite --replace`, which needs alice's Address for the URL.
    let hosts_alice = alice.confbase.join("hosts/alice");
    fs::write(
        &hosts_alice,
        fs::read_to_string(&hosts_alice).unwrap()
            + &format!("Address = 127.0.0.1 {}\n", alice.port),
    )
    .unwrap();
    let alice_paths = cli_paths(alice.confbase.clone());
    let now = SystemTime::now();
    let err = invite(&alice_paths, None, "bob", false, &[], now).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    let env = [("KARTEI_NS".to_owned(), "mic92".to_owned())];
    let url = invite(&alice_paths, None, "bob", true, &env, now)
        .unwrap()
        .url;
    assert_eq!(alice.ctl().reload(), 0);

    let key = tmp.path().join("newbob.priv");
    if let Err(err) = join(&url, &Mode::IdentityOnly(Some(key.clone()))) {
        panic!("join: {err:?}\nalice:\n{}", alice.stop());
    }

    let old_b64 = tinc_crypto::b64::encode(&bob.pubkey());
    let overlay_bob = alice.confbase.join("hosts.local/bob");
    assert!(wait_for_file(&overlay_bob));
    let new_host = fs::read_to_string(&overlay_bob).unwrap();
    assert!(
        new_host.starts_with("Subnet = 10.0.0.7/32\nEd25519PublicKey = "),
        "{new_host}"
    );
    assert!(!new_host.contains(&old_b64));
    assert!(fs::read_to_string(&hosts_bob).unwrap().contains(&old_b64));
    assert!(wait_for_file(&hook_out));
    assert_eq!(
        fs::read_to_string(&hook_out).unwrap().trim(),
        format!("{old_b64} mic92")
    );

    // Old bob was kicked and stays out when it retries with the old key.
    alice.wait_for_peer("bob", false, Duration::from_secs(10));
    thread::sleep(Duration::from_millis(1500));
    assert!(!alice.has_active_peer("bob"), "old key got back in");
    bob.stop();

    // New device with the joined key connects as bob.
    let mut newbob = Node::new(tmp.path(), "bob", 0xBB)
        .with_conf(&format!("Ed25519PrivateKeyFile = {}\n", key.display()));
    newbob.write_config_multi(&[&alice], &[&alice]);
    fs::remove_file(newbob.confbase.join("ed25519_key.priv")).unwrap();
    newbob.start();
    alice.wait_for_peer("bob", true, Duration::from_secs(10));
}

/// Android bundle update: rename-swap `hosts/` and reload over the
/// control socket. A peer whose key changed must be dropped and must
/// not get back in with the old key, even with the mtime pinned the way
/// the Nix store does.
#[test]
fn control_reload_after_hosts_swap_drops_rekeyed_peer() {
    let tmp = tmp!("hswap");
    let mut alice = Node::new(tmp.path(), "alice", 0xAA);
    let mut bob = Node::new(tmp.path(), "bob", 0xBB);
    bob.start_dialing(&mut alice);

    let hosts = bob.confbase.join("hosts");
    let new_hosts = bob.confbase.join("hosts.new");
    fs::create_dir(&new_hosts).unwrap();
    fs::copy(hosts.join("bob"), new_hosts.join("bob")).unwrap();
    fs::write(
        new_hosts.join("alice"),
        format!(
            "Ed25519PublicKey = {}\nAddress = 127.0.0.1 {}\n",
            tinc_crypto::b64::encode(&pubkey_from_seed(&[0xEE; 32])),
            alice.port
        ),
    )
    .unwrap();
    let pin = fs::File::options()
        .write(true)
        .open(new_hosts.join("alice"));
    pin.unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    fs::rename(&hosts, bob.confbase.join("hosts.old")).unwrap();
    fs::rename(&new_hosts, &hosts).unwrap();

    let mut bob_ctl = bob.ctl();
    assert_eq!(bob_ctl.reload(), 0);
    bob.wait_for_peer("alice", false, Duration::from_secs(10));
    thread::sleep(Duration::from_millis(1500));
    assert!(
        !bob.has_active_peer("alice"),
        "re-authenticated with stale key"
    );
}

/// `ConnectTo` added while the peer is already connected inbound: the slot
/// follows that conn, so losing it redials.
#[test]
fn connect_to_added_while_connected_redials() {
    let tmp = tmp!("attach");
    let mut alice = Node::new(tmp.path(), "alice", 0xA5);
    let mut bob = Node::new(tmp.path(), "bob", 0xB5);
    bob.start_dialing(&mut alice);

    alice.write_config(&bob, true);
    assert_eq!(alice.ctl().reload(), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !alice.log().contains("Already connected to bob") {
        assert!(Instant::now() < deadline, "{}", alice.log());
        thread::sleep(Duration::from_millis(20));
    }

    bob.stop();
    bob.write_config(&alice, false);
    bob.start();
    alice.wait_for_peer("bob", true, Duration::from_secs(15));
}
