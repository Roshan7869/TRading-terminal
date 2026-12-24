//! Runtime performance measurements and the acceptance check built on them.
//!
//! Durations go into fixed-size histograms, so memory use does not grow with
//! the length of a run and percentiles cover the whole run, not only its last
//! seconds. A percentile is reported as the upper edge of its bucket: it can
//! overstate the true value by about 5%, and never understates it.

use serde::Serialize;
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

#[derive(Debug, Clone, Copy)]
pub struct Targets {
    pub input_to_paint_p95: Duration,
    /// Fewer inputs than this say too little about a p95 to pass or fail it.
    pub min_input_samples: u64,
    pub memory_growth_mib_per_hour: f64,
    /// Memory readings must span at least this long before growth is judged.
    pub min_memory_span: Duration,
}

impl Default for Targets {
    fn default() -> Self {
        Self {
            input_to_paint_p95: Duration::from_millis(100),
            min_input_samples: 100,
            memory_growth_mib_per_hour: 64.0,
            min_memory_span: Duration::from_secs(10 * 60),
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
    pub update_time: Option<DurationSummary>,
    pub memory_mib: Option<f64>,
    pub memory_growth_mib_per_hour: Option<f64>,
    pub input_to_paint_outcome: Outcome,
    pub memory_outcome: Outcome,
}

impl Report {
    pub fn outcome(&self) -> Outcome {
        let outcomes = [self.input_to_paint_outcome, self.memory_outcome];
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
        self.memory.push((elapsed, bytes));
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
        let memory_outcome = match growth {
            Some(growth) if growth <= self.targets.memory_growth_mib_per_hour => Outcome::Pass,
            Some(_) => Outcome::Fail,
            None => Outcome::NotMeasured,
        };

        Report {
            elapsed_secs: elapsed.as_secs(),
            input_to_paint: self.input_to_paint.summary(),
            frame_interval: self.frame_interval.summary(),
            update_time: self.update_time.summary(),
            memory_mib: self
                .memory
                .last()
                .map(|(_, bytes)| (*bytes as f64 / MIB * 10.0).round() / 10.0),
            memory_growth_mib_per_hour: growth,
            input_to_paint_outcome,
            memory_outcome,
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
}
