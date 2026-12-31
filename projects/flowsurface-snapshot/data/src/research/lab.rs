//! The research lab report: is a strategy's holdout result trustworthy?
//!
//! Timing convention: [`SimulatedTrade::entry_time`] and `exit_time` are bar
//! *open* times. Unless the trade left at its exit bar's open (its `hold_bars`
//! then leave that bar out), the exit fills at the exit bar's close, so the exit instant used
//! here (funding, daily booking) is `exit_time + timeframe`. The constant funding
//! model in [`CostModel::round_trip_cost`] instead measures open to open.
//!
//! No quantity in a report is ever NaN or infinite: undefined values are `None`.

use super::stats::{self, BootstrapKind, StatsError};
use super::{
    CostModel, MILLIS_PER_DAY_F64, MetricScope, ResearchBar, ResearchDataset, ResearchError,
    ResearchRunConfig, SimulatedTrade, TimeWindow, TradeDirection,
    simulate_strategy_window_interruptible,
};
use exchange::unit::UnixMs;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const DAY_MS: u64 = 86_400_000;
const MIN_DAILY_PERIODS: usize = 30;
const MIN_ROW_TRADES: usize = 10;
const CANCEL_STRIDE: usize = 1_024;
/// Longest spacing between funding events before the series counts as gappy.
const MAX_FUNDING_GAP_MS: u64 = 8 * 3_600_000 + 60_000;

/// Everything the report is computed from.
#[derive(Debug, Clone, Copy)]
pub struct LabInput<'a> {
    pub dataset: &'a ResearchDataset,
    /// Chronological holdout trades of the chosen strategy.
    pub trades: &'a [SimulatedTrade],
    /// Every candidate tried, including the chosen one, over the same window.
    pub candidate_trades: &'a [Vec<SimulatedTrade>],
    pub costs: CostModel,
    pub position_notional: f64,
    pub initial_capital: f64,
    /// `(time, rate)` sorted by time; the rate is a fraction per funding event.
    pub funding: &'a [(UnixMs, f64)],
    pub seed: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabConfig {
    /// First bar (open time) of the evaluation window. Set this to the holdout
    /// start: when `None` it is the earliest entry of any candidate.
    pub window_start: Option<UnixMs>,
    /// Last bar (open time) of the window; `None` means the latest exit.
    pub window_end: Option<UnixMs>,
    pub bootstrap_resamples: usize,
    pub mc_resamples: usize,
    pub ci_level: f64,
    pub drawdown_limit_fraction: f64,
    pub pbo_blocks: usize,
    pub trend_ma_bars: usize,
    pub vol_bars: usize,
    pub stress_extra_slippage_bps: f64,
    pub min_trades: usize,
    pub dsr_min: f64,
    pub pbo_max: f64,
}

impl Default for LabConfig {
    fn default() -> Self {
        Self {
            window_start: None,
            window_end: None,
            bootstrap_resamples: 2_000,
            mc_resamples: 2_000,
            ci_level: 0.95,
            drawdown_limit_fraction: 0.2,
            pbo_blocks: 10,
            trend_ma_bars: 50,
            vol_bars: 20,
            stress_extra_slippage_bps: 10.0,
            min_trades: 30,
            dsr_min: 0.95,
            pbo_max: 0.5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Basis {
    pub window: Option<TimeWindow>,
    pub trade_count: usize,
    /// Mean net PnL per trade over position notional.
    pub net_expectancy_bps: Option<f64>,
    pub win_rate: Option<f64>,
    pub total_net_pnl: f64,
    pub max_drawdown_abs: f64,
    /// Fraction of the running equity peak, starting at initial capital.
    pub max_drawdown_pct: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectancyCi {
    pub iid: stats::ConfidenceInterval,
    pub stationary: stats::ConfidenceInterval,
    pub mean_block: f64,
    /// The smaller of the two lower bounds; the verdict uses this.
    pub lower_bps: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReturnPeriod {
    /// UTC days, days without an exit counting as zero.
    Daily,
    /// Dataset bars, used when the window has fewer than 30 UTC days.
    PerBar,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharpeSection {
    pub period: ReturnPeriod,
    pub periods: usize,
    /// Per period, not annualised.
    pub sharpe: Option<f64>,
    pub skew: Option<f64>,
    pub kurtosis: Option<f64>,
    pub psr: Option<f64>,
    pub trials: usize,
    pub trial_sharpe_variance: Option<f64>,
    pub expected_max_sharpe: Option<f64>,
    pub deflated_sharpe: Option<f64>,
    pub min_track_record_periods: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FundingSection {
    pub events_in_series: usize,
    /// Funding events charged or paid across the chosen trades.
    pub events_used: usize,
    pub constant_model_expectancy_bps: Option<f64>,
    pub actual_expectancy_bps: Option<f64>,
    /// Positive means the strategy paid.
    pub total_actual_funding: f64,
    pub covers_window: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CostPoint {
    pub multiplier: f64,
    pub net_expectancy_bps: f64,
    pub total_net_pnl: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostSensitivity {
    pub points: Vec<CostPoint>,
    /// Fee plus slippage per side at which mean net PnL is zero, funding and
    /// fixed fees held. `None` if the trades lose before execution costs.
    pub break_even_bps_per_side: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiquidityStress {
    pub extra_bps_per_side: f64,
    pub affected_trades: usize,
    pub base_expectancy_bps: Option<f64>,
    pub stressed_expectancy_bps: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableRow {
    pub label: String,
    pub trades: usize,
    pub net_expectancy_bps: Option<f64>,
    pub win_rate: Option<f64>,
    pub total_net_pnl: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Benchmark {
    pub buy_and_hold_net_pnl: f64,
    pub strategy_minus_benchmark: f64,
    /// Strategy returns regressed on buy-and-hold returns over the same periods.
    pub regression: Option<stats::OlsResult>,
    pub correlation: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalQuality {
    /// Share of trades whose gross PnL exceeded their cost.
    pub beat_cost_share: f64,
    pub mean_mae_bps: f64,
    pub mean_mfe_bps: f64,
    /// Same share for every possible entry bar with the trade's direction and
    /// holding period, averaged over the trades.
    pub random_base_rate: Option<f64>,
    pub lift: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Pass,
    Fail,
    InsufficientEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gate {
    MinTrades,
    BootstrapCi,
    DeflatedSharpe,
    Pbo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerdictReport {
    pub verdict: Verdict,
    pub failed_gates: Vec<Gate>,
    pub undefined_gates: Vec<Gate>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabReport {
    pub seed: u64,
    pub config: LabConfig,
    pub basis: Basis,
    /// In basis points per trade.
    pub expectancy_ci: Option<ExpectancyCi>,
    pub monte_carlo: Option<stats::MonteCarloSummary>,
    pub sharpe: SharpeSection,
    pub pbo: Option<stats::PboResult>,
    /// Excess over cash (zero) for every candidate.
    pub spa: Option<stats::SpaResult>,
    pub costs: Option<CostSensitivity>,
    pub funding: Option<FundingSection>,
    pub liquidity_stress: LiquidityStress,
    /// Causal labels: only bars before the entry bar are used.
    pub trend_table: Vec<TableRow>,
    pub volatility_table: Vec<TableRow>,
    pub session_table: Vec<TableRow>,
    pub direction_table: Vec<TableRow>,
    pub benchmark: Option<Benchmark>,
    pub signal_quality: Option<SignalQuality>,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    pub verdict: VerdictReport,
}

fn invalid(message: impl Into<String>) -> ResearchError {
    ResearchError::InvalidDataset(message.into())
}

fn bad_config(message: impl Into<String>) -> ResearchError {
    ResearchError::InvalidSearchConfig(message.into())
}

/// Turns an undefined statistic into `None` but lets cancellation through.
fn optional<T>(result: Result<T, StatsError>) -> Result<Option<T>, ResearchError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(StatsError::Cancelled) => Err(ResearchError::Cancelled),
        Err(_) => Ok(None),
    }
}

/// A trade located on the evaluation window, with funding already applied.
#[derive(Debug, Clone, Copy)]
struct Placed {
    entry: usize,
    /// Last bar the position was held in. The bar before the exit bar when the
    /// exit filled at that bar's open.
    last_held: usize,
    trade: SimulatedTrade,
    funding: f64,
    funding_events: usize,
}

fn exit_instant(exit_time: UnixMs, bar_ms: u64) -> u64 {
    exit_time.as_u64().saturating_add(bar_ms)
}

fn direction_sign(direction: TradeDirection) -> f64 {
    match direction {
        TradeDirection::Long => 1.0,
        TradeDirection::Short => -1.0,
    }
}

fn constant_funding(costs: CostModel, notional: f64, from_ms: u64, to_ms: u64) -> f64 {
    notional * (costs.funding_bps_per_day / 10_000.0) * to_ms.saturating_sub(from_ms) as f64
        / MILLIS_PER_DAY_F64
}

/// Sum of rates with timestamp in `(after, until]`, and how many there were.
fn funding_between(funding: &[(UnixMs, f64)], after: u64, until: u64) -> (f64, usize) {
    let start = funding.partition_point(|&(t, _)| t.as_u64() <= after);
    let end = funding.partition_point(|&(t, _)| t.as_u64() <= until);
    let slice = &funding[start..end.max(start)];
    (slice.iter().map(|&(_, r)| r).sum(), slice.len())
}

/// Whether no stretch of `[from, to]` longer than the usual funding interval
/// lacks an event.
fn funding_covers(funding: &[(UnixMs, f64)], from: u64, to: u64) -> bool {
    let next = funding.partition_point(|&(t, _)| t.as_u64() < from);
    // Start from the event before `from`: a short stretch after the series
    // ended contains no event but is not covered either.
    let mut covered = match next.checked_sub(1) {
        Some(previous) => funding[previous].0.as_u64(),
        None => from,
    };
    for &(time, _) in &funding[next..] {
        let time = time.as_u64();
        if time.saturating_sub(covered) > MAX_FUNDING_GAP_MS {
            break;
        }
        covered = time;
        if covered >= to {
            break;
        }
    }
    to.saturating_sub(covered) <= MAX_FUNDING_GAP_MS
}

/// Funding paid by a long over `(from, to]`, as a fraction of notional. Falls
/// back to the constant assumption where the series has a hole.
fn long_funding(input: &LabInput<'_>, from: u64, to: u64) -> Option<(f64, usize)> {
    (!input.funding.is_empty() && funding_covers(input.funding, from, to))
        .then(|| funding_between(input.funding, from, to))
}

/// `trades` with the flat funding charge replaced by the actual series wherever
/// the series covers the trade, so that every figure uses the same costs.
pub fn with_actual_funding(
    dataset: &ResearchDataset,
    trades: &[SimulatedTrade],
    costs: CostModel,
    notional: f64,
    funding: &[(UnixMs, f64)],
) -> Vec<SimulatedTrade> {
    let bar_ms = dataset.timeframe.to_milliseconds().max(1);
    trades
        .iter()
        .map(|trade| {
            let input = LabInput {
                dataset,
                trades: &[],
                candidate_trades: &[],
                costs,
                position_notional: notional,
                initial_capital: notional,
                funding,
                seed: 0,
            };
            let at_open = dataset
                .bars
                .binary_search_by_key(&trade.exit_time, |b| b.time)
                .ok()
                .zip(
                    dataset
                        .bars
                        .binary_search_by_key(&trade.entry_time, |b| b.time)
                        .ok(),
                )
                .is_some_and(|(exit, entry)| left_at_open(trade, entry, exit));
            fund(&input, trade, at_open, bar_ms).0
        })
        .collect()
}

/// Whether the trade was closed at its exit bar's open, so that bar was not held.
pub(super) fn left_at_open(trade: &SimulatedTrade, entry: usize, exit: usize) -> bool {
    exit > entry && exit - entry == trade.hold_bars
}

/// The trade with its funding charge settled, that charge and its event count.
fn fund(
    input: &LabInput<'_>,
    trade: &SimulatedTrade,
    at_open: bool,
    bar_ms: u64,
) -> (SimulatedTrade, f64, usize) {
    let (from, exit) = (trade.entry_time.as_u64(), trade.exit_time.as_u64());
    let flat = constant_funding(input.costs, input.position_notional, from, exit);
    let until = if at_open {
        exit
    } else {
        exit_instant(trade.exit_time, bar_ms)
    };
    let Some((rates, events)) = long_funding(input, from, until) else {
        return (*trade, flat, 0);
    };
    let actual = input.position_notional * rates * direction_sign(trade.direction);
    let mut funded = *trade;
    funded.cost += actual - flat;
    funded.net_pnl = trade.gross_pnl - funded.cost;
    (funded, actual, events)
}

struct Context<'a> {
    input: &'a LabInput<'a>,
    /// Bars up to the window end; earlier bars provide causal warm-up.
    bars: &'a [ResearchBar],
    /// Index of the first bar inside the window.
    first: usize,
    bar_ms: u64,
}

impl Context<'_> {
    /// Replaces the constant funding assumption with the actual series.
    fn place(&self, trade: &SimulatedTrade) -> Result<Placed, ResearchError> {
        let find = |time: UnixMs| {
            self.bars
                .binary_search_by_key(&time, |bar| bar.time)
                .map_err(|_| invalid(format!("trade time {time:?} is not a bar in the window")))
        };
        let (entry, exit) = (find(trade.entry_time)?, find(trade.exit_time)?);
        if exit < entry || entry < self.first {
            return Err(invalid(
                "trade lies outside the window or ends before entry",
            ));
        }
        let values = [
            trade.entry_price,
            trade.exit_price,
            trade.gross_pnl,
            trade.cost,
            trade.net_pnl,
        ];
        if values.iter().any(|v| !v.is_finite()) || trade.entry_price <= 0.0 {
            return Err(invalid("trade has a non-finite or non-positive value"));
        }
        let at_open = left_at_open(trade, entry, exit);
        let (trade, funding, funding_events) = fund(self.input, trade, at_open, self.bar_ms);
        Ok(Placed {
            entry,
            last_held: if at_open { exit - 1 } else { exit },
            trade,
            funding,
            funding_events,
        })
    }

    fn place_all(&self, trades: &[SimulatedTrade]) -> Result<Vec<Placed>, ResearchError> {
        trades.iter().map(|t| self.place(t)).collect()
    }
}

/// Maps bars to return periods: UTC days when there are enough, else bars.
pub(super) struct Periods {
    kind: ReturnPeriod,
    pub(super) count: usize,
    first_bar: usize,
    first_day: u64,
    bar_ms: u64,
}

impl Periods {
    pub(super) fn new(bars: &[ResearchBar], first: usize, bar_ms: u64) -> Self {
        let first_day = bars[first].time.as_u64() / DAY_MS;
        let last_day = bars[bars.len() - 1].time.as_u64() / DAY_MS;
        let days = (last_day - first_day + 1) as usize;
        let daily = days >= MIN_DAILY_PERIODS;
        Self {
            kind: if daily {
                ReturnPeriod::Daily
            } else {
                ReturnPeriod::PerBar
            },
            count: if daily { days } else { bars.len() - first },
            first_bar: first,
            first_day,
            bar_ms,
        }
    }

    /// Period in which a bar's close falls. A close exactly at midnight belongs
    /// to the day that just ended.
    pub(super) fn of_bar(&self, bars: &[ResearchBar], index: usize) -> usize {
        match self.kind {
            ReturnPeriod::Daily => {
                let close = exit_instant(bars[index].time, self.bar_ms).saturating_sub(1);
                ((close / DAY_MS).saturating_sub(self.first_day) as usize).min(self.count - 1)
            }
            ReturnPeriod::PerBar => index - self.first_bar,
        }
    }

    fn returns(&self, bars: &[ResearchBar], trades: &[Placed], capital: f64) -> Vec<f64> {
        let mut out = vec![0.0; self.count];
        for placed in trades {
            out[self.of_bar(bars, placed.last_held)] += placed.trade.net_pnl / capital;
        }
        out
    }

    /// Returns from `(last held bar index, net pnl)` pairs, for callers without `Placed`.
    pub(super) fn returns_at_exits(
        &self,
        bars: &[ResearchBar],
        exits: &[(usize, f64)],
        capital: f64,
    ) -> Vec<f64> {
        let mut out = vec![0.0; self.count];
        for &(index, pnl) in exits {
            out[self.of_bar(bars, index)] += pnl / capital;
        }
        out
    }
}

fn bps(pnl: f64, notional: f64) -> f64 {
    pnl / notional * 10_000.0
}

fn expectancy_bps(trades: &[Placed], notional: f64) -> Option<f64> {
    (!trades.is_empty()).then(|| {
        bps(
            trades.iter().map(|p| p.trade.net_pnl).sum::<f64>() / trades.len() as f64,
            notional,
        )
    })
}

fn row(label: &str, trades: &[&Placed], notional: f64) -> TableRow {
    let total: f64 = trades.iter().map(|p| p.trade.net_pnl).sum();
    let count = trades.len();
    TableRow {
        label: label.to_owned(),
        trades: count,
        net_expectancy_bps: (count > 0).then(|| bps(total / count as f64, notional)),
        win_rate: (count > 0)
            .then(|| trades.iter().filter(|p| p.trade.net_pnl > 0.0).count() as f64 / count as f64),
        total_net_pnl: total,
    }
}

fn table(
    trades: &[Placed],
    labels: &[&str],
    notional: f64,
    label_of: impl Fn(&Placed) -> usize,
) -> Vec<TableRow> {
    labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let selected: Vec<&Placed> = trades.iter().filter(|p| label_of(p) == i).collect();
            row(label, &selected, notional)
        })
        .collect()
}

/// Counts over ranked values (a Fenwick tree), for running order statistics.
struct RankCounts(Vec<usize>);

impl RankCounts {
    fn add(&mut self, rank: usize) {
        let mut i = rank + 1;
        while i <= self.0.len() {
            self.0[i - 1] += 1;
            i += i & i.wrapping_neg();
        }
    }

    /// Rank of the `k`-th smallest inserted value, `k` counting from 0.
    fn kth(&self, k: usize) -> usize {
        let (mut position, mut remaining) = (0, k + 1);
        let mut step = self.0.len().next_power_of_two();
        while step > 0 {
            if position + step <= self.0.len() && self.0[position + step - 1] < remaining {
                position += step;
                remaining -= self.0[position - 1];
            }
            step /= 2;
        }
        position
    }
}

/// Volatility tercile known before entering at each bar: 0 low, 1 mid, 2 high,
/// 3 warm-up. The value compared is the standard deviation of the `lookback`
/// returns ending at the previous close; thresholds come from earlier values.
/// `O(n (lookback + log n))`.
fn volatility_terciles(
    bars: &[ResearchBar],
    lookback: usize,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Vec<u8>, ResearchError> {
    let closes: Vec<f64> = bars.iter().map(|b| b.close.to_f64()).collect();
    let returns: Vec<f64> = closes.windows(2).map(|w| w[1] / w[0] - 1.0).collect();
    let mut labels = vec![3u8; bars.len()];
    // `values[j]` is known before bar `lookback + 1 + j`.
    let count = bars.len().saturating_sub(lookback + 1);
    let mut values = Vec::with_capacity(count);
    for (j, window) in returns.windows(lookback).take(count).enumerate() {
        if j % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        values.push(stats::moments(window).map_or(0.0, |m| m.std));
    }
    // Sorting all values only assigns ranks; the counts hold past values alone.
    let mut sorted = values.clone();
    sorted.sort_by(f64::total_cmp);
    let mut seen = RankCounts(vec![0; sorted.len()]);
    for (j, &value) in values.iter().enumerate() {
        if j % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        if j >= lookback {
            let low = sorted[seen.kth((j - 1) / 3)];
            let high = sorted[seen.kth((j - 1) * 2 / 3)];
            labels[lookback + 1 + j] = if value > high {
                2
            } else if value > low {
                1
            } else {
                0
            };
        }
        seen.add(sorted.partition_point(|&v| v < value));
    }
    Ok(labels)
}

/// Trend known before entering at each bar: 0 up, 1 down, 2 range, 3 warm-up.
fn trend_labels(bars: &[ResearchBar], length: usize) -> Vec<u8> {
    let closes: Vec<f64> = bars.iter().map(|b| b.close.to_f64()).collect();
    let mut labels = vec![3u8; bars.len()];
    for i in (length + 1)..bars.len() {
        let now = super::mean(&closes[i - length..i]);
        let before = super::mean(&closes[i - length - 1..i - 1]);
        let close = closes[i - 1];
        labels[i] = if close > now && now > before {
            0
        } else if close < now && now < before {
            1
        } else {
            2
        };
    }
    labels
}

fn drawdown(pnl: impl Iterator<Item = f64>, capital: f64) -> (f64, f64) {
    let (mut equity, mut peak) = (capital, capital);
    let (mut abs, mut pct) = (0.0_f64, 0.0_f64);
    for p in pnl {
        equity += p;
        peak = peak.max(equity);
        abs = abs.max(peak - equity);
        if peak > 0.0 {
            pct = pct.max((peak - equity) / peak);
        }
    }
    (abs, pct)
}

fn cost_sensitivity(trades: &[Placed], input: &LabInput<'_>) -> Option<CostSensitivity> {
    if trades.is_empty() {
        return None;
    }
    let count = trades.len() as f64;
    let points = [0.0, 0.5, 1.0, 2.0, 3.0]
        .iter()
        .map(|&multiplier| {
            let total: f64 = trades
                .iter()
                .map(|p| p.trade.gross_pnl - multiplier * p.trade.cost)
                .sum();
            CostPoint {
                multiplier,
                net_expectancy_bps: bps(total / count, input.position_notional),
                total_net_pnl: total,
            }
        })
        .collect();
    let numerator: f64 = trades
        .iter()
        .map(|p| p.trade.gross_pnl - p.funding - input.costs.fixed_fee_per_trade)
        .sum();
    let turnover: f64 = trades
        .iter()
        .map(|p| input.position_notional * (1.0 + p.trade.exit_price / p.trade.entry_price))
        .sum();
    Some(CostSensitivity {
        points,
        break_even_bps_per_side: (numerator > 0.0 && turnover > 0.0)
            .then(|| numerator / turnover * 10_000.0),
    })
}

fn liquidity_stress(
    trades: &[Placed],
    terciles: &[u8],
    notional: f64,
    extra_bps: f64,
) -> LiquidityStress {
    let mut affected = 0;
    let stressed: Vec<Placed> = trades
        .iter()
        .map(|p| {
            let mut placed = *p;
            if terciles[p.entry] == 2 {
                affected += 1;
                let exit_notional = notional * p.trade.exit_price / p.trade.entry_price;
                let extra = (notional + exit_notional) * extra_bps / 10_000.0;
                placed.trade.cost += extra;
                placed.trade.net_pnl -= extra;
            }
            placed
        })
        .collect();
    LiquidityStress {
        extra_bps_per_side: extra_bps,
        affected_trades: affected,
        base_expectancy_bps: expectancy_bps(trades, notional),
        stressed_expectancy_bps: expectancy_bps(&stressed, notional),
    }
}

/// Buy-and-hold over the window: total net PnL and its mark-to-market returns.
fn buy_and_hold(context: &Context<'_>, periods: &Periods) -> (f64, Vec<f64>) {
    let input = context.input;
    let bars = context.bars;
    let (first, last) = (context.first, bars.len() - 1);
    let notional = input.position_notional;
    let entry = bars[first].open.to_f64();
    let units = notional / entry;
    let side = (input.costs.fee_bps_per_side + input.costs.slippage_bps_per_side) / 10_000.0;
    let mut returns = vec![0.0; periods.count];
    let mut total = 0.0;
    let mut previous = entry;
    for i in first..=last {
        let close = bars[i].close.to_f64();
        let after = if i == first {
            bars[i].time.as_u64()
        } else {
            exit_instant(bars[i - 1].time, context.bar_ms)
        };
        let until = exit_instant(bars[i].time, context.bar_ms);
        let funding = long_funding(input, after, until).map_or_else(
            || constant_funding(input.costs, notional, after, until),
            |(rates, _)| notional * rates,
        );
        let mut pnl = (close - previous) * units - funding;
        if i == first {
            pnl -= notional * side + input.costs.fixed_fee_per_trade;
        }
        if i == last {
            pnl -= units * close * side;
        }
        returns[periods.of_bar(bars, i)] += pnl / input.initial_capital;
        total += pnl;
        previous = close;
    }
    (total, returns)
}

fn signal_quality(
    context: &Context<'_>,
    trades: &[Placed],
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Option<SignalQuality>, ResearchError> {
    if trades.is_empty() {
        return Ok(None);
    }
    let input = context.input;
    let bars = context.bars;
    let count = trades.len() as f64;
    let (mut mae, mut mfe) = (0.0, 0.0);
    let mut cache: BTreeMap<(bool, usize), Option<f64>> = BTreeMap::new();
    let (mut base_sum, mut base_count) = (0.0, 0usize);
    for placed in trades {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        let entry = placed.trade.entry_price;
        let span = &bars[placed.entry..=placed.last_held];
        let exit_price = placed.trade.exit_price;
        let low = span
            .iter()
            .map(|b| b.low.to_f64())
            .fold(exit_price, f64::min);
        let high = span
            .iter()
            .map(|b| b.high.to_f64())
            .fold(exit_price, f64::max);
        let (adverse, favourable) = match placed.trade.direction {
            TradeDirection::Long => (entry - low, high - entry),
            TradeDirection::Short => (high - entry, entry - low),
        };
        mae += bps(adverse.max(0.0), entry);
        mfe += bps(favourable.max(0.0), entry);

        let is_long = placed.trade.direction == TradeDirection::Long;
        let hold = placed.last_held - placed.entry + 1;
        let base = *cache.entry((is_long, hold)).or_insert_with(|| {
            let sign = direction_sign(placed.trade.direction);
            let last_entry = bars.len().checked_sub(hold)?;
            if last_entry < context.first {
                return None;
            }
            let wins = (context.first..=last_entry)
                .filter(|&i| {
                    let exit = &bars[i + hold - 1];
                    let (open, close) = (bars[i].open.to_f64(), exit.close.to_f64());
                    let notional = input.position_notional;
                    let gross = sign * (close - open) * notional / open;
                    let (from, to) = (bars[i].time.as_u64(), exit.time.as_u64());
                    let mut cost =
                        input
                            .costs
                            .round_trip_cost(notional, close * notional / open, to - from);
                    let until = exit_instant(exit.time, context.bar_ms);
                    if let Some((rates, _)) = long_funding(input, from, until) {
                        cost += notional * rates * sign
                            - constant_funding(input.costs, notional, from, to);
                    }
                    gross > cost
                })
                .count();
            Some(wins as f64 / (last_entry - context.first + 1) as f64)
        });
        if let Some(base) = base {
            base_sum += base;
            base_count += 1;
        }
    }
    let share = trades.iter().filter(|p| p.trade.net_pnl > 0.0).count() as f64 / count;
    let base = (base_count == trades.len()).then(|| base_sum / count);
    Ok(Some(SignalQuality {
        beat_cost_share: share,
        mean_mae_bps: mae / count,
        mean_mfe_bps: mfe / count,
        random_base_rate: base,
        lift: base.map(|b| share - b),
    }))
}

fn decide(
    config: &LabConfig,
    trade_count: usize,
    ci_lower_bps: Option<f64>,
    dsr: Option<f64>,
    pbo: Option<f64>,
) -> VerdictReport {
    let mut failed = Vec::new();
    let mut undefined = Vec::new();
    let mut reasons = Vec::new();
    if trade_count < config.min_trades {
        failed.push(Gate::MinTrades);
        reasons.push(format!(
            "{trade_count} trades; at least {} are needed",
            config.min_trades
        ));
    }
    let mut gate =
        |gate: Gate, value: Option<f64>, passes: &dyn Fn(f64) -> bool, text: &str| match value {
            None => {
                undefined.push(gate);
                reasons.push(format!("{text}: not computable"));
            }
            Some(v) if !passes(v) => {
                failed.push(gate);
                reasons.push(format!("{text}: got {v:.3}"));
            }
            Some(_) => {}
        };
    gate(
        Gate::BootstrapCi,
        ci_lower_bps,
        &|v| v > 0.0,
        "bootstrap CI lower bound of net expectancy (bps) must be above 0",
    );
    gate(
        Gate::DeflatedSharpe,
        dsr,
        &|v| v >= config.dsr_min,
        &format!("deflated Sharpe ratio must be at least {}", config.dsr_min),
    );
    gate(
        Gate::Pbo,
        pbo,
        &|v| v < config.pbo_max,
        &format!(
            "probability of backtest overfitting must be below {}",
            config.pbo_max
        ),
    );
    let verdict = if failed.contains(&Gate::MinTrades) || !undefined.is_empty() {
        Verdict::InsufficientEvidence
    } else if !failed.is_empty() {
        Verdict::Fail
    } else {
        Verdict::Pass
    };
    VerdictReport {
        verdict,
        failed_gates: failed,
        undefined_gates: undefined,
        reasons,
    }
}

fn validate_input(input: &LabInput<'_>, config: &LabConfig) -> Result<(), ResearchError> {
    input.dataset.validate()?;
    input.costs.validate()?;
    let positive = |v: f64| v.is_finite() && v > 0.0;
    if !positive(input.position_notional) || !positive(input.initial_capital) {
        return Err(bad_config(
            "notional and capital must be finite and positive",
        ));
    }
    if input.funding.iter().any(|(_, r)| !r.is_finite())
        || input.funding.windows(2).any(|w| w[0].0 >= w[1].0)
    {
        return Err(invalid(
            "funding must be finite and strictly increasing in time",
        ));
    }
    if config.bootstrap_resamples == 0
        || config.mc_resamples == 0
        || !(config.ci_level > 0.0 && config.ci_level < 1.0)
        || config.vol_bars < 2
        || config.trend_ma_bars == 0
        || !(config.drawdown_limit_fraction >= 0.0 && config.drawdown_limit_fraction.is_finite())
        || !(config.stress_extra_slippage_bps >= 0.0
            && config.stress_extra_slippage_bps.is_finite())
    {
        return Err(bad_config("invalid lab configuration"));
    }
    Ok(())
}

/// Builds the report. Trades must lie on bars of `input.dataset`.
pub fn build_lab_report(
    input: &LabInput<'_>,
    config: &LabConfig,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<LabReport, ResearchError> {
    if should_cancel() {
        return Err(ResearchError::Cancelled);
    }
    validate_input(input, config)?;
    let dataset = input.dataset;
    let bar_ms = dataset.timeframe.to_milliseconds();
    let every_trade = || {
        input
            .trades
            .iter()
            .chain(input.candidate_trades.iter().flatten())
    };
    let start = config
        .window_start
        .or_else(|| every_trade().map(|t| t.entry_time).min());
    let end = config
        .window_end
        .or_else(|| every_trade().map(|t| t.exit_time).max());
    let first = start.map_or(0, |s| dataset.bars.partition_point(|b| b.time < s));
    let until = end.map_or(dataset.bars.len(), |e| {
        dataset.bars.partition_point(|b| b.time <= e)
    });
    if first >= until {
        return Err(invalid("evaluation window contains no bars"));
    }
    let context = Context {
        input,
        bars: &dataset.bars[..until],
        first,
        bar_ms,
    };
    let bars = context.bars;
    let notional = input.position_notional;
    let capital = input.initial_capital;

    let trades = context.place_all(input.trades)?;
    if trades.windows(2).any(|w| w[1].last_held < w[0].last_held) {
        return Err(invalid("trades must be in chronological order"));
    }
    let candidates = input
        .candidate_trades
        .iter()
        .map(|c| context.place_all(c))
        .collect::<Result<Vec<_>, _>>()?;

    let pnl: Vec<f64> = trades.iter().map(|p| p.trade.net_pnl).collect();
    let total_net: f64 = pnl.iter().sum();
    let (max_drawdown_abs, max_drawdown_pct) = drawdown(pnl.iter().copied(), capital);
    let basis = Basis {
        window: Some(TimeWindow {
            start: bars[first].time,
            end: bars[bars.len() - 1].time,
            bar_count: bars.len() - first,
        }),
        trade_count: trades.len(),
        net_expectancy_bps: expectancy_bps(&trades, notional),
        win_rate: (!pnl.is_empty())
            .then(|| pnl.iter().filter(|&&p| p > 0.0).count() as f64 / pnl.len() as f64),
        total_net_pnl: total_net,
        max_drawdown_abs,
        max_drawdown_pct,
    };

    let trade_bps: Vec<f64> = pnl.iter().map(|&p| bps(p, notional)).collect();
    let mean_block = stats::default_mean_block(trade_bps.len());
    let mut interval = |kind| {
        optional(stats::bootstrap_mean_ci(
            &trade_bps,
            kind,
            config.bootstrap_resamples,
            config.ci_level,
            input.seed,
            should_cancel,
        ))
    };
    let iid = interval(BootstrapKind::Iid)?;
    let stationary = interval(BootstrapKind::Stationary { mean_block })?;
    let expectancy_ci = iid.zip(stationary).map(|(iid, stationary)| ExpectancyCi {
        lower_bps: iid.lower.min(stationary.lower),
        iid,
        stationary,
        mean_block,
    });
    let monte_carlo = optional(stats::monte_carlo_trades(
        &pnl,
        config.mc_resamples,
        config.drawdown_limit_fraction * capital,
        input.seed.wrapping_add(1),
        should_cancel,
    ))?;

    let periods = Periods::new(bars, first, bar_ms);
    let returns = periods.returns(bars, &trades, capital);
    let columns: Vec<Vec<f64>> = candidates
        .iter()
        .map(|c| periods.returns(bars, c, capital))
        .collect();
    let trial_variance = stats::trial_sharpe_variance(&columns);
    let trials = candidates.len();
    let moments = stats::moments(&returns);
    let sr = moments.map(|m| m.mean / m.std);
    let benchmark_sr = trial_variance.and_then(|v| stats::expected_max_sharpe(trials, v));
    let sharpe = SharpeSection {
        period: periods.kind,
        periods: periods.count,
        sharpe: sr,
        skew: moments.map(|m| m.skew),
        kurtosis: moments.map(|m| m.kurtosis),
        psr: moments.and_then(|m| {
            stats::probabilistic_sharpe_ratio(m.mean / m.std, 0.0, m.n, m.skew, m.kurtosis)
        }),
        trials,
        trial_sharpe_variance: trial_variance,
        expected_max_sharpe: benchmark_sr,
        deflated_sharpe: moments.zip(trial_variance).and_then(|(m, v)| {
            stats::deflated_sharpe_ratio(m.mean / m.std, m.n, m.skew, m.kurtosis, trials, v)
        }),
        min_track_record_periods: moments.zip(benchmark_sr).and_then(|(m, b)| {
            stats::min_track_record_length(m.mean / m.std, b, m.skew, m.kurtosis, config.dsr_min)
        }),
    };
    let pbo = optional(stats::pbo_cscv(&columns, config.pbo_blocks, should_cancel))?;
    let spa = optional(stats::superior_predictive_ability(
        &columns,
        stats::default_mean_block(periods.count),
        config.bootstrap_resamples,
        input.seed.wrapping_add(2),
        should_cancel,
    ))?;

    let funding = (!input.funding.is_empty()).then(|| {
        let constant: f64 = input.trades.iter().map(|t| t.net_pnl).sum();
        let covers = funding_covers(
            input.funding,
            bars[first].time.as_u64(),
            exit_instant(bars[bars.len() - 1].time, bar_ms),
        );
        FundingSection {
            events_in_series: input.funding.len(),
            events_used: trades.iter().map(|p| p.funding_events).sum(),
            constant_model_expectancy_bps: (!trades.is_empty())
                .then(|| bps(constant / trades.len() as f64, notional)),
            actual_expectancy_bps: basis.net_expectancy_bps,
            total_actual_funding: trades.iter().map(|p| p.funding).sum(),
            covers_window: covers,
        }
    });

    let terciles = volatility_terciles(bars, config.vol_bars, should_cancel)?;
    let trend = trend_labels(bars, config.trend_ma_bars);
    let trend_table = table(
        &trades,
        &["up", "down", "range", "warm-up"],
        notional,
        |p| usize::from(trend[p.entry]),
    );
    let volatility_table = table(&trades, &["low", "mid", "high", "warm-up"], notional, |p| {
        usize::from(terciles[p.entry])
    });
    let session_table = table(
        &trades,
        &["Asia 00-08 UTC", "Europe 08-16 UTC", "US 16-24 UTC"],
        notional,
        |p| ((p.trade.entry_time.as_u64() % DAY_MS) / (DAY_MS / 3)) as usize,
    );
    let direction_table = table(&trades, &["long", "short"], notional, |p| {
        usize::from(p.trade.direction == TradeDirection::Short)
    });

    let benchmark = {
        let (pnl, benchmark_returns) = buy_and_hold(&context, &periods);
        Some(Benchmark {
            buy_and_hold_net_pnl: pnl,
            strategy_minus_benchmark: total_net - pnl,
            regression: stats::ols(&returns, &benchmark_returns),
            correlation: stats::pearson(&returns, &benchmark_returns),
        })
    };
    let quality = signal_quality(&context, &trades, should_cancel)?;

    let verdict = decide(
        config,
        trades.len(),
        expectancy_ci.as_ref().map(|c| c.lower_bps),
        sharpe.deflated_sharpe,
        pbo.as_ref().map(|p| p.pbo),
    );

    let mut notes = vec![
        "Exit instant is the exit bar's close, or its open for exits that filled there.".to_owned(),
        match periods.kind {
            ReturnPeriod::Daily => "Sharpe statistics use UTC daily returns on initial capital.",
            ReturnPeriod::PerBar => "Sharpe statistics use per-bar returns on initial capital.",
        }
        .to_owned(),
        "Trend and volatility labels use only bars before the entry bar.".to_owned(),
        "SPA and Reality Check compare candidates with cash (zero return).".to_owned(),
    ];
    if funding.is_some() {
        notes.push("Actual funding replaces the constant funding assumption.".to_owned());
    }
    let mut warnings = Vec::new();
    if config.window_start.is_none() {
        warnings.push(
            "No window start given: inferred from the earliest trade, which can trim flat time."
                .to_owned(),
        );
    }
    if trades.len() < config.min_trades {
        warnings.push(format!("Small sample: only {} trades.", trades.len()));
    }
    if periods.count < MIN_DAILY_PERIODS {
        warnings.push(format!("Only {} return periods.", periods.count));
    }
    if trials < 2 {
        warnings.push("Fewer than 2 candidates: overfitting cannot be assessed.".to_owned());
    }
    if funding.as_ref().is_some_and(|f| !f.covers_window) {
        warnings.push("The funding series does not cover the whole window.".to_owned());
    }
    let thin = [
        &trend_table,
        &volatility_table,
        &session_table,
        &direction_table,
    ]
    .iter()
    .flat_map(|t| t.iter())
    .filter(|r| r.trades > 0 && r.trades < MIN_ROW_TRADES)
    .count();
    if thin > 0 {
        warnings.push(format!(
            "{thin} table rows have fewer than {MIN_ROW_TRADES} trades."
        ));
    }

    Ok(LabReport {
        seed: input.seed,
        config: config.clone(),
        expectancy_ci,
        monte_carlo,
        sharpe,
        pbo,
        spa,
        costs: cost_sensitivity(&trades, input),
        funding,
        liquidity_stress: liquidity_stress(
            &trades,
            &terciles,
            notional,
            config.stress_extra_slippage_bps,
        ),
        trend_table,
        volatility_table,
        session_table,
        direction_table,
        benchmark,
        signal_quality: quality,
        notes,
        warnings,
        verdict,
        basis,
    })
}

/// Window lengths for [`walk_forward`], in calendar-active bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkForwardSpec {
    pub train_bars: usize,
    pub test_bars: usize,
    pub step_bars: usize,
    pub purge_bars: usize,
    /// Train from the first bar every time instead of a rolling window.
    pub anchored: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardWindow {
    pub train: TimeWindow,
    pub test: TimeWindow,
    /// `None` when no candidate traded in the train window.
    pub choice: Option<usize>,
    pub train_net_pnl: f64,
    pub test_net_pnl: f64,
    pub test_trades: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalkForwardReport {
    pub windows: Vec<WalkForwardWindow>,
    /// Out-of-sample trades of every window, in order.
    pub oos_trades: Vec<SimulatedTrade>,
    pub oos_expectancy_bps: Option<f64>,
    pub positive_window_share: Option<f64>,
    /// Changes of choice divided by the number of window transitions.
    pub choice_change_rate: Option<f64>,
    /// Out-of-sample net PnL per bar over in-sample net PnL per bar.
    pub efficiency: Option<f64>,
}

fn time_window(bars: &[ResearchBar]) -> TimeWindow {
    TimeWindow {
        start: bars[0].time,
        end: bars[bars.len() - 1].time,
        bar_count: bars.len(),
    }
}

/// Walk-forward analysis (Pardo 2008): pick the best candidate on each train
/// window, trade it on the following test window, and join the results.
pub fn walk_forward(
    dataset: &ResearchDataset,
    config: &ResearchRunConfig,
    spec: &WalkForwardSpec,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<WalkForwardReport, ResearchError> {
    config.validate()?;
    dataset.validate()?;
    if config.instrument != dataset.instrument || config.timeframe != dataset.timeframe {
        return Err(invalid(
            "config instrument or timeframe does not match dataset",
        ));
    }
    let bars: Vec<ResearchBar> = dataset
        .bars
        .iter()
        .copied()
        .filter(|bar| config.calendar.is_active(bar.time))
        .collect();
    let (report, _test_ranges) = walk_forward_windows(
        &bars,
        config.candidate_grid.len(),
        config.position_notional,
        spec,
        |candidate, range, _role| {
            let Some(&params) = config.candidate_grid.get(candidate) else {
                return Ok(None);
            };
            // The scope only tags the metrics, and only their trades are kept here.
            let metrics = simulate_strategy_window_interruptible(
                &bars[..range.end],
                range.start,
                range.end,
                params,
                MetricScope::InSampleOnly,
                time_window(&bars[range.start..range.end]),
                config.costs,
                config.initial_capital,
                config.position_notional,
                should_cancel,
            )?;
            Ok(Some(metrics.trades))
        },
    )?;
    Ok(report)
}

fn net_pnl_sum(trades: &[SimulatedTrade]) -> f64 {
    trades.iter().fold(0.0, |sum, trade| sum + trade.net_pnl)
}

/// Whether a walk-forward `simulate` call is for a train or a test window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowRole {
    Train,
    Test,
}

/// Shared walk-forward loop over calendar-active `bars`. `simulate(candidate,
/// range, role)` gives the trades of `candidate` over that bar range, or `None` when
/// the candidate has no data there. Each window picks the candidate with the
/// highest train net PnL among those with trades in train, the lower index
/// winning ties. A candidate without test data cannot be chosen there, so the
/// next best one is tried.
pub(super) fn walk_forward_windows<E: From<ResearchError>>(
    bars: &[ResearchBar],
    candidates: usize,
    notional: f64,
    spec: &WalkForwardSpec,
    mut simulate: impl FnMut(
        usize,
        std::ops::Range<usize>,
        WindowRole,
    ) -> Result<Option<Vec<SimulatedTrade>>, E>,
) -> Result<(WalkForwardReport, Vec<std::ops::Range<usize>>), E> {
    if spec.train_bars < 2 || spec.test_bars < 2 || spec.step_bars < spec.test_bars {
        return Err(bad_config("walk-forward needs train >= 2, test >= 2 and step >= test").into());
    }

    let mut windows: Vec<WalkForwardWindow> = Vec::new();
    let mut oos_trades = Vec::new();
    let mut test_ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for k in 0.. {
        let offset = k * spec.step_bars;
        let train_start = if spec.anchored { 0 } else { offset };
        let train_end = offset + spec.train_bars;
        let test_start = train_end + spec.purge_bars;
        let test_end = test_start + spec.test_bars;
        if test_end > bars.len() {
            break;
        }
        let mut trained: Vec<(usize, f64)> = Vec::new();
        for candidate in 0..candidates {
            if let Some(trades) = simulate(candidate, train_start..train_end, WindowRole::Train)?
                && !trades.is_empty()
            {
                trained.push((candidate, net_pnl_sum(&trades)));
            }
        }
        let mut chosen: Option<(usize, f64, Vec<SimulatedTrade>)> = None;
        while !trained.is_empty() {
            let mut top = 0;
            for position in 1..trained.len() {
                if trained[position].1 > trained[top].1 {
                    top = position;
                }
            }
            let (candidate, train_net) = trained.remove(top);
            if let Some(test) = simulate(candidate, test_start..test_end, WindowRole::Test)? {
                chosen = Some((candidate, train_net, test));
                break;
            }
        }
        let mut window = WalkForwardWindow {
            train: time_window(&bars[train_start..train_end]),
            test: time_window(&bars[test_start..test_end]),
            choice: None,
            train_net_pnl: 0.0,
            test_net_pnl: 0.0,
            test_trades: 0,
        };
        if let Some((candidate, train_net, test)) = chosen {
            window.choice = Some(candidate);
            window.train_net_pnl = train_net;
            window.test_net_pnl = net_pnl_sum(&test);
            window.test_trades = test.len();
            oos_trades.extend(test);
        }
        windows.push(window);
        test_ranges.push(test_start..test_end);
    }
    if windows.is_empty() {
        return Err(bad_config("dataset is too short for one walk-forward window").into());
    }

    let chosen: Vec<&WalkForwardWindow> = windows.iter().filter(|w| w.choice.is_some()).collect();
    let train_rate = (!chosen.is_empty()).then(|| {
        chosen
            .iter()
            .map(|w| w.train_net_pnl / w.train.bar_count as f64)
            .sum::<f64>()
            / chosen.len() as f64
    });
    let test_bars: usize = chosen.iter().map(|w| w.test.bar_count).sum();
    let test_rate = chosen.iter().map(|w| w.test_net_pnl).sum::<f64>() / test_bars.max(1) as f64;
    let report = WalkForwardReport {
        oos_expectancy_bps: (!oos_trades.is_empty()).then(|| {
            let total: f64 = oos_trades.iter().map(|t: &SimulatedTrade| t.net_pnl).sum();
            bps(total / oos_trades.len() as f64, notional)
        }),
        positive_window_share: Some(
            windows.iter().filter(|w| w.test_net_pnl > 0.0).count() as f64 / windows.len() as f64,
        ),
        choice_change_rate: (windows.len() > 1).then(|| {
            windows
                .windows(2)
                .filter(|w| w[0].choice != w[1].choice)
                .count() as f64
                / (windows.len() - 1) as f64
        }),
        efficiency: train_rate.filter(|&r| r > 0.0).map(|r| test_rate / r),
        windows,
        oos_trades,
    };
    Ok((report, test_ranges))
}

/// Net PnL per UTC day with open positions valued at each day's close, so that a
/// position held for a week moves with the market on every one of those days.
/// Costs are spread evenly over the days the position was held.
fn daily_pnl(
    dataset: &ResearchDataset,
    notional: f64,
    trades: &[SimulatedTrade],
) -> BTreeMap<u64, f64> {
    let bars = &dataset.bars;
    let bar_ms = dataset.timeframe.to_milliseconds().max(1);
    let day_of = |index: usize| exit_instant(bars[index].time, bar_ms).saturating_sub(1) / DAY_MS;
    let mut days = BTreeMap::new();
    for trade in trades {
        let find = |time: UnixMs| bars.binary_search_by_key(&time, |bar| bar.time).ok();
        let (Some(entry), Some(exit)) = (find(trade.entry_time), find(trade.exit_time)) else {
            let day = exit_instant(trade.exit_time, bar_ms).saturating_sub(1) / DAY_MS;
            *days.entry(day).or_insert(0.0) += trade.net_pnl;
            continue;
        };
        let last_held = if left_at_open(trade, entry, exit) {
            exit - 1
        } else {
            exit
        };
        let mut marks: Vec<(u64, f64)> = Vec::new();
        for (index, bar) in bars.iter().enumerate().take(last_held + 1).skip(entry) {
            let (day, close) = (day_of(index), bar.close.to_f64());
            match marks.last_mut() {
                Some(last) if last.0 == day => last.1 = close,
                _ => marks.push((day, close)),
            }
        }
        let cost_per_day = trade.cost / marks.len() as f64;
        let units = direction_sign(trade.direction) * notional / trade.entry_price;
        let final_day = marks.len() - 1;
        let mut booked = 0.0;
        for (position, &(day, close)) in marks.iter().enumerate() {
            let total = if position == final_day {
                trade.gross_pnl
            } else {
                units * (close - trade.entry_price)
            };
            *days.entry(day).or_insert(0.0) += total - booked - cost_per_day;
            booked = total;
        }
    }
    days
}

/// Each strategy's daily PnL over the union day range, zeros filled.
fn aligned_daily(
    dataset: &ResearchDataset,
    notional: f64,
    strategies: &[&[SimulatedTrade]],
) -> (Vec<u64>, Vec<Vec<f64>>) {
    let maps: Vec<_> = strategies
        .iter()
        .map(|s| daily_pnl(dataset, notional, s))
        .collect();
    let first = maps.iter().filter_map(|m| m.keys().next()).min();
    let last = maps.iter().filter_map(|m| m.keys().next_back()).max();
    let days: Vec<u64> = match (first, last) {
        (Some(&first), Some(&last)) => (first..=last).collect(),
        _ => Vec::new(),
    };
    let series = maps
        .iter()
        .map(|m| {
            days.iter()
                .map(|d| m.get(d).copied().unwrap_or(0.0))
                .collect()
        })
        .collect();
    (days, series)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorrelationMatrix {
    pub days: usize,
    /// `values[i][j]`; `None` where either series has no variance.
    pub values: Vec<Vec<Option<f64>>>,
}

/// Pearson correlation of daily PnL between strategies.
pub fn trade_correlation(
    dataset: &ResearchDataset,
    notional: f64,
    strategies: &[&[SimulatedTrade]],
) -> CorrelationMatrix {
    let (days, series) = aligned_daily(dataset, notional, strategies);
    let values = series
        .iter()
        .enumerate()
        .map(|(i, a)| {
            series
                .iter()
                .enumerate()
                .map(|(j, b)| {
                    let value = stats::pearson(a, b)?;
                    Some(if i == j { 1.0 } else { value })
                })
                .collect()
        })
        .collect();
    CorrelationMatrix {
        days: days.len(),
        values,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PortfolioPoint {
    /// UTC midnight starting the day.
    pub day: UnixMs,
    pub pnl: f64,
    pub equity: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioReport {
    pub strategies: usize,
    pub total_net_pnl: f64,
    pub max_drawdown_abs: f64,
    pub max_drawdown_pct: f64,
    pub points: Vec<PortfolioPoint>,
}

/// Equal-weight combination: capital is split evenly, so each day's PnL is the
/// mean of the strategies' daily PnL.
pub fn portfolio(
    dataset: &ResearchDataset,
    notional: f64,
    strategies: &[&[SimulatedTrade]],
    initial_capital: f64,
) -> PortfolioReport {
    let (days, series) = aligned_daily(dataset, notional, strategies);
    let mut equity = initial_capital;
    let points: Vec<PortfolioPoint> = days
        .iter()
        .enumerate()
        .map(|(i, &day)| {
            let pnl = series.iter().map(|s| s[i]).sum::<f64>() / series.len() as f64;
            equity += pnl;
            PortfolioPoint {
                day: UnixMs::from_millis(day * DAY_MS),
                pnl,
                equity,
            }
        })
        .collect();
    let (max_drawdown_abs, max_drawdown_pct) =
        drawdown(points.iter().map(|p| p.pnl), initial_capital);
    PortfolioReport {
        strategies: strategies.len(),
        total_net_pnl: points.iter().map(|p| p.pnl).sum(),
        max_drawdown_abs,
        max_drawdown_pct,
        points,
    }
}

/// Fewest UTC days for a factor regression to be reported.
const MIN_FACTOR_DAYS: usize = 60;
/// Share of a family's settings that must be positive for a plateau.
const PLATEAU_SHARE: f64 = 0.6;
/// Most strategies in an equal-weight combination.
pub const MAX_MEMBERS: usize = 8;

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

/// Net basis points per trade, or `None` with no trades.
pub fn net_bps_per_trade(trades: &[SimulatedTrade], notional: f64) -> Option<f64> {
    finite((!trades.is_empty()).then(|| {
        bps(
            trades.iter().map(|t| t.net_pnl).sum::<f64>() / trades.len() as f64,
            notional,
        )
    }))
}

/// One UTC day of the factor regression.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FactorDay {
    /// Net return of the strategy that day in bps of notional; zero without a position.
    pub strategy_bps: f64,
    /// Close-to-close market return that day in bps.
    pub market_bps: f64,
    /// Realised volatility of the day before minus that of the day before it,
    /// in bps. Uses nothing from the day being explained.
    pub volatility_change_bps: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactorAnalysis {
    /// Days in the regression, zero-return days included.
    pub days: usize,
    pub alpha_bps_per_day: Option<f64>,
    pub alpha_t: Option<f64>,
    pub market_beta: Option<f64>,
    /// Return per 1 bp change in realised volatility.
    pub volatility_change_coefficient: Option<f64>,
    pub r_squared: Option<f64>,
}

impl FactorAnalysis {
    fn undefined(days: usize) -> Self {
        Self {
            days,
            alpha_bps_per_day: None,
            alpha_t: None,
            market_beta: None,
            volatility_change_coefficient: None,
            r_squared: None,
        }
    }
}

/// Daily strategy return on the market's return and the change in realised
/// volatility, with an intercept (alpha). Below 60 days every figure is `None`.
pub fn factor_analysis(days: &[FactorDay]) -> FactorAnalysis {
    if days.len() < MIN_FACTOR_DAYS {
        return FactorAnalysis::undefined(days.len());
    }
    let y: Vec<f64> = days.iter().map(|d| d.strategy_bps).collect();
    let market: Vec<f64> = days.iter().map(|d| d.market_bps).collect();
    let volatility: Vec<f64> = days.iter().map(|d| d.volatility_change_bps).collect();
    match stats::ols_with_intercept(&y, &[&market, &volatility]) {
        None => FactorAnalysis::undefined(days.len()),
        Some(fit) => FactorAnalysis {
            days: days.len(),
            alpha_bps_per_day: finite(Some(fit.intercept)),
            alpha_t: finite(fit.intercept_t),
            market_beta: finite(fit.slopes.first().copied()),
            volatility_change_coefficient: finite(fit.slopes.get(1).copied()),
            r_squared: finite(fit.r_squared),
        },
    }
}

/// Factor rows for every UTC day of `window`. Market and volatility use only
/// bars up to the day they describe, so nothing later leaks in.
fn factor_days(
    dataset: &ResearchDataset,
    window: TimeWindow,
    notional: f64,
    daily: &BTreeMap<u64, f64>,
) -> Vec<FactorDay> {
    let mut closes: BTreeMap<u64, f64> = BTreeMap::new();
    let mut squared_returns: BTreeMap<u64, f64> = BTreeMap::new();
    let mut previous: Option<f64> = None;
    for bar in dataset.bars.iter().take_while(|b| b.time <= window.end) {
        let close = bar.close.to_f64();
        let day = bar.time.as_u64() / DAY_MS;
        closes.insert(day, close);
        if let Some(prior) = previous.filter(|p| *p > 0.0 && close > 0.0) {
            *squared_returns.entry(day).or_insert(0.0) += (close / prior).ln().powi(2);
        }
        previous = Some(close);
    }
    let realised: BTreeMap<u64, f64> = squared_returns
        .iter()
        .map(|(&day, &sum)| (day, sum.sqrt() * 10_000.0))
        .collect();
    let first = window.start.as_u64() / DAY_MS;
    let last = window.end.as_u64() / DAY_MS;
    (first..=last)
        .filter_map(|day| {
            let prior = *closes.range(..day).next_back()?.1;
            let today = *closes.get(&day)?;
            let yesterday = realised.get(&day.checked_sub(1)?)?;
            let day_before = realised.get(&day.checked_sub(2)?)?;
            let strategy = daily.get(&day).copied().unwrap_or(0.0);
            (prior > 0.0).then(|| FactorDay {
                strategy_bps: strategy / notional * 10_000.0,
                market_bps: (today / prior - 1.0) * 10_000.0,
                volatility_change_bps: yesterday - day_before,
            })
        })
        .collect()
}

/// Factor analysis of one strategy's holdout trades, after costs and funding.
pub fn factors_of(
    dataset: &ResearchDataset,
    window: TimeWindow,
    notional: f64,
    trades: &[SimulatedTrade],
) -> FactorAnalysis {
    let daily = daily_pnl(dataset, notional, trades);
    factor_analysis(&factor_days(dataset, window, notional, &daily))
}

/// A strategy offered to the combination. Only its in-sample trades decide
/// whether it is a member; the holdout trades feed the figures afterwards.
#[derive(Debug, Clone)]
pub struct CombinationCandidate {
    pub label: String,
    /// False for strategies whose look-ahead check failed or did not run.
    pub eligible: bool,
    pub in_sample: Vec<SimulatedTrade>,
    /// Holdout trades with the same funding treatment as the rows.
    pub holdout: Vec<SimulatedTrade>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CombinationMember {
    pub label: String,
    pub in_sample_bps: Option<f64>,
    pub holdout_trades: usize,
    pub factors: FactorAnalysis,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairCorrelation {
    pub first: String,
    pub second: String,
    pub correlation: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Combination {
    pub members: Vec<CombinationMember>,
    pub correlation: CorrelationMatrix,
    pub highest_pair: Option<PairCorrelation>,
    /// Equal weight, holdout only.
    pub portfolio: PortfolioReport,
}

/// Indices of the members: eligible strategies with enough in-sample trades,
/// best in-sample result first, one per identical in-sample trade list, at most
/// [`MAX_MEMBERS`]. Reads in-sample trades only.
fn select_members(
    candidates: &[CombinationCandidate],
    notional: f64,
    min_trades: usize,
) -> Vec<usize> {
    let mut ranked: Vec<(usize, f64)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| c.eligible && c.in_sample.len() >= min_trades)
        .filter_map(|(i, c)| net_bps_per_trade(&c.in_sample, notional).map(|bps| (i, bps)))
        .collect();
    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| candidates[a.0].label.cmp(&candidates[b.0].label))
    });
    let mut chosen: Vec<usize> = Vec::new();
    for (index, _) in ranked {
        if chosen.len() == MAX_MEMBERS {
            break;
        }
        let same = chosen
            .iter()
            .any(|&j| candidates[j].in_sample == candidates[index].in_sample);
        if !same {
            chosen.push(index);
        }
    }
    chosen
}

fn highest_pair(labels: &[String], matrix: &CorrelationMatrix) -> Option<PairCorrelation> {
    let mut best: Option<PairCorrelation> = None;
    for (i, row) in matrix.values.iter().enumerate() {
        for (j, value) in row.iter().enumerate().skip(i + 1) {
            let Some(correlation) = finite(*value) else {
                continue;
            };
            if best.as_ref().is_none_or(|b| correlation > b.correlation) {
                best = Some(PairCorrelation {
                    first: labels[i].clone(),
                    second: labels[j].clone(),
                    correlation,
                });
            }
        }
    }
    best
}

/// The equal-weight combination of the members, or the reason there is none.
pub fn build_combination(
    dataset: &ResearchDataset,
    window: TimeWindow,
    notional: f64,
    capital: f64,
    min_trades: usize,
    candidates: &[CombinationCandidate],
) -> Result<Combination, String> {
    let chosen = select_members(candidates, notional, min_trades);
    if chosen.len() < 2 {
        return Err(format!(
            "Only {} strategy or strategies pass: a clean look-ahead check, at least {min_trades} in-sample trades, and different trades from the others. Two are needed.",
            chosen.len()
        ));
    }
    let labels: Vec<String> = chosen
        .iter()
        .map(|&i| candidates[i].label.clone())
        .collect();
    let holdout: Vec<&[SimulatedTrade]> = chosen
        .iter()
        .map(|&i| candidates[i].holdout.as_slice())
        .collect();
    let correlation = trade_correlation(dataset, notional, &holdout);
    let highest_pair = highest_pair(&labels, &correlation);
    let combined = portfolio(dataset, notional, &holdout, capital);
    let members = chosen
        .iter()
        .map(|&i| {
            let candidate = &candidates[i];
            CombinationMember {
                label: candidate.label.clone(),
                in_sample_bps: net_bps_per_trade(&candidate.in_sample, notional),
                holdout_trades: candidate.holdout.len(),
                factors: factors_of(dataset, window, notional, &candidate.holdout),
            }
        })
        .collect();
    Ok(Combination {
        members,
        correlation,
        highest_pair,
        portfolio: combined,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Stability {
    /// Median positive and most settings positive: a region that works.
    Plateau,
    /// Some setting is positive, but the family is not a region.
    IsolatedPeak,
    NoPositiveSettings,
}

impl Stability {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plateau => "plateau",
            Self::IsolatedPeak => "isolated peak",
            Self::NoPositiveSettings => "no positive settings",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FamilyStability {
    pub family: String,
    pub settings: usize,
    pub best_label: Option<String>,
    pub best_in_sample_bps: Option<f64>,
    pub median_in_sample_bps: Option<f64>,
    /// Share of all settings in the family that are positive, 0 to 1.
    pub positive_share: Option<f64>,
    pub verdict: Stability,
}

/// Classifies one family from its settings' in-sample net bps per trade. A
/// setting without trades counts as not positive.
pub fn family_stability(family: &str, settings: &[(String, Option<f64>)]) -> FamilyStability {
    let defined: Vec<(&str, f64)> = settings
        .iter()
        .filter_map(|(label, value)| finite(*value).map(|v| (label.as_str(), v)))
        .collect();
    let positive = defined.iter().filter(|(_, v)| *v > 0.0).count();
    let share = (!settings.is_empty()).then(|| positive as f64 / settings.len() as f64);
    let mut sorted: Vec<f64> = defined.iter().map(|(_, v)| *v).collect();
    sorted.sort_by(f64::total_cmp);
    let median = match sorted.len() {
        0 => None,
        n if n % 2 == 1 => Some(sorted[n / 2]),
        n => Some((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0),
    };
    let best = defined
        .iter()
        .copied()
        .reduce(|a, b| if b.1 > a.1 { b } else { a });
    let plateau = median.is_some_and(|m| m > 0.0) && share.is_some_and(|s| s >= PLATEAU_SHARE);
    let verdict = if plateau {
        Stability::Plateau
    } else if best.is_some_and(|(_, v)| v > 0.0) {
        Stability::IsolatedPeak
    } else {
        Stability::NoPositiveSettings
    };
    FamilyStability {
        family: family.to_owned(),
        settings: settings.len(),
        best_label: best.map(|(label, _)| label.to_owned()),
        best_in_sample_bps: best.map(|(_, v)| v),
        median_in_sample_bps: median,
        positive_share: share,
        verdict,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        CodeRevision, HoldoutSpec, MultipleTestCorrectionMethod, SplitMix64, StrategyParams,
        TradingCalendar,
    };
    use super::*;
    use exchange::{InstrumentId, Ticker, TickerInfo, Timeframe, adapter::Exchange};

    const START: u64 = 1_704_067_200_000; // 2024-01-01T00:00:00Z
    const HOUR: u64 = 3_600_000;
    const NOTIONAL: f64 = 10_000.0;
    const CAPITAL: f64 = 100_000.0;

    fn instrument() -> InstrumentId {
        InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ))
    }

    fn gauss(rng: &mut SplitMix64) -> f64 {
        let uniform = |r: &mut SplitMix64| (r.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
        let u = uniform(rng).max(1e-300);
        (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * uniform(rng)).cos()
    }

    /// Hourly bars whose log returns follow an AR(1) with coefficient `phi`.
    fn walk(seed: u64, count: usize, phi: f64) -> ResearchDataset {
        let mut rng = SplitMix64::new(seed);
        let (mut price, mut previous) = (1_000.0_f64, 0.0);
        let bars = (0..count)
            .map(|i| {
                let ret = phi * previous + 0.004 * gauss(&mut rng);
                previous = ret;
                let open = price;
                price *= ret.exp();
                let wick = 1.0 + 0.001 * gauss(&mut rng).abs();
                ResearchBar::new(
                    UnixMs::from_millis(START + i as u64 * HOUR),
                    open,
                    open.max(price) * wick,
                    open.min(price) / wick,
                    price,
                    1.0,
                )
            })
            .collect();
        ResearchDataset::new(instrument(), Timeframe::H1, bars).unwrap()
    }

    fn grid() -> Vec<StrategyParams> {
        let mut grid = Vec::new();
        for (lookback, hold_bars) in [(1, 1), (1, 3), (3, 3), (6, 6), (12, 12)] {
            grid.push(StrategyParams::MomentumBreakout {
                lookback,
                threshold_bps: 0.0,
                hold_bars,
            });
        }
        for (lookback, hold_bars) in [(10, 2), (20, 4), (50, 8)] {
            grid.push(StrategyParams::MeanReversionZScore {
                lookback,
                entry_z: 1.0,
                hold_bars,
            });
        }
        for (fast_period, slow_period) in [(5, 20), (10, 40)] {
            grid.push(StrategyParams::MovingAverageCrossover {
                fast_period,
                slow_period,
                hold_bars: 6,
            });
        }
        grid
    }

    fn run_config(costs: CostModel) -> ResearchRunConfig {
        ResearchRunConfig {
            run_id: "lab".to_owned(),
            instrument: instrument(),
            timeframe: Timeframe::H1,
            initial_capital: CAPITAL,
            position_notional: NOTIONAL,
            costs,
            calendar: TradingCalendar::crypto_24x7_utc(),
            holdout: HoldoutSpec::default(),
            seed: Some(1),
            code_revision: CodeRevision::current(),
            random_baseline_trials: 1,
            correction_method: MultipleTestCorrectionMethod::Bonferroni,
            alpha: 0.05,
            candidate_grid: grid(),
        }
    }

    fn trade(
        data: &ResearchDataset,
        entry: usize,
        exit: usize,
        direction: TradeDirection,
        costs: CostModel,
    ) -> SimulatedTrade {
        super::super::execute_trade(
            &data.bars[entry],
            &data.bars[exit],
            direction,
            exit - entry + 1,
            costs,
            NOTIONAL,
        )
    }

    fn input<'a>(
        dataset: &'a ResearchDataset,
        trades: &'a [SimulatedTrade],
        candidate_trades: &'a [Vec<SimulatedTrade>],
        costs: CostModel,
        funding: &'a [(UnixMs, f64)],
    ) -> LabInput<'a> {
        LabInput {
            dataset,
            trades,
            candidate_trades,
            costs,
            position_notional: NOTIONAL,
            initial_capital: CAPITAL,
            funding,
            seed: 11,
        }
    }

    fn quick() -> LabConfig {
        LabConfig {
            bootstrap_resamples: 300,
            mc_resamples: 100,
            ..LabConfig::default()
        }
    }

    fn report(input: &LabInput<'_>, config: &LabConfig) -> LabReport {
        build_lab_report(input, config, &mut || false).unwrap()
    }

    #[test]
    fn funding_replaces_the_constant_model_over_entry_exclusive_exit_inclusive() {
        let data = walk(1, 48, 0.0);
        let costs = CostModel::new(0.0, 0.0, 24.0, 0.0).unwrap();
        let trades = [
            trade(&data, 2, 5, TradeDirection::Long, costs),
            trade(&data, 10, 13, TradeDirection::Short, costs),
        ];
        let at = |hours: u64| UnixMs::from_millis(START + hours * HOUR);
        // Entry instants (2h, 10h) are excluded, exit instants (6h, 14h) count.
        let funding = [
            (at(2), 0.5),
            (at(4), 0.001),
            (at(6), 0.002),
            (at(7), 0.5),
            (at(10), 0.5),
            (at(14), 0.004),
        ];
        let result = report(
            &input(&data, &trades, &[], costs, &funding),
            &LabConfig {
                window_start: Some(at(0)),
                window_end: Some(at(47)),
                ..quick()
            },
        );
        let section = result.funding.unwrap();
        // Long pays 10000 * 0.003 = 30, short receives 10000 * (0.004 + 0.5 at
        // 14h only) -> the rate at its entry, 10h, is excluded.
        assert!((section.total_actual_funding - (30.0 - 40.0)).abs() < 1e-9);
        assert_eq!(section.events_used, 3);
        let gross: f64 = trades.iter().map(|t| t.gross_pnl).sum();
        assert!((result.basis.total_net_pnl - (gross + 10.0)).abs() < 1e-9);
        // Constant model: 24 bps/day over 3 hours is 3 per trade.
        let constant: f64 = trades.iter().map(|t| t.cost).sum();
        assert!((constant - 6.0).abs() < 1e-9);
    }

    #[test]
    fn cost_multipliers_and_break_even() {
        let data = walk(2, 48, 0.0);
        let costs = CostModel::new(4.0, 1.0, 0.0, 0.5).unwrap();
        let mut winner = trade(&data, 2, 5, TradeDirection::Long, costs);
        winner.entry_price = 100.0;
        winner.exit_price = 101.0;
        winner.gross_pnl = 100.0;
        winner.cost = costs.round_trip_cost(NOTIONAL, 10_100.0, 0);
        winner.net_pnl = winner.gross_pnl - winner.cost;
        let result = report(&input(&data, &[winner], &[], costs, &[]), &quick());
        let sensitivity = result.costs.unwrap();
        let cost = 20_100.0 * 5.0 / 10_000.0 + 0.5;
        for point in sensitivity.points {
            assert!((point.total_net_pnl - (100.0 - point.multiplier * cost)).abs() < 1e-9);
        }
        let break_even = sensitivity.break_even_bps_per_side.unwrap();
        assert!((break_even - 99.5 / 20_100.0 * 10_000.0).abs() < 1e-9);
        assert_eq!(result.verdict.verdict, Verdict::InsufficientEvidence);
    }

    #[test]
    fn labels_ignore_later_bars() {
        let data = walk(3, 400, 0.0);
        let mut changed = data.clone();
        for bar in &mut changed.bars[200..] {
            *bar = ResearchBar::new(bar.time, 5.0, 9.0, 4.0, 8.0, 1.0);
        }
        // The label at bar 200 is still decided by bars before it.
        let terciles = |bars: &[ResearchBar]| volatility_terciles(bars, 20, &mut || false).unwrap();
        assert_eq!(
            terciles(&data.bars)[..=200],
            terciles(&changed.bars)[..=200]
        );

        // The running order statistics agree with sorting the history each time.
        let closes: Vec<f64> = data.bars.iter().map(|b| b.close.to_f64()).collect();
        let mut history: Vec<f64> = Vec::new();
        let labels = terciles(&data.bars);
        for i in 21..data.bars.len() {
            let returns: Vec<f64> = closes[i - 21..i]
                .windows(2)
                .map(|w| w[1] / w[0] - 1.0)
                .collect();
            let value = stats::moments(&returns).unwrap().std;
            if history.len() >= 20 {
                history.sort_by(f64::total_cmp);
                let at = |num: usize| history[(history.len() - 1) * num / 3];
                let expected = u8::from(value > at(1)) + u8::from(value > at(2));
                assert_eq!(labels[i], expected, "bar {i}");
            }
            history.push(value);
        }
        assert_eq!(
            trend_labels(&data.bars, 50)[..=200],
            trend_labels(&changed.bars, 50)[..=200]
        );
    }

    #[test]
    fn funding_coverage_detects_missing_events() {
        let eight_hours = 8 * HOUR;
        let series: Vec<(UnixMs, f64)> = (0..10)
            .map(|i| (UnixMs::from_millis(START + i * eight_hours), 0.0001))
            .collect();
        let end = START + 9 * eight_hours;
        assert!(funding_covers(&series, START, end));
        assert!(!funding_covers(&series, START, end + 2 * eight_hours));
        assert!(!funding_covers(&series[2..], START, end));
        let mut gappy = series.clone();
        gappy.remove(5);
        assert!(!funding_covers(&gappy, START, end));
        // A short trade long after the last event is not covered.
        assert!(!funding_covers(&series, end + 20 * HOUR, end + 21 * HOUR));
    }

    #[test]
    fn uncovered_trades_keep_the_constant_charge_and_open_exits_skip_that_bar() {
        let data = walk(2, 48, 0.0);
        let costs = CostModel::new(0.0, 0.0, 10.0, 0.0).unwrap();
        let early = trade(&data, 2, 8, TradeDirection::Long, costs);
        let late = trade(&data, 40, 45, TradeDirection::Long, costs);
        // Events at 0h, 8h and 16h only.
        let series: Vec<(UnixMs, f64)> = (0..3)
            .map(|i| (UnixMs::from_millis(START + i * 8 * HOUR), 0.001))
            .collect();
        let funded = with_actual_funding(&data, &[early, late], costs, NOTIONAL, &series);
        assert!((funded[0].cost - 0.001 * NOTIONAL).abs() < 1e-9);
        assert_eq!(funded[1], late, "no data there: not free");

        // Exit bar 7 closes at 8h, when funding is due. Its open is at 7h.
        let at_close = trade(&data, 2, 7, TradeDirection::Long, costs);
        let mut at_open = at_close;
        at_open.hold_bars = 5;
        let funded = with_actual_funding(&data, &[at_close, at_open], costs, NOTIONAL, &series);
        assert!((funded[0].cost - 0.001 * NOTIONAL).abs() < 1e-9);
        assert!(funded[1].cost.abs() < 1e-9);
    }

    #[test]
    fn empty_trades_report_round_trips_and_cancels() {
        let data = walk(4, 200, 0.0);
        let empty = input(&data, &[], &[], CostModel::zero(), &[]);
        let result = report(&empty, &quick());
        assert_eq!(result.verdict.verdict, Verdict::InsufficientEvidence);
        assert_eq!(result.basis.net_expectancy_bps, None);

        let costs = CostModel::new(4.0, 1.0, 3.0, 0.0).unwrap();
        let candidates: Vec<Vec<SimulatedTrade>> = [3, 5]
            .iter()
            .map(|&hold| {
                (0..30)
                    .map(|i| trade(&data, 1 + i * 6, i * 6 + hold, TradeDirection::Long, costs))
                    .collect()
            })
            .collect();
        let full = input(&data, &candidates[0], &candidates, costs, &[]);
        let result = report(&full, &quick());
        assert_eq!(result.sharpe.period, ReturnPeriod::PerBar);
        assert!(result.pbo.is_some() && result.spa.is_some());
        assert!(result.signal_quality.is_some() && result.benchmark.is_some());
        let json = serde_json::to_string(&result).unwrap();
        let back: LabReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back.verdict, result.verdict);
        assert_eq!(back.basis.trade_count, 30);
        assert_eq!(report(&full, &quick()), result);

        let mut calls = 0;
        let cancelled = build_lab_report(&full, &quick(), &mut || {
            calls += 1;
            calls > 3
        });
        assert_eq!(cancelled, Err(ResearchError::Cancelled));
    }

    #[test]
    fn walk_forward_choices_ignore_later_bars() {
        let data = walk(5, 900, 0.1);
        let config = run_config(CostModel::new(2.0, 1.0, 0.0, 0.0).unwrap());
        for anchored in [false, true] {
            let spec = WalkForwardSpec {
                train_bars: 200,
                test_bars: 100,
                step_bars: 100,
                purge_bars: 5,
                anchored,
            };
            let base = walk_forward(&data, &config, &spec, &mut || false).unwrap();
            let mut changed = data.clone();
            for (i, bar) in changed.bars.iter_mut().enumerate().skip(505) {
                let price = 500.0 + (i % 13) as f64 * 20.0;
                *bar = ResearchBar::new(bar.time, price, price + 30.0, price - 30.0, price, 1.0);
            }
            let other = walk_forward(&changed, &config, &spec, &mut || false).unwrap();
            // Windows 0..=2 end their test by bar 505.
            assert_eq!(base.windows[..3], other.windows[..3]);
            let before = changed.bars[505].time;
            let early = |r: &WalkForwardReport| -> Vec<SimulatedTrade> {
                r.oos_trades
                    .iter()
                    .copied()
                    .filter(|t| t.exit_time < before)
                    .collect()
            };
            assert_eq!(early(&base), early(&other));
            assert_ne!(base.windows[3..], other.windows[3..]);
            assert_eq!(base.windows.len(), 6);
            assert!(base.choice_change_rate.is_some());
        }
    }

    /// Digest of the serialized reports captured before walk-forward windows were
    /// shared with signal files. Any change to `walk_forward` output breaks it.
    const WALK_FORWARD_GOLDEN: &str =
        "4f3f4e6d4f63df3dd67ef3c4806fea9814fce2e275a90f33377e9092b9399f3b";

    #[test]
    fn walk_forward_output_is_byte_identical() {
        let data = walk(5, 900, 0.1);
        let config = run_config(CostModel::new(2.0, 1.0, 0.0, 0.0).unwrap());
        let mut hasher = crate::replay::CanonicalHasher::new();
        for anchored in [false, true] {
            for purge_bars in [0, 5] {
                let spec = WalkForwardSpec {
                    train_bars: 200,
                    test_bars: 100,
                    step_bars: 100,
                    purge_bars,
                    anchored,
                };
                let report = walk_forward(&data, &config, &spec, &mut || false).unwrap();
                hasher.write_str(&serde_json::to_string(&report).unwrap());
            }
        }
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(digest, WALK_FORWARD_GOLDEN);
    }

    #[test]
    fn correlation_and_portfolio() {
        let data = walk(6, 24 * 10, 0.0);
        let zero = CostModel::zero();
        let longs: Vec<_> = (0..9)
            .map(|d| trade(&data, d * 24 + 1, d * 24 + 5, TradeDirection::Long, zero))
            .collect();
        let shorts: Vec<_> = (0..9)
            .map(|d| trade(&data, d * 24 + 1, d * 24 + 5, TradeDirection::Short, zero))
            .collect();
        let matrix = trade_correlation(&data, NOTIONAL, &[&longs, &shorts, &[]]);
        assert_eq!(matrix.values[0][0], Some(1.0));
        assert!((matrix.values[0][1].unwrap() + 1.0).abs() < 1e-12);
        assert_eq!(matrix.values[0][2], None);
        let combined = portfolio(&data, NOTIONAL, &[&longs, &shorts], CAPITAL);
        assert!(combined.total_net_pnl.abs() < 1e-9);
        assert_eq!(combined.points.len(), 9);
    }

    #[test]
    fn identical_strategies_correlate_at_one() {
        let data = walk(6, 24 * 10, 0.0);
        let zero = CostModel::zero();
        let longs: Vec<_> = (0..9)
            .map(|d| trade(&data, d * 24 + 1, d * 24 + 5, TradeDirection::Long, zero))
            .collect();
        let matrix = trade_correlation(&data, NOTIONAL, &[&longs, &longs]);
        assert!((matrix.values[0][1].unwrap() - 1.0).abs() < 1e-9);
        assert!((matrix.values[1][0].unwrap() - 1.0).abs() < 1e-9);
    }

    fn window_of(data: &ResearchDataset) -> TimeWindow {
        TimeWindow {
            start: data.bars[0].time,
            end: data.bars[data.bars.len() - 1].time,
            bar_count: data.bars.len(),
        }
    }

    fn strategy_trades(data: &ResearchDataset, offset: usize, hold: usize) -> Vec<SimulatedTrade> {
        (0..10)
            .map(|d| {
                trade(
                    data,
                    d * 24 + offset,
                    d * 24 + offset + hold,
                    TradeDirection::Long,
                    CostModel::zero(),
                )
            })
            .collect()
    }

    fn candidate(
        label: &str,
        eligible: bool,
        in_sample: Vec<SimulatedTrade>,
        holdout: Vec<SimulatedTrade>,
    ) -> CombinationCandidate {
        CombinationCandidate {
            label: label.to_owned(),
            eligible,
            in_sample,
            holdout,
        }
    }

    #[test]
    fn members_are_chosen_on_in_sample_results_only() {
        let data = walk(8, 24 * 12, 0.0);
        let window = window_of(&data);
        let (a, b, c) = (
            strategy_trades(&data, 1, 4),
            strategy_trades(&data, 2, 6),
            strategy_trades(&data, 3, 2),
        );
        let build = |holdouts: [Vec<SimulatedTrade>; 3]| {
            let [ha, hb, hc] = holdouts;
            let candidates = [
                candidate("A", true, a.clone(), ha),
                candidate("B", true, b.clone(), hb),
                candidate("C", true, c.clone(), hc),
            ];
            build_combination(&data, window, NOTIONAL, CAPITAL, 5, &candidates).unwrap()
        };
        let first = build([
            strategy_trades(&data, 5, 1),
            strategy_trades(&data, 6, 1),
            strategy_trades(&data, 7, 3),
        ]);
        // Holdout results that point the other way must not change the members.
        let second = build([
            strategy_trades(&data, 7, 3),
            strategy_trades(&data, 3, 9),
            strategy_trades(&data, 1, 1),
        ]);
        let labels = |c: &Combination| -> Vec<String> {
            c.members.iter().map(|m| m.label.clone()).collect()
        };
        assert_eq!(labels(&first), labels(&second));
        assert_eq!(first.members.len(), 3);
        let identical_in_sample = [
            candidate("X", true, a.clone(), a.clone()),
            candidate("Y", true, a.clone(), b.clone()),
        ];
        assert_eq!(
            build_combination(&data, window, NOTIONAL, CAPITAL, 5, &identical_in_sample),
            Err("Only 1 strategy or strategies pass: a clean look-ahead check, at least 5 in-sample trades, and different trades from the others. Two are needed.".to_owned())
        );
    }

    #[test]
    fn strategies_that_read_the_future_never_become_members() {
        let data = walk(9, 24 * 12, 0.0);
        let window = window_of(&data);
        // The flagged strategy has by far the best in-sample result.
        let mut best = strategy_trades(&data, 1, 4);
        for trade in &mut best {
            trade.net_pnl = 500.0;
        }
        let candidates = [
            candidate("Leaky", false, best, strategy_trades(&data, 1, 4)),
            candidate(
                "Honest",
                true,
                strategy_trades(&data, 2, 6),
                strategy_trades(&data, 2, 6),
            ),
            candidate(
                "Other",
                true,
                strategy_trades(&data, 3, 2),
                strategy_trades(&data, 3, 2),
            ),
        ];
        let combination =
            build_combination(&data, window, NOTIONAL, CAPITAL, 5, &candidates).unwrap();
        let labels: Vec<&str> = combination
            .members
            .iter()
            .map(|m| m.label.as_str())
            .collect();
        assert_eq!(labels, ["Honest", "Other"]);
        let alone = [candidates[0].clone(), candidates[1].clone()];
        assert!(build_combination(&data, window, NOTIONAL, CAPITAL, 5, &alone).is_err());
    }

    #[test]
    fn factor_regression_of_a_strategy_equal_to_the_market() {
        let mut rng = SplitMix64::new(21);
        let days: Vec<FactorDay> = (0..120)
            .map(|_| {
                let market = 100.0 * gauss(&mut rng);
                FactorDay {
                    strategy_bps: market + 0.01 * gauss(&mut rng),
                    market_bps: market,
                    volatility_change_bps: 5.0 * gauss(&mut rng),
                }
            })
            .collect();
        let fit = factor_analysis(&days);
        assert_eq!(fit.days, 120);
        assert!((fit.market_beta.unwrap() - 1.0).abs() < 0.01);
        assert!(fit.alpha_bps_per_day.unwrap().abs() < 0.01);
        assert!(fit.r_squared.unwrap() > 0.99);
    }

    #[test]
    fn factor_regression_recovers_a_planted_constant() {
        let mut rng = SplitMix64::new(22);
        let days: Vec<FactorDay> = (0..120)
            .map(|_| FactorDay {
                strategy_bps: 3.0 + 0.5 * gauss(&mut rng),
                market_bps: 100.0 * gauss(&mut rng),
                volatility_change_bps: 5.0 * gauss(&mut rng),
            })
            .collect();
        let fit = factor_analysis(&days);
        assert!((fit.alpha_bps_per_day.unwrap() - 3.0).abs() < 0.2);
        assert!(fit.alpha_t.unwrap() > 10.0);
        assert!(fit.market_beta.unwrap().abs() < 0.05);
    }

    #[test]
    fn factor_regression_needs_sixty_days() {
        let day = FactorDay {
            strategy_bps: 1.0,
            market_bps: 2.0,
            volatility_change_bps: 0.5,
        };
        let short = factor_analysis(&vec![day; 59]);
        assert_eq!(short.days, 59);
        assert_eq!(short.alpha_bps_per_day, None);
        assert_eq!(short.market_beta, None);
    }

    #[test]
    fn market_exposure_held_for_days_is_beta_and_not_alpha() {
        let data = walk(9, 24 * 200, 0.0);
        // Always long in ten-day holds: the exit bar of one trade is the bar
        // before the entry bar of the next.
        let trades: Vec<_> = (0..20)
            .map(|i| {
                trade(
                    &data,
                    i * 240,
                    i * 240 + 239,
                    TradeDirection::Long,
                    CostModel::zero(),
                )
            })
            .collect();
        let fit = factors_of(&data, window_of(&data), NOTIONAL, &trades);
        // Units are fixed at each entry, so beta drifts slightly around 1.
        assert!((fit.market_beta.unwrap() - 1.0).abs() < 0.15, "{fit:?}");
        assert!(fit.r_squared.unwrap() > 0.95, "{fit:?}");

        let total: f64 = daily_pnl(&data, NOTIONAL, &trades).values().sum();
        let net: f64 = trades.iter().map(|t| t.net_pnl).sum();
        assert!((total - net).abs() < 1e-6);
    }

    #[test]
    fn days_without_a_position_count_as_zero_return() {
        let data = walk(7, 24 * 90, 0.0);
        let fit = factors_of(&data, window_of(&data), NOTIONAL, &[]);
        assert!(fit.days >= 60, "days {}", fit.days);
        assert!(fit.alpha_bps_per_day.unwrap().abs() < 1e-9);
    }

    #[test]
    fn plateau_needs_a_positive_median_and_most_settings_positive() {
        let settings = |values: &[Option<f64>]| -> Vec<(String, Option<f64>)> {
            values
                .iter()
                .enumerate()
                .map(|(i, v)| (format!("s{i}"), *v))
                .collect()
        };
        let plateau = family_stability(
            "Momentum breakout",
            &settings(&[Some(5.0), Some(3.0), Some(4.0), Some(-1.0), Some(2.0)]),
        );
        assert_eq!(plateau.verdict, Stability::Plateau);
        assert_eq!(plateau.median_in_sample_bps, Some(3.0));
        assert_eq!(plateau.positive_share, Some(0.8));

        // Exactly 60% positive with a positive median is still a plateau.
        let boundary = family_stability(
            "Average crossover",
            &settings(&[Some(4.0), Some(3.0), Some(2.0), Some(-1.0), Some(-2.0)]),
        );
        assert_eq!(boundary.verdict, Stability::Plateau);

        let peak = family_stability(
            "Mean reversion",
            &settings(&[Some(9.0), Some(-2.0), Some(-3.0), Some(-1.0), Some(-4.0)]),
        );
        assert_eq!(peak.verdict, Stability::IsolatedPeak);
        assert_eq!(peak.best_label.as_deref(), Some("s0"));

        // Settings without trades count as not positive.
        let untraded = family_stability(
            "Order block",
            &settings(&[Some(5.0), None, None, None, Some(1.0)]),
        );
        assert_eq!(untraded.verdict, Stability::IsolatedPeak);

        let none = family_stability("Order block", &settings(&[Some(-1.0), Some(-2.0), None]));
        assert_eq!(none.verdict, Stability::NoPositiveSettings);
        assert_eq!(none.best_in_sample_bps, Some(-1.0));
        assert_eq!(family_stability("Order block", &[]).positive_share, None);
    }

    /// Momentum variants only: similar candidates give a low Sharpe variance
    /// across trials, so the deflation hurdle is at its most lenient.
    fn momentum_grid() -> Vec<StrategyParams> {
        [1, 2, 3, 4, 6, 8, 12, 16, 24, 32]
            .into_iter()
            .map(|lookback| StrategyParams::MomentumBreakout {
                lookback,
                threshold_bps: 0.0,
                hold_bars: 3,
            })
            .collect()
    }

    /// Runs every candidate on the last 70% of the data, then reports on the one
    /// with the best result there: the worst case of data snooping.
    fn snooped_verdict(seed: u64, phi: f64, grid: &[StrategyParams]) -> VerdictReport {
        let data = walk(seed, 24 * 100, phi);
        let start = data.bars.len() * 3 / 10;
        let candidates: Vec<Vec<SimulatedTrade>> = grid
            .iter()
            .map(|&params| {
                simulate_strategy_window_interruptible(
                    &data.bars,
                    start,
                    data.bars.len(),
                    params,
                    MetricScope::HoldoutOnly,
                    time_window(&data.bars[start..]),
                    CostModel::zero(),
                    CAPITAL,
                    NOTIONAL,
                    &mut || false,
                )
                .unwrap()
                .trades
            })
            .collect();
        let total = |t: &Vec<SimulatedTrade>| t.iter().map(|x| x.net_pnl).sum::<f64>();
        let best = candidates
            .iter()
            .max_by(|a, b| total(a).total_cmp(&total(b)))
            .unwrap();
        let config = LabConfig {
            window_start: Some(data.bars[start].time),
            window_end: Some(data.bars[data.bars.len() - 1].time),
            bootstrap_resamples: 400,
            mc_resamples: 20,
            ..LabConfig::default()
        };
        report(
            &input(&data, best, &candidates, CostModel::zero(), &[]),
            &config,
        )
        .verdict
    }

    /// Share of `seeds` datasets with autocorrelation `phi` that get a Pass.
    fn pass_rate(seeds: u64, phi: f64, grid: &[StrategyParams]) -> f64 {
        (0..seeds)
            .filter(|&s| snooped_verdict(1_000 + s, phi, grid).verdict == Verdict::Pass)
            .count() as f64
            / seeds as f64
    }

    #[test]
    fn verdict_rejects_noise_and_accepts_a_planted_edge() {
        for grid in [grid(), momentum_grid()] {
            let null = pass_rate(8, 0.0, &grid);
            assert!(null <= 0.13, "null pass rate {null}");
            let planted = pass_rate(8, 0.4, &grid);
            assert!(planted >= 0.75, "planted pass rate {planted}");
        }
    }

    #[test]
    #[ignore = "calibration run by hand: cargo test -- --ignored --nocapture"]
    fn calibration_rates() {
        for (name, grid) in [("mixed", grid()), ("momentum", momentum_grid())] {
            for phi in [0.0, 0.15, 0.25, 0.3, 0.4] {
                println!("{name} phi {phi}: pass {:.3}", pass_rate(500, phi, &grid));
            }
        }
    }
}
