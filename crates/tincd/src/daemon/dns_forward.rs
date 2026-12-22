//! `DNSForward`: queries the DNS stub does not own (`dns::owns`) are
//! relayed over plain UDP to upstream resolvers.
//!
//! Each query goes to every upstream from its own socket under a random
//! ID, so a forged answer has to guess both. The first answer goes back
//! to the client from `DNSAddress`. A truncated answer passes through
//! and the client's TCP retry takes the normal route.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::mem;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use rand_core::Rng;
use tinc_conf::Config;
use tinc_crypto::os_rng;

use super::{Daemon, IoWhat};
use crate::dns::Client;
use crate::event::{Io, IoId};
use crate::wire::array;

/// Past this an unanswered query may be evicted.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Unanswered queries in flight; more are dropped.
const MAX_INFLIGHT: usize = 256;
/// Answered queries kept to spot silent upstreams. Each holds sockets.
const MAX_ANSWERED: usize = 32;
/// Largest answer relayed. Clients advertise at most this as EDNS size;
/// a bigger datagram would arrive cut and is dropped.
const MAX_ANSWER: usize = 4096;

/// Upstreams that missed [`TIMEOUT`] are logged at most this often each.
const WARN_EVERY: Duration = Duration::from_mins(1);

/// Deregister `io` before dropping.
struct Sock {
    udp: UdpSocket,
    io: IoId,
    v6: bool,
}

struct Pending {
    client: Client,
    /// The client's query ID.
    id: u16,
    /// Ethernet header of the query, for the reply's MACs.
    eth: [u8; 14],
    /// An answer has to repeat it.
    question: Vec<u8>,
    deadline: Instant,
    /// Upstreams that have not answered yet. The entry lives until all
    /// have or the deadline passes; only the first answer is relayed.
    waiting: Vec<SocketAddr>,
    answered: bool,
    socks: Vec<Sock>,
}

#[derive(Default)]
pub(crate) struct DnsForward {
    /// By the ID sent upstream.
    inflight: HashMap<u16, Pending>,
    /// When each silent upstream was last logged.
    warned: HashMap<SocketAddr, Instant>,
    /// `DNSForward` as the configuration file last had it.
    pub(super) configured: Vec<String>,
}

/// The question section, if it is a single uncompressed question.
fn question(msg: &[u8]) -> Option<&[u8]> {
    let mut end = 12;
    loop {
        let len = usize::from(*msg.get(end)?);
        if len & 0xC0 != 0 {
            return None;
        }
        end += 1 + len;
        if len == 0 {
            return msg.get(12..end + 4);
        }
    }
}

/// `DNSForward` in the configuration file.
pub(super) fn configured(config: &Config) -> Vec<String> {
    let values = config.lookup("DNSForward");
    values.map(|e| e.get_str().to_owned()).collect()
}

impl DnsForward {
    pub(super) fn new(config: &Config) -> Self {
        Self {
            configured: configured(config),
            ..Self::default()
        }
    }

    /// Drop entries past their deadline. Returns the upstreams that left
    /// one unanswered, each at most once per [`WARN_EVERY`], and the
    /// sockets to close. Runs on the next query, so a sleeping
    /// `OnDemand` daemon needs no timer for it.
    fn expire(&mut self, now: Instant) -> (Vec<SocketAddr>, Vec<Sock>) {
        let mut silent = Vec::new();
        let mut socks = Vec::new();
        self.inflight.retain(|_, p| {
            if p.deadline > now {
                return true;
            }
            for &up in &p.waiting {
                if !silent.contains(&up) {
                    silent.push(up);
                }
            }
            socks.append(&mut p.socks);
            false
        });
        self.warned
            .retain(|_, t| now.saturating_duration_since(*t) < WARN_EVERY);
        silent.retain(|up| match self.warned.entry(*up) {
            Entry::Occupied(_) => false,
            Entry::Vacant(v) => {
                v.insert(now);
                true
            }
        });
        (silent, socks)
    }

    /// Answered entries only wait for slower upstreams and take no place.
    fn full(&self) -> bool {
        self.inflight.values().filter(|p| !p.answered).count() >= MAX_INFLIGHT
    }

    /// Drop the oldest answered entries above [`MAX_ANSWERED`].
    fn trim_answered(&mut self) -> Vec<Sock> {
        let mut answered: Vec<(Instant, u16)> = self
            .inflight
            .iter()
            .filter(|(_, p)| p.answered)
            .map(|(&id, p)| (p.deadline, id))
            .collect();
        let excess = answered.len().saturating_sub(MAX_ANSWERED);
        answered.sort_unstable();
        answered
            .iter()
            .take(excess)
            .filter_map(|(_, id)| self.inflight.remove(id))
            .flat_map(|p| p.socks)
            .collect()
    }
}

impl Daemon {
    pub(super) fn dns_forward(
        &mut self,
        upstreams: &[SocketAddr],
        frame: &[u8],
        client: Client,
        query: &[u8],
    ) {
        let now = self.timers.now();
        let (silent, socks) = self.dns_fwd.expire(now);
        self.dns_fwd_close(socks);
        for up in silent {
            log::warn!(target: "tincd::dns",
                       "DNSForward upstream {up} did not answer within {}s", TIMEOUT.as_secs());
        }
        let (Some(&[a, b]), Some(&eth), Some(question)) =
            (query.get(..2), array::<14>(frame, 0), question(query))
        else {
            return;
        };
        if self.dns_fwd.full() {
            log::debug!(target: "tincd::dns", "{MAX_INFLIGHT} queries in flight, dropping one");
            return;
        }
        let id = loop {
            let mut r = [0u8; 2];
            os_rng().fill_bytes(&mut r);
            let id = u16::from_be_bytes(r);
            if !self.dns_fwd.inflight.contains_key(&id) {
                break id;
            }
        };
        let mut out = query.to_vec();
        if let Some(h) = out.get_mut(..2) {
            h.copy_from_slice(&id.to_be_bytes());
        }
        let mut socks: Vec<Sock> = Vec::new();
        for &up in upstreams {
            let v6 = up.is_ipv6();
            if !socks.iter().any(|s| s.v6 == v6)
                && let Some(s) = self.dns_fwd_socket(v6, id)
            {
                socks.push(s);
            }
            let Some(sock) = socks.iter().find(|s| s.v6 == v6) else {
                continue;
            };
            if let Err(e) = sock.udp.send_to(&out, up) {
                log::debug!(target: "tincd::dns", "forward to {up}: {e}");
            }
        }
        if socks.is_empty() {
            return;
        }
        self.dns_fwd.inflight.insert(
            id,
            Pending {
                client,
                id: u16::from_be_bytes([a, b]),
                eth,
                question: question.to_vec(),
                deadline: now + TIMEOUT,
                waiting: upstreams.to_vec(),
                answered: false,
                socks,
            },
        );
    }

    fn dns_fwd_socket(&mut self, v6: bool, id: u16) -> Option<Sock> {
        let any: SocketAddr = if v6 {
            (Ipv6Addr::UNSPECIFIED, 0).into()
        } else {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        };
        let opened = UdpSocket::bind(any).and_then(|sock| {
            sock.set_nonblocking(true)?;
            let io = self
                .ev
                .add(sock.as_fd(), Io::Read, IoWhat::DnsUpstream(id))?;
            Ok(Sock { udp: sock, io, v6 })
        });
        opened
            .inspect_err(|e| log::debug!(target: "tincd::dns", "forwarding socket {any}: {e}"))
            .ok()
    }

    fn dns_fwd_close(&mut self, socks: Vec<Sock>) {
        for s in socks {
            self.ev.del(s.io);
        }
    }

    pub(super) fn on_dns_upstream(&mut self, id: u16) {
        let mut buf = [0u8; MAX_ANSWER + 1];
        loop {
            let Some(p) = self.dns_fwd.inflight.get_mut(&id) else {
                return;
            };
            let got = p
                .socks
                .iter()
                .find_map(|s| match s.udp.recv_from(&mut buf) {
                    Ok(r) => Some(r),
                    Err(e) => {
                        if e.kind() != io::ErrorKind::WouldBlock {
                            log::debug!(target: "tincd::dns", "forwarding socket: {e}");
                        }
                        None
                    }
                });
            let Some((len, from)) = got else {
                return;
            };
            let Some(answer) = buf.get_mut(..len).filter(|_| len <= MAX_ANSWER) else {
                continue;
            };
            let (Some(&[a, b, flags]), true) = (
                answer.get(..3),
                p.waiting.contains(&from)
                    && self.dns.as_ref().is_some_and(|c| c.forward.contains(&from)),
            ) else {
                continue;
            };
            if flags & 0x80 == 0
                || u16::from_be_bytes([a, b]) != id
                || question(answer) != Some(p.question.as_slice())
            {
                continue;
            }
            p.waiting.retain(|&up| up != from);
            let first = !mem::replace(&mut p.answered, true);
            let (client, client_id, eth) = (p.client, p.id, p.eth);
            let socks = if p.waiting.is_empty() {
                self.dns_fwd
                    .inflight
                    .remove(&id)
                    .map_or_else(Vec::new, |p| p.socks)
            } else {
                self.dns_fwd.trim_answered()
            };
            self.dns_fwd_close(socks);
            if !first {
                continue;
            }
            if let Some(h) = answer.get_mut(..2) {
                h.copy_from_slice(&client_id.to_be_bytes());
            }
            let frame = client.wrap(&eth, answer);
            log::debug!(target: "tincd::dns", "forwarded answer {len} bytes from {from}");
            if let Err(e) = self.device.reply(&frame) {
                log::debug!(target: "tincd::dns", "device write failed: {e}");
            }
        }
    }

    /// `DNSForward` from the control socket. `None`: the stub is off.
    pub(super) fn set_dns_forward(&mut self, values: &[String]) -> Option<Result<(), String>> {
        let cfg = self.dns.as_mut()?;
        let old = cfg.forward.clone();
        let r = cfg.set_forward(values);
        if r.is_ok() && cfg.forward != old {
            let show = |l: &[SocketAddr]| {
                if l.is_empty() {
                    "(none)".to_owned()
                } else {
                    l.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            };
            log::info!(target: "tincd::dns",
                       "DNSForward: {} -> {}", show(&old), show(&cfg.forward));
        }
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending(deadline: Instant, waiting: &[SocketAddr]) -> Pending {
        Pending {
            client: Client::V4 {
                dns: Ipv4Addr::new(10, 0, 0, 53),
                src: Ipv4Addr::new(10, 0, 0, 1),
                sport: 4000,
            },
            id: 1,
            eth: [0; 14],
            question: Vec::new(),
            deadline,
            waiting: waiting.to_vec(),
            answered: false,
            socks: Vec::new(),
        }
    }

    /// An upstream that left queries unanswered is reported once per
    /// minute, however many queries it missed; one that answered is not.
    #[test]
    fn expire_reports_silent_upstreams_rate_limited() {
        let dead: SocketAddr = "10.64.0.1:53".parse().unwrap();
        let live: SocketAddr = "192.168.1.1:53".parse().unwrap();
        let t0 = Instant::now();
        let mut f = DnsForward::default();
        f.inflight.insert(1, pending(t0 + TIMEOUT, &[dead]));
        f.inflight.insert(2, pending(t0 + TIMEOUT, &[dead]));
        // `live` answered this one already; `dead` did not.
        f.inflight.insert(3, pending(t0 + 2 * TIMEOUT, &[dead]));

        assert!(f.expire(t0).0.is_empty(), "nothing is due yet");
        assert_eq!(f.expire(t0 + TIMEOUT).0, [dead]);
        assert_eq!(f.inflight.len(), 1);
        assert!(f.expire(t0 + 2 * TIMEOUT).0.is_empty(), "within the minute");
        assert!(f.inflight.is_empty());

        // Failing all the time still logs once a minute.
        f.inflight
            .insert(4, pending(t0 + WARN_EVERY + TIMEOUT, &[dead, live]));
        assert_eq!(f.expire(t0 + WARN_EVERY + TIMEOUT).0, [dead, live]);
    }

    /// One dead upstream leaves every answered query waiting for its
    /// deadline.
    #[test]
    fn answered_queries_take_no_place() {
        let dead: SocketAddr = "10.64.0.1:53".parse().unwrap();
        let t0 = Instant::now();
        let mut f = DnsForward::default();
        for id in 0..u16::try_from(MAX_INFLIGHT).unwrap() {
            let mut p = pending(t0 + TIMEOUT + Duration::from_millis(id.into()), &[dead]);
            p.answered = true;
            f.inflight.insert(id, p);
        }
        assert!(!f.full());
        f.trim_answered();
        assert_eq!(f.inflight.len(), MAX_ANSWERED);
        assert!(!f.inflight.contains_key(&0), "the oldest go first");

        for id in 1000..1000 + u16::try_from(MAX_INFLIGHT).unwrap() {
            f.inflight.insert(id, pending(t0 + TIMEOUT, &[dead]));
        }
        assert!(f.full());
    }

    #[test]
    fn question_section() {
        let q = |name: &[u8]| [&[0u8; 12][..], name, &[0, 1, 0, 1]].concat();
        let query = q(b"\x07example\x03com\x00");
        assert_eq!(question(&query), Some(&query[12..]));
        let mut answer = query.clone();
        answer.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 192, 0, 2, 7]);
        assert_eq!(question(&answer), question(&query));
        assert_ne!(question(&q(b"\x07exampl3\x03com\x00")), question(&query));
        assert_eq!(question(&q(b"\xC0\x0C")), None, "compressed");
        assert_eq!(question(&query[..20]), None, "truncated");
    }
}
