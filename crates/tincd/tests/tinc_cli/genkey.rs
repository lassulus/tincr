use super::Conf;
use std::fs;

/// The old key is `#`-commented in both files and a fresh one
/// appended.
#[test]
fn generate_keys_rotates() {
    let conf = Conf::init("alice");
    let private_before = conf.read("ed25519_key.priv");
    let host_before = conf.read("hosts/alice");

    let run = conf.tinc(&["generate-ed25519-keys"]);
    assert!(
        run.stderr.contains("Generating Ed25519 key pair"),
        "{}",
        run.stderr
    );
    run.succeeds();

    let private_after = conf.read("ed25519_key.priv");
    for line in private_before.lines() {
        assert!(
            private_after.contains(&format!("#{line}\n")),
            "{private_after}"
        );
    }
    assert_eq!(private_after.matches("-----BEGIN ED25519").count(), 2);
    assert_eq!(
        private_after.matches("\n-----BEGIN ").count(),
        1,
        "one live block"
    );

    let host_after = conf.read("hosts/alice");
    assert_eq!(host_after.matches("#Ed25519PublicKey").count(), 1);
    let live: Vec<&str> = host_after
        .lines()
        .filter(|line| line.starts_with("Ed25519PublicKey"))
        .collect();
    assert_eq!(live.len(), 1);
    assert!(!host_before.contains(live[0]), "key did not change");
}

/// A key pair for a node that is configured elsewhere.
#[test]
fn generate_keys_without_tinc_conf() {
    let conf = Conf::bare();
    conf.tinc(&["generate-ed25519-keys"]).succeeds();
    assert!(
        conf.read("ed25519_key.priv")
            .starts_with("-----BEGIN ED25519 PRIVATE KEY-----")
    );
    assert!(
        conf.read("ed25519_key.pub")
            .starts_with("Ed25519PublicKey = ")
    );
}

/// The daemon would not find a key next to a broken tinc.conf.
#[test]
fn generate_keys_needs_name_in_tinc_conf() {
    let conf = Conf::bare();
    fs::write(conf.base().join("tinc.conf"), "Port = 655\n").unwrap();
    conf.tinc(&["generate-ed25519-keys"])
        .fails_with("Could not find Name");
}

/// Of this node, or of a key file without any configuration.
#[test]
fn public_key_of_private_key() {
    let conf = Conf::init("alice");
    let key = conf.tinc(&["public-key"]).succeeds();
    assert!(
        conf.read("hosts/alice")
            .contains(&format!("Ed25519PublicKey = {key}"))
    );

    let file = conf.base().join("ed25519_key.priv");
    let bare = Conf::bare();
    assert_eq!(
        bare.tinc(&["public-key", file.to_str().unwrap()])
            .succeeds(),
        key
    );
    bare.tinc(&["public-key"]).fails_with("ed25519_key.priv");
}
