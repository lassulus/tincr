//! The daemon's only way to the TUN/TAP device. Every frame crosses here,
//! and each method says where the frame came from. With `OnDemand` this is
//! also where traffic is counted as activity.

use std::io;
use std::mem;
use std::net::{Ipv4Addr, Ipv6Addr};

use tinc_device::{Device, DeviceArena, DrainResult, GroBucket};
use tinc_proto::Subnet;

use super::super::ondemand::{LOG_TARGET, describe};
use super::helpers;
use crate::dns::DnsConfig;
use crate::packet::{ETH_P_IP, ETH_P_IPV6, ethertype};
use crate::subnet_tree::{Owner, SubnetTree};

pub(crate) struct DeviceIo {
    dev: Box<dyn Device>,
    /// `Some` with `OnDemand`.
    activity: Option<Activity>,
}

/// Directed unicast that crossed.
#[derive(Default)]
struct Activity {
    /// Since the last [`DeviceIo::take_activity`].
    recent: bool,
    /// Since the last [`DeviceIo::start_exchange`], by direction.
    sent: bool,
    received: bool,
}

impl DeviceIo {
    pub(crate) fn new(dev: Box<dyn Device>, on_demand: bool) -> Self {
        Self {
            dev,
            activity: on_demand.then(Activity::default),
        }
    }

    /// Frames the local kernel wants sent. Pass each to
    /// [`Self::directed_read`].
    pub(crate) fn drain(&mut self, arena: &mut DeviceArena, cap: usize) -> io::Result<DrainResult> {
        self.dev.drain(arena, cap)
    }

    /// Count a drained frame. True if it is directed unicast for the
    /// mesh, the only traffic that wakes an `OnDemand` daemon.
    pub(crate) fn directed_read(
        &mut self,
        frame: &[u8],
        subnets: &SubnetTree,
        dns: Option<&DnsConfig>,
    ) -> bool {
        let hit = self.activity.is_some() && Self::is_directed(frame, subnets, dns);
        if let Some(activity) = self.activity.as_mut() {
            activity.recent |= hit;
            activity.sent |= hit;
        }
        hit
    }

    /// The test [`Self::directed_read`] applies, without counting.
    pub(crate) fn is_directed(frame: &[u8], subnets: &SubnetTree, dns: Option<&DnsConfig>) -> bool {
        let (dns4, dns6) = dns.map_or((None, None), |d| (d.dns_addr4, d.dns_addr6));
        directed(frame, subnets, dns4, dns6)
    }

    fn delivered(&mut self, frame: &[u8], subnets: &SubnetTree) {
        if let Some(activity) = self.activity.as_mut() {
            let hit = directed(frame, subnets, None, None);
            if hit && !activity.sent && !activity.received {
                log::info!(target: LOG_TARGET, "First packet: {}", describe(frame));
            }
            activity.recent |= hit;
            activity.received |= hit;
        }
    }

    /// A peer's frame. Coalesced into `gro` when armed, else written now.
    pub(crate) fn deliver(
        &mut self,
        gro: &mut Option<GroBucket>,
        frame: &[u8],
        subnets: &SubnetTree,
    ) {
        self.delivered(frame, subnets);
        helpers::gro_offer_or_write(self.dev.as_mut(), gro, frame);
    }

    /// A peer's frame, queued until [`Self::flush_staged`].
    pub(crate) fn deliver_staged(&mut self, frame: &[u8], subnets: &SubnetTree) {
        self.delivered(frame, subnets);
        if let Err(e) = self.dev.write_stage(frame) {
            log::debug!(target: "tincd::net", "Error writing to device: {e}");
        }
    }

    pub(crate) fn flush_staged(&mut self) {
        if let Err(e) = self.dev.write_flush() {
            log::debug!(target: "tincd::net", "device write_flush: {e}");
        }
    }

    /// `Unsupported` means `gro_enabled` let a device without `vnet_hdr`
    /// through at setup.
    pub(crate) fn flush_gro(&mut self, bucket: &mut GroBucket) {
        if let Some(buf) = bucket.flush()
            && let Err(e) = self.dev.write_super(buf)
        {
            log::warn!(target: "tincd::net", "GRO super write failed: {e}");
        }
    }

    /// A frame we made ourselves: ARP, NDP, ICMP or DNS answer. Never
    /// counts as activity.
    pub(crate) fn reply(&mut self, frame: &[u8]) -> io::Result<usize> {
        self.dev.write(frame)
    }

    /// Whether directed unicast crossed in either direction since the
    /// last call.
    pub(crate) fn take_activity(&mut self) -> bool {
        self.activity
            .as_mut()
            .is_some_and(|a| mem::take(&mut a.recent))
    }

    /// Watch for [`Self::both_ways`] anew. `sent`: a frame we already
    /// read from the device is the first of the exchange.
    pub(crate) fn start_exchange(&mut self, sent: bool) {
        if let Some(activity) = self.activity.as_mut() {
            activity.sent = sent;
            activity.received = false;
        }
    }

    pub(crate) fn both_ways(&self) -> bool {
        self.activity.as_ref().is_some_and(|a| a.sent && a.received)
    }
}

/// Whether a router-mode frame has a directed unicast destination. Not
/// multicast, not a broadcast address, not IPv6 link-local and not the
/// local DNS stub: on a real mesh that traffic (SSDP, MLD, discovery
/// beacons) is constant and would keep the node awake forever. A relay
/// asks the same before it rings a sleeper.
pub(crate) fn directed(
    data: &[u8],
    subnets: &SubnetTree,
    dns4: Option<Ipv4Addr>,
    dns6: Option<Ipv6Addr>,
) -> bool {
    match ethertype(data) {
        Some(ETH_P_IP) => {
            let Some(&[a, b, c, d]) = data.get(30..34) else {
                return false;
            };
            let dst = Ipv4Addr::new(a, b, c, d);
            // An ownerless subnet is a `BroadcastSubnet`.
            a < 224
                && Some(dst) != dns4
                && !subnets.lookup_ipv4(dst, |_| true).is_some_and(|(s, owner)| {
                    *owner == Owner::Broadcast
                        || matches!(*s, Subnet::V4 { addr, prefix, .. }
                            if prefix <= 30 && dst.to_bits() == addr.to_bits() | (u32::MAX >> prefix))
                })
        }
        Some(ETH_P_IPV6) => {
            let Some(dst) = data.get(38..54).and_then(|b| <[u8; 16]>::try_from(b).ok()) else {
                return false;
            };
            let dst = Ipv6Addr::from(dst);
            !dst.is_multicast()
                && !dst.is_unicast_link_local()
                && Some(dst) != dns6
                && subnets
                    .lookup_ipv6(&dst, |_| true)
                    .is_none_or(|(_, owner)| *owner != Owner::Broadcast)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(dst: [u8; 4]) -> Vec<u8> {
        let mut f = vec![0u8; 34];
        f[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());
        f[30..34].copy_from_slice(&dst);
        f
    }

    fn v6(dst: [u8; 2]) -> Vec<u8> {
        let mut f = vec![0u8; 54];
        f[12..14].copy_from_slice(&ETH_P_IPV6.to_be_bytes());
        f[38..40].copy_from_slice(&dst);
        f
    }

    /// The tree a node sees: its own /32, a /16 owned by a peer, and
    /// broadcast subnets.
    fn tree() -> SubnetTree {
        let mut t = SubnetTree::new();
        t.add("10.66.42.42/32".parse().unwrap(), "phone".into());
        t.add("10.66.0.0/16".parse().unwrap(), "hub".into());
        for s in ["255.255.255.255", "224.0.0.0/4", "ff00::/8", "fd00:b::/64"] {
            t.add_broadcast(s.parse().unwrap());
        }
        t
    }

    #[test]
    fn only_directed_unicast_counts() {
        let t = tree();
        let unicast = |f: &[u8]| directed(f, &t, None, None);
        assert!(unicast(&v4([10, 66, 42, 42])));
        assert!(unicast(&v4([10, 66, 0, 1])));
        assert!(unicast(&v4([192, 0, 2, 1])), "unknown dst is still unicast");
        assert!(!unicast(&v4([10, 66, 255, 255])), "subnet broadcast");
        assert!(!unicast(&v4([224, 0, 0, 22])), "IGMP");
        assert!(!unicast(&v4([239, 255, 255, 250])), "SSDP");
        assert!(!unicast(&v4([255, 255, 255, 255])));
        assert!(unicast(&v6([0x00, 0x42])));
        assert!(!unicast(&v6([0xff, 0x12])), "LAN discovery multicast");
        assert!(!unicast(&v6([0xff, 0x02])), "MLD");
        assert!(!unicast(&v6([0xfe, 0x80])), "link-local");
        assert!(unicast(&v6([0xfe, 0xc0])));
        let mut bcast = v6([0xfd, 0x00]);
        bcast[41] = 0x0b;
        assert!(!unicast(&bcast), "IPv6 BroadcastSubnet");
        assert!(!unicast(&v4([10, 0, 0, 1])[..20]), "truncated");
    }

    #[test]
    fn the_dns_stub_address_does_not_count() {
        let t = tree();
        let dns4 = Ipv4Addr::new(10, 66, 42, 53);
        assert!(!directed(&v4(dns4.octets()), &t, Some(dns4), None));
        assert!(directed(&v4([10, 66, 42, 54]), &t, Some(dns4), None));
        let dns6 = Ipv6Addr::from([0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(!directed(&v6([0xfd, 0x00]), &t, None, Some(dns6)));
        assert!(directed(&v6([0xfd, 0x00]), &t, None, None));
    }

    /// `Forwarding = kernel` writes peer frames without routing them, and
    /// local answers are written from several places. All of it crosses
    /// here.
    #[test]
    fn counts_both_directions_but_not_replies() {
        let t = tree();
        let mut io = DeviceIo::new(Box::new(tinc_device::Dummy), true);
        assert!(!io.take_activity());
        io.reply(&v4([10, 66, 0, 1])).unwrap();
        io.deliver(&mut None, &v4([224, 0, 0, 22]), &t);
        assert!(!io.directed_read(&v4([255, 255, 255, 255]), &t, None));
        assert!(!io.take_activity());
        io.deliver(&mut None, &v4([10, 66, 42, 42]), &t);
        assert!(io.take_activity());
        assert!(!io.take_activity());
        io.deliver_staged(&v4([10, 66, 42, 42]), &t);
        assert!(io.take_activity());
        assert!(io.directed_read(&v4([10, 66, 0, 1]), &t, None));
        assert!(io.take_activity());

        // Neither the packet that woke us nor strays from before are an
        // answer to it.
        io.start_exchange(true);
        assert!(!io.both_ways());
        assert!(io.directed_read(&v4([10, 66, 0, 1]), &t, None));
        assert!(!io.both_ways());
        io.deliver(&mut None, &v4([10, 66, 42, 42]), &t);
        assert!(io.both_ways());

        let mut off = DeviceIo::new(Box::new(tinc_device::Dummy), false);
        assert!(!off.directed_read(&v4([10, 66, 0, 1]), &t, None));
        off.deliver(&mut None, &v4([10, 66, 42, 42]), &t);
        assert!(!off.take_activity());
    }
}
