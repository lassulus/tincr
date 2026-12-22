//! What an invitation turns into: parsed and checked in memory first,
//! written once the inviter has confirmed the join.

use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::str;
use std::str::Lines;

use tinc_conf::vars::{self, VarFlags};
use tinc_crypto::b64;
use tinc_crypto::sign::SigningKey;

use crate::cmd::init;
use crate::cmd::invite::SEPARATOR;
use crate::cmd::{CmdError, create_nofollow, io_err, makedir};
use crate::names::{Paths, check_id};

/// Keys dropped from chunk-2 host blocks: paths/exec the daemon would
/// honour. Chunk-2 is otherwise written verbatim.
const CHUNK2_DROP_KEYS: &[&str] = &[
    "Proxy",
    "ScriptsInterpreter",
    "Ed25519PublicKeyFile",
    "Ed25519PrivateKeyFile",
    "PublicKeyFile",
    "PrivateKeyFile",
];

/// The configuration an invitation carries.
#[derive(Debug)]
pub(super) struct Invited {
    pub(super) name: String,
    tinc_conf: String,
    /// `hosts/NAME` without the public key.
    own_host: String,
    /// Name and contents of the other host files.
    hosts: Vec<(String, String)>,
    raw: String,
    warnings: usize,
}

/// The inviter chooses the variables, so it must not choose how much we print.
const MAX_WARNINGS: usize = 20;

impl Invited {
    fn warn(&mut self, what: &str, key: &str) {
        self.warnings += 1;
        if self.warnings <= MAX_WARNINGS {
            let key: String = key.chars().take(40).collect();
            eprintln!("{what} variable {key:?} in invitation.");
        } else if self.warnings == MAX_WARNINGS + 1 {
            eprintln!("Not showing more warnings about variables.");
        }
    }

    /// Chunk 1 is our bootstrap config filtered through `VAR_SAFE` (unsafe
    /// vars dropped, or kept with a warning under `force`). Chunks 2+ are
    /// peer host files.
    ///
    /// # Errors
    /// No leading `Name`, a bad name, or a chunk that names us again.
    pub(super) fn parse(data: &[u8], force: bool) -> Result<Self, CmdError> {
        let data = str::from_utf8(data)
            .map_err(|_| CmdError::BadInput("Invitation data is not valid UTF-8".into()))?;
        let mut lines = data.lines();
        let name = parse_blob_header(&mut lines)?;
        let mut invited = Self {
            tinc_conf: format!("Name = {name}\n"),
            own_host: String::new(),
            hosts: Vec::new(),
            raw: data.to_owned(),
            warnings: 0,
            name,
        };
        let boundary = invited.parse_chunk1(&mut lines, force);
        invited.parse_host_chunks(&mut lines, boundary)?;
        Ok(invited)
    }

    /// `tinc.conf` comes last: a directory without it is not a network, so
    /// a join that stops halfway is never mistaken for a complete one.
    pub(super) fn write(&self, paths: &Paths, key: &SigningKey) -> Result<(), CmdError> {
        makedirs(paths)?;
        for (name, contents) in &self.hosts {
            write_file(&paths.host_file(name), contents)?;
        }
        let own_host = format!(
            "{}Ed25519PublicKey = {}\n",
            self.own_host,
            b64::encode(key.public_key())
        );
        write_file(&paths.host_file(&self.name), &own_host)?;
        // What the inviter sent, for debugging and for the Android app.
        write_file(&paths.confbase.join("invitation-data"), &self.raw)?;
        init::write_tinc_up_placeholder(paths)?;

        let tinc_conf = paths.tinc_conf();
        let tmp = tinc_conf.with_added_extension("tmp");
        write_file(&tmp, &self.tinc_conf)?;
        fs::rename(&tmp, &tinc_conf).map_err(io_err(tinc_conf))
    }

    /// Walk chunk 1 (our own bootstrap config), routing each filtered
    /// var into tinc.conf or hosts/NAME. Stops at EOF or the next
    /// `Name = X` line, returning that boundary so chunk-2+ can pick up.
    ///
    /// The boundary's `&str` borrows from the same `data` that backs
    /// `lines`, so the lifetime threads cleanly back to the caller.
    fn parse_chunk1<'a>(
        &mut self,
        lines: &mut Lines<'a>,
        force: bool,
    ) -> Option<(&'a str, &'a str)> {
        // The hand-rolled tokenizer again (sixth instance). We use
        // `vars::lookup`.
        //
        // Chunk boundary: a `Name = X` line where X != name ends this chunk,
        // and the next loop must resume at that same line — tracked via the
        // boundary line in the returned Option.
        let mut boundary: Option<(&'a str, &'a str)> = None;

        for line in lines.by_ref() {
            // Skip comments. The separator line `#---...---#` starts
            // with `#` and is correctly skipped.
            if line.starts_with('#') {
                continue;
            }

            // The tokenizer: splits at first of `\t` ` ` `=`, then skips
            // ws+`=`+ws to the value. `Port=655` → key="Port", val="655".
            // `Port = 655` → same. `Port655` → key="Port655", val="".
            let Some((key, val)) = split_var(line) else {
                // Empty key: blank lines, ws-only.
                continue;
            };

            // `Name = ourname` → skip (already wrote it). `Name = other`
            // → chunk boundary, exit loop with `boundary` set.
            if key.eq_ignore_ascii_case("Name") {
                if val == self.name {
                    continue;
                }
                boundary = Some((key, val));
                break;
            }

            // NetName: recognized (not "unknown variable") and dropped.
            if key.eq_ignore_ascii_case("NetName") {
                continue;
            }

            let Some(var) = vars::lookup(key) else {
                // We recognize Ifconfig/Route (so no "unknown" warning)
                // but stub the action.
                if key.eq_ignore_ascii_case("Ifconfig") || key.eq_ignore_ascii_case("Route") {
                    // TODO(ifconfig port): generate platform-specific
                    // shell commands in tinc-up.invitation. -300 LOC.
                    // For now: silent no-op. The placeholder tinc-up
                    // (written below) covers the "you need to configure
                    // your interface" message.
                    continue;
                }
                self.warn("Ignoring unknown", key);
                continue;
            };

            // Non-SAFE vars are an attack vector (the inviter could set
            // `ScriptsInterpreter = /bin/sh` and own you). `--force` is
            // the "I trust this inviter" knob.
            if !var.flags.contains(VarFlags::SAFE) {
                if force {
                    self.warn("Warning: unsafe", key);
                } else {
                    self.warn("Ignoring unsafe", key);
                    continue;
                }
            }

            // HOST vars → hosts/NAME, SERVER vars → tinc.conf; dual-tagged go to
            // hosts/NAME (e.g. the inviter's `Subnet` for us). Written under the table's
            // canonical name, which the case-insensitive reader treats the same.
            let target = if var.flags.contains(VarFlags::HOST) {
                &mut self.own_host
            } else {
                &mut self.tinc_conf
            };
            let _ = writeln!(target, "{} = {val}", var.name);
        }

        boundary
    }

    /// Take chunks 2+ (`Name = X` then lines until the next `Name` or EOF)
    /// verbatim as peer host files. No `variables[]` filter
    /// — a peer's own config is theirs to publish — except [`CHUNK2_DROP_KEYS`],
    /// the path/exec keys that would let a malicious entry run code here.
    fn parse_host_chunks<'a>(
        &mut self,
        lines: &mut Lines<'a>,
        mut boundary: Option<(&'a str, &'a str)>,
    ) -> Result<(), CmdError> {
        // Loop structure: outer `while(l && Name)` { open file; inner
        // `while(get_line)` until next Name; close }. `l` carries across
        // iterations. We do the same with `boundary` carrying.
        while let Some((_, host_name)) = boundary.take() {
            if !check_id(host_name) {
                return Err(CmdError::BadInput(
                    "Invalid Name found in invitation.".into(),
                ));
            }
            // Secondary chunk with our own name would clobber the
            // hosts/NAME of our own. Case-insensitive: `hosts/Bob`
            // and `hosts/bob` are the same inode on case-folding FS.
            if host_name.eq_ignore_ascii_case(&self.name) {
                return Err(CmdError::BadInput(
                    "Secondary chunk would overwrite our own host config file.".into(),
                ));
            }

            let mut host = String::new();
            // Inner loop: lines until next `Name = X` or EOF.
            for line in lines.by_ref() {
                // Exact match — the separator. (Regular `#` comments are
                // not skipped here, unlike chunk 1. The host file is
                // verbatim.)
                if line == SEPARATOR {
                    continue;
                }

                // Only a first token of exactly `Name` starts a new chunk (`Namespace = foo`
                // passes through). `split_var` splits at `=` slightly differently from C's
                // strcspn, but both yield `Name` for the canonical form `cmd_invite` writes.
                if let Some((k, v)) = split_var(line) {
                    if k.eq_ignore_ascii_case("Name") {
                        boundary = Some((k, v));
                        break;
                    }
                    if CHUNK2_DROP_KEYS.iter().any(|d| k.eq_ignore_ascii_case(d)) {
                        self.warn("Ignoring unsafe host", k);
                        continue;
                    }
                }

                // `.lines()` strips the newline; add it back. (Yes, this
                // means a host file with no trailing newline gains one.
                // Harmless.)
                host.push_str(line);
                host.push('\n');
            }
            self.hosts.push((host_name.to_owned(), host));
        }

        Ok(())
    }
}

/// On disk before `tinc.conf` says that it is.
fn write_file(path: &Path, contents: &str) -> Result<(), CmdError> {
    let mut f = create_nofollow(path)?;
    f.write_all(contents.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(io_err(path))
}

/// Parse and validate the mandatory `Name = OURNAME` first line.
///
/// The invitation format is rigid: `Name = X` must be line 1 (not merely
/// present somewhere). `invite.rs:build_invitation_file` emits `Name`
/// first; the contract test pins this.
fn parse_blob_header(lines: &mut Lines<'_>) -> Result<String, CmdError> {
    let first = lines
        .next()
        .ok_or_else(|| CmdError::BadInput("No Name found in invitation!".into()))?;
    let name = parse_name_line(first)
        .ok_or_else(|| CmdError::BadInput("No Name found in invitation!".into()))?;
    if !check_id(name) {
        return Err(CmdError::BadInput(
            "Invalid Name found in invitation!".into(),
        ));
    }
    Ok(name.to_owned())
}

/// `makedirs(DIR_HOSTS | DIR_CONFBASE | DIR_CACHE)`. Mode 0755, same
/// as `init`.
fn makedirs(paths: &Paths) -> Result<(), CmdError> {
    if let Some(confdir) = &paths.confdir {
        makedir(confdir, 0o755)?;
    }
    makedir(&paths.confbase, 0o755)?;
    makedir(&paths.hosts_dir(), 0o755)?;
    makedir(&paths.cache_dir(), 0o755)?;
    Ok(())
}

/// Parse the `Name = X` line specifically.
///
/// Returns `Some(value)` only if the line's key is `Name` (case-
/// insensitive). Unlike `split_var`, this checks the key.
fn parse_name_line(line: &str) -> Option<&str> {
    let (k, v) = split_var(line)?;
    if k.eq_ignore_ascii_case("Name") {
        Some(v)
    } else {
        None
    }
}

/// `tinc_conf::split_kv` plus the empty-key → `None` convention this
/// module's callers want. `# comment` → ("#", "comment") — callers
/// check `starts_with('#')` first.
pub(super) fn split_var(line: &str) -> Option<(&str, &str)> {
    let (key, val) = tinc_conf::split_kv(line);
    if key.is_empty() {
        None
    } else {
        Some((key, val))
    }
}
