//! `tinc join URL` — accept an invitation and bootstrap a new node.
//!
//! ## What `join` does
//!
//! The pair to `invite`. You receive a URL out-of-band, run join, get
//! a populated confbase. Mechanically:
//!
//! ```text
//! 1. Parse URL → (host, port, key_hash, cookie).
//! 2. Generate a throwaway keypair for the SPTPS handshake.
//! 3. TCP connect(host:port).
//! 4. Send "0 ?<our-throwaway-pubkey-b64> 17.1\n".
//!    The `?` prefix is what tells the daemon "this is an invitation
//!    redemption, not a normal node connection".
//! 5. Receive two lines:
//!    - "0 <daemon-name> 17.x\n" — its ID greeting.
//!    - "4 <invitation-pubkey-b64>\n" — ACK with the invitation key.
//! 6. Verify: sha512(invitation-pubkey-b64)[..18] == key_hash.
//!    If not, the URL doesn't match this daemon. Bail.
//! 7. Start SPTPS: us=initiator, our key=throwaway, their key=invitation.
//!    Label = "tinc invitation" (15 bytes, fixed). Stream framing.
//! 8. SPTPS handshake completes → send cookie as record type 0.
//! 9. Daemon recovers filename from sha512(cookie || fingerprint),
//!    renames file to .used (single-use!), reads it, sends contents
//!    in chunks as type-0 records, then a zero-length type-1 record
//!    as terminator.
//! 10. We accumulate type-0 chunks, type-1 triggers finalize_join.
//! 11. finalize_join: parse the blob, write tinc.conf + hosts/*,
//!     generate our REAL node key, send pubkey back as type-1 record.
//! 12. Daemon writes pubkey to hosts/OURNAME, sends type-2 (zero-len)
//!     as ack, we mark success and shut down.
//! ```
//!
//! ## Layering for testability
//!
//! | Piece | Input | Output | I/O |
//! |---|---|---|---|
//! | `parse_url` | `&str` | `ParsedUrl` | none |
//! | `finalize_join` | `&[u8]`, `&Paths`, `force` | `JoinResult` (incl. pubkey-to-send) | filesystem only |
//! | `join` | `&str`, `&Paths`, `force` | `()` | TCP + filesystem |
//!
//! `finalize_join` is the testable seam. The contract test:
//! `invite()` → in-process server stub ↔ SPTPS → `finalize_join()`
//! writes a confbase that `read_private` accepts. No subprocess.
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
mod server_stub;
mod url;
mod wire;

#[cfg(all(test, unix))]
mod tests;

pub use finalize::{finalize_identity, finalize_join};
pub use url::{ParsedUrl, parse_url};

#[cfg_attr(not(test), expect(unused_imports))]
pub(crate) use server_stub::server_receive_cookie;

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use tinc_crypto::b64;
use tinc_crypto::invite::fingerprint_hash;
use tinc_crypto::os_rng;
use tinc_crypto::sign::PUBLIC_LEN;
use tinc_sptps::{Framing, Output, Role, Sptps};

use crate::keypair;
use crate::names::Paths;

use super::{CmdError, io_err, makedir};

use wire::{PROT_MAJOR, parse_greeting_line1, parse_greeting_line2, recv_line};

/// SPTPS handshake label. Both sides hardcode this string, without a
/// trailing NUL — the label bytes must match C tinc exactly for the
/// handshake to succeed.
pub(crate) const INVITE_LABEL: &[u8] = b"tinc invitation";

/// `PROT_MINOR` in the outgoing greeting is hardcoded `1` (not the real
/// minor version) to match what the C client puts on the wire; the daemon
/// ignores it anyway.
const PROT_MINOR_SENT: u32 = 1;

/// Hard cap on accumulated invitation data. 1 MiB is ~20× a realistic
/// invitation from a 1000-node mesh.
const MAX_DATA: usize = 1 << 20;

/// Socket read timeout, matching the C client's 5-second select timeout.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Per address. The kernel alone would try a silent one for two minutes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Result of consuming an invitation blob: the pubkey the SPTPS layer must send
/// back (type-1 record) plus informational bits. `finalize_join` is pure
/// filesystem work; the caller does the send.
#[derive(Debug)]
pub struct JoinResult {
    /// `Name = X` from chunk 1, line 1. The new node's name.
    pub name: String,
    /// The new node's pubkey, as the b64 string the daemon expects.
    /// `b64::encode(pk)`, 43 chars. Goes back as type-1 record body.
    /// Not secret — it's the public key.
    pub pubkey_b64: String,
    /// Names of host files written from secondary chunks. For tests
    /// and for the binary's "Configuration stored" summary.
    pub hosts_written: Vec<String>,
    /// Every file this join wrote.
    created: Vec<PathBuf>,
}

impl JoinResult {
    /// Best effort.
    fn undo(&self) {
        remove_files(&self.created);
    }
}

fn remove_files(files: &[PathBuf]) {
    for f in files.iter().rev() {
        let _ = fs::remove_file(f);
    }
}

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
    /// Checked before connecting: the daemon burns the cookie on receipt,
    /// so "file exists" must not be discovered afterwards.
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
        if existing.exists() {
            return Err(CmdError::BadInput(format!(
                "{} already exists!",
                existing.display()
            )));
        }
        Ok(())
    }

    fn finalize(&self, data: &[u8]) -> Result<JoinResult, CmdError> {
        match self {
            Mode::Full { paths, force } => finalize_join(data, paths, *force),
            Mode::IdentityOnly(key) => finalize_identity(data, key.as_deref()),
        }
    }
}

/// `tinc join URL`. In `Full` mode `paths` should be a fresh confbase.
///
/// # Errors
/// `JoinUnreachable`, `JoinRefused`, or anything else. Files are left behind
/// only if the connection broke after the key was sent. An inviter that
/// hangs up counts as a refusal and leaves none.
pub fn join(url: &str, mode: &Mode<'_>) -> Result<(), CmdError> {
    let parsed =
        parse_url(url).ok_or_else(|| CmdError::BadInput("Invalid invitation URL.".into()))?;
    mode.preflight()?;

    // Only for the SPTPS handshake. The real node key is generated inside
    // `finalize_join`.
    let throwaway = keypair::generate();
    let (mut sock, mut buf, fingerprint) = greet(&parsed, &b64::encode(throwaway.public_key()))
        .map_err(|e| CmdError::JoinUnreachable(e.to_string()))?;

    // Verify the URL's key hash: proof the daemon holds the invitation key.
    // `fingerprint_hash` over the b64 string exactly as received; decoding and
    // re-encoding via `key_hash` could switch alphabets and change the hash.
    // `tinc invite` replaces the key once no invitation is open, so an old URL
    // ends up here too.
    if fingerprint_hash(&fingerprint) != parsed.key_hash {
        return Err(CmdError::JoinRefused(format!(
            "The inviter has a different invitation key ({fingerprint}). \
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
        throwaway,
        his_pub,
        INVITE_LABEL,
        0,
        &mut os_rng(),
    );

    let mut data: Vec<u8> = Vec::new(); // accumulated type-0 records
    let mut cookie_sent = false;
    let mut joined: Option<JoinResult> = None;
    let mut accepted = false;
    let mut chunk = vec![0u8; 4096];

    loop {
        for o in mem::take(&mut outputs) {
            match o {
                Output::Wire { bytes, .. } => sock
                    .write_all(&bytes)
                    .map_err(|e| lost(cookie_sent, format!("send: {e}")))?,
                Output::HandshakeDone => {
                    cookie_sent = true;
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
                    let r = mode.finalize(&data)?;
                    // Without our key the inviter will never let us in.
                    send_record(&mut sptps, &mut sock, 1, r.pubkey_b64.as_bytes())
                        .inspect_err(|_| r.undo())?;
                    joined = Some(r);
                }
                Output::Record { record_type: 2, .. } => accepted = true,
                Output::Record { record_type, .. } => {
                    return Err(CmdError::BadInput(format!(
                        "Unexpected record type {record_type} from server"
                    )));
                }
            }
        }
        if accepted {
            break;
        }

        // `buf` starts with what arrived along with the greeting. Nothing
        // consumed means a partial record.
        if !buf.is_empty() {
            let (consumed, outs) = sptps
                .receive(&buf, &mut os_rng())
                .map_err(|e| lost(cookie_sent, format!("SPTPS receive: {e:?}")))?;
            if consumed > 0 {
                buf.drain(..consumed);
                outputs = outs;
                continue;
            }
        }

        let n = sock.read(&mut chunk).map_err(|e| {
            let kept = if joined.is_some() {
                " The inviter did not confirm our key, but may have it. The result is kept."
            } else {
                ""
            };
            lost(
                cookie_sent,
                format!(
                    "Error reading data from {} port {}: {e}.{kept}",
                    parsed.host, parsed.port
                ),
            )
        })?;
        if n == 0 {
            if !cookie_sent {
                return Err(CmdError::JoinUnreachable("The inviter hung up.".into()));
            }
            // How the daemon turns down a cookie or a key.
            if let Some(r) = joined {
                r.undo();
            }
            return Err(CmdError::JoinRefused(
                "The inviter refused the invitation. It was already used or has expired. \
                 Ask for a new one."
                    .into(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    eprintln!("Invitation successfully accepted.");
    if let Mode::Full { paths, .. } = mode {
        eprintln!("Configuration stored in: {}", paths.confbase.display());
    }
    if let Some(r) = joined {
        eprintln!("Joined as: {}", r.name);
    }

    Ok(())
}

/// The connection broke or makes no sense.
fn lost(cookie_sent: bool, msg: String) -> CmdError {
    if cookie_sent {
        CmdError::BadInput(msg)
    } else {
        CmdError::JoinUnreachable(msg)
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
fn greet(
    parsed: &ParsedUrl,
    throwaway_b64: &str,
) -> Result<(TcpStream, Vec<u8>, String), CmdError> {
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

    // OUT: "0 ?<throwaway-pubkey-b64> 17.1\n"
    //   `0` = ID request type. `?` prefix tells `id_h` "invitation".
    //   `17.1` = PROT_MAJOR.PROT_MINOR_SENT. The minor is ignored by the
    //   daemon, but the bytes match what the C client sends.
    let greeting = format!("0 ?{throwaway_b64} {PROT_MAJOR}.{PROT_MINOR_SENT}\n");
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
