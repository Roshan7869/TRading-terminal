//! Runtime performance measurements and the acceptance check built on them.
//!
//! Durations go into fixed-size histograms, so memory use does not grow with
//! the length of a run and percentiles cover the whole run, not only its last
//! seconds. A percentile is reported as the upper edge of its bucket: it can
//! overstate the true value by about 5%, and never understates it.

use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Duration;

/// Upper edge of the first bucket.
const FIRST_EDGE_US: f64 = 50.0;
const GROWTH: f64 = 1.05;
/// 50 us * 1.05^255 is about 13 s; anything slower lands in the last bucket.
const BUCKETS: usize = 256;

#[derive(Debug, Clone)]
pub struct DurationHistogram {
    counts: [u64; BUCKETS],
    total: u64,
    max: Duration,
}

impl Default for DurationHistogram {
    fn default() -> Self {
        Self {
            counts: [0; BUCKETS],
            total: 0,
            max: Duration::ZERO,
        }
    }
}

impl DurationHistogram {
    pub fn record(&mut self, duration: Duration) {
        let us = duration.as_secs_f64() * 1e6;
        let index = if us <= FIRST_EDGE_US {
            0
        } else {
            ((us / FIRST_EDGE_US).ln() / GROWTH.ln()).ceil() as usize
        };
        self.counts[index.min(BUCKETS - 1)] += 1;
        self.total += 1;
        self.max = self.max.max(duration);
    }

    pub fn count(&self) -> u64 {
        self.total
    }

    /// Nearest-rank percentile, `q` in `0.0..=1.0`. `None` without samples.
    pub fn percentile(&self, q: f64) -> Option<Duration> {
        if self.total == 0 {
            return None;
        }
        let rank = ((q.clamp(0.0, 1.0) * self.total as f64).ceil() as u64).max(1);
        let mut seen = 0;
        for (index, count) in self.counts.iter().enumerate() {
            seen += count;
            if seen >= rank {
                if index == BUCKETS - 1 {
                    return Some(self.max);
                }
                let edge = FIRST_EDGE_US * GROWTH.powi(index as i32) / 1e6;
                return Some(Duration::from_secs_f64(edge).min(self.max));
            }
        }
        Some(self.max)
    }

    pub fn summary(&self) -> Option<DurationSummary> {
        let ms = |duration: Duration| (duration.as_secs_f64() * 1e5).round() / 1e2;
        Some(DurationSummary {
            samples: self.total,
            p50_ms: ms(self.percentile(0.50)?),
            p95_ms: ms(self.percentile(0.95)?),
            p99_ms: ms(self.percentile(0.99)?),
            max_ms: ms(self.max),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct DurationSummary {
    pub samples: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct QueueHighWater {
    pub high_water: u64,
    pub capacity: u64,
}

impl QueueHighWater {
    pub fn is_bounded_within_capacity(self) -> bool {
        self.capacity > 0 && self.high_water <= self.capacity
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Targets {
    pub input_to_paint_p95: Duration,
    /// Fewer inputs than this say too little about a p95 to pass or fail it.
    pub min_input_samples: u64,
    /// Median active frame rate floor (derived from `frame_interval` p50).
    pub min_median_active_fps: f64,
    /// Fewer frame intervals than this say too little about active FPS to judge.
    pub min_frame_samples: u64,
    pub memory_growth_mib_per_hour: f64,
    /// Absolute peak resident memory cap (2.5 GiB).
    pub max_peak_rss_mib: f64,
    /// Memory readings must span at least this long before growth is judged.
    pub min_memory_span: Duration,
    /// Maximum allowed silent dropped events (strictly zero by default).
    pub max_silent_dropped_events: u64,
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            input_to_paint_p95: Duration::from_millis(100),
            min_input_samples: 100,
            min_median_active_fps: 30.0,
            min_frame_samples: 60,
            memory_growth_mib_per_hour: 64.0,
            max_peak_rss_mib: 2560.0,
            min_memory_span: Duration::from_secs(10 * 60),
            max_silent_dropped_events: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    /// Too little data to judge. Never counts as a pass.
    NotMeasured,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub elapsed_secs: u64,
    pub input_to_paint: Option<DurationSummary>,
    pub frame_interval: Option<DurationSummary>,
    pub median_active_fps: Option<f64>,
    pub update_time: Option<DurationSummary>,
    pub memory_mib: Option<f64>,
    pub memory_peak_mib: Option<f64>,
    pub memory_growth_mib_per_hour: Option<f64>,
    /// `None` when no feed event was measured.
    pub silent_dropped_events: Option<u64>,
    pub feed_delivered_events: Option<u64>,
    /// Shown for information only; not part of any outcome.
    pub input_latency_dropped: u64,
    pub queue_high_waters: BTreeMap<String, QueueHighWater>,
    pub input_to_paint_outcome: Outcome,
    pub frame_rate_outcome: Outcome,
    pub silent_drops_outcome: Outcome,
    pub queue_high_water_outcome: Outcome,
    pub memory_outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_context: Option<RunContext>,
}

/// What the run was fed with, read from the panes when the run ends.
#[derive(Debug, Clone, Serialize)]
pub struct RunContext {
    /// "demo", "replay", "live-public", "mixed" or "unknown".
    pub feed_source: String,
    pub pane_feed_sources: Vec<String>,
    pub pane_count: usize,
    pub scanner_open: bool,
    pub feed_events_delivered: u64,
}

/// Feed source of a run from the sources of its panes. Any mix, or a pane
/// with no source ("none"), gives "mixed"; no panes give "unknown".
pub fn feed_source_of(pane_sources: &[&str]) -> &'static str {
    let Some(first) = pane_sources.first() else {
        return "unknown";
    };
    if pane_sources
        .iter()
        .any(|source| source != first || *source == "none")
    {
        return "mixed";
    }
    match *first {
        "demo" => "demo",
        "replay" => "replay",
        "live-public" => "live-public",
        _ => "unknown",
    }
}

/// Outcome of the dropped-events check. Nothing delivered means nothing was
/// measured, so it is never a pass.
pub fn silent_drops_outcome(dropped: Option<u64>, delivered: Option<u64>, max: u64) -> Outcome {
    match (dropped, delivered) {
        (Some(dropped), Some(delivered)) if delivered > 0 => {
            if dropped > max {
                Outcome::Fail
            } else {
                Outcome::Pass
            }
        }
        _ => Outcome::NotMeasured,
    }
}

impl Report {
    pub fn outcome(&self) -> Outcome {
        // A demo run has no exchange feed, so its drop check can never be
        // measured; it is left out rather than failing every demo run.
        let feed_check = match &self.run_context {
            Some(context)
                if context.feed_source == "demo"
                    && self.silent_drops_outcome == Outcome::NotMeasured =>
            {
                Outcome::Pass
            }
            _ => self.silent_drops_outcome,
        };
        let outcomes = [
            self.input_to_paint_outcome,
            self.frame_rate_outcome,
            feed_check,
            self.queue_high_water_outcome,
            self.memory_outcome,
        ];
        if outcomes.contains(&Outcome::Fail) {
            Outcome::Fail
        } else if outcomes.contains(&Outcome::NotMeasured) {
            Outcome::NotMeasured
        } else {
            Outcome::Pass
        }
    }
}

/// One reading per minute for a full day; older readings are thinned by half
/// when full, which keeps the span while bounding memory.
const MAX_MEMORY_SAMPLES: usize = 1440;

#[derive(Debug, Default)]
pub struct PerfMonitor {
    pub targets: Targets,
    input_to_paint: DurationHistogram,
    frame_interval: DurationHistogram,
    update_time: DurationHistogram,
    memory: Vec<(Duration, u64)>,
    peak_memory_bytes: u64,
    feed_delivered: u64,
    feed_dropped: u64,
    input_latency_dropped: u64,
    queue_high_waters: BTreeMap<String, QueueHighWater>,
}

impl PerfMonitor {
    pub fn record_input_to_paint(&mut self, duration: Duration) {
        self.input_to_paint.record(duration);
    }

    pub fn record_frame_interval(&mut self, duration: Duration) {
        self.frame_interval.record(duration);
    }

    pub fn record_update(&mut self, duration: Duration) {
        self.update_time.record(duration);
    }

    pub fn record_memory(&mut self, elapsed: Duration, bytes: u64) {
        if self.memory.len() == MAX_MEMORY_SAMPLES {
            let mut keep = false;
            self.memory.retain(|_| {
                keep = !keep;
                keep
            });
        }
        self.peak_memory_bytes = self.peak_memory_bytes.max(bytes);
        self.memory.push((elapsed, bytes));
    }

    /// Feed events delivered and dropped since the previous read.
    pub fn record_feed_counts(&mut self, delivered: u64, dropped: u64) {
        self.feed_delivered = self.feed_delivered.saturating_add(delivered);
        self.feed_dropped = self.feed_dropped.saturating_add(dropped);
    }

    pub fn record_input_latency_dropped(&mut self, count: u64) {
        self.input_latency_dropped = self.input_latency_dropped.saturating_add(count);
    }

    pub fn record_queue_depth(&mut self, name: impl Into<String>, depth: u64, capacity: u64) {
        let entry = self
            .queue_high_waters
            .entry(name.into())
            .or_insert(QueueHighWater {
                high_water: 0,
                capacity,
            });
        entry.high_water = entry.high_water.max(depth);
        // Never silently widen or replace a smaller/unbounded capacity limit.
        entry.capacity = entry.capacity.min(capacity);
    }

    /// Least-squares slope of the memory readings, so one noisy reading at
    /// either end does not decide the result.
    fn memory_slope_bytes_per_sec(&self) -> Option<f64> {
        let span = self.memory.last()?.0.checked_sub(self.memory.first()?.0)?;
        if self.memory.len() < 3 || span < self.targets.min_memory_span {
            return None;
        }
        let n = self.memory.len() as f64;
        let mean_x = self.memory.iter().map(|m| m.0.as_secs_f64()).sum::<f64>() / n;
        let mean_y = self.memory.iter().map(|m| m.1 as f64).sum::<f64>() / n;
        let (mut covariance, mut variance) = (0.0, 0.0);
        for (at, bytes) in &self.memory {
            let dx = at.as_secs_f64() - mean_x;
            covariance += dx * (*bytes as f64 - mean_y);
            variance += dx * dx;
        }
        (variance > 0.0).then(|| covariance / variance)
    }

    pub fn report(&self, elapsed: Duration) -> Report {
        const MIB: f64 = 1024.0 * 1024.0;
        let growth = self
            .memory_slope_bytes_per_sec()
            .map(|slope| (slope * 3600.0 / MIB * 100.0).round() / 100.0);
        let memory_peak_mib = (self.peak_memory_bytes > 0)
            .then(|| (self.peak_memory_bytes as f64 / MIB * 10.0).round() / 10.0);

        let median_active_fps = self.frame_interval.percentile(0.50).and_then(|p50| {
            let secs = p50.as_secs_f64();
            (secs > 0.0).then(|| ((1.0 / secs) * 100.0).round() / 100.0)
        });

        let input_to_paint_outcome = match self.input_to_paint.percentile(0.95) {
            Some(p95) if self.input_to_paint.count() >= self.targets.min_input_samples => {
                if p95 < self.targets.input_to_paint_p95 {
                    Outcome::Pass
                } else {
                    Outcome::Fail
                }
            }
            _ => Outcome::NotMeasured,
        };
        let frame_rate_outcome = match median_active_fps {
            Some(fps) if self.frame_interval.count() >= self.targets.min_frame_samples => {
                if fps >= self.targets.min_median_active_fps {
                    Outcome::Pass
                } else {
                    Outcome::Fail
                }
            }
            _ => Outcome::NotMeasured,
        };
        let silent_dropped_events = (self.feed_delivered > 0).then_some(self.feed_dropped);
        let silent_drops_outcome = silent_drops_outcome(
            silent_dropped_events,
            Some(self.feed_delivered),
            self.targets.max_silent_dropped_events,
        );
        let queue_high_water_outcome = if self.queue_high_waters.is_empty() {
            Outcome::NotMeasured
        } else if self
            .queue_high_waters
            .values()
            .all(|q| q.is_bounded_within_capacity())
        {
            Outcome::Pass
        } else {
            Outcome::Fail
        };
        let memory_outcome = if memory_peak_mib.is_some_and(|p| p > self.targets.max_peak_rss_mib) {
            Outcome::Fail
        } else {
            match growth {
                Some(growth) if growth <= self.targets.memory_growth_mib_per_hour => Outcome::Pass,
                Some(_) => Outcome::Fail,
                None => Outcome::NotMeasured,
            }
        };

        Report {
            elapsed_secs: elapsed.as_secs(),
            input_to_paint: self.input_to_paint.summary(),
            frame_interval: self.frame_interval.summary(),
            median_active_fps,
            update_time: self.update_time.summary(),
            memory_mib: self
                .memory
                .last()
                .map(|(_, bytes)| (*bytes as f64 / MIB * 10.0).round() / 10.0),
            memory_peak_mib,
            memory_growth_mib_per_hour: growth,
            silent_dropped_events,
            feed_delivered_events: (self.feed_delivered > 0).then_some(self.feed_delivered),
            input_latency_dropped: self.input_latency_dropped,
            queue_high_waters: self.queue_high_waters.clone(),
            input_to_paint_outcome,
            frame_rate_outcome,
            silent_drops_outcome,
            queue_high_water_outcome,
            memory_outcome,
            run_context: None,
        }
    }
}

/// Resident memory of this process. Only Linux exposes it without an extra
/// dependency; other systems report `None`, so memory stays "not measured".
pub fn resident_memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        parse_vm_rss(&std::fs::read_to_string("/proc/self/status").ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn parse_vm_rss(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn percentile_is_within_one_bucket_and_never_understates() {
        let mut histogram = DurationHistogram::default();
        for n in 1..=1000 {
            histogram.record(ms(n));
        }
        for (q, exact) in [(0.5, 500.0), (0.95, 950.0), (0.99, 990.0)] {
            let got = histogram.percentile(q).unwrap().as_secs_f64() * 1000.0;
            assert!(got >= exact && got <= exact * 1.051, "p{q}: {got}");
        }
        assert_eq!(histogram.percentile(1.0), Some(ms(1000)));
    }

    #[test]
    fn extreme_durations_do_not_overflow_the_buckets() {
        let mut histogram = DurationHistogram::default();
        histogram.record(Duration::ZERO);
        histogram.record(Duration::from_secs(3600));
        assert_eq!(histogram.count(), 2);
        assert_eq!(histogram.percentile(1.0), Some(Duration::from_secs(3600)));
    }

    #[test]
    fn an_empty_run_is_not_a_pass() {
        let report = PerfMonitor::default().report(ms(0));
        assert_eq!(report.outcome(), Outcome::NotMeasured);
    }

    #[test]
    fn input_latency_is_judged_only_with_enough_samples() {
        let mut monitor = PerfMonitor::default();
        for _ in 0..99 {
            monitor.record_input_to_paint(ms(20));
        }
        assert_eq!(
            monitor.report(ms(0)).input_to_paint_outcome,
            Outcome::NotMeasured
        );
        monitor.record_input_to_paint(ms(20));
        assert_eq!(monitor.report(ms(0)).input_to_paint_outcome, Outcome::Pass);
    }

    #[test]
    fn slow_input_fails() {
        let mut monitor = PerfMonitor::default();
        for n in 0..200 {
            monitor.record_input_to_paint(ms(if n % 10 == 0 { 300 } else { 10 }));
        }
        let report = monitor.report(ms(0));
        assert_eq!(report.input_to_paint_outcome, Outcome::Fail);
        assert_eq!(report.outcome(), Outcome::Fail);
    }

    #[test]
    fn steady_memory_passes_and_a_leak_fails() {
        for (leak_per_minute, expected) in [(0, Outcome::Pass), (2 * MIB, Outcome::Fail)] {
            let mut monitor = PerfMonitor::default();
            for minute in 0..30u64 {
                let noise = (minute % 3) * MIB;
                monitor.record_memory(
                    Duration::from_secs(minute * 60),
                    300 * MIB + minute * leak_per_minute + noise,
                );
            }
            assert_eq!(monitor.report(ms(0)).memory_outcome, expected);
        }
    }

    #[test]
    fn a_short_run_does_not_judge_memory() {
        let mut monitor = PerfMonitor::default();
        for second in 0..60 {
            monitor.record_memory(Duration::from_secs(second), 300 * MIB);
        }
        assert_eq!(monitor.report(ms(0)).memory_outcome, Outcome::NotMeasured);
    }

    #[test]
    fn memory_samples_stay_bounded_and_keep_their_span() {
        let mut monitor = PerfMonitor::default();
        for minute in 0..10_000u64 {
            monitor.record_memory(Duration::from_secs(minute * 60), 300 * MIB);
        }
        assert!(monitor.memory.len() <= MAX_MEMORY_SAMPLES);
        assert_eq!(monitor.memory[0].0, Duration::ZERO);
    }

    #[test]
    fn vm_rss_is_parsed_in_bytes() {
        assert_eq!(
            parse_vm_rss("VmPeak:\t 9 kB\nVmRSS:\t   2048 kB\n"),
            Some(2 * MIB)
        );
        assert_eq!(parse_vm_rss("VmPeak:\t 9 kB\n"), None);
    }

    fn passing_monitor() -> PerfMonitor {
        let mut monitor = PerfMonitor::default();
        monitor.record_feed_counts(1000, 0);
        for _ in 0..100 {
            monitor.record_input_to_paint(ms(20));
        }
        for _ in 0..60 {
            monitor.record_frame_interval(ms(16));
        }
        monitor.record_queue_depth("input_latency_events", 32, 4096);
        for minute in 0..30u64 {
            monitor.record_memory(Duration::from_secs(minute * 60), 300 * MIB);
        }
        monitor
    }

    #[test]
    fn complete_run_meeting_all_targets_passes() {
        let report = passing_monitor().report(Duration::from_secs(30 * 60));
        assert_eq!(report.input_to_paint_outcome, Outcome::Pass);
        assert_eq!(report.frame_rate_outcome, Outcome::Pass);
        assert_eq!(report.silent_drops_outcome, Outcome::Pass);
        assert_eq!(report.queue_high_water_outcome, Outcome::Pass);
        assert_eq!(report.memory_outcome, Outcome::Pass);
        assert_eq!(report.outcome(), Outcome::Pass);
        assert!(report.median_active_fps.unwrap() >= 30.0);
        assert_eq!(report.silent_dropped_events, Some(0));
        assert_eq!(report.memory_peak_mib, Some(300.0));
    }

    #[test]
    fn frame_rate_requires_enough_samples_and_at_least_30_median_fps() {
        let mut too_few = passing_monitor();
        too_few.frame_interval = DurationHistogram::default();
        for _ in 0..59 {
            too_few.record_frame_interval(ms(16));
        }
        let report = too_few.report(ms(0));
        assert_eq!(report.frame_rate_outcome, Outcome::NotMeasured);
        assert_eq!(report.outcome(), Outcome::NotMeasured);

        let mut slow = passing_monitor();
        slow.frame_interval = DurationHistogram::default();
        for _ in 0..60 {
            slow.record_frame_interval(ms(50));
        }
        let report = slow.report(ms(0));
        assert_eq!(report.frame_rate_outcome, Outcome::Fail);
        assert_eq!(report.outcome(), Outcome::Fail);
        assert!(report.median_active_fps.unwrap() < 30.0);
    }

    #[test]
    fn zero_duration_frame_interval_is_not_treated_as_infinite_fps() {
        let mut monitor = passing_monitor();
        monitor.frame_interval = DurationHistogram::default();
        for _ in 0..60 {
            monitor.record_frame_interval(Duration::ZERO);
        }
        let report = monitor.report(ms(0));
        assert_eq!(report.median_active_fps, None);
        assert_eq!(report.frame_rate_outcome, Outcome::NotMeasured);
    }

    #[test]
    fn silent_dropped_events_fail_outcome() {
        let mut monitor = PerfMonitor::default();
        monitor.record_feed_counts(10, 1);
        let report = monitor.report(ms(0));
        assert_eq!(report.silent_dropped_events, Some(1));
        assert_eq!(report.silent_drops_outcome, Outcome::Fail);
        assert_eq!(report.outcome(), Outcome::Fail);
    }

    #[test]
    fn zero_delivered_is_not_measured() {
        assert_eq!(
            silent_drops_outcome(Some(0), Some(0), 0),
            Outcome::NotMeasured
        );
    }

    #[test]
    fn no_feed_read_is_not_measured() {
        let report = PerfMonitor::default().report(ms(0));
        assert_eq!(report.silent_dropped_events, None);
        assert_eq!(report.feed_delivered_events, None);
        assert_eq!(report.silent_drops_outcome, Outcome::NotMeasured);
    }

    #[test]
    fn input_latency_overflow_is_separate() {
        let mut monitor = passing_monitor();
        monitor.record_input_latency_dropped(5);
        monitor.record_feed_counts(10, 0);
        let report = monitor.report(ms(0));
        assert_eq!(report.silent_dropped_events, Some(0));
        assert_eq!(report.input_latency_dropped, 5);
        assert_eq!(report.silent_drops_outcome, Outcome::Pass);
        assert_eq!(report.outcome(), Outcome::Pass);
    }

    #[test]
    fn edge_cases_of_the_drop_rule() {
        assert_eq!(silent_drops_outcome(Some(0), Some(1), 0), Outcome::Pass);
        assert_eq!(silent_drops_outcome(Some(1), Some(1), 0), Outcome::Fail);
        assert_eq!(silent_drops_outcome(Some(1), Some(1), 1), Outcome::Pass);
        assert_eq!(silent_drops_outcome(None, Some(5), 0), Outcome::NotMeasured);
        assert_eq!(silent_drops_outcome(Some(0), None, 0), Outcome::NotMeasured);
    }

    #[test]
    fn demo_run_with_no_feed_events_and_other_checks_passing_is_pass() {
        let mut monitor = passing_monitor();
        monitor.feed_delivered = 0;
        monitor.feed_dropped = 0;
        let mut report = monitor.report(ms(0));
        assert_eq!(report.silent_drops_outcome, Outcome::NotMeasured);
        report.run_context = Some(demo_context());
        assert_eq!(report.outcome(), Outcome::Pass);
    }

    #[test]
    fn missing_context_keeps_unmeasured_drops_as_not_measured() {
        let mut monitor = passing_monitor();
        monitor.feed_delivered = 0;
        monitor.feed_dropped = 0;
        let report = monitor.report(ms(0));
        assert_eq!(report.outcome(), Outcome::NotMeasured);
    }

    #[test]
    fn demo_context_does_not_hide_a_drop_failure() {
        let mut monitor = PerfMonitor::default();
        monitor.record_feed_counts(10, 1);
        let mut report = monitor.report(ms(0));
        report.run_context = Some(demo_context());
        assert_eq!(report.outcome(), Outcome::Fail);
    }

    #[test]
    fn feed_source_of_mixed_and_unknown_sources() {
        assert_eq!(feed_source_of(&["demo", "demo"]), "demo");
        assert_eq!(feed_source_of(&["demo", "replay"]), "mixed");
        assert_eq!(feed_source_of(&["demo", "none"]), "mixed");
        assert_eq!(feed_source_of(&["none"]), "mixed");
        assert_eq!(feed_source_of(&[]), "unknown");
    }

    #[test]
    fn report_without_context_has_no_run_context_key() {
        let report = passing_monitor().report(ms(0));
        let json = serde_json::to_value(&report).expect("json");
        assert!(json.get("run_context").is_none());
        assert_eq!(json["silent_dropped_events"], 0);
        let mut with_context = report.clone();
        with_context.run_context = Some(demo_context());
        let json = serde_json::to_value(&with_context).expect("json");
        assert_eq!(json["run_context"]["feed_source"], "demo");
    }

    fn demo_context() -> RunContext {
        RunContext {
            feed_source: feed_source_of(&["demo"]).to_string(),
            pane_feed_sources: vec!["demo".to_string()],
            pane_count: 1,
            scanner_open: false,
            feed_events_delivered: 0,
        }
    }

    #[test]
    fn queue_high_water_must_be_measured_bounded_and_within_capacity() {
        let mut missing = passing_monitor();
        missing.queue_high_waters.clear();
        assert_eq!(
            missing.report(ms(0)).queue_high_water_outcome,
            Outcome::NotMeasured
        );
        assert_eq!(missing.report(ms(0)).outcome(), Outcome::NotMeasured);

        let mut unbounded = passing_monitor();
        unbounded.record_queue_depth("unbounded_q", 1, 0);
        assert_eq!(
            unbounded.report(ms(0)).queue_high_water_outcome,
            Outcome::Fail
        );
        assert_eq!(unbounded.report(ms(0)).outcome(), Outcome::Fail);

        let mut overflowed = passing_monitor();
        overflowed.record_queue_depth("burst_q", 17, 16);
        // A later call with a larger capacity must not hide the earlier breach.
        overflowed.record_queue_depth("burst_q", 1, 64);
        let report = overflowed.report(ms(0));
        assert_eq!(report.queue_high_water_outcome, Outcome::Fail);
        assert_eq!(report.outcome(), Outcome::Fail);
        assert_eq!(
            report.queue_high_waters.get("burst_q"),
            Some(&QueueHighWater {
                high_water: 17,
                capacity: 16,
            })
        );
    }

    #[test]
    fn peak_rss_cap_fails_even_with_flat_slope_and_after_thinning() {
        let mut short_spike = PerfMonitor::default();
        short_spike.record_memory(Duration::from_secs(10), 2600 * MIB);
        let report = short_spike.report(Duration::from_secs(10));
        assert_eq!(report.memory_peak_mib, Some(2600.0));
        assert_eq!(report.memory_outcome, Outcome::Fail);
        assert_eq!(report.outcome(), Outcome::Fail);

        let mut thinned = passing_monitor();
        thinned.record_memory(Duration::from_secs(30 * 60), 2600 * MIB);
        for minute in 31..2000u64 {
            thinned.record_memory(Duration::from_secs(minute * 60), 300 * MIB);
        }
        let report = thinned.report(Duration::from_secs(2000 * 60));
        assert_eq!(report.memory_peak_mib, Some(2600.0));
        assert_eq!(report.memory_outcome, Outcome::Fail);
        assert_eq!(report.outcome(), Outcome::Fail);
    }
}
