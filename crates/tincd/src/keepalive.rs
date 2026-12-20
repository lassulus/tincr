//! Interval at which the relay probes an `OnDemand` node's doorbell
//! (`docs/design/ondemand.md`): below the NAT's idle timeout, learned
//! per network unless `DoorbellKeepalive` fixes it.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    expect(dead_code, reason = "the sleeper that uses it comes next")
)]

use std::collections::HashMap;
use std::mem;
use std::time::{Duration, Instant};

/// First interval on a network nothing is known about, in seconds.
const START: u32 = 9 * 60;
/// Below this a doorbell costs more than staying connected would.
const MIN: u32 = 2 * 60;
/// Home routers drop idle TCP mappings from about 30 min.
const MAX: u32 = 28 * 60;
/// Cap for a shrink without a known good interval: carrier NATs
/// time out around 5 min.
const SHRINK_TO: u32 = 4 * 60;
/// Checks an interval has to pass before a longer one is tried.
const PASSES: u32 = 3;

/// Per network, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Learned {
    cur: u32,
    /// Longest interval that passed [`PASSES`] checks.
    good: Option<u32>,
    /// Shortest interval that lost the doorbell.
    bad: Option<u32>,
}

impl Default for Learned {
    fn default() -> Self {
        Self {
            cur: START,
            good: None,
            bad: None,
        }
    }
}

impl Learned {
    /// `cur` passed its checks. True if a longer one is tried now.
    fn grow(&mut self) -> bool {
        self.good = Some(self.cur);
        let mut next = (self.cur.saturating_mul(3) / 2).min(MAX);
        if let Some(bad) = self.bad {
            // Not to within 5 % of what failed before.
            next = next.min(bad.saturating_mul(19) / 20);
        }
        if next <= self.cur {
            return false;
        }
        self.cur = next;
        true
    }

    fn shrink(&mut self) {
        self.bad = Some(self.cur);
        self.cur = match self.good {
            Some(good) if good < self.cur => good,
            _ => (self.cur.saturating_mul(7) / 10).min(SHRINK_TO),
        }
        .max(MIN);
    }
}

/// What is known about one held doorbell. A new doorbell, a changed
/// interval and a new network each start a new one, so nothing seen
/// before counts for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Watch {
    network: String,
    /// Seconds we sent with `DORMANT`.
    asked: u32,
    /// Last traffic on the doorbell: the answer or a check.
    since: Instant,
    /// Checks passed, each after a full silent interval.
    passes: u32,
    /// The network changed since: what happens to this doorbell says
    /// nothing about the interval any more.
    moved: bool,
}

impl Watch {
    /// Later than the relay's probe, so a healthy doorbell is pinged once.
    pub(crate) fn check_after(&self) -> Duration {
        Duration::from_secs(u64::from(self.asked)) * 3 / 2
    }

    /// `REQ_RETRY`: the doorbell may sit on a network that is gone.
    pub(crate) const fn moved(&mut self) {
        self.moved = true;
    }
}

pub(crate) struct Keepalive {
    /// `DoorbellKeepalive`: nothing is learned.
    fixed: Option<u32>,
    networks: HashMap<String, Learned>,
    /// Empty until the front end sends one.
    network: String,
}

impl Keepalive {
    pub(crate) fn new(fixed: Option<u32>) -> Self {
        Self {
            fixed,
            networks: HashMap::new(),
            network: String::new(),
        }
    }

    fn cur(&self, network: &str) -> u32 {
        self.networks.get(network).map_or(START, |l| l.cur)
    }

    /// Seconds to send with `DORMANT`.
    pub(crate) fn secs(&self) -> u32 {
        self.fixed.unwrap_or_else(|| self.cur(&self.network))
    }

    /// The relay holds the doorbell it was asked for with `DORMANT asked`.
    pub(crate) fn held(&self, asked: u32, now: Instant) -> Watch {
        Watch {
            network: self.network.clone(),
            asked,
            since: now,
            passes: 0,
            moved: false,
        }
    }

    /// Whether `watch` tests the interval its network is learning.
    fn tests(&self, watch: &Watch) -> bool {
        self.fixed.is_none() && !watch.moved && watch.asked == self.cur(&watch.network)
    }

    /// A check got its `PONG`. True if the relay has to be asked again:
    /// another interval is wanted than the one it was sent, or the
    /// doorbell survived a network change and is watched afresh.
    pub(crate) fn passed(&mut self, watch: &mut Watch, now: Instant) -> bool {
        let quiet = now.saturating_duration_since(mem::replace(&mut watch.since, now));
        // Sooner than the relay's probe: shows nothing about the interval.
        if self.tests(watch) && quiet >= Duration::from_secs(u64::from(watch.asked)) {
            watch.passes += 1;
            if watch.passes >= PASSES {
                self.networks
                    .entry(watch.network.clone())
                    .or_default()
                    .grow();
            }
        }
        watch.moved || self.secs() != watch.asked
    }

    /// The path forgot the doorbell: reset, or no `PONG`. Blames the
    /// interval only for the first silence of that length. Before the
    /// relay's first probe nothing tested it, and a check that passed
    /// shows the path keeps the connection that long.
    pub(crate) fn lost(&mut self, watch: &Watch, now: Instant) {
        let quiet = now.saturating_duration_since(watch.since);
        if watch.passes > 0
            || !self.tests(watch)
            || quiet < Duration::from_secs(u64::from(watch.asked))
        {
            return;
        }
        self.networks
            .entry(watch.network.clone())
            .or_default()
            .shrink();
    }

    /// `REQ_RETRY`: the front end saw the network change, to `id` if it
    /// says so.
    pub(crate) fn network_changed(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            id.clone_into(&mut self.network);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u32) -> Duration {
        Duration::from_secs(u64::from(n))
    }

    /// The relay holds the doorbell at the interval `k` wants.
    fn park(k: &Keepalive, now: Instant) -> Watch {
        k.held(k.secs(), now)
    }

    /// Pass `n` checks, each one check interval after the last. True if
    /// the last one wants another interval.
    fn pass(k: &mut Keepalive, w: &mut Watch, now: &mut Instant, n: u32) -> bool {
        let mut changed = false;
        for _ in 0..n {
            *now += w.check_after();
            changed = k.passed(w, *now);
        }
        changed
    }

    /// Park and lose the doorbell at the first check.
    fn lose(k: &mut Keepalive) {
        let now = Instant::now();
        let w = park(k, now);
        k.lost(&w, now + w.check_after());
    }

    #[test]
    fn starts_at_nine_minutes_and_checks_later() {
        let k = Keepalive::new(None);
        assert_eq!(k.secs(), 540);
        assert_eq!(park(&k, Instant::now()).check_after(), secs(810));
    }

    #[test]
    fn grows_after_three_checks_up_to_the_ceiling() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        for want in [810, 1215, MAX] {
            let mut w = park(&k, now);
            assert!(!pass(&mut k, &mut w, &mut now, 2));
            assert!(pass(&mut k, &mut w, &mut now, 1));
            assert_eq!(k.secs(), want);
        }
        let mut w = park(&k, now);
        assert!(
            !pass(&mut k, &mut w, &mut now, 4),
            "nothing above the ceiling"
        );
        assert_eq!(k.secs(), MAX);
    }

    #[test]
    fn early_checks_do_not_count() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        let mut w = park(&k, now);
        // `REQ_KEEPALIVE` three times within a minute.
        for _ in 0..3 {
            now += secs(20);
            assert!(!k.passed(&mut w, now));
        }
        // Each also was traffic, so the next full interval starts there.
        now += secs(539);
        assert!(!k.passed(&mut w, now));
        assert!(!pass(&mut k, &mut w, &mut now, 2));
        assert!(pass(&mut k, &mut w, &mut now, 1));
    }

    #[test]
    fn first_failure_shrinks_to_four_minutes() {
        let mut k = Keepalive::new(None);
        lose(&mut k);
        assert_eq!(k.secs(), 240);
        // 70 % once that is the smaller step, and never below the floor.
        lose(&mut k);
        assert_eq!(k.secs(), 168);
        lose(&mut k);
        assert_eq!(k.secs(), MIN);
        lose(&mut k);
        assert_eq!(k.secs(), MIN);
    }

    #[test]
    fn failure_after_growing_returns_to_good_and_stays_below_bad() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        // 1.5 x 540 is 810. Once that failed, stop 5 % short of it, and
        // then 5 % short of that.
        for (grown, bad_after) in [(810, 540), (769, 540)] {
            let mut w = park(&k, now);
            assert!(pass(&mut k, &mut w, &mut now, 3));
            assert_eq!(k.secs(), grown);
            lose(&mut k);
            assert_eq!(k.secs(), bad_after, "back to the interval that held");
        }
        let mut w = park(&k, now);
        assert!(pass(&mut k, &mut w, &mut now, 3));
        assert_eq!(k.secs(), 730);
        // `bad` survives any number of good rounds.
        let mut w = park(&k, now);
        assert!(!pass(&mut k, &mut w, &mut now, 9));
        assert_eq!(k.secs(), 730);
    }

    #[test]
    fn only_the_first_check_at_an_interval_blames_it() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        let mut w = park(&k, now);
        pass(&mut k, &mut w, &mut now, 1);
        k.lost(&w, now + w.check_after());
        assert_eq!(k.secs(), 540);
    }

    #[test]
    fn early_loss_and_network_change_shrink_nothing() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        let late = now + secs(810);
        // Before the relay's first probe nothing tested the interval.
        k.lost(&park(&k, now), now + secs(539));
        assert_eq!(k.secs(), 540);

        let mut w = park(&k, now);
        w.moved();
        k.lost(&w, late);
        assert_eq!(k.secs(), 540);

        // The old doorbell survived the change: asked again, it is
        // judged again.
        let mut w = park(&k, now);
        w.moved();
        assert!(pass(&mut k, &mut w, &mut now, 1));
        let w = park(&k, now);
        k.lost(&w, now + w.check_after());
        assert_eq!(k.secs(), 240);
    }

    #[test]
    fn each_network_has_its_own_state() {
        let mut k = Keepalive::new(None);
        k.network_changed(Some("lte"));
        lose(&mut k);
        assert_eq!(k.secs(), 240);
        k.network_changed(Some("home"));
        assert_eq!(k.secs(), 540);
        k.network_changed(Some("lte"));
        assert_eq!(k.secs(), 240);
        // No id: the network changed, to one we cannot name.
        k.network_changed(None);
        assert_eq!(k.secs(), 240);
    }

    #[test]
    fn doorbell_kept_across_a_network_change_teaches_the_new_network_nothing() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        k.network_changed(Some("lte"));
        lose(&mut k);
        let mut w = park(&k, now);
        assert!(!pass(&mut k, &mut w, &mut now, 2));

        // The search on "home" found nothing and the old doorbell stays.
        // The relay still probes it at 240 s.
        k.network_changed(Some("home"));
        w.moved();
        assert!(pass(&mut k, &mut w, &mut now, 3), "ask for 540 s");
        assert_eq!(k.secs(), 540, "two passes on lte do not grow home");
        k.lost(&w, now + w.check_after());
        assert_eq!(k.secs(), 540);
        k.network_changed(Some("lte"));
        assert_eq!(k.secs(), 240);
    }

    #[test]
    fn fixed_interval_never_adapts() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(Some(30));
        let mut w = park(&k, now);
        assert_eq!(w.check_after(), secs(45));
        assert!(!pass(&mut k, &mut w, &mut now, 5));
        k.lost(&park(&k, now), now + secs(45));
        assert_eq!(k.secs(), 30);
    }
}
