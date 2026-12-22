//! Invitations on the wire: hands out the config for a cookie, takes the
//! new node's key. The files are `crate::invitation_serve`'s part.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tinc_conf::invitations::{self, Claim};
use tinc_crypto::invite::Headers;
use tinc_crypto::sign::PUBLIC_LEN;
use tinc_sptps::Output;

use super::{ConnId, Daemon, TimerWhat};
use crate::addrcache::AddressCache;
use crate::invitation_serve::{self, Admit, InvitePhase, ServeError};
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
                (0, Some(InvitePhase::WaitingCookie { joiner })) => {
                    self.on_invitation_cookie(id, joiner, &bytes)
                }
                (
                    1,
                    Some(InvitePhase::WaitingPubkey {
                        name,
                        headers,
                        claim,
                    }),
                ) => self.on_invitation_key(id, &name, headers, &claim, &bytes),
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

    fn on_invitation_cookie(
        &mut self,
        id: ConnId,
        joiner: [u8; PUBLIC_LEN],
        cookie: &[u8],
    ) -> Result<bool, ServeError> {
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
            claim,
        } = invitation_serve::serve_cookie(
            &self.confbase.join("invitations"),
            inv_key,
            cookie,
            joiner,
            &self.name,
            self.settings.invitation_lifetime,
        )?;
        // Before the config goes out: a joiner that has it takes a hang-up
        // for a lost connection and tries again.
        self.admit(&name, &headers, &claim, &joiner)?;

        let now = self.timers.now();
        let conn = self.conn_mut(id);
        // `PingTimeout` starts again: the joiner may be on a slow link.
        conn.last_ping_time = now;
        conn.name.clone_from(&name);
        let mut nw = false;
        for chunk in invitation_serve::chunk_file(&contents, invitation_serve::CHUNK_SIZE) {
            nw |= conn.send_sptps_record(0, chunk);
        }
        nw |= conn.send_sptps_record(1, &[]);

        log::info!(target: "tincd::auth",
                    "Invitation successfully sent to {name} ({})", conn.hostname);
        conn.invite = Some(InvitePhase::WaitingPubkey {
            name,
            headers,
            claim,
        });
        Ok(nw)
    }

    /// The key `name` has in our hosts/.
    fn host_key(&self, name: &str) -> Option<[u8; PUBLIC_LEN]> {
        if !self.hosts.exists(name) {
            return None;
        }
        let cfg = keys::read_host_config(&self.hosts, name);
        keys::read_ecdsa_public_key(&cfg, &self.hosts, name)
    }

    fn on_invitation_key(
        &mut self,
        id: ConnId,
        name: &str,
        headers: Headers,
        claim: &Claim,
        pubkey: &[u8],
    ) -> Result<bool, ServeError> {
        let pubkey = invitation_serve::parse_pubkey(pubkey)?;
        // Again: the invitation, the name or the key may have changed.
        let admit = self.admit(name, &headers, claim, &pubkey)?;
        if admit != Admit::Done {
            self.register_invited(id, name, headers, &pubkey, &admit)?;
            if let Err(e) = claim.finish(&pubkey) {
                log::warn!(target: "tincd::auth", "Marking the invitation as used: {e}");
            }
        }

        // Empty type-2 = ACK. The joiner closes after reading it, so
        // stay open: it is still in outbuf.
        let conn = self.conn_mut(id);
        conn.invite = Some(InvitePhase::Done);
        Ok(conn.send_sptps_record(2, &[]))
    }

    fn admit(
        &self,
        name: &str,
        headers: &Headers,
        claim: &Claim,
        key: &[u8; PUBLIC_LEN],
    ) -> Result<Admit, ServeError> {
        let pinned = headers.replace.as_deref();
        let admit =
            invitation_serve::admit(claim, &self.hosts, name, pinned, self.host_key(name), key);
        // Else the link would work again once the member in its way is removed.
        if let Err(
            ServeError::HostFileExists(_) | ServeError::KeyChanged(_) | ServeError::SameKey(_),
        ) = admit
            && let Err(e) = claim.abandon()
        {
            log::warn!(target: "tincd::auth", "Removing the invitation for {name}: {e}");
        }
        admit
    }

    fn register_invited(
        &mut self,
        id: ConnId,
        name: &str,
        headers: Headers,
        pubkey: &[u8; PUBLIC_LEN],
        admit: &Admit,
    ) -> Result<(), ServeError> {
        let Headers { replace, env } = headers;
        let host_path = if *admit == Admit::New {
            invitation_serve::write_key(&self.hosts, name, pubkey)?
        } else {
            self.hosts.file(name)
        };
        let conn = self.conn(id);
        let conn_addr = conn.address;
        log::info!(target: "tincd::auth",
                    "Key successfully received from {name} ({}), it is in {}",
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
        Ok(())
    }

    /// Delete expired invitations, now and when the next one expires. An
    /// invitee that never came back would leave its config here for good.
    pub(super) fn sweep_invitations(&mut self) {
        // The timer does not count suspend, and `tinc invite` adds files.
        const LONGEST: Duration = Duration::from_hours(24);
        let dir = self.confbase.join("invitations");
        let lifetime = self.settings.invitation_lifetime;
        let next = match invitations::sweep(&dir, SystemTime::now(), lifetime) {
            Ok(live) => live.next_expiry,
            Err(e) => {
                log::warn!(target: "tincd::auth", "Reading {}: {e}", dir.display());
                None
            }
        };
        self.invitation_timer = next.map(|left| {
            let after = left.min(LONGEST) + Duration::from_secs(1);
            self.timers.add_after(TimerWhat::Invitations, after)
        });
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
