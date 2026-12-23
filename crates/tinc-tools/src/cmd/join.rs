//! `tinc join URL` — accept an invitation and bootstrap a new node.
//!
//! ## What `join` does
//!
//! The pair to `invite`. You receive a URL out-of-band, run join, get
//! a populated confbase. Mechanically:
//!
//! ```text
//! 1. Parse URL → (host, port, key_hash, cookie).
//! 2. Generate our node key and save it as KEY.pending, or take the one an
//!    interrupted join left there. It is our identity in the SPTPS handshake
//!    too.
//! 3. TCP connect(host:port).
//! 4. Send "0 ?<our-pubkey-b64> 17.1\n".
//!    The `?` prefix is what tells the daemon "this is an invitation
//!    redemption, not a normal node connection".
//! 5. Receive two lines:
//!    - "0 <daemon-name> 17.x\n" — its ID greeting.
//!    - "4 <invitation-pubkey-b64>\n" — ACK with the invitation key.
//! 6. Verify: sha512(invitation-pubkey-b64)[..18] == key_hash.
//!    If not, the URL doesn't match this daemon. Bail.
//! 7. Start SPTPS: us=initiator, their key=invitation.
//!    Label = "tinc invitation" (15 bytes, fixed). Stream framing.
//! 8. SPTPS handshake completes → send cookie as record type 0.
//! 9. Daemon recovers filename from sha512(cookie || fingerprint),
//!    ties it to our key (single-use!), reads it, sends contents in
//!    chunks as type-0 records, then a zero-length type-1 record as
//!    terminator.
//! 10. We accumulate type-0 chunks. On type-1 we parse and check them,
//!     and send our pubkey back as type-1 record.
//! 11. Daemon writes pubkey to hosts/OURNAME, sends type-2 (zero-len)
//!     as ack.
//! 12. We write the key, hosts/* and then tinc.conf.
//! ```
//!
//! Until step 12 the confbase holds nothing but the pending key. If the join
//! stops anywhere, the same command starts over with that key, and a tincr
//! daemon serves it again. C tinc and older versions do not.
//!
//! ## Limitations
//!
//! - Requires `-c` or an empty confbase; no fallback to a randomly named
//!   netname when the target is already populated.
//! - `Ifconfig`/`Route` keywords in the invitation are recognized but not
//!   turned into per-platform scripts; a placeholder `tinc-up` is written.
//! - No tty prompts, no RSA keygen, no port-availability probe.
//!
//! Accumulated invitation data is capped at 1 MiB (a 1000-node mesh's
//! invitation is ~50 KiB); the safe-variable filter matches names exactly
//! via `tinc-conf::vars::lookup`.

use std::mem;

mod finalize;
mod url;
mod wire;

#[cfg(all(test, unix))]
mod tests;

use finalize::Invited;
pub use url::{ParsedUrl, parse_url};

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nix::fcntl::OFlag;
use nix::unistd::geteuid;
use tinc_conf::write_pem;
use tinc_crypto::b64;
use tinc_crypto::invite::fingerprint_hash;
use tinc_crypto::os_rng;
use tinc_crypto::sign::{PUBLIC_LEN, SigningKey};
use tinc_sptps::{Framing, Output, Role, Sptps};

use crate::keypair;
use crate::names::Paths;

use super::{CmdError, OpenKind, io_err, makedir, open_nofollow};

use wire::{PROT_MAJOR, parse_greeting_line1, parse_greeting_line2, recv_line};

/// SPTPS handshake label. Both sides hardcode this string, without a
/// trailing NUL — the label bytes must match C tinc exactly for the
/// handshake to succeed.
const INVITE_LABEL: &[u8] = b"tinc invitation";

/// `PROT_MINOR` in the outgoing greeting is hardcoded `1` (not the real
/// minor version) to match what the C client puts on the wire; the daemon
/// ignores it anyway.
const PROT_MINOR_SENT: u32 = 1;

/// Hard cap on accumulated invitation data. 1 MiB is ~20× a realistic
/// invitation from a 1000-node mesh.
const MAX_DATA: usize = 1 << 20;

/// Socket read timeout, matching the C client's 5-second select timeout.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// For everything after the greeting. Each read has [`READ_TIMEOUT`], but the
/// inviter could send a little for ever.
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(60);

/// Per address. The kernel alone would try a silent one for two minutes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What to do with the invitation once the daemon hands it over.
pub enum Mode<'a> {
    /// Write tinc.conf, hosts/*, key and tinc-up into `paths`.
    Full { paths: &'a Paths, force: bool },
    /// Register a fresh key with the inviter and keep only that key, in
    /// the given file or on stdout. For hosts whose config is deployed by
    /// other means.
    IdentityOnly(Option<PathBuf>),
}

impl Mode<'_> {
    /// Checked before connecting, so "file exists" is not discovered when
    /// the invitation is used up.
    fn preflight(&self) -> Result<(), CmdError> {
        let existing = match self {
            Mode::Full { paths, .. } => {
                if let Some(confdir) = &paths.confdir {
                    makedir(confdir, 0o755)?;
                }
                makedir(&paths.confbase, 0o755)?;
                paths.tinc_conf()
            }
            Mode::IdentityOnly(Some(key)) => key.clone(),
            Mode::IdentityOnly(None) => return Ok(()),
        };
        // Any key but the one of an unfinished join is not ours to register.
        let key = self
            .key_path()
            .filter(|_| !self.pending_key().is_some_and(|p| p.exists()));
        for path in [Some(existing), key].into_iter().flatten() {
            if path.exists() {
                return Err(CmdError::BadInput(format!(
                    "{} already exists!",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    fn key_path(&self) -> Option<PathBuf> {
        match self {
            Mode::Full { paths, .. } => Some(paths.ed25519_private()),
            Mode::IdentityOnly(key) => key.clone(),
        }
    }

    /// Where the node key waits for the inviter's confirmation.
    fn pending_key(&self) -> Option<PathBuf> {
        Some(self.key_path()?.with_added_extension("pending"))
    }

    fn node_key(&self) -> Result<SigningKey, CmdError> {
        let Some(path) = self.pending_key() else {
            return Ok(keypair::generate());
        };
        if let Some(key) = read_own_key(&path)? {
            return Ok(key);
        }
        let key = keypair::generate();
        save_key(&path, &key)?;
        Ok(key)
    }

    /// The inviter has confirmed `key`. The pending key goes last, so that
    /// all of this can be repeated.
    fn finish(&self, invited: &Invited, key: &SigningKey) -> Result<(), CmdError> {
        let (Some(path), Some(pending)) = (self.key_path(), self.pending_key()) else {
            return Ok(());
        };
        save_key(&path, key)?;
        if let Mode::Full { paths, .. } = self {
            invited.write(paths, key)?;
        }
        // The join is complete, trying again would only find that.
        if let Err(e) = fs::remove_file(&pending) {
            eprintln!("Could not remove {}: {e}", pending.display());
        }
        Ok(())
    }
}

/// The key an earlier try saved. The directory may be open to others: what
/// they could have put there or read must not become our identity.
fn read_own_key(path: &Path) -> Result<Option<SigningKey>, CmdError> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NOFOLLOW.bits() | OFlag::O_NONBLOCK.bits())
        .open(path)
    {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        file => file.map_err(io_err(path))?,
    };
    let meta = file.metadata().map_err(io_err(path))?;
    if !meta.is_file() || meta.uid() != geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(CmdError::BadInput(format!(
            "{} is not a private file of ours. Remove it to start over.",
            path.display()
        )));
    }
    keypair::read_private_from(file, path)
        .map(Some)
        .map_err(|e| CmdError::BadInput(e.to_string()))
}

/// Never half a key: the next try reads it back. Always a new private file,
/// whatever others may have put at `path`.
fn save_key(path: &Path, key: &SigningKey) -> Result<(), CmdError> {
    let tmp = path.with_added_extension("tmp");
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(io_err(tmp)(e)),
        _ => {}
    }
    let mut f = open_nofollow(&tmp, OpenKind::CreateExcl, 0o600)?;
    write_pem(&mut f, keypair::TY_PRIVATE, &key.to_blob())
        .and_then(|()| f.sync_all())
        .map_err(io_err(&tmp))?;
    fs::rename(&tmp, path).map_err(io_err(path))
}

/// `tinc join URL`. In `Full` mode `paths` should be a fresh confbase.
///
/// # Errors
/// `JoinUnreachable`, `JoinRefused`, or anything else. Only the pending key is
/// left behind then. The next call goes on with it.
pub fn join(url: &str, mode: &Mode<'_>) -> Result<(), CmdError> {
    let parsed =
        parse_url(url).ok_or_else(|| CmdError::BadInput("Invalid invitation URL.".into()))?;
    mode.preflight()?;

    let key = mode.node_key()?;
    let pubkey_b64 = b64::encode(key.public_key());
    let (mut sock, mut buf, fingerprint) =
        greet(&parsed, &pubkey_b64).map_err(|e| CmdError::JoinUnreachable(e.to_string()))?;

    // Verify the URL's key hash: proof the daemon holds the invitation key.
    // `fingerprint_hash` over the b64 string exactly as received; decoding and
    // re-encoding via `key_hash` could switch alphabets and change the hash.
    // `tinc invite` replaces the key once no invitation is open, so an old URL
    // ends up here too.
    if fingerprint_hash(&fingerprint) != parsed.key_hash {
        return Err(CmdError::JoinRefused(format!(
            "The inviter has a different invitation key ({fingerprint:?}). \
             The invitation is too old, or the URL is wrong. Ask for a new one."
        )));
    }

    // Decode the daemon's pubkey for SPTPS.
    let his_pub = b64::decode(&fingerprint)
        .and_then(|v| <[u8; PUBLIC_LEN]>::try_from(v).ok())
        .ok_or_else(|| CmdError::BadInput("Invalid pubkey from peer".into()))?;

    // initiator=true (we connected), datagram=false (TCP stream).
    // replaywin=0 (stream mode ignores it; matches the test harness).
    let (mut sptps, mut outputs) = Sptps::start(
        Role::Initiator,
        Framing::Stream,
        SigningKey::from_blob(&key.to_blob()),
        his_pub,
        INVITE_LABEL,
        0,
        &mut os_rng(),
    );

    let mut data: Vec<u8> = Vec::new(); // accumulated type-0 records
    // Set once the inviter has our cookie, which ties the invitation to our key.
    let mut advice: Option<&str> = None;
    let mut answered = false;
    let deadline = Instant::now() + EXCHANGE_TIMEOUT;
    let mut invited: Option<Invited> = None;
    let mut chunk = vec![0u8; 4096];

    'exchange: loop {
        for o in mem::take(&mut outputs) {
            match o {
                Output::Wire { bytes, .. } => sock
                    .write_all(&bytes)
                    .map_err(|e| lost(advice, format!("send: {e}")))?,
                Output::HandshakeDone => {
                    advice = Some(match mode {
                        Mode::IdentityOnly(None) => "Ask for a new invitation.",
                        _ => "Try the same command again.",
                    });
                    send_record(&mut sptps, &mut sock, 0, &parsed.cookie[..])?;
                }
                Output::Record {
                    record_type: 0,
                    bytes,
                } => {
                    if data.len() + bytes.len() > MAX_DATA {
                        return Err(CmdError::BadInput(
                            "Invitation data exceeds size limit".into(),
                        ));
                    }
                    data.extend_from_slice(&bytes);
                }
                Output::Record { record_type: 1, .. } => {
                    let force = matches!(mode, Mode::Full { force: true, .. });
                    invited = Some(Invited::parse(&data, force)?);
                    if matches!(mode, Mode::IdentityOnly(None)) {
                        // The only copy: rather too early than lost.
                        write_pem(io::stdout().lock(), keypair::TY_PRIVATE, &key.to_blob())
                            .map_err(io_err("<stdout>"))?;
                    }
                    send_record(&mut sptps, &mut sock, 1, pubkey_b64.as_bytes())?;
                }
                Output::Record { record_type: 2, .. } => break 'exchange,
                Output::Record { record_type, .. } => {
                    return Err(CmdError::BadInput(format!(
                        "Unexpected record type {record_type} from server"
                    )));
                }
            }
        }
        // `buf` starts with what arrived along with the greeting. Nothing
        // consumed means a partial record.
        if !buf.is_empty() {
            let (consumed, outs) = sptps
                .receive(&buf, &mut os_rng())
                .map_err(|e| lost(advice, format!("SPTPS receive: {e:?}")))?;
            if consumed > 0 {
                buf.drain(..consumed);
                outputs = outs;
                continue;
            }
        }

        if Instant::now() >= deadline {
            return Err(lost(advice, "The inviter takes too long.".into()));
        }
        let n = sock.read(&mut chunk).map_err(|e| {
            let ParsedUrl { host, port, .. } = &parsed;
            lost(
                advice,
                format!("Error reading data from {host} port {port}: {e}."),
            )
        })?;
        if n == 0 {
            // The daemon turns down the cookie without a word, which looks the
            // same as one that just stops.
            if advice.is_none() || answered {
                return Err(lost(advice, "The inviter hung up.".into()));
            }
            return Err(CmdError::JoinRefused(
                "The inviter hung up without giving a reason. Try the same command again. \
                 If that does not help, the invitation was probably used already or has \
                 expired. Ask for a new one."
                    .into(),
            ));
        }
        answered = advice.is_some();
        buf.extend_from_slice(&chunk[..n]);
    }

    let invited =
        invited.ok_or_else(|| CmdError::BadInput("The inviter sent no configuration.".into()))?;
    mode.finish(&invited, &key)?;
    eprintln!("Invitation successfully accepted.");
    if let Mode::Full { paths, .. } = mode {
        eprintln!("Configuration stored in: {}", paths.confbase.display());
    }
    eprintln!("Joined as: {}", invited.name);

    Ok(())
}

/// The connection broke or makes no sense.
fn lost(advice: Option<&str>, msg: String) -> CmdError {
    match advice {
        Some(advice) => CmdError::BadInput(format!("{msg} {advice}")),
        None => CmdError::JoinUnreachable(msg),
    }
}

/// Tries every address in turn.
fn connect(addrs: impl Iterator<Item = SocketAddr>) -> io::Result<TcpStream> {
    let mut last = io::Error::new(ErrorKind::NotFound, "no address found");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(sock) => return Ok(sock),
            Err(e) => {
                eprintln!("Could not connect to {addr}: {e}");
                last = e;
            }
        }
    }
    Err(last)
}

/// Connect and exchange the plaintext greeting. Returns the socket, bytes
/// read past the greeting, and the inviter's invitation key.
fn greet(parsed: &ParsedUrl, pubkey_b64: &str) -> Result<(TcpStream, Vec<u8>, String), CmdError> {
    let ParsedUrl { host, port, .. } = parsed;
    eprintln!("Connecting to {host} port {port}...");
    let mut sock = port
        .parse()
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid port"))
        .and_then(|port: u16| (host.as_str(), port).to_socket_addrs())
        .and_then(connect)
        .map_err(|e| {
            CmdError::BadInput(format!(
                "Could not connect to inviter ({host} port {port}): {e}. \
                 Please make sure the URL you entered is valid."
            ))
        })?;
    sock.set_read_timeout(Some(READ_TIMEOUT))
        .map_err(io_err("set_read_timeout"))?;
    eprintln!("Connected to {host} port {port}...");

    // OUT: "0 ?<our-pubkey-b64> 17.1\n"
    //   `0` = ID request type. `?` prefix tells `id_h` "invitation".
    //   `17.1` = PROT_MAJOR.PROT_MINOR_SENT. The minor is ignored by the
    //   daemon, but the bytes match what the C client sends.
    let greeting = format!("0 ?{pubkey_b64} {PROT_MAJOR}.{PROT_MINOR_SENT}\n");
    sock.write_all(greeting.as_bytes())
        .map_err(io_err("send"))?;

    // IN: the daemon's ID (`0 NAME 17.x`), then its ACK with the invitation
    // pubkey.
    let mut buf = Vec::with_capacity(4096);
    parse_greeting_line1(&recv_line(&mut sock, &mut buf)?)?;
    let line2 = recv_line(&mut sock, &mut buf)?;
    let fingerprint = parse_greeting_line2(&line2)?.to_owned();
    Ok((sock, buf, fingerprint))
}

fn send_record(
    sptps: &mut Sptps,
    sock: &mut TcpStream,
    record_type: u8,
    body: &[u8],
) -> Result<(), CmdError> {
    let outputs = sptps
        .send_record(record_type, body)
        .map_err(|e| CmdError::BadInput(format!("SPTPS send: {e:?}")))?;
    for o in outputs {
        if let Output::Wire { bytes, .. } = o {
            sock.write_all(&bytes).map_err(io_err("send"))?;
        }
    }
    Ok(())
}
