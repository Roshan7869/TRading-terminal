//! Finds past stretches of a candle series that look like a chosen stretch and
//! reports what followed them, next to the outcome of random past stretches.

use super::{ResearchDataset, SplitMix64};
use exchange::UnixMs;

const DRAWS: usize = 2_000;
const FLAT_EPS: f64 = 1e-12;
const CANCEL_EVERY: usize = 256;
const DRAW_CANCEL_EVERY: usize = 128;
const BPS: f64 = 10_000.0;
const SIGNIFICANCE: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimilarSpec {
    pub window: usize,
    pub horizon: usize,
    pub matches: usize,
}

impl Default for SimilarSpec {
    fn default() -> Self {
        Self {
            window: 48,
            horizon: 24,
            matches: 20,
        }
    }
}

impl SimilarSpec {
    fn validate(&self) -> Result<(), SimilarError> {
        check_range("window", self.window, 16, 256)?;
        check_range("horizon", self.horizon, 1, 256)?;
        check_range("matches", self.matches, 1, 100)
    }
}

fn check_range(name: &str, value: usize, min: usize, max: usize) -> Result<(), SimilarError> {
    if (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(SimilarError::InvalidSpec(format!(
            "{name} must be between {min} and {max}, got {value}"
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Match {
    pub start: UnixMs,
    pub end: UnixMs,
    pub distance: f64,
    pub forward_bps: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimilarReport {
    pub query_start: UnixMs,
    pub query_end: UnixMs,
    pub candidates: usize,
    pub matches: Vec<Match>,
    pub mean_forward_bps: f64,
    pub median_forward_bps: f64,
    pub up_share: f64,
    pub base_mean_forward_bps: f64,
    pub base_up_share: f64,
    pub p_value: f64,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SimilarError {
    #[error("invalid similarity spec: {0}")]
    InvalidSpec(String),
    #[error("end index {end_index} is outside the dataset of {bars} bars")]
    EndOutOfRange { end_index: usize, bars: usize },
    #[error("not enough history: need {needed} bars up to the query end, have {available}")]
    NotEnoughHistory { needed: usize, available: usize },
    #[error("the query stretch is flat, so its shape cannot be compared")]
    FlatQuery,
    #[error("every past stretch is flat, so there is nothing to compare the query with")]
    NoCandidates,
    #[error("similarity search cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
struct Candidate {
    start: usize,
    distance: f64,
    forward_bps: f64,
}

pub fn find_similar(
    dataset: &ResearchDataset,
    end_index: usize,
    spec: SimilarSpec,
    seed: u64,
    mut should_cancel: impl FnMut() -> bool,
) -> Result<SimilarReport, SimilarError> {
    spec.validate()?;
    let bar_count = dataset.bars.len();
    if end_index >= bar_count {
        return Err(SimilarError::EndOutOfRange {
            end_index,
            bars: bar_count,
        });
    }
    let needed = 2 * spec.window + spec.horizon;
    let available = end_index + 1;
    if available < needed {
        return Err(SimilarError::NotEnoughHistory { needed, available });
    }

    let closes: Vec<f64> = dataset.bars[..=end_index]
        .iter()
        .map(|bar| bar.close.to_f64())
        .collect();
    let logs: Vec<f64> = closes.iter().map(|c| c.ln()).collect();
    let query_first = end_index + 1 - spec.window;
    let query = z_scores(&logs[query_first..=end_index]).ok_or(SimilarError::FlatQuery)?;

    let last_start = query_first - spec.horizon - spec.window;
    let candidates = scan_candidates(&logs, &closes, &query, spec, last_start, &mut should_cancel)?;
    if candidates.is_empty() {
        return Err(SimilarError::NoCandidates);
    }

    let chosen = greedy_matches(&candidates, spec.window, spec.matches);
    let forwards: Vec<f64> = chosen.iter().map(|c| c.forward_bps).collect();
    let all_forwards: Vec<f64> = candidates.iter().map(|c| c.forward_bps).collect();
    let mean = mean_of(&forwards);
    let base_mean = mean_of(&all_forwards);
    let null_hits = count_null_hits(
        &candidates,
        spec.window,
        chosen.len(),
        base_mean,
        (mean - base_mean).abs(),
        seed,
        &mut should_cancel,
    )?;

    let mut report = SimilarReport {
        query_start: dataset.bars[query_first].time,
        query_end: dataset.bars[end_index].time,
        candidates: candidates.len(),
        matches: chosen
            .iter()
            .map(|c| Match {
                start: dataset.bars[c.start].time,
                end: dataset.bars[c.start + spec.window - 1].time,
                distance: c.distance,
                forward_bps: c.forward_bps,
            })
            .collect(),
        mean_forward_bps: mean,
        median_forward_bps: median(&forwards),
        up_share: rise_share(&forwards),
        base_mean_forward_bps: base_mean,
        base_up_share: rise_share(&all_forwards),
        p_value: (null_hits as f64 + 1.0) / (DRAWS as f64 + 1.0),
        summary: String::new(),
    };
    report.summary = summarise(&report, &spec);
    Ok(report)
}

fn scan_candidates(
    logs: &[f64],
    closes: &[f64],
    query: &[f64],
    spec: SimilarSpec,
    last_start: usize,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Vec<Candidate>, SimilarError> {
    let mut found = Vec::new();
    for start in 0..=last_start {
        if start.is_multiple_of(CANCEL_EVERY) && should_cancel() {
            return Err(SimilarError::Cancelled);
        }
        let end = start + spec.window - 1;
        let Some(distance) = window_distance(query, &logs[start..=end]) else {
            continue;
        };
        found.push(Candidate {
            start,
            distance,
            forward_bps: forward_move(closes, end, spec.horizon),
        });
    }
    Ok(found)
}

fn forward_move(closes: &[f64], end: usize, horizon: usize) -> f64 {
    (closes[end + horizon] / closes[end] - 1.0) * BPS
}

fn greedy_matches(candidates: &[Candidate], window: usize, wanted: usize) -> Vec<Candidate> {
    let mut order = candidates.to_vec();
    order.sort_by(|a, b| {
        a.distance
            .total_cmp(&b.distance)
            .then(a.start.cmp(&b.start))
    });
    let mut chosen: Vec<Candidate> = Vec::with_capacity(wanted);
    for candidate in order {
        if chosen.len() == wanted {
            break;
        }
        if chosen
            .iter()
            .all(|m| m.start.abs_diff(candidate.start) >= window)
        {
            chosen.push(candidate);
        }
    }
    chosen
}

fn count_null_hits(
    candidates: &[Candidate],
    window: usize,
    picks: usize,
    base_mean: f64,
    gap: f64,
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<usize, SimilarError> {
    let mut rng = SplitMix64::new(seed);
    let span = candidates.last().map_or(0, |c| c.start + 1);
    let mut blocked = vec![false; span];
    let attempt_cap = 64 * candidates.len();
    let mut hits = 0;
    for draw in 0..DRAWS {
        if draw.is_multiple_of(DRAW_CANCEL_EVERY) && should_cancel() {
            return Err(SimilarError::Cancelled);
        }
        let mean = random_spread_mean(
            &mut rng,
            candidates,
            window,
            picks,
            attempt_cap,
            &mut blocked,
        );
        if (mean - base_mean).abs() >= gap {
            hits += 1;
        }
    }
    Ok(hits)
}

/// Mean outcome of up to `picks` random candidates that do not overlap each other.
fn random_spread_mean(
    rng: &mut SplitMix64,
    candidates: &[Candidate],
    window: usize,
    picks: usize,
    attempt_cap: usize,
    blocked: &mut [bool],
) -> f64 {
    let mut picked: Vec<Candidate> = Vec::with_capacity(picks);
    let mut attempts = 0;
    while picked.len() < picks && attempts < attempt_cap {
        attempts += 1;
        let candidate = candidates[rng.gen_range_usize(candidates.len())];
        if blocked[candidate.start] {
            continue;
        }
        set_span(blocked, candidate.start, window, true);
        picked.push(candidate);
    }
    for candidate in &picked {
        set_span(blocked, candidate.start, window, false);
    }
    mean_of(&picked.iter().map(|c| c.forward_bps).collect::<Vec<_>>())
}

fn set_span(blocked: &mut [bool], start: usize, window: usize, value: bool) {
    let lo = start.saturating_sub(window - 1);
    let hi = (start + window - 1).min(blocked.len() - 1);
    blocked[lo..=hi].fill(value);
}

fn window_distance(query: &[f64], xs: &[f64]) -> Option<f64> {
    let (mean, std) = mean_std(xs)?;
    let sum: f64 = query
        .iter()
        .zip(xs)
        .map(|(q, x)| (q - (x - mean) / std).powi(2))
        .sum();
    Some((sum / query.len() as f64).sqrt())
}

fn z_scores(xs: &[f64]) -> Option<Vec<f64>> {
    let (mean, std) = mean_std(xs)?;
    Some(xs.iter().map(|x| (x - mean) / std).collect())
}

fn mean_std(xs: &[f64]) -> Option<(f64, f64)> {
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let variance = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
    let std = variance.sqrt();
    (std > FLAT_EPS).then_some((mean, std))
}

fn mean_of(xs: &[f64]) -> f64 {
    xs.iter().sum::<f64>() / xs.len() as f64
}

fn median(xs: &[f64]) -> f64 {
    let mut sorted = xs.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    } else {
        sorted[mid]
    }
}

fn rise_share(xs: &[f64]) -> f64 {
    xs.iter().filter(|&&x| x > 0.0).count() as f64 / xs.len() as f64
}

fn summarise(report: &SimilarReport, spec: &SimilarSpec) -> String {
    let found = report.matches.len();
    let fit = if found < spec.matches {
        format!(" (only {found} fit without overlap)")
    } else {
        String::new()
    };
    let first = format!(
        "The {found} closest non-overlapping past {}-bar stretches{fit} were followed by a mean move of {:+.1} bps over the next {} bars (median {:+.1}), rising {:.0}% of the time, against {:+.1} bps and {:.0}% rises across all {} past windows.",
        spec.window,
        report.mean_forward_bps,
        spec.horizon,
        report.median_forward_bps,
        report.up_share * 100.0,
        report.base_mean_forward_bps,
        report.base_up_share * 100.0,
        report.candidates,
    );
    let second = if report.p_value >= SIGNIFICANCE {
        format!(
            "The difference is not significant (p = {:.4}), so the later moves were not distinguishable from random past stretches.",
            report.p_value
        )
    } else {
        format!(
            "The difference is unlikely to be chance alone (p = {:.4}), but it describes past data only and does not forecast the next move.",
            report.p_value
        )
    };
    format!("{first} {second}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::ResearchBar;
    use exchange::{InstrumentId, Ticker, TickerInfo, Timeframe, adapter::Exchange};

    const T0: u64 = 1_704_067_200_000;
    const HOUR: u64 = 3_600_000;

    fn dataset(closes: &[f64]) -> ResearchDataset {
        let instrument = InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ));
        let bars = closes
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                ResearchBar::new(
                    UnixMs::new(T0 + i as u64 * HOUR),
                    c,
                    c * 1.001,
                    c * 0.999,
                    c,
                    1.0,
                )
            })
            .collect();
        ResearchDataset::new(instrument, Timeframe::H1, bars).expect("valid dataset")
    }

    fn uniform(rng: &mut SplitMix64) -> f64 {
        (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn gaussian(rng: &mut SplitMix64) -> f64 {
        (0..12).map(|_| uniform(rng)).sum::<f64>() - 6.0
    }

    fn random_walk(seed: u64, n: usize, step: f64) -> Vec<f64> {
        let mut rng = SplitMix64::new(seed);
        let mut price: f64 = 100.0;
        (0..n)
            .map(|_| {
                price *= (step * gaussian(&mut rng)).exp();
                price
            })
            .collect()
    }

    fn index_of(time: UnixMs) -> usize {
        ((time.as_u64() - T0) / HOUR) as usize
    }

    fn spec(window: usize, horizon: usize, matches: usize) -> SimilarSpec {
        SimilarSpec {
            window,
            horizon,
            matches,
        }
    }

    fn pattern(window: usize) -> Vec<f64> {
        (0..window)
            .map(|i| (i as f64 * 0.3).sin() + 0.05 * i as f64)
            .collect()
    }

    fn plant(closes: &mut [f64], start: usize, shape: &[f64]) {
        for (j, s) in shape.iter().enumerate() {
            closes[start + j] = (4.6 + 0.05 * s).exp();
        }
    }

    #[test]
    fn planted_pattern_is_found_at_planted_places() {
        let mut closes = random_walk(7, 600, 0.004);
        let shape = pattern(32);
        plant(&mut closes, 100, &shape);
        plant(&mut closes, 300, &shape);
        plant(&mut closes, 600 - 32, &shape);
        let ds = dataset(&closes);

        let report = find_similar(&ds, 599, spec(32, 8, 2), 1, || false).expect("search");

        let mut starts: Vec<usize> = report.matches.iter().map(|m| index_of(m.start)).collect();
        starts.sort_unstable();
        assert_eq!(starts, vec![100, 300]);
        assert!(report.matches.iter().all(|m| m.distance < 1e-6));
    }

    #[test]
    fn bars_after_end_index_do_not_change_the_report() {
        let closes = random_walk(11, 500, 0.01);
        let mut changed = closes.clone();
        for c in &mut changed[301..] {
            *c *= 1.7;
        }
        let a = find_similar(&dataset(&closes), 300, spec(24, 12, 5), 3, || false).expect("a");
        let b = find_similar(&dataset(&changed), 300, spec(24, 12, 5), 3, || false).expect("b");
        assert_eq!(a, b);
    }

    #[test]
    fn no_outcome_reaches_the_query_and_matches_do_not_overlap() {
        let closes = random_walk(5, 2_000, 0.01);
        let (window, horizon, end) = (16, 6, 1_500);
        let report = find_similar(&dataset(&closes), end, spec(window, horizon, 30), 9, || {
            false
        })
        .expect("search");
        let query_first = end + 1 - window;

        let mut starts = Vec::new();
        for m in &report.matches {
            let (s, e) = (index_of(m.start), index_of(m.end));
            assert_eq!(e, s + window - 1);
            assert!(e + horizon < query_first);
            starts.push(s);
        }
        for (i, a) in starts.iter().enumerate() {
            for b in &starts[i + 1..] {
                assert!(a.abs_diff(*b) >= window, "{a} and {b} overlap");
            }
        }
        assert!(report.matches.len() > 1);
    }

    #[test]
    fn distances_and_forward_moves_match_brute_force() {
        let closes = random_walk(21, 120, 0.02);
        let (window, horizon, end) = (16, 4, 119);
        let report = find_similar(&dataset(&closes), end, spec(window, horizon, 5), 2, || {
            false
        })
        .expect("search");

        let query_first = end + 1 - window;
        let zq = brute_z(&closes[query_first..=end]);
        let last_start = query_first - horizon - window;
        let mut all = Vec::new();
        for s in 0..=last_start {
            let logs: Vec<f64> = closes[s..s + window].iter().map(|c| c.ln()).collect();
            if let Some(d) = brute_distance(&zq, &logs) {
                all.push(d);
            }
        }
        assert_eq!(report.candidates, all.len());
        let best = all.iter().copied().fold(f64::INFINITY, f64::min);
        assert!((report.matches[0].distance - best).abs() < 1e-9);

        for m in &report.matches {
            let s = index_of(m.start);
            let logs: Vec<f64> = closes[s..s + window].iter().map(|c| c.ln()).collect();
            let d = brute_distance(&zq, &logs).expect("non-flat match");
            assert!((d - m.distance).abs() < 1e-9);
            let e = s + window - 1;
            let fwd = (closes[e + horizon] / closes[e] - 1.0) * BPS;
            assert!((fwd - m.forward_bps).abs() < 1e-9);
        }
    }

    fn brute_z(xs: &[f64]) -> Vec<f64> {
        let logs: Vec<f64> = xs.iter().map(|c| c.ln()).collect();
        let n = logs.len() as f64;
        let mean = logs.iter().sum::<f64>() / n;
        let sd = (logs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
        logs.iter().map(|x| (x - mean) / sd).collect()
    }

    fn brute_distance(zq: &[f64], logs: &[f64]) -> Option<f64> {
        let n = logs.len() as f64;
        let mean = logs.iter().sum::<f64>() / n;
        let sd = (logs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
        if sd <= FLAT_EPS {
            return None;
        }
        let sum: f64 = zq
            .iter()
            .zip(logs)
            .map(|(q, x)| (q - (x - mean) / sd).powi(2))
            .sum();
        Some((sum / zq.len() as f64).sqrt())
    }

    #[test]
    fn random_walk_is_mostly_not_significant() {
        let mut quiet = 0;
        for seed in 0..40 {
            let closes = random_walk(1_000 + seed, 300, 0.01);
            let report = find_similar(&dataset(&closes), 299, SimilarSpec::default(), seed, || {
                false
            })
            .expect("search");
            if report.p_value > SIGNIFICANCE {
                quiet += 1;
                assert!(report.summary.contains("not distinguishable"));
            }
        }
        assert!(quiet >= 32, "only {quiet} of 40 random walks were quiet");
    }

    #[test]
    fn same_inputs_give_the_same_report() {
        let closes = random_walk(31, 400, 0.01);
        let ds = dataset(&closes);
        let a = find_similar(&ds, 399, SimilarSpec::default(), 77, || false).expect("a");
        let b = find_similar(&ds, 399, SimilarSpec::default(), 77, || false).expect("b");
        assert_eq!(a, b);
    }

    #[test]
    fn invalid_specs_are_rejected() {
        let ds = dataset(&random_walk(3, 200, 0.01));
        for bad in [
            spec(15, 1, 1),
            spec(257, 1, 1),
            spec(16, 0, 1),
            spec(16, 257, 1),
            spec(16, 1, 0),
            spec(16, 1, 101),
        ] {
            let err = find_similar(&ds, 199, bad, 1, || false).expect_err("invalid spec");
            assert!(matches!(err, SimilarError::InvalidSpec(_)), "{err}");
        }
    }

    #[test]
    fn short_history_says_how_many_bars_are_needed() {
        let ds = dataset(&random_walk(4, 40, 0.01));
        let err = find_similar(&ds, 34, spec(16, 4, 3), 1, || false).expect_err("short");
        assert_eq!(
            err,
            SimilarError::NotEnoughHistory {
                needed: 36,
                available: 35
            }
        );
        assert!(err.to_string().contains("need 36 bars"));
    }

    #[test]
    fn end_index_past_the_data_is_rejected() {
        let ds = dataset(&random_walk(4, 100, 0.01));
        let err = find_similar(&ds, 100, spec(16, 4, 3), 1, || false).expect_err("end");
        assert_eq!(
            err,
            SimilarError::EndOutOfRange {
                end_index: 100,
                bars: 100
            }
        );
    }

    #[test]
    fn flat_query_is_an_error() {
        let ds = dataset(&[100.0; 80]);
        let err = find_similar(&ds, 79, spec(16, 4, 3), 1, || false).expect_err("flat");
        assert_eq!(err, SimilarError::FlatQuery);
        assert!(err.to_string().contains("flat"));
    }

    #[test]
    fn flat_history_leaves_no_candidates() {
        let mut closes = vec![100.0; 100];
        closes.extend(random_walk(8, 20, 0.01));
        let ds = dataset(&closes);
        let err = find_similar(&ds, 119, spec(16, 4, 3), 1, || false).expect_err("no candidates");
        assert_eq!(err, SimilarError::NoCandidates);
    }

    #[test]
    fn cancel_before_start_and_during_draws_both_stop() {
        let ds = dataset(&random_walk(6, 1_000, 0.01));
        let err = find_similar(&ds, 999, SimilarSpec::default(), 1, || true).expect_err("cancel");
        assert_eq!(err, SimilarError::Cancelled);

        let mut calls = 0;
        let err = find_similar(&ds, 999, SimilarSpec::default(), 1, || {
            calls += 1;
            calls > 6
        })
        .expect_err("cancel in draws");
        assert_eq!(err, SimilarError::Cancelled);
        assert!(calls > 4, "draw loop never checked cancel");
    }
}
