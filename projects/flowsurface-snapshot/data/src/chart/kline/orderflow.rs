//! Order-flow signals read from closed bars.
//!
//! Every signal is a candidate inferred from executed trades and bar prices,
//! not an observed intention. A signal uses its own bar and earlier bars only,
//! so it never changes once its bar has closed. The one exception is
//! [`OrderFlowSignalKind::UnfinishedAuction`], which is listed only until price
//! trades beyond it.

use super::series::{KlineSeries, KlineSeriesPoint};
use exchange::unit::Price;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OrderFlowSignalConfig {
    pub show: bool,
    pub unfinished_auction: bool,
    pub absorption: bool,
    pub exhaustion: bool,
    pub sweep: bool,
    pub delta_divergence: bool,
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
        }
    }

    pub fn with_enabled(mut self, kind: OrderFlowSignalKind, enabled: bool) -> Self {
        match kind {
            OrderFlowSignalKind::UnfinishedAuction => self.unfinished_auction = enabled,
            OrderFlowSignalKind::Absorption => self.absorption = enabled,
            OrderFlowSignalKind::Exhaustion => self.exhaustion = enabled,
            OrderFlowSignalKind::Sweep => self.sweep = enabled,
            OrderFlowSignalKind::DeltaDivergence => self.delta_divergence = enabled,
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
}

impl OrderFlowSignalKind {
    pub const ALL: [Self; 5] = [
        Self::UnfinishedAuction,
        Self::Absorption,
        Self::Exhaustion,
        Self::Sweep,
        Self::DeltaDivergence,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::UnfinishedAuction => "Unfinished auction",
            Self::Absorption => "Absorption",
            Self::Exhaustion => "Exhaustion",
            Self::Sweep => "Liquidity sweep",
            Self::DeltaDivergence => "Delta divergence",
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
        }
    }
}

/// The end of the bar that a signal belongs to. Signals at a high concern
/// buyers running out of effect; signals at a low concern sellers.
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
}

impl BarFlow {
    fn from_point(series: &KlineSeries, point: KlineSeriesPoint<'_>) -> Self {
        let summary = point.bar_delta_summary();
        let volume = point.kline.volume.total().to_f64();
        let traded = summary.total_qty.to_f64();
        let covered = summary.event_count > 0
            && !summary.incomplete
            && (traded - volume).abs() <= volume * TRADE_COVERAGE_TOLERANCE;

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
        }
    }

    fn range(&self) -> f64 {
        self.high.to_f64() - self.low.to_f64()
    }
}

/// Signals of the bars in `visible`, ordered by bar.
///
/// Only the first `closed_count` bars are closed; a forming bar produces no
/// signal, but its price does settle earlier unfinished auctions. Footprint
/// rows follow the chart's price grouping, so signals about the outermost row
/// describe the rows shown on screen.
pub fn order_flow_signals(
    series: &KlineSeries,
    visible: Range<usize>,
    closed_count: usize,
    config: &OrderFlowSignalConfig,
) -> Vec<OrderFlowSignal> {
    let end = visible.end.min(closed_count).min(series.point_count());
    if visible.start >= end {
        return Vec::new();
    }

    let first = visible.start.saturating_sub(usize::from(config.lookback));
    let bars: Vec<BarFlow> = (first..end)
        .filter_map(|index| series.point_at(index))
        .map(|point| BarFlow::from_point(series, point))
        .collect();
    if bars.len() != end - first {
        return Vec::new();
    }

    let later_extremes = (end..series.point_count())
        .filter_map(|index| series.point_at(index))
        .map(|point| (point.kline.high, point.kline.low))
        .reduce(|(high, low), next| (high.max(next.0), low.min(next.1)));

    let mut signals = signals_in(&bars, visible.start - first, later_extremes, config);
    for signal in &mut signals {
        signal.index += first;
    }
    signals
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
        signals_in(bars, start, None, &config())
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

        let all = signals_in(&bars, 0, None, &config);
        for kind in OrderFlowSignalKind::ALL {
            assert_eq!(
                all.iter().any(|signal| signal.kind == kind),
                kind != OrderFlowSignalKind::UnfinishedAuction,
                "{kind:?}"
            );
        }
        for cut in 1..bars.len() {
            let expected: Vec<_> = all.iter().copied().filter(|s| s.index < cut).collect();
            assert_eq!(signals_in(&bars[..cut], 0, None, &config), expected);
        }
    }
}
