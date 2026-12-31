//! Statistics for judging whether a backtest result is more than luck.
//!
//! Everything here is a pure function over slices. Randomised procedures take an
//! explicit seed and are deterministic; long loops poll `should_cancel`.
//! Undefined results are `None` or a [`StatsError`], never NaN. Sharpe ratios
//! are per period (not annualised) throughout.

use super::SplitMix64;
use serde::{Deserialize, Serialize};
use std::f64::consts::{E, PI};

const EULER_MASCHERONI: f64 = 0.577_215_664_901_532_9;
/// Relative spread below which a series is treated as constant.
const FLAT_TOLERANCE: f64 = 1e-12;
const CANCEL_STRIDE: usize = 64;

/// Why a statistic could not be computed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StatsError {
    #[error("too few samples: need {needed}, got {got}")]
    TooFewSamples { needed: usize, got: usize },
    #[error("statistic is undefined for zero variance")]
    ZeroVariance,
    #[error("input contains a non-finite value")]
    NonFinite,
    #[error("invalid parameter: {0}")]
    InvalidParameter(&'static str),
    #[error("cancelled")]
    Cancelled,
}

fn check_input(x: &[f64], needed: usize) -> Result<(), StatsError> {
    if x.len() < needed {
        return Err(StatsError::TooFewSamples {
            needed,
            got: x.len(),
        });
    }
    if x.iter().any(|v| !v.is_finite()) {
        return Err(StatsError::NonFinite);
    }
    Ok(())
}

fn average(x: &[f64]) -> f64 {
    x.iter().sum::<f64>() / x.len() as f64
}

/// Whether a sum of squared deviations is indistinguishable from rounding noise.
fn is_flat(sum_sq_dev: f64, mean: f64, n: usize) -> bool {
    let scale = mean * mean * n as f64;
    sum_sq_dev <= FLAT_TOLERANCE * FLAT_TOLERANCE * scale || sum_sq_dev <= f64::MIN_POSITIVE
}

/// Sample moments of a series.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Moments {
    pub n: usize,
    pub mean: f64,
    /// Sample standard deviation (n - 1 denominator).
    pub std: f64,
    /// `m3 / m2^1.5` with population central moments.
    pub skew: f64,
    /// `m4 / m2^2`, non-excess (a normal series gives 3).
    pub kurtosis: f64,
}

/// Mean, sample standard deviation, skewness and kurtosis (central-moment
/// definitions as in Bailey and López de Prado 2012).
pub fn moments(x: &[f64]) -> Option<Moments> {
    check_input(x, 2).ok()?;
    let n = x.len() as f64;
    let mean = average(x);
    let (mut s2, mut s3, mut s4) = (0.0, 0.0, 0.0);
    for &v in x {
        let d = v - mean;
        s2 += d * d;
        s3 += d * d * d;
        s4 += d * d * d * d;
    }
    if is_flat(s2, mean, x.len()) {
        return None;
    }
    let m2 = s2 / n;
    let result = Moments {
        n: x.len(),
        mean,
        std: (s2 / (n - 1.0)).sqrt(),
        skew: (s3 / n) / m2.powf(1.5),
        kurtosis: (s4 / n) / (m2 * m2),
    };
    (result.skew.is_finite() && result.kurtosis.is_finite()).then_some(result)
}

/// Sharpe ratio `mean / sample std` (Sharpe 1994), per period.
pub fn sharpe_ratio(x: &[f64]) -> Option<f64> {
    moments(x).map(|m| m.mean / m.std)
}

/// Sample variance (n - 1) of the Sharpe ratios of the tried settings, per period.
/// Settings whose Sharpe is undefined (no data, or flat) are not counted.
pub fn trial_sharpe_variance(columns: &[Vec<f64>]) -> Option<f64> {
    let srs: Vec<f64> = columns.iter().filter_map(|c| sharpe_ratio(c)).collect();
    match srs.len() {
        0 => None,
        1 => Some(0.0),
        n => {
            let mean = srs.iter().sum::<f64>() / n as f64;
            let var = srs.iter().map(|s| (s - mean).powi(2)).sum::<f64>() / (n - 1) as f64;
            var.is_finite().then_some(var)
        }
    }
}

/// Standard normal CDF, West (2005) "Better approximations to cumulative normal
/// functions" (double precision form of Hart's algorithm).
pub fn normal_cdf(x: f64) -> f64 {
    let a = x.abs();
    let tail = if a > 37.0 {
        0.0
    } else {
        let e = (-a * a / 2.0).exp();
        if a < 7.071_067_811_865_47 {
            let mut num = 3.526_249_659_989_11e-2 * a + 0.700_383_064_443_688;
            num = num * a + 6.373_962_203_531_65;
            num = num * a + 33.912_866_078_383;
            num = num * a + 112.079_291_497_871;
            num = num * a + 221.213_596_169_931;
            num = num * a + 220.206_867_912_376;
            let mut den = 8.838_834_764_831_84e-2 * a + 1.755_667_163_182_64;
            den = den * a + 16.064_177_579_207;
            den = den * a + 86.780_732_202_946_1;
            den = den * a + 296.564_248_779_674;
            den = den * a + 637.333_633_378_831;
            den = den * a + 793.826_512_519_948;
            den = den * a + 440.413_735_824_752;
            e * num / den
        } else {
            let mut b = a + 0.65;
            b = a + 4.0 / b;
            b = a + 3.0 / b;
            b = a + 2.0 / b;
            b = a + 1.0 / b;
            e / b / 2.506_628_274_631
        }
    };
    if x > 0.0 { 1.0 - tail } else { tail }
}

/// Inverse standard normal CDF: Acklam's rational approximation followed by one
/// Halley refinement step. `None` outside `(0, 1)`.
pub fn normal_inv_cdf(p: f64) -> Option<f64> {
    if !(p > 0.0 && p < 1.0) {
        return None;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    let tail = |q: f64| {
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    let x = if p < 0.02425 {
        tail((-2.0 * p.ln()).sqrt())
    } else if p > 1.0 - 0.02425 {
        -tail((-2.0 * (1.0 - p).ln()).sqrt())
    } else {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    };
    let e = normal_cdf(x) - p;
    let u = e * (2.0 * PI).sqrt() * (x * x / 2.0).exp();
    let refined = x - u / (1.0 + x * u / 2.0);
    Some(if refined.is_finite() { refined } else { x })
}

fn uniform(rng: &mut SplitMix64) -> f64 {
    (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64
}

/// Resampling scheme for [`bootstrap_mean_ci`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum BootstrapKind {
    Iid,
    /// Politis and Romano (1994) with geometric block lengths of this mean.
    Stationary {
        mean_block: f64,
    },
}

/// Default mean block length for the stationary bootstrap, `n^(1/3)`.
pub fn default_mean_block(n: usize) -> f64 {
    (n as f64).cbrt().max(1.0)
}

/// Fills `out` with stationary-bootstrap indices (Politis and Romano 1994):
/// with probability `q` start a new block at a uniform index, otherwise take
/// the next index, wrapping circularly. `q = 1` is the iid bootstrap.
fn resample_indices(rng: &mut SplitMix64, out: &mut [usize], q: f64) {
    let n = out.len();
    let mut current = rng.gen_range_usize(n);
    for (i, slot) in out.iter_mut().enumerate() {
        if i > 0 {
            current = if q >= 1.0 || uniform(rng) < q {
                rng.gen_range_usize(n)
            } else {
                (current + 1) % n
            };
        }
        *slot = current;
    }
}

fn block_probability(mean_block: f64) -> Result<f64, StatsError> {
    if !mean_block.is_finite() || mean_block < 1.0 {
        return Err(StatsError::InvalidParameter("mean_block must be >= 1"));
    }
    Ok(1.0 / mean_block)
}

/// Quantile of sorted data with linear interpolation (Hyndman and Fan type 7).
pub(super) fn quantile(sorted: &[f64], p: f64) -> f64 {
    let h = (sorted.len() - 1) as f64 * p.clamp(0.0, 1.0);
    let lo = h.floor() as usize;
    let hi = (lo + 1).min(sorted.len() - 1);
    sorted[lo] + (h - lo as f64) * (sorted[hi] - sorted[lo])
}

/// Bootstrap confidence interval for a mean.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ConfidenceInterval {
    pub mean: f64,
    pub lower: f64,
    pub upper: f64,
    pub level: f64,
    pub resamples: usize,
}

/// Percentile bootstrap CI of the mean (Efron 1979), iid or stationary block.
pub fn bootstrap_mean_ci(
    x: &[f64],
    kind: BootstrapKind,
    resamples: usize,
    level: f64,
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<ConfidenceInterval, StatsError> {
    check_input(x, 2)?;
    if resamples == 0 {
        return Err(StatsError::InvalidParameter("resamples must be >= 1"));
    }
    if !(level > 0.0 && level < 1.0) {
        return Err(StatsError::InvalidParameter("level must be in (0, 1)"));
    }
    let q = match kind {
        BootstrapKind::Iid => 1.0,
        BootstrapKind::Stationary { mean_block } => block_probability(mean_block)?,
    };
    let mut rng = SplitMix64::new(seed);
    let mut indices = vec![0usize; x.len()];
    let mut means = Vec::with_capacity(resamples);
    for b in 0..resamples {
        if b % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(StatsError::Cancelled);
        }
        resample_indices(&mut rng, &mut indices, q);
        means.push(indices.iter().map(|&i| x[i]).sum::<f64>() / x.len() as f64);
    }
    means.sort_by(f64::total_cmp);
    let tail = (1.0 - level) / 2.0;
    Ok(ConfidenceInterval {
        mean: average(x),
        lower: quantile(&means, tail),
        upper: quantile(&means, 1.0 - tail),
        level,
        resamples,
    })
}

/// 5th, 50th and 95th percentiles.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Percentiles {
    pub p5: f64,
    pub p50: f64,
    pub p95: f64,
}

fn percentiles(values: &mut [f64]) -> Percentiles {
    values.sort_by(f64::total_cmp);
    Percentiles {
        p5: quantile(values, 0.05),
        p50: quantile(values, 0.50),
        p95: quantile(values, 0.95),
    }
}

/// Distribution of outcomes when a trade list is resampled or reordered.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MonteCarloSummary {
    pub resamples: usize,
    pub trades: usize,
    /// Trades drawn with replacement.
    pub final_pnl: Percentiles,
    pub max_drawdown: Percentiles,
    /// Same trades in random order; final PnL does not change under this.
    pub shuffle_max_drawdown: Percentiles,
    /// Share of with-replacement paths ending below zero.
    pub prob_loss: f64,
    pub drawdown_limit: f64,
    pub prob_drawdown_over_limit: f64,
    pub shuffle_prob_drawdown_over_limit: f64,
}

/// Largest peak-to-trough fall of cumulative PnL, the peak starting at zero.
pub fn max_drawdown(pnl: &[f64]) -> f64 {
    let (mut equity, mut peak, mut worst) = (0.0_f64, 0.0_f64, 0.0_f64);
    for &p in pnl {
        equity += p;
        peak = peak.max(equity);
        worst = worst.max(peak - equity);
    }
    worst
}

/// Monte Carlo over a trade list: resampling with replacement and order
/// shuffling (Fisher-Yates).
pub fn monte_carlo_trades(
    pnl: &[f64],
    resamples: usize,
    drawdown_limit: f64,
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<MonteCarloSummary, StatsError> {
    check_input(pnl, 1)?;
    if resamples == 0 {
        return Err(StatsError::InvalidParameter("resamples must be >= 1"));
    }
    if !drawdown_limit.is_finite() || drawdown_limit < 0.0 {
        return Err(StatsError::InvalidParameter(
            "drawdown_limit must be finite and non-negative",
        ));
    }
    let n = pnl.len();
    let mut rng = SplitMix64::new(seed);
    let mut drawn = vec![0.0; n];
    let mut shuffled = pnl.to_vec();
    let mut finals = Vec::with_capacity(resamples);
    let mut drawdowns = Vec::with_capacity(resamples);
    let mut shuffle_drawdowns = Vec::with_capacity(resamples);
    for b in 0..resamples {
        if b % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(StatsError::Cancelled);
        }
        for slot in &mut drawn {
            *slot = pnl[rng.gen_range_usize(n)];
        }
        finals.push(drawn.iter().sum::<f64>());
        drawdowns.push(max_drawdown(&drawn));
        for i in (1..n).rev() {
            shuffled.swap(i, rng.gen_range_usize(i + 1));
        }
        shuffle_drawdowns.push(max_drawdown(&shuffled));
    }
    let share = |count: usize| count as f64 / resamples as f64;
    let over = |v: &[f64]| share(v.iter().filter(|&&d| d > drawdown_limit).count());
    let prob_loss = share(finals.iter().filter(|&&f| f < 0.0).count());
    let prob_drawdown_over_limit = over(&drawdowns);
    let shuffle_prob_drawdown_over_limit = over(&shuffle_drawdowns);
    Ok(MonteCarloSummary {
        resamples,
        trades: n,
        final_pnl: percentiles(&mut finals),
        max_drawdown: percentiles(&mut drawdowns),
        shuffle_max_drawdown: percentiles(&mut shuffle_drawdowns),
        prob_loss,
        drawdown_limit,
        prob_drawdown_over_limit,
        shuffle_prob_drawdown_over_limit,
    })
}

/// `1 - skew*sr + (kurtosis - 1)/4 * sr^2`: T times the variance of the Sharpe
/// estimator (Mertens 2002, as used by Bailey and López de Prado 2012).
fn sharpe_variance_term(sr: f64, skew: f64, kurtosis: f64) -> Option<f64> {
    let term = 1.0 - skew * sr + (kurtosis - 1.0) / 4.0 * sr * sr;
    (term.is_finite() && term > 0.0).then_some(term)
}

/// Probabilistic Sharpe Ratio, Bailey and López de Prado (2012):
/// `Φ((SR - SR*) sqrt(n-1) / sqrt(1 - γ3 SR + (γ4-1)/4 SR²))`.
pub fn probabilistic_sharpe_ratio(
    sr: f64,
    benchmark_sr: f64,
    n: usize,
    skew: f64,
    kurtosis: f64,
) -> Option<f64> {
    if n < 2 || !sr.is_finite() || !benchmark_sr.is_finite() {
        return None;
    }
    let term = sharpe_variance_term(sr, skew, kurtosis)?;
    Some(normal_cdf(
        (sr - benchmark_sr) * ((n - 1) as f64).sqrt() / term.sqrt(),
    ))
}

/// Expected maximum Sharpe ratio of `n_trials` skill-less trials, Bailey and
/// López de Prado (2014):
/// `sqrt(V) ((1-γ) Φ⁻¹(1 - 1/N) + γ Φ⁻¹(1 - 1/(N e)))`. One trial gives 0.
pub fn expected_max_sharpe(n_trials: usize, var_trials: f64) -> Option<f64> {
    if n_trials == 0 || !var_trials.is_finite() || var_trials < 0.0 {
        return None;
    }
    if n_trials == 1 {
        return Some(0.0);
    }
    let n = n_trials as f64;
    let a = normal_inv_cdf(1.0 - 1.0 / n)?;
    let b = normal_inv_cdf(1.0 - 1.0 / (n * E))?;
    Some(var_trials.sqrt() * ((1.0 - EULER_MASCHERONI) * a + EULER_MASCHERONI * b))
}

/// Deflated Sharpe Ratio, Bailey and López de Prado (2014): the PSR with the
/// benchmark set to [`expected_max_sharpe`].
pub fn deflated_sharpe_ratio(
    sr: f64,
    n: usize,
    skew: f64,
    kurtosis: f64,
    n_trials: usize,
    var_trials: f64,
) -> Option<f64> {
    let benchmark = expected_max_sharpe(n_trials, var_trials)?;
    probabilistic_sharpe_ratio(sr, benchmark, n, skew, kurtosis)
}

/// Minimum Track Record Length in periods, Bailey and López de Prado (2012):
/// `1 + (1 - γ3 SR + (γ4-1)/4 SR²) (Φ⁻¹(α) / (SR - SR*))²`.
/// `None` when the Sharpe ratio does not exceed the benchmark.
pub fn min_track_record_length(
    sr: f64,
    benchmark_sr: f64,
    skew: f64,
    kurtosis: f64,
    confidence: f64,
) -> Option<f64> {
    if !(sr.is_finite() && benchmark_sr.is_finite() && sr > benchmark_sr) {
        return None;
    }
    let term = sharpe_variance_term(sr, skew, kurtosis)?;
    let z = normal_inv_cdf(confidence)?;
    let length = 1.0 + term * (z / (sr - benchmark_sr)).powi(2);
    length.is_finite().then_some(length)
}

/// Result of combinatorially symmetric cross-validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PboResult {
    /// Probability of backtest overfitting: share of logits `<= 0`.
    pub pbo: f64,
    pub combinations: usize,
    pub blocks: usize,
    /// Rows used, after trimming to a multiple of `blocks`.
    pub observations: usize,
    pub logits: Vec<f64>,
}

#[derive(Clone, Copy, Default)]
struct BlockSum {
    sum: f64,
    sum_sq: f64,
    min: f64,
    max: f64,
}

/// Probability of Backtest Overfitting by CSCV, Bailey, Borwein, López de Prado
/// and Zhu (2015), Algorithm 2.3, with Sharpe ratio as the performance measure.
///
/// `columns` holds one return series per strategy. The first `T % blocks` rows
/// are dropped. A strategy that is constant within a split scores 0 there.
/// Ties out of sample take midranks; strategies tied for best in sample have
/// their relative ranks averaged. A logit of exactly 0 (the median) counts as
/// overfit, as in the paper's integral over `(-inf, 0]`.
pub fn pbo_cscv(
    columns: &[Vec<f64>],
    blocks: usize,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<PboResult, StatsError> {
    let n = columns.len();
    if n < 2 {
        return Err(StatsError::TooFewSamples { needed: 2, got: n });
    }
    if !(2..=16).contains(&blocks) || !blocks.is_multiple_of(2) {
        return Err(StatsError::InvalidParameter(
            "blocks must be even and in 2..=16",
        ));
    }
    let t = columns[0].len();
    if columns.iter().any(|c| c.len() != t) {
        return Err(StatsError::InvalidParameter("columns differ in length"));
    }
    for column in columns {
        check_input(column, 2 * blocks)?;
    }
    if columns
        .iter()
        .all(|c| c.iter().all(|&v| (v - c[0]).abs() <= f64::EPSILON))
    {
        return Err(StatsError::ZeroVariance);
    }

    let skip = t % blocks;
    let block_len = (t - skip) / blocks;
    let sums: Vec<Vec<BlockSum>> = columns
        .iter()
        .map(|column| {
            column[skip..]
                .chunks_exact(block_len)
                .map(|chunk| BlockSum {
                    sum: chunk.iter().sum(),
                    sum_sq: chunk.iter().map(|v| v * v).sum(),
                    min: chunk.iter().copied().fold(f64::INFINITY, f64::min),
                    max: chunk.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                })
                .collect()
        })
        .collect();

    let rows = (blocks / 2 * block_len) as f64;
    let score = |column: &[BlockSum], mask: u32| {
        let (mut sum, mut sum_sq) = (0.0, 0.0);
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for (i, block) in column.iter().enumerate() {
            if mask & (1 << i) != 0 {
                sum += block.sum;
                sum_sq += block.sum_sq;
                lo = lo.min(block.min);
                hi = hi.max(block.max);
            }
        }
        let mean = sum / rows;
        let var = (sum_sq - sum * mean) / (rows - 1.0);
        if hi <= lo || var <= 0.0 {
            0.0
        } else {
            mean / var.sqrt()
        }
    };

    let full = (1u32 << blocks) - 1;
    let half = (blocks / 2) as u32;
    let mut logits = Vec::new();
    let mut in_sample = vec![0.0; n];
    let mut out_sample = vec![0.0; n];
    for mask in 1..full {
        if mask.count_ones() != half {
            continue;
        }
        if logits.len() % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(StatsError::Cancelled);
        }
        for (k, column) in sums.iter().enumerate() {
            in_sample[k] = score(column, mask);
            out_sample[k] = score(column, full ^ mask);
        }
        let best = in_sample.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let ranks = midranks(&out_sample);
        let (mut rank_sum, mut ties) = (0.0, 0usize);
        for (k, &value) in in_sample.iter().enumerate() {
            if value == best {
                rank_sum += ranks[k];
                ties += 1;
            }
        }
        let omega = rank_sum / ties as f64 / (n as f64 + 1.0);
        logits.push((omega / (1.0 - omega)).ln());
    }
    let overfit = logits.iter().filter(|&&l| l <= 1e-12).count();
    Ok(PboResult {
        pbo: overfit as f64 / logits.len() as f64,
        combinations: logits.len(),
        blocks,
        observations: t - skip,
        logits,
    })
}

/// Reality Check and SPA p-values for the best of several strategies.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpaResult {
    /// Hansen's studentised statistic.
    pub statistic: f64,
    pub p_lower: f64,
    pub p_consistent: f64,
    pub p_upper: f64,
    /// White's (2000) Reality Check p-value (not studentised).
    pub reality_check_p: f64,
    /// Strategy with the largest studentised mean excess return.
    pub best_index: usize,
    pub resamples: usize,
}

/// Long-run variance of `sqrt(n) * mean` with the stationary-bootstrap kernel
/// of Hansen (2005): `κ(n,i) = (n-i)/n (1-q)^i + i/n (1-q)^(n-i)`.
fn long_run_variance(x: &[f64], q: f64) -> f64 {
    let n = x.len();
    let mean = average(x);
    let autocovariance = |lag: usize| {
        x[lag..]
            .iter()
            .zip(x)
            .map(|(a, b)| (a - mean) * (b - mean))
            .sum::<f64>()
            / n as f64
    };
    let decay = 1.0 - q;
    let mut total = autocovariance(0);
    for lag in 1..n {
        let near = decay.powf(lag as f64);
        let far = decay.powf((n - lag) as f64);
        let weight = (n - lag) as f64 / n as f64 * near + lag as f64 / n as f64 * far;
        // Both ends of the lag range carry weight; the middle is negligible.
        if weight > 1e-12 {
            total += 2.0 * weight * autocovariance(lag);
        }
    }
    total
}

/// White's Reality Check (2000) and Hansen's Superior Predictive Ability test
/// (2005) under the stationary bootstrap.
///
/// `excess[k]` is strategy `k`'s per-period return minus the benchmark's. The
/// null is that no strategy beats the benchmark; a small p-value rejects it.
pub fn superior_predictive_ability(
    excess: &[Vec<f64>],
    mean_block: f64,
    resamples: usize,
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<SpaResult, StatsError> {
    let Some(first) = excess.first() else {
        return Err(StatsError::TooFewSamples { needed: 1, got: 0 });
    };
    let n = first.len();
    if excess.iter().any(|c| c.len() != n) {
        return Err(StatsError::InvalidParameter("columns differ in length"));
    }
    for column in excess {
        check_input(column, 8)?;
    }
    if resamples == 0 {
        return Err(StatsError::InvalidParameter("resamples must be >= 1"));
    }
    let q = block_probability(mean_block)?;
    let root_n = (n as f64).sqrt();
    let means: Vec<f64> = excess.iter().map(|c| average(c)).collect();
    let mut omegas = Vec::with_capacity(excess.len());
    for (column, &mean) in excess.iter().zip(&means) {
        if should_cancel() {
            return Err(StatsError::Cancelled);
        }
        let spread: f64 = column.iter().map(|v| (v - mean) * (v - mean)).sum();
        let variance = long_run_variance(column, q);
        omegas.push((!is_flat(spread, mean, n) && variance > 0.0).then(|| variance.sqrt()));
    }

    let mut best_index = None;
    let mut best_t = f64::NEG_INFINITY;
    for (k, omega) in omegas.iter().enumerate() {
        if let Some(omega) = omega {
            let t = root_n * means[k] / omega;
            if t > best_t {
                best_t = t;
                best_index = Some(k);
            }
        }
    }
    let best_index = best_index.ok_or(StatsError::ZeroVariance)?;
    let statistic = best_t.max(0.0);
    let white = root_n * means.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    // Recentering terms g(d_k): lower, consistent, upper.
    let log_log = 2.0 * (n as f64).ln().ln();
    let centres: Vec<[f64; 3]> = means
        .iter()
        .zip(&omegas)
        .map(|(&mean, omega)| {
            let bound = omega.map_or(0.0, |w| -(w * w / n as f64 * log_log).sqrt());
            [mean.max(0.0), if mean >= bound { mean } else { 0.0 }, mean]
        })
        .collect();

    let mut rng = SplitMix64::new(seed);
    let mut indices = vec![0usize; n];
    let mut exceed = [0usize; 3];
    let mut white_exceed = 0usize;
    let mut boot = vec![0.0; excess.len()];
    for b in 0..resamples {
        if b % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(StatsError::Cancelled);
        }
        resample_indices(&mut rng, &mut indices, q);
        for (value, column) in boot.iter_mut().zip(excess) {
            *value = indices.iter().map(|&i| column[i]).sum::<f64>() / n as f64;
        }
        let white_star = boot
            .iter()
            .zip(&means)
            .map(|(star, mean)| root_n * (star - mean))
            .fold(f64::NEG_INFINITY, f64::max);
        white_exceed += usize::from(white_star >= white);
        for (g, count) in exceed.iter_mut().enumerate() {
            let t_star = boot
                .iter()
                .zip(&omegas)
                .zip(&centres)
                .filter_map(|((star, omega), centre)| {
                    omega.map(|w| root_n * (star - centre[g]) / w)
                })
                .fold(0.0_f64, f64::max);
            *count += usize::from(t_star >= statistic);
        }
    }
    let share = |count: usize| count as f64 / resamples as f64;
    Ok(SpaResult {
        statistic,
        p_lower: share(exceed[0]),
        p_consistent: share(exceed[1]),
        p_upper: share(exceed[2]),
        reality_check_p: share(white_exceed),
        best_index,
        resamples,
    })
}

/// Ascending ranks starting at 1, ties sharing their average rank.
fn midranks(x: &[f64]) -> Vec<f64> {
    let mut order: Vec<usize> = (0..x.len()).collect();
    order.sort_by(|&a, &b| x[a].total_cmp(&x[b]));
    let mut ranks = vec![0.0; x.len()];
    let mut start = 0;
    while start < order.len() {
        let mut end = start + 1;
        while end < order.len() && x[order[end]] == x[order[start]] {
            end += 1;
        }
        let rank = (start + 1 + end) as f64 / 2.0;
        for &i in &order[start..end] {
            ranks[i] = rank;
        }
        start = end;
    }
    ranks
}

struct PairSums {
    mean_x: f64,
    mean_y: f64,
    sxx: f64,
    syy: f64,
    sxy: f64,
}

fn pair_sums(x: &[f64], y: &[f64]) -> Option<PairSums> {
    if x.len() != y.len() {
        return None;
    }
    check_input(x, 2).ok()?;
    check_input(y, 2).ok()?;
    let (mean_x, mean_y) = (average(x), average(y));
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for (a, b) in x.iter().zip(y) {
        let (dx, dy) = (a - mean_x, b - mean_y);
        sxx += dx * dx;
        syy += dy * dy;
        sxy += dx * dy;
    }
    if is_flat(sxx, mean_x, x.len()) || is_flat(syy, mean_y, y.len()) {
        return None;
    }
    Some(PairSums {
        mean_x,
        mean_y,
        sxx,
        syy,
        sxy,
    })
}

/// Pearson product-moment correlation.
pub fn pearson(x: &[f64], y: &[f64]) -> Option<f64> {
    let s = pair_sums(x, y)?;
    Some((s.sxy / (s.sxx.sqrt() * s.syy.sqrt())).clamp(-1.0, 1.0))
}

/// Spearman rank correlation: Pearson correlation of midranks.
pub fn spearman(x: &[f64], y: &[f64]) -> Option<f64> {
    if x.iter().chain(y).any(|v| !v.is_finite()) {
        return None;
    }
    pearson(&midranks(x), &midranks(y))
}

/// Ordinary least squares fit `y = alpha + beta x`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OlsResult {
    pub alpha: f64,
    pub beta: f64,
    pub alpha_t: f64,
    pub beta_t: f64,
    pub r_squared: f64,
    pub n: usize,
}

/// OLS with classical (homoskedastic) standard errors. `None` for fewer than
/// three points, a constant regressor or response, or a perfect fit.
pub fn ols(y: &[f64], x: &[f64]) -> Option<OlsResult> {
    if x.len() < 3 {
        return None;
    }
    let s = pair_sums(x, y)?;
    let n = x.len() as f64;
    let beta = s.sxy / s.sxx;
    let alpha = s.mean_y - beta * s.mean_x;
    let residual: f64 = x
        .iter()
        .zip(y)
        .map(|(a, b)| (b - alpha - beta * a).powi(2))
        .sum();
    if residual <= s.syy * 1e-20 {
        return None;
    }
    let sigma2 = residual / (n - 2.0);
    Some(OlsResult {
        alpha,
        beta,
        alpha_t: alpha / (sigma2 * (1.0 / n + s.mean_x * s.mean_x / s.sxx)).sqrt(),
        beta_t: beta / (sigma2 / s.sxx).sqrt(),
        r_squared: (1.0 - residual / s.syy).clamp(0.0, 1.0),
        n: x.len(),
    })
}

/// OLS of several regressors with an intercept, classical standard errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegressionFit {
    pub intercept: f64,
    pub intercept_t: Option<f64>,
    pub slopes: Vec<f64>,
    pub slope_t: Vec<Option<f64>>,
    pub r_squared: Option<f64>,
    pub n: usize,
}

/// `y` on an intercept and `regressors`. `None` when there are too few rows,
/// a regressor is constant or collinear, or an input is not finite. A perfect
/// fit keeps its coefficients but has no t-values.
pub fn ols_with_intercept(y: &[f64], regressors: &[&[f64]]) -> Option<RegressionFit> {
    let n = y.len();
    let k = regressors.len() + 1;
    if n <= k + 1
        || regressors.iter().any(|r| r.len() != n)
        || y.iter()
            .chain(regressors.iter().flat_map(|r| r.iter()))
            .any(|v| !v.is_finite())
    {
        return None;
    }
    let ones = vec![1.0; n];
    let mut columns: Vec<&[f64]> = vec![ones.as_slice()];
    columns.extend(regressors.iter().copied());
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, z)| x * z).sum::<f64>();
    let xtx: Vec<Vec<f64>> = (0..k)
        .map(|i| (0..k).map(|j| dot(columns[i], columns[j])).collect())
        .collect();
    let xty: Vec<f64> = columns.iter().map(|c| dot(c, y)).collect();
    let inverse = invert(&xtx)?;
    let beta: Vec<f64> = (0..k)
        .map(|i| (0..k).map(|j| inverse[i][j] * xty[j]).sum())
        .collect();
    let rss: f64 = (0..n)
        .map(|t| {
            let fitted: f64 = (0..k).map(|i| beta[i] * columns[i][t]).sum();
            (y[t] - fitted).powi(2)
        })
        .sum();
    let mean_y = y.iter().sum::<f64>() / n as f64;
    let tss: f64 = y.iter().map(|v| (v - mean_y).powi(2)).sum();
    let exact = rss <= tss * 1e-20;
    let sigma2 = rss / (n - k) as f64;
    let t_value = |i: usize| {
        let se = (sigma2 * inverse[i][i]).sqrt();
        (!exact && se > 0.0 && se.is_finite()).then(|| beta[i] / se)
    };
    Some(RegressionFit {
        intercept: beta[0],
        intercept_t: t_value(0),
        slopes: beta[1..].to_vec(),
        slope_t: (1..k).map(t_value).collect(),
        r_squared: (tss > 0.0).then(|| (1.0 - rss / tss).clamp(0.0, 1.0)),
        n,
    })
}

/// Gauss-Jordan inverse with partial pivoting. `None` for a singular matrix.
fn invert(matrix: &[Vec<f64>]) -> Option<Vec<Vec<f64>>> {
    let k = matrix.len();
    let scale = matrix
        .iter()
        .flat_map(|row| row.iter())
        .fold(0.0_f64, |m, v| m.max(v.abs()));
    if scale == 0.0 {
        return None;
    }
    let mut a: Vec<Vec<f64>> = matrix
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut augmented = row.clone();
            augmented.extend((0..k).map(|j| f64::from(u8::from(i == j))));
            augmented
        })
        .collect();
    for col in 0..k {
        let pivot = (col..k).max_by(|&p, &q| a[p][col].abs().total_cmp(&a[q][col].abs()))?;
        if a[pivot][col].abs() <= FLAT_TOLERANCE * scale {
            return None;
        }
        a.swap(col, pivot);
        let divisor = a[col][col];
        for value in &mut a[col] {
            *value /= divisor;
        }
        for row in 0..k {
            if row != col {
                let factor = a[row][col];
                if factor != 0.0 {
                    let pivot_row = a[col].clone();
                    for (value, p) in a[row].iter_mut().zip(&pivot_row) {
                        *value -= factor * p;
                    }
                }
            }
        }
    }
    Some(a.into_iter().map(|row| row[k..].to_vec()).collect())
}

#[cfg(test)]
mod tests {
    //! Reference constants were computed independently with numpy/scipy 1.18.
    use super::*;

    fn close(actual: f64, expected: f64, tol: f64) {
        assert!(
            (actual - expected).abs() <= tol,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn regression_with_intercept_recovers_exact_coefficients() {
        let x1: Vec<f64> = (0..30).map(|i| i as f64).collect();
        let x2: Vec<f64> = (0..30).map(|i| ((i * i) % 7) as f64).collect();
        let y: Vec<f64> = x1
            .iter()
            .zip(&x2)
            .map(|(a, b)| 1.0 + 2.0 * a - 3.0 * b)
            .collect();
        let fit = ols_with_intercept(&y, &[&x1, &x2]).unwrap();
        close(fit.intercept, 1.0, 1e-9);
        close(fit.slopes[0], 2.0, 1e-9);
        close(fit.slopes[1], -3.0, 1e-9);
        assert_eq!(fit.intercept_t, None, "a perfect fit has no standard error");
        close(fit.r_squared.unwrap(), 1.0, 1e-9);
        assert_eq!(fit.n, 30);
        let doubled: Vec<f64> = x1.iter().map(|a| 2.0 * a).collect();
        assert!(ols_with_intercept(&y, &[&x1, &doubled]).is_none());
        assert!(ols_with_intercept(&y[..4], &[&x1[..4], &x2[..4]]).is_none());
    }

    #[test]
    fn regression_with_noise_reports_t_values_and_r_squared() {
        let mut rng = SplitMix64::new(5);
        let noise = |r: &mut SplitMix64| {
            let u = ((r.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64;
            (u - 0.5) * 0.2
        };
        let x: Vec<f64> = (0..200).map(|i| (i % 17) as f64).collect();
        let y: Vec<f64> = x.iter().map(|a| 4.0 + 0.5 * a + noise(&mut rng)).collect();
        let fit = ols_with_intercept(&y, &[&x]).unwrap();
        close(fit.intercept, 4.0, 0.05);
        close(fit.slopes[0], 0.5, 0.01);
        assert!(fit.intercept_t.unwrap().abs() > 100.0);
        assert!(fit.slope_t[0].unwrap() > 100.0);
        assert!(fit.r_squared.unwrap() > 0.99 && fit.r_squared.unwrap() <= 1.0);
    }

    fn never() -> impl FnMut() -> bool {
        || false
    }

    fn gauss(rng: &mut SplitMix64) -> f64 {
        let u = uniform(rng).max(1e-300);
        (-2.0 * u.ln()).sqrt() * (2.0 * PI * uniform(rng)).cos()
    }

    fn noise(seed: u64, n: usize) -> Vec<f64> {
        let mut rng = SplitMix64::new(seed);
        (0..n).map(|_| gauss(&mut rng)).collect()
    }

    const X: [f64; 12] = [
        0.02, -0.01, 0.03, 0.005, -0.04, 0.015, 0.01, -0.005, 0.025, -0.02, 0.06, -0.015,
    ];
    const Y: [f64; 12] = [
        0.03, -0.02, 0.025, 0.01, -0.03, 0.02, 0.0, -0.01, 0.02, -0.025, 0.05, -0.01,
    ];

    #[test]
    fn normal_cdf_and_inverse_match_scipy() {
        for (x, p) in [
            (-6.0, 9.865_876_450_376_946e-10),
            (-3.0, 0.001_349_898_031_630_093_3),
            (-1.0, 0.158_655_253_931_457_07),
            (0.0, 0.5),
            (0.5, 0.691_462_461_274_013_1),
            (1.96, 0.975_002_104_851_779_5),
            (4.0, 0.999_968_328_758_166_9),
        ] {
            close(normal_cdf(x), p, 1e-12);
        }
        for (p, x) in [
            (1e-9, -5.997_807_015_007_686_5),
            (0.001, -3.090_232_306_167_813),
            (0.025, -1.959_963_984_540_054_5),
            (0.5, 0.0),
            (0.95, 1.644_853_626_951_472_2),
            (0.999_999, 4.753_424_308_817_087),
        ] {
            close(normal_inv_cdf(p).unwrap(), x, 1e-8);
        }
        assert_eq!(normal_inv_cdf(0.0), None);
        assert_eq!(normal_inv_cdf(1.0), None);
        assert_eq!(normal_inv_cdf(f64::NAN), None);
    }

    #[test]
    fn moments_match_scipy_and_reject_flat_series() {
        let m = moments(&X).unwrap();
        close(m.mean, 0.006_25, 1e-12);
        close(m.std, 0.026_553_975_905_005_942, 1e-12);
        close(m.skew, 0.234_623_418_460_180_48, 1e-10);
        close(m.kurtosis, 2.826_550_681_425_199, 1e-10);
        close(sharpe_ratio(&X).unwrap(), 0.235_369_649_440_020_48, 1e-10);
        assert_eq!(moments(&[0.1; 30]), None);
        assert_eq!(moments(&[0.0; 30]), None);
        assert_eq!(moments(&[1.0]), None);
        assert_eq!(moments(&[1.0, f64::NAN]), None);
    }

    #[test]
    fn sharpe_family_matches_published_and_computed_values() {
        // Bailey and López de Prado (2014) example: annual SR 2.5, 1250 daily
        // returns, skew -3, kurtosis 10, 100 trials, annual variance 1/2.
        let sr = 2.5 / 250f64.sqrt();
        let var = 0.5 / 250.0;
        close(expected_max_sharpe(100, var).unwrap(), 0.1132, 5e-5);
        close(
            deflated_sharpe_ratio(sr, 1250, -3.0, 10.0, 100, var).unwrap(),
            0.900_396_834_449_390_3,
            1e-9,
        );
        close(
            probabilistic_sharpe_ratio(0.1, 0.0, 250, -0.5, 5.0).unwrap(),
            0.937_320_574_390_259,
            1e-10,
        );
        close(
            expected_max_sharpe(10, 1.0).unwrap(),
            1.574_598_301_355_95,
            1e-8,
        );
        close(
            expected_max_sharpe(1000, 1.0).unwrap(),
            3.255_121_513_652_723,
            1e-8,
        );
        assert_eq!(expected_max_sharpe(1, 1.0), Some(0.0));
        assert_eq!(expected_max_sharpe(0, 1.0), None);
        close(
            min_track_record_length(0.1, 0.0, -0.5, 5.0, 0.95).unwrap(),
            287.787_606_134_111_84,
            1e-6,
        );
        let monthly = 12f64.sqrt();
        close(
            min_track_record_length(2.0 / monthly, 1.0 / monthly, -0.72, 5.78, 0.95).unwrap(),
            59.895_098_686_507_52,
            1e-6,
        );
        assert_eq!(min_track_record_length(0.0, 0.1, 0.0, 3.0, 0.95), None);
    }

    #[test]
    fn correlation_and_ols_match_scipy() {
        close(pearson(&X, &Y).unwrap(), 0.957_066_228_773_013, 1e-10);
        close(spearman(&X, &Y).unwrap(), 0.954_391_839_918_604_6, 1e-10);
        let a = [1.0, 2.0, 2.0, 3.0, 5.0, 5.0, 7.0];
        let b = [2.0, 1.0, 4.0, 4.0, 6.0, 8.0, 7.0];
        close(pearson(&a, &b).unwrap(), 0.865_511_403_944_644, 1e-10);
        close(spearman(&a, &b).unwrap(), 0.853_246_917_992_917_9, 1e-10);
        let fit = ols(&Y, &X).unwrap();
        close(fit.alpha, -0.000_580_177_276_390_006_7, 1e-10);
        close(fit.beta, 0.892_828_364_222_401_2, 1e-10);
        close(fit.alpha_t, -0.259_152_329_685_228_67, 1e-8);
        close(fit.beta_t, 10.440_942_681_597_994, 1e-8);
        close(fit.r_squared, 0.915_975_766_257_796_8, 1e-10);
        assert_eq!(pearson(&X, &[0.1; 12]), None);
        assert_eq!(ols(&X, &X), None);
    }

    #[test]
    fn bootstrap_is_seeded_and_widens_for_autocorrelation() {
        let mut rng = SplitMix64::new(3);
        let mut previous = 0.0;
        let series: Vec<f64> = (0..300)
            .map(|_| {
                previous = 0.7 * previous + gauss(&mut rng);
                previous
            })
            .collect();
        let run =
            |kind, seed| bootstrap_mean_ci(&series, kind, 500, 0.95, seed, &mut never()).unwrap();
        let iid = run(BootstrapKind::Iid, 1);
        let block = run(BootstrapKind::Stationary { mean_block: 10.0 }, 1);
        assert_eq!(iid, run(BootstrapKind::Iid, 1));
        assert_ne!(iid, run(BootstrapKind::Iid, 2));
        assert!(block.upper - block.lower > 1.3 * (iid.upper - iid.lower));
        assert!(iid.lower < iid.mean && iid.mean < iid.upper);
        assert_eq!(
            bootstrap_mean_ci(&series, BootstrapKind::Iid, 10, 0.95, 1, &mut || true),
            Err(StatsError::Cancelled)
        );
    }

    #[test]
    fn monte_carlo_distributions_are_consistent() {
        let pnl = [5.0, -3.0, 4.0, -6.0, 2.0, 7.0, -1.0];
        close(max_drawdown(&pnl), 6.0, 1e-12);
        close(max_drawdown(&[-2.0, -3.0]), 5.0, 1e-12);
        let mc = monte_carlo_trades(&pnl, 500, 8.0, 9, &mut never()).unwrap();
        assert!(mc.final_pnl.p5 <= mc.final_pnl.p50 && mc.final_pnl.p50 <= mc.final_pnl.p95);
        assert!((0.0..=1.0).contains(&mc.prob_loss));
        // Reordering cannot produce a drawdown above the sum of all losses.
        assert!(mc.shuffle_max_drawdown.p95 <= 10.0);
        assert!(mc.shuffle_max_drawdown.p5 >= 6.0);
        let again = monte_carlo_trades(&pnl, 500, 8.0, 9, &mut never()).unwrap();
        assert_eq!(mc, again);
    }

    #[test]
    fn pbo_extremes_ties_and_noise() {
        let base = noise(5, 80);
        let dominated: Vec<Vec<f64>> = (0..4)
            .map(|k| base.iter().map(|v| v * 0.01 + k as f64).collect())
            .collect();
        let result = pbo_cscv(&dominated, 8, &mut never()).unwrap();
        assert_eq!(result.combinations, 70);
        assert_eq!(result.pbo, 0.0);
        result
            .logits
            .iter()
            .for_each(|&l| close(l, 4f64.ln(), 1e-12));

        // Two blocks, each strategy wins one and loses the other: the in-sample
        // winner is always last out of sample.
        let first: Vec<f64> = (0..8)
            .map(|i| if i < 4 { 1.0 } else { -1.0 } + 0.1 * (i % 2) as f64)
            .collect();
        let second: Vec<f64> = first.iter().rev().copied().collect();
        let reversed = pbo_cscv(&[first.clone(), second], 2, &mut never()).unwrap();
        assert_eq!(reversed.pbo, 1.0);

        // Identical strategies sit exactly at the median.
        let tied = pbo_cscv(&[first.clone(), first], 2, &mut never()).unwrap();
        assert_eq!(tied.logits, vec![0.0, 0.0]);
        assert_eq!(tied.pbo, 1.0);

        let mean_pbo: f64 = (0..40)
            .map(|seed| {
                let columns: Vec<Vec<f64>> = (0..8).map(|k| noise(seed * 100 + k, 160)).collect();
                pbo_cscv(&columns, 8, &mut never()).unwrap().pbo
            })
            .sum::<f64>()
            / 40.0;
        assert!((0.35..0.65).contains(&mean_pbo), "{mean_pbo}");
        assert_eq!(
            pbo_cscv(&[vec![0.0; 32], vec![0.0; 32]], 4, &mut never()),
            Err(StatsError::ZeroVariance)
        );
    }

    #[test]
    fn spa_separates_noise_from_skill() {
        let mut columns: Vec<Vec<f64>> = (0..6).map(|k| noise(40 + k, 250)).collect();
        let null = superior_predictive_ability(&columns, 5.0, 500, 1, &mut never()).unwrap();
        assert!(null.p_consistent > 0.05, "{null:?}");
        assert!(null.p_lower <= null.p_consistent && null.p_consistent <= null.p_upper);
        columns[2].iter_mut().for_each(|v| *v += 0.4);
        let skilled = superior_predictive_ability(&columns, 5.0, 500, 1, &mut never()).unwrap();
        assert_eq!(skilled.best_index, 2);
        assert!(skilled.p_upper < 0.05 && skilled.reality_check_p < 0.05);
        // The kernel reduces to the plain variance for iid resampling.
        let x = &columns[0];
        let m = average(x);
        let variance = x.iter().map(|v| (v - m).powi(2)).sum::<f64>() / x.len() as f64;
        close(long_run_variance(x, 1.0), variance, 1e-12);
    }

    #[test]
    fn trial_variance_skips_undefined_settings() {
        let data = noise(7, 50);
        let other = noise(8, 50);
        assert_eq!(
            trial_sharpe_variance(std::slice::from_ref(&data)),
            Some(0.0)
        );
        assert_eq!(trial_sharpe_variance(&[]), None);
        assert_eq!(trial_sharpe_variance(&[Vec::new()]), None);
        let alone = trial_sharpe_variance(std::slice::from_ref(&data));
        assert_eq!(trial_sharpe_variance(&[data.clone(), Vec::new()]), alone);
        assert_eq!(trial_sharpe_variance(&[data.clone(), vec![0.5; 50]]), alone);

        let (a, b) = (sharpe_ratio(&data).unwrap(), sharpe_ratio(&other).unwrap());
        let two = trial_sharpe_variance(&[data, other]).unwrap();
        close(two, (a - b).powi(2) / 2.0, 1e-12);
    }
}
