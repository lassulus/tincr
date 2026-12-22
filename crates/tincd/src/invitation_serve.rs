//! Daemon-side invitation handler.
//!
//! Flow: SPTPS handshake (label `"tinc invitation"`, 15 bytes, NOT
//! NUL-terminated) → type-0 cookie (18B) → claim the invitation for the
//! joiner's connection key, check expiry, parse `Name =` → send file
//! (type-0, 1024B chunks) + empty type-1 → receive type-1 pubkey → write
//! `hosts/{name}` → send empty type-2 ack.
//!
//! How an interrupted join goes on: [`tinc_conf::invitations`].

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tinc_conf::HostDirs;
use tinc_conf::invitations::{self, Claim, State};

use tinc_conf::read_pem;
use tinc_crypto::b64;
use tinc_crypto::invite::{COOKIE_LEN, Headers, cookie_filename, strip_headers};

use std::io;
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::str;
use tinc_crypto::sign::{PUBLIC_LEN, SigningKey};
use tinc_proto::check_id;

// expanded[64] || public[32]. Same as keys.rs::PRIVATE_BLOB_LEN (module-local there).
const PRIVATE_BLOB_LEN: usize = 96;
const TY_PRIVATE: &str = "ED25519 PRIVATE KEY";

/// Chunk size matched for wire-shape parity with C tincd.
pub(crate) const CHUNK_SIZE: usize = 1024;

/// Invitation handshake phase.
#[derive(Debug)]
pub(crate) enum InvitePhase {
    /// `joiner` is the public key the connection authenticates.
    WaitingCookie { joiner: [u8; PUBLIC_LEN] },
    WaitingPubkey {
        name: String,
        headers: Headers,
        claim: Claim,
    },
    /// Post-ACK terminal state; any further record terminates the conn.
    Done,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ServeError {
    #[error("unexpected record: {0}")]
    UnexpectedRecord(String),
    #[error("the invitation does not exist, was used up or belongs to another device")]
    NonExisting,
    /// The joiner is no longer the member it became with this invitation.
    #[error("the invitation was used, and the key it registered was removed or replaced since")]
    Revoked,
    #[error("expired invitation")]
    Expired,
    /// First line isn't `Name = <valid-id>`, or name == myself.
    #[error("invalid invitation file: {0}")]
    BadInvitationFile(String),
    /// Newline in pubkey = config-injection attempt.
    #[error("invalid public key from invited node")]
    BadPubkey,
    /// Don't overwrite: would replace a known key.
    #[error("host config file {} already exists", .0.display())]
    HostFileExists(PathBuf),
    /// Replace-invite whose pinned key no longer matches the host file.
    #[error(
        "key of {0} changed since the invitation was issued. The invitation is used up, issue a new one"
    )]
    KeyChanged(String),
    /// The invitation is there to get rid of this key.
    #[error("the new device of {0} still uses the key that was to be replaced")]
    SameKey(String),
    #[error("I/O error on {}: {err}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        err: io::Error,
    },
}

fn io_err(path: &Path) -> impl Fn(io::Error) -> ServeError + '_ {
    move |err| ServeError::Io {
        path: path.to_owned(),
        err,
    }
}

/// Load `confbase/invitations/ed25519_key.priv`. `Ok(None)` if absent (no
/// invites yet).
///
/// # Errors
/// `Io` for failures other than ENOENT; `BadInvitationFile` for PEM parse
/// failures (the operator needs to know).
pub(crate) fn read_invitation_key(confbase: &Path) -> Result<Option<SigningKey>, ServeError> {
    let path = confbase.join("invitations").join("ed25519_key.priv");
    let f = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ServeError::Io { path, err }),
    };
    let blob = read_pem(f, TY_PRIVATE, PRIVATE_BLOB_LEN)
        .map_err(|e| ServeError::BadInvitationFile(format!("invitation key PEM: {e}")))?;
    let mut arr = [0u8; PRIVATE_BLOB_LEN];
    arr.copy_from_slice(&blob);
    Ok(Some(SigningKey::from_blob(&arr)))
}

// Hoisted from tinc-tools/src/cmd/join.rs.

/// Tokenizer for `Key = Value`. `Port = 655` → `("Port", "655")`.
/// `Port` → `("Port", "")`.
fn split_var(line: &str) -> Option<(&str, &str)> {
    let key_end = line.find(['\t', ' ', '=']).unwrap_or(line.len());
    let key = &line[..key_end];
    if key.is_empty() {
        return None;
    }
    let rest = &line[key_end..];
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('=').unwrap_or(rest);
    let val = rest.trim_start_matches([' ', '\t']);
    Some((key, val))
}

fn parse_name_line(line: &str) -> Option<&str> {
    let (k, v) = split_var(line)?;
    if k.eq_ignore_ascii_case("Name") {
        Some(v)
    } else {
        None
    }
}

#[derive(Debug)]
pub(crate) struct Served {
    /// What goes on the wire, headers stripped.
    pub contents: Vec<u8>,
    pub name: String,
    pub headers: Headers,
    pub claim: Claim,
}

/// Type-0 (cookie) handler.
///
/// # Errors
/// `NonExisting`, `Expired`, `BadInvitationFile` or `Io`.
pub(crate) fn serve_cookie(
    dir: &Path,
    inv_key: &SigningKey,
    cookie: &[u8; COOKIE_LEN],
    joiner: [u8; PUBLIC_LEN],
    myname: &str,
    invitation_lifetime: Duration,
) -> Result<Served, ServeError> {
    let hash = cookie_filename(cookie, inv_key.public_key());
    let claim = Claim::take(dir, &hash, joiner)
        .map_err(io_err(&dir.join(&hash)))?
        .ok_or(ServeError::NonExisting)?;
    let (_, path) = claim.current().ok_or(ServeError::NonExisting)?;
    invitations::time_left(path, SystemTime::now(), invitation_lifetime)
        .map_err(io_err(path))?
        .ok_or(ServeError::Expired)?;
    let raw = fs::read(path).map_err(io_err(path))?;
    let (headers, contents) = strip_headers(&raw);
    let first_line = contents
        .iter()
        .position(|&b| b == b'\n')
        .and_then(|i| contents.get(..i))
        .unwrap_or(contents);
    let first_line = str::from_utf8(first_line)
        .map_err(|_| ServeError::BadInvitationFile("first line not UTF-8".into()))?;

    // :277: five checks (Name, check_id, != myname) → one error
    let invited_name = parse_name_line(first_line)
        .filter(|n| check_id(n))
        .filter(|n| *n != myname)
        .map(str::to_owned)
        .ok_or_else(|| {
            ServeError::BadInvitationFile(format!("first line not `Name = X`: {first_line:?}"))
        })?;

    Ok(Served {
        contents: contents.to_vec(),
        name: invited_name,
        headers,
        claim,
    })
}

/// The type-1 record. Both sides of the base64 are fixed, so nothing a
/// joiner sends can add lines to its host file.
pub(crate) fn parse_pubkey(record: &[u8]) -> Result<[u8; PUBLIC_LEN], ServeError> {
    str::from_utf8(record)
        .ok()
        .and_then(b64::decode)
        .and_then(|key| key.try_into().ok())
        .ok_or(ServeError::BadPubkey)
}

/// Whether the device behind `claim` may become `name` with the node key
/// `key`, and what is left to do for it. `current` is the key `name` has in
/// our hosts/, `pinned` the one a replace-invite is for.
///
/// # Errors
/// `NonExisting`, `Revoked`, `SameKey`, `KeyChanged` or `HostFileExists`.
pub(crate) fn admit(
    claim: &Claim,
    hosts: &HostDirs,
    name: &str,
    pinned: Option<&str>,
    current: Option<[u8; PUBLIC_LEN]>,
    key: &[u8; PUBLIC_LEN],
) -> Result<Admit, ServeError> {
    let (state, _) = claim.current().ok_or(ServeError::NonExisting)?;
    let is_pinned = |k: &[u8; PUBLIC_LEN]| pinned.and_then(b64::decode).as_deref() == Some(k);
    if is_pinned(key) {
        return Err(ServeError::SameKey(name.to_owned()));
    }
    // Anybody can send the key a member already has. Only its owner comes
    // back to finish.
    let registered = claim.belongs_to(key) && current == Some(*key);
    match state {
        State::Done if registered => Ok(Admit::Done),
        // Removing a member also ends what its invitation is good for.
        State::Done => Err(ServeError::Revoked),
        _ if registered => Ok(Admit::Registered),
        _ if pinned.is_some() && !current.as_ref().is_some_and(is_pinned) => {
            Err(ServeError::KeyChanged(name.to_owned()))
        }
        _ if pinned.is_none() && hosts.exists(name) => {
            Err(ServeError::HostFileExists(hosts.file(name)))
        }
        _ => Ok(Admit::New),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admit {
    New,
    /// We stopped after writing the host file last time.
    Registered,
    /// It only missed the confirmation.
    Done,
}

/// Writes the host file of a new node, or its new key into the one it has.
///
/// # Errors
/// `Io`
pub(crate) fn write_key(
    hosts: &HostDirs,
    name: &str,
    key: &[u8; PUBLIC_LEN],
) -> Result<PathBuf, ServeError> {
    if let Some(o) = hosts.overlay() {
        fs::create_dir_all(o).map_err(io_err(o))?;
    }
    let old = if hosts.exists(name) {
        fs::read_to_string(hosts.file(name)).map_err(io_err(&hosts.file(name)))?
    } else {
        String::new()
    };
    let host_path = hosts.write_path(name);
    write_host_file(&host_path, &replace_key(&old, &b64::encode(key)))?;
    Ok(host_path)
}

/// `old` with every Ed25519 public key form removed and the new key
/// appended.
fn replace_key(old: &str, pubkey_b64: &str) -> String {
    let mut out = String::with_capacity(old.len() + 64);
    let mut in_pem = false;
    for line in old.lines() {
        if in_pem {
            in_pem = !line.starts_with("-----END ED25519 PUBLIC KEY-----");
            continue;
        }
        if line.starts_with("-----BEGIN ED25519 PUBLIC KEY-----") {
            in_pem = true;
            continue;
        }
        let key = split_var(line).map_or("", |(k, _)| k);
        if key.eq_ignore_ascii_case("Ed25519PublicKey")
            || key.eq_ignore_ascii_case("Ed25519PublicKeyFile")
        {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("Ed25519PublicKey = ");
    out.push_str(pubkey_b64);
    out.push('\n');
    out
}

/// A crash leaves the old file or none, never a part. An empty one would
/// block the name for every later invitation.
fn write_host_file(host_path: &Path, contents: &str) -> Result<(), ServeError> {
    let tmp = host_path.with_extension("tmp");
    let write = || -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, host_path)
    };
    write().map_err(|err| {
        let _ = fs::remove_file(&tmp);
        ServeError::Io {
            path: host_path.to_owned(),
            err,
        }
    })
}

/// Use [`CHUNK_SIZE`] for wire parity.
///
/// # Panics
/// If `chunk_size == 0`.
#[must_use]
pub(crate) fn chunk_file(contents: &[u8], chunk_size: usize) -> Vec<&[u8]> {
    assert!(chunk_size > 0, "chunk_size must be nonzero");
    contents.chunks(chunk_size).collect()
}

// tests.

#[cfg(test)]
mod tests {
    use super::*;
    use tinc_conf::write_pem;

    use crate::testutil::TmpDir;

    fn test_key() -> SigningKey {
        SigningKey::from_seed(&[7u8; 32])
    }

    fn setup_invitation(tag: &str, body: &str) -> TmpDir {
        let tmp = TmpDir::new(tag);
        let dir = tmp.path().join("invitations");
        fs::create_dir_all(&dir).unwrap();
        let hash = cookie_filename(&[0x42; COOKIE_LEN], test_key().public_key());
        fs::write(dir.join(hash), body).unwrap();
        tmp
    }

    const WEEK: Duration = Duration::from_hours(168);
    const JOINER: [u8; PUBLIC_LEN] = [0x11; PUBLIC_LEN];

    fn serve(tmp: &TmpDir, joiner: [u8; PUBLIC_LEN]) -> Result<Served, ServeError> {
        let dir = tmp.path().join("invitations");
        let cookie = [0x42; COOKIE_LEN];
        serve_cookie(&dir, &test_key(), &cookie, joiner, "alice", WEEK)
    }

    /// Headers are parsed off and never reach the invitee.
    #[test]
    fn serve_cookie_strips_headers() {
        let body = "#replace abc\n#env KARTEI_NS=mic92\nName = bob\nConnectTo = alice\n";
        let tmp = setup_invitation("replace", body);
        let s = serve(&tmp, JOINER).unwrap();
        assert_eq!(s.contents, b"Name = bob\nConnectTo = alice\n");
        assert_eq!(s.name, "bob");
        assert_eq!(s.headers.replace.as_deref(), Some("abc"));
        assert_eq!(s.headers.env, [("KARTEI_NS".into(), "mic92".into())]);
    }

    #[test]
    fn serve_cookie_expired() {
        let tmp = setup_invitation("expired", "Name = bob\n");
        let dir = tmp.path().join("invitations");
        let old = SystemTime::now() - WEEK - Duration::from_secs(1);
        let file = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // Claiming it does not renew it.
        for _ in 0..2 {
            let err = serve(&tmp, JOINER).unwrap_err();
            assert!(matches!(err, ServeError::Expired), "{err:?}");
        }
    }

    /// `Name` has to come first, be a valid node name (it becomes a path)
    /// and not ours.
    #[test]
    fn serve_cookie_bad_name() {
        for body in [
            "Port = 655\nName = bob\n",
            "Name = alice\n",
            "Name = ../etc/passwd\n",
        ] {
            let tmp = setup_invitation("bad-name", body);
            let err = serve(&tmp, JOINER).unwrap_err();
            assert!(matches!(err, ServeError::BadInvitationFile(_)), "{body}");
        }
    }

    // finalize.

    /// Not a key: refused before anything is written. A newline would add
    /// a second config line.
    #[test]
    fn pubkey_shapes() {
        let good = b64::encode(&JOINER);
        assert_eq!(parse_pubkey(good.as_bytes()).unwrap(), JOINER);
        let long = format!("{good}A");
        let pad = format!("{}=", &good[..42]);
        let newline = format!("{good}\nPort = 0");
        for bad in [&good[..42], &long, &pad, &newline] {
            let err = parse_pubkey(bad.as_bytes()).unwrap_err();
            assert!(matches!(err, ServeError::BadPubkey), "{bad:?}: {err:?}");
        }
    }

    /// Replace keeps everything but the key lines and writes to the
    /// overlay, a read-only `hosts/` is never touched.
    #[test]
    fn write_key_replaces_only_the_key() {
        let tmp = TmpDir::new("fin-replace");
        let overlay = tmp.path().join("ov");
        fs::create_dir_all(tmp.path().join("hosts")).unwrap();
        let dirs = HostDirs::new(tmp.path(), Some(overlay.clone()));
        let old = "# Bob <bob@example.org>\nSubnet = 10.0.0.7\nEd25519PublicKeyFile = x\n\
                   ed25519publickey = abc\n-----BEGIN ED25519 PUBLIC KEY-----\nabc\n\
                   -----END ED25519 PUBLIC KEY-----\nPort = 655\n";
        fs::write(tmp.path().join("hosts/bob"), old).unwrap();

        let path = write_key(&dirs, "bob", &JOINER).unwrap();
        assert_eq!(path, overlay.join("bob"));
        let new = b64::encode(&JOINER);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "# Bob <bob@example.org>\nSubnet = 10.0.0.7\nPort = 655\nEd25519PublicKey = {new}\n"
            )
        );
        assert_eq!(
            fs::read_to_string(tmp.path().join("hosts/bob")).unwrap(),
            old
        );
    }

    /// Who may register which key. The rows are pinned key, current key of
    /// bob, key sent. The device connected with key 1.
    #[test]
    fn admit_rules() {
        let tmp = setup_invitation("admit", "Name = bob\n");
        fs::create_dir_all(tmp.path().join("hosts")).unwrap();
        let hosts = HostDirs::new(tmp.path(), None);
        let claim = serve(&tmp, [1; PUBLIC_LEN]).unwrap().claim;
        let key = |k: u8| [k; PUBLIC_LEN];
        let ask = |pinned: Option<u8>, current: Option<u8>, sent: u8| {
            let bob = tmp.path().join("hosts/bob");
            match current {
                Some(_) => fs::write(bob, "").unwrap(),
                None => drop(fs::remove_file(bob)),
            }
            let pinned = pinned.map(|p| b64::encode(&key(p)));
            let current = current.map(key);
            admit(
                &claim,
                &hosts,
                "bob",
                pinned.as_deref(),
                current,
                &key(sent),
            )
        };
        assert_eq!(ask(None, None, 1).unwrap(), Admit::New);
        assert_eq!(ask(None, None, 2).unwrap(), Admit::New);
        assert_eq!(ask(None, Some(1), 1).unwrap(), Admit::Registered);
        assert_eq!(ask(Some(3), Some(3), 1).unwrap(), Admit::New);
        assert_eq!(ask(Some(3), Some(1), 1).unwrap(), Admit::Registered);
        // Taken by another key, also if the device just sends that key.
        for sent in [1, 2] {
            let err = ask(None, Some(2), sent).unwrap_err();
            assert!(matches!(err, ServeError::HostFileExists(_)));
            let err = ask(Some(3), Some(2), sent).unwrap_err();
            assert!(matches!(err, ServeError::KeyChanged(_)));
        }
        let err = ask(Some(3), None, 1).unwrap_err();
        assert!(matches!(err, ServeError::KeyChanged(_)));
        let err = ask(Some(1), Some(1), 1).unwrap_err();
        assert!(matches!(err, ServeError::SameKey(_)));

        claim.finish(&key(1)).unwrap();
        assert_eq!(ask(Some(3), Some(1), 1).unwrap(), Admit::Done);
        for current in [None, Some(2)] {
            let err = ask(None, current, 1).unwrap_err();
            assert!(matches!(err, ServeError::Revoked));
        }
    }

    // chunk_file.

    #[test]
    fn chunk_file_exact_multiple() {
        let data = vec![0xAAu8; 2048];
        let chunks = chunk_file(&data, 1024);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 1024);
        assert_eq!(chunks[1].len(), 1024);
    }

    #[test]
    fn chunk_file_with_remainder() {
        let data = vec![0xBBu8; 2049];
        let chunks = chunk_file(&data, 1024);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 1024);
        assert_eq!(chunks[1].len(), 1024);
        assert_eq!(chunks[2].len(), 1);
    }

    #[test]
    fn chunk_file_empty() {
        let data: &[u8] = &[];
        let chunks = chunk_file(data, 1024);
        assert!(chunks.is_empty(), "{chunks:?}");
    }

    // read_invitation_key.

    #[test]
    fn read_invitation_key_missing() {
        let tmp = TmpDir::new("key-missing");
        let r = read_invitation_key(tmp.path()).unwrap();
        assert!(r.is_none());
    }

    #[test]
    fn read_invitation_key_valid() {
        let tmp = TmpDir::new("key-valid");
        let inv_dir = tmp.path().join("invitations");
        fs::create_dir_all(&inv_dir).unwrap();

        let key = test_key();
        let blob = key.to_blob();
        let f = File::create(inv_dir.join("ed25519_key.priv")).unwrap();
        write_pem(f, TY_PRIVATE, &blob).unwrap();

        let loaded = read_invitation_key(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.public_key(), key.public_key());
    }

    // split_var (hoisted parser sanity).

    #[test]
    fn split_var_forms() {
        assert_eq!(split_var("Name = bob"), Some(("Name", "bob")));
        assert_eq!(split_var("Name=bob"), Some(("Name", "bob")));
        assert_eq!(split_var("Name\tbob"), Some(("Name", "bob")));
        assert_eq!(split_var("Name"), Some(("Name", "")));
        assert_eq!(split_var(""), None);
        assert_eq!(split_var(" "), None);
        assert_eq!(split_var("=655"), None);
    }

    #[test]
    fn parse_name_line_case_insensitive() {
        assert_eq!(parse_name_line("Name = bob"), Some("bob"));
        assert_eq!(parse_name_line("name = bob"), Some("bob"));
        assert_eq!(parse_name_line("NAME = bob"), Some("bob"));
        assert_eq!(parse_name_line("Port = 655"), None);
    }
}
