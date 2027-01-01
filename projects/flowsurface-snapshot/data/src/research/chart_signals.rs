//! Chart order-flow signals measured as trades on a candle dataset.
//!
//! The signals come from the chart's own [`order_flow_overlay`], so this
//! measures what the chart shows. Each signal kind is a strategy: a signal
//! enters at the open of the next bar and exits at the close of the hold
//! period. Its results are compared with random entries that keep the same
//! number of trades, the same long and short counts, and non-overlapping holds.

use super::dataset_io::scanner_price_step;
use super::flow::FlowSeries;
use super::lab::LabConfig;
use super::stats::{
    BootstrapKind, ConfidenceInterval, StatsError, bootstrap_mean_ci, default_mean_block,
};
use super::{
    CostModel, MultipleTestCorrectionMethod, ResearchBar, ResearchDataset, ResearchError,
    SimulatedTrade, SplitMix64, TradeDirection, apply_multiple_test_correction,
    derive_baseline_seed, execute_trade,
};
use crate::aggr::time::MAX_BAR_HISTORY;
use crate::chart::Basis;
use crate::chart::kline::SeriesColor;
use crate::chart::kline::orderflow::{
    OrderFlowSignalConfig, OrderFlowSignalKind, order_flow_overlay,
};
use crate::chart::kline::series::KlineSeries;
use exchange::adapter::Exchange;
use exchange::unit::{PriceStep, Qty};
use exchange::{Kline, Ticker, TickerInfo, Timeframe, UnixMs, Volume};
use serde::Serialize;
use std::collections::BTreeMap;
use std::ops::Range;

/// Bars held per trade, counting the entry bar.
pub const HOLD_BARS: usize = 10;
/// Position size that trade results are measured on.
const NOTIONAL: f64 = 10_000.0;
/// Significance level for the Holm-corrected random-entry p-values.
const ALPHA: f64 = 0.05;
/// Fewest trades that get a bootstrap interval.
const CI_MIN_TRADES: usize = 2;
/// Bootstrap seeds are offset from the random-entry seeds by this many.
const CI_SEED_OFFSET: usize = 1_000;
/// Smallest quantity step of the dummy ticker, so that volumes are not rounded.
const MIN_QTY: f32 = 0.0001;

/// Verdict for one signal kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SignalVerdict {
    /// Needs row-level trades, which candles do not carry.
    NeedsTrades,
    /// Needs buy and sell volume on the candles or in the flow file.
    NeedsFlow,
    /// Fewer trades than the minimum.
    TooFewTrades,
    /// Not significant after correction, or not profitable.
    NoEdge,
    /// Significant after correction, profitable, and the interval is above zero.
    BeatsRandom,
}

impl SignalVerdict {
    pub const fn label(self) -> &'static str {
        match self {
            Self::NeedsTrades => "Needs trade data",
            Self::NeedsFlow => "Needs buy and sell volume",
            Self::TooFewTrades => "Too few trades",
            Self::NoEdge => "No edge shown",
            Self::BeatsRandom => "Beat random entries",
        }
    }
}

/// Results of one signal kind.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SignalRow {
    pub label: String,
    /// Signals of this kind on the dataset's bars.
    pub signals: usize,
    /// Signals that were taken as trades.
    pub trades: usize,
    pub win_rate: Option<f64>,
    pub random_win_rate: Option<f64>,
    /// Mean net basis points per trade.
    pub net_bps: Option<f64>,
    pub random_net_bps: Option<f64>,
    /// Lower bound of the mean net bps, the smaller of the iid and stationary bootstrap.
    pub ci_lower_bps: Option<f64>,
    /// Share of random trials whose mean net bps reaches this row's.
    pub random_p: Option<f64>,
    /// `random_p` after Holm correction over the kinds with trades.
    pub corrected_p: Option<f64>,
    pub verdict: SignalVerdict,
}

/// Results of measuring every chart signal kind on one dataset.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SignalStudy {
    pub hold_bars: usize,
    pub bars: usize,
    /// Candles with known buy and sell volume.
    pub flow_bars: usize,
    /// One row per [`OrderFlowSignalKind::ALL`], in the same order.
    pub rows: Vec<SignalRow>,
}

impl SignalStudy {
    /// How the signals were traded and what the data could not cover.
    pub fn summary(&self) -> String {
        let mut text = format!(
            "Each signal with its default settings is entered at the next candle's open and closed {} candles later, after costs. Random entries make as many longs and shorts in the same period.",
            self.hold_bars
        );
        if self.flow_bars == 0 {
            text.push_str(
                " No buy and sell volume was found, so the signals that need it were not measured.",
            );
        } else if self.flow_bars < self.bars {
            text.push_str(&format!(
                " Buy and sell volume covers {} of {} candles, so the signals that need it use only those.",
                self.flow_bars, self.bars
            ));
        }
        text
    }
}

/// Net basis points per direction for one entry bar, `None` when its hold
/// does not end on the bar grid.
#[derive(Debug, Clone, Copy)]
struct EntryNet {
    long: Option<f64>,
    short: Option<f64>,
}

/// What the trade and random-entry steps share.
struct Measure<'a> {
    bars: &'a [ResearchBar],
    nets: Vec<EntryNet>,
    costs: CostModel,
    step: u64,
    trials: usize,
    seed: u64,
}

struct RandomStats {
    win_rate: Option<f64>,
    net_bps: Option<f64>,
    p: f64,
}

/// Measures every chart signal kind on `dataset`, with `flow` as the optional
/// buy and sell volume of each candle.
pub fn measure_chart_signals(
    dataset: &ResearchDataset,
    flow: Option<&FlowSeries>,
    costs: CostModel,
    min_trades: usize,
    trials: usize,
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<SignalStudy, ResearchError> {
    let bars = &dataset.bars;
    let step = dataset.timeframe.to_milliseconds();
    let splits = flow_splits(bars, flow);
    let flow_bars = splits.iter().flatten().count();

    let by_kind = signals_by_kind(dataset, &splits, MAX_BAR_HISTORY);

    let measure = Measure {
        bars,
        nets: entry_nets(bars, step, costs),
        costs,
        step,
        trials,
        seed,
    };
    let candidates = flow_candidates(&splits);
    let mut rows = Vec::with_capacity(by_kind.len());
    for (index, kind) in OrderFlowSignalKind::ALL.into_iter().enumerate() {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        let row = match unmeasured(kind, flow_bars) {
            Some(verdict) => unmeasured_row(kind, verdict),
            None => {
                let range = if needs_flow(kind) {
                    candidates.unwrap_or((0, 0))
                } else {
                    (0, bars.len())
                };
                measure_kind(&measure, index, &by_kind[index], range, should_cancel)?
            }
        };
        rows.push(row);
    }

    // Holm correction over the kinds that took trades.
    let measured: Vec<usize> = (0..rows.len()).filter(|&i| rows[i].trades > 0).collect();
    let raw: Vec<f64> = measured
        .iter()
        .map(|&i| rows[i].random_p.unwrap_or(1.0))
        .collect();
    let corrected =
        apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::HolmBonferroni);
    for (&i, p) in measured.iter().zip(corrected) {
        rows[i].corrected_p = Some(p);
    }
    for (index, row) in rows.iter_mut().enumerate() {
        if unmeasured(OrderFlowSignalKind::ALL[index], flow_bars).is_none() {
            row.verdict = verdict_for(row, min_trades);
        }
    }

    Ok(SignalStudy {
        hold_bars: HOLD_BARS,
        bars: bars.len(),
        flow_bars,
        rows,
    })
}

/// Signals per kind as (dataset position, goes long).
///
/// A chart series keeps its latest `series_bars` candles only, so a longer
/// dataset is read in pieces. Each piece starts early enough to hold the
/// lookback and the whole previous session that its first signals read.
fn signals_by_kind(
    dataset: &ResearchDataset,
    splits: &[Option<(f64, f64)>],
    series_bars: usize,
) -> Vec<Vec<(usize, bool)>> {
    let bars = &dataset.bars;
    let config = chart_config();
    let two_days = 2 * Timeframe::D1.to_milliseconds() / dataset.timeframe.to_milliseconds();
    // Bars of a few seconds do not fit two days, and have no value area either.
    let warm_up = (two_days as usize + 2 * usize::from(config.lookback)).min(series_bars / 2);
    let piece = (series_bars - warm_up).max(1);

    let mut by_kind = vec![Vec::new(); OrderFlowSignalKind::ALL.len()];
    for start in (0..bars.len()).step_by(piece) {
        let end = (start + piece).min(bars.len());
        let from = start.saturating_sub(warm_up);
        let series = candle_series(dataset, splits, from..end);
        let count = series.point_count();
        for signal in order_flow_overlay(&series, 0..count, count, &config).signals {
            let position = series
                .time_at_index(signal.index)
                .and_then(|time| position_of(bars, time))
                .filter(|&position| position >= start);
            if let Some((kind, position)) = kind_index(signal.kind).zip(position) {
                by_kind[kind].push((position, signal.favours_buyers()));
            }
        }
    }
    by_kind
}

fn chart_config() -> OrderFlowSignalConfig {
    OrderFlowSignalConfig {
        show: true,
        unfinished_auction: false,
        zones: false,
        ..Default::default()
    }
}

fn kind_index(kind: OrderFlowSignalKind) -> Option<usize> {
    OrderFlowSignalKind::ALL.iter().position(|&k| k == kind)
}

/// Signals that need row-level trades or delta, as verdicts that need data.
fn unmeasured(kind: OrderFlowSignalKind, flow_bars: usize) -> Option<SignalVerdict> {
    if matches!(
        kind,
        OrderFlowSignalKind::UnfinishedAuction | OrderFlowSignalKind::Exhaustion
    ) {
        Some(SignalVerdict::NeedsTrades)
    } else if needs_flow(kind) && flow_bars == 0 {
        Some(SignalVerdict::NeedsFlow)
    } else {
        None
    }
}

fn needs_flow(kind: OrderFlowSignalKind) -> bool {
    matches!(
        kind,
        OrderFlowSignalKind::Absorption
            | OrderFlowSignalKind::DeltaDivergence
            | OrderFlowSignalKind::DeltaClimax
            | OrderFlowSignalKind::TrappedTraders
            | OrderFlowSignalKind::Initiative
            | OrderFlowSignalKind::Responsive
            | OrderFlowSignalKind::DeltaReversal
    )
}

fn unmeasured_row(kind: OrderFlowSignalKind, verdict: SignalVerdict) -> SignalRow {
    SignalRow {
        label: kind.label().to_owned(),
        signals: 0,
        trades: 0,
        win_rate: None,
        random_win_rate: None,
        net_bps: None,
        random_net_bps: None,
        ci_lower_bps: None,
        random_p: None,
        corrected_p: None,
        verdict,
    }
}

fn verdict_for(row: &SignalRow, min_trades: usize) -> SignalVerdict {
    if row.trades < min_trades {
        return SignalVerdict::TooFewTrades;
    }
    let beats = row.corrected_p.is_some_and(|p| p < ALPHA)
        && row.net_bps.is_some_and(|bps| bps > 0.0)
        && row.ci_lower_bps.is_some_and(|lower| lower > 0.0);
    if beats {
        SignalVerdict::BeatsRandom
    } else {
        SignalVerdict::NoEdge
    }
}

/// Buy and sell volume of each candle from the flow, when it has some.
fn flow_splits(bars: &[ResearchBar], flow: Option<&FlowSeries>) -> Vec<Option<(f64, f64)>> {
    let Some(flow) = flow else {
        return vec![None; bars.len()];
    };
    let flow_bars = flow.bars();
    bars.iter()
        .map(|bar| {
            let index = flow_bars
                .binary_search_by_key(&bar.time.as_u64(), |f| f.time.as_u64())
                .ok()?;
            let f = flow_bars[index];
            (f.buy + f.sell > 0.0).then_some((f.buy, f.sell))
        })
        .collect()
}

/// Entry bars for delta kinds: from the bar after the first candle with flow,
/// up to the bar after the last one, so each signal candle has flow.
fn flow_candidates(splits: &[Option<(f64, f64)>]) -> Option<(usize, usize)> {
    let first = splits.iter().position(Option::is_some)?;
    let last = splits.iter().rposition(Option::is_some)?;
    let len = splits.len();
    Some(((first + 1).min(len), (last + 2).min(len)))
}

fn candle_series(
    dataset: &ResearchDataset,
    splits: &[Option<(f64, f64)>],
    range: Range<usize>,
) -> KlineSeries {
    let tick = scanner_price_step(dataset);
    let ticker_info = TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        tick as f32,
        MIN_QTY,
        None,
    );
    let step = PriceStep::from(ticker_info.min_ticksize);
    let basis = Basis::Time(dataset.timeframe);
    let mut series = KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, step);
    let klines: Vec<Kline> = dataset.bars[range.clone()]
        .iter()
        .zip(&splits[range])
        .map(|(bar, split)| Kline {
            time: bar.time,
            open: bar.open,
            high: bar.high,
            low: bar.low,
            close: bar.close,
            volume: volume_of(bar.volume, *split),
        })
        .collect();
    series.insert_klines(&klines, basis);
    series
}

/// Splits the candle's own volume by the flow's buy share, so that the total
/// stays exact.
fn volume_of(total: Qty, split: Option<(f64, f64)>) -> Volume {
    match split {
        Some((buy, sell)) => {
            let buy_units = (total.units as f64 * buy / (buy + sell)).round() as i64;
            Volume::BuySell(
                Qty::from_units(buy_units),
                Qty::from_units(total.units - buy_units),
            )
        }
        None => Volume::TotalOnly(total),
    }
}

fn position_of(bars: &[ResearchBar], time: UnixMs) -> Option<usize> {
    bars.binary_search_by_key(&time.as_u64(), |bar| bar.time.as_u64())
        .ok()
}

/// Whether the hold that starts at `entry` ends exactly `HOLD_BARS - 1` steps later.
fn exit_on_grid(bars: &[ResearchBar], entry: usize, step: u64) -> bool {
    let Some(first) = bars.get(entry) else {
        return false;
    };
    bars.get(entry + HOLD_BARS - 1).is_some_and(|exit| {
        exit.time.as_u64() == first.time.as_u64() + (HOLD_BARS as u64 - 1) * step
    })
}

fn net_bps(trade: &SimulatedTrade) -> f64 {
    trade.net_pnl / NOTIONAL * 10_000.0
}

fn entry_nets(bars: &[ResearchBar], step: u64, costs: CostModel) -> Vec<EntryNet> {
    (0..bars.len())
        .map(|entry| {
            if !exit_on_grid(bars, entry, step) {
                return EntryNet {
                    long: None,
                    short: None,
                };
            }
            let net = |direction| {
                let trade = execute_trade(
                    &bars[entry],
                    &bars[entry + HOLD_BARS - 1],
                    direction,
                    HOLD_BARS,
                    costs,
                    NOTIONAL,
                );
                net_bps(&trade)
            };
            EntryNet {
                long: Some(net(TradeDirection::Long)),
                short: Some(net(TradeDirection::Short)),
            }
        })
        .collect()
}

/// The trade a signal at `pos` takes, if its entry bar follows it with no gap
/// and the hold ends on the grid.
fn signal_trade(m: &Measure<'_>, pos: usize, direction: TradeDirection) -> Option<SimulatedTrade> {
    let entry = pos + 1;
    let entry_bar = m.bars.get(entry)?;
    if entry_bar.time.as_u64() != m.bars[pos].time.as_u64() + m.step {
        return None;
    }
    if !exit_on_grid(m.bars, entry, m.step) {
        return None;
    }
    Some(execute_trade(
        entry_bar,
        &m.bars[entry + HOLD_BARS - 1],
        direction,
        HOLD_BARS,
        m.costs,
        NOTIONAL,
    ))
}

/// The trades of one kind. A bar with both directions of the kind is skipped,
/// and a new trade waits until the previous exit bar.
fn take_trades(m: &Measure<'_>, signals: &[(usize, bool)]) -> Vec<SimulatedTrade> {
    let mut by_bar: BTreeMap<usize, (bool, bool)> = BTreeMap::new();
    for &(pos, long) in signals {
        let seen = by_bar.entry(pos).or_default();
        if long {
            seen.0 = true;
        } else {
            seen.1 = true;
        }
    }

    let mut trades = Vec::new();
    let mut free_from = 0;
    for (&pos, &(long, short)) in &by_bar {
        if (long && short) || pos < free_from {
            continue;
        }
        let direction = if long {
            TradeDirection::Long
        } else {
            TradeDirection::Short
        };
        if let Some(trade) = signal_trade(m, pos, direction) {
            // The exit bar is the entry plus HOLD_BARS - 1, and entry is pos + 1.
            free_from = pos + HOLD_BARS;
            trades.push(trade);
        }
    }
    trades
}

fn measure_kind(
    m: &Measure<'_>,
    index: usize,
    signals: &[(usize, bool)],
    range: (usize, usize),
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<SignalRow, ResearchError> {
    let trades = take_trades(m, signals);
    let mut row = SignalRow {
        label: OrderFlowSignalKind::ALL[index].label().to_owned(),
        signals: signals.len(),
        trades: trades.len(),
        win_rate: None,
        random_win_rate: None,
        net_bps: None,
        random_net_bps: None,
        ci_lower_bps: None,
        random_p: None,
        corrected_p: None,
        verdict: SignalVerdict::NoEdge,
    };
    if trades.is_empty() {
        return Ok(row);
    }

    let bps: Vec<f64> = trades.iter().map(net_bps).collect();
    let count = bps.len();
    let longs = trades
        .iter()
        .filter(|t| t.direction == TradeDirection::Long)
        .count();
    let wins = bps.iter().filter(|&&b| b > 0.0).count();
    let mean = bps.iter().sum::<f64>() / count as f64;
    row.win_rate = Some(wins as f64 / count as f64);
    row.net_bps = Some(mean);
    if count >= CI_MIN_TRADES {
        let seed = derive_baseline_seed(m.seed, CI_SEED_OFFSET + index);
        row.ci_lower_bps = ci_lower(&bps, seed, should_cancel)?;
    }

    let random = random_baseline(m, index, (longs, count - longs), range, mean, should_cancel)?;
    row.random_win_rate = random.win_rate;
    row.random_net_bps = random.net_bps;
    row.random_p = Some(random.p);
    Ok(row)
}

/// Random entries with the same trade count and direction mix, drawn as
/// non-overlapping holds within `range`.
fn random_baseline(
    m: &Measure<'_>,
    index: usize,
    (longs, shorts): (usize, usize),
    (lo, hi): (usize, usize),
    signal_net: f64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<RandomStats, ResearchError> {
    let n = hi.saturating_sub(lo);
    // The largest trade count that fits in the range, with the longs first.
    let k = (longs + shorts).min(n / HOLD_BARS);
    let k_long = longs.min(k);
    if k == 0 {
        return Ok(RandomStats {
            win_rate: None,
            net_bps: None,
            p: 1.0,
        });
    }

    let mut rng = SplitMix64::new(derive_baseline_seed(m.seed, index));
    let mut is_long: Vec<bool> = (0..k).map(|i| i < k_long).collect();
    let mut starts = vec![0usize; k];
    let mut win_sum = 0.0;
    let mut net_sum = 0.0;
    let mut counted = 0usize;
    let mut at_least = 0usize;

    for _ in 0..m.trials {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        // k sorted values in 0..=(n - k * HOLD_BARS) become k non-overlapping starts.
        let mut values: Vec<usize> = (0..k)
            .map(|_| rng.gen_range_usize(n - k * HOLD_BARS + 1))
            .collect();
        values.sort_unstable();
        for (i, value) in values.iter().enumerate() {
            starts[i] = value + i * HOLD_BARS;
        }
        for i in (1..k).rev() {
            let j = rng.gen_range_usize(i + 1);
            is_long.swap(i, j);
        }

        // Slots whose hold is off the grid are skipped.
        let mut wins = 0usize;
        let mut sum = 0.0;
        let mut valid = 0usize;
        for (i, &start) in starts.iter().enumerate() {
            let entry = lo + start;
            let net = if is_long[i] {
                m.nets[entry].long
            } else {
                m.nets[entry].short
            };
            if let Some(net) = net {
                valid += 1;
                sum += net;
                wins += usize::from(net > 0.0);
            }
        }
        if valid > 0 {
            let mean = sum / valid as f64;
            counted += 1;
            win_sum += wins as f64 / valid as f64;
            net_sum += mean;
            at_least += usize::from(mean >= signal_net);
        }
    }

    let p = (1 + at_least) as f64 / (m.trials + 1) as f64;
    let (win_rate, net_bps) = if counted == 0 {
        (None, None)
    } else {
        (
            Some(win_sum / counted as f64),
            Some(net_sum / counted as f64),
        )
    };
    Ok(RandomStats {
        win_rate,
        net_bps,
        p,
    })
}

/// Lower bound of the mean net bps: the smaller of the iid and the stationary bootstrap.
fn ci_lower(
    values: &[f64],
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Option<f64>, ResearchError> {
    let defaults = LabConfig::default();
    let iid = interval_lower(bootstrap_mean_ci(
        values,
        BootstrapKind::Iid,
        defaults.bootstrap_resamples,
        defaults.ci_level,
        seed,
        should_cancel,
    ))?;
    let mean_block = default_mean_block(values.len());
    let stationary = interval_lower(bootstrap_mean_ci(
        values,
        BootstrapKind::Stationary { mean_block },
        defaults.bootstrap_resamples,
        defaults.ci_level,
        seed,
        should_cancel,
    ))?;
    Ok(iid.zip(stationary).map(|(a, b)| a.min(b)))
}

fn interval_lower(
    result: Result<ConfidenceInterval, StatsError>,
) -> Result<Option<f64>, ResearchError> {
    match result {
        Ok(ci) => Ok(Some(ci.lower)),
        Err(StatsError::Cancelled) => Err(ResearchError::Cancelled),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::InstrumentId;
    use std::path::PathBuf;

    const START: u64 = 1_767_225_600_000;
    const STEP: u64 = 900_000;

    /// Open, high, low, close, volume.
    type Candle = (f64, f64, f64, f64, f64);

    fn instrument() -> InstrumentId {
        InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.01,
            0.0001,
            None,
        ))
    }

    fn costs() -> CostModel {
        CostModel::new(2.0, 1.0, 0.0, 0.0).unwrap()
    }

    /// Candles on 15 minute bars; `gap` leaves out one bar and keeps the times.
    fn dataset(candles: &[Candle], gap: Option<usize>) -> ResearchDataset {
        let bars = candles
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(*i) != gap)
            .map(|(i, &(o, h, l, c, v))| {
                ResearchBar::new(UnixMs::new(START + i as u64 * STEP), o, h, l, c, v)
            })
            .collect();
        ResearchDataset::new(instrument(), Timeframe::M15, bars).unwrap()
    }

    fn uniform(rng: &mut SplitMix64) -> f64 {
        (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn walk(len: usize, seed: u64) -> Vec<Candle> {
        let mut rng = SplitMix64::new(seed);
        let mut close = 100.0;
        (0..len)
            .map(|_| {
                let open = close;
                close = open * (1.0 + 0.004 * (uniform(&mut rng) - 0.5));
                let high = open.max(close) + 0.01 + 0.001 * uniform(&mut rng);
                let low = open.min(close) - 0.01 - 0.001 * uniform(&mut rng);
                (open, high, low, close, 50.0 + 100.0 * uniform(&mut rng))
            })
            .collect()
    }

    /// A sweep of the low at every bar 20 of each 40, then ten bars up by one
    /// each. The low of bar t rises with t, so the window minimum is its oldest bar.
    fn planted(len: usize) -> Vec<Candle> {
        let mut prev_close = 0.0;
        (0..len)
            .map(|t| {
                let base = 100.0 + 0.01 * t as f64;
                let (o, h, l, c) = match t % 40 {
                    20 => {
                        let level = 100.0 + 0.01 * (t - 20) as f64;
                        (level + 0.3, level + 1.0, level - 0.5, level + 0.3)
                    }
                    21..=30 => (
                        prev_close,
                        prev_close + 1.1,
                        prev_close - 0.1,
                        prev_close + 1.0,
                    ),
                    _ => (base + 0.5, base + 1.0, base, base + 0.5),
                };
                prev_close = c;
                (o, h, l, c, 100.0)
            })
            .collect()
    }

    fn row(study: &SignalStudy, kind: OrderFlowSignalKind) -> &SignalRow {
        &study.rows[kind_index(kind).unwrap()]
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("chart-signals-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes buy volume for each candle as a Binance kline CSV, and loads it.
    fn load_buys(temp: &Temp, candles: &[Candle], share: &[f64]) -> FlowSeries {
        let csv: String = candles
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let t = START + i as u64 * STEP;
                format!("{t},1,1,1,1,{},{t},1,1,{},1,0\n", c.4, c.4 * share[i])
            })
            .collect();
        let dir = temp.0.join("dumps");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("BTCUSDT-15m.csv");
        std::fs::write(&path, csv).unwrap();
        crate::research::flow::load_flow(&path, "BTCUSDT", Timeframe::M15).unwrap()
    }

    #[test]
    fn random_walk_with_random_flow_beats_nothing() {
        let candles = walk(3000, 11);
        let mut rng = SplitMix64::new(5);
        let share: Vec<f64> = (0..candles.len()).map(|_| uniform(&mut rng)).collect();
        let temp = Temp::new("walk");
        let flow = load_buys(&temp, &candles, &share);
        let ds = dataset(&candles, None);

        let study =
            measure_chart_signals(&ds, Some(&flow), costs(), 30, 200, 7, &mut || false).unwrap();

        assert_eq!(study.flow_bars, 3000);
        assert_eq!(study.rows.len(), OrderFlowSignalKind::ALL.len());
        for row in &study.rows {
            assert_ne!(row.verdict, SignalVerdict::BeatsRandom, "{}", row.label);
            assert!(row.trades <= row.signals, "{}", row.label);
        }
    }

    #[test]
    fn signals_read_in_pieces_equal_those_read_at_once() {
        let candles = walk(3000, 11);
        let mut rng = SplitMix64::new(5);
        let share: Vec<f64> = (0..candles.len()).map(|_| uniform(&mut rng)).collect();
        let temp = Temp::new("pieces");
        let flow = load_buys(&temp, &candles, &share);
        let ds = dataset(&candles, None);
        let splits = flow_splits(&ds.bars, Some(&flow));

        let whole = signals_by_kind(&ds, &splits, MAX_BAR_HISTORY);

        let initiative = kind_index(OrderFlowSignalKind::Initiative).unwrap();
        assert!(!whole[initiative].is_empty());
        assert_eq!(signals_by_kind(&ds, &splits, 700), whole);
    }

    #[test]
    fn candles_beyond_one_chart_series_are_measured() {
        let len = MAX_BAR_HISTORY + 2000;
        let ds = dataset(&planted(len), None);

        let found = signals_by_kind(&ds, &vec![None; len], MAX_BAR_HISTORY);

        let sweeps = &found[kind_index(OrderFlowSignalKind::Sweep).unwrap()];
        assert_eq!(sweeps.len(), len / 40);
        assert_eq!(sweeps[0].0, 20);
    }

    #[test]
    fn planted_sweep_edge_beats_random_entries() {
        let ds = dataset(&planted(1600), None);

        let study =
            measure_chart_signals(&ds, None, CostModel::zero(), 10, 200, 3, &mut || false).unwrap();

        let sweep = row(&study, OrderFlowSignalKind::Sweep);
        assert_eq!(sweep.trades, 40);
        assert!(sweep.net_bps.unwrap() > 0.0);
        assert_eq!(sweep.verdict, SignalVerdict::BeatsRandom);
    }

    #[test]
    fn without_flow_delta_kinds_need_flow() {
        let ds = dataset(&walk(3000, 12), None);

        let study = measure_chart_signals(&ds, None, costs(), 30, 50, 4, &mut || false).unwrap();

        assert_eq!(study.flow_bars, 0);
        for kind in [
            OrderFlowSignalKind::Absorption,
            OrderFlowSignalKind::DeltaDivergence,
            OrderFlowSignalKind::DeltaClimax,
            OrderFlowSignalKind::TrappedTraders,
            OrderFlowSignalKind::Initiative,
            OrderFlowSignalKind::Responsive,
            OrderFlowSignalKind::DeltaReversal,
        ] {
            let found = row(&study, kind);
            assert_eq!(found.verdict, SignalVerdict::NeedsFlow, "{}", found.label);
            assert_eq!(found.trades, 0);
            assert_eq!(found.win_rate, None);
        }
        assert_eq!(
            row(&study, OrderFlowSignalKind::Exhaustion).verdict,
            SignalVerdict::NeedsTrades
        );
        assert_eq!(
            row(&study, OrderFlowSignalKind::UnfinishedAuction).verdict,
            SignalVerdict::NeedsTrades
        );
        let sweep = row(&study, OrderFlowSignalKind::Sweep);
        assert!(sweep.signals > 0);
        assert!(!matches!(
            sweep.verdict,
            SignalVerdict::NeedsFlow | SignalVerdict::NeedsTrades
        ));
    }

    #[test]
    fn signal_followed_by_a_gap_takes_no_trade() {
        let candles = planted(31);

        let gapped = measure_chart_signals(
            &dataset(&candles, Some(21)),
            None,
            CostModel::zero(),
            1,
            20,
            1,
            &mut || false,
        )
        .unwrap();
        let whole = measure_chart_signals(
            &dataset(&candles, None),
            None,
            CostModel::zero(),
            1,
            20,
            1,
            &mut || false,
        )
        .unwrap();

        let gapped_sweep = row(&gapped, OrderFlowSignalKind::Sweep);
        assert_eq!(gapped_sweep.signals, 1);
        assert_eq!(gapped_sweep.trades, 0);
        assert_eq!(row(&whole, OrderFlowSignalKind::Sweep).trades, 1);
    }

    #[test]
    fn single_trade_fills_at_open_and_exits_at_close_with_costs() {
        let candles = planted(31);
        let costs = CostModel::new(10.0, 5.0, 0.0, 0.0).unwrap();

        let study =
            measure_chart_signals(&dataset(&candles, None), None, costs, 1, 20, 1, &mut || {
                false
            })
            .unwrap();

        let sweep = row(&study, OrderFlowSignalKind::Sweep);
        assert_eq!(sweep.signals, 1);
        assert_eq!(sweep.trades, 1);
        let entry = candles[21].0;
        let exit = candles[30].3;
        let units = NOTIONAL / entry;
        let gross = (exit - entry) * units;
        let cost = costs.round_trip_cost(NOTIONAL, exit * units, (HOLD_BARS as u64 - 1) * STEP);
        assert!((sweep.net_bps.unwrap() - (gross - cost)).abs() < 1e-4);
        assert_eq!(sweep.win_rate, Some(1.0));
        assert_eq!(sweep.ci_lower_bps, None);
    }

    #[test]
    fn same_seed_gives_same_study() {
        let ds = dataset(&walk(1500, 21), None);
        let run = |seed| measure_chart_signals(&ds, None, costs(), 20, 100, seed, &mut || false);

        assert_eq!(run(9).unwrap(), run(9).unwrap());
    }

    #[test]
    fn cancel_returns_cancelled() {
        let ds = dataset(&walk(500, 2), None);

        let err = measure_chart_signals(&ds, None, costs(), 1, 10, 1, &mut || true).unwrap_err();

        assert_eq!(err, ResearchError::Cancelled);
    }

    #[test]
    fn empty_dataset_measures_nothing() {
        let ds = ResearchDataset {
            instrument: instrument(),
            timeframe: Timeframe::M15,
            bars: Vec::new(),
        };

        let study = measure_chart_signals(&ds, None, costs(), 1, 10, 1, &mut || false).unwrap();

        assert_eq!(study.bars, 0);
        assert!(study.rows.iter().all(|r| r.trades == 0));
    }
}
