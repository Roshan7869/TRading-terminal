use super::composition::MarkKind;
use super::painting::PaintInputs;
use super::painting::PixelGeometry;
use super::scene::Scene;
use super::{CHAR_W, TEXT_SIZE};
use crate::style;
use data::chart::Basis;
use data::chart::kline::footprint::{
    BarDeltaSummary, ClusterKind, KlineTrades, StackedImbalanceSide, StackedImbalanceZone,
    exceeds_min_ratio,
};
use data::chart::kline::poc::{NPoc, PocFillAt};
use data::chart::kline::series::KlineSeries;
use data::chart::kline::viewport::{TickIndex, XAxis};
use data::chart::kline::{
    BarEdge, CandlestickColorSlot, CandlestickConfig, FootprintConfig, FootprintImbalanceConfig,
    FootprintPocColorSlot, OrderFlowSignalKind, OrderFlowZone, orderflow::order_flow_overlay,
};
use data::config::theme::ACCENT_COUNT;
use data::config::theme::{composite_color, contrast_ratio};
use data::util::{abbr_compact, abbr_large_numbers};
use exchange::UnixMs;
use exchange::unit::{Price, PriceStep, Qty};
use iced::theme::palette::Extended;
use iced::widget::canvas;
use iced::{Point, Rectangle, Size};
use std::collections::BTreeMap;
use std::ops::Range;

pub(super) struct PixelRows {
    top: f32,
    height: f32,
    pub(super) bucket_height: f32,
    quantities: Vec<(Qty, Qty, Qty)>,
    touched: Vec<usize>,
}

impl PixelRows {
    pub(super) fn new(plot: Rectangle, pixels: PixelGeometry) -> Self {
        let pixel_ratio = pixels.ratio();
        let origin_y = pixels.origin().y;
        let top_physical = ((plot.y + origin_y) * pixel_ratio).floor() as i32;
        let bottom_physical = ((plot.y + plot.height + origin_y) * pixel_ratio).ceil() as i32;
        let bucket_count = bottom_physical.saturating_sub(top_physical) as usize;
        let bucket_height = 1.0 / pixel_ratio;
        Self {
            top: top_physical as f32 / pixel_ratio - origin_y,
            height: bucket_count as f32 / pixel_ratio,
            bucket_height,
            quantities: vec![(Qty::ZERO, Qty::ZERO, Qty::ZERO); bucket_count],
            touched: Vec::new(),
        }
    }

    pub(super) fn add(&mut self, y: f32, buy: Qty, sell: Qty, unknown: Qty) {
        let offset = y - self.top;
        let half_bucket = self.bucket_height * 0.5;
        if !offset.is_finite()
            || offset < -half_bucket
            || offset > self.height + half_bucket
            || self.quantities.is_empty()
        {
            return;
        }
        let index = (offset / self.bucket_height)
            .floor()
            .clamp(0.0, self.quantities.len().saturating_sub(1) as f32)
            as usize;
        if let Some(row) = self.quantities.get_mut(index) {
            let was_empty = row.0.is_zero() && row.1.is_zero() && row.2.is_zero();
            row.0 += buy;
            row.1 += sell;
            row.2 += unknown;
            if was_empty && !(row.0.is_zero() && row.1.is_zero() && row.2.is_zero()) {
                self.touched.push(index);
            }
        }
    }

    pub(super) fn max_qty(&self, kind: ClusterKind) -> Qty {
        self.touched
            .iter()
            .map(|&index| {
                let (buy, sell, unknown) = self.quantities[index];
                match kind {
                    ClusterKind::BidAsk | ClusterKind::Table => buy.max(sell),
                    ClusterKind::VolumeProfile => buy + sell + unknown,
                    ClusterKind::DeltaProfile => buy.abs_diff(sell),
                }
            })
            .max()
            .unwrap_or_default()
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = (f32, Qty, Qty, Qty)> + '_ {
        let mut touched = self.touched.clone();
        touched.sort_unstable();
        touched.into_iter().filter_map(|index| {
            let (buy, sell, unknown) = self.quantities[index];
            (!buy.is_zero() || !sell.is_zero() || !unknown.is_zero()).then_some((
                self.top + (index as f32 + 0.5) * self.bucket_height,
                buy,
                sell,
                unknown,
            ))
        })
    }
}

/// Splits `width_px` device pixels across `parts` by weight, largest remainder first.
/// Ties go to the earlier part.
pub(crate) fn split_pixels<const N: usize>(width_px: i64, parts: [i64; N]) -> [i64; N] {
    let weights = parts.map(|part| i128::from(part.max(0)));
    let total: i128 = weights.iter().sum();
    let mut out = [0_i64; N];
    if width_px <= 0 || total <= 0 {
        return out;
    }
    let width = i128::from(width_px);
    let mut remainders = [0_i128; N];
    for index in 0..N {
        let scaled = width * weights[index];
        out[index] = (scaled / total) as i64;
        remainders[index] = scaled % total;
    }
    let mut rest = width_px - out.iter().sum::<i64>();
    while rest > 0 {
        let mut best = 0;
        for index in 1..N {
            if remainders[index] > remainders[best] {
                best = index;
            }
        }
        if remainders[best] < 0 {
            break;
        }
        remainders[best] = -1;
        out[best] += 1;
        rest -= 1;
    }
    out
}

pub(super) fn row_height(
    scene: &Scene,
    price: Price,
    tick_size: PriceStep,
    anchor: Option<f32>,
) -> f32 {
    let current_y = scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
    let Some(next_price) = price.checked_add_steps(1, tick_size) else {
        return 0.0;
    };
    let next_y = scene.map_primary_plot_with_anchor_f32(next_price.to_f32_lossy(), anchor);
    (current_y - next_y).abs()
}

pub(super) fn coalesce_price_rows(
    scene: &Scene,
    tick_size: PriceStep,
    anchor: Option<f32>,
    pixels: PixelGeometry,
) -> bool {
    let pixel_ratio = pixels.ratio();
    let (low, high) = scene.primary_domain_value_range();
    [low, high].into_iter().all(|price| {
        let row_height = row_height(scene, price, tick_size, anchor);
        row_height.is_finite() && row_height * pixel_ratio < 1.0
    })
}

pub(crate) const FOOTPRINT_TEXT_HORIZONTAL_INSET_PX: f32 = 2.0;
const FOOTPRINT_TEXT_VERTICAL_INSET_PX: f32 = 1.0;
const FOOTPRINT_TEXT_SIZE_STEP_PX: f32 = 1.0;
pub(crate) const FOOTPRINT_TEXT_MIN_WIDTH_CHARS: usize = 4;
pub(crate) const FOOTPRINT_TEXT_MIN_SIZE_PX: f32 = 5.0;

#[derive(Clone, Copy, Debug)]
enum FootprintTextMode {
    Hidden,
    FixedSize(f32),
}

impl FootprintTextMode {
    fn size(self) -> Option<f32> {
        match self {
            Self::Hidden => None,
            Self::FixedSize(size) => Some(size),
        }
    }

    fn row_intersects_plot(
        self,
        y: f32,
        row_height: f32,
        min_row_height: f32,
        plot: Rectangle,
    ) -> bool {
        // Keep edge text whose glyphs extend beyond the row's background rectangle.
        let half_height =
            (row_height.max(min_row_height) * 0.5).max(self.size().unwrap_or_default());
        y + half_height >= plot.y && y - half_height <= plot.y + plot.height
    }

    fn bar_alpha(self) -> f32 {
        match self {
            Self::Hidden => 1.0,
            Self::FixedSize(_) => 0.25,
        }
    }
}

struct FootprintImbalance<'a> {
    footprint: &'a KlineTrades,
    price: Price,
    tick_size: PriceStep,
    threshold_percent: usize,
    ignore_zeros: bool,
    min_volume: f64,
    color: iced::Color,
}

impl<'a> FootprintImbalance<'a> {
    fn new(
        footprint: &'a KlineTrades,
        price: Price,
        tick_size: PriceStep,
        threshold_percent: usize,
        ignore_zeros: bool,
        min_volume: f64,
        color: iced::Color,
    ) -> Self {
        Self {
            footprint,
            price,
            tick_size,
            threshold_percent,
            ignore_zeros,
            min_volume,
            color,
        }
    }

    fn sides(&self, sell_qty: f64, buy_qty: f64) -> ImbalanceSides {
        let current = self.footprint.trades.get(&self.price);
        let own_sell_qty = current.map_or(Qty::ZERO, |group| group.sell_qty);
        let own_buy_qty = current.map_or(Qty::ZERO, |group| group.buy_qty);
        let higher_buy_qty = self
            .price
            .checked_add_steps(1, self.tick_size)
            .map(|price| {
                self.footprint
                    .trades
                    .get(&price)
                    .map_or(Qty::ZERO, |group| group.buy_qty)
            });
        let lower_sell_qty = self
            .price
            .checked_add_steps(-1, self.tick_size)
            .map(|price| {
                self.footprint
                    .trades
                    .get(&price)
                    .map_or(Qty::ZERO, |group| group.sell_qty)
            });

        ImbalanceSides {
            sell: sell_qty >= self.min_volume
                && higher_buy_qty.is_some_and(|diagonal_qty| {
                    exceeds_diagonal_threshold(
                        own_sell_qty,
                        diagonal_qty,
                        self.threshold_percent,
                        self.ignore_zeros,
                    )
                }),
            buy: buy_qty >= self.min_volume
                && lower_sell_qty.is_some_and(|diagonal_qty| {
                    exceeds_diagonal_threshold(
                        own_buy_qty,
                        diagonal_qty,
                        self.threshold_percent,
                        self.ignore_zeros,
                    )
                }),
        }
    }
}

#[derive(Clone, Copy)]
struct ImbalanceSides {
    sell: bool,
    buy: bool,
}

fn exceeds_diagonal_threshold(
    qty: Qty,
    diagonal_qty: Qty,
    threshold_percent: usize,
    ignore_zeros: bool,
) -> bool {
    if ignore_zeros && (qty <= Qty::ZERO || diagonal_qty <= Qty::ZERO) {
        return false;
    }

    exceeds_min_ratio(
        qty,
        diagonal_qty,
        100usize.saturating_add(threshold_percent) as f64 / 100.0,
    )
}

/// Maximum number of subsequent bars a confirmed footprint zone may extend
/// beyond its origin bar. The first bar past this allowance is the expiry bar
/// that closes the zone, so a zone can reach the viewport from an origin at
/// most this many bars before the first visible bar — plus one more while
/// that expiry bar is still forming, when the still-Open zone is highlighted
/// over it (see [`footprint_zone_origin_range`]).
pub(super) const FOOTPRINT_ZONE_MAX_EXTENSION_BARS: usize = 50;

/// Below this size a signal tag is drawn as a dot of its colour.
const ORDER_FLOW_TAG_MIN_SIZE_PX: f32 = 7.0;
const ORDER_FLOW_DOT_PX: f32 = 4.0;

/// Zoom- and coalescing-invariant identity of a confirmed zone: the origin
/// bar index, side, and price boundaries derived from the bar's pre-coalescing
/// profile at the base tick step. Screen zoom and pixel coalescing only map
/// this identity to pixels; they never recompute it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct FootprintZoneIdentity {
    pub(super) origin_index: usize,
    pub(super) side: StackedImbalanceSide,
    pub(super) low_price: Price,
    pub(super) high_price: Price,
}

/// How a confirmed zone's forward extension closed. `Open` means neither a
/// mitigation nor an expiry bar has been observed up to the last scanned bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FootprintZoneClosure {
    Open,
    Mitigated { index: usize },
    Expired { index: usize },
}

/// Forward extent of a confirmed zone. The zone is highlighted on its origin
/// bar and every subsequent bar up to `last_active_index`; a mitigation or
/// expiry bar at `last_active_index + 1` closes it and is not highlighted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FootprintZoneExtent {
    pub(super) closure: FootprintZoneClosure,
    pub(super) last_active_index: usize,
}

/// Coverage of the origin bar's ordered delta summary, following the honesty
/// contract shared with the incomplete-delta marker and hover readout:
/// missing coverage and collapsed extrema are distinct from incompleteness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FootprintZoneCoverage {
    Complete,
    Incomplete,
    CollapsedExtrema,
    NoCoverage,
}

impl FootprintZoneCoverage {
    fn from_summary(summary: BarDeltaSummary) -> Self {
        if summary.event_count == 0 {
            Self::NoCoverage
        } else if !summary.ordered_extrema {
            Self::CollapsedExtrema
        } else if summary.incomplete {
            Self::Incomplete
        } else {
            Self::Complete
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Incomplete => "incomplete",
            Self::CollapsedExtrema => "collapsed",
            Self::NoCoverage => "no coverage",
        }
    }
}

/// Statistics shown for a confirmed zone. `volume`, `delta`, and
/// `delta_percent` aggregate the zone's own levels from their pre-coalescing
/// side breakdowns; `origin_trade_count` and `coverage` describe the origin
/// bar by bar from its delta summary, whose event count survives regrouping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FootprintZoneStats {
    pub(super) volume: f64,
    pub(super) delta: f64,
    pub(super) delta_percent: Option<f64>,
    pub(super) origin_trade_count: u64,
    pub(super) coverage: FootprintZoneCoverage,
}

impl FootprintZoneStats {
    pub(super) fn label(&self) -> String {
        let percent = match self.delta_percent {
            Some(percent) => format!("{percent:+.1}%"),
            None => "—".to_string(),
        };
        format!(
            "Vol {} Δ {} ({percent}) · {} trades · {}",
            abbr_large_numbers(self.volume),
            format_signed_value(self.delta),
            self.origin_trade_count,
            self.coverage.label()
        )
    }
}

fn footprint_zone_stats(
    zone: &StackedImbalanceZone,
    origin_summary: BarDeltaSummary,
) -> FootprintZoneStats {
    let breakdown = &zone.side_breakdown;
    let buy_qty = breakdown.native_buy.to_f64() + breakdown.inferred_buy.to_f64();
    let sell_qty = breakdown.native_sell.to_f64() + breakdown.inferred_sell.to_f64();
    let volume = buy_qty + sell_qty + breakdown.unknown.to_f64();
    let delta = buy_qty - sell_qty;
    FootprintZoneStats {
        volume,
        delta,
        delta_percent: (volume > 0.0).then(|| delta / volume * 100.0),
        origin_trade_count: origin_summary.event_count,
        coverage: FootprintZoneCoverage::from_summary(origin_summary),
    }
}

/// Explicit mitigation rule, mirroring the repo's wick-based zone mitigation:
/// a buy zone is mitigated only when a later bar trades strictly below the
/// zone's low price, and a sell zone only when a later bar trades strictly
/// above the zone's high price. Touching a boundary does not mitigate.
fn footprint_zone_mitigates(
    side: StackedImbalanceSide,
    low_price: Price,
    high_price: Price,
    bar_high: Price,
    bar_low: Price,
) -> bool {
    match side {
        StackedImbalanceSide::Buy => bar_low < low_price,
        StackedImbalanceSide::Sell => bar_high > high_price,
    }
}

/// Computes a zone's extent from the origin bar onward. `origin_and_later`
/// holds `(bar_high, bar_low)` pairs where element 0 is the origin bar
/// (never scanned for mitigation, so a zone cannot close on its own bar) and
/// element `k` is bar `origin_index + k`; the slice may be truncated at the
/// series end. Mitigation is checked on the `max_extension_bars` bars after
/// the origin; if none mitigates and the bar past that allowance is present,
/// that bar is the expiry bar closing the zone.
fn footprint_zone_extent(
    origin_index: usize,
    side: StackedImbalanceSide,
    low_price: Price,
    high_price: Price,
    origin_and_later: &[(Price, Price)],
    max_extension_bars: usize,
) -> FootprintZoneExtent {
    if origin_and_later.is_empty() {
        return FootprintZoneExtent {
            closure: FootprintZoneClosure::Open,
            last_active_index: origin_index,
        };
    }
    let observed_last_offset = origin_and_later.len() - 1;
    let scan_end_offset = max_extension_bars.min(observed_last_offset);
    for (offset, &(bar_high, bar_low)) in origin_and_later
        .iter()
        .enumerate()
        .skip(1)
        .take(scan_end_offset)
    {
        if footprint_zone_mitigates(side, low_price, high_price, bar_high, bar_low) {
            let index = origin_index + offset;
            return FootprintZoneExtent {
                closure: FootprintZoneClosure::Mitigated { index },
                last_active_index: index.saturating_sub(1),
            };
        }
    }
    let expiry_offset = max_extension_bars.saturating_add(1);
    if observed_last_offset >= expiry_offset {
        return FootprintZoneExtent {
            closure: FootprintZoneClosure::Expired {
                index: origin_index.saturating_add(expiry_offset),
            },
            last_active_index: origin_index.saturating_add(max_extension_bars),
        };
    }
    FootprintZoneExtent {
        closure: FootprintZoneClosure::Open,
        last_active_index: origin_index.saturating_add(observed_last_offset),
    }
}

/// Origin-bar scan range for a visible range: a zone can only reach the
/// viewport if it originated within the maximum extension before the first
/// visible bar, so origins older than that lookback cannot be highlighted.
/// The lookback is widened by one bar because a still-Open zone whose expiry
/// bar is the forming final bar stays highlighted over that bar, at offset
/// `FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1` from its origin; a lookback of
/// exactly the maximum extension would drop such a zone as soon as the
/// viewport starts at that forming bar.
fn footprint_zone_origin_range(visible_range: Range<usize>, point_count: usize) -> Range<usize> {
    let end = visible_range.end.min(point_count);
    let start = visible_range
        .start
        .min(end)
        .saturating_sub(FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1);
    start..end
}

/// A stacked diagonal-imbalance zone confirmed by at least
/// [`FootprintImbalanceConfig::min_stacked_levels`] adjacent qualifying levels on one
/// bar, together with its forward extent and origin-bar statistics.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ConfirmedFootprintZone {
    pub(super) identity: FootprintZoneIdentity,
    pub(super) extent: FootprintZoneExtent,
    pub(super) stats: FootprintZoneStats,
}

impl ConfirmedFootprintZone {
    pub(super) fn is_active_at(&self, index: usize) -> bool {
        index >= self.identity.origin_index && index <= self.extent.last_active_index
    }
}

/// Whether the bar at `index` is closed. A bar with a successor is closed:
/// for time bars the next bar starts at or after its period end, and for
/// tick bars the next accumulation only starts once this one is full. The
/// final bar has no successor, so it is closed only when its own lifecycle
/// has ended: its time period is over, or its tick accumulation is full.
fn footprint_bar_is_closed(series: &KlineSeries, index: usize) -> bool {
    if index + 1 < series.point_count() {
        return true;
    }
    let Some(point) = series.point_at(index) else {
        return false;
    };
    match series.basis() {
        Basis::Time(timeframe) => {
            point
                .kline
                .time
                .as_u64()
                .saturating_add(timeframe.to_milliseconds())
                <= UnixMs::now().as_u64()
        }
        Basis::Tick(_) | Basis::Bar(_) => series.trade_bar_is_full(index),
    }
}

/// Number of leading bars whose lifecycle is closed. Only the final bar can
/// still be forming, mirroring the series' committed/preview split: every
/// earlier bar is closed (see [`footprint_bar_is_closed`]), and a completed
/// final bar is kept rather than discarded blindly.
fn footprint_zone_closed_point_count(series: &KlineSeries) -> usize {
    let point_count = series.point_count();
    if point_count == 0 {
        return 0;
    }
    let last_index = point_count - 1;
    if footprint_bar_is_closed(series, last_index) {
        point_count
    } else {
        last_index
    }
}

/// Derives confirmed zones for the given origin bars by reusing the existing
/// diagonal-marker configuration through
/// [`FootprintImbalanceConfig::stacked_imbalance_config`]. Zones are computed
/// from each bar's pre-coalescing profile at the base tick step
/// (`KlineSeries::stacked_imbalance_zones`), so neither viewport zoom nor
/// screen/tick coalescing can change zone identity or boundaries; callers
/// only choose which origin bars to scan. Only closed bars participate in
/// the lifecycle: a forming bar neither confirms a zone at its origin nor
/// mitigates or expires an earlier zone until it closes.
fn confirmed_footprint_zones(
    series: &KlineSeries,
    origin_range: Range<usize>,
    config: &FootprintImbalanceConfig,
) -> Vec<ConfirmedFootprintZone> {
    let mut stacked_config = config.stacked_imbalance_config();
    let point_count = series.point_count();
    let closed_point_count = footprint_zone_closed_point_count(series);
    let mut zones = Vec::new();
    for origin_index in origin_range {
        if origin_index >= closed_point_count {
            break;
        }
        let Some(point) = series.point_at(origin_index) else {
            continue;
        };
        let origin_summary = point.bar_delta_summary();
        if config.min_volume_percent > 0 {
            let mean_row_volume = point.footprint.mean_row_volume(footprint_zone_step(series));
            stacked_config.min_volume = Qty::from_f64(config.min_volume(mean_row_volume));
        }
        for zone in series.stacked_imbalance_zones_at_step(
            origin_index,
            footprint_zone_step(series),
            &stacked_config,
        ) {
            let last_needed = origin_index
                .saturating_add(FOOTPRINT_ZONE_MAX_EXTENSION_BARS)
                .saturating_add(1)
                .min(closed_point_count.saturating_sub(1));
            let mut ranges = Vec::with_capacity(last_needed - origin_index + 1);
            for index in origin_index..=last_needed {
                let Some(point) = series.point_at(index) else {
                    break;
                };
                ranges.push((point.kline.high, point.kline.low));
            }
            let mut extent = footprint_zone_extent(
                origin_index,
                zone.side,
                zone.low_price,
                zone.high_price,
                &ranges,
                FOOTPRINT_ZONE_MAX_EXTENSION_BARS,
            );
            if extent.closure == FootprintZoneClosure::Open && closed_point_count < point_count {
                // The final bar is still forming: it has not confirmed,
                // mitigated or expired the zone, but an open zone stays
                // highlighted over it until it closes. The forming bar is
                // the would-be expiry bar at most here, because any earlier
                // expiry bar is closed and would have closed the zone above.
                let forming_index = closed_point_count;
                if forming_index
                    <= origin_index.saturating_add(FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1)
                {
                    extent.last_active_index = extent.last_active_index.max(forming_index);
                }
            }
            zones.push(ConfirmedFootprintZone {
                identity: FootprintZoneIdentity {
                    origin_index,
                    side: zone.side,
                    low_price: zone.low_price,
                    high_price: zone.high_price,
                },
                extent,
                stats: footprint_zone_stats(&zone, origin_summary),
            });
        }
    }
    zones
}

#[derive(Clone, Copy, Debug)]
struct FootprintLane {
    left: f32,
    width: f32,
}

impl FootprintLane {
    fn right(self) -> f32 {
        self.left + self.width
    }

    fn center(self) -> f32 {
        self.left + self.width * 0.5
    }
}

/// Shared scale of the bid/ask delta boxes drawn beside the numbers.
#[derive(Clone, Copy, Debug)]
struct BidAskDeltaScale {
    max_abs_delta: f64,
    min_box_width: f32,
    outline_width: f32,
}

/// Width fraction of a bid/ask delta box and whether it marks a buy surplus.
/// `None` when the row is balanced or no row has a delta to scale by.
fn delta_box(sell_qty: f64, buy_qty: f64, max_abs_delta: f64) -> Option<(f32, bool)> {
    let delta = buy_qty - sell_qty;
    if delta == 0.0 || max_abs_delta <= 0.0 {
        return None;
    }

    let ratio = (delta.abs() / max_abs_delta).clamp(0.0, 1.0) as f32;
    Some((ratio, delta > 0.0))
}

/// Width of the candle beside the footprint rows, and the gap between them.
const FOOTPRINT_CANDLE_SHARE: f32 = 0.09;
const FOOTPRINT_CANDLE_MIN_PX: f32 = 3.0;
const FOOTPRINT_CANDLE_MAX_PX: f32 = 9.0;
const FOOTPRINT_CANDLE_GAP_PX: f32 = 3.0;
/// Widest body of a candle that has no footprint rows.
const PLAIN_CANDLE_MAX_PX: f32 = 18.0;

/// Row height that holds a number, and the one used where columns are too
/// narrow for numbers.
const FOOTPRINT_ROW_READABLE_PX: f32 = 14.0;
const FOOTPRINT_ROW_COMPACT_PX: f32 = 4.0;

/// The price a drawn row covers: the smallest round multiple of the chart's
/// row at which a row is `target` tall. Zooming in splits rows, zooming out
/// joins them, and every bar shares the same rows.
pub(super) fn display_row_step(
    scene: &Scene,
    tick_size: PriceStep,
    anchor: Option<f32>,
    target: f32,
) -> PriceStep {
    let (low, high) = scene.primary_domain_value_range();
    let middle = Price::from_f64((low.to_f64() + high.to_f64()) * 0.5);
    let mut multiple = tick_size;
    for decade in 0..8u32 {
        for factor in [1, 2, 5] {
            multiple = PriceStep {
                units: tick_size.units.saturating_mul(factor * 10_i64.pow(decade)),
            };
            let height = row_height(scene, middle, multiple, anchor);
            if !height.is_finite() || height >= target {
                return multiple;
            }
        }
    }
    multiple
}

/// The row step of the footprint at this zoom.
fn footprint_row_step(scene: &Scene, series: &KlineSeries, anchor: Option<f32>) -> PriceStep {
    let target = if scene.logical_bar_spacing() >= FOOTPRINT_NUMBERS_FROM_PX {
        FOOTPRINT_ROW_READABLE_PX
    } else {
        FOOTPRINT_ROW_COMPACT_PX
    };
    display_row_step(scene, series.tick_size(), anchor, target)
}

#[derive(Clone, Copy, Debug)]
struct FootprintColumnLayout {
    sell_cluster: FootprintLane,
    sell_marker: Option<FootprintLane>,
    candle: FootprintLane,
    buy_marker: Option<FootprintLane>,
    buy_cluster: FootprintLane,
    profile_cluster: FootprintLane,
}

impl FootprintColumnLayout {
    fn new(x_center: f32, width: f32, reserve_marker_lanes: bool) -> Self {
        let width = width.max(1.0);
        let marker_width = if reserve_marker_lanes && width >= 12.0 {
            (width * 0.08).clamp(1.0, 3.0)
        } else {
            0.0
        };
        let marker_gap = if marker_width > 0.0 {
            (width * 0.02).clamp(0.5, 1.5)
        } else {
            0.0
        };
        let left = x_center - width * 0.5;
        // A thin solid candle stands left of the rows, never over them.
        let candle = FootprintLane {
            left,
            width: (width * FOOTPRINT_CANDLE_SHARE)
                .clamp(FOOTPRINT_CANDLE_MIN_PX, FOOTPRINT_CANDLE_MAX_PX)
                .min(width),
        };
        let rows_left = (candle.right() + FOOTPRINT_CANDLE_GAP_PX).min(left + width);
        let rows_width = left + width - rows_left;
        let profile_cluster = FootprintLane {
            left: rows_left + marker_width + marker_gap,
            width: (rows_width - 2.0 * (marker_width + marker_gap)).max(0.0),
        };
        let cluster_width = profile_cluster.width * 0.5;
        let sell_marker = (marker_width > 0.0).then_some(FootprintLane {
            left: rows_left,
            width: marker_width,
        });
        let sell_cluster = FootprintLane {
            left: profile_cluster.left,
            width: cluster_width,
        };
        let buy_cluster = FootprintLane {
            left: sell_cluster.right(),
            width: profile_cluster.right() - sell_cluster.right(),
        };
        let buy_marker = (marker_width > 0.0).then_some(FootprintLane {
            left: profile_cluster.right() + marker_gap,
            width: marker_width,
        });

        Self {
            sell_cluster,
            sell_marker,
            candle,
            buy_marker,
            buy_cluster,
            profile_cluster,
        }
    }

    /// A bar without rows: an ordinary candle in the middle of its slot.
    fn plain_candle(x_center: f32, width: f32) -> Self {
        let body = (width * 0.6).clamp(1.0, PLAIN_CANDLE_MAX_PX);
        let mut layout = Self::new(x_center, width, false);
        layout.candle = FootprintLane {
            left: x_center - body * 0.5,
            width: body,
        };
        layout
    }

    fn candle_center(self) -> f32 {
        self.candle.left + self.candle.width * 0.5
    }

    fn minimum_cluster_width(self) -> f32 {
        self.sell_cluster.width.min(self.buy_cluster.width)
    }
}

fn resolve_footprint_text_mode(
    column_width: f32,
    reserve_marker_lanes: bool,
    minimum_row_height: Option<f32>,
    maximum_content_chars: usize,
) -> FootprintTextMode {
    let layout = FootprintColumnLayout::new(0.0, column_width, reserve_marker_lanes);
    let required_width = FOOTPRINT_TEXT_HORIZONTAL_INSET_PX * 2.0
        + FOOTPRINT_TEXT_MIN_WIDTH_CHARS as f32 * (CHAR_W / TEXT_SIZE) * FOOTPRINT_TEXT_MIN_SIZE_PX;
    if layout.minimum_cluster_width() < required_width {
        return FootprintTextMode::Hidden;
    }

    let Some(minimum_row_height) = minimum_row_height else {
        return FootprintTextMode::Hidden;
    };
    if maximum_content_chars == 0 {
        return FootprintTextMode::Hidden;
    }

    let available_width = layout.minimum_cluster_width() - FOOTPRINT_TEXT_HORIZONTAL_INSET_PX * 2.0;
    let available_height = minimum_row_height - FOOTPRINT_TEXT_VERTICAL_INSET_PX;
    if available_width <= 0.0 || available_height <= 0.0 {
        return FootprintTextMode::Hidden;
    }

    let width_per_size = maximum_content_chars as f32 * (CHAR_W / TEXT_SIZE);
    let text_size = available_height
        .min(available_width / width_per_size)
        .min(TEXT_SIZE);
    let text_size = (text_size / FOOTPRINT_TEXT_SIZE_STEP_PX).floor() * FOOTPRINT_TEXT_SIZE_STEP_PX;

    if text_size >= FOOTPRINT_TEXT_MIN_SIZE_PX {
        FootprintTextMode::FixedSize(text_size)
    } else {
        FootprintTextMode::Hidden
    }
}

/// Compact marker for a delta-profile level with no sided aggressor volume,
/// following the hover readout's unavailable-delta rule (`"Δ unavailable"`,
/// `FootprintHoverReadout::from_summary`) in a form that fits a profile cell.
const DELTA_PROFILE_UNAVAILABLE_TEXT: &str = "Δ —";

/// Signed delta for one delta-profile level. A level holding only
/// unknown-side volume has no signed delta, so this returns `None` rather
/// than the fabricated `0.0` that `buy_qty - sell_qty` would produce.
fn delta_profile_delta(buy_qty: f64, sell_qty: f64, unknown_qty: f64) -> Option<f64> {
    if buy_qty == 0.0 && sell_qty == 0.0 && unknown_qty != 0.0 {
        None
    } else {
        Some(buy_qty - sell_qty)
    }
}

fn delta_profile_text(buy_qty: f64, sell_qty: f64, unknown_qty: f64) -> String {
    match delta_profile_delta(buy_qty, sell_qty, unknown_qty) {
        Some(delta) => abbr_large_numbers(delta),
        None => DELTA_PROFILE_UNAVAILABLE_TEXT.to_string(),
    }
}

fn footprint_text_content_lengths(
    cluster_kind: ClusterKind,
    sell_qty: f64,
    buy_qty: f64,
    unknown_qty: f64,
) -> [usize; 2] {
    let formatted_length = |quantity| abbr_large_numbers(quantity).chars().count();

    match cluster_kind {
        // Both sides are always written, an empty side as "0".
        ClusterKind::BidAsk => [
            abbr_compact(sell_qty).chars().count(),
            abbr_compact(buy_qty).chars().count(),
        ],
        ClusterKind::VolumeProfile => {
            let total_qty = sell_qty + buy_qty + unknown_qty;
            if total_qty > 0.0 {
                [formatted_length(total_qty), 0]
            } else {
                [0; 2]
            }
        }
        ClusterKind::DeltaProfile => [
            delta_profile_text(buy_qty, sell_qty, unknown_qty)
                .chars()
                .count(),
            0,
        ],
        ClusterKind::Table => [formatted_length(sell_qty), formatted_length(buy_qty)],
    }
}

/// Bid/ask cells with numbers: a black row, a box whose length is the
/// row's delta, and both sides always written. A side the imbalance marks
/// takes its bright highlight colour.
fn draw_footprint_bid_ask_numbers(
    frame: &mut PaintInputs,
    layout: FootprintColumnLayout,
    y: f32,
    row_height: f32,
    min_row_height: f32,
    sell_qty: f64,
    buy_qty: f64,
    text_size: f32,
    sides: Option<ImbalanceSides>,
    delta_scale: BidAskDeltaScale,
    palette: &Extended,
) {
    let row_height = row_height.max(min_row_height);
    let row_top = y - row_height * 0.5;
    let cell_height = (row_height - min_row_height).max(min_row_height);
    let profile = layout.profile_cluster;

    frame.fill_rectangle(
        Point::new(profile.left, row_top),
        Size::new(profile.width, cell_height),
        palette.background.base.color,
    );
    if let Some((ratio, is_buy)) = delta_box(sell_qty, buy_qty, delta_scale.max_abs_delta) {
        let width = (profile.width * ratio)
            .max(delta_scale.min_box_width)
            .min(profile.width);
        let side = if is_buy {
            palette.success.base.color
        } else {
            palette.danger.base.color
        };
        frame.fill_rectangle(
            Point::new(profile.left, row_top),
            Size::new(width, cell_height),
            side.scale_alpha(0.12 + 0.58 * ratio),
        );
        frame.stroke_rectangle(
            Point::new(profile.left, row_top),
            Size::new(width, cell_height),
            canvas::Stroke::default()
                .with_color(side.scale_alpha(0.35 + 0.45 * ratio))
                .with_width(delta_scale.outline_width),
        );
    }

    let (buy_highlight, sell_highlight) = style::flow_highlight(palette);
    let text_color = |marked: bool, highlight: iced::Color| {
        if marked {
            highlight
        } else {
            palette.background.base.text
        }
    };
    let sell_marked = sides.is_some_and(|sides| sides.sell);
    let buy_marked = sides.is_some_and(|sides| sides.buy);
    let text_y = y + text_size * 0.08;

    draw_footprint_text(
        frame,
        abbr_compact(sell_qty),
        Point::new(layout.sell_cluster.center(), text_y),
        text_size,
        text_color(sell_marked, sell_highlight),
        iced::Alignment::Center,
    );
    draw_footprint_text(
        frame,
        abbr_compact(buy_qty),
        Point::new(layout.buy_cluster.center(), text_y),
        text_size,
        text_color(buy_marked, buy_highlight),
        iced::Alignment::Center,
    );
}

fn draw_footprint_cluster_row(
    frame: &mut PaintInputs,
    cluster_kind: ClusterKind,
    layout: FootprintColumnLayout,
    y: f32,
    row_height: f32,
    min_row_height: f32,
    sell_qty: f64,
    buy_qty: f64,
    unknown_qty: f64,
    max_cluster_qty: f64,
    text_mode: FootprintTextMode,
    palette: &Extended,
    imbalance: Option<FootprintImbalance<'_>>,
    delta_scale: BidAskDeltaScale,
) {
    let sides = imbalance
        .as_ref()
        .map(|imbalance| imbalance.sides(sell_qty, buy_qty));
    match cluster_kind {
        ClusterKind::BidAsk => {
            // Too narrow for numbers: the overlay draws plain candles instead.
            if let Some(text_size) = text_mode.size() {
                draw_footprint_bid_ask_numbers(
                    frame,
                    layout,
                    y,
                    row_height,
                    min_row_height,
                    sell_qty,
                    buy_qty,
                    text_size,
                    sides,
                    delta_scale,
                    palette,
                );
            }
        }
        ClusterKind::VolumeProfile => draw_footprint_volume_profile_row(
            frame,
            layout,
            y,
            row_height,
            min_row_height,
            sell_qty,
            buy_qty,
            unknown_qty,
            max_cluster_qty,
            text_mode,
            palette,
        ),
        ClusterKind::DeltaProfile => draw_footprint_delta_profile_row(
            frame,
            layout,
            y,
            row_height,
            min_row_height,
            sell_qty,
            buy_qty,
            unknown_qty,
            max_cluster_qty,
            text_mode,
            palette,
        ),
        ClusterKind::Table => draw_footprint_table_row(
            frame,
            layout,
            y,
            row_height,
            min_row_height,
            sell_qty,
            buy_qty,
            max_cluster_qty,
            text_mode,
            palette,
        ),
    }

    let (Some(imbalance), Some(sides)) = (imbalance, sides) else {
        return;
    };
    if (!sides.sell && !sides.buy) || cluster_kind == ClusterKind::BidAsk {
        return;
    }

    let cell_height = (row_height.max(min_row_height) - min_row_height).max(min_row_height);
    let row_top = y - cell_height * 0.5;

    if sides.sell
        && let Some(marker) = layout.sell_marker
    {
        frame.fill_rectangle(
            Point::new(marker.left, row_top),
            Size::new(marker.width, cell_height),
            imbalance.color,
        );
    }
    if sides.buy
        && let Some(marker) = layout.buy_marker
    {
        frame.fill_rectangle(
            Point::new(marker.left, row_top),
            Size::new(marker.width, cell_height),
            imbalance.color,
        );
    }
}

fn draw_footprint_volume_profile_row(
    frame: &mut PaintInputs,
    layout: FootprintColumnLayout,
    y: f32,
    row_height: f32,
    min_row_height: f32,
    sell_qty: f64,
    buy_qty: f64,
    unknown_qty: f64,
    max_cluster_qty: f64,
    text_mode: FootprintTextMode,
    palette: &Extended,
) {
    let row_height = row_height.max(min_row_height);
    let cell_height = (row_height - min_row_height).max(min_row_height);
    let total_qty = sell_qty + buy_qty + unknown_qty;
    if total_qty <= 0.0 || max_cluster_qty <= 0.0 {
        return;
    }

    let total_width = ((total_qty / max_cluster_qty).clamp(0.0, 1.0) as f32
        * layout.profile_cluster.width)
        .max(min_row_height)
        .min(layout.profile_cluster.width);
    let sell_width = total_width * (sell_qty / total_qty) as f32;
    let buy_width = total_width * (buy_qty / total_qty) as f32;
    let text_size = text_mode.size();
    let bar_alpha = text_mode.bar_alpha();

    let unknown_width = total_width - sell_width - buy_width;
    let segments = [
        (sell_width, palette.danger.base.color),
        (buy_width, palette.success.base.color),
        (unknown_width, palette.background.strong.text),
    ];
    let mut left = layout.profile_cluster.left;
    for (width, color) in segments {
        if width > 0.0 {
            frame.fill_rectangle(
                Point::new(left, y - cell_height * 0.5),
                Size::new(width, cell_height),
                color.scale_alpha(bar_alpha),
            );
        }
        left += width.max(0.0);
    }

    draw_footprint_row_text(
        frame,
        total_qty,
        Point::new(
            layout.profile_cluster.left + FOOTPRINT_TEXT_HORIZONTAL_INSET_PX,
            y,
        ),
        text_size,
        palette,
        iced::Alignment::Start,
    );
}

fn draw_footprint_delta_profile_row(
    frame: &mut PaintInputs,
    layout: FootprintColumnLayout,
    y: f32,
    row_height: f32,
    min_row_height: f32,
    sell_qty: f64,
    buy_qty: f64,
    unknown_qty: f64,
    max_cluster_qty: f64,
    text_mode: FootprintTextMode,
    palette: &Extended,
) {
    let row_height = row_height.max(min_row_height);
    let cell_height = (row_height - min_row_height).max(min_row_height);
    let delta = delta_profile_delta(buy_qty, sell_qty, unknown_qty);
    let bar_width = match delta {
        Some(delta) if max_cluster_qty > 0.0 && delta != 0.0 => {
            ((delta.abs() / max_cluster_qty).clamp(0.0, 1.0) as f32 * layout.profile_cluster.width)
                .max(min_row_height)
                .min(layout.profile_cluster.width)
        }
        _ => 0.0,
    };
    let text_size = text_mode.size();
    let bar_alpha = text_mode.bar_alpha();

    if bar_width > 0.0 {
        frame.fill_rectangle(
            Point::new(layout.profile_cluster.left, y - cell_height * 0.5),
            Size::new(bar_width, cell_height),
            if delta.is_some_and(|delta| delta >= 0.0) {
                palette.success.base.color.scale_alpha(bar_alpha)
            } else {
                palette.danger.base.color.scale_alpha(bar_alpha)
            },
        );
    }

    let text_position = Point::new(
        layout.profile_cluster.left + FOOTPRINT_TEXT_HORIZONTAL_INSET_PX,
        y,
    );
    match delta {
        Some(delta) => draw_footprint_row_text(
            frame,
            delta,
            text_position,
            text_size,
            palette,
            iced::Alignment::Start,
        ),
        None => {
            if let Some(text_size) = text_size {
                draw_footprint_text(
                    frame,
                    DELTA_PROFILE_UNAVAILABLE_TEXT.to_string(),
                    text_position,
                    text_size,
                    palette.background.weakest.text,
                    iced::Alignment::Start,
                );
            }
        }
    }
}

fn draw_footprint_table_row(
    frame: &mut PaintInputs,
    layout: FootprintColumnLayout,
    y: f32,
    row_height: f32,
    min_row_height: f32,
    sell_qty: f64,
    buy_qty: f64,
    max_cluster_qty: f64,
    text_mode: FootprintTextMode,
    palette: &Extended,
) {
    let row_height = row_height.max(min_row_height);
    let cell_height = (row_height - min_row_height).max(min_row_height);
    let sell_alpha = footprint_volume_alpha(sell_qty, max_cluster_qty);
    let buy_alpha = footprint_volume_alpha(buy_qty, max_cluster_qty);
    let row_top = y - cell_height * 0.5;
    let sell_color = palette.danger.base.color.scale_alpha(sell_alpha);
    let buy_color = palette.success.base.color.scale_alpha(buy_alpha);
    let text_size = text_mode.size();
    let text_y = y + text_size.unwrap_or_default() * 0.08;

    frame.fill_rectangle(
        Point::new(layout.sell_cluster.left, row_top),
        Size::new(layout.sell_cluster.width, cell_height),
        palette.background.base.color,
    );
    frame.fill_rectangle(
        Point::new(layout.buy_cluster.left, row_top),
        Size::new(layout.buy_cluster.width, cell_height),
        palette.background.base.color,
    );
    frame.fill_rectangle(
        Point::new(layout.sell_cluster.left, row_top),
        Size::new(layout.sell_cluster.width, cell_height),
        sell_color,
    );
    frame.fill_rectangle(
        Point::new(layout.buy_cluster.left, row_top),
        Size::new(layout.buy_cluster.width, cell_height),
        buy_color,
    );

    if let Some(text_size) = text_size {
        let sell_text_color = footprint_table_text_color(sell_color, palette);
        draw_footprint_text(
            frame,
            abbr_large_numbers(sell_qty),
            Point::new(
                layout.sell_cluster.right() - FOOTPRINT_TEXT_HORIZONTAL_INSET_PX,
                text_y,
            ),
            text_size,
            sell_text_color,
            iced::Alignment::End,
        );
    }
    if let Some(text_size) = text_size {
        let buy_text_color = footprint_table_text_color(buy_color, palette);
        draw_footprint_text(
            frame,
            abbr_large_numbers(buy_qty),
            Point::new(
                layout.buy_cluster.left + FOOTPRINT_TEXT_HORIZONTAL_INSET_PX,
                text_y,
            ),
            text_size,
            buy_text_color,
            iced::Alignment::Start,
        );
    }

    if cell_height <= min_row_height {
        return;
    }
    let grid_color = palette.background.weakest.text.scale_alpha(0.32);
    frame.fill_rectangle(
        Point::new(layout.sell_cluster.left, row_top),
        Size::new(layout.sell_cluster.width, min_row_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(
            layout.sell_cluster.left,
            row_top + cell_height - min_row_height,
        ),
        Size::new(layout.sell_cluster.width, min_row_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(layout.buy_cluster.left, row_top),
        Size::new(layout.buy_cluster.width, min_row_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(
            layout.buy_cluster.left,
            row_top + cell_height - min_row_height,
        ),
        Size::new(layout.buy_cluster.width, min_row_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(layout.sell_cluster.left, row_top),
        Size::new(min_row_height, cell_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(layout.sell_cluster.right() - min_row_height, row_top),
        Size::new(min_row_height, cell_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(layout.buy_cluster.left, row_top),
        Size::new(min_row_height, cell_height),
        grid_color,
    );
    frame.fill_rectangle(
        Point::new(layout.buy_cluster.right() - min_row_height, row_top),
        Size::new(min_row_height, cell_height),
        grid_color,
    );
}

fn draw_footprint_row_text(
    frame: &mut PaintInputs,
    quantity: f64,
    position: Point,
    text_size: Option<f32>,
    palette: &Extended,
    align_x: iced::Alignment,
) {
    let Some(text_size) = text_size else {
        return;
    };

    draw_footprint_text(
        frame,
        abbr_large_numbers(quantity),
        position,
        text_size,
        palette.background.weakest.text,
        align_x,
    );
}

pub(super) fn draw_footprint_text(
    frame: &mut PaintInputs,
    content: String,
    position: Point,
    text_size: f32,
    color: iced::Color,
    align_x: iced::Alignment,
) {
    frame.fill_text(canvas::Text {
        content,
        position,
        color,
        size: text_size.into(),
        align_x: align_x.into(),
        align_y: iced::Alignment::Center.into(),
        font: style::AZERET_MONO,
        ..Default::default()
    });
}

fn footprint_volume_alpha(qty: f64, max_qty: f64) -> f32 {
    if max_qty > 0.0 {
        (qty / max_qty).clamp(0.0, 1.0) as f32
    } else {
        0.0
    }
}

/// Black or white, whichever reads better on `cell_color` composited over the
/// background.
pub(crate) fn contrast_text_color(cell_color: iced::Color, palette: &Extended) -> iced::Color {
    let cell_background = composite_color(cell_color, palette.background.base.color);
    let (black, white) = (iced::Color::BLACK, iced::Color::WHITE);

    if contrast_ratio(cell_background, black) > contrast_ratio(cell_background, white) {
        black
    } else {
        white
    }
}

fn footprint_table_text_color(cell_color: iced::Color, palette: &Extended) -> iced::Color {
    let cell_background = composite_color(cell_color, palette.background.base.color);
    let default_color = palette.background.weakest.text;
    let inverted_color = palette.background.base.color;

    if contrast_ratio(cell_background, inverted_color)
        > contrast_ratio(cell_background, default_color)
    {
        inverted_color
    } else {
        default_color
    }
}

/// Returns whether a footprint bar must render the incomplete-delta marker.
///
/// Contract (F012 amendment A1 + MODELS.md): when `incomplete == true`
/// (unknown-side volume present), the bar must be marked so a trader cannot
/// read its signed delta as complete. Bars without observed coverage
/// (`event_count == 0`, i.e. `delta_coverage == false`) and bars with collapsed
/// extrema (`ordered_extrema == false`) stay unmarked.
fn should_mark_incomplete_delta(summary: BarDeltaSummary) -> bool {
    summary.event_count > 0 && summary.ordered_extrema && summary.incomplete
}

/// Draws a short `"Δ?"` glyph near a footprint bar's top when its signed
/// delta summary is incomplete.
///
/// Contract (F012 amendment A1 + MODELS.md): marks bars that contain
/// unknown-side volume (`incomplete == true`) so a trader cannot read their
/// delta as complete, while leaving bars with missing coverage
/// (`delta_coverage == false` / `event_count == 0`) or collapsed extrema
/// (`ordered_extrema == false`) unmarked.
#[allow(clippy::too_many_arguments)]
fn draw_footprint_incomplete_delta_marker(
    frame: &mut PaintInputs,
    layout: FootprintColumnLayout,
    bar_top: f32,
    bar_bottom: f32,
    top_row_half_height: f32,
    primary_plot: Rectangle,
    text_mode: FootprintTextMode,
    palette: &Extended,
) {
    let primary_plot_bottom = primary_plot.y + primary_plot.height;
    let visual_bar_top = bar_top - top_row_half_height;
    if !layout.profile_cluster.left.is_finite()
        || !visual_bar_top.is_finite()
        || !bar_bottom.is_finite()
        || bar_bottom < primary_plot.y
        || visual_bar_top > primary_plot_bottom
    {
        return;
    }

    const MARKER_GLYPH: &str = "Δ?";
    const MARKER_CHARS: f32 = 2.0;
    let width_per_size = MARKER_CHARS * (CHAR_W / TEXT_SIZE);
    let max_size_for_column =
        ((layout.profile_cluster.width - FOOTPRINT_TEXT_HORIZONTAL_INSET_PX * 2.0).max(0.0)
            / width_per_size)
            .min(TEXT_SIZE);
    let marker_size = text_mode
        .size()
        .unwrap_or(TEXT_SIZE * 0.75)
        .max(8.0)
        .min(max_size_for_column);
    if marker_size < FOOTPRINT_TEXT_MIN_SIZE_PX {
        return;
    }

    let half_marker_height = marker_size * 0.5 + FOOTPRINT_TEXT_VERTICAL_INSET_PX;
    if primary_plot.height < half_marker_height * 2.0 {
        return;
    }
    let marker_y = (visual_bar_top - half_marker_height).clamp(
        primary_plot.y + half_marker_height,
        primary_plot_bottom - half_marker_height,
    );

    draw_footprint_text(
        frame,
        MARKER_GLYPH.to_owned(),
        Point::new(
            layout.profile_cluster.left + layout.profile_cluster.width * 0.5,
            marker_y,
        ),
        marker_size,
        palette.warning.base.color,
        iced::Alignment::Center,
    );
}

/// Price step zones are found at: one chart row, so a run of three means three
/// rows a trader can see. At the exchange's own tick a liquid market makes
/// dozens of three-tick runs in every bar.
fn footprint_zone_step(series: &KlineSeries) -> PriceStep {
    series.tick_size()
}

/// Price-space edges of a confirmed zone: half a native tick beyond the
/// lowest and highest qualifying levels. Derived only from the native step,
/// so the edges are identical at any display grouping (1x, 25x, ...).
fn footprint_zone_price_edges(
    low_price: Price,
    high_price: Price,
    native_step: PriceStep,
) -> Option<(f64, f64)> {
    if native_step.units <= 0 || high_price < low_price {
        return None;
    }
    let half_native = native_step.to_f64_lossy() * 0.5;
    let low_edge = low_price.to_f64() - half_native;
    let high_edge = high_price.to_f64() + half_native;
    (low_edge.is_finite() && high_edge.is_finite()).then_some((low_edge, high_edge))
}

/// Pixel-space vertical edges of a confirmed zone from the mapped level
/// centres and the native tick heights of the outward intervals at each
/// edge. Each edge sits half a native tick beyond its extreme level; no
/// grouped row height and no minimum-row inflation is applied, so a
/// sub-pixel native tick stays sub-pixel. "Outward" is price-relative, not
/// screen-relative: on an inverted Y axis (`y_high > y_low`) the high
/// edge expands downward and the low edge upward, producing the same
/// bounds as the mirrored non-inverted mapping.
fn footprint_zone_vertical_edges(
    y_high: f32,
    y_low: f32,
    high_native_row_height: f32,
    low_native_row_height: f32,
) -> Option<(f32, f32)> {
    if !y_high.is_finite()
        || !y_low.is_finite()
        || !high_native_row_height.is_finite()
        || !low_native_row_height.is_finite()
        || high_native_row_height <= 0.0
        || low_native_row_height <= 0.0
    {
        return None;
    }
    // Normal Y maps the high price above the low price (y_high <= y_low),
    // so outward is up for the high edge and down for the low edge.
    // Inverted Y reverses both directions; padding must still expand
    // outward in price space, never inward.
    let high_outward_sign = if y_low >= y_high { -1.0 } else { 1.0 };
    let high_edge = y_high + high_outward_sign * high_native_row_height * 0.5;
    let low_edge = y_low - high_outward_sign * low_native_row_height * 0.5;
    let top = high_edge.min(low_edge);
    let bottom = high_edge.max(low_edge);
    (bottom > top).then_some((top, bottom))
}

/// Maps a confirmed zone to its screen rectangle: from its origin bar to the
/// start of the closing (mitigation/expiry) bar, or to the end of the last
/// active bar while open. Open zones may end off-screen along the axis; the
/// caller's plot clip bounds the rectangle. Vertically the band spans from
/// half a native tick above the highest level to half a native tick below
/// the lowest level (see [`footprint_zone_vertical_edges`]), independent of
/// the grouped display step and of any minimum row height. Returns `None`
/// for non-finite or empty geometry.
fn confirmed_footprint_zone_rect(
    zone: &ConfirmedFootprintZone,
    scene: &Scene,
    series: &KlineSeries,
    anchor: Option<f32>,
    footprint_width: f32,
) -> Option<(Point, Size)> {
    let origin_unit = series.bar_unit_at_index(scene.x.axis, zone.identity.origin_index)?;
    let left = scene.map_x_plot(origin_unit) - footprint_width * 0.5;
    let right = match zone.extent.closure {
        FootprintZoneClosure::Mitigated { index } | FootprintZoneClosure::Expired { index } => {
            let closing_unit = series.bar_unit_at_index(scene.x.axis, index)?;
            scene.map_x_plot(closing_unit) - footprint_width * 0.5
        }
        FootprintZoneClosure::Open => {
            let last_unit =
                series.bar_unit_at_index(scene.x.axis, zone.extent.last_active_index)?;
            scene.map_x_plot(last_unit) + footprint_width * 0.5
        }
    };
    if !left.is_finite() || !right.is_finite() || right <= left {
        return None;
    }

    let native_step = footprint_zone_step(series);
    footprint_zone_price_edges(
        zone.identity.low_price,
        zone.identity.high_price,
        native_step,
    )?;
    let y_high =
        scene.map_primary_plot_with_anchor_f32(zone.identity.high_price.to_f32_lossy(), anchor);
    let y_low =
        scene.map_primary_plot_with_anchor_f32(zone.identity.low_price.to_f32_lossy(), anchor);
    // Native tick height of the interval above the highest level, and of
    // the interval below the lowest level (whose centre is one native step
    // under the low). Fall back to the other edge's height only where the
    // outward neighbour overflows the price range.
    let low_native_row_height = match zone.identity.low_price.checked_add_steps(-1, native_step) {
        Some(below_low) => row_height(scene, below_low, native_step, anchor),
        None => 0.0,
    };
    let high_native_row_height = row_height(scene, zone.identity.high_price, native_step, anchor);
    let high_native_row_height = if high_native_row_height > 0.0 {
        high_native_row_height
    } else {
        low_native_row_height
    };
    let low_native_row_height = if low_native_row_height > 0.0 {
        low_native_row_height
    } else if high_native_row_height > 0.0 {
        row_height(scene, zone.identity.low_price, native_step, anchor)
    } else {
        low_native_row_height
    };
    let (top, bottom) = footprint_zone_vertical_edges(
        y_high,
        y_low,
        high_native_row_height,
        low_native_row_height,
    )?;
    Some((Point::new(left, top), Size::new(right - left, bottom - top)))
}

fn footprint_zone_color(zone: &ConfirmedFootprintZone, palette: &Extended) -> iced::Color {
    match zone.identity.side {
        StackedImbalanceSide::Buy => palette.success.base.color,
        StackedImbalanceSide::Sell => palette.danger.base.color,
    }
}

/// Paints confirmed-zone highlight bands behind the footprint clusters. Bands
/// are drawn for every confirmed zone in the scan range, including under
/// screen coalescing, where only the pixel mapping changes.
#[allow(clippy::too_many_arguments)]
fn draw_confirmed_footprint_zone_bands(
    frame: &mut PaintInputs,
    zones: &[ConfirmedFootprintZone],
    scene: &Scene,
    series: &KlineSeries,
    anchor: Option<f32>,
    pixels: PixelGeometry,
    footprint_width: f32,
    palette: &Extended,
) {
    for zone in zones {
        let Some((origin, size)) =
            confirmed_footprint_zone_rect(zone, scene, series, anchor, footprint_width)
        else {
            continue;
        };
        let color = footprint_zone_color(zone, palette);
        frame.fill_rectangle(origin, size, color.scale_alpha(0.10));
        frame.stroke_rectangle(
            origin,
            size,
            canvas::Stroke::default()
                .with_color(color.scale_alpha(0.35))
                .with_width(pixels.quantized_stroke_width(1.0).0),
        );
    }
}

fn draw_footprint_candle(
    frame: &mut PaintInputs,
    layout: FootprintColumnLayout,
    y_open: f32,
    y_high: f32,
    y_low: f32,
    y_close: f32,
    pixels: PixelGeometry,
    color: iced::Color,
) {
    if [y_open, y_high, y_low, y_close, pixels.origin().y]
        .into_iter()
        .any(|value| !value.is_finite())
    {
        return;
    }
    let body = pixels.snapped_y_span(y_open, y_close);
    let wick = pixels.snapped_y_span(y_high, y_low);
    let lane = layout.candle;
    let body_px = ((lane.width * pixels.ratio()).round() as i32).max(1) | 1;
    let wick_px = (pixels.ratio().floor() as i32).max(1) | 1;
    for (span, width_px) in [(wick, wick_px), (body, body_px)] {
        frame.fill_rectangle(
            Point::new(
                pixels.centered_left(layout.candle_center(), width_px),
                span.start,
            ),
            Size::new(pixels.logical_width_from_physical(width_px), span.size),
            color,
        );
    }
}

/// Visible point range of the first series in scene units, shared by the
/// cluster overlay and the zones-only fallback so both scan identical
/// origins for confirmed zones.
fn footprint_visible_point_range(scene: &Scene, base_series: &KlineSeries) -> Option<Range<usize>> {
    scene.bar_units.first().map(|units| {
        let range = units.index_range(scene.x.min_unit, scene.x.max_unit);
        let (start, end) = (range.start, range.end);
        let end = end.min(units.values().len()).min(
            base_series
                .point_count()
                .saturating_sub(units.start_index()),
        );
        units.global_range(start..end)
    })
}

/// An absorption or exhaustion zone, from its bar to the bar that ended it or
/// else the latest bar. Confirmed zones are filled and edged more strongly.
#[allow(clippy::too_many_arguments)]
fn draw_order_flow_zone(
    frame: &mut PaintInputs,
    zone: &OrderFlowZone,
    scene: &Scene,
    series: &KlineSeries,
    anchor: Option<f32>,
    pixels: PixelGeometry,
    width: f32,
    palette: &Extended,
) {
    let last = zone.end.unwrap_or(series.point_count().saturating_sub(1));
    let (Some(from), Some(to)) = (
        series.bar_unit_at_index(scene.x.axis, zone.origin),
        series.bar_unit_at_index(scene.x.axis, last),
    ) else {
        return;
    };
    let left = scene.map_x_plot(from) - width * 0.5;
    let right = scene.map_x_plot(to) + width * 0.5;
    let top = scene.map_primary_plot_with_anchor_f32(zone.top.to_f32_lossy(), anchor);
    let bottom = scene.map_primary_plot_with_anchor_f32(zone.bottom.to_f32_lossy(), anchor);
    if !(left < right && top.is_finite() && bottom.is_finite()) {
        return;
    }
    let color = match zone.edge {
        BarEdge::High => palette.danger.base.color,
        BarEdge::Low => palette.success.base.color,
    };
    let (fill, border) = if zone.confirmed_at.is_some() {
        (0.18, 0.8)
    } else {
        (0.05, 0.35)
    };
    let origin = Point::new(left, top.min(bottom));
    let size = Size::new(
        right - left,
        (bottom - top)
            .abs()
            .max(pixels.logical_width_from_physical(1)),
    );
    frame.fill_rectangle(origin, size, color.scale_alpha(fill));
    frame.stroke_rectangle(
        origin,
        size,
        canvas::Stroke::default()
            .with_color(color.scale_alpha(border))
            .with_width(pixels.quantized_stroke_width(1.0).0),
    );
}

/// Confirmed zones whose origin may highlight into `visible_range`, shared
/// by the cluster overlay and the zones-only fallback. The derivation is
/// the M2.1 data-layer scan over pre-coalescing profiles, so zone identity
/// and boundaries are identical in both paths and under zoom/coalescing.
fn visible_confirmed_footprint_zones(
    base_series: &KlineSeries,
    visible_range: &Option<Range<usize>>,
    config: &FootprintImbalanceConfig,
) -> Vec<ConfirmedFootprintZone> {
    visible_range
        .clone()
        .map(|range| {
            confirmed_footprint_zones(
                base_series,
                footprint_zone_origin_range(range, base_series.point_count()),
                config,
            )
        })
        .unwrap_or_default()
}

pub(super) struct FootprintRenderer<'a> {
    pub(super) series: &'a [KlineSeries],
    pub(super) candlestick: &'a CandlestickConfig,
    pub(super) footprint: &'a FootprintConfig,
}

impl FootprintRenderer<'_> {
    pub(super) fn candlestick_color(
        &self,
        bullish: bool,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
    ) -> iced::Color {
        let slot = if bullish {
            CandlestickColorSlot::Bullish
        } else {
            CandlestickColorSlot::Bearish
        };
        crate::widget::resolve_theme_color(
            self.candlestick.colors.color_for(slot),
            palette,
            generated_accents,
        )
        .scale_alpha(self.candlestick.opacity_ratio())
    }

    /// Zones-only overlay for the CandleOnly / ClusterOverview fallback
    /// (bar spacing below [`FOOTPRINT_MIN_COLUMN_WIDTH_PX`]): bands and
    /// stats labels of confirmed zones are highlighted over the candles
    /// even though no footprint clusters render at that spacing. Zone
    /// derivation is shared with [`Self::fill_footprint_overlay`] via
    /// [`visible_confirmed_footprint_zones`], so identity and boundaries
    /// match the full footprint path exactly.
    pub(super) fn fill_confirmed_footprint_zones(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        palette: &Extended,
        pixels: PixelGeometry,
    ) {
        if !self.footprint.visible || !self.footprint.imbalance.show {
            return;
        }
        let Some(base_series) = self.series.first() else {
            return;
        };
        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let visible_range = footprint_visible_point_range(scene, base_series);
        let zones = visible_confirmed_footprint_zones(
            base_series,
            &visible_range,
            &self.footprint.imbalance,
        );
        if zones.is_empty() {
            return;
        }
        let footprint_width =
            (scene.logical_bar_spacing() - FOOTPRINT_CELL_INSET_PX * 2.0).max(1.0);
        let primary_plot = *scene.primary_plot();
        frame.with_clip(primary_plot, |frame| {
            draw_confirmed_footprint_zone_bands(
                frame,
                &zones,
                scene,
                base_series,
                anchor,
                pixels,
                footprint_width,
                palette,
            );
        });
    }

    /// Tags closed bars with their order-flow signals: above the bar for
    /// signals at its high, below for signals at its low. Absorption and
    /// exhaustion zones are drawn under the tags.
    pub(super) fn fill_order_flow_signals(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        palette: &Extended,
        pixels: PixelGeometry,
    ) {
        let config = &self.footprint.signals;
        let Some(series) = self.series.first() else {
            return;
        };
        let Some(visible) = footprint_visible_point_range(scene, series) else {
            return;
        };
        let overlay = order_flow_overlay(
            series,
            visible,
            footprint_zone_closed_point_count(series),
            config,
        );
        let signals = overlay.signals;
        if signals.is_empty() && overlay.zones.is_empty() {
            return;
        }

        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let width = (scene.logical_bar_spacing() - FOOTPRINT_CELL_INSET_PX * 2.0).max(1.0);
        let row_step = footprint_row_step(scene, series, anchor);
        let longest_tag = 3.0;
        let text_size = (width / (longest_tag * (CHAR_W / TEXT_SIZE))).min(TEXT_SIZE * 0.85);
        let shows_text = text_size >= ORDER_FLOW_TAG_MIN_SIZE_PX;
        let line_height = if shows_text {
            text_size + 2.0
        } else {
            ORDER_FLOW_DOT_PX + 2.0
        };
        frame.with_clip(*scene.primary_plot(), |frame| {
            for zone in &overlay.zones {
                draw_order_flow_zone(frame, zone, scene, series, anchor, pixels, width, palette);
            }
            let mut next = 0;
            scene.for_each_bar(self.series, |series_index, index, _, x_unit, point| {
                if series_index != 0 {
                    return;
                }
                while next < signals.len() && signals[next].index < index {
                    next += 1;
                }
                let x = scene.map_x_plot(x_unit);
                // Footprint rows reach past the wick, plain candles do not.
                let step = row_step;
                let has_rows = !point.footprint.trades.is_empty();
                let half_row = if has_rows {
                    row_height(scene, point.kline.high, step, anchor) * 0.5
                } else {
                    0.0
                };
                let mut stacked = [0usize; 2];
                while let Some(signal) = signals.get(next).filter(|signal| signal.index == index) {
                    next += 1;
                    let (price, direction, slot) = match signal.edge {
                        BarEdge::High => (point.kline.high, -1.0, 0),
                        BarEdge::Low => (point.kline.low, 1.0, 1),
                    };
                    let price = if has_rows {
                        price.round_to_step(step)
                    } else {
                        price
                    };
                    let edge_y = scene
                        .map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor)
                        + direction * half_row;

                    // An unfinished auction marks a price, not a direction.
                    let color = if signal.kind == OrderFlowSignalKind::UnfinishedAuction {
                        frame.fill_rectangle(
                            Point::new(x - width * 0.5, edge_y),
                            Size::new(width, pixels.logical_width_from_physical(1)),
                            palette.warning.base.color.scale_alpha(0.7),
                        );
                        palette.warning.base.color
                    } else if signal.favours_buyers() {
                        palette.success.strong.color
                    } else {
                        palette.danger.strong.color
                    };

                    let offset = (stacked[slot] as f32 + 0.5) * line_height + 3.0;
                    stacked[slot] += 1;
                    let y = edge_y + direction * offset;
                    if shows_text {
                        draw_footprint_text(
                            frame,
                            signal.kind.tag().to_owned(),
                            Point::new(x, y),
                            text_size,
                            color,
                            iced::Alignment::Center,
                        );
                    } else if signal.kind != OrderFlowSignalKind::UnfinishedAuction {
                        let size = ORDER_FLOW_DOT_PX.min(width);
                        frame.fill_rectangle(
                            Point::new(x - size * 0.5, y - size * 0.5),
                            Size::new(size, size),
                            color,
                        );
                    }
                }
            });
        });
    }

    pub(super) fn fill_footprint_overlay(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        draw_clusters: bool,
        pixels: PixelGeometry,
    ) {
        let Some(base_series) = self.series.first() else {
            return;
        };
        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let min_row_height = pixels.logical_width_from_physical(1);
        let in_visible_range =
            |x_unit: i64| x_unit >= scene.x.min_unit && x_unit <= scene.x.max_unit;
        let tick_size = footprint_row_step(scene, base_series, anchor);
        let mut rows_by_bar: BTreeMap<usize, KlineTrades> = BTreeMap::new();
        if draw_clusters {
            scene.for_each_bar(self.series, |series_index, index, _, x_unit, point| {
                if series_index == 0
                    && in_visible_range(x_unit)
                    && !point.footprint.trades.is_empty()
                {
                    rows_by_bar.insert(index, point.footprint.grouped_rows(tick_size));
                }
            });
        }
        let visible_point_range = footprint_visible_point_range(scene, base_series);
        let (lowest, highest) = scene.primary_domain_value_range();
        let max_cluster_qty = rows_by_bar
            .values()
            .map(|rows| rows.max_cluster_qty(self.footprint.cluster_kind, highest, lowest))
            .max()
            .unwrap_or_default()
            .to_f64();
        let max_abs_delta = rows_by_bar
            .values()
            .map(|rows| rows.max_cluster_qty(ClusterKind::DeltaProfile, highest, lowest))
            .max()
            .unwrap_or_default()
            .to_f64();

        let primary_plot = *scene.primary_plot();
        let footprint_width =
            (scene.logical_bar_spacing() - FOOTPRINT_CELL_INSET_PX * 2.0).max(1.0);
        let imbalance = self.footprint.imbalance.show.then(|| {
            (
                self.footprint.imbalance.threshold_percent,
                self.footprint.imbalance.ignore_zeros,
                crate::widget::resolve_theme_color(
                    self.footprint.imbalance.color,
                    palette,
                    generated_accents,
                ),
            )
        });
        let primary_plot_bottom = primary_plot.y + primary_plot.height;
        let mut minimum_row_height: Option<f32> = None;
        let mut maximum_content_chars = 0;
        {
            for rows in rows_by_bar.values() {
                for (price, group) in &rows.trades {
                    let row_height =
                        row_height(scene, *price, tick_size, anchor).max(min_row_height);
                    let y = scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
                    let cell_height = (row_height - min_row_height).max(min_row_height);
                    let row_top = y - cell_height * 0.5;
                    let row_bottom = row_top + cell_height;
                    if row_bottom < primary_plot.y || row_top > primary_plot_bottom {
                        continue;
                    }

                    minimum_row_height = Some(
                        minimum_row_height.map_or(row_height, |minimum| minimum.min(row_height)),
                    );

                    let [sell_chars, buy_chars] = footprint_text_content_lengths(
                        self.footprint.cluster_kind,
                        group.sell_qty.to_f64(),
                        group.buy_qty.to_f64(),
                        group.unknown_qty.to_f64(),
                    );
                    let row_max_chars = sell_chars.max(buy_chars);
                    if row_max_chars == 0 {
                        continue;
                    }

                    maximum_content_chars = maximum_content_chars.max(row_max_chars);
                }
            }
        }
        // Bid/ask numbers carry the imbalance in their colour and need no lanes.
        let bid_ask = self.footprint.cluster_kind == ClusterKind::BidAsk;
        let reserve_marker_lanes = imbalance.is_some() && !bid_ask;
        let text_mode = resolve_footprint_text_mode(
            footprint_width,
            reserve_marker_lanes,
            minimum_row_height,
            maximum_content_chars,
        );
        // Bid/ask rows are nothing without their numbers, so a chart zoomed
        // out past them shows ordinary candles.
        if bid_ask && text_mode.size().is_none() {
            rows_by_bar.clear();
        }
        let min_delta_box_width = pixels.logical_width_from_physical(3);
        let delta_outline_width = pixels.quantized_stroke_width(1.0).0;
        let draw_candlesticks = self.candlestick.visible
            && matches!(scene.primary.mark, MarkKind::Candle | MarkKind::Bar(_));

        // Confirmed zones reuse the diagonal-imbalance configuration and are
        // found at the chart's own row step. The origin scan reaches back one
        // maximum extension so zones born just before the viewport still
        // highlight into it.
        let footprint_zones = if draw_clusters && self.footprint.imbalance.show {
            visible_confirmed_footprint_zones(
                base_series,
                &visible_point_range,
                &self.footprint.imbalance,
            )
        } else {
            Vec::new()
        };

        frame.with_clip(primary_plot, |frame| {
            draw_confirmed_footprint_zone_bands(
                frame,
                &footprint_zones,
                scene,
                base_series,
                anchor,
                pixels,
                footprint_width,
                palette,
            );
            scene.for_each_bar(
                self.series,
                |series_index, index, _series, x_unit, point| {
                    if series_index != 0 || !in_visible_range(x_unit) {
                        return;
                    }

                    let series_anchor = scene
                        .primary
                        .series_percent_anchors
                        .first()
                        .copied()
                        .flatten();
                    let y_open = scene.map_primary_plot_with_anchor_f32(
                        point.kline.open.to_f32_lossy(),
                        series_anchor,
                    );
                    let y_high = scene.map_primary_plot_with_anchor_f32(
                        point.kline.high.to_f32_lossy(),
                        series_anchor,
                    );
                    let y_low = scene.map_primary_plot_with_anchor_f32(
                        point.kline.low.to_f32_lossy(),
                        series_anchor,
                    );
                    let y_close = scene.map_primary_plot_with_anchor_f32(
                        point.kline.close.to_f32_lossy(),
                        series_anchor,
                    );
                    let rows = rows_by_bar.get(&index);
                    let x_center = scene.map_x_plot(x_unit);
                    let layout = if rows.is_some() {
                        FootprintColumnLayout::new(x_center, footprint_width, reserve_marker_lanes)
                    } else {
                        FootprintColumnLayout::plain_candle(x_center, footprint_width)
                    };

                    if let Some(footprint) = rows {
                        let cluster_scale = self.footprint.cluster_scaling.effective_qty(
                            max_cluster_qty,
                            footprint.max_cluster_qty_all(self.footprint.cluster_kind),
                        );
                        let delta_scale = BidAskDeltaScale {
                            max_abs_delta: self.footprint.cluster_scaling.effective_qty(
                                max_abs_delta,
                                footprint.max_cluster_qty_all(ClusterKind::DeltaProfile),
                            ),
                            min_box_width: min_delta_box_width,
                            outline_width: delta_outline_width,
                        };
                        let min_imbalance_volume = self.footprint.imbalance.min_volume(
                            point.bar_delta_summary().total_qty.to_f64()
                                / footprint.trades.len().max(1) as f64,
                        );
                        for (price, group) in &footprint.trades {
                            let row_height =
                                row_height(scene, *price, tick_size, anchor).max(min_row_height);
                            let y = scene
                                .map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
                            if !text_mode.row_intersects_plot(
                                y,
                                row_height,
                                min_row_height,
                                primary_plot,
                            ) {
                                continue;
                            }
                            draw_footprint_cluster_row(
                                frame,
                                self.footprint.cluster_kind,
                                layout,
                                y,
                                row_height,
                                min_row_height,
                                group.sell_qty.to_f64(),
                                group.buy_qty.to_f64(),
                                group.unknown_qty.to_f64(),
                                cluster_scale,
                                text_mode,
                                palette,
                                imbalance.map(|(threshold_percent, ignore_zeros, color)| {
                                    FootprintImbalance::new(
                                        footprint,
                                        *price,
                                        tick_size,
                                        threshold_percent,
                                        ignore_zeros,
                                        min_imbalance_volume,
                                        color,
                                    )
                                }),
                                delta_scale,
                            );
                        }
                    }

                    if let Some(poc) = rows
                        .and_then(KlineTrades::poc_price)
                        .filter(|_| self.footprint.poc.show_poc && text_mode.size().is_some())
                    {
                        let y = scene.map_primary_plot_with_anchor_f32(poc.to_f32_lossy(), anchor);
                        let height = row_height(scene, poc, tick_size, anchor) - min_row_height;
                        frame.stroke_rectangle(
                            Point::new(layout.profile_cluster.left, y - height * 0.5),
                            Size::new(layout.profile_cluster.width, height),
                            canvas::Stroke::default()
                                .with_color(palette.warning.base.color.scale_alpha(0.9))
                                .with_width(pixels.quantized_stroke_width(1.0).0),
                        );
                    }

                    if draw_candlesticks {
                        draw_footprint_candle(
                            frame,
                            layout,
                            y_open,
                            y_high,
                            y_low,
                            y_close,
                            pixels,
                            self.candlestick_color(
                                point.kline.close >= point.kline.open,
                                palette,
                                generated_accents,
                            ),
                        );
                    }

                    // Read the bar's delta summary once (O(1)) and mark incomplete
                    // directional-delta bars near their top; missing-coverage and
                    // collapsed-extrema bars stay unmarked per F012 A1 / MODELS.md.
                    let delta_summary = point.bar_delta_summary();
                    if draw_clusters && should_mark_incomplete_delta(delta_summary) {
                        let top_row_half_height =
                            row_height(scene, point.kline.high, tick_size, series_anchor)
                                .max(min_row_height)
                                * 0.5;
                        draw_footprint_incomplete_delta_marker(
                            frame,
                            layout,
                            y_high.min(y_low),
                            y_high.max(y_low),
                            top_row_half_height,
                            primary_plot,
                            text_mode,
                            palette,
                        );
                    }
                },
            );
        });
    }

    pub(super) fn fill_footprint_poc_overlay(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        if !self.footprint.visible {
            return;
        }

        let config = self.footprint.poc;
        if !config.show_poc && !config.show_npoc {
            return;
        }
        let Some(base_series) = self.series.first() else {
            return;
        };
        let point_count = base_series.point_count();
        let (earliest, latest) = match scene.x.axis {
            XAxis::Time { .. } => {
                let (Some(earliest), Some(latest)) = (
                    scene.x.axis.time_from_unit(scene.x.min_unit),
                    scene.x.axis.time_from_unit(scene.x.max_unit),
                ) else {
                    return;
                };
                (earliest, latest)
            }
            XAxis::Tick { .. } => {
                let to_forward_index = |unit: i64| {
                    scene
                        .x
                        .axis
                        .tick_from_unit(unit)
                        .map(|from_latest| {
                            point_count
                                .saturating_sub(1)
                                .saturating_sub(from_latest.as_u64() as usize)
                        })
                        .unwrap_or_default()
                };
                (
                    UnixMs::new(to_forward_index(scene.x.min_unit) as u64),
                    UnixMs::new(to_forward_index(scene.x.max_unit) as u64),
                )
            }
        };
        let lines = base_series.footprint_poc_lines(earliest, latest);
        if lines.is_empty() {
            return;
        }

        let primary_plot = *scene.primary_plot();
        let tick_size = base_series.tick_size();
        let min_row_height = pixels.logical_width_from_physical(1);
        // Lines start beside a footprint column, not across its numbers.
        let line_inset = if scene.logical_bar_spacing() >= FOOTPRINT_MIN_COLUMN_WIDTH_PX {
            scene.logical_bar_spacing() * 0.5
        } else {
            0.0
        };
        let naked_line_end = primary_plot.x + primary_plot.width;
        let npoc_color = crate::widget::resolve_theme_color(
            config.colors.color_for(FootprintPocColorSlot::Npoc),
            palette,
            generated_accents,
        )
        .scale_alpha(0.4);
        let poc_color = crate::widget::resolve_theme_color(
            config.colors.color_for(FootprintPocColorSlot::Poc),
            palette,
            generated_accents,
        )
        .scale_alpha(0.3);
        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let x_for_time = |value: UnixMs| -> Option<f32> {
            scene
                .x
                .axis
                .unit_from_time_f32(value)
                .map(|unit| scene.map_x_plot_f32(unit))
        };
        let x_for_tick_from_latest = |value: UnixMs| -> Option<f32> {
            Some(
                scene
                    .x
                    .axis
                    .unit_from_tick(TickIndex::from_u64(value.as_u64())) as f32,
            )
            .map(|unit| scene.map_x_plot_f32(unit))
        };
        let x_for_tick_start = |value: UnixMs| -> Option<f32> {
            let index = usize::try_from(value.as_u64()).ok()?;
            let from_latest = point_count.checked_sub(index.checked_add(1)?)?;
            x_for_tick_from_latest(UnixMs::new(from_latest as u64))
        };
        frame.with_clip(primary_plot, |frame| {
            for line in lines {
                let start_x = match scene.x.axis {
                    XAxis::Time { .. } => x_for_time(line.start),
                    XAxis::Tick { .. } => x_for_tick_start(line.start),
                };
                let Some(start_x) = start_x.map(|x| x + line_inset) else {
                    continue;
                };
                let (end_x, color) = match line.poc.status {
                    NPoc::Naked if config.show_poc || config.show_npoc => {
                        (naked_line_end, npoc_color)
                    }
                    NPoc::Filled { at } if config.show_poc => {
                        let x = match at {
                            PocFillAt::Time(time) => x_for_time(time),
                            PocFillAt::TickBar(index) => {
                                x_for_tick_start(UnixMs::new(index as u64))
                            }
                        };
                        (x.unwrap_or(naked_line_end), poc_color)
                    }
                    NPoc::Filled { .. } => continue,
                    NPoc::None => continue,
                    _ => continue,
                };
                if !start_x.is_finite() || !end_x.is_finite() {
                    continue;
                }

                let poc_y =
                    scene.map_primary_plot_with_anchor_f32(line.poc.price.to_f32_lossy(), anchor);
                if !poc_y.is_finite() {
                    continue;
                }
                let poc_price = line.poc.price;
                let Some(line) = pixels.positive_x_span(start_x, end_x) else {
                    continue;
                };
                let raw_line_height = row_height(scene, poc_price, tick_size, anchor)
                    .abs()
                    .max(min_row_height)
                    .min(1.0_f32.max(min_row_height));
                let line_span = pixels
                    .snapped_y_span(poc_y - raw_line_height * 0.5, poc_y + raw_line_height * 0.5);
                frame.fill_rectangle(
                    Point::new(line.start, line_span.start),
                    Size::new(line.size, line_span.size),
                    color,
                );
            }
        });
    }

    /// The confirmed zone under the cursor, if the bar is inside one.
    fn zone_at_cursor(
        &self,
        scene: &Scene,
        series: &KlineSeries,
        index: usize,
        y: f32,
    ) -> Option<ConfirmedFootprintZone> {
        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        visible_confirmed_footprint_zones(
            series,
            &Some(index..index + 1),
            &self.footprint.imbalance,
        )
        .into_iter()
        .filter(|zone| zone.is_active_at(index))
        .find(|zone| {
            confirmed_footprint_zone_rect(zone, scene, series, anchor, 1.0)
                .is_some_and(|(origin, size)| y >= origin.y && y <= origin.y + size.height)
        })
    }

    /// Paints a compact hover tooltip near the hovered footprint bar showing
    /// its signed-delta contract (`delta`, intrabar `H`/`L` or `"—"`, and
    /// `"incomplete"` when unknown-side volume is present, or `"no trades"`
    /// when `event_count == 0`).
    pub(super) fn fill_hover_delta_tooltip(
        &self,
        frame: &mut PaintInputs,
        scene: &Scene,
        palette: &Extended,
        trade_data_enabled: bool,
    ) {
        if !trade_data_enabled
            || !self.footprint.visible
            || scene.logical_bar_spacing() < FOOTPRINT_MIN_COLUMN_WIDTH_PX
        {
            return;
        }
        if !scene.interaction.readouts_visible() {
            return;
        }
        let Some(cursor) = scene.interaction.cursor else {
            return;
        };
        if cursor.panel_index != scene.primary.panel_index {
            return;
        }

        let primary_plot = *scene.primary_plot();
        let plot_origin = scene.layout.regions.plot;
        let plot_rect = Rectangle {
            x: plot_origin.x + primary_plot.x,
            y: plot_origin.y + primary_plot.y,
            width: primary_plot.width,
            height: primary_plot.height,
        };
        if !plot_rect.x.is_finite()
            || !plot_rect.y.is_finite()
            || !plot_rect.width.is_finite()
            || !plot_rect.height.is_finite()
        {
            return;
        }

        let cursor_x = plot_origin.x + cursor.x_plot;
        let cursor_y = plot_origin.y + cursor.y_plot;
        if !cursor_x.is_finite()
            || !cursor_y.is_finite()
            || cursor_x < plot_rect.x
            || cursor_x > plot_rect.x + plot_rect.width
            || cursor_y < plot_rect.y
            || cursor_y > plot_rect.y + plot_rect.height
        {
            return;
        }

        if cursor.x_unit < scene.x.min_unit || cursor.x_unit > scene.x.max_unit {
            return;
        }
        let Some(base_series) = self.series.first() else {
            return;
        };
        let Some(units) = scene.bar_units.first() else {
            return;
        };
        let Ok(local_index) = units.values().binary_search(&cursor.x_unit) else {
            return;
        };
        let Some(global_index) = units.global_index(local_index) else {
            return;
        };
        let Some(point) = base_series.point_at(global_index) else {
            return;
        };

        let bar_x_center = plot_origin.x + scene.map_x_plot(cursor.x_unit);
        let col_half_width =
            (scene.logical_bar_spacing() - FOOTPRINT_CELL_INSET_PX * 2.0).max(1.0) * 0.5;
        let series_anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let y_high = plot_origin.y
            + scene
                .map_primary_plot_with_anchor_f32(point.kline.high.to_f32_lossy(), series_anchor);
        let y_low = plot_origin.y
            + scene.map_primary_plot_with_anchor_f32(point.kline.low.to_f32_lossy(), series_anchor);
        if !bar_x_center.is_finite() || !y_high.is_finite() || !y_low.is_finite() {
            return;
        }
        let bar_top = y_high.min(y_low);
        let bar_bottom = y_high.max(y_low);
        if bar_x_center + col_half_width < plot_rect.x
            || bar_x_center - col_half_width > plot_rect.x + plot_rect.width
            || bar_bottom < plot_rect.y
            || bar_top > plot_rect.y + plot_rect.height
        {
            return;
        }

        // O(1) summary read once per frame for the hovered bar.
        let summary = point.bar_delta_summary();
        let mut readout = FootprintHoverReadout::from_summary(summary);
        if self.footprint.imbalance.show
            && let Some(zone) =
                self.zone_at_cursor(scene, base_series, global_index, cursor_y - plot_origin.y)
        {
            readout.secondary_text = Some(format!("Stacked zone: {}", zone.stats.label()));
        }

        const H_PAD: f32 = 8.0;
        const V_PAD: f32 = 5.0;
        const LINE_GAP: f32 = 3.0;
        const INCOMPLETE_GAP: f32 = 8.0;
        const TOOLTIP_GAP: f32 = 8.0;
        const PLOT_INSET: f32 = 6.0;
        const LINE_HEIGHT: f32 = TEXT_SIZE + 2.0;

        let line1_width = readout.primary_text.chars().count() as f32 * CHAR_W
            + readout.incomplete_text.map_or(0.0, |label| {
                INCOMPLETE_GAP + label.chars().count() as f32 * CHAR_W
            });
        let line2_width = readout
            .secondary_text
            .as_deref()
            .map_or(0.0, |text| text.chars().count() as f32 * CHAR_W);
        let panel_width = line1_width.max(line2_width) + H_PAD * 2.0;
        let panel_height = if readout.secondary_text.is_some() {
            V_PAD * 2.0 + LINE_HEIGHT * 2.0 + LINE_GAP
        } else {
            V_PAD * 2.0 + LINE_HEIGHT
        };

        if plot_rect.width < panel_width + PLOT_INSET * 2.0
            || plot_rect.height < panel_height + PLOT_INSET * 2.0
        {
            return;
        }

        let min_x = plot_rect.x + PLOT_INSET;
        let max_x = plot_rect.x + plot_rect.width - panel_width - PLOT_INSET;
        let right_x = bar_x_center + col_half_width + TOOLTIP_GAP;
        let left_x = bar_x_center - col_half_width - TOOLTIP_GAP - panel_width;
        let panel_x = if right_x <= max_x {
            right_x
        } else if left_x >= min_x {
            left_x
        } else {
            right_x.clamp(min_x, max_x)
        };

        let min_y = plot_rect.y + PLOT_INSET;
        let max_y = plot_rect.y + plot_rect.height - panel_height - PLOT_INSET;
        let preferred_y = cursor_y - panel_height - TOOLTIP_GAP;
        let fallback_y = cursor_y + TOOLTIP_GAP;
        let panel_y = if preferred_y >= min_y {
            preferred_y.min(max_y)
        } else {
            fallback_y.clamp(min_y, max_y)
        };

        let border_color = if readout.incomplete_text.is_some() {
            palette.warning.base.color.scale_alpha(0.75)
        } else {
            palette.background.stronger.color
        };

        frame.with_clip(plot_rect, |frame| {
            frame.fill_rectangle(
                Point::new(panel_x, panel_y),
                Size::new(panel_width, panel_height),
                palette.background.strong.color,
            );
            frame.stroke_rectangle(
                Point::new(panel_x, panel_y),
                Size::new(panel_width, panel_height),
                canvas::Stroke::default()
                    .with_color(border_color)
                    .with_width(1.0),
            );

            let line1_y = panel_y + V_PAD + LINE_HEIGHT * 0.5;
            let primary_color = if readout.no_trades {
                palette.secondary.strong.color
            } else {
                palette.background.strong.text
            };
            draw_footprint_text(
                frame,
                readout.primary_text,
                Point::new(panel_x + H_PAD, line1_y),
                TEXT_SIZE,
                primary_color,
                iced::Alignment::Start,
            );
            if let Some(incomplete_label) = readout.incomplete_text {
                draw_footprint_text(
                    frame,
                    incomplete_label.to_owned(),
                    Point::new(panel_x + panel_width - H_PAD, line1_y),
                    TEXT_SIZE,
                    palette.warning.base.color,
                    iced::Alignment::End,
                );
            }
            if let Some(secondary_text) = readout.secondary_text {
                let line2_y = panel_y + V_PAD + LINE_HEIGHT + LINE_GAP + LINE_HEIGHT * 0.5;
                draw_footprint_text(
                    frame,
                    secondary_text,
                    Point::new(panel_x + H_PAD, line2_y),
                    TEXT_SIZE,
                    palette.secondary.strong.color,
                    iced::Alignment::Start,
                );
            }
        });
    }
}

pub(crate) const FOOTPRINT_CELL_INSET_PX: f32 = 2.0;
pub(crate) const FOOTPRINT_MIN_COLUMN_WIDTH_PX: f32 = 24.0;
/// Columns at least this wide are given rows tall enough for numbers.
const FOOTPRINT_NUMBERS_FROM_PX: f32 = 58.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FootprintHoverReadout {
    primary_text: String,
    secondary_text: Option<String>,
    incomplete_text: Option<&'static str>,
    no_trades: bool,
}

impl FootprintHoverReadout {
    fn from_summary(summary: BarDeltaSummary) -> Self {
        if summary.event_count == 0 {
            return Self {
                primary_text: "no trades".to_string(),
                secondary_text: None,
                incomplete_text: None,
                no_trades: true,
            };
        }

        // Trades were observed, but none carried a sided aggressor: the
        // signed delta is unknown, so say so instead of showing a zero
        // that would fabricate a balanced bar.
        if summary.buy_count == 0 && summary.sell_count == 0 {
            return Self {
                primary_text: "Δ unavailable".to_string(),
                secondary_text: Some("H —  L —".to_string()),
                incomplete_text: Some("incomplete"),
                no_trades: false,
            };
        }

        let delta_text = format!("Δ {}", format_signed_delta(summary.delta));
        let extrema_text = if summary.ordered_extrema && !summary.incomplete {
            format!(
                "H {}  L {}",
                format_signed_delta(summary.delta_high),
                format_signed_delta(summary.delta_low),
            )
        } else {
            "H —  L —".to_string()
        };

        Self {
            primary_text: delta_text,
            secondary_text: Some(extrema_text),
            incomplete_text: summary.incomplete.then_some("incomplete"),
            no_trades: false,
        }
    }
}

fn format_signed_delta(qty: Qty) -> String {
    format_signed_value(qty.to_f64())
}

fn format_signed_value(value: f64) -> String {
    let formatted = abbr_large_numbers(value);
    if formatted == "0" || formatted == "-0" || formatted.is_empty() {
        "0".to_string()
    } else if value > 0.0 && !formatted.starts_with('+') {
        format!("+{formatted}")
    } else {
        formatted
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::chart::kline::footprint::TradeSide;

    #[test]
    fn incomplete_delta_marker_respects_coverage_and_collapsed_extrema() {
        let missing = BarDeltaSummary::default();
        assert!(!should_mark_incomplete_delta(missing));

        let complete = BarDeltaSummary::from_events([
            (TradeSide::Buy, Qty::from_f64(2.0)),
            (TradeSide::Sell, Qty::from_f64(1.0)),
        ]);
        assert!(!should_mark_incomplete_delta(complete));

        let incomplete = BarDeltaSummary::from_events([
            (TradeSide::Buy, Qty::from_f64(2.0)),
            (TradeSide::Unknown, Qty::from_f64(1.0)),
        ]);
        assert!(should_mark_incomplete_delta(incomplete));

        let collapsed = BarDeltaSummary {
            ordered_extrema: false,
            ..incomplete
        };
        assert!(!should_mark_incomplete_delta(collapsed));

        let no_coverage_incomplete = BarDeltaSummary {
            event_count: 0,
            ..incomplete
        };
        assert!(!should_mark_incomplete_delta(no_coverage_incomplete));
    }

    #[test]
    fn hover_delta_readout_respects_honesty_contract() {
        let missing = BarDeltaSummary::default();
        assert_eq!(
            FootprintHoverReadout::from_summary(missing),
            FootprintHoverReadout {
                primary_text: "no trades".to_string(),
                secondary_text: None,
                incomplete_text: None,
                no_trades: true,
            }
        );

        let complete = BarDeltaSummary::from_events([
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Sell, Qty::from_f64(3.0)),
        ]);
        assert_eq!(
            FootprintHoverReadout::from_summary(complete),
            FootprintHoverReadout {
                primary_text: "Δ +2.00".to_string(),
                secondary_text: Some("H +5.00  L 0".to_string()),
                incomplete_text: None,
                no_trades: false,
            }
        );

        let incomplete = BarDeltaSummary::from_events([
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Unknown, Qty::from_f64(2.0)),
        ]);
        assert_eq!(
            FootprintHoverReadout::from_summary(incomplete),
            FootprintHoverReadout {
                primary_text: "Δ +5.00".to_string(),
                secondary_text: Some("H —  L —".to_string()),
                incomplete_text: Some("incomplete"),
                no_trades: false,
            }
        );

        let collapsed = BarDeltaSummary {
            ordered_extrema: false,
            ..complete
        };
        assert_eq!(
            FootprintHoverReadout::from_summary(collapsed),
            FootprintHoverReadout {
                primary_text: "Δ +2.00".to_string(),
                secondary_text: Some("H —  L —".to_string()),
                incomplete_text: None,
                no_trades: false,
            }
        );

        let collapsed_incomplete = BarDeltaSummary {
            ordered_extrema: false,
            ..incomplete
        };
        assert_eq!(
            FootprintHoverReadout::from_summary(collapsed_incomplete),
            FootprintHoverReadout {
                primary_text: "Δ +5.00".to_string(),
                secondary_text: Some("H —  L —".to_string()),
                incomplete_text: Some("incomplete"),
                no_trades: false,
            }
        );

        let no_coverage_incomplete = BarDeltaSummary {
            event_count: 0,
            ..incomplete
        };
        assert_eq!(
            FootprintHoverReadout::from_summary(no_coverage_incomplete),
            FootprintHoverReadout {
                primary_text: "no trades".to_string(),
                secondary_text: None,
                incomplete_text: None,
                no_trades: true,
            }
        );
    }

    #[test]
    fn missing_side_data_shows_unavailable_not_zero_delta() {
        let unknown_only = BarDeltaSummary::from_events([
            (TradeSide::Unknown, Qty::from_f64(2.0)),
            (TradeSide::Unknown, Qty::from_f64(1.5)),
        ]);
        // No side is ever fabricated: sided quantities stay zero.
        assert_eq!(unknown_only.buy_qty, Qty::ZERO);
        assert_eq!(unknown_only.sell_qty, Qty::ZERO);
        assert_eq!(unknown_only.unknown_qty, Qty::from_f64(3.5));

        let readout = FootprintHoverReadout::from_summary(unknown_only);
        assert!(
            readout.primary_text.contains("unavailable"),
            "delta with no sided trades must read unavailable, got {:?}",
            readout.primary_text
        );
        assert!(
            !readout.primary_text.contains('0'),
            "delta must not be presented as zero, got {:?}",
            readout.primary_text
        );
        assert_eq!(readout.incomplete_text, Some("incomplete"));
        assert!(!readout.no_trades);
    }

    #[test]
    fn delta_profile_row_marks_unavailable_levels() {
        // A level holding only unknown-side volume has no signed delta:
        // it must be marked unavailable, never rendered as a zero delta.
        assert_eq!(delta_profile_delta(0.0, 0.0, 3.5), None);
        let unavailable = delta_profile_text(0.0, 0.0, 3.5);
        assert_ne!(unavailable, "0");
        assert!(
            unavailable.contains('—'),
            "unknown-only level must be marked unavailable, got {unavailable:?}"
        );
        // The text-sizing pass must budget for the marker, not for "0".
        assert_eq!(
            footprint_text_content_lengths(ClusterKind::DeltaProfile, 0.0, 0.0, 3.5),
            [unavailable.chars().count(), 0]
        );

        // Sided levels keep their signed delta, including empty-but-sided
        // levels and mixed levels (incompleteness is marked at bar level).
        assert_eq!(delta_profile_delta(5.0, 3.0, 0.0), Some(2.0));
        assert_eq!(delta_profile_delta(5.0, 3.0, 2.0), Some(2.0));
        assert_eq!(delta_profile_delta(3.0, 5.0, 0.0), Some(-2.0));
        assert_eq!(delta_profile_delta(4.0, 4.0, 0.0), Some(0.0));
        assert_eq!(delta_profile_text(5.0, 3.0, 0.0), abbr_large_numbers(2.0));
    }

    fn zone_test_series(
        origin_trades: &[(bool, f64, f64)],
        subsequent_ranges: &[(f64, f64)],
    ) -> KlineSeries {
        zone_test_series_at(UnixMs::new(60_000), origin_trades, subsequent_ranges, None)
    }

    fn zone_test_series_at(
        bar_time: UnixMs,
        origin_trades: &[(bool, f64, f64)],
        subsequent_ranges: &[(f64, f64)],
        final_bar_time: Option<UnixMs>,
    ) -> KlineSeries {
        use data::chart::Basis;
        use data::chart::kline::SeriesColor;
        use exchange::adapter::Exchange;
        use exchange::unit::MinTicksize;
        use exchange::{Kline, Ticker, TickerInfo, Timeframe, Trade, Volume};

        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let base_step = PriceStep::from(MinTicksize::new(0));
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, base_step);
        let total_qty: f64 = origin_trades.iter().map(|trade| trade.2).sum();
        let mut klines = vec![Kline::new(
            bar_time,
            100.0,
            103.0,
            99.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(total_qty)),
            ticker_info.min_ticksize,
        )];
        for (index, &(high, low)) in subsequent_ranges.iter().enumerate() {
            let mid = (high + low) * 0.5;
            let time = if let Some(final_time) = final_bar_time
                && index + 1 == subsequent_ranges.len()
            {
                final_time
            } else {
                UnixMs::new(bar_time.as_u64() + (index as u64 + 1) * 60_000)
            };
            klines.push(Kline::new(
                time,
                mid,
                high,
                low,
                mid,
                Volume::TotalOnly(Qty::ZERO),
                ticker_info.min_ticksize,
            ));
        }
        series.insert_klines(&klines, basis);
        let timed_trades: Vec<Trade> = origin_trades
            .iter()
            .enumerate()
            .map(|(index, &(is_sell, price, qty))| {
                Trade::native(
                    UnixMs::new(bar_time.as_u64() + index as u64 + 1),
                    is_sell,
                    Price::from_f64(price),
                    Qty::from_f64(qty),
                )
            })
            .collect();
        series.insert_time_trades(&timed_trades);
        series
    }

    fn buy_zone_trades() -> Vec<(bool, f64, f64)> {
        // Buy 35 vs diagonal sell 5 at 100, 101, 102 (sell 5 at 99 is the
        // diagonal for 100): three adjacent qualifying buy levels.
        vec![
            (true, 99.0, 5.0),
            (false, 100.0, 35.0),
            (true, 100.0, 5.0),
            (false, 101.0, 35.0),
            (true, 101.0, 5.0),
            (false, 102.0, 35.0),
            (true, 102.0, 5.0),
        ]
    }

    #[test]
    fn three_adjacent_buy_levels_form_one_confirmed_zone_on_their_chart_row() {
        use data::chart::kline::FootprintImbalanceConfig;
        use exchange::unit::MinTicksize;

        let config = FootprintImbalanceConfig::default().with_show(true);
        let mut series = zone_test_series(&buy_zone_trades(), &[(102.0, 101.0), (103.0, 102.0)]);
        let zones_before = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones_before.len(), 1);
        let zone = &zones_before[0];
        assert_eq!(
            zone.identity,
            FootprintZoneIdentity {
                origin_index: 0,
                side: StackedImbalanceSide::Buy,
                low_price: Price::from_f64(100.0),
                high_price: Price::from_f64(102.0),
            }
        );
        assert_eq!(zone.extent.closure, FootprintZoneClosure::Open);
        assert_eq!(zone.extent.last_active_index, 2);
        assert_eq!(zone.stats.volume, 120.0);
        assert_eq!(zone.stats.delta, 90.0);
        assert_eq!(zone.stats.delta_percent, Some(75.0));
        assert_eq!(zone.stats.origin_trade_count, 7);
        assert_eq!(zone.stats.coverage, FootprintZoneCoverage::Complete);
        let label = zone.stats.label();
        assert!(label.contains("Vol"), "label must show volume: {label}");
        assert!(
            label.contains("+75.0%"),
            "label must show delta percent: {label}"
        );
        assert!(
            label.contains("7 trades"),
            "label must show trades count: {label}"
        );
        assert!(
            label.contains("complete"),
            "label must show coverage: {label}"
        );

        // A zoomed viewport whose visible range starts after the origin still
        // resolves the same zone through the lookback origin range.
        let visible = 2..3;
        let origin_range = footprint_zone_origin_range(visible, series.point_count());
        assert_eq!(origin_range, 0..3);
        let zones_cropped = confirmed_footprint_zones(&series, origin_range, &config);
        assert_eq!(zones_cropped.len(), 1);
        assert_eq!(zones_cropped[0].identity, zones_before[0].identity);

        // Zones follow the chart row: regrouping onto a 10x row merges the
        // three 1x levels into one row, so the three-row run no longer exists
        // and no zone is found at that row.
        series.set_tick_size(PriceStep::from(MinTicksize::new(1)));
        let zones_regrouped = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert!(
            zones_regrouped.is_empty(),
            "a 10x chart row must not find a three-row zone built from 1x levels"
        );
        assert_eq!(
            footprint_zone_origin_range(60..70, 60),
            9..60,
            "lookback (maximum extension plus the forming expiry bar) is clamped to the series bounds"
        );
    }

    #[test]
    fn buy_zone_stays_highlighted_until_mitigation_bar() {
        use data::chart::kline::FootprintImbalanceConfig;

        let config = FootprintImbalanceConfig::default().with_show(true);
        // Bars 1-2 hold at or above the zone low (100); bar 3 trades below it.
        // The origin bar's own low (99) must not count as mitigation.
        let series = zone_test_series(
            &buy_zone_trades(),
            &[(102.0, 100.0), (103.0, 102.0), (102.0, 99.0)],
        );
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(
            zones[0].extent.closure,
            FootprintZoneClosure::Mitigated { index: 3 }
        );
        assert_eq!(zones[0].extent.last_active_index, 2);
        assert!(zones[0].is_active_at(0));
        assert!(zones[0].is_active_at(2));
        assert!(!zones[0].is_active_at(3));
    }

    #[test]
    fn zone_extent_expires_and_sell_zone_mitigates_through_far_edge() {
        let p = |value: f64| Price::from_f64(value);
        // Buy zone [100, 102] from origin 10: two safe bars, then the expiry
        // bar at offset 3 (max_extension = 2) closes the zone.
        let safe_ranges = [
            (p(103.0), p(99.0)),
            (p(102.0), p(100.0)),
            (p(103.0), p(101.0)),
            (p(102.0), p(101.0)),
        ];
        let expired = footprint_zone_extent(
            10,
            StackedImbalanceSide::Buy,
            p(100.0),
            p(102.0),
            &safe_ranges,
            2,
        );
        assert_eq!(expired.closure, FootprintZoneClosure::Expired { index: 13 });
        assert_eq!(expired.last_active_index, 12);

        // Truncated series (no expiry bar observed) stays open.
        let open = footprint_zone_extent(
            10,
            StackedImbalanceSide::Buy,
            p(100.0),
            p(102.0),
            &safe_ranges[..3],
            50,
        );
        assert_eq!(open.closure, FootprintZoneClosure::Open);
        assert_eq!(open.last_active_index, 12);

        // Sell zone [100, 102]: a later high exactly at 102 does not mitigate;
        // a high above 102 does. The origin bar (high 103) is not scanned.
        let sell_ranges = [
            (p(103.0), p(100.0)),
            (p(102.0), p(100.0)),
            (p(103.0), p(101.0)),
        ];
        let mitigated = footprint_zone_extent(
            0,
            StackedImbalanceSide::Sell,
            p(100.0),
            p(102.0),
            &sell_ranges,
            50,
        );
        assert_eq!(
            mitigated.closure,
            FootprintZoneClosure::Mitigated { index: 2 }
        );
        assert_eq!(mitigated.last_active_index, 1);

        // Production derivation expires at the configured extension cap.
        use data::chart::kline::FootprintImbalanceConfig;
        let config = FootprintImbalanceConfig::default().with_show(true);
        let subsequent: Vec<(f64, f64)> = (0..FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 2)
            .map(|_| (103.0, 101.0))
            .collect();
        let series = zone_test_series(&buy_zone_trades(), &subsequent);
        let zones = confirmed_footprint_zones(&series, 0..1, &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(
            zones[0].extent.closure,
            FootprintZoneClosure::Expired {
                index: FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1
            }
        );
        assert_eq!(
            zones[0].extent.last_active_index,
            FOOTPRINT_ZONE_MAX_EXTENSION_BARS
        );
    }

    #[test]
    fn zone_stats_report_volume_delta_percent_count_and_coverage() {
        use data::snapshot::TradeSideBreakdown;

        let p = |value: f64| Price::from_f64(value);
        let zone = StackedImbalanceZone {
            side: StackedImbalanceSide::Buy,
            low_price: p(100.0),
            high_price: p(102.0),
            levels: Vec::new(),
            side_breakdown: TradeSideBreakdown {
                native_buy: Qty::from_f64(90.0),
                native_sell: Qty::from_f64(15.0),
                inferred_buy: Qty::from_f64(15.0),
                inferred_sell: Qty::ZERO,
                unknown: Qty::from_f64(10.0),
            },
        };
        let incomplete = BarDeltaSummary::from_events([
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Unknown, Qty::from_f64(2.0)),
        ]);
        let stats = footprint_zone_stats(&zone, incomplete);
        assert_eq!(stats.volume, 130.0);
        assert_eq!(stats.delta, 90.0);
        let percent = stats.delta_percent.expect("percent must be available");
        assert!(
            (percent - 69.230769).abs() < 0.001,
            "unexpected delta percent {percent}"
        );
        // Trades count and coverage are the origin bar's, by bar.
        assert_eq!(stats.origin_trade_count, 2);
        assert_eq!(stats.coverage, FootprintZoneCoverage::Incomplete);
        assert!(
            stats.label().contains("incomplete"),
            "label must show incomplete coverage: {:?}",
            stats.label()
        );

        let missing = footprint_zone_stats(&zone, BarDeltaSummary::default());
        assert_eq!(missing.coverage, FootprintZoneCoverage::NoCoverage);
        assert_eq!(missing.origin_trade_count, 0);
        assert!(
            missing.label().contains("no coverage"),
            "label must show missing coverage: {:?}",
            missing.label()
        );

        let collapsed_summary = BarDeltaSummary {
            ordered_extrema: false,
            ..incomplete
        };
        let collapsed = footprint_zone_stats(&zone, collapsed_summary);
        assert_eq!(collapsed.coverage, FootprintZoneCoverage::CollapsedExtrema);
    }

    #[test]
    fn confirmed_zone_rejects_two_levels_and_gapped_levels() {
        use data::chart::kline::FootprintImbalanceConfig;

        let config = FootprintImbalanceConfig::default().with_show(true);
        // Negative control: only two adjacent qualifying levels.
        let two_levels = vec![
            (true, 99.0, 5.0),
            (false, 100.0, 35.0),
            (true, 100.0, 5.0),
            (false, 101.0, 35.0),
            (true, 101.0, 5.0),
        ];
        let series = zone_test_series(&two_levels, &[]);
        assert!(
            confirmed_footprint_zones(&series, 0..series.point_count(), &config).is_empty(),
            "two qualifying levels must not form a confirmed zone"
        );

        // Negative control: three individually qualifying levels with a tick
        // gap (102 missing) must not form one zone. ignore_zeros=false makes
        // the missing diagonal at 103 qualify under the declared policy, so
        // only the broken adjacency can reject it.
        let gapped_config = FootprintImbalanceConfig::default()
            .with_show(true)
            .with_ignore_zeros(false);
        let gapped = vec![
            (true, 99.0, 5.0),
            (false, 100.0, 35.0),
            (true, 100.0, 5.0),
            (false, 101.0, 35.0),
            (true, 101.0, 5.0),
            (false, 103.0, 35.0),
        ];
        let series = zone_test_series(&gapped, &[]);
        assert!(
            confirmed_footprint_zones(&series, 0..series.point_count(), &gapped_config).is_empty(),
            "gapped qualifying levels must not form a confirmed zone"
        );

        // Positive control: filling the gap forms one zone 100..=103, proving
        // the gap (not the levels) caused the rejection above.
        let mut filled = gapped;
        filled.push((false, 102.0, 35.0));
        filled.push((true, 102.0, 5.0));
        let series = zone_test_series(&filled, &[]);
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &gapped_config);
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].identity.low_price, Price::from_f64(100.0));
        assert_eq!(zones[0].identity.high_price, Price::from_f64(103.0));
    }

    #[test]
    fn footprint_zone_forming_final_bar_does_not_confirm_mitigate_or_expire() {
        use data::chart::kline::FootprintImbalanceConfig;
        use exchange::Timeframe;

        let config = FootprintImbalanceConfig::default().with_show(true);
        // A bar whose M1 period has not ended yet is still forming.
        let forming_time = UnixMs::now()
            .floor_to(Timeframe::M1)
            .offset_by_timeframe(Timeframe::M1, 1);

        // Confirmation: a lone forming origin bar cannot confirm a zone.
        let series = zone_test_series_at(forming_time, &buy_zone_trades(), &[], None);
        assert_eq!(footprint_zone_closed_point_count(&series), 0);
        assert!(
            confirmed_footprint_zones(&series, 0..series.point_count(), &config).is_empty(),
            "forming origin bar must not confirm a zone"
        );

        // Mitigation: the final bar trades below the zone low (100) but is
        // still forming, so it cannot close the zone yet. The zone stays
        // highlighted over the forming bar pending its closure.
        let series = zone_test_series_at(
            UnixMs::new(60_000),
            &buy_zone_trades(),
            &[(102.0, 100.0), (102.0, 99.0)],
            Some(forming_time),
        );
        assert_eq!(footprint_zone_closed_point_count(&series), 2);
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].extent.closure, FootprintZoneClosure::Open);
        assert_eq!(zones[0].extent.last_active_index, 2);
        assert!(zones[0].is_active_at(2));

        // Expiry: the bar past the extension allowance is still forming, so
        // the zone has not expired yet.
        let subsequent: Vec<(f64, f64)> = (0..FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1)
            .map(|_| (103.0, 101.0))
            .collect();
        let series = zone_test_series_at(
            UnixMs::new(60_000),
            &buy_zone_trades(),
            &subsequent,
            Some(forming_time),
        );
        assert_eq!(
            footprint_zone_closed_point_count(&series),
            FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1
        );
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].extent.closure, FootprintZoneClosure::Open);
        assert_eq!(
            zones[0].extent.last_active_index,
            FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1
        );
        assert!(zones[0].is_active_at(FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1));
    }

    #[test]
    fn open_zone_on_forming_expiry_bar_is_found_when_viewport_starts_there() {
        use data::chart::kline::FootprintImbalanceConfig;
        use exchange::Timeframe;

        let config = FootprintImbalanceConfig::default().with_show(true);
        // The bar past the extension allowance is still forming, so the
        // origin-0 zone stays Open and highlighted over it at offset
        // FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1.
        let forming_time = UnixMs::now()
            .floor_to(Timeframe::M1)
            .offset_by_timeframe(Timeframe::M1, 1);
        let subsequent: Vec<(f64, f64)> = (0..FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1)
            .map(|_| (103.0, 101.0))
            .collect();
        let series = zone_test_series_at(
            UnixMs::new(60_000),
            &buy_zone_trades(),
            &subsequent,
            Some(forming_time),
        );
        let forming_index = FOOTPRINT_ZONE_MAX_EXTENSION_BARS + 1;
        assert_eq!(series.point_count(), forming_index + 1);

        // Regression: the origin lookback must reach the origin even when
        // the viewport starts exactly at the forming expiry bar.
        let visible = forming_index..forming_index + 1;
        assert_eq!(
            footprint_zone_origin_range(visible.clone(), series.point_count()),
            0..series.point_count()
        );
        let zones = visible_confirmed_footprint_zones(&series, &Some(visible), &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].identity.origin_index, 0);
        assert_eq!(zones[0].extent.closure, FootprintZoneClosure::Open);
        assert_eq!(zones[0].extent.last_active_index, forming_index);
        assert!(zones[0].is_active_at(forming_index));

        // The widening is exactly one bar: a viewport starting one bar
        // later no longer reaches the origin.
        assert_eq!(
            footprint_zone_origin_range(forming_index + 1..forming_index + 2, series.point_count()),
            1..series.point_count()
        );
    }

    #[test]
    fn footprint_zone_completed_final_bar_still_mitigates() {
        use data::chart::kline::FootprintImbalanceConfig;

        let config = FootprintImbalanceConfig::default().with_show(true);
        // The mitigating bar is the final bar, but its period ended long
        // ago (1970 fixture times), so it is completed and must not be
        // discarded blindly.
        let series = zone_test_series(
            &buy_zone_trades(),
            &[(102.0, 100.0), (103.0, 102.0), (102.0, 99.0)],
        );
        assert_eq!(
            footprint_zone_closed_point_count(&series),
            series.point_count()
        );
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(
            zones[0].extent.closure,
            FootprintZoneClosure::Mitigated { index: 3 }
        );
        assert_eq!(zones[0].extent.last_active_index, 2);
        assert!(!zones[0].is_active_at(3));
    }

    #[test]
    fn footprint_zone_completed_final_tick_bar_confirms_but_forming_one_does_not() {
        use data::aggr::TickCount;
        use data::chart::Basis;
        use data::chart::kline::FootprintImbalanceConfig;
        use data::chart::kline::SeriesColor;
        use exchange::adapter::Exchange;
        use exchange::unit::MinTicksize;
        use exchange::{Ticker, TickerInfo, Trade};

        fn tick_zone_series(interval: u16) -> KlineSeries {
            let ticker_info = TickerInfo::new(
                Ticker::new("BTCUSDT", Exchange::BinanceLinear),
                1.0,
                1.0,
                None,
            );
            let base_step = PriceStep::from(MinTicksize::new(0));
            let mut series = KlineSeries::new_with_basis(
                ticker_info,
                SeriesColor::default(),
                Basis::Tick(TickCount(interval)),
                base_step,
            );
            let trades: Vec<Trade> = buy_zone_trades()
                .iter()
                .enumerate()
                .map(|(index, &(is_sell, price, qty))| {
                    Trade::native(
                        UnixMs::new(60_000 + index as u64 + 1),
                        is_sell,
                        Price::from_f64(price),
                        Qty::from_f64(qty),
                    )
                })
                .collect();
            series.insert_tick_trades(&trades);
            series
        }

        let config = FootprintImbalanceConfig::default().with_show(true);
        // Seven trades in an 8-tick accumulation: still forming.
        let series = tick_zone_series(8);
        assert_eq!(series.point_count(), 1);
        assert_eq!(footprint_zone_closed_point_count(&series), 0);
        assert!(
            confirmed_footprint_zones(&series, 0..series.point_count(), &config).is_empty(),
            "forming tick bar must not confirm a zone"
        );

        // Seven trades completing a 7-tick accumulation: the final tick bar
        // is completed even though no successor bar exists yet.
        let series = tick_zone_series(7);
        assert_eq!(series.point_count(), 1);
        assert_eq!(footprint_zone_closed_point_count(&series), 1);
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones.len(), 1);
        assert_eq!(
            zones[0].identity,
            FootprintZoneIdentity {
                origin_index: 0,
                side: StackedImbalanceSide::Buy,
                low_price: Price::from_f64(100.0),
                high_price: Price::from_f64(102.0),
            }
        );
        assert_eq!(zones[0].extent.closure, FootprintZoneClosure::Open);
        assert_eq!(zones[0].extent.last_active_index, 0);
    }

    #[test]
    fn footprint_zone_follows_the_chart_row_step() {
        use data::chart::kline::FootprintImbalanceConfig;
        use exchange::unit::MinTicksize;

        let config = FootprintImbalanceConfig::default().with_show(true);
        let mut series = zone_test_series(&buy_zone_trades(), &[(102.0, 101.0), (103.0, 102.0)]);
        let native_step = PriceStep::from(MinTicksize::new(0));

        // 1x: the chart row is the native tick, so the zone is found at the
        // native step and its edges are half a native tick beyond the extremes.
        assert_eq!(series.tick_size(), native_step);
        assert_eq!(footprint_zone_step(&series), native_step);
        let zones_1x = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones_1x.len(), 1);
        let identity_1x = zones_1x[0].identity;
        let edges_1x = footprint_zone_price_edges(
            identity_1x.low_price,
            identity_1x.high_price,
            footprint_zone_step(&series),
        )
        .expect("native price edges at 1x");
        // Half a native tick (1.0) beyond each extreme level: 100 - 0.5, 102 + 0.5.
        assert_eq!(edges_1x, (99.5, 102.5));

        // 25x: zones follow the chart row, which is now 25 native ticks. The
        // three native levels share one 25-tick row, so no three-row run
        // remains and no zone is found at this row.
        let grouped_25x = PriceStep {
            units: native_step.units * 25,
        };
        series.set_tick_size(grouped_25x);
        assert_eq!(series.tick_size(), grouped_25x);
        assert_eq!(
            footprint_zone_step(&series),
            grouped_25x,
            "zone step must follow the chart row"
        );
        assert!(
            confirmed_footprint_zones(&series, 0..series.point_count(), &config).is_empty(),
            "three native levels in one 25-tick row must not form a zone"
        );

        // Edges are a pure function of the step they are given: at the chart
        // row they are visibly inflated relative to the native edges, which is
        // why zone detection and edges must use the same row.
        let grouped_edges =
            footprint_zone_price_edges(identity_1x.low_price, identity_1x.high_price, grouped_25x)
                .expect("grouped price edges");
        assert_eq!(grouped_edges, (87.5, 114.5));
        assert_ne!(grouped_edges, edges_1x);
    }

    #[test]
    fn footprint_zone_vertical_edges_use_native_half_tick_only() {
        // Three levels (100..=102) at 8px per native tick: the band spans
        // two tick intervals plus one native tick (half tick at each edge),
        // i.e. 24px, never a grouped (25x = 200px/tick) or min-row height.
        assert_eq!(
            footprint_zone_vertical_edges(200.0, 216.0, 8.0, 8.0),
            Some((196.0, 220.0))
        );
        let (top, bottom) =
            footprint_zone_vertical_edges(200.0, 216.0, 8.0, 8.0).expect("vertical edges");
        assert_eq!(bottom - top, 24.0);

        // Non-uniform mapping (e.g. log/percent): each edge uses the native
        // tick height of its own outward interval only.
        assert_eq!(
            footprint_zone_vertical_edges(200.0, 216.0, 10.0, 4.0),
            Some((195.0, 218.0))
        );

        // Zoomed-out/coalesced: a sub-pixel native tick must not be inflated
        // to the 1px minimum row height.
        let (top, bottom) =
            footprint_zone_vertical_edges(200.0, 201.0, 0.4, 0.4).expect("sub-pixel edges");
        assert!((top - 199.8).abs() < 0.001, "top edge inflated: {top}");
        assert!(
            (bottom - 201.2).abs() < 0.001,
            "bottom edge inflated: {bottom}"
        );
        assert!((bottom - top - 1.4).abs() < 0.001);

        // Degenerate geometry is rejected rather than drawn inflated.
        assert_eq!(footprint_zone_vertical_edges(200.0, 216.0, 0.0, 8.0), None);
        assert_eq!(footprint_zone_vertical_edges(200.0, 216.0, 8.0, -1.0), None);
        assert_eq!(
            footprint_zone_vertical_edges(200.0, 216.0, f32::NAN, 8.0),
            None
        );
        assert_eq!(
            footprint_zone_vertical_edges(f32::INFINITY, 216.0, 8.0, 8.0),
            None
        );
    }

    fn zone_test_scene(
        series: &[KlineSeries],
        plot_width: f32,
        plot_height: f32,
        spacing_px: f32,
        inverted: bool,
    ) -> Scene {
        use super::super::composition::{ChartComposition, PanelScaleMode};
        use super::super::layout::{PanelLayoutTree, build_panel_stack};
        use super::super::scene::{PanelDomainState, PrimaryScale, SceneInteraction, XViewport};
        use data::chart::kline::viewport::{HorizontalWorld, PanelValueScale, XAxis, YUnitRange};
        use exchange::Timeframe;
        use iced::advanced::Layout;
        use iced::advanced::layout::Node;

        let y_axis_width = 60.0;
        let x_axis_height = 24.0;
        let stack = build_panel_stack(1, &[], Size::new(plot_width, plot_height), 0.0);
        let y_axis =
            Node::new(Size::new(y_axis_width, plot_height)).move_to(Point::new(plot_width, 0.0));
        let row = Node::with_children(
            Size::new(plot_width + y_axis_width, plot_height),
            vec![stack, y_axis],
        );
        let x_axis_node = Node::new(Size::new(plot_width + y_axis_width, x_axis_height))
            .move_to(Point::new(0.0, plot_height));
        let root_node = Node::with_children(
            Size::new(plot_width + y_axis_width, plot_height + x_axis_height),
            vec![row, x_axis_node],
        );
        let layout = PanelLayoutTree::from_layout(
            Layout::new(&root_node),
            &ChartComposition::prototype_kline().panels,
        )
        .expect("zone test layout");

        let basis = Basis::Time(Timeframe::M1);
        let x_axis = XAxis::for_series(basis, series).expect("x axis");
        let bounds = x_axis.data_bounds(series).expect("data bounds");
        let hw = HorizontalWorld::new(spacing_px, 0.0);
        let (min_unit, max_unit, right_x_unit) = hw.visible_window(bounds, plot_width);
        let world = hw.axis_at_right_unit(right_x_unit);
        let bar_units = std::sync::Arc::from(
            series
                .iter()
                .map(|s| s.bar_unit_window(x_axis, min_unit, max_unit))
                .collect::<Vec<_>>(),
        );
        let value_scale = PanelValueScale::new(None, Some(series[0].ticker_info));
        let y_range = YUnitRange::new(
            value_scale.value_to_unit_f32(95.0),
            value_scale.value_to_unit_f32(110.0),
        );
        Scene {
            layout,
            x: XViewport {
                axis: x_axis,
                world,
                fractional_offset: right_x_unit - max_unit as f32,
                min_unit,
                max_unit,
            },
            bar_units,
            primary: PrimaryScale {
                panel_index: 0,
                domain: PanelDomainState::new(y_range),
                display_domain_override: None,
                value_scale,
                mark: MarkKind::Candle,
                mode: PanelScaleMode::Absolute,
                inverted,
                anchor: None,
                value_step: Some(1.0),
                value_decimals: Some(0),
                series_percent_anchors: vec![None],
            },
            indicator_panels: Vec::new(),
            chrome: Default::default(),
            interaction: SceneInteraction::default(),
        }
    }

    #[test]
    fn footprint_zone_inverted_y_edges_equal_non_inverted_edges() {
        // Symmetric native row heights: inverted Y (y_high > y_low) must
        // expand outward by half a native tick just like non-inverted Y.
        assert_eq!(
            footprint_zone_vertical_edges(216.0, 200.0, 8.0, 8.0),
            footprint_zone_vertical_edges(200.0, 216.0, 8.0, 8.0)
        );
        // Asymmetric outward intervals (e.g. log/percent): mirrored mapping
        // must produce identical vertical bounds.
        assert_eq!(
            footprint_zone_vertical_edges(216.0, 200.0, 4.0, 10.0),
            footprint_zone_vertical_edges(200.0, 216.0, 10.0, 4.0)
        );
        assert_eq!(
            footprint_zone_vertical_edges(216.0, 200.0, 10.0, 4.0),
            Some((198.0, 221.0))
        );

        // Full rect comparison between normal and inverted Y scenes.
        let config = FootprintImbalanceConfig::default().with_show(true);
        let series = zone_test_series(&buy_zone_trades(), &[(102.0, 101.0), (103.0, 102.0)]);
        let zones = confirmed_footprint_zones(&series, 0..series.point_count(), &config);
        assert_eq!(zones.len(), 1);
        let series_slice = [series];
        let normal_scene = zone_test_scene(&series_slice, 400.0, 300.0, 30.0, false);
        let inverted_scene = zone_test_scene(&series_slice, 400.0, 300.0, 30.0, true);
        let (normal_origin, normal_size) =
            confirmed_footprint_zone_rect(&zones[0], &normal_scene, &series_slice[0], None, 26.0)
                .expect("normal rect");
        let (inverted_origin, inverted_size) =
            confirmed_footprint_zone_rect(&zones[0], &inverted_scene, &series_slice[0], None, 26.0)
                .expect("inverted rect");

        assert!(
            (inverted_size.height - normal_size.height).abs() < 1e-4,
            "inverted zone height {} != normal zone height {}",
            inverted_size.height,
            normal_size.height
        );
        // 3 levels (100..=102) over a 15-unit domain (95..=110) on 300px height -> 3 * 20px = 60px.
        assert!(
            (inverted_size.height - 60.0).abs() < 1e-3,
            "expected 60px band height on inverted Y, got {}",
            inverted_size.height
        );
        let plot_height = normal_scene.primary_plot().height;
        assert!(
            ((inverted_origin.y + inverted_size.height) - (plot_height - normal_origin.y)).abs()
                < 1e-4,
            "inverted zone edges must mirror normal edges"
        );
    }

    #[test]
    fn display_row_step_keeps_chart_row_when_tall_and_joins_on_1_2_5_when_not() {
        use exchange::unit::MinTicksize;

        let series = [zone_test_series(
            &buy_zone_trades(),
            &[(102.0, 101.0), (103.0, 102.0)],
        )];
        // 300px over the 95..=110 domain is 20px per price unit, so a
        // native-tick row is 20px tall.
        let scene = zone_test_scene(&series, 400.0, 300.0, 30.0, false);
        let native = PriceStep::from(MinTicksize::new(0));

        // Rows already at least the target height keep the chart's own step.
        assert_eq!(display_row_step(&scene, native, None, 14.0), native);

        // Rows too short are joined to the smallest 1/2/5 multiple that reaches
        // the target: 2 ticks is 40px (>= 30), 5 ticks is 100px (>= 50).
        assert_eq!(
            display_row_step(&scene, native, None, 30.0),
            PriceStep {
                units: native.units * 2
            }
        );
        assert_eq!(
            display_row_step(&scene, native, None, 50.0),
            PriceStep {
                units: native.units * 5
            }
        );
    }

    #[test]
    fn candle_lane_never_overlaps_the_row_area() {
        let x_center = 100.0_f32;
        for width in [24.0_f32, 60.0, 125.0] {
            for reserve_marker_lanes in [false, true] {
                let layout = FootprintColumnLayout::new(x_center, width, reserve_marker_lanes);
                let slot_left = x_center - width * 0.5;
                let slot_right = x_center + width * 0.5;
                assert!(
                    layout.candle.left >= slot_left && layout.candle.right() <= slot_right,
                    "candle must sit inside its slot at width {width}"
                );
                let row_lanes = [
                    layout.sell_marker,
                    Some(layout.sell_cluster),
                    Some(layout.buy_cluster),
                    layout.buy_marker,
                ];
                for lane in row_lanes.into_iter().flatten() {
                    assert!(
                        layout.candle.right() <= lane.left,
                        "candle [{}, {}] overlaps row lane starting at {} (width {width}, markers {reserve_marker_lanes})",
                        layout.candle.left,
                        layout.candle.right(),
                        lane.left
                    );
                    assert!(
                        lane.right() <= slot_right,
                        "row lane ends at {} past slot edge {slot_right} (width {width})",
                        lane.right()
                    );
                }
            }
        }
    }

    #[test]
    fn cell_volume_exactly_at_the_threshold_is_not_marked() {
        assert!(!exceeds_diagonal_threshold(
            Qty::from_f64(1.15),
            Qty::from_f64(1.0),
            15,
            true
        ));
        assert!(exceeds_diagonal_threshold(
            Qty::from_f64(1.16),
            Qty::from_f64(1.0),
            15,
            true
        ));
        assert!(!exceeds_diagonal_threshold(
            Qty::from_f64(1.16),
            Qty::ZERO,
            15,
            true
        ));
        assert!(exceeds_diagonal_threshold(
            Qty::from_f64(1.16),
            Qty::ZERO,
            15,
            false
        ));
    }

    #[test]
    fn split_pixels_gives_remainder_to_largest_fraction_then_earliest_part() {
        assert_eq!(split_pixels(10, [3, 3, 3]), [4, 3, 3]);
        assert_eq!(split_pixels(10, [1, 1, 0]), [5, 5, 0]);
        assert_eq!(split_pixels(7, [0, 0, 5]), [0, 0, 7]);
        assert_eq!(split_pixels(0, [1, 1, 1]), [0, 0, 0]);
        assert_eq!(split_pixels(9, [0, 0, 0]), [0, 0, 0]);
        let parts = split_pixels(37, [5, 11, 2]);
        assert_eq!(parts.iter().sum::<i64>(), 37);
    }

    #[test]
    fn volume_profile_row_max_counts_unknown_but_other_kinds_do_not() {
        let pixels = PixelGeometry::new(crate::window::PixelRatio::default(), Point::ORIGIN);
        let mut rows = PixelRows::new(
            Rectangle::new(Point::ORIGIN, Size::new(100.0, 100.0)),
            pixels,
        );
        let y = rows.top + rows.bucket_height * 0.5;
        rows.add(
            y,
            Qty::from_f64(2.0),
            Qty::from_f64(3.0),
            Qty::from_f64(5.0),
        );

        assert_eq!(
            rows.max_qty(ClusterKind::VolumeProfile),
            Qty::from_f64(10.0)
        );
        assert_eq!(rows.max_qty(ClusterKind::BidAsk), Qty::from_f64(3.0));
        let emitted: Vec<_> = rows.rows().collect();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].3, Qty::from_f64(5.0));
    }

    #[test]
    fn delta_box_scales_by_imbalance_and_points_to_the_larger_side() {
        assert_eq!(delta_box(10.0, 10.0, 50.0), None);
        assert_eq!(delta_box(0.0, 0.0, 50.0), None);
        assert_eq!(delta_box(0.0, 5.0, 0.0), None);

        assert_eq!(delta_box(10.0, 35.0, 50.0), Some((0.5, true)));
        assert_eq!(delta_box(35.0, 10.0, 50.0), Some((0.5, false)));
        assert_eq!(delta_box(0.0, 80.0, 50.0), Some((1.0, true)));
    }

    #[test]
    fn bid_ask_zero_side_is_counted_as_one_character() {
        let [sell, buy] = footprint_text_content_lengths(ClusterKind::BidAsk, 0.0, 0.0, 0.0);
        assert_eq!((sell, buy), (1, 1));
        assert_eq!(abbr_compact(0.0), "0");
    }
}
