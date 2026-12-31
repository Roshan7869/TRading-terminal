use crate::util::quantile_sketch::{DEFAULT_ALPHA, QuantileSketch};
use exchange::UnixMs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const HOUR_MS: u64 = 3_600_000;
const LOOKBACK_HOURS: u64 = 24;
const MIN_COVERED_HOURS: f64 = 2.0;
const MIN_SAMPLES: u64 = 1_000;
/// While learning, a first estimate is made from this much data and renewed
/// every `ESTIMATE_STEP_MS`, so bubbles do not wait for hours of trades.
const ESTIMATE_COVERED_HOURS: f64 = 5.0 / 60.0;
const ESTIMATE_SAMPLES: u64 = 100;
const ESTIMATE_STEP_MS: u64 = 5 * 60_000;
/// A silence longer than this counts as this much coverage, so a quiet feed
/// does not look covered.
const COVERAGE_GAP_CAP_MS: u64 = 60_000;

/// How many bubbles per hour the automatic limit aims for.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoLevel {
    Low,
    #[default]
    Medium,
    Strong,
}

impl AutoLevel {
    pub const fn per_hour(self) -> u32 {
        match self {
            Self::Low => 60,
            Self::Medium => 20,
            Self::Strong => 6,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::Strong => "strong",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThresholdMode {
    #[default]
    Fixed,
    Auto(AutoLevel),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AutoStatus {
    Learning { covered_hours: f64, samples: u64 },
    Ready,
}

fn is_ready(covered_hours: f64, samples: u64) -> bool {
    covered_hours >= MIN_COVERED_HOURS && samples >= MIN_SAMPLES
}

#[derive(Debug, Clone)]
struct HourStats {
    sketch: QuantileSketch,
    covered_ms: u64,
}

impl HourStats {
    fn new() -> Self {
        Self {
            sketch: QuantileSketch::new(DEFAULT_ALPHA),
            covered_ms: 0,
        }
    }
}

/// Per-instrument size limit from the trades of the last 24 completed hours.
/// Each hour's limit is frozen the first time it is asked for.
#[derive(Debug, Clone)]
pub struct AutoThreshold {
    floor_usd: f64,
    /// Keyed by hour start in ms.
    hours: BTreeMap<u64, HourStats>,
    last_seen: Option<UnixMs>,
    /// Keyed by hour start; `None` while learning.
    frozen: BTreeMap<u64, Option<f64>>,
    /// First estimates while learning, keyed by the start of their step.
    estimates: BTreeMap<u64, Option<f64>>,
}

fn hour_of(time: UnixMs) -> u64 {
    time.as_u64() / HOUR_MS * HOUR_MS
}

impl AutoThreshold {
    /// Every limit is at least `floor_usd`.
    pub fn new(floor_usd: f64) -> Self {
        Self {
            floor_usd,
            hours: BTreeMap::new(),
            last_seen: None,
            frozen: BTreeMap::new(),
            estimates: BTreeMap::new(),
        }
    }

    /// Adds coverage for the time since the last observation. Called with every
    /// trade, in the order the cache folds them.
    pub fn observe_time(&mut self, time: UnixMs) {
        let Some(last) = self.last_seen else {
            self.last_seen = Some(time);
            return;
        };
        let gap = time.as_u64().saturating_sub(last.as_u64());
        let counted = gap.min(COVERAGE_GAP_CAP_MS);
        let end = time.as_u64();
        let mut start = end - counted;
        while start < end {
            let hour = start / HOUR_MS * HOUR_MS;
            let stop = (hour + HOUR_MS).min(end);
            self.hours
                .entry(hour)
                .or_insert_with(HourStats::new)
                .covered_ms += stop - start;
            start = stop;
        }
        self.last_seen = Some(last.max(time));
    }

    /// Records a closed cluster's size in the hour of its start time.
    pub fn insert_sample(&mut self, time: UnixMs, usd: f64) {
        if !usd.is_finite() || usd <= 0.0 {
            return;
        }
        self.hours
            .entry(hour_of(time))
            .or_insert_with(HourStats::new)
            .sketch
            .insert(usd);
    }

    /// Coverage and sample count over the completed hours before `now`.
    pub fn status(&self, now: UnixMs) -> AutoStatus {
        let (covered_hours, samples) = self.window_totals(hour_of(now));
        if is_ready(covered_hours, samples) {
            AutoStatus::Ready
        } else {
            AutoStatus::Learning {
                covered_hours,
                samples,
            }
        }
    }

    /// The limit for the hour of `time`. While learning it is a first estimate,
    /// or `None` with too little data for one. The first call for an hour (or
    /// for an estimate's step) decides it; later calls return the same value.
    pub fn limit_at(&mut self, time: UnixMs, level: AutoLevel) -> Option<f64> {
        self.hour_limit(time, level)
            .or_else(|| self.estimate_at(time, level))
    }

    fn estimate_at(&mut self, time: UnixMs, level: AutoLevel) -> Option<f64> {
        let step = time.as_u64() / ESTIMATE_STEP_MS * ESTIMATE_STEP_MS;
        if let Some(value) = self.estimates.get(&step) {
            return *value;
        }
        let value = self.limit_from(hour_of(time) + HOUR_MS, level, |covered, samples| {
            covered >= ESTIMATE_COVERED_HOURS && samples >= ESTIMATE_SAMPLES
        });
        self.estimates.insert(step, value);
        value
    }

    fn hour_limit(&mut self, time: UnixMs, level: AutoLevel) -> Option<f64> {
        let hour = hour_of(time);
        if let Some(value) = self.frozen.get(&hour) {
            return *value;
        }
        let value = self.limit_from(hour, level, is_ready);
        let newest = self.last_seen.map_or(hour, hour_of);
        self.prune(newest);
        self.frozen.insert(hour, value);
        value
    }

    pub fn reset(&mut self) {
        self.hours.clear();
        self.frozen.clear();
        self.estimates.clear();
        self.last_seen = None;
    }

    /// Covered hours and sample count over the lookback before `hour`.
    fn window_totals(&self, hour: u64) -> (f64, u64) {
        let (covered_ms, samples) =
            self.window(hour)
                .fold((0_u64, 0_u64), |(covered, samples), (_, stats)| {
                    (covered + stats.covered_ms, samples + stats.sketch.count())
                });
        (covered_ms as f64 / HOUR_MS as f64, samples)
    }

    fn window(&self, hour: u64) -> impl Iterator<Item = (&u64, &HourStats)> {
        let first = hour.saturating_sub(LOOKBACK_HOURS * HOUR_MS);
        self.hours.range(first..hour)
    }

    /// The limit from the hours before `hour`, if `enough` says they will do.
    fn limit_from(
        &self,
        hour: u64,
        level: AutoLevel,
        enough: impl Fn(f64, u64) -> bool,
    ) -> Option<f64> {
        let (covered_hours, samples) = self.window_totals(hour);
        if !enough(covered_hours, samples) {
            return None;
        }
        let mut merged = QuantileSketch::new(DEFAULT_ALPHA);
        for (_, stats) in self.window(hour) {
            merged.merge(&stats.sketch);
        }
        // Asking for more bubbles than the window holds wants every cluster,
        // so the limit is the smallest one.
        let wanted = (f64::from(level.per_hour()) * covered_hours).round() as u64;
        let value = merged.kth_largest(wanted.clamp(1, samples))?;
        Some(value.max(self.floor_usd))
    }

    /// Drops hours no later window can reach.
    fn prune(&mut self, newest: u64) {
        let oldest_needed = newest.saturating_sub((LOOKBACK_HOURS + 1) * HOUR_MS);
        self.hours = self.hours.split_off(&oldest_needed);
        self.frozen = self.frozen.split_off(&oldest_needed);
        self.estimates = self.estimates.split_off(&oldest_needed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLOOR: f64 = 10_000.0;
    const MEDIUM: AutoLevel = AutoLevel::Medium;

    fn at(hour: u64, offset_ms: u64) -> UnixMs {
        UnixMs::new(hour * HOUR_MS + offset_ms)
    }

    /// Observes a trade every 30 s over `[from, to]`, so all of it is covered.
    fn cover(auto: &mut AutoThreshold, from: UnixMs, to: UnixMs) {
        for ms in (from.as_u64()..=to.as_u64()).step_by(30_000) {
            auto.observe_time(UnixMs::new(ms));
        }
    }

    /// Covers whole hours `0..hours` and gives each `per_hour` samples whose
    /// values come from `value(n)`, n counting from 0 across all hours.
    fn filled(hours: u64, per_hour: u64, value: impl Fn(u64) -> f64) -> AutoThreshold {
        let mut auto = AutoThreshold::new(FLOOR);
        for hour in 0..hours {
            cover(&mut auto, at(hour, 0), at(hour + 1, 0));
            for n in 0..per_hour {
                let time = at(hour, n * 1_000);
                auto.insert_sample(time, value(hour * per_hour + n));
            }
        }
        auto
    }

    #[test]
    fn learning_until_two_covered_hours_and_a_thousand_samples() {
        let mut auto = filled(2, 1_000, |n| 100_000.0 + n as f64);
        assert_eq!(auto.status(at(2, 0)), AutoStatus::Ready);
        assert!(auto.limit_at(at(2, 0), MEDIUM).is_some());

        // 1.9 covered hours with plenty of samples.
        let mut short = AutoThreshold::new(FLOOR);
        cover(&mut short, at(0, 0), at(1, 54 * 60_000));
        for n in 0..2_000 {
            short.insert_sample(at(0, n * 1_000), 100_000.0 + n as f64);
        }
        let AutoStatus::Learning {
            covered_hours,
            samples,
        } = short.status(at(2, 0))
        else {
            panic!("expected learning");
        };
        assert!((covered_hours - 1.9).abs() < 0.01);
        assert_eq!(samples, 2_000);
        // Enough for a first estimate: 1.9 hours want the 38th largest.
        let estimate = short.limit_at(at(2, 0), MEDIUM).unwrap();
        assert!((estimate - 101_962.0).abs() <= 1_020.0, "{estimate}");
    }

    #[test]
    fn a_first_estimate_needs_five_minutes_and_holds_for_its_step() {
        let mut auto = AutoThreshold::new(FLOOR);
        cover(&mut auto, at(0, 0), at(0, 4 * 60_000));
        for n in 0..200 {
            auto.insert_sample(at(0, n * 1_000), 50_000.0 + n as f64);
        }
        assert_eq!(auto.limit_at(at(0, 4 * 60_000), MEDIUM), None);

        cover(&mut auto, at(0, 4 * 60_000), at(0, 10 * 60_000));
        let first = auto.limit_at(at(0, 10 * 60_000), MEDIUM);
        assert!(first.is_some());
        for n in 0..50 {
            auto.insert_sample(at(0, 600_000 + n * 1_000), 1.0e9);
        }
        assert_eq!(auto.limit_at(at(0, 12 * 60_000), MEDIUM), first);
        assert!(auto.limit_at(at(0, 15 * 60_000), MEDIUM) > first);
    }

    #[test]
    fn a_gap_counts_at_most_a_minute() {
        let mut auto = AutoThreshold::new(FLOOR);
        auto.observe_time(at(0, 0));
        auto.observe_time(at(0, 10 * 60_000));
        let AutoStatus::Learning { covered_hours, .. } = auto.status(at(1, 0)) else {
            panic!("expected learning");
        };
        assert!((covered_hours - 1.0 / 60.0).abs() < 1e-9);
    }

    #[test]
    fn medium_takes_the_kth_largest_of_the_window() {
        // 2.0 covered hours, 2,000 samples at 100_000 + 100 n: Medium wants
        // round(20 * 2) = 40, the 40th largest, n = 1960.
        let mut auto = filled(2, 1_000, |n| 100_000.0 + 100.0 * n as f64);
        let limit = auto.limit_at(at(2, 0), MEDIUM).unwrap();
        let exact = 100_000.0 + 100.0 * 1_960.0;
        assert!((limit - exact).abs() <= exact * 0.01, "{limit}");
    }

    #[test]
    fn wanting_more_than_the_window_holds_gives_the_smallest_sample() {
        // 24 covered hours and 1,200 samples: Low wants 60 * 24 = 1,440.
        let mut auto = filled(24, 50, |n| 20_000.0 + 1_000.0 * n as f64);
        let limit = auto.limit_at(at(24, 0), AutoLevel::Low).unwrap();
        assert!((limit - 20_000.0).abs() <= 200.0, "{limit}");
    }

    #[test]
    fn tiny_trades_give_the_floor() {
        let mut auto = filled(2, 1_000, |_| 1.0);
        assert_eq!(auto.limit_at(at(2, 0), MEDIUM), Some(FLOOR));
    }

    #[test]
    fn a_frozen_hour_ignores_later_samples() {
        let mut auto = filled(2, 1_000, |n| 100_000.0 + 100.0 * n as f64);
        let first = auto.limit_at(at(2, 0), MEDIUM);
        auto.insert_sample(at(2, 60_000), 1.0e9);
        assert_eq!(auto.limit_at(at(2, 0), MEDIUM), first);

        // A late sample in the previous hour does not move hour 2.
        auto.insert_sample(at(1, 0), 1.0e9);
        assert_eq!(auto.limit_at(at(2, 0), MEDIUM), first);
    }

    #[test]
    fn same_limit_for_a_small_coin_and_a_large_one() {
        // Log-uniform sizes over three decades, 500 per hour, a fixed xorshift
        // seed. Each coin should see about 20 clusters per hour above its limit.
        let events_above = |scale: f64| {
            let mut auto = AutoThreshold::new(FLOOR);
            let mut state = 0x2545_f491_4f6c_dd1d_u64;
            let mut above = 0_u64;
            for hour in 0..44 {
                cover(&mut auto, at(hour, 0), at(hour + 1, 0));
                let limit = auto.limit_at(at(hour, 0), MEDIUM);
                for n in 0..500 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let unit = (state >> 11) as f64 / (1_u64 << 53) as f64;
                    let value = scale * (unit * 3.0 * std::f64::consts::LN_10).exp();
                    if hour >= 24 && limit.is_some_and(|limit| value > limit) {
                        above += 1;
                    }
                    auto.insert_sample(at(hour, n * 1_000), value);
                }
            }
            above as f64 / 20.0
        };
        for per_hour in [events_above(1.0e4), events_above(1.0e7)] {
            assert!((18.0..=22.0).contains(&per_hour), "{per_hour}");
        }
    }
}
