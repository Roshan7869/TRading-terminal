//! Order-flow signals read from closed bars.
//!
//! Every signal is a candidate inferred from executed trades and bar prices,
//! not an observed intention. A signal uses its own bar and earlier bars only,
//! so it never changes once its bar has closed. The one exception among signals is
//! [`OrderFlowSignalKind::UnfinishedAuction`], which is listed only until price
//! trades beyond it.

mod value_area;
mod zones;

pub(crate) use value_area::ValueAreaCache;
pub use zones::{OrderFlowZone, ZoneState};

use super::series::{KlineSeries, KlineSeriesPoint};
use super::studies::volume_profile::VolumeProfileAnchor;
use exchange::{UnixMs, unit::Price};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// Smallest part of a bar's volume that must be net aggression before the bar
/// can be called absorbed.
const ABSORPTION_MIN_DELTA_RATIO: f64 = 0.2;
/// Largest volume of an exhausted extreme row, relative to the bar's mean row.
const EXHAUSTION_MAX_ROW_RATIO: f64 = 0.1;
/// Rows a bar needs before one of them can be called thin.
const EXHAUSTION_MIN_ROWS: usize = 4;
/// Bars between a swept extreme and the sweep, so that two neighbouring bars
/// overlapping by a tick are not a sweep.
const SWEEP_MIN_BAR_DISTANCE: usize = 3;
/// Received trades must add up to the bar's volume within this tolerance.
/// A bar whose trades were only partly received supports no row-level signal.
const TRADE_COVERAGE_TOLERANCE: f64 = 0.05;
/// Standard deviations above the mean that make volume or delta a climax.
const CLIMAX_DEVIATIONS: f64 = 3.0;
/// Smallest part of a bar's volume that counts as aggression in its direction.
const AGGRESSION_MIN_DELTA_RATIO: f64 = 0.2;
/// Closed bars within which a breakout can fail.
const BREAKOUT_FAILURE_BARS: usize = 3;
/// Earlier bars whose common delta sign a reversal flips.
const REVERSAL_BARS: usize = 3;
/// Bars needed beyond the lookback by the signals that read a breakout.
const EXTRA_HISTORY: usize = BREAKOUT_FAILURE_BARS + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OrderFlowSignalConfig {
    pub show: bool,
    pub unfinished_auction: bool,
    pub absorption: bool,
    pub exhaustion: bool,
    pub sweep: bool,
    pub delta_divergence: bool,
    pub volume_climax: bool,
    pub delta_climax: bool,
    pub trapped_traders: bool,
    pub failed_breakout: bool,
    pub acceptance: bool,
    pub initiative: bool,
    pub responsive: bool,
    pub delta_reversal: bool,
    /// Absorption and exhaustion zones drawn to the right of their bar.
    pub zones: bool,
    /// Number of earlier bars that define averages and recent extremes.
    pub lookback: u16,
    /// Absorption: least volume, as a percentage of the average bar.
    pub min_volume_percent: u16,
    /// Absorption: largest range, as a percentage of the average bar.
    pub max_range_percent: u16,
}

impl Default for OrderFlowSignalConfig {
    fn default() -> Self {
        Self {
            show: false,
            unfinished_auction: true,
            absorption: true,
            exhaustion: true,
            sweep: true,
            delta_divergence: true,
            volume_climax: true,
            delta_climax: true,
            trapped_traders: true,
            failed_breakout: true,
            acceptance: true,
            initiative: true,
            responsive: true,
            delta_reversal: true,
            zones: true,
            lookback: 20,
            min_volume_percent: 150,
            max_range_percent: 50,
        }
    }
}

impl OrderFlowSignalConfig {
    pub fn is_enabled(&self, kind: OrderFlowSignalKind) -> bool {
        match kind {
            OrderFlowSignalKind::UnfinishedAuction => self.unfinished_auction,
            OrderFlowSignalKind::Absorption => self.absorption,
            OrderFlowSignalKind::Exhaustion => self.exhaustion,
            OrderFlowSignalKind::Sweep => self.sweep,
            OrderFlowSignalKind::DeltaDivergence => self.delta_divergence,
            OrderFlowSignalKind::VolumeClimax => self.volume_climax,
            OrderFlowSignalKind::DeltaClimax => self.delta_climax,
            OrderFlowSignalKind::TrappedTraders => self.trapped_traders,
            OrderFlowSignalKind::FailedBreakout => self.failed_breakout,
            OrderFlowSignalKind::Acceptance => self.acceptance,
            OrderFlowSignalKind::Initiative => self.initiative,
            OrderFlowSignalKind::Responsive => self.responsive,
            OrderFlowSignalKind::DeltaReversal => self.delta_reversal,
        }
    }

    pub fn with_enabled(mut self, kind: OrderFlowSignalKind, enabled: bool) -> Self {
        match kind {
            OrderFlowSignalKind::UnfinishedAuction => self.unfinished_auction = enabled,
            OrderFlowSignalKind::Absorption => self.absorption = enabled,
            OrderFlowSignalKind::Exhaustion => self.exhaustion = enabled,
            OrderFlowSignalKind::Sweep => self.sweep = enabled,
            OrderFlowSignalKind::DeltaDivergence => self.delta_divergence = enabled,
            OrderFlowSignalKind::VolumeClimax => self.volume_climax = enabled,
            OrderFlowSignalKind::DeltaClimax => self.delta_climax = enabled,
            OrderFlowSignalKind::TrappedTraders => self.trapped_traders = enabled,
            OrderFlowSignalKind::FailedBreakout => self.failed_breakout = enabled,
            OrderFlowSignalKind::Acceptance => self.acceptance = enabled,
            OrderFlowSignalKind::Initiative => self.initiative = enabled,
            OrderFlowSignalKind::Responsive => self.responsive = enabled,
            OrderFlowSignalKind::DeltaReversal => self.delta_reversal = enabled,
        }
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OrderFlowSignalKind {
    /// Both sides traded at the bar's extreme row, and price has not traded
    /// beyond it since.
    UnfinishedAuction,
    /// Heavy one-sided aggression in a bar that hardly moved.
    Absorption,
    /// A new extreme printed by one side only, on very little volume.
    Exhaustion,
    /// Price traded beyond an earlier extreme and closed back inside it.
    Sweep,
    /// A new price extreme without a new extreme in cumulative delta.
    DeltaDivergence,
    /// Outsized volume at a new extreme, closing in the other half of the bar.
    VolumeClimax,
    /// Outsized delta pushing into a new extreme.
    DeltaClimax,
    /// Aggression at a new extreme, undone by the next close. Inferred.
    TrappedTraders,
    /// A close beyond an extreme, taken back within a few bars.
    FailedBreakout,
    /// A second close in a row beyond an earlier extreme.
    Acceptance,
    /// Aggression away from the previous session's value area.
    Initiative,
    /// Aggression back toward the previous session's value area.
    Responsive,
    /// Delta turning against several bars of one sign, larger than each.
    DeltaReversal,
}

impl OrderFlowSignalKind {
    pub const ALL: [Self; 13] = [
        Self::UnfinishedAuction,
        Self::Absorption,
        Self::Exhaustion,
        Self::Sweep,
        Self::DeltaDivergence,
        Self::VolumeClimax,
        Self::DeltaClimax,
        Self::TrappedTraders,
        Self::FailedBreakout,
        Self::Acceptance,
        Self::Initiative,
        Self::Responsive,
        Self::DeltaReversal,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::UnfinishedAuction => "Unfinished auction",
            Self::Absorption => "Absorption",
            Self::Exhaustion => "Exhaustion",
            Self::Sweep => "Liquidity sweep",
            Self::DeltaDivergence => "Delta divergence",
            Self::VolumeClimax => "Volume climax",
            Self::DeltaClimax => "Delta climax",
            Self::TrappedTraders => "Trapped traders (candidate)",
            Self::FailedBreakout => "Failed breakout",
            Self::Acceptance => "Acceptance",
            Self::Initiative => "Initiative activity",
            Self::Responsive => "Responsive activity",
            Self::DeltaReversal => "Delta reversal",
        }
    }

    /// Short form for the chart, where a column is only a few letters wide.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::UnfinishedAuction => "UA",
            Self::Absorption => "ABS",
            Self::Exhaustion => "EXH",
            Self::Sweep => "SWP",
            Self::DeltaDivergence => "DIV",
            Self::VolumeClimax => "VC",
            Self::DeltaClimax => "DC",
            Self::TrappedTraders => "TRP",
            Self::FailedBreakout => "FBO",
            Self::Acceptance => "ACC",
            Self::Initiative => "INI",
            Self::Responsive => "RSP",
            Self::DeltaReversal => "DRV",
        }
    }
}

/// The end of the bar that a signal belongs to. Signals at a high lean against
/// buyers or show selling; signals at a low lean against sellers or show buying.
/// [`OrderFlowSignalKind::Acceptance`] is the exception: it goes with its side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BarEdge {
    High,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderFlowSignal {
    pub index: usize,
    pub kind: OrderFlowSignalKind,
    pub edge: BarEdge,
}

impl OrderFlowSignal {
    /// Whether the signal reads as bullish. Acceptance above an extreme is
    /// buyers holding it; every other signal at a high reads against them.
    pub fn favours_buyers(&self) -> bool {
        (self.edge == BarEdge::Low) != (self.kind == OrderFlowSignalKind::Acceptance)
    }
}

/// Volume traded at one footprint row.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct RowFlow {
    buy: f64,
    sell: f64,
}

/// Outermost footprint rows of a bar whose trades were fully received.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RowProfile {
    top: RowFlow,
    bottom: RowFlow,
    rows: usize,
    mean_row_volume: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct BarFlow {
    high: Price,
    low: Price,
    close: Price,
    volume: f64,
    /// `None` when the aggressor side of part of the volume is not known.
    delta: Option<f64>,
    profile: Option<RowProfile>,
    /// High and low of the previous session's value area.
    value_area: Option<(Price, Price)>,
}

/// Whether the received trades make up the bar's volume.
fn has_full_trades(point: &KlineSeriesPoint<'_>) -> bool {
    let summary = point.bar_delta_summary();
    let volume = point.kline.volume.total().to_f64();
    summary.event_count > 0
        && !summary.incomplete
        && (summary.total_qty.to_f64() - volume).abs() <= volume * TRADE_COVERAGE_TOLERANCE
}

impl BarFlow {
    fn from_point(series: &KlineSeries, point: KlineSeriesPoint<'_>) -> Self {
        let summary = point.bar_delta_summary();
        let volume = point.kline.volume.total().to_f64();
        let traded = summary.total_qty.to_f64();
        let covered = has_full_trades(&point);

        let kline_delta = point
            .kline
            .volume
            .buy_sell()
            .filter(|_| point.kline.volume.unknown_qty().units == 0)
            .map(|(buy, sell)| buy.to_f64() - sell.to_f64());
        let delta = if covered {
            Some(summary.delta.to_f64())
        } else {
            kline_delta
        };

        let step = series.tick_size();
        let row = |price: Price| {
            let group = point.footprint.trades.get(&price.round_to_step(step))?;
            Some(RowFlow {
                buy: group.buy_qty.to_f64(),
                sell: group.sell_qty.to_f64(),
            })
        };
        let rows = point.footprint.trades.len();
        let profile = covered
            .then(|| {
                Some(RowProfile {
                    top: row(point.kline.high)?,
                    bottom: row(point.kline.low)?,
                    rows,
                    mean_row_volume: traded / rows as f64,
                })
            })
            .flatten();

        Self {
            high: point.kline.high,
            low: point.kline.low,
            close: point.kline.close,
            volume,
            delta,
            profile,
            value_area: None,
        }
    }

    fn range(&self) -> f64 {
        self.high.to_f64() - self.low.to_f64()
    }
}

/// What the chart draws for a range of bars.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OrderFlowOverlay {
    /// Signals of the visible bars, ordered by bar.
    pub signals: Vec<OrderFlowSignal>,
    /// Absorption and exhaustion zones that reach into the visible bars.
    pub zones: Vec<OrderFlowZone>,
}

/// Signals and zones of the bars in `visible`.
///
/// Only the first `closed_count` bars are closed; a forming bar produces no
/// signal and moves no zone, but its price does settle earlier unfinished
/// auctions. Footprint rows follow the chart's price grouping, so signals about
/// the outermost row describe the rows shown on screen.
pub fn order_flow_overlay(
    series: &KlineSeries,
    visible: Range<usize>,
    closed_count: usize,
    config: &OrderFlowSignalConfig,
) -> OrderFlowOverlay {
    let closed = closed_count.min(series.point_count());
    if visible.start >= visible.end.min(closed) {
        return OrderFlowOverlay::default();
    }

    // A zone starting before the view can reach into it, and one starting at
    // its right edge can be confirmed just past it.
    let start = if config.zones {
        visible.start.saturating_sub(zones::EXPIRY_BARS)
    } else {
        visible.start
    };
    let end = visible.end.saturating_add(EXTRA_HISTORY + 1).min(closed);
    let first = start.saturating_sub(usize::from(config.lookback) + EXTRA_HISTORY);

    let wants_value = config.initiative || config.responsive;
    let mut session: Option<(UnixMs, Option<(Price, Price)>)> = None;
    let bars: Vec<BarFlow> = (first..end)
        .filter_map(|index| series.point_at(index))
        .map(|point| {
            let mut bar = BarFlow::from_point(series, point);
            if wants_value {
                let day = VolumeProfileAnchor::Session.floor(point.kline.time);
                bar.value_area = match session {
                    Some((cached, area)) if cached == day => area,
                    _ => {
                        let area = value_area::previous_value_area(series, point.kline.time);
                        session = Some((day, area));
                        area
                    }
                };
            }
            bar
        })
        .collect();
    if bars.len() != end - first {
        return OrderFlowOverlay::default();
    }

    let later_extremes = config
        .unfinished_auction
        .then(|| {
            (end..series.point_count())
                .filter_map(|index| series.point_at(index))
                .map(|point| (point.kline.high, point.kline.low))
                .reduce(|(high, low), next| (high.max(next.0), low.min(next.1)))
        })
        .flatten();

    let mut signals = signals_in(&bars, start - first, later_extremes, config);
    let mut zones = if config.zones {
        zones::zones_in(&bars, &signals)
    } else {
        Vec::new()
    };
    for zone in &mut zones {
        zone.origin += first;
        zone.confirmed_at = zone.confirmed_at.map(|index| index + first);
        zone.end = zone.end.map(|index| index + first);
    }
    zones.retain(|zone| {
        zone.origin < visible.end && zone.end.is_none_or(|index| index >= visible.start)
    });
    for signal in &mut signals {
        signal.index += first;
    }
    signals.retain(|signal| visible.contains(&signal.index));

    OrderFlowOverlay { signals, zones }
}

/// `later_extremes` is the high and low reached after the last of `bars`.
fn signals_in(
    bars: &[BarFlow],
    start: usize,
    later_extremes: Option<(Price, Price)>,
    config: &OrderFlowSignalConfig,
) -> Vec<OrderFlowSignal> {
    let mut signals = Vec::new();
    for index in start..bars.len() {
        for kind in OrderFlowSignalKind::ALL {
            if kind == OrderFlowSignalKind::UnfinishedAuction || !config.is_enabled(kind) {
                continue;
            }
            // Averages and extremes over a shorter window would mean
            // something else, so the first bars have no signal.
            let Some(window_start) = index.checked_sub(usize::from(config.lookback.max(1))) else {
                continue;
            };
            let window = &bars[window_start..index];
            let bar = &bars[index];
            for edge in [BarEdge::High, BarEdge::Low] {
                let found = match kind {
                    OrderFlowSignalKind::Absorption => is_absorption(bar, window, edge, config),
                    OrderFlowSignalKind::Exhaustion => is_exhaustion(bar, window, edge),
                    OrderFlowSignalKind::Sweep => is_sweep(bar, window, edge),
                    OrderFlowSignalKind::DeltaDivergence => is_delta_divergence(bar, window, edge),
                    OrderFlowSignalKind::VolumeClimax => is_volume_climax(bar, window, edge),
                    OrderFlowSignalKind::DeltaClimax => is_delta_climax(bar, window, edge),
                    OrderFlowSignalKind::TrappedTraders => {
                        is_trapped(bars, index, window.len(), edge)
                    }
                    OrderFlowSignalKind::FailedBreakout => {
                        is_failed_breakout(bars, index, window.len(), edge)
                    }
                    OrderFlowSignalKind::Acceptance => {
                        is_acceptance(bars, index, window.len(), edge)
                    }
                    OrderFlowSignalKind::Initiative => is_value_activity(bar, window, edge, true),
                    OrderFlowSignalKind::Responsive => is_value_activity(bar, window, edge, false),
                    OrderFlowSignalKind::DeltaReversal => is_delta_reversal(bar, window, edge),
                    OrderFlowSignalKind::UnfinishedAuction => false,
                };
                if found {
                    signals.push(OrderFlowSignal { index, kind, edge });
                }
            }
        }
    }

    if config.unfinished_auction {
        let (mut later_high, mut later_low) = later_extremes.unzip();
        for (index, bar) in bars.iter().enumerate().skip(start).rev() {
            if let Some(profile) = bar.profile {
                let both_sides = |row: RowFlow| row.buy > 0.0 && row.sell > 0.0;
                let mut push = |edge| {
                    signals.push(OrderFlowSignal {
                        index,
                        kind: OrderFlowSignalKind::UnfinishedAuction,
                        edge,
                    });
                };
                if both_sides(profile.top) && later_high.is_none_or(|high| high <= bar.high) {
                    push(BarEdge::High);
                }
                if both_sides(profile.bottom) && later_low.is_none_or(|low| low >= bar.low) {
                    push(BarEdge::Low);
                }
            }
            later_high = Some(later_high.map_or(bar.high, |high| high.max(bar.high)));
            later_low = Some(later_low.map_or(bar.low, |low| low.min(bar.low)));
        }
    }

    signals.sort_by_key(|signal| (signal.index, signal.edge, signal.kind));
    signals
}

fn is_absorption(
    bar: &BarFlow,
    window: &[BarFlow],
    edge: BarEdge,
    config: &OrderFlowSignalConfig,
) -> bool {
    let Some(delta) = bar.delta else {
        return false;
    };
    // Buying is absorbed at the high of a bar, selling at its low.
    let aggression = match edge {
        BarEdge::High => delta,
        BarEdge::Low => -delta,
    };
    let mean =
        |value: fn(&BarFlow) -> f64| window.iter().map(value).sum::<f64>() / window.len() as f64;
    let mean_volume = mean(|bar| bar.volume);
    let mean_range = mean(BarFlow::range);

    mean_volume > 0.0
        && mean_range > 0.0
        && bar.volume >= mean_volume * f64::from(config.min_volume_percent) / 100.0
        && bar.range() <= mean_range * f64::from(config.max_range_percent) / 100.0
        && aggression >= bar.volume * ABSORPTION_MIN_DELTA_RATIO
}

fn is_exhaustion(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    let Some(profile) = bar.profile else {
        return false;
    };
    let (own, opposite) = match edge {
        BarEdge::High => (profile.top.buy, profile.top.sell),
        BarEdge::Low => (profile.bottom.sell, profile.bottom.buy),
    };
    makes_new_extreme(bar, window, edge)
        && profile.rows >= EXHAUSTION_MIN_ROWS
        && opposite == 0.0
        && own > 0.0
        && own <= profile.mean_row_volume * EXHAUSTION_MAX_ROW_RATIO
}

fn is_sweep(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    let (level_index, level) = window_extreme(window, edge);
    let closed_back = match edge {
        BarEdge::High => bar.close < level,
        BarEdge::Low => bar.close > level,
    };
    closed_back
        && makes_new_extreme(bar, window, edge)
        && window.len() - level_index >= SWEEP_MIN_BAR_DISTANCE
}

fn is_delta_divergence(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    if !makes_new_extreme(bar, window, edge) {
        return false;
    }
    let (level_index, _) = window_extreme(window, edge);
    // Change in cumulative delta since the bar that set the earlier extreme.
    // One bar with unknown delta makes that change unknown.
    let Some(change) = window[level_index + 1..]
        .iter()
        .chain(std::iter::once(bar))
        .map(|bar| bar.delta)
        .sum::<Option<f64>>()
    else {
        return false;
    };
    match edge {
        BarEdge::High => change < 0.0,
        BarEdge::Low => change > 0.0,
    }
}

/// Whether `value` is at least [`CLIMAX_DEVIATIONS`] above the mean of `values`
/// and strictly above it, so a flat window has no climax at its own level.
fn is_outlier(value: f64, values: impl Iterator<Item = f64> + Clone) -> bool {
    let count = values.clone().count() as f64;
    let mean = values.clone().sum::<f64>() / count;
    let variance = values.map(|other| (other - mean).powi(2)).sum::<f64>() / count;
    value > mean && value >= mean + CLIMAX_DEVIATIONS * variance.sqrt()
}

fn is_volume_climax(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    let twice_close = i128::from(bar.close.units) * 2;
    let ends = i128::from(bar.high.units) + i128::from(bar.low.units);
    let rejected = match edge {
        BarEdge::High => twice_close < ends,
        BarEdge::Low => twice_close > ends,
    };
    rejected
        && makes_new_extreme(bar, window, edge)
        && is_outlier(bar.volume, window.iter().map(|bar| bar.volume))
}

fn is_delta_climax(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    let Some(delta) = bar.delta else {
        return false;
    };
    let with_move = match edge {
        BarEdge::High => delta > 0.0,
        BarEdge::Low => delta < 0.0,
    };
    with_move
        && makes_new_extreme(bar, window, edge)
        && window.iter().all(|bar| bar.delta.is_some())
        && is_outlier(
            delta.abs(),
            window.iter().filter_map(|bar| bar.delta).map(f64::abs),
        )
}

/// Net aggression toward `edge`, if it is a large enough part of the bar.
fn has_aggression(bar: &BarFlow, edge: BarEdge) -> bool {
    let toward = |delta: f64| match edge {
        BarEdge::High => delta,
        BarEdge::Low => -delta,
    };
    bar.volume > 0.0
        && bar
            .delta
            .is_some_and(|delta| toward(delta) >= bar.volume * AGGRESSION_MIN_DELTA_RATIO)
}

fn is_trapped(bars: &[BarFlow], index: usize, lookback: usize, edge: BarEdge) -> bool {
    let Some(previous_index) = index.checked_sub(1) else {
        return false;
    };
    let Some(window_start) = previous_index.checked_sub(lookback) else {
        return false;
    };
    let previous = &bars[previous_index];
    let reversed = match edge {
        BarEdge::High => bars[index].close < previous.low,
        BarEdge::Low => bars[index].close > previous.high,
    };
    reversed
        && has_aggression(previous, edge)
        && makes_new_extreme(previous, &bars[window_start..previous_index], edge)
}

fn closes_beyond(bar: &BarFlow, level: Price, edge: BarEdge) -> bool {
    match edge {
        BarEdge::High => bar.close > level,
        BarEdge::Low => bar.close < level,
    }
}

/// The lookback extreme that bar `index` closed beyond, if it did.
fn breakout_level(bars: &[BarFlow], index: usize, lookback: usize, edge: BarEdge) -> Option<Price> {
    let window_start = index.checked_sub(lookback)?;
    let (_, level) = window_extreme(&bars[window_start..index], edge);
    closes_beyond(&bars[index], level, edge).then_some(level)
}

/// The level of a breakout that begins at `index`: the bar before it did not
/// itself close beyond its own lookback extreme.
fn breakout_start(bars: &[BarFlow], index: usize, lookback: usize, edge: BarEdge) -> Option<Price> {
    let previous = index
        .checked_sub(1)
        .filter(|&previous| previous >= lookback)?;
    if breakout_level(bars, previous, lookback, edge).is_some() {
        return None;
    }
    breakout_level(bars, index, lookback, edge)
}

fn is_failed_breakout(bars: &[BarFlow], index: usize, lookback: usize, edge: BarEdge) -> bool {
    let inside = |bar: &BarFlow, level: Price| match edge {
        BarEdge::High => bar.close < level,
        BarEdge::Low => bar.close > level,
    };
    (index.saturating_sub(BREAKOUT_FAILURE_BARS)..index).any(|start| {
        breakout_start(bars, start, lookback, edge).is_some_and(|level| {
            inside(&bars[index], level)
                && !bars[start + 1..index].iter().any(|bar| inside(bar, level))
        })
    })
}

fn is_acceptance(bars: &[BarFlow], index: usize, lookback: usize, edge: BarEdge) -> bool {
    index
        .checked_sub(1)
        .and_then(|start| breakout_start(bars, start, lookback, edge))
        .is_some_and(|level| closes_beyond(&bars[index], level, edge))
}

/// Buying is marked at the low of its bar and selling at the high. Buying above
/// value or selling below it is initiative; the opposite is responsive.
fn is_value_activity(bar: &BarFlow, window: &[BarFlow], edge: BarEdge, initiative: bool) -> bool {
    let Some((value_high, value_low)) = bar.value_area else {
        return false;
    };
    let aggressor = match edge {
        BarEdge::Low => BarEdge::High,
        BarEdge::High => BarEdge::Low,
    };
    let above = match edge {
        BarEdge::Low => initiative,
        BarEdge::High => !initiative,
    };
    let outside = if above {
        bar.close > value_high
    } else {
        bar.close < value_low
    };
    let mean_volume = window.iter().map(|bar| bar.volume).sum::<f64>() / window.len() as f64;
    outside && bar.volume > mean_volume && has_aggression(bar, aggressor)
}

/// Delta turning negative is marked at the high, turning positive at the low.
fn is_delta_reversal(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    let toward = match edge {
        BarEdge::High => -1.0,
        BarEdge::Low => 1.0,
    };
    let Some(delta) = bar.delta.map(|delta| delta * toward) else {
        return false;
    };
    let Some(earlier) = window.len().checked_sub(REVERSAL_BARS) else {
        return false;
    };
    delta > 0.0
        && window[earlier..].iter().all(|bar| {
            bar.delta
                .is_some_and(|other| other * toward < 0.0 && delta > other.abs())
        })
}

fn makes_new_extreme(bar: &BarFlow, window: &[BarFlow], edge: BarEdge) -> bool {
    let (_, level) = window_extreme(window, edge);
    match edge {
        BarEdge::High => bar.high > level,
        BarEdge::Low => bar.low < level,
    }
}

/// The extreme of a non-empty window and the latest bar that reached it.
fn window_extreme(window: &[BarFlow], edge: BarEdge) -> (usize, Price) {
    let mut extreme = (0, edge_price(&window[0], edge));
    for (index, bar) in window.iter().enumerate().skip(1) {
        let price = edge_price(bar, edge);
        let reaches = match edge {
            BarEdge::High => price >= extreme.1,
            BarEdge::Low => price <= extreme.1,
        };
        if reaches {
            extreme = (index, price);
        }
    }
    extreme
}

fn edge_price(bar: &BarFlow, edge: BarEdge) -> Price {
    match edge {
        BarEdge::High => bar.high,
        BarEdge::Low => bar.low,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::Basis;
    use crate::chart::kline::SeriesColor;
    use exchange::unit::{PriceStep, qty::Qty};
    use exchange::{Kline, Ticker, TickerInfo, Timeframe, Volume, adapter::Exchange};

    const HIGH: BarEdge = BarEdge::High;
    const LOW: BarEdge = BarEdge::Low;

    fn bar(high: f64, low: f64, close: f64, volume: f64, delta: f64) -> BarFlow {
        BarFlow {
            high: Price::from_f64(high),
            low: Price::from_f64(low),
            close: Price::from_f64(close),
            volume,
            delta: Some(delta),
            profile: None,
            value_area: None,
        }
    }

    fn with_rows(bar: BarFlow, top: (f64, f64), bottom: (f64, f64)) -> BarFlow {
        let row = |(buy, sell)| RowFlow { buy, sell };
        BarFlow {
            profile: Some(RowProfile {
                top: row(top),
                bottom: row(bottom),
                rows: 5,
                mean_row_volume: bar.volume / 5.0,
            }),
            ..bar
        }
    }

    fn config() -> OrderFlowSignalConfig {
        OrderFlowSignalConfig {
            lookback: 4,
            ..Default::default()
        }
    }

    /// Four ordinary bars: range 10, volume 100, extremes 110 and 100.
    fn quiet() -> Vec<BarFlow> {
        vec![bar(110.0, 100.0, 105.0, 100.0, 0.0); 4]
    }

    fn found(bars: &[BarFlow], start: usize) -> Vec<(usize, OrderFlowSignalKind, BarEdge)> {
        // The later kinds have their own tests; a flat window makes almost
        // any delta a climax.
        let config = OrderFlowSignalKind::ALL[5..]
            .iter()
            .fold(config(), |config, &kind| config.with_enabled(kind, false));
        signals_in(bars, start, None, &config)
            .into_iter()
            .map(|signal| (signal.index, signal.kind, signal.edge))
            .collect()
    }

    #[test]
    fn absorption_needs_volume_a_small_range_and_one_sided_aggression() {
        use OrderFlowSignalKind::Absorption;
        let last = |bar| {
            let mut bars = quiet();
            bars.push(bar);
            found(&bars, 4)
        };
        assert_eq!(
            last(bar(107.0, 102.0, 104.0, 150.0, -30.0)),
            [(4, Absorption, LOW)]
        );
        assert_eq!(
            last(bar(107.0, 102.0, 104.0, 150.0, 30.0)),
            [(4, Absorption, HIGH)]
        );
        assert!(last(bar(107.0, 102.0, 104.0, 149.0, -30.0)).is_empty());
        assert!(last(bar(107.5, 102.0, 104.0, 150.0, -30.0)).is_empty());
        assert!(last(bar(107.0, 102.0, 104.0, 150.0, -29.0)).is_empty());
        let unknown = BarFlow {
            delta: None,
            ..bar(107.0, 102.0, 104.0, 150.0, 0.0)
        };
        assert!(last(unknown).is_empty());
    }

    #[test]
    fn sweep_closes_back_inside_an_extreme_that_is_not_the_neighbouring_bar() {
        use OrderFlowSignalKind::Sweep;
        let mut bars = quiet();
        bars[0] = bar(112.0, 100.0, 105.0, 100.0, 0.0);
        bars.push(bar(113.0, 104.0, 108.0, 100.0, 10.0));
        assert_eq!(found(&bars, 4), [(4, Sweep, HIGH)]);

        // Closing beyond the level is a breakout.
        bars[4] = bar(114.0, 104.0, 113.0, 100.0, 10.0);
        assert!(found(&bars, 4).is_empty());

        // The level was set by the previous bar.
        bars[3] = bar(112.5, 100.0, 105.0, 100.0, 0.0);
        bars[4] = bar(113.0, 104.0, 108.0, 100.0, 10.0);
        assert!(found(&bars, 4).is_empty());
    }

    #[test]
    fn divergence_compares_cumulative_delta_between_the_two_extremes() {
        use OrderFlowSignalKind::DeltaDivergence;
        let mut bars = quiet();
        bars[1] = bar(112.0, 100.0, 105.0, 100.0, 90.0);
        bars[2].delta = Some(-30.0);
        bars[3].delta = Some(-20.0);
        bars.push(bar(113.0, 104.0, 112.5, 100.0, 40.0));
        assert_eq!(found(&bars, 4), [(4, DeltaDivergence, HIGH)]);

        bars[4].delta = Some(60.0);
        assert!(found(&bars, 4).is_empty());

        bars[4].delta = Some(40.0);
        bars[2].delta = None;
        assert!(found(&bars, 4).is_empty());
    }

    #[test]
    fn exhaustion_is_a_thin_one_sided_new_extreme() {
        use OrderFlowSignalKind::Exhaustion;
        let mut bars = quiet();
        let new_low = bar(108.0, 98.0, 99.0, 100.0, -10.0);
        bars.push(with_rows(new_low, (5.0, 0.0), (0.0, 2.0)));
        assert_eq!(found(&bars, 4), [(4, Exhaustion, LOW)]);

        bars[4] = with_rows(new_low, (5.0, 0.0), (0.0, 3.0));
        assert!(found(&bars, 4).is_empty());
    }

    #[test]
    fn unfinished_auction_lasts_until_price_trades_beyond_it() {
        use OrderFlowSignalKind::UnfinishedAuction;
        let first = with_rows(quiet()[0], (3.0, 2.0), (1.0, 4.0));
        let bars = [first, bar(110.0, 101.0, 105.0, 100.0, 0.0)];
        assert_eq!(
            found(&bars, 0),
            [(0, UnfinishedAuction, HIGH), (0, UnfinishedAuction, LOW)]
        );

        let later = Some((Price::from_f64(110.0), Price::from_f64(99.0)));
        let signals = signals_in(&bars, 0, later, &config());
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0].edge, HIGH);

        // A finished auction has one side at the extreme.
        let finished = [with_rows(quiet()[0], (3.0, 0.0), (0.0, 4.0))];
        assert!(found(&finished, 0).is_empty());
    }

    /// Signals of one kind on the last of `quiet()` followed by `tail`.
    fn last_of(kind: OrderFlowSignalKind, tail: &[BarFlow]) -> Vec<BarEdge> {
        // One bar more than the lookback, which the breakout signals need.
        let mut bars = quiet();
        bars.push(bars[0]);
        bars.extend_from_slice(tail);
        signals_in(&bars, bars.len() - 1, None, &config())
            .into_iter()
            .filter(|signal| signal.kind == kind)
            .map(|signal| signal.edge)
            .collect()
    }

    #[test]
    fn volume_climax_needs_an_outsized_rejected_new_extreme() {
        use OrderFlowSignalKind::VolumeClimax;
        let found = |bar| last_of(VolumeClimax, &[bar]);
        assert_eq!(found(bar(114.0, 104.0, 108.0, 101.0, 0.0)), [HIGH]);
        assert_eq!(found(bar(106.0, 96.0, 102.0, 101.0, 0.0)), [LOW]);
        assert!(found(bar(114.0, 104.0, 108.0, 100.0, 0.0)).is_empty());
        assert!(found(bar(114.0, 104.0, 109.0, 500.0, 0.0)).is_empty());
        assert!(found(bar(110.0, 100.0, 102.0, 500.0, 0.0)).is_empty());

        // With spread volume the bar must clear three deviations.
        let mut bars = quiet();
        bars[0].volume = 60.0;
        bars[1].volume = 140.0;
        bars.push(bar(114.0, 104.0, 108.0, 184.0, 0.0));
        assert!(found_kinds(&bars).is_empty());
        bars[4].volume = 185.0;
        assert_eq!(found_kinds(&bars), [VolumeClimax]);
    }

    fn found_kinds(bars: &[BarFlow]) -> Vec<OrderFlowSignalKind> {
        signals_in(bars, bars.len() - 1, None, &config())
            .into_iter()
            .map(|signal| signal.kind)
            .filter(|&kind| kind == OrderFlowSignalKind::VolumeClimax)
            .collect()
    }

    #[test]
    fn delta_climax_needs_delta_with_the_move_and_a_known_window() {
        use OrderFlowSignalKind::DeltaClimax;
        let found = |bar| last_of(DeltaClimax, &[bar]);
        assert_eq!(found(bar(114.0, 104.0, 113.0, 100.0, 50.0)), [HIGH]);
        assert_eq!(found(bar(106.0, 96.0, 97.0, 100.0, -50.0)), [LOW]);
        assert!(found(bar(114.0, 104.0, 113.0, 100.0, -50.0)).is_empty());
        assert!(found(bar(110.0, 100.0, 105.0, 100.0, 50.0)).is_empty());

        let mut bars = quiet();
        bars[2].delta = None;
        bars.push(bar(114.0, 104.0, 113.0, 100.0, 50.0));
        assert!(
            signals_in(&bars, 4, None, &config())
                .iter()
                .all(|signal| signal.kind != DeltaClimax)
        );
    }

    #[test]
    fn trapped_traders_are_aggressors_at_a_new_extreme_undone_next_bar() {
        use OrderFlowSignalKind::TrappedTraders;
        let found = |delta, close| {
            last_of(
                TrappedTraders,
                &[
                    bar(114.0, 108.0, 113.0, 100.0, delta),
                    bar(110.0, 101.0, close, 100.0, 0.0),
                ],
            )
        };
        assert_eq!(found(20.0, 107.0), [HIGH]);
        assert!(found(19.0, 107.0).is_empty());
        assert!(found(-20.0, 107.0).is_empty());
        assert!(found(20.0, 108.0).is_empty());
    }

    #[test]
    fn failed_breakout_closes_back_inside_within_three_bars_once() {
        use OrderFlowSignalKind::FailedBreakout;
        let out = bar(114.0, 108.0, 113.0, 100.0, 0.0);
        let held = bar(113.0, 110.5, 111.0, 100.0, 0.0);
        let back = bar(112.0, 104.0, 108.0, 100.0, 0.0);
        let found = |tail: &[BarFlow]| last_of(FailedBreakout, tail);
        assert_eq!(found(&[out, back]), [HIGH]);
        assert_eq!(found(&[out, held, held, back]), [HIGH]);
        assert!(found(&[out, held, held, held, back]).is_empty());
        assert!(found(&[out, back, back]).is_empty());
        assert!(found(&[out, held]).is_empty());
        // A single bar that pokes out and closes inside is a sweep, not this.
        assert!(found(&[bar(114.0, 104.0, 108.0, 100.0, 0.0)]).is_empty());
    }

    #[test]
    fn acceptance_is_the_second_close_beyond_the_same_level() {
        use OrderFlowSignalKind::Acceptance;
        let out = bar(114.0, 108.0, 113.0, 100.0, 0.0);
        let held = bar(113.0, 110.5, 111.0, 100.0, 0.0);
        let found = |tail: &[BarFlow]| last_of(Acceptance, tail);
        assert_eq!(found(&[out, held]), [HIGH]);
        assert!(found(&[out]).is_empty());
        assert!(found(&[out, held, held]).is_empty());
        assert!(found(&[out, bar(111.0, 108.0, 110.0, 100.0, 0.0)]).is_empty());
    }

    #[test]
    fn acceptance_leans_with_its_side_and_the_rest_against_it() {
        let lean = |kind, edge| {
            OrderFlowSignal {
                index: 0,
                kind,
                edge,
            }
            .favours_buyers()
        };
        assert!(lean(OrderFlowSignalKind::Acceptance, HIGH));
        assert!(!lean(OrderFlowSignalKind::Acceptance, LOW));
        assert!(!lean(OrderFlowSignalKind::FailedBreakout, HIGH));
        assert!(lean(OrderFlowSignalKind::FailedBreakout, LOW));
    }

    #[test]
    fn value_activity_depends_on_aggressor_and_side_of_value() {
        use OrderFlowSignalKind::{Initiative, Responsive};
        let found = |close: f64, volume, delta| {
            let bar = BarFlow {
                value_area: Some((Price::from_f64(108.0), Price::from_f64(102.0))),
                ..bar(110.0, 100.0, close, volume, delta)
            };
            (last_of(Initiative, &[bar]), last_of(Responsive, &[bar]))
        };
        assert_eq!(found(109.0, 101.0, 30.0), (vec![LOW], vec![]));
        assert_eq!(found(109.0, 101.0, -30.0), (vec![], vec![HIGH]));
        assert_eq!(found(101.0, 101.0, 30.0), (vec![], vec![LOW]));
        assert_eq!(found(101.0, 101.0, -30.0), (vec![HIGH], vec![]));
        let none = (vec![], vec![]);
        assert_eq!(found(105.0, 101.0, 30.0), none);
        assert_eq!(found(109.0, 100.0, 30.0), none);
        assert_eq!(found(109.0, 101.0, 20.0), none);
        assert!(last_of(Initiative, &[bar(110.0, 100.0, 109.0, 101.0, 30.0)]).is_empty());
    }

    #[test]
    fn delta_reversal_flips_a_common_sign_with_a_larger_delta() {
        use OrderFlowSignalKind::DeltaReversal;
        let found = |earlier: [Option<f64>; 3], delta| {
            let mut bars = quiet();
            for (bar, delta) in bars[1..].iter_mut().zip(earlier) {
                bar.delta = delta;
            }
            bars.push(bar(110.0, 100.0, 105.0, 100.0, delta));
            signals_in(&bars, 4, None, &config())
                .into_iter()
                .filter(|signal| signal.kind == DeltaReversal)
                .map(|signal| signal.edge)
                .collect::<Vec<_>>()
        };
        let buying = [Some(10.0), Some(20.0), Some(5.0)];
        assert_eq!(found(buying, -21.0), [HIGH]);
        assert_eq!(found(buying.map(|delta| delta.map(|d| -d)), 21.0), [LOW]);
        assert!(found(buying, -20.0).is_empty());
        assert!(found(buying, 30.0).is_empty());
        assert!(found([Some(10.0), Some(-1.0), Some(5.0)], -30.0).is_empty());
        assert!(found([Some(10.0), None, Some(5.0)], -30.0).is_empty());
    }

    #[test]
    fn saved_config_without_the_newer_fields_still_loads() {
        let old = r#"{"show":true,"sweep":false,"lookback":30}"#;
        let config: OrderFlowSignalConfig = serde_json::from_str(old).unwrap();
        assert_eq!(
            config,
            OrderFlowSignalConfig {
                show: true,
                sweep: false,
                lookback: 30,
                ..Default::default()
            }
        );
    }

    /// Adding later bars must not add, move or remove a signal.
    #[test]
    fn signals_do_not_repaint() {
        let bars: Vec<BarFlow> = (0..200)
            .map(|index| {
                let phase = index as f64;
                let mid = 100.0 + 9.0 * (phase / 9.0).sin() + 3.0 * (phase / 2.3).cos();
                let reach = 0.5 + (index * 7 % 5) as f64;
                let volume = 50.0 + (index * 13 % 11) as f64 * 20.0;
                let delta = volume * 0.9 * (phase * 1.7).sin();
                let bar = bar(mid + reach, mid - reach, mid + 0.4, volume, delta);
                let thin = if index % 3 == 0 { 0.0 } else { 5.0 };
                with_rows(bar, (1.0, thin), (thin, 1.0))
            })
            .collect();
        let config = OrderFlowSignalConfig {
            unfinished_auction: false,
            max_range_percent: 90,
            ..config()
        };

        let bars: Vec<BarFlow> = bars
            .into_iter()
            .enumerate()
            .map(|(index, bar)| BarFlow {
                value_area: Some((Price::from_f64(103.0), Price::from_f64(97.0))),
                volume: if index % 29 == 28 { 2000.0 } else { bar.volume },
                delta: if index % 31 == 30 {
                    bar.delta.map(|delta| delta.signum() * 1500.0)
                } else {
                    bar.delta
                },
                ..bar
            })
            // Spikes that close far out, so breakouts fail afterwards.
            .enumerate()
            .map(|(index, bar)| {
                if index % 23 != 10 {
                    return bar;
                }
                let close = Price::from_f64(130.0);
                BarFlow {
                    high: close,
                    close,
                    ..bar
                }
            })
            .collect();

        let all = signals_in(&bars, 0, None, &config);
        for kind in [
            OrderFlowSignalKind::Absorption,
            OrderFlowSignalKind::Exhaustion,
            OrderFlowSignalKind::Sweep,
            OrderFlowSignalKind::DeltaDivergence,
            OrderFlowSignalKind::FailedBreakout,
            OrderFlowSignalKind::Acceptance,
            OrderFlowSignalKind::Initiative,
            OrderFlowSignalKind::Responsive,
        ] {
            assert!(all.iter().any(|signal| signal.kind == kind), "{kind:?}");
        }
        // Starting later must give the same signals as computing everything.
        let history = usize::from(config.lookback) + EXTRA_HISTORY;
        for start in history..bars.len() {
            let tail: Vec<_> = signals_in(&bars[start - history..], history, None, &config)
                .into_iter()
                .map(|signal| (signal.index + start - history, signal.kind, signal.edge))
                .collect();
            let expected: Vec<_> = all
                .iter()
                .filter(|signal| signal.index >= start)
                .map(|signal| (signal.index, signal.kind, signal.edge))
                .collect();
            assert_eq!(tail, expected, "from {start}");
        }
        for cut in 1..bars.len() {
            let expected: Vec<_> = all.iter().copied().filter(|s| s.index < cut).collect();
            assert_eq!(signals_in(&bars[..cut], 0, None, &config), expected);
        }
    }

    /// Two UTC days of 15 minute bars trading 100 to 110, without
    /// `missing`, followed by one bar of buying far above them.
    fn two_days(missing: Option<usize>) -> (KlineSeries, usize) {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M15);
        let step = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, step);
        let kline = |index: usize, low: f64, buy: f64, sell: f64| Kline {
            time: UnixMs::new(
                Timeframe::D1.to_milliseconds() * 10
                    + Timeframe::M15.to_milliseconds() * index as u64,
            ),
            open: Price::from_f64(low),
            high: Price::from_f64(low + 10.0),
            low: Price::from_f64(low),
            close: Price::from_f64(low + 5.0),
            volume: Volume::BuySell(Qty::from_f64(buy), Qty::from_f64(sell)),
        };
        let mut klines: Vec<Kline> = (0..192)
            .filter(|&index| Some(index) != missing)
            .map(|index| kline(index, 100.0, 50.0, 50.0))
            .collect();
        klines.push(kline(192, 200.0, 150.0, 50.0));
        series.insert_klines(&klines, basis);
        let last = klines.len() - 1;
        (series, last)
    }

    #[test]
    fn value_area_uses_trades_when_every_bar_has_them() {
        let (mut series, last) = two_days(None);
        let time = |series: &KlineSeries, index| series.point_at(index).unwrap().kline.time;
        // Everything traded at 109, while candles spread it over 100 to 110.
        let trades: Vec<_> = (0..192)
            .flat_map(|index| {
                let at = time(&series, index);
                let trade = |sell| {
                    exchange::Trade::native(at, sell, Price::from_f64(109.0), Qty::from_f64(50.0))
                };
                [trade(false), trade(true)]
            })
            .collect();
        let candles = value_area::previous_value_area(&series, time(&series, last)).unwrap();
        assert!(candles.1 < Price::from_f64(105.0));

        let (all_but_last, last_trade) = trades.split_at(trades.len() - 1);
        series.insert_time_trades(all_but_last);
        let partial = value_area::previous_value_area(&series, time(&series, last)).unwrap();
        assert_eq!(partial, candles);

        series.insert_time_trades(last_trade);
        let price = Price::from_f64(109.0);
        assert_eq!(
            value_area::previous_value_area(&series, time(&series, last)),
            Some((price, price))
        );
    }

    #[test]
    fn value_area_needs_a_whole_previous_session() {
        let (series, last) = two_days(None);
        let time = |index| series.point_at(index).unwrap().kline.time;
        assert_eq!(value_area::previous_value_area(&series, time(0)), None);
        let (high, low) = value_area::previous_value_area(&series, time(last)).unwrap();
        assert!(low >= Price::from_f64(100.0) && high <= Price::from_f64(110.0));

        let (series, last) = two_days(Some(100));
        let time = series.point_at(last).unwrap().kline.time;
        assert_eq!(value_area::previous_value_area(&series, time), None);
    }

    #[test]
    fn overlay_indexes_signals_and_zones_by_series_bar() {
        let (series, last) = two_days(None);
        let config = OrderFlowSignalConfig::default();
        let overlay = order_flow_overlay(&series, last..last + 1, last + 1, &config);
        assert!(overlay.signals.iter().all(|signal| signal.index == last));
        assert!(overlay.signals.iter().any(|signal| {
            (signal.kind, signal.edge) == (OrderFlowSignalKind::Initiative, LOW)
        }));
        assert!(overlay.zones.iter().all(|zone| zone.origin <= last));

        // The forming bar has no signal.
        let forming = order_flow_overlay(&series, last..last + 1, last, &config);
        assert_eq!(forming, OrderFlowOverlay::default());
    }
}
