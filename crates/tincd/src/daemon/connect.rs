use super::intervals::{RETRY_SOON_SECS, RETRY_SOON_SLOTS, SLEEPTIME_MIN};
use super::net::devio::DeviceIo;
use super::ondemand::OnDemand;
use super::{ConnId, Daemon, IoWhat, NodeState, TimerWhat};
use crate::graph::NodeId;
use crate::underlay::UnderlayAddr;
use std::net::SocketAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use crate::addrcache::AddressCache;
use crate::conn::{Connection, Doorbell};
use crate::dispatch::parse_ack;
use crate::listen::{AddrFamily, fmt_addr};
use crate::outgoing::{
    ConnectAttempt, OutOrigin, OutState, Outgoing, OutgoingId, ProxyConfig, next_dial_addr,
    probe_connecting, try_connect, try_connect_via_proxy,
};
use crate::sleeper::{Bell, Event};
use crate::socks;
use tinc_sptps::Role;

use crate::event::Io;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use rand_core::Rng;
use tinc_crypto::os_rng;
use tinc_proto::msg::DelEdge;
use tinc_proto::{AddrStr, Request};

use crate::addr;
use crate::bgresolve::{DnsRes, DnsTag};
use crate::dispatch::ConnOptions;
use crate::dispatch::DispatchError;
use crate::log_tap;
use crate::outgoing;
use crate::outgoing::resolve_config_addrs;
use std::mem;
use std::net::IpAddr;

/// At most `secs`, but not the same for all nodes that lost one hub.
fn jittered(secs: u32) -> Duration {
    let random = f64::from(os_rng().next_u32()) / f64::from(u32::MAX);
    Duration::from_secs(u64::from(secs)).mul_f64(0.25f64.mul_add(-random, 1.0))
}

impl Daemon {
    /// ACK handler, mutation half. Parse done by `proto::parse_ack`;
    /// this merges the options and hands over to [`Self::activate`],
    /// unless the peer asked for a doorbell first.
    pub(super) fn on_ack(&mut self, id: ConnId, body: &[u8]) -> Result<bool, DispatchError> {
        let parsed = parse_ack(body)?;
        let conn = self.conn_mut(id);

        // `ack_h:237`: replayed ACK after `allow_request=None` would
        // re-run add_edge + send_everything.
        if conn.active || conn.peer_ack.is_some() {
            return Err(DispatchError::Unauthorized);
        }
        conn.peer_ack = Some((parsed.his_udp_port, parsed.his_weight));

        // PMTU only sticks if both sides set it.
        let mut his = parsed.his_options;
        if !(conn.options & his).contains(ConnOptions::PMTU_DISCOVERY) {
            conn.options.remove(ConnOptions::PMTU_DISCOVERY);
            his.remove(ConnOptions::PMTU_DISCOVERY);
        }
        // DOORBELL as well, see `ConnOptions::DOORBELL`.
        let doorbell = (conn.options & his).contains(ConnOptions::DOORBELL);
        conn.options |= his;
        conn.options.set(ConnOptions::DOORBELL, doorbell);

        // Per-host ClampMSS force-set/force-clear after merging
        // peer's options. Peer asked for ClampMSS but our hosts/NAME
        // says no → we win (local config trumps wire).
        if let Some(clamp) = conn.host_clamp_mss {
            conn.options.set(ConnOptions::CLAMP_MSS, clamp);
        }

        conn.allow_request = None;

        // `DORMANT` came first: the peer sleeps. `AWAKE` activates.
        if conn.doorbell != Doorbell::No {
            return Ok(false);
        }
        let peer = conn.name.clone();
        if let Some(od) = self.ondemand.as_mut() {
            // `conn.options` keeps the bit only if both ends set it.
            let capable = parsed.his_options.contains(ConnOptions::DOORBELL);
            od.sleeper.machine.learn(peer.clone(), capable);
            // Dialled for a doorbell: asked or closed, never activated.
            if od.asleep() {
                self.sleeper_step(Event::Ack(Bell { conn: id, peer }));
                return Ok(false);
            }
        }
        Ok(self.activate(id))
    }

    /// The connection becomes a full meta connection: edge, state dump
    /// and gossip. After `ACK`, or after `AWAKE` ends a dormant spell.
    pub(super) fn activate(&mut self, id: ConnId) -> bool {
        let conn = self.conn_mut(id);
        let Some((his_udp_port, his_weight)) = conn.peer_ack else {
            return false;
        };
        log::info!(target: "tincd::conn",
                   "Connection with {} ({}) activated",
                   conn.name, conn.hostname);

        let name = conn.name.clone();
        let conn_outgoing = conn.outgoing;
        let conn_addr = conn.address;
        let edge_addr = conn.address.map(|mut a| {
            // Peer's TCP-source addr, port rewritten to their UDP
            // port ("how do I reach you for data").
            a.set_port(his_udp_port);
            a
        });
        // midpoint: both weights non-negative so rounding mode is
        // moot. midpoint doesn't overflow.
        let edge_weight = i32::midpoint(his_weight, conn.estimated_weight);
        let edge_options = conn.options;

        let edge_addr = edge_addr.and_then(|a| self.underlay(a));
        let conn_addr = conn_addr.and_then(|a| self.underlay(a));
        self.last_unroutable = None;

        // ACK reached — address worked. Pinned by tests/addrcache.rs.
        if let Some(oid) = conn_outgoing {
            if let Some(o) = self.outgoings.get_mut(oid)
                && o.state.conn() == Some(id)
            {
                o.state = OutState::Connected(id);
            }
            self.confirm_outgoing_address(oid, conn_addr);
            if let Some(a) = conn_addr {
                self.addr_owners.insert(a.get(), name.clone());
            }
        }

        // Idempotent (peer may already be in graph from transitive
        // ADD_EDGE).
        let peer_id = self.lookup_or_add_node(&name);

        if let Some(old) = self.nodes.get(&peer_id)
            && let Some(old_conn) = old.conn
            && old_conn != id
        {
            // The new conn wins, as in C, unless both are fresh: then a mutual
            // ConnectTo would make each end drop the stream the other kept, so
            // the smaller name keeps its outgoing conn. An older conn may be a
            // dead stream the peer is replacing.
            let now = self.timers.now();
            let race = Duration::from_secs(u64::from(self.settings.pingtimeout));
            let new_is_outgoing = conn_outgoing.is_some();
            let (old_is_outgoing, old_fresh) =
                self.conns.get(old_conn).map_or((false, false), |oc| {
                    let fresh = oc
                        .activated_at
                        .is_some_and(|t| now.saturating_duration_since(t) < race);
                    (oc.outgoing.is_some(), fresh)
                });
            let keep_old = old_fresh
                && old_is_outgoing != new_is_outgoing
                && old_is_outgoing == (self.name.as_str() < name.as_str());
            log::debug!(target: "tincd::conn",
                        "Established a second connection with {name}, closing the {}",
                        if keep_old { "new one" } else { "old one" });
            let (keep, drop_id) = if keep_old {
                (old_conn, id)
            } else {
                (id, old_conn)
            };
            if let Some(dropped_oid) = self
                .conns
                .get_mut(drop_id)
                .and_then(|dc| dc.outgoing.take())
            {
                match self.conns.get_mut(keep) {
                    Some(kc) if kc.outgoing.is_none() => {
                        kc.outgoing = Some(dropped_oid);
                        if let Some(o) = self.outgoings.get_mut(dropped_oid) {
                            o.state = OutState::Connected(keep);
                        }
                    }
                    _ => {
                        // Both conns own an Outgoing (cold-start
                        // duplicate `ConnectTo`). The slot was
                        // already `.take()`n off `drop_id` so
                        // `terminate()` won't see it; reap it here
                        // or it leaks for the daemon lifetime.
                        log::warn!(target: "tincd::conn",
                            "Two outgoing connections to the same node {name}!");
                        self.outgoings.remove(dropped_oid);
                    }
                }
            }
            self.terminate(drop_id);
            if keep_old {
                // Old conn's edge/NodeState already in place from
                // its own on_ack; don't fall through and clobber
                // with the now-dead `id`.
                self.run_graph_and_log();
                if self.ondemand.is_some() {
                    self.ondemand_race_won(keep);
                }
                return false;
            }
            // graph() covered by unconditional call below.
        }

        // Add only the forward edge. The reverse comes from the
        // PEER's `send_add_edge(everyone)` gossip. SSSP skips edges
        // without a reverse, so our edge is dead until peer's gossip
        // arrives — which it does in the same burst. Do not
        // synthesize the reverse: at 3+ nodes the relay's
        // `lookup_edge` would find it, idempotent-return, never
        // forward, and transitive nodes never learn the reverse.
        let fwd_eid = self
            .graph
            .add_edge(self.myself, peer_id, edge_weight, edge_options.bits());

        // getsockname → local_address, port rewritten to myport.udp.
        // SockRef is the non-owning wrapper.
        let local_addr = self
            .conns
            .get(id)
            .and_then(|c| {
                let sockref = socket2::SockRef::from(c.owned_fd());
                sockref.local_addr().ok().and_then(|sa| sa.as_socket())
            })
            .and_then(|a| self.underlay(a));
        if let Some(ea) = edge_addr {
            // Ipv6Addr::Display doesn't bracket (matches NI_NUMERICHOST).
            let (addr, port) = AddrStr::from_socket_addr(ea.get());
            // Rewrite local port to our udp port (peer sends UDP
            // there, not the ephemeral TCP port).
            let (la, lp) = if let Some(local) = local_addr {
                let mut local = local.get();
                local.set_port(self.my_udp_port);
                AddrStr::from_socket_addr(local)
            } else {
                let unspec = AddrStr::unspec();
                (unspec.clone(), unspec)
            };
            self.edge_addrs.insert(fwd_eid, (addr, port, la, lp));
        }
        self.nodes.insert(
            peer_id,
            NodeState {
                edge: Some(fwd_eid),
                conn: Some(id),
                edge_addr,
                edge_weight,
                edge_options,
            },
        );
        // Direct meta conn established — cancel any inflight punch.
        self.clear_punch(peer_id);

        self.seen.purge_mentions(&name);

        // `active` is the `broadcast_targets` "past ACK" filter. Set
        // before broadcast so the new conn does get its own edge back;
        // receiver's `seen.check` dups it.
        if let Some(conn) = self.conns.get_mut(id) {
            conn.active = true;
            conn.activated_at = Some(self.timers.now());
            if mem::take(&mut conn.counted_pending) {
                // Auth done: release the pre-auth accept slot.
                self.pending_meta = self.pending_meta.saturating_sub(1);
            }
        }

        // We added the new edge before this call, so we double-send
        // it; peer's `seen.check` dups it. Harmless; not worth
        // skipping fwd_eid.
        let mut nw = self.send_everything(id);

        // tunnelserver: send only to the new peer (hub mode — spokes
        // never learn about each other). Format ONCE then broadcast
        // (one nonce for all targets).
        if let Some(line) = self.fmt_add_edge(fwd_eid, Self::nonce()) {
            if self.settings.tunnelserver {
                if let Some(c) = self.conns.get_mut(id) {
                    nw |= c.send(format_args!("{line}"));
                }
            } else {
                nw |= self.broadcast_line(&line);
            }
        }

        // First time peer becomes reachable.
        self.run_graph_and_log();
        // Already reachable over another path: no transition fired.
        if self.graph.node(peer_id).is_some_and(|n| n.reachable) {
            self.doorbell_reachable(&name);
        }

        if self.ondemand.is_some() {
            self.ondemand_race_won(id);
        }
        nw
    }

    /// "This outgoing address worked": reset retry backoff, rewind
    /// the addr-cache cursor, and pin `addr` to the front of the
    /// cache. Called from `on_ack` (handshake completed) and the
    /// `Pong` arm (first-liveness-after-backoff). Centralised so the
    /// two sites can't drift; see conn-lifecycle P4.
    pub(super) fn confirm_outgoing_address(&mut self, oid: OutgoingId, addr: Option<UnderlayAddr>) {
        let Some(o) = self.outgoings.get_mut(oid) else {
            return;
        };
        o.timeout = 0;
        if let Some(a) = addr {
            o.addr_cache.add_recent(a);
        }
        o.addr_cache.reset();
    }

    /// Meta-conn WRITE handler.
    pub(super) fn on_conn_writable(&mut self, id: ConnId) {
        let conn = self.conn_mut(id);
        match conn.flush() {
            Ok(true) => {
                // outbuf empty → drop WRITE interest.
                if let Some(io_id) = self.conn(id).io_id
                    && let Err(e) = self.ev.set(io_id, Io::Read)
                {
                    log::error!(target: "tincd::conn",
                                    "io_set failed for {id:?}: {e}");
                    self.terminate(id);
                }
            }
            Ok(false) => {} // more to send; stay WRITE
            Err(e) => {
                log::info!(target: "tincd::conn",
                           "Connection write failed: {e}");
                self.terminate(id);
            }
        }
    }

    /// Connection teardown. `conn.active` gates `DEL_EDGE` broadcast
    /// (only past-ACK conns have an edge to delete).
    pub(super) fn terminate(&mut self, id: ConnId) {
        // Deregister from epoll before closing any fd. epoll keys on
        // the open-file-description; closing the dup'd Connection.fd
        // first makes epoll_ctl(DEL) EBADF (silently swallowed), and
        // if connecting_socks still holds the original socket the
        // description — and thus the epoll interest — survives →
        // level-triggered busy-loop on ERR|HUP into a freed slot.
        if let Some(io_id) = self.conns.get(id).and_then(|c| c.io_id) {
            self.ev.del(io_id);
        }
        self.forget_punch_dial(id);

        let Some(conn) = self.conns.remove(id) else {
            // Slotmap is generational; stale ConnId → None. Idempotent.
            return;
        };
        if conn.control {
            log::debug!(target: "tincd::conn",
                        "Closing connection with {}", conn.name);
        } else {
            log::info!(target: "tincd::conn",
                       "Closing connection with {}", conn.name);
        }
        let was_active = conn.active;
        let path_dead = conn.path_dead;
        let is_control = conn.control;
        if conn.counted_pending {
            self.pending_meta = self.pending_meta.saturating_sub(1);
        }
        let was_log = conn.log_level.is_some();
        let conn_name = conn.name.clone();
        let conn_outgoing = conn.outgoing;
        // Pre-ACK conns have no node_ids entry (only on_ack inserts).
        let conn_nid = self.node_ids.get(&conn_name).copied();
        // Drop now: OwnedFd closes; broadcast_line below skips this id.
        drop(conn);

        // If this was a log conn, re-check whether any remain and
        // close the gate if not. Doing this in `terminate` (not just
        // on EOF) covers all teardown paths (REQ_DISCONNECT, ping
        // timeout, error).
        if was_log && !self.conns.values().any(|c| c.log_level.is_some()) {
            log_tap::set_active(false);
        }

        self.detach_edge(id, &conn_name, conn_nid, was_active);

        // Outgoing retry, unconditionally on `outgoing` as in C. Gating on
        // `was_active` wedged a pre-ACK ping-sweep timeout forever: `on_ping_tick`
        // terminates directly, nothing re-drove the outgoing, and `stress_link_flap`
        // never reconnected after lo-up.
        if let Some(oid) = conn_outgoing
            && let Some(o) = self.outgoings.get_mut(oid)
            && o.state.conn() == Some(id)
        {
            o.state = OutState::Idle;
            // Reset backoff only if the conn got to ACK (proven-good
            // addr). Pre-ACK → keep the bumped backoff.
            if was_active {
                o.timeout = 0;
            }
            self.do_outgoing_connection(oid);
        }
        if was_active && conn_outgoing.is_some() && self.ondemand.is_some() {
            self.ondemand_conn_lost();
        }
        if was_active && self.cut_off() {
            self.retry_soon();
        }
        if !is_control {
            self.sleeper_conn_closed(id, &conn_name, conn_outgoing.is_some(), path_dead);
        }
        self.doorbell_closed(id, &conn_name);
    }

    /// Drop our edge to the peer of `id`, and its reverse once the peer is
    /// unreachable, gossiping `DEL_EDGE` if the connection was past `ACK`.
    /// On close, and when the connection becomes a doorbell.
    fn detach_edge(
        &mut self,
        id: ConnId,
        conn_name: &str,
        conn_nid: Option<NodeId>,
        was_active: bool,
    ) {
        // Clear the back-ref (node outlives conn).
        let our_edge = conn_nid
            .and_then(|nid| self.nodes.get_mut(&nid))
            .and_then(|ns| {
                if ns.conn == Some(id) {
                    ns.conn = None;
                    ns.edge.take()
                } else {
                    None
                }
            });

        // Edge cleanup. Only fires post-ACK.
        let Some(eid) = our_edge else {
            return;
        };
        if was_active && !self.settings.tunnelserver {
            let to_name = conn_name.to_owned();
            let my_name = self.name.clone();
            let line = DelEdge {
                from: my_name,
                to: to_name,
            }
            .format(Self::nonce());
            // nw covered by `maybe_set_write_any` below.
            let _nw = self.broadcast_line(&line);
        }

        self.graph.del_edge(eid);
        self.edge_addrs.remove(&eid);

        self.run_graph_and_log();

        // Reverse-edge cleanup if peer now unreachable.
        let peer_unreachable = conn_nid
            .and_then(|nid| self.graph.node(nid))
            .is_some_and(|n| !n.reachable);
        if was_active
            && peer_unreachable
            && let Some(peer_nid) = conn_nid
            && let Some(rev) = self.graph.lookup_edge(peer_nid, self.myself)
        {
            if !self.settings.tunnelserver {
                let line = DelEdge {
                    from: conn_name.to_owned(),
                    to: self.name.clone(),
                }
                .format(Self::nonce());
                // nw covered by `maybe_set_write_any` below
                // (this is the `97ef5af0` callsite that exposed
                // the bug class; `#[must_use]` now guards it).
                let _nw = self.broadcast_line(&line);
            }
            self.graph.del_edge(rev);
            self.edge_addrs.remove(&rev);
        }

        // `broadcast_line` queues to outbuf but doesn't arm WRITE
        // (it returns `nw` for the caller to do that). With
        // pinginterval=60, the next natural write arm is up to a
        // minute away — the DEL_EDGE sits in outbuf and the mesh
        // never learns this peer died. We're edge-triggered
        // epoll. Exposed by the purge integration test (mid
        // never gossips bob's death to alice).
        self.maybe_set_write_any();
    }

    /// An active connection becomes a doorbell we hold: its edges go
    /// away as if it had closed, and gossip no longer reaches it.
    pub(super) fn park(&mut self, id: ConnId) {
        let Some(conn) = self.conns.get_mut(id) else {
            return;
        };
        let was_active = mem::take(&mut conn.active);
        conn.activated_at = None;
        conn.pinged = false;
        conn.last_ping_sent = None;
        let name = conn.name.clone();
        let nid = self.node_ids.get(&name).copied();
        self.detach_edge(id, &name, nid, was_active);
    }

    /// Non-blocking drain of the off-thread resolver into `dns_hints` /
    /// `proxy_addrs`, also pushing results into any live `AddressCache` for that
    /// node so they are usable mid-round. Called from `on_periodic_tick` and from
    /// `setup_outgoing_connection`, since `RetryOutgoing` vs `Periodic` timer order
    /// isn't guaranteed.
    pub(super) fn drain_dns_worker(&mut self) {
        for DnsRes { tag, addrs } in self.dns_worker.drain() {
            match tag {
                DnsTag::Outgoing(node) if !addrs.is_empty() => {
                    for o in self.outgoings.values_mut().filter(|o| o.node_name == node) {
                        o.addr_cache.extend_resolved(addrs.iter().copied());
                    }
                    self.dns_hints.insert(node, addrs);
                }
                DnsTag::Outgoing(_) => {}
                DnsTag::Proxy => self.proxy_addrs = addrs,
            }
        }
    }

    /// Kick off (or short-circuit) the SOCKS/HTTP proxy host resolve.
    /// Literal IPs fill `proxy_addrs` synchronously so the common
    /// `Proxy = socks5 127.0.0.1 9050` works on the first dial;
    /// hostnames are queued on the worker (dedup'd there). No-op when
    /// no proxy is configured or the cache is already populated.
    pub(super) fn request_proxy_resolve(&mut self) {
        if !self.proxy_addrs.is_empty() {
            return;
        }
        let Some((host, port)) = self
            .settings
            .proxy
            .as_ref()
            .and_then(ProxyConfig::proxy_addr)
        else {
            return;
        };
        if let Ok(ip) = host.parse::<IpAddr>() {
            self.proxy_addrs = vec![SocketAddr::new(ip, port)];
        } else {
            self.dns_worker
                .request(DnsTag::Proxy, vec![(host.to_owned(), port)]);
        }
    }

    /// New slot, dialled right away unless `OnDemand` is asleep (the
    /// wake dials it). The node goes into the graph first so an
    /// `ADD_EDGE` arriving via another path can find it.
    pub(super) fn add_outgoing(&mut self, name: String, origin: OutOrigin) {
        self.lookup_or_add_node(&name);
        let addr_cache = AddressCache::open(&self.confbase, &name);
        let oid = self
            .outgoings
            .insert(Outgoing::new(name, origin, addr_cache));
        if !self.ondemand.as_ref().is_some_and(OnDemand::asleep) {
            self.setup_outgoing_connection(oid);
        }
    }

    /// Backoff over, or `tinc retry`: dial now if the slot is waiting.
    pub(super) fn wake_outgoing(&mut self, oid: OutgoingId) {
        if let Some(o) = self.outgoings.get_mut(oid)
            && matches!(o.state, OutState::Backoff(_))
        {
            o.state = OutState::Idle;
            self.setup_outgoing_connection(oid);
        }
    }

    pub(super) fn setup_outgoing_connection(&mut self, oid: OutgoingId) {
        // Drain DNS results first so worker results are visible to this
        // retry rather than the next; near-free when empty.
        self.drain_dns_worker();

        let Some(outgoing) = self.outgoings.get(oid) else {
            return;
        };
        if !matches!(outgoing.state, OutState::Idle) {
            return;
        }
        let name = outgoing.node_name.clone();

        // No node_ids entry = never ACK'd.
        let nid = self.node_ids.get(&name).copied();
        if let Some(cid) = nid
            .and_then(|nid| self.nodes.get(&nid))
            .and_then(|ns| ns.conn)
        {
            log::info!(target: "tincd::conn",
                       "Already connected to {name}");
            // The slot follows that conn, so its death redials.
            if let Some(c) = self.conns.get_mut(cid)
                && c.outgoing.is_none()
            {
                c.outgoing = Some(oid);
                if let Some(o) = self.outgoings.get_mut(oid) {
                    o.state = OutState::Connected(cid);
                }
            }
            return;
        }

        self.refresh_dial_addrs(oid);
        self.do_outgoing_connection(oid);
    }

    /// Start a fresh round over the addresses of slot `oid`.
    pub(super) fn refresh_dial_addrs(&mut self, oid: OutgoingId) {
        let Some(outgoing) = self.outgoings.get(oid) else {
            return;
        };
        let name = outgoing.node_name.clone();
        // No node_ids entry = never ACK'd.
        let nid = self.node_ids.get(&name).copied();

        // Edge-walk for known addresses, per retry on a fresh graph snapshot: for each
        // of bob's outgoing edges, the reverse edge's address is what that neighbour
        // reported seeing bob at. Reverseless edges (half-arrived gossip) are skipped;
        // an ungossiped bob leaves tier 2 empty.
        // Behind NAT that can be another node's listener (#100), so candidates
        // `addr_owners` attributes to someone else are dropped.
        let known: Vec<SocketAddr> = nid
            .into_iter()
            .flat_map(|n| self.graph.node_edges(n).iter().copied())
            .filter_map(|eid| self.graph.edge(eid)?.reverse)
            .filter_map(|rev| self.edge_addr(rev))
            .map(UnderlayAddr::get)
            // ADD_EDGE addrs are peer-authored gossip; don't let them
            // steer us at loopback/link-local.
            .filter(|sa| !addr::is_unwanted_dial_addr(sa))
            .filter(|sa| self.addr_owners.get(sa).is_none_or(|owner| *owner == name))
            // Off-thread getaddrinfo results for `Address=` hostnames
            // are operator-authored config, not peer input — chain
            // them *after* the unwanted-addr gate so e.g.
            // `Address = localhost 655` keeps working.
            .chain(self.dns_hints.get(&name).into_iter().flatten().copied())
            .collect();
        let config_addrs = resolve_config_addrs(&self.hosts, &name);
        // get_mut after the read-only walk (split borrow).
        if let Some(o) = self.outgoings.get_mut(oid) {
            o.addr_cache.set_config(config_addrs);
            o.addr_cache.add_known_addresses(known);
            // Pre-resolve hostname `Address=` lines for *this* round.
            // No-op for the common all-literal-IP config (NixOS test
            // fixtures). Fired here (not at `open()`) because
            // `add_known_addresses` resets the cursor anyway, and
            // every retry re-enters via this fn.
            let hosts = o.addr_cache.unresolved_hosts();
            if !hosts.is_empty() {
                self.dns_worker.request(DnsTag::Outgoing(name), hosts);
            }
        }
    }

    /// Insert `conn` into the slotmap and register its fd with the
    /// event loop. Shared by every conn-creation site (outgoing
    /// proxy-exec, outgoing async-socket, TCP accept, control-socket
    /// accept); on `ev.add` failure the slot is rolled back so the
    /// caller sees `None` and can clean up / try the next address
    /// without leaking a half-registered conn.
    pub(super) fn register_conn(&mut self, conn: Connection, io_mode: Io) -> Option<ConnId> {
        let id = self.conns.insert(conn);
        match self
            .ev
            .add(self.conns.get(id)?.as_fd(), io_mode, IoWhat::Conn(id))
        {
            Ok(io_id) => {
                self.conn_mut(id).io_id = Some(io_id);
                Some(id)
            }
            Err(e) => {
                log::error!(target: "tincd::conn", "io_add failed: {e}");
                self.conns.remove(id);
                None
            }
        }
    }

    /// Dial the slot's next address, or back off when none is left.
    pub(super) fn do_outgoing_connection(&mut self, oid: OutgoingId) {
        // A dial that already failed has nothing to redial from.
        let dialled = self
            .dial_next(oid)
            .filter(|&id| self.conns.contains_key(id));
        match (dialled, self.outgoings.get_mut(oid)) {
            (Some(id), Some(o)) => o.state = OutState::Dialing(id),
            (Some(_), None) => {}
            (None, _) => self.retry_outgoing(oid),
        }
    }

    /// Walk addr cache, register first non-sync-fail. `None`: no address
    /// left in this round. The slot's state is the caller's.
    /// `PROXY_EXEC`: socketpair+fork, skip async probe. `PROXY_SOCKS`/
    /// HTTP: connect to PROXY addr; peer addr still walked (it's the
    /// CONNECT target).
    pub(super) fn dial_next(&mut self, oid: OutgoingId) -> Option<ConnId> {
        // Cloned once: settings.proxy is immutable for the loop's
        // lifetime, no need to re-clone per address attempt.
        let proxy = self.settings.proxy.clone();
        loop {
            let outgoing = self.outgoings.get_mut(oid)?;
            let name = outgoing.node_name.clone();

            // PROXY_EXEC.
            // Walk addr cache for env vars; fd is socketpair half
            // (no probe).
            // A proxy dials the peer, so our address family does not apply.
            let family = if proxy.is_some() {
                AddrFamily::Any
            } else {
                self.settings.addressfamily
            };
            let next = next_dial_addr(&mut outgoing.addr_cache, &self.subnets, family, &name);
            let Some(addr) = next else {
                log::error!(target: "tincd::conn",
                            "Could not set up a meta connection to {name}");
                return None;
            };

            if let Some(ProxyConfig::Exec { cmd }) = &proxy {
                log::info!(target: "tincd::conn",
                            "Trying to connect to {name} ({addr}) via proxy exec");
                let fd = match outgoing::do_outgoing_pipe(
                    cmd,
                    addr.get(),
                    &name,
                    &self.name,
                    self.netname.as_deref(),
                ) {
                    Ok(fd) => fd,
                    Err(e) => {
                        log::error!(target: "tincd::conn",
                                    "Proxy exec failed for {name}: {e}");
                        continue; // try next addr
                    }
                };
                let flags = OFlag::from_bits_truncate(fcntl(&fd, FcntlArg::F_GETFL).unwrap_or(0));
                let _ = fcntl(&fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK));
                // No async connect; ready NOW.
                let now = self.timers.now();
                let addr = addr.get();
                let mut conn =
                    Connection::new_outgoing(fd, name.clone(), fmt_addr(&addr), addr, oid, now);
                conn.connecting = false;
                let Some(id) = self.register_conn(conn, Io::Read) else {
                    continue;
                };
                // Proxy is transport; peer expects ID.
                if let Some(conn) = self.conns.get_mut(id) {
                    log::info!(target: "tincd::conn",
                                "Connected to {} ({}) via proxy exec",
                                conn.name, conn.hostname);
                    let needs_write = conn.send(format_args!(
                        "{} {} {}.{}",
                        Request::Id,
                        self.name,
                        tinc_proto::request::PROT_MAJOR,
                        tinc_proto::request::PROT_MINOR
                    ));
                    if needs_write
                        && let Some(io_id) = self.conn(id).io_id
                        && let Err(e) = self.ev.set(io_id, Io::ReadWrite)
                    {
                        log::error!(target: "tincd::conn",
                                            "io_set failed: {e}");
                        self.terminate(id);
                    }
                }
                return Some(id);
            }

            // SOCKS/HTTP: connect to PROXY addr.
            // Addr cache still walks PEER addrs (CONNECT target
            // varies).
            let proxy_hp = proxy.as_ref().and_then(ProxyConfig::proxy_addr);
            let attempt = if proxy_hp.is_some() {
                // Pre-resolved off-thread (setup) and refreshed in
                // `retry_outgoing`. Empty ⇒ worker hasn't answered
                // yet, or NXDOMAIN — either way back off; the retry
                // timer re-drives once the worker fills it.
                let Some(&proxy_addr) = self.proxy_addrs.first() else {
                    log::error!(target: "tincd::conn",
                                "Proxy address not resolved (yet) for {name}");
                    return None;
                };
                try_connect_via_proxy(proxy_addr, addr.get(), &name, &self.settings.sockopts)
            } else {
                try_connect(
                    addr,
                    &name,
                    &self.settings.bind_to_address,
                    &self.settings.sockopts,
                )
            };

            match attempt {
                ConnectAttempt::Started { sock, addr } => {
                    // WRITE registration triggers `on_connecting`
                    // when kernel finishes async connect.
                    let now = self.timers.now();
                    // one fd, one owner. probe_connecting() takes a
                    // BorrowedFd from Connection.fd; no dup, no
                    // second map. (An earlier shape dup'd into a
                    // separate `connecting_socks` map — two fds on
                    // one open-file-description → epoll-interest
                    // leak → 100% CPU busy-loop on the pre-ACK
                    // timeout path. See netns/busyloop.rs.)
                    let fd = OwnedFd::from(sock);
                    let conn = Connection::new_outgoing(fd, name, fmt_addr(&addr), addr, oid, now);
                    // IO_READ|IO_WRITE. EPOLLOUT fires on connect
                    // complete or fail. READ too (loopback connect+
                    // immediate-data is possible).
                    let Some(id) = self.register_conn(conn, Io::ReadWrite) else {
                        continue;
                    };
                    return Some(id);
                }
                ConnectAttempt::Retry => {}
                ConnectAttempt::Exhausted => return None,
            }
        }
    }

    /// Wait longer after each failure.
    pub(super) fn retry_outgoing(&mut self, oid: OutgoingId) {
        let mut longest = self.settings.maxtimeout;
        if self.cut_off() {
            // All slots together dial once per `PingInterval`, which costs
            // no more than a working connection.
            let slots = u32::try_from(self.outgoings.len()).unwrap_or(u32::MAX);
            let each = self.settings.pinginterval.max(RETRY_SOON_SECS);
            longest = longest.min(each.saturating_mul(slots));
        }
        let Some(outgoing) = self.outgoings.get_mut(oid) else {
            return;
        };
        let timeout = outgoing.bump_timeout(longest);
        // Reset here so next retry walks from top.
        outgoing.addr_cache.reset();
        let name = outgoing.node_name.clone();
        let after = jittered(timeout);
        log::info!(target: "tincd::conn",
                   "Trying to re-establish outgoing connection in {:.1} seconds",
                   after.as_secs_f64());
        outgoing.state =
            OutState::Backoff(self.timers.add_after(TimerWhat::RetryOutgoing(oid), after));

        // Clear the DNS hint map so the next `setup_outgoing_
        // connection` chains *fresh* DNS, not the addrs that just
        // failed. The re-queue itself happens there too (single call
        // site, dedup'd in the worker).
        self.dns_hints.remove(&name);
        // Proxy host re-resolve: only fires while the cache is empty
        // (NXDOMAIN or worker hasn't answered). A working proxy addr
        // is stable for the daemon lifetime.
        self.request_proxy_resolve();

        // Every candidate failed on a shortcut slot: try a sim-open
        // punch through the relay. One attempt per backoff cycle.
        if self
            .outgoings
            .get(oid)
            .is_some_and(|o| o.origin == OutOrigin::AutoShortcut)
        {
            self.maybe_start_punch(&name);
        }
    }

    /// No meta connection is left. Not while another node uses our name:
    /// then `on_periodic_tick` wants us to stay away.
    fn cut_off(&self) -> bool {
        self.sleeptime == SLEEPTIME_MIN && !self.conns.values().any(|c| c.active)
    }

    /// Dial some waiting slots soon after their last round, `ConnectTo`
    /// first, then those with the fewest failures. Not all: `AutoConnect`
    /// may have made one for every node of the mesh.
    fn retry_soon(&mut self) {
        let mut slots: Vec<_> = self.outgoings.values().collect();
        slots.sort_by_key(|o| (o.origin != OutOrigin::ConfigConnectTo, o.timeout));
        for o in slots.into_iter().take(RETRY_SOON_SLOTS) {
            if let OutState::Backoff(timer) = &o.state {
                self.timers.shorten(timer, jittered(RETRY_SOON_SECS));
            }
        }
    }

    /// A local packet has no route: dial soon. Only after a quiet time, or
    /// a program that keeps trying would make us dial all the time.
    pub(in crate::daemon) fn unroutable(&mut self, frame: &[u8]) {
        if !self.cut_off() || !DeviceIo::is_directed(frame, &self.subnets, self.dns.as_ref()) {
            return;
        }
        let now = self.timers.now();
        let quiet = Duration::from_secs(u64::from(self.settings.pinginterval));
        let last = self.last_unroutable.replace(now);
        if last.is_none_or(|last| now.saturating_duration_since(last) >= quiet) {
            self.retry_soon();
        }
    }

    /// Async connect completion check. Returns `true` to fall through
    /// to write/read. Fall-through saves a loop iteration: the socket
    /// is writable now and the ID line is queued. (LT would re-fire
    /// next turn anyway; this just avoids the round-trip.)
    pub(super) fn on_connecting(&mut self, id: ConnId) -> bool {
        let Some(conn) = self.conns.get(id) else {
            log::warn!(target: "tincd::conn",
                       "on_connecting: no conn for {id:?}");
            self.terminate(id);
            return false;
        };
        match probe_connecting(conn.owned_fd().as_fd()) {
            Ok(true) => {
                self.finish_connecting(id);
                true
            }
            Ok(false) => false, // spurious
            Err(e) => {
                // was_active=false (no edge yet) → terminate won't
                // gossip DEL_EDGE.
                let (name, hostname) = self
                    .conns
                    .get(id)
                    .map(|c| (c.name.clone(), c.hostname.clone()))
                    .unwrap_or_default();
                log::debug!(target: "tincd::conn",
                            "Error while connecting to {name} ({hostname}): {e}");
                // Punch dials recover from RST by re-dialing.
                self.on_punch_dial_failed(id);
                // terminate() now re-drives do_outgoing_connection
                // for any conn that maps to an Outgoing (C parity);
                // no need to drive it again here.
                self.terminate(id);
                false
            }
        }
    }

    /// `add_recent_address` is deferred to `on_ack` (the right port
    /// alone doesn't mean tinc).
    pub(super) fn finish_connecting(&mut self, id: ConnId) {
        let Some(conn) = self.conns.get_mut(id) else {
            return;
        };
        log::info!(target: "tincd::conn",
                   "Connected to {} ({})", conn.name, conn.hostname);
        conn.last_ping_time = self.timers.now();
        conn.connecting = false;

        // send_proxyrequest before send_id. Both queue into outbuf,
        // flush in one send(). Pipelining is intentional: proxy
        // buffers the ID line while processing greeting.
        let mut needs_write = false;
        if let (true, Some(proxy)) = (conn.outgoing.is_some(), &self.settings.proxy) {
            match proxy {
                ProxyConfig::Exec { .. } => {
                    // Unreachable (Exec skips finish_connecting);
                    // arm makes match exhaustive.
                }
                ProxyConfig::Http { .. } => {
                    // send() appends `\n` → wire is `CONNECT h:p
                    // HTTP/1.1\r\n\r\n`. No Host: header (RFC 7230
                    // §5.4 violation; proxies accept it). conn.
                    // address is the PEER addr (proxy is transport).
                    let Some(target) = conn.address else {
                        log::error!(target: "tincd::conn",
                            "HTTP proxy: no peer address on {}", conn.name);
                        self.terminate(id);
                        return;
                    };
                    // Bracket IPv6 (RFC 7230 §2.7.1). `CONNECT
                    // ::1:655` would be ambiguous. SocketAddr::
                    // Display brackets v6.
                    let line = format!("CONNECT {target} HTTP/1.1\r\n\r\n");
                    needs_write |= conn.send_raw(line.as_bytes());
                    log::debug!(target: "tincd::conn",
                        "Queued HTTP CONNECT for {} → {target}", conn.name);
                    conn.proxy = Some(socks::ProxyWait::Http);
                }
                ProxyConfig::Socks4 { .. } | ProxyConfig::Socks5 { .. } => {
                    // Target = PEER addr.
                    let (Some(target), Some(socks_type)) = (conn.address, proxy.socks_type())
                    else {
                        log::error!(target: "tincd::conn",
                            "SOCKS proxy: no peer address on {}", conn.name);
                        self.terminate(id);
                        return;
                    };
                    let creds = proxy.socks_creds();
                    match socks::build_request(socks_type, target, creds.as_ref()) {
                        Ok(bytes) => {
                            needs_write |= conn.send_raw(&bytes);
                            conn.proxy = Some(socks::ProxyWait::Socks(socks_type));
                        }
                        Err(e) => {
                            // SOCKS4+IPv6, or 256-byte cred.
                            log::error!(target: "tincd::conn",
                                "SOCKS request build failed for {}: {e:?}",
                                conn.name);
                            self.terminate(id);
                            return;
                        }
                    }
                }
            }
        }

        // The initiator speaks first. A punch responder waits.
        let Some(conn) = self.conns.get_mut(id) else {
            return;
        };
        if conn.role == Role::Initiator {
            needs_write |= conn.send(format_args!(
                "{} {} {}.{}",
                Request::Id,
                self.name,
                tinc_proto::request::PROT_MAJOR,
                tinc_proto::request::PROT_MINOR
            ));
        }

        // Re-register: was ReadWrite (probe); now READ (or RW if
        // queued).
        if let Some(io_id) = self.conn(id).io_id {
            let interest = if needs_write { Io::ReadWrite } else { Io::Read };
            if let Err(e) = self.ev.set(io_id, interest) {
                log::error!(target: "tincd::conn",
                            "io_set failed for {id:?}: {e}");
                self.terminate(id);
            }
        }
    }
}
