//! `DNSForward`: queries the DNS stub does not own (`dns::owns`) are
//! relayed over plain UDP to upstream resolvers.
//!
//! One unconnected socket per address family, opened on first use and
//! sent from like any other daemon socket (on Android tincd's app is
//! excluded from its own VPN, so this reaches the real network). Each
//! query goes to every upstream under a fresh random ID; the first
//! answer from a current upstream whose ID is in flight goes back to
//! the client from `DNSAddress`, with the client's ID. Later answers
//! find no entry and are dropped. At most [`MAX_INFLIGHT`] entries,
//! expired after [`TIMEOUT`] when the table is full; a lost query is
//! the client's to retry.
//!
//! No TCP: a truncated (TC) answer passes through as is, and the
//! client's TCP retry to `DNSAddress` gets the normal route treatment
//! (ICMP unreachable unless a node owns the address).
//!
//! Nothing here touches `OnDemand`: forwarding neither wakes a sleeping
//! daemon nor counts as activity.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use rand_core::Rng;
use tinc_crypto::os_rng;

use super::{Daemon, IoWhat};
use crate::dns::Client;
use crate::event::Io;
use crate::wire::array;

/// Past this an unanswered query may be evicted.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Queries in flight; more are dropped until some are answered or expire.
const MAX_INFLIGHT: usize = 256;
/// Largest answer relayed. Clients advertise at most this as EDNS size;
/// a bigger datagram would arrive cut and is dropped.
const MAX_ANSWER: usize = 4096;

struct Pending {
    client: Client,
    /// The client's query ID.
    id: u16,
    /// Ethernet header of the query, for the reply's MACs.
    eth: [u8; 14],
    deadline: Instant,
}

/// Forwarding state; idle (no sockets) until the first relayed query.
#[derive(Default)]
pub(crate) struct DnsForward {
    /// IPv4 and IPv6 socket; registered for life once open.
    socks: [Option<UdpSocket>; 2],
    /// By the ID sent upstream.
    inflight: HashMap<u16, Pending>,
}

impl Daemon {
    /// Relay `query`, which `client` sent in `frame`, to every upstream.
    pub(super) fn dns_forward(
        &mut self,
        upstreams: &[SocketAddr],
        frame: &[u8],
        client: Client,
        query: &[u8],
    ) {
        let now = self.timers.now();
        let inflight = &mut self.dns_fwd.inflight;
        if inflight.len() >= MAX_INFLIGHT {
            inflight.retain(|_, p| p.deadline > now);
        }
        let (Some(&[a, b]), Some(&eth)) = (query.get(..2), array::<14>(frame, 0)) else {
            return;
        };
        if inflight.len() >= MAX_INFLIGHT {
            log::debug!(target: "tincd::dns", "{MAX_INFLIGHT} queries in flight, dropping one");
            return;
        }
        let id = loop {
            let mut r = [0u8; 2];
            os_rng().fill_bytes(&mut r);
            let id = u16::from_be_bytes(r);
            if !inflight.contains_key(&id) {
                break id;
            }
        };
        inflight.insert(
            id,
            Pending {
                client,
                id: u16::from_be_bytes([a, b]),
                eth,
                deadline: now + TIMEOUT,
            },
        );
        let mut out = query.to_vec();
        if let Some(h) = out.get_mut(..2) {
            h.copy_from_slice(&id.to_be_bytes());
        }
        for &up in upstreams {
            let Some(sock) = self.dns_fwd_socket(up.is_ipv6()) else {
                continue;
            };
            if let Err(e) = sock.send_to(&out, up) {
                log::debug!(target: "tincd::dns", "forward to {up}: {e}");
            }
        }
    }

    /// The socket for one family, opened and registered on first use.
    fn dns_fwd_socket(&mut self, v6: bool) -> Option<&UdpSocket> {
        let i = usize::from(v6);
        if self.dns_fwd.socks.get(i)?.is_none() {
            let any: SocketAddr = if v6 {
                (Ipv6Addr::UNSPECIFIED, 0).into()
            } else {
                (Ipv4Addr::UNSPECIFIED, 0).into()
            };
            let opened = UdpSocket::bind(any).and_then(|s| {
                s.set_nonblocking(true)?;
                self.ev
                    .add(s.as_fd(), Io::Read, IoWhat::DnsUpstream(u8::from(v6)))?;
                Ok(s)
            });
            match opened {
                Ok(s) => *self.dns_fwd.socks.get_mut(i)? = Some(s),
                Err(e) => {
                    log::debug!(target: "tincd::dns", "forwarding socket {any}: {e}");
                    return None;
                }
            }
        }
        self.dns_fwd.socks.get(i)?.as_ref()
    }

    /// Answers on socket `i`: back to their clients.
    pub(super) fn on_dns_upstream(&mut self, i: u8) {
        let mut buf = [0u8; MAX_ANSWER + 1];
        loop {
            let Some(Some(sock)) = self.dns_fwd.socks.get(usize::from(i)) else {
                return;
            };
            let (len, from) = match sock.recv_from(&mut buf) {
                Ok(r) => r,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) => {
                    log::debug!(target: "tincd::dns", "forwarding socket: {e}");
                    return;
                }
            };
            let Some(answer) = buf.get_mut(..len).filter(|_| len <= MAX_ANSWER) else {
                continue;
            };
            // Only responses, only from a current upstream.
            let (Some(&[a, b, flags]), true) = (
                answer.get(..3),
                self.dns.as_ref().is_some_and(|c| c.forward.contains(&from)),
            ) else {
                continue;
            };
            if flags & 0x80 == 0 {
                continue;
            }
            let Some(p) = self.dns_fwd.inflight.remove(&u16::from_be_bytes([a, b])) else {
                continue;
            };
            if let Some(h) = answer.get_mut(..2) {
                h.copy_from_slice(&p.id.to_be_bytes());
            }
            let frame = p.client.wrap(&p.eth, answer);
            log::debug!(target: "tincd::dns", "forwarded answer {len} bytes from {from}");
            if let Err(e) = self.device.write(&frame) {
                log::debug!(target: "tincd::dns", "device write failed: {e}");
            }
        }
    }

    /// `DNSForward` from the control socket. `None`: the stub is off.
    pub(super) fn set_dns_forward(&mut self, values: &[String]) -> Option<Result<(), String>> {
        let cfg = self.dns.as_mut()?;
        let r = cfg.set_forward(values);
        if r.is_ok() {
            log::info!(target: "tincd::dns", "DNSForward = {}", values.join(" "));
        }
        Some(r)
    }
}
