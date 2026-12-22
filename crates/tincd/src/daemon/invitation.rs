//! Invitations on the wire: hands out the config for a cookie, takes the
//! new node's key. The files are `crate::invitation_serve`'s part.

#![forbid(unsafe_code)]

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::str;
use std::time::SystemTime;

use tinc_crypto::invite::Headers;
use tinc_sptps::Output;

use super::{ConnId, Daemon};
use crate::addrcache::AddressCache;
use crate::invitation_serve::{self, InvitePhase, ServeError};
use crate::keys;
use crate::scriptworker::Job;

impl Daemon {
    /// Records dispatch by `(type, InvitePhase)`, not `check_gate`: the
    /// bytes are file chunks and b64 pubkeys, not request lines.
    pub(super) fn dispatch_invitation_outputs(&mut self, id: ConnId, outs: Vec<Output>) -> bool {
        let mut needs_write = false;
        for o in outs {
            let Some(conn) = self.conns.get_mut(id) else {
                return needs_write;
            };
            let (record_type, bytes) = match o {
                Output::Wire { bytes, .. } => {
                    needs_write |= conn.send_raw(&bytes);
                    continue;
                }
                Output::HandshakeDone => {
                    // Swallow. Invitations don't ACK.
                    log::debug!(target: "tincd::auth",
                                "Invitation SPTPS handshake done with {}",
                                conn.hostname);
                    continue;
                }
                Output::Record { record_type, bytes } => (record_type, bytes),
            };
            let result = match (record_type, conn.invite.take()) {
                (0, Some(InvitePhase::WaitingCookie)) => self.on_invitation_cookie(id, &bytes),
                (1, Some(InvitePhase::WaitingPubkey { name, headers })) => {
                    self.on_invitation_key(id, &name, headers, &bytes)
                }
                (rt, ph) => Err(ServeError::UnexpectedRecord(format!(
                    "type={rt} len={} phase={ph:?}",
                    bytes.len()
                ))),
            };
            match result {
                Ok(nw) => needs_write |= nw,
                Err(e) => {
                    let conn = self.conn(id);
                    log::error!(target: "tincd::auth",
                                "Invitation for {} ({}): {e}", conn.name, conn.hostname);
                    self.terminate(id);
                    return needs_write;
                }
            }
        }
        needs_write
    }

    fn on_invitation_cookie(&mut self, id: ConnId, cookie: &[u8]) -> Result<bool, ServeError> {
        let cookie = cookie
            .try_into()
            .map_err(|_| ServeError::UnexpectedRecord(format!("{}-byte cookie", cookie.len())))?;
        // Already checked at id_h, but a reload can drop it.
        let inv_key = self
            .invitation_key
            .as_ref()
            .ok_or(ServeError::NonExisting)?;
        let invitation_serve::Served {
            contents,
            name,
            headers,
            used_path,
        } = invitation_serve::serve_cookie(
            &self.confbase,
            inv_key,
            cookie,
            &self.name,
            self.settings.invitation_lifetime,
            SystemTime::now(),
        )?;

        let conn = self.conn_mut(id);
        conn.name.clone_from(&name);
        let mut nw = false;
        for chunk in invitation_serve::chunk_file(&contents, invitation_serve::CHUNK_SIZE) {
            nw |= conn.send_sptps_record(0, chunk);
        }
        nw |= conn.send_sptps_record(1, &[]);

        // Unlink before the type-1 reply arrives; the rename already
        // enforced single-use.
        if let Err(e) = fs::remove_file(&used_path) {
            log::warn!(target: "tincd::auth",
                        "Failed to unlink {}: {e}", used_path.display());
        }
        log::info!(target: "tincd::auth",
                    "Invitation successfully sent to {name} ({})", conn.hostname);
        conn.invite = Some(InvitePhase::WaitingPubkey { name, headers });
        Ok(nw)
    }

    fn on_invitation_key(
        &mut self,
        id: ConnId,
        name: &str,
        headers: Headers,
        pubkey: &[u8],
    ) -> Result<bool, ServeError> {
        let Headers { replace, env } = headers;
        // finalize() checks for newlines.
        let pubkey_b64 = str::from_utf8(pubkey).map_err(|_| ServeError::BadPubkey)?;
        let cfg = keys::read_host_config(&self.hosts, name);
        let current = keys::read_ecdsa_public_key(&cfg, &self.hosts, name);
        let host_path = invitation_serve::finalize(
            &self.hosts,
            name,
            pubkey_b64,
            replace.as_deref(),
            current.as_ref(),
        )?;
        let conn = self.conn(id);
        let conn_addr = conn.address;
        log::info!(target: "tincd::auth",
                    "Key successfully received from {name} ({}), wrote {}",
                    conn.hostname, host_path.display());

        // Our address cache is per Outgoing, not per node, but write the
        // file anyway so a future ConnectTo finds it.
        if let Some(addr) = conn_addr.and_then(|a| self.underlay(a)) {
            let mut cache = AddressCache::open(&self.confbase, name);
            cache.add_recent(addr);
            if let Some((path, bytes)) = cache.serialize() {
                self.script_worker.submit(Job::WriteFile { path, bytes });
            }
            cache.disarm();
        }

        // A replace revokes the old key on this node, so drop the old
        // device's session now rather than on its next reconnect.
        if replace.is_some() {
            let old: Vec<ConnId> = self
                .conns
                .iter()
                .filter(|(cid, c)| *cid != id && !c.control && c.name == name)
                .map(|(cid, _)| cid)
                .collect();
            for cid in old {
                log::info!(target: "tincd::auth",
                           "Closing connection with {name}: key replaced");
                self.terminate(cid);
            }
        }

        self.run_invitation_accepted_script(name, &host_path, replace.as_deref(), env, conn_addr);

        // Empty type-2 = ACK. The joiner closes after reading it, so
        // stay open: it is still in outbuf.
        let conn = self.conn_mut(id);
        conn.invite = Some(InvitePhase::Done);
        Ok(conn.send_sptps_record(2, &[]))
    }

    fn run_invitation_accepted_script(
        &self,
        node: &str,
        host_file: &Path,
        replaced: Option<&str>,
        extra: Vec<(String, String)>,
        addr: Option<SocketAddr>,
    ) {
        let mut env = self.script_env();
        env.add("NODE", node.to_owned());
        // With HostsOverlayDirectory the file is not at hosts/$NODE.
        env.add("HOST_FILE", host_file.display().to_string());
        if let Some(k) = replaced {
            env.add("REPLACE", k.to_owned());
        }
        for (k, v) in extra {
            env.add(k, v);
        }
        if let Some(a) = addr {
            env.add("REMOTEADDRESS", a.ip().to_string());
            env.add("REMOTEPORT", a.port().to_string());
        }
        // Queued so a slow hook cannot delay the joiner's ACK.
        self.submit_script("invitation-accepted".to_owned(), env);
    }
}
