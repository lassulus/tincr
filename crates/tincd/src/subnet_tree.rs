//! `subnet.c`: the routing table.
//!
//! When a packet arrives on the TUN device, `route_ipv4` does
//! `lookup_subnet_ipv4(dst)` → owner node → `send_packet(owner, ...)`.
//! That lookup is a longest-prefix match against every subnet every
//! node has advertised. This module is that table.
//!
//! ## Data structure
//!
//! Three `BTreeMap`s, one per address family. Lookups never cross
//! families, and separate trees keep the borrow checker happy when v4
//! and v6 lookups happen on the same packet (TAP mode with dual-stack
//! ARP).
//!
//! ## The comparator is the algorithm
//!
//! The keys sort by prefix length DESCENDING first, so in-order tree
//! iteration visits `/32` before `/24` before `/8`. Lookup is then a
//! linear scan: the first mask match is the longest match. No trie
//! needed — the sort order does the work. The ordering matches C
//! tinc's comparators so route selection agrees across the mesh.
//!
//! ## What's not here
//!
//! - A lookup cache (hot-path optimization; add if profiling asks).
//! - A per-node subnet index. The global table is enough for routing;
//!   the per-node view (`dump subnets`) filters the global tree by
//!   owner.

#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tinc_proto::Subnet;

/// Subset of `224.0.0.0/4` or `ff00::/8`? Subset, not intersect: a /0
/// default is fine; only equal-or-longer prefixes can out-LPM the
/// ownerless broadcast entries.
#[must_use]
pub(crate) fn is_multicast_subnet(subnet: &Subnet) -> bool {
    match *subnet {
        Subnet::V4 { addr, prefix, .. } => prefix >= 4 && addr.is_multicast(),
        Subnet::V6 { addr, prefix, .. } => prefix >= 8 && addr.is_multicast(),
        Subnet::Mac { .. } => false,
    }
}

/// How much worse than the sleeper's own entry its stand-in ranks, in
/// the tree and on the wire. The sleeper's own entry therefore wins as
/// soon as the sleeper is reachable again.
const STAND_IN_WEIGHT: i32 = 1000;

/// Who the packets of an entry go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    /// Ownerless: flooded to every reachable peer.
    Broadcast,
    Node(String),
    /// We hold the doorbell of this sleeping node and take its packets
    /// until it wakes (`docs/design/ondemand.md`). Only ever in our own
    /// tree: peers see it as our subnet, [`stand_in`].
    HeldFor(String),
}

impl Owner {
    /// The owning node, if the entry is a node's own subnet.
    #[must_use]
    pub(crate) fn node(&self) -> Option<&str> {
        match self {
            Self::Node(name) => Some(name),
            Self::Broadcast | Self::HeldFor(_) => None,
        }
    }

    /// The node the addresses belong to, awake or asleep.
    #[must_use]
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Node(name) | Self::HeldFor(name) => Some(name),
            Self::Broadcast => None,
        }
    }

    /// Weight and owner levels of the routing order. Not derived: the
    /// variant order must not decide routing. A stand-in keeps the
    /// sleeper's weight and ranks [`STAND_IN_WEIGHT`] worse. On a tie
    /// broadcast is first, as C tinc's ownerless entries, then our own
    /// stand-in: another relay's stand-in for the same sleeper is a node
    /// entry of the same rank, and if that won on both relays they would
    /// forward to each other and neither would ring.
    fn rank(&self, weight: i32) -> (i64, u8, &str) {
        let weight = i64::from(weight);
        match self {
            Self::Broadcast => (weight, 0, ""),
            Self::HeldFor(name) => (weight + i64::from(STAND_IN_WEIGHT), 1, name),
            Self::Node(name) => (weight, 2, name),
        }
    }
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Broadcast => f.write_str("(broadcast)"),
            Self::Node(name) => f.write_str(name),
            Self::HeldFor(name) => write!(f, "{name} (asleep)"),
        }
    }
}

/// What a `HeldFor` entry for `subnet` is announced as: our subnet,
/// [`STAND_IN_WEIGHT`] worse. `None` where there is no stand-in: a MAC
/// address, or a weight that would saturate and could not be mapped back.
#[must_use]
pub(crate) fn stand_in(subnet: &Subnet) -> Option<Subnet> {
    let weight = subnet.weight().checked_add(STAND_IN_WEIGHT)?;
    match *subnet {
        Subnet::V4 { addr, prefix, .. } => Some(Subnet::V4 {
            addr,
            prefix,
            weight,
        }),
        Subnet::V6 { addr, prefix, .. } => Some(Subnet::V6 {
            addr,
            prefix,
            weight,
        }),
        Subnet::Mac { .. } => None,
    }
}

// One key type per family. The key stores the full `Subnet` (a `Copy` enum)
// plus its owner and lookup returns `(&Subnet, &Owner)` borrowed from it,
// avoiding a duplicate in the value; the owner `String` is the only
// allocation.

/// IPv4 sort key. Always holds `Subnet::V4` (enforced by `add()`); the whole
/// enum is kept so `lookup_ipv4` can return `&Subnet`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ipv4Key {
    subnet: Subnet,
    owner: Owner,
}

/// `subnet_compare_ipv6` sort key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ipv6Key {
    subnet: Subnet,
    owner: Owner,
}

/// `subnet_compare_mac` sort key.
///
/// No prefix length — MAC addresses are exact-match (TAP-mode bridge
/// learning, like a switch's FDB).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MacKey {
    subnet: Subnet,
    owner: Owner,
}

// Ord impls define the routing order (see module doc). The weight and
// owner levels are `Owner::rank`: ownerless (broadcast) entries
// sort before owned ones, which matches C tinc's ordering.

impl Ord for Ipv4Key {
    /// Four-level tiebreak:
    ///
    /// 1. `prefix` DESCENDING. Longest first.
    /// 2. `address` ascending (big-endian byte compare).
    /// 3. `weight` ascending. Lower weight = preferred route.
    /// 4. `owner` ascending, byte-lex (node names are `[A-Za-z0-9_]+`
    ///    so no UTF-8 surprises).
    fn cmp(&self, other: &Self) -> Ordering {
        let Subnet::V4 {
            addr: a,
            prefix: pa,
            weight: wa,
        } = self.subnet
        else {
            unreachable!("Ipv4Key holds non-V4 subnet")
        };
        let Subnet::V4 {
            addr: b,
            prefix: pb,
            weight: wb,
        } = other.subnet
        else {
            unreachable!("Ipv4Key holds non-V4 subnet")
        };

        pa.cmp(&pb)
            .reverse() // longest prefix first
            .then_with(|| a.cmp(&b))
            .then_with(|| self.owner.rank(wa).cmp(&other.owner.rank(wb)))
    }
}
impl PartialOrd for Ipv4Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ipv6Key {
    /// `subnet_compare_ipv6`. Same shape as v4, 16 bytes.
    fn cmp(&self, other: &Self) -> Ordering {
        let Subnet::V6 {
            addr: a,
            prefix: pa,
            weight: wa,
        } = self.subnet
        else {
            unreachable!("Ipv6Key holds non-V6 subnet")
        };
        let Subnet::V6 {
            addr: b,
            prefix: pb,
            weight: wb,
        } = other.subnet
        else {
            unreachable!("Ipv6Key holds non-V6 subnet")
        };

        pa.cmp(&pb)
            .reverse()
            .then_with(|| a.cmp(&b))
            .then_with(|| self.owner.rank(wa).cmp(&other.owner.rank(wb)))
    }
}
impl PartialOrd for Ipv6Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MacKey {
    /// `subnet_compare_mac`. THREE levels, not four — no prefix on MAC:
    /// 1. `address` (`memcmp` 6 bytes ≡ `[u8; 6]` `Ord`)
    /// 2. `weight`
    /// 3. `owner`
    fn cmp(&self, other: &Self) -> Ordering {
        let Subnet::Mac {
            addr: a,
            weight: wa,
        } = self.subnet
        else {
            unreachable!("MacKey holds non-Mac subnet")
        };
        let Subnet::Mac {
            addr: b,
            weight: wb,
        } = other.subnet
        else {
            unreachable!("MacKey holds non-Mac subnet")
        };

        a.cmp(&b)
            .then_with(|| self.owner.rank(wa).cmp(&other.owner.rank(wb)))
    }
}
impl PartialOrd for MacKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// SubnetTree

/// The global routing table, split by address family.
///
/// `Clone`: snapshot-and-publish for the TX fast path. Clone is O(n)
/// String clones (the `owner` field); for a 100-subnet mesh that's
/// ~1KB, called once per `ADD_SUBNET`/`DEL_SUBNET` gossip event —
/// rare. The hot path reads through `Arc<SubnetTree>`, no fence.
#[derive(Debug, Default, Clone)]
pub(crate) struct SubnetTree {
    ipv4: BTreeSet<Ipv4Key>,
    ipv6: BTreeSet<Ipv6Key>,
    mac: BTreeSet<MacKey>,
}

/// Is `ip` inside `subnet`? Prefixes shorter than /8 are default-route
/// style gateway advertisements (`0.0.0.0/0`, the `/1` split) that say
/// nothing about where an address lives.
#[must_use]
pub(crate) fn covers(subnet: &Subnet, ip: IpAddr) -> bool {
    let host = match (subnet, ip) {
        (Subnet::V4 { prefix, .. }, IpAddr::V4(addr)) if *prefix >= 8 => Subnet::V4 {
            addr,
            prefix: 32,
            weight: 0,
        },
        (Subnet::V6 { prefix, .. }, IpAddr::V6(addr)) if *prefix >= 8 => Subnet::V6 {
            addr,
            prefix: 128,
            weight: 0,
        },
        _ => return false,
    };
    subnet.matches(&host, true)
}

impl SubnetTree {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn insert(&mut self, subnet: Subnet, owner: Owner) -> bool {
        match subnet {
            Subnet::V4 { .. } => self.ipv4.insert(Ipv4Key { subnet, owner }),
            Subnet::V6 { .. } => self.ipv6.insert(Ipv6Key { subnet, owner }),
            Subnet::Mac { .. } => self.mac.insert(MacKey { subnet, owner }),
        }
    }

    // The lookup key owns its `String`. `BTreeSet` wants `K: Borrow<Q>`
    // and the key is a struct. Changes are rare, the allocation is cheap.
    fn remove(&mut self, subnet: Subnet, owner: Owner) -> bool {
        match subnet {
            Subnet::V4 { .. } => self.ipv4.remove(&Ipv4Key { subnet, owner }),
            Subnet::V6 { .. } => self.ipv6.remove(&Ipv6Key { subnet, owner }),
            Subnet::Mac { .. } => self.mac.remove(&MacKey { subnet, owner }),
        }
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = (&Subnet, &Owner)> {
        self.mac
            .iter()
            .map(|k| (&k.subnet, &k.owner))
            .chain(self.ipv4.iter().map(|k| (&k.subnet, &k.owner)))
            .chain(self.ipv6.iter().map(|k| (&k.subnet, &k.owner)))
    }

    /// Add a node's subnet. Idempotent.
    pub(crate) fn add(&mut self, subnet: Subnet, owner: String) {
        self.insert(subnet, Owner::Node(owner));
    }

    /// Add an ownerless (broadcast) subnet. Ownerless subnets divert
    /// to `route_broadcast`: the four hard-coded defaults (Ethernet
    /// broadcast, IPv4 limited broadcast, IPv4 multicast `224/4`,
    /// IPv6 multicast `ff00::/8`) plus any `BroadcastSubnet` config
    /// entries.
    pub(crate) fn add_broadcast(&mut self, subnet: Subnet) {
        self.insert(subnet, Owner::Broadcast);
    }

    /// `subnet_del`. Returns `true` if the entry was present.
    /// `splay_delete` is void; we expose the bool because `del_subnet_h` (the
    /// protocol handler) wants to log "got DEL for unknown subnet".
    pub(crate) fn del(&mut self, subnet: &Subnet, owner: &str) -> bool {
        self.remove(*subnet, Owner::Node(owner.to_owned()))
    }

    /// Exact-match lookup (prefix match is `lookup_ipv4`/`lookup_ipv6`). Used by
    /// `add_subnet_h`'s strictsubnets lookup-first check: a gossiped subnet already
    /// preloaded from hosts/ passes silently; only unlisted ones hit the gate.
    #[must_use]
    pub(crate) fn contains(&self, subnet: &Subnet, owner: &str) -> bool {
        let owner = Owner::Node(owner.to_owned());
        match *subnet {
            Subnet::V4 { .. } => self.ipv4.contains(&Ipv4Key {
                subnet: *subnet,
                owner,
            }),
            Subnet::V6 { .. } => self.ipv6.contains(&Ipv6Key {
                subnet: *subnet,
                owner,
            }),
            Subnet::Mac { .. } => self.mac.contains(&MacKey {
                subnet: *subnet,
                owner,
            }),
        }
    }

    /// Stand in for `subnet` of the sleeping node `sleeper`. Returns the
    /// wire form if it has to be announced now: no other sleeper holds
    /// the same prefix and weight yet.
    pub(crate) fn hold(&mut self, subnet: Subnet, sleeper: &str) -> Option<Subnet> {
        let wire = stand_in(&subnet)?;
        let first = !self.stands_in(&wire);
        let new = self.insert(subnet, Owner::HeldFor(sleeper.to_owned()));
        (new && first).then_some(wire)
    }

    /// Undo [`Self::hold`]. Returns the wire form if it has to be
    /// withdrawn now: this was the last sleeper holding it.
    pub(crate) fn release(&mut self, subnet: &Subnet, sleeper: &str) -> Option<Subnet> {
        let wire = stand_in(subnet)?;
        let gone = self.remove(*subnet, Owner::HeldFor(sleeper.to_owned()));
        (gone && !self.stands_in(&wire)).then_some(wire)
    }

    /// The subnets we stand in for on behalf of `sleeper`, at its weights.
    #[must_use]
    pub(crate) fn held_for(&self, sleeper: &str) -> Vec<Subnet> {
        self.entries()
            .filter(|(_, o)| matches!(o, Owner::HeldFor(name) if name == sleeper))
            .map(|(s, _)| *s)
            .collect()
    }

    fn stands_in(&self, wire: &Subnet) -> bool {
        self.entries()
            .any(|(s, o)| matches!(o, Owner::HeldFor(_)) && stand_in(s) == Some(*wire))
    }

    /// Whether we tell peers that `owner` has `subnet`. For `myself` that
    /// includes the wire form of a stand-in, so gossip echoing our own
    /// announcement finds it.
    #[must_use]
    pub(crate) fn announced_by(&self, subnet: &Subnet, owner: &str, myself: &str) -> bool {
        self.contains(subnet, owner) || (owner == myself && self.stands_in(subnet))
    }

    /// IPv4 longest-prefix lookup: linear scan in tree order, which sorts longer
    /// prefixes first, so the first mask hit is the LPM. The scan continues past
    /// hits whose owner `is_reachable` rejects, so an offline /24 falls back to
    /// someone's /16. With no reachable owner the last hit is still returned so the
    /// caller can name it in the log. Only nodes are asked: a broadcast entry
    /// and a stand-in always end the scan.
    pub(crate) fn lookup_ipv4(
        &self,
        addr: Ipv4Addr,
        mut is_reachable: impl FnMut(&str) -> bool,
    ) -> Option<(&Subnet, &Owner)> {
        // Build a /32 query subnet so we can reuse `Subnet::matches`
        // (which is `maskcmp` under the hood). Weight doesn't matter
        // for `matches(_, true)`.
        let q = Subnet::V4 {
            addr,
            prefix: 32,
            weight: 0,
        };
        let mut last_hit = None;
        for k in &self.ipv4 {
            if k.subnet.matches(&q, true) {
                last_hit = Some((&k.subnet, &k.owner));
                if k.owner.node().is_none_or(&mut is_reachable) {
                    break;
                }
            }
        }
        last_hit
    }

    /// IPv6 longest-prefix lookup. Same as v4.
    pub(crate) fn lookup_ipv6(
        &self,
        addr: &Ipv6Addr,
        mut is_reachable: impl FnMut(&str) -> bool,
    ) -> Option<(&Subnet, &Owner)> {
        let q = Subnet::V6 {
            addr: *addr,
            prefix: 128,
            weight: 0,
        };
        let mut last_hit = None;
        for k in &self.ipv6 {
            if k.subnet.matches(&q, true) {
                last_hit = Some((&k.subnet, &k.owner));
                if k.owner.node().is_none_or(&mut is_reachable) {
                    break;
                }
            }
        }
        last_hit
    }

    /// Is `ip` inside a Subnet somebody advertises?
    #[must_use]
    pub(crate) fn covers(&self, ip: IpAddr) -> bool {
        if ip.is_ipv4() {
            self.ipv4.iter().any(|k| covers(&k.subnet, ip))
        } else {
            self.ipv6.iter().any(|k| covers(&k.subnet, ip))
        }
    }

    /// Iterate the subnets nodes own, in C tinc's dump/gossip order:
    /// MAC first, then v4 (descending prefix), then v6. Ownerless
    /// (broadcast) entries and stand-ins are skipped: neither is a
    /// node's subnet.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Subnet, &str)> {
        self.entries().filter_map(|(s, o)| o.node().map(|o| (s, o)))
    }

    /// What gossip and `dump subnets` show, in the same order: every
    /// node's subnets, and each stand-in once as a subnet of `myself`.
    pub(crate) fn iter_wire<'a>(
        &'a self,
        myself: &'a str,
    ) -> impl Iterator<Item = (Subnet, &'a str)> {
        // Stand-ins for one prefix and weight are neighbours in the tree.
        let mut last = None;
        self.entries().filter_map(move |(s, o)| match o {
            Owner::Broadcast => None,
            Owner::Node(name) => Some((*s, name.as_str())),
            Owner::HeldFor(_) => {
                let wire = stand_in(s)?;
                (last.replace(wire) != Some(wire)).then_some((wire, myself))
            }
        })
    }

    /// All subnets owned by `name`, collected. Wrapper over `iter()` +
    /// filter + collect shared by several callsites. The collect is
    /// intentional: callers immediately call `run_subnet_script` /
    /// `del()` while iterating, which would self-borrow on the iterator.
    #[must_use]
    pub(crate) fn owned_by(&self, name: &str) -> Vec<Subnet> {
        self.iter()
            .filter(|(_, o)| *o == name)
            .map(|(s, _)| *s)
            .collect()
    }

    /// Total entry count across all three families. For `dump
    /// subnets` and tests.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.ipv4.len() + self.ipv6.len() + self.mac.len()
    }

    /// Is the routing table empty?
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.ipv4.is_empty() && self.ipv6.is_empty() && self.mac.is_empty()
    }
}

// Tests

#[cfg(test)]
mod tests;
