use super::finalize::split_var;
use super::wire::{parse_greeting_line1, parse_greeting_line2};
use super::*;

use crate::cmd::invite;
use crate::keypair;
use crate::testutil::ConfDir;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::str;
use std::time::SystemTime;
use tinc_crypto::invite::SLUG_LEN;

// parse_url

/// `parse_url` Ok-path table: `(prefix, expected_host, expected_port)`.
/// The slug is appended; we only test host/port extraction here.
#[test]
fn url_ok() {
    let slug = "a".repeat(SLUG_LEN);
    #[rustfmt::skip]
        let cases: &[(&str, &str, &str)] = &[
            //          (prefix,               host,           port)
            ("host.example:1234/",  "host.example", "1234"),
            // default port
            ("host.example/",       "host.example", "655"),
            // IPv6 with brackets → brackets stripped
            ("[::1]:655/",          "::1",          "655"),
            // IPv6 no port
            ("[fe80::1]/",          "fe80::1",      "655"),
            // the link for phones
            ("tinc://join/[::1]:1234/", "::1",      "1234"),
        ];
    for (prefix, host, port) in cases {
        let url = format!("{prefix}{slug}");
        let p = parse_url(&url).unwrap();
        assert_eq!(p.host, *host, "url: {url:?}");
        assert_eq!(p.port, *port, "url: {url:?}");
    }
}

#[test]
fn url_roundtrip_with_invite() {
    // Real URL from invite() — proves the producer/consumer agree.
    let inviter = ConfDir::init("alice").append_host("alice", "Address = vpn.example\n");
    let inviter = inviter.paths();

    let r = invite::invite(inviter, None, "bob", false, &[], SystemTime::now()).unwrap();
    let p = parse_url(&r.url).unwrap();
    assert_eq!(p.host, "vpn.example");
    assert_eq!(p.port, "655");

    // The key_hash from the URL must match the invitation key on
    // disk. (This is the same check `invite_full_flow` does, but
    // through `parse_url` instead of `parse_slug`.)
    let inv_key = keypair::read_private(&inviter.invitation_key()).unwrap();
    assert_eq!(
        p.key_hash,
        tinc_crypto::invite::key_hash(inv_key.public_key())
    );
}

#[test]
fn url_err() {
    let long = "a".repeat(SLUG_LEN + 1);
    let bad_b64 = "!".repeat(SLUG_LEN); // `!` not in either b64 alphabet
    for url in [
        // bad slug length: short
        "host/short".to_owned(),
        // bad slug length: long
        format!("host/{long}"),
        // no slash at all
        "host:655".to_owned(),
        // 48 chars but not valid b64-url
        format!("host/{bad_b64}"),
    ] {
        assert!(parse_url(&url).is_none(), "url: {url:?}");
    }
}

// split_var — the C tokenizer

#[test]
fn split_var_forms() {
    assert_eq!(split_var("Port = 655"), Some(("Port", "655")));
    assert_eq!(split_var("Port=655"), Some(("Port", "655")));
    assert_eq!(split_var("Port\t655"), Some(("Port", "655")));
    assert_eq!(split_var("Port"), Some(("Port", "")));
    assert_eq!(split_var(""), None);
    assert_eq!(split_var(" "), None); // ws-only → empty key
    assert_eq!(split_var("=655"), None); // empty key (= at pos 0)
}

// greeting parsers

#[test]
fn greeting_line1() {
    assert!(parse_greeting_line1("0 alice 17.7").is_ok());
    assert!(parse_greeting_line1("0 alice 17").is_ok()); // no minor
    assert!(parse_greeting_line1("1 alice 17.7").is_err()); // wrong code
    assert!(parse_greeting_line1("0 alice 16.7").is_err()); // wrong major
    assert!(parse_greeting_line1("0 ../etc 17.7").is_err()); // bad name
    assert!(parse_greeting_line1("0 alice").is_err()); // no version
}

#[test]
fn greeting_line2() {
    assert_eq!(parse_greeting_line2("4 SOMEKEY").unwrap(), "SOMEKEY");
    assert!(parse_greeting_line2("3 KEY").is_err()); // wrong code (3=CHAL_REPLY)
    assert!(parse_greeting_line2("4 ").is_err()); // empty fingerprint
    assert!(parse_greeting_line2("4").is_err()); // no space
}

// What an invitation turns into

fn finalize_join(blob: &[u8], paths: &Paths, force: bool) -> Result<(), CmdError> {
    Invited::parse(blob, force)?.write(paths, &keypair::generate())
}

/// Name only, no chunk 2.
#[test]
fn finalize_minimal_blob() {
    let cd = ConfDir::bare();
    let p = cd.paths();
    let key = keypair::generate();
    let invited = Invited::parse(b"Name = bob\n", false).unwrap();
    assert!(!p.tinc_conf().exists());
    invited.write(p, &key).unwrap();
    assert_eq!(fs::read_to_string(p.tinc_conf()).unwrap(), "Name = bob\n");
    assert_eq!(
        fs::read_to_string(p.host_file("bob")).unwrap(),
        format!("Ed25519PublicKey = {}\n", b64::encode(key.public_key()))
    );
}

/// `VAR_SAFE` filter. `Mode` is SERVER|SAFE → tinc.conf.
/// `Subnet` is HOST|MULTIPLE|SAFE → hosts/bob.
/// `Device` is SERVER but not SAFE → dropped (without --force).
#[test]
fn finalize_var_safe_filter() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let blob = b"\
Name = bob
Mode = switch
Subnet = 10.0.0.2/32
Device = /dev/net/tun
ConnectTo = alice
";
    finalize_join(blob, &p, false).unwrap();

    let conf = fs::read_to_string(p.tinc_conf()).unwrap();
    // Mode (SERVER|SAFE) → tinc.conf. ConnectTo too.
    assert!(conf.contains("Mode = switch\n"));
    assert!(conf.contains("ConnectTo = alice\n"));
    // Device not in tinc.conf — it's not SAFE, dropped.
    assert!(!conf.contains("Device"));

    let host = fs::read_to_string(p.host_file("bob")).unwrap();
    // Subnet (HOST|SAFE) → hosts/bob.
    assert!(host.contains("Subnet = 10.0.0.2/32\n"));
    // Ed25519PublicKey appended after.
    assert!(host.contains("Ed25519PublicKey = "));
}

/// A phone app has no other way to turn on `OnDemand`.
#[test]
fn finalize_accepts_ondemand() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let blob = b"Name = phone\nConnectTo = alice\nAutoConnect = no\nOnDemand = yes\n";
    finalize_join(blob, &p, false).unwrap();

    assert_eq!(
        fs::read_to_string(p.tinc_conf()).unwrap(),
        "Name = phone\nConnectTo = alice\nAutoConnect = no\nOnDemand = yes\n"
    );
}

/// `--force` accepts unsafe vars (with a warning, which we don't
/// capture here — eprintln in lib code).
#[test]
fn finalize_force_accepts_unsafe() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    // Device is SERVER but not SAFE.
    let blob = b"Name = bob\nDevice = /dev/evil\n";
    finalize_join(blob, &p, true).unwrap();

    let conf = fs::read_to_string(p.tinc_conf()).unwrap();
    assert!(conf.contains("Device = /dev/evil\n"));
}

/// Unknown vars dropped silently (well, with eprintln, but no error).
#[test]
fn finalize_unknown_var_dropped() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let blob = b"Name = bob\nNonexistentVariable = foo\n";
    finalize_join(blob, &p, false).unwrap();

    let conf = fs::read_to_string(p.tinc_conf()).unwrap();
    assert!(!conf.contains("Nonexistent"));
}

/// `Ifconfig`/`Route` are recognized (no "unknown variable" warning),
/// not acted on (stub). The placeholder tinc-up is what gets written.
#[test]
fn finalize_ifconfig_recognized_stubbed() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let blob = b"\
Name = bob
Ifconfig = 10.0.0.2/24
Route = 10.0.0.0/8
";
    finalize_join(blob, &p, false).unwrap();

    // Neither went anywhere — they're not in variables[], they're
    // not config lines. They WOULD have generated shell commands
    // in tinc-up.invitation. We just write the placeholder.
    let conf = fs::read_to_string(p.tinc_conf()).unwrap();
    assert!(!conf.contains("Ifconfig"));
    assert!(!conf.contains("Route"));

    // Placeholder tinc-up written, mode 0755.
    let up = p.tinc_up();
    let mode = fs::metadata(&up).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    let body = fs::read_to_string(up).unwrap();
    assert!(body.starts_with("#!/bin/sh"));
}

/// Chunk 2+: host files written verbatim (no SAFE filter), separator
/// dropped, multiple chunks.
#[test]
fn finalize_secondary_chunks() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let sep = invite::SEPARATOR;
    let blob = format!(
        "Name = bob\n\
             ConnectTo = alice\n\
             {sep}\n\
             Name = alice\n\
             Ed25519PublicKey = AAAA\n\
             Address = vpn.example\n\
             {sep}\n\
             Name = carol\n\
             Address = carol.example\n"
    );
    finalize_join(blob.as_bytes(), &p, false).unwrap();

    // alice's host file: verbatim from chunk 2.
    let alice = fs::read_to_string(p.host_file("alice")).unwrap();
    assert_eq!(alice, "Ed25519PublicKey = AAAA\nAddress = vpn.example\n");
    // carol's: verbatim from chunk 3.
    let carol = fs::read_to_string(p.host_file("carol")).unwrap();
    assert_eq!(carol, "Address = carol.example\n");

    // bob's host file (chunk-1 HOST vars + pubkey): no Address
    // (alice's Address went to alice's file, not bob's).
    let bob_host = fs::read_to_string(p.host_file("bob")).unwrap();
    assert!(!bob_host.contains("vpn.example"));
}

/// Chunk-2 is verbatim except vars that name local paths or commands
/// (`*KeyFile`, `Proxy`, `ScriptsInterpreter`), which the inviter has
/// no business setting.
#[test]
fn finalize_secondary_chunk_drops_dangerous_keys() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let sep = invite::SEPARATOR;
    let blob = format!(
        "Name = bob\n\
         {sep}\n\
         Name = alice\n\
         Ed25519PublicKeyFile = /etc/shadow\n\
         ed25519privatekeyfile=/etc/shadow\n\
         PublicKeyFile = /etc/shadow\n\
         PrivateKeyFile = /etc/shadow\n\
         Proxy = exec /bin/sh -c id\n\
         ScriptsInterpreter = /bin/sh\n\
         Ed25519PublicKey = AAAA\n\
         # comment\n\
         Address = vpn.example\n\
         Subnet = 10.0.0.0/24\n"
    );
    finalize_join(blob.as_bytes(), &p, false).unwrap();

    let alice = fs::read_to_string(p.host_file("alice")).unwrap();
    assert_eq!(
        alice,
        "Ed25519PublicKey = AAAA\n# comment\nAddress = vpn.example\nSubnet = 10.0.0.0/24\n"
    );
}

/// `hosts/Bob` and `hosts/bob` are the same file on a case-folding
/// filesystem.
#[test]
fn finalize_self_clobber_is_case_insensitive() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();
    let sep = invite::SEPARATOR;
    let blob = format!("Name = bob\n{sep}\nName = Bob\nAddress = 1.2.3.4\n");
    let CmdError::BadInput(msg) = finalize_join(blob.as_bytes(), &p, false).unwrap_err() else {
        panic!()
    };
    assert!(msg.contains("overwrite our own"));
    assert!(!p.host_file("Bob").exists());
}

/// A later chunk naming us must bail (inviter trying to clobber our host file).
/// `Name = bob` twice in a row doesn't reach that check — the repeat is
/// swallowed inside chunk 1 — so the blob needs a different name (alice) in
/// chunk 2 and bob in chunk 3.
#[test]
fn finalize_self_clobber_detected() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    // chunk 1: Name=bob. chunk 2: Name=alice (legit). chunk 3:
    // Name=bob — the clobber attempt.
    let blob = b"\
Name = bob
Name = alice
Address = x
Name = bob
Ed25519PublicKey = EVIL
";
    let err = finalize_join(blob, &p, false).unwrap_err();
    let CmdError::BadInput(msg) = err else {
        panic!()
    };
    assert!(msg.contains("overwrite our own"));
    assert!(!p.host_file("alice").exists());
}

/// First line not `Name = X` → bail.
#[test]
fn finalize_no_name() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let err = finalize_join(b"Mode = switch\n", &p, false).unwrap_err();
    let CmdError::BadInput(msg) = err else {
        panic!()
    };
    assert!(msg.contains("No Name"));
}

/// Invalid name → bail. Same `check_id` as everywhere else.
#[test]
fn finalize_bad_name() {
    let cd = ConfDir::bare();
    let p = cd.paths().clone();

    let err = finalize_join(b"Name = ../etc\n", &p, false).unwrap_err();
    let CmdError::BadInput(msg) = err else {
        panic!()
    };
    assert!(msg.contains("Invalid Name"));
}

/// Only a private file of ours is an earlier try. The rest could be somebody
/// else's key.
#[test]
fn planted_key_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bob.priv");
    let mode = Mode::IdentityOnly(Some(file.clone()));
    let pending = mode.pending_key().unwrap();
    let ours = mode.node_key().unwrap();
    let again = mode.node_key().unwrap();
    assert_eq!(ours.public_key(), again.public_key());

    fs::set_permissions(&pending, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(mode.node_key().is_err());
    fs::set_permissions(&pending, fs::Permissions::from_mode(0o600)).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::rename(&pending, &elsewhere).unwrap();
    symlink(&elsewhere, &pending).unwrap();
    assert!(mode.node_key().is_err());

    // Put there while we join: replaced, not filled.
    fs::write(&file, "").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
    save_key(&file, &ours).unwrap();
    let saved = fs::metadata(&file).unwrap();
    assert_eq!(saved.permissions().mode() & 0o777, 0o600);
}

/// A key without a config is not from an unfinished join. Registering it
/// could bring back one that is being replaced.
#[test]
fn leftover_key_is_not_reused() {
    let cd = ConfDir::bare();
    let mode = Mode::Full {
        paths: cd.paths(),
        force: false,
    };
    fs::write(cd.paths().ed25519_private(), "").unwrap();
    assert!(mode.preflight().is_err());
    mode.node_key().unwrap();
    mode.preflight().unwrap();
}
