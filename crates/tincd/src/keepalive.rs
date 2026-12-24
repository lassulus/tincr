//! How long the doorbell of an `OnDemand` node may stay silent
//! (`docs/design/ondemand.md`): below the NAT's idle timeout, learned
//! per network unless `DoorbellKeepalive` fixes it.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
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
/// The Android app checks no more often, as Doze allows 7 alarms an hour.
const ALARM_FLOOR: u32 = 9 * 60;
/// Networks remembered.
const MAX_NETWORKS: usize = 64;
const HEADER: &str = "tinc-doorbell 1";

/// Per network, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Learned {
    cur: u32,
    /// Longest interval that passed [`PASSES`] checks.
    good: Option<u32>,
    /// Shortest interval that lost the doorbell.
    bad: Option<u32>,
    /// `good` failed once since it last held.
    doubted: bool,
}

impl Default for Learned {
    fn default() -> Self {
        Self {
            cur: START,
            good: None,
            bad: None,
            doubted: false,
        }
    }
}

impl Learned {
    /// `cur` passed its checks. True if a longer one is tried now.
    fn grow(&mut self) -> bool {
        self.good = Some(self.cur);
        // At `MIN` they can be the same, and nothing longer would be tried.
        self.bad = self.bad.filter(|bad| *bad > self.cur);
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
        // One loss may have any cause, and `bad` is remembered for good.
        if self.good == Some(self.cur) && !mem::replace(&mut self.doubted, true) {
            return;
        }
        self.doubted = false;
        self.bad = Some(self.cur);
        self.cur = match self.good {
            Some(good) if good < self.cur => good,
            // It held before, so the limit is close.
            Some(_) => self.cur.saturating_mul(17) / 20,
            None => (self.cur.saturating_mul(7) / 10).min(SHRINK_TO),
        }
        .max(MIN);
        self.good = self.good.filter(|good| *good <= self.cur);
    }

    fn parse(line: &str) -> Option<(String, Self)> {
        let mut fields = line.splitn(4, ' ');
        let mut secs = || fields.next()?.parse::<u32>().ok();
        let (cur, good, bad) = (secs()?, secs()?, secs()?);
        let id = fields.next()?.to_owned();
        let learned = Self {
            cur,
            good: (good > 0).then_some(good),
            bad: (bad > 0).then_some(bad),
            doubted: false,
        };
        (MIN..=MAX).contains(&cur).then_some((id, learned))
    }
}

/// The interval wanted at one `DORMANT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Interval {
    pub(crate) secs: u32,
    /// `DoorbellKeepalive`: nothing to learn from a loss.
    fixed: bool,
    /// [`Keepalive::epoch`] at the time.
    epoch: u64,
}

/// What is known about one held doorbell. A new doorbell and a changed
/// interval each start a new one, so nothing seen before counts for them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Watch {
    interval: Interval,
    /// Last traffic on the doorbell: the answer or a check.
    since: Instant,
    /// Checks passed, each after a full silent interval.
    passes: u32,
}

impl Interval {
    /// We check first and notice a loss at once. The relay is the backup.
    /// A fixed interval must hold, and Android may delay our check.
    const fn we_check_first(self) -> bool {
        !self.fixed && self.secs >= ALARM_FLOOR
    }

    /// When the relay probes, sent with `DORMANT`.
    pub(crate) const fn relay_secs(self) -> u32 {
        if self.we_check_first() {
            self.secs.saturating_mul(3) / 2
        } else {
            self.secs
        }
    }

    /// Whether `quiet` was long enough to test this interval. It runs
    /// from the last `PONG`, a round trip after the check was planned.
    fn tested_by(self, quiet: Duration) -> bool {
        quiet >= Duration::from_secs(u64::from(self.secs)) * 19 / 20
    }
}

impl Watch {
    /// Apart from the relay's probe, so a healthy doorbell is used once.
    pub(crate) fn check_after(&self) -> Duration {
        let interval = Duration::from_secs(u64::from(self.interval.secs));
        if self.interval.we_check_first() {
            interval
        } else {
            interval * 3 / 2
        }
    }
}

pub(crate) struct Keepalive {
    /// `DoorbellKeepalive`: nothing is learned.
    fixed: Option<u32>,
    /// The last changed one is last.
    networks: Vec<(String, Learned)>,
    /// Its id. Empty if none was given.
    network: String,
    /// Goes up with every network change. What was asked in an earlier
    /// epoch says nothing about this network.
    epoch: u64,
    unsaved: bool,
}

impl Keepalive {
    pub(crate) fn new(fixed: Option<u32>) -> Self {
        Self {
            fixed,
            networks: Vec::new(),
            network: String::new(),
            epoch: 0,
            unsaved: false,
        }
    }

    /// Take over what [`Self::take_unsaved`] returned.
    pub(crate) fn restore(&mut self, text: &str) {
        let mut lines = text.lines();
        if lines.next() == Some(HEADER) {
            self.networks = lines
                .filter_map(Learned::parse)
                .take(MAX_NETWORKS)
                .collect();
        }
    }

    /// Everything learned, if that changed since the last call. A line per
    /// network: current, good and bad interval (0: unknown), id. Without an
    /// id, one bad network would spoil all others for good.
    pub(crate) fn take_unsaved(&mut self) -> Option<String> {
        if !mem::take(&mut self.unsaved) {
            return None;
        }
        let mut text = format!("{HEADER}\n");
        for (id, l) in self.networks.iter().filter(|(id, _)| !id.is_empty()) {
            let (good, bad) = (l.good.unwrap_or(0), l.bad.unwrap_or(0));
            let _ = writeln!(text, "{} {good} {bad} {id}", l.cur);
        }
        Some(text)
    }

    /// What to send with `DORMANT`.
    pub(crate) fn interval(&self) -> Interval {
        let learned = || {
            let known = self.networks.iter().find(|(id, _)| *id == self.network);
            known.map_or(START, |(_, l)| l.cur)
        };
        Interval {
            secs: self.fixed.unwrap_or_else(learned),
            fixed: self.fixed.is_some(),
            epoch: self.epoch,
        }
    }

    /// The relay holds the doorbell. `None` if the network changed since
    /// it was asked.
    pub(crate) fn held(&self, interval: Interval, now: Instant) -> Option<Watch> {
        (interval.epoch == self.epoch).then_some(Watch {
            interval,
            since: now,
            passes: 0,
        })
    }

    /// Change the state `watch` tests, if it tests the interval now learned.
    fn learn(&mut self, watch: &Watch, change: impl FnOnce(&mut Learned)) {
        if self.fixed.is_some() || watch.interval != self.interval() {
            return;
        }
        let at = self.networks.iter().position(|(id, _)| *id == self.network);
        let old = at.map(|at| self.networks.remove(at).1);
        let mut new = old.unwrap_or_default();
        change(&mut new);
        self.unsaved |= old != Some(new);
        if self.networks.len() >= MAX_NETWORKS {
            self.networks.remove(0);
        }
        self.networks.push((self.network.clone(), new));
    }

    /// A check got its `PONG`. True if the relay has to be asked again:
    /// another interval is wanted than the one it was sent, or the
    /// doorbell survived a network change and is watched afresh.
    pub(crate) fn passed(&mut self, watch: &mut Watch, now: Instant) -> bool {
        let quiet = now.saturating_duration_since(mem::replace(&mut watch.since, now));
        if watch.interval.tested_by(quiet) {
            watch.passes += 1;
            let enough = watch.passes >= PASSES;
            self.learn(watch, |learned| {
                learned.doubted = false;
                if enough {
                    learned.grow();
                }
            });
        }
        self.interval() != watch.interval
    }

    /// The path forgot the doorbell: reset, or no `PONG`. Blames the
    /// interval only for the first silence of that length: a check that
    /// passed shows the path keeps the connection that long.
    pub(crate) fn lost(&mut self, watch: &Watch, now: Instant) {
        let quiet = now.saturating_duration_since(watch.since);
        if watch.passes == 0 && watch.interval.tested_by(quiet) {
            self.learn(watch, Learned::shrink);
        }
    }

    /// `REQ_RETRY`: we are on another network, `id` if that is known.
    pub(crate) fn network_changed(&mut self, id: Option<&str>) {
        self.epoch += 1;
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
        k.held(k.interval(), now).unwrap()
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
    fn we_check_first_unless_alarms_are_too_slow() {
        let mut k = Keepalive::new(None);
        assert_eq!(k.interval().relay_secs(), 810);
        assert_eq!(park(&k, Instant::now()).check_after(), secs(540));
        lose(&mut k);
        assert_eq!(k.interval().relay_secs(), 240);
        assert_eq!(park(&k, Instant::now()).check_after(), secs(360));
    }

    /// On the phone the interval ran out, and `PONG` came a round trip late.
    #[test]
    fn a_round_trip_short_still_counts() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        let mut w = park(&k, now);
        for _ in 0..PASSES {
            now += w.check_after().mul_f64(0.99);
            k.passed(&mut w, now);
        }
        assert_eq!(k.interval().secs, 810);
    }

    #[test]
    fn a_proven_interval_survives_one_loss_and_a_restart() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        k.network_changed(Some("wifi:192.168.1.1"));
        let mut w = park(&k, now);
        pass(&mut k, &mut w, &mut now, 3);
        lose(&mut k);
        assert_eq!(k.interval().secs, 540);
        lose(&mut k);
        assert_eq!(k.interval().secs, 540, "one loss proves nothing");
        let mut w = park(&k, now);
        pass(&mut k, &mut w, &mut now, 1);
        lose(&mut k);
        assert_eq!(k.interval().secs, 540, "it held in between");

        let text = k.take_unsaved().unwrap();
        assert_eq!(text, "tinc-doorbell 1\n540 540 810 wifi:192.168.1.1\n");
        assert_eq!(k.take_unsaved(), None);
        let mut k = Keepalive::new(None);
        lose(&mut k);
        assert_eq!(k.take_unsaved().unwrap(), "tinc-doorbell 1\n", "no id");
        let mut k = Keepalive::new(None);
        k.restore(&text);
        k.network_changed(Some("wifi:192.168.1.1"));
        let mut w = park(&k, now);
        assert!(pass(&mut k, &mut w, &mut now, 3));
        assert_eq!(k.interval().secs, 769, "below what failed before");
        lose(&mut k);
        lose(&mut k);
        lose(&mut k);
        assert_eq!(k.interval().secs, 459, "two in a row: a little less");
    }

    #[test]
    fn grows_after_three_checks_up_to_the_ceiling() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        for want in [810, 1215, MAX] {
            let mut w = park(&k, now);
            assert!(!pass(&mut k, &mut w, &mut now, 2));
            assert!(pass(&mut k, &mut w, &mut now, 1));
            assert_eq!(k.interval().secs, want);
        }
        let mut w = park(&k, now);
        assert!(
            !pass(&mut k, &mut w, &mut now, 4),
            "nothing above the ceiling"
        );
        assert_eq!(k.interval().secs, MAX);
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
        now += secs(500);
        assert!(!k.passed(&mut w, now));
        assert!(!pass(&mut k, &mut w, &mut now, 2));
        assert!(pass(&mut k, &mut w, &mut now, 1));
    }

    #[test]
    fn first_failure_shrinks_to_four_minutes() {
        let mut k = Keepalive::new(None);
        lose(&mut k);
        assert_eq!(k.interval().secs, 240);
        // 70 % once that is the smaller step, and never below the floor.
        lose(&mut k);
        assert_eq!(k.interval().secs, 168);
        lose(&mut k);
        assert_eq!(k.interval().secs, MIN);
        lose(&mut k);
        assert_eq!(k.interval().secs, MIN);

        // Those losses had another cause: the floor holds after all.
        let mut now = Instant::now();
        let mut w = park(&k, now);
        assert!(pass(&mut k, &mut w, &mut now, 3));
        assert_eq!(k.interval().secs, 180);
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
            assert_eq!(k.interval().secs, grown);
            lose(&mut k);
            assert_eq!(
                k.interval().secs,
                bad_after,
                "back to the interval that held"
            );
        }
        let mut w = park(&k, now);
        assert!(pass(&mut k, &mut w, &mut now, 3));
        assert_eq!(k.interval().secs, 730);
        // `bad` survives any number of good rounds.
        let mut w = park(&k, now);
        assert!(!pass(&mut k, &mut w, &mut now, 9));
        assert_eq!(k.interval().secs, 730);
    }

    #[test]
    fn only_the_first_check_at_an_interval_blames_it() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        let mut w = park(&k, now);
        pass(&mut k, &mut w, &mut now, 1);
        k.lost(&w, now + w.check_after());
        assert_eq!(k.interval().secs, 540);
    }

    #[test]
    fn early_loss_and_network_change_shrink_nothing() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(None);
        let late = now + secs(810);
        k.lost(&park(&k, now), now + secs(500));
        assert_eq!(k.interval().secs, 540);

        let w = park(&k, now);
        k.network_changed(None);
        k.lost(&w, late);
        assert_eq!(k.interval().secs, 540);

        // The old doorbell survived the change: asked again, it is
        // judged again.
        let mut w = park(&k, now);
        k.network_changed(None);
        assert!(pass(&mut k, &mut w, &mut now, 1));
        let w = park(&k, now);
        k.lost(&w, now + w.check_after());
        assert_eq!(k.interval().secs, 240);
    }

    #[test]
    fn each_network_has_its_own_state() {
        let mut k = Keepalive::new(None);
        k.network_changed(Some("lte"));
        lose(&mut k);
        assert_eq!(k.interval().secs, 240);
        k.network_changed(Some("home"));
        assert_eq!(k.interval().secs, 540);
        k.network_changed(Some("lte"));
        assert_eq!(k.interval().secs, 240);
        // No id: the network changed, to one we cannot name.
        k.network_changed(None);
        assert_eq!(k.interval().secs, 240);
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
        assert!(pass(&mut k, &mut w, &mut now, 3), "ask for 540 s");
        assert_eq!(k.interval().secs, 540, "two passes on lte do not grow home");
        k.lost(&w, now + w.check_after());
        assert_eq!(k.interval().secs, 540);
        k.network_changed(Some("lte"));
        assert_eq!(k.interval().secs, 240);
    }

    #[test]
    fn fixed_interval_never_adapts() {
        let mut now = Instant::now();
        let mut k = Keepalive::new(Some(600));
        assert_eq!(k.interval().relay_secs(), 600, "the relay is never late");
        let mut w = park(&k, now);
        assert_eq!(w.check_after(), secs(900));
        assert!(!pass(&mut k, &mut w, &mut now, 5));
        k.lost(&park(&k, now), now + secs(900));
        assert_eq!(k.interval().secs, 600);
    }
}
