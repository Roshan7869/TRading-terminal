use super::poc::{NPoc, PointOfControl};
use crate::snapshot::TradeSideBreakdown;
use exchange::{
    AggressorSide, Trade, UnixMs,
    unit::price::{Price, PriceStep},
    unit::qty::Qty,
};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

#[inline]
fn clamp_i128_to_qty(value: i128) -> (Qty, bool) {
    let min = i128::from(i64::MIN);
    let max = i128::from(i64::MAX);
    let clamped = value.clamp(min, max);
    (Qty::from_units(clamped as i64), clamped != value)
}

/// Adds two quantities in `i128` and clamps to the `i64` unit range.
#[inline]
pub(crate) fn saturating_qty_add(a: Qty, b: Qty) -> Qty {
    saturating_qty_add_clamped(a, b).0
}

#[inline]
fn saturating_qty_add_clamped(a: Qty, b: Qty) -> (Qty, bool) {
    clamp_i128_to_qty(i128::from(a.units) + i128::from(b.units))
}

/// Subtracts two quantities in `i128` and clamps to the `i64` unit range.
#[inline]
pub(crate) fn saturating_qty_sub(a: Qty, b: Qty) -> Qty {
    saturating_qty_sub_clamped(a, b).0
}

#[inline]
fn saturating_qty_sub_clamped(a: Qty, b: Qty) -> (Qty, bool) {
    clamp_i128_to_qty(i128::from(a.units) - i128::from(b.units))
}

#[derive(Debug, Clone, Default)]
pub struct GroupedTrades {
    pub buy_qty: Qty,
    pub sell_qty: Qty,
    pub native_buy_qty: Qty,
    pub native_sell_qty: Qty,
    pub inferred_buy_qty: Qty,
    pub inferred_sell_qty: Qty,
    pub unknown_qty: Qty,
    pub first_time: UnixMs,
    pub last_time: UnixMs,
    pub buy_count: usize,
    pub sell_count: usize,
    pub native_buy_count: usize,
    pub native_sell_count: usize,
    pub inferred_buy_count: usize,
    pub inferred_sell_count: usize,
    pub unknown_count: usize,
}

impl GroupedTrades {
    fn new(trade: &Trade) -> Self {
        let mut group = Self {
            first_time: trade.time,
            last_time: trade.time,
            ..Self::default()
        };
        group.add_trade(trade);
        group
    }

    fn add_trade(&mut self, trade: &Trade) {
        if trade.qty.units < 0 {
            return;
        }
        match trade.side {
            AggressorSide::NativeBuy => {
                self.buy_qty = saturating_qty_add(self.buy_qty, trade.qty);
                self.native_buy_qty = saturating_qty_add(self.native_buy_qty, trade.qty);
                self.buy_count = self.buy_count.saturating_add(1);
                self.native_buy_count = self.native_buy_count.saturating_add(1);
            }
            AggressorSide::NativeSell => {
                self.sell_qty = saturating_qty_add(self.sell_qty, trade.qty);
                self.native_sell_qty = saturating_qty_add(self.native_sell_qty, trade.qty);
                self.sell_count = self.sell_count.saturating_add(1);
                self.native_sell_count = self.native_sell_count.saturating_add(1);
            }
            AggressorSide::InferredBuy => {
                self.buy_qty = saturating_qty_add(self.buy_qty, trade.qty);
                self.inferred_buy_qty = saturating_qty_add(self.inferred_buy_qty, trade.qty);
                self.buy_count = self.buy_count.saturating_add(1);
                self.inferred_buy_count = self.inferred_buy_count.saturating_add(1);
            }
            AggressorSide::InferredSell => {
                self.sell_qty = saturating_qty_add(self.sell_qty, trade.qty);
                self.inferred_sell_qty = saturating_qty_add(self.inferred_sell_qty, trade.qty);
                self.sell_count = self.sell_count.saturating_add(1);
                self.inferred_sell_count = self.inferred_sell_count.saturating_add(1);
            }
            AggressorSide::Unknown => {
                self.unknown_qty = saturating_qty_add(self.unknown_qty, trade.qty);
                self.unknown_count = self.unknown_count.saturating_add(1);
            }
        }
        self.first_time = self.first_time.min(trade.time);
        self.last_time = self.last_time.max(trade.time);
    }

    pub fn merge(&mut self, other: &Self) {
        self.buy_qty = saturating_qty_add(self.buy_qty, other.buy_qty);
        self.sell_qty = saturating_qty_add(self.sell_qty, other.sell_qty);
        self.native_buy_qty = saturating_qty_add(self.native_buy_qty, other.native_buy_qty);
        self.native_sell_qty = saturating_qty_add(self.native_sell_qty, other.native_sell_qty);
        self.inferred_buy_qty = saturating_qty_add(self.inferred_buy_qty, other.inferred_buy_qty);
        self.inferred_sell_qty =
            saturating_qty_add(self.inferred_sell_qty, other.inferred_sell_qty);
        self.unknown_qty = saturating_qty_add(self.unknown_qty, other.unknown_qty);
        self.buy_count = self.buy_count.saturating_add(other.buy_count);
        self.sell_count = self.sell_count.saturating_add(other.sell_count);
        self.native_buy_count = self.native_buy_count.saturating_add(other.native_buy_count);
        self.native_sell_count = self
            .native_sell_count
            .saturating_add(other.native_sell_count);
        self.inferred_buy_count = self
            .inferred_buy_count
            .saturating_add(other.inferred_buy_count);
        self.inferred_sell_count = self
            .inferred_sell_count
            .saturating_add(other.inferred_sell_count);
        self.unknown_count = self.unknown_count.saturating_add(other.unknown_count);
        self.first_time = self.first_time.min(other.first_time);
        self.last_time = self.last_time.max(other.last_time);
    }

    pub fn side_breakdown(&self) -> TradeSideBreakdown {
        TradeSideBreakdown {
            native_buy: self.native_buy_qty,
            native_sell: self.native_sell_qty,
            inferred_buy: self.inferred_buy_qty,
            inferred_sell: self.inferred_sell_qty,
            unknown: self.unknown_qty,
        }
    }

    pub fn total_qty(&self) -> Qty {
        saturating_qty_add(
            saturating_qty_add(self.buy_qty, self.sell_qty),
            self.unknown_qty,
        )
    }

    pub fn delta_qty(&self) -> Qty {
        saturating_qty_sub(self.buy_qty, self.sell_qty)
    }

    pub fn max_cluster_qty(&self, cluster_kind: ClusterKind) -> Qty {
        match cluster_kind {
            ClusterKind::BidAsk | ClusterKind::Table => self.buy_qty.max(self.sell_qty),
            ClusterKind::DeltaProfile => {
                if self.buy_qty >= self.sell_qty {
                    saturating_qty_sub(self.buy_qty, self.sell_qty)
                } else {
                    saturating_qty_sub(self.sell_qty, self.buy_qty)
                }
            }
            ClusterKind::VolumeProfile => self.total_qty(),
        }
    }
}

/// Directional aggressor side of an executed trade.
///
/// `From<bool>` encodes the existing [`Trade::is_sell`] convention (`true` ->
/// [`TradeSide::Sell`], `false` -> [`TradeSide::Buy`]). [`TradeSide::Unknown`]
/// is reserved exclusively for adapters that report an unknown aggressor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TradeSide {
    Buy,
    Sell,
    Unknown,
}

impl From<bool> for TradeSide {
    fn from(is_sell: bool) -> Self {
        if is_sell { Self::Sell } else { Self::Buy }
    }
}

/// Ordered-path delta and volume breakdown for a sequence of trades in a bar.
///
/// Tracks cumulative delta, high/low excursions along the arrival-order path
/// (including the starting `0`), and whether any [`TradeSide::Unknown`] trades,
/// rejected events, or saturated accumulations made the summary incomplete.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BarDeltaSummary {
    pub total_qty: Qty,
    pub buy_qty: Qty,
    pub sell_qty: Qty,
    pub native_buy_qty: Qty,
    pub native_sell_qty: Qty,
    pub inferred_buy_qty: Qty,
    pub inferred_sell_qty: Qty,
    pub unknown_qty: Qty,
    pub delta: Qty,
    pub delta_high: Qty,
    pub delta_low: Qty,
    pub incomplete: bool,
    pub buy_count: u64,
    pub sell_count: u64,
    pub native_count: u64,
    pub inferred_count: u64,
    pub unknown_count: u64,
    /// Number of events folded in. Zero means no observed coverage, which is
    /// distinct from a bar that genuinely traded zero quantity.
    pub event_count: u64,
    /// Number of events rejected by the release-active guard (for example,
    /// negative trade quantities). Rejected events are never folded into totals,
    /// buckets, delta, or `event_count`.
    pub rejected_events: u64,
    /// True when `delta_high`/`delta_low` reflect true arrival order. False
    /// after a re-bin, where only per-price groups survive and the ordered
    /// running-sum path cannot be reconstructed.
    pub ordered_extrema: bool,
}

impl BarDeltaSummary {
    /// Fold a single trade event in arrival order into the summary.
    ///
    /// Events with negative quantities are rejected in both debug and release
    /// builds without panicking: they are skipped (never folded into buckets,
    /// delta, or `event_count`), counted in [`Self::rejected_events`], and
    /// mark [`Self::incomplete`] so consumers do not present extrema as complete.
    /// Saturated accumulations likewise mark [`Self::incomplete`].
    ///
    /// Arrival order is caller-trusted today; handling late or out-of-order
    /// prints is the caller's responsibility until an ordinal buffer lands
    /// (ref AUDIT.md P1).
    pub fn push(&mut self, side: TradeSide, qty: Qty) {
        let aggressor = match side {
            TradeSide::Buy => AggressorSide::NativeBuy,
            TradeSide::Sell => AggressorSide::NativeSell,
            TradeSide::Unknown => AggressorSide::Unknown,
        };
        self.push_aggressor(aggressor, qty);
    }

    pub fn push_aggressor(&mut self, side: AggressorSide, qty: Qty) {
        if qty.units < 0 {
            self.rejected_events = self.rejected_events.saturating_add(1);
            self.incomplete = true;
            return;
        }
        // A bar rebuilt by `regroup` has no reconstructable arrival path; a
        // later trade must not re-arm the extrema flags while high/low still
        // hold collapsed values.
        if self.event_count == 0 {
            self.ordered_extrema = true;
        }
        self.event_count = self.event_count.saturating_add(1);
        let (total_qty, total_sat) = saturating_qty_add_clamped(self.total_qty, qty);
        self.total_qty = total_qty;
        let mut saturated = total_sat;
        match side {
            AggressorSide::NativeBuy | AggressorSide::InferredBuy => {
                let (buy_qty, buy_sat) = saturating_qty_add_clamped(self.buy_qty, qty);
                let (delta, delta_sat) = saturating_qty_add_clamped(self.delta, qty);
                self.buy_qty = buy_qty;
                self.buy_count = self.buy_count.saturating_add(1);
                if side.is_native() {
                    let (nb, nb_sat) = saturating_qty_add_clamped(self.native_buy_qty, qty);
                    self.native_buy_qty = nb;
                    self.native_count = self.native_count.saturating_add(1);
                    saturated |= nb_sat;
                } else {
                    let (ib, ib_sat) = saturating_qty_add_clamped(self.inferred_buy_qty, qty);
                    self.inferred_buy_qty = ib;
                    self.inferred_count = self.inferred_count.saturating_add(1);
                    saturated |= ib_sat;
                }
                self.delta = delta;
                saturated |= buy_sat || delta_sat;
            }
            AggressorSide::NativeSell | AggressorSide::InferredSell => {
                let (sell_qty, sell_sat) = saturating_qty_add_clamped(self.sell_qty, qty);
                let (delta, delta_sat) = saturating_qty_sub_clamped(self.delta, qty);
                self.sell_qty = sell_qty;
                self.sell_count = self.sell_count.saturating_add(1);
                if side.is_native() {
                    let (ns, ns_sat) = saturating_qty_add_clamped(self.native_sell_qty, qty);
                    self.native_sell_qty = ns;
                    self.native_count = self.native_count.saturating_add(1);
                    saturated |= ns_sat;
                } else {
                    let (is_qty, is_sat) = saturating_qty_add_clamped(self.inferred_sell_qty, qty);
                    self.inferred_sell_qty = is_qty;
                    self.inferred_count = self.inferred_count.saturating_add(1);
                    saturated |= is_sat;
                }
                self.delta = delta;
                saturated |= sell_sat || delta_sat;
            }
            AggressorSide::Unknown => {
                let (unknown_qty, unknown_sat) = saturating_qty_add_clamped(self.unknown_qty, qty);
                self.unknown_qty = unknown_qty;
                self.unknown_count = self.unknown_count.saturating_add(1);
                self.incomplete = true;
                saturated |= unknown_sat;
            }
        }
        if saturated {
            self.incomplete = true;
        }
        if self.ordered_extrema {
            self.delta_high = self.delta_high.max(self.delta);
            self.delta_low = self.delta_low.min(self.delta);
        }
    }

    /// Build a [`BarDeltaSummary`] from an arrival-ordered sequence of `(side, qty)` events.
    ///
    /// Arrival order is caller-trusted today; handling late or out-of-order
    /// prints is the caller's responsibility until an ordinal buffer lands
    /// (ref AUDIT.md P1).
    pub fn from_events(events: impl IntoIterator<Item = (TradeSide, Qty)>) -> Self {
        let mut summary = Self::default();
        for (side, qty) in events {
            summary.push(side, qty);
        }
        summary
    }
}

#[derive(Debug, Clone, Default)]
pub struct KlineTrades {
    pub trades: FxHashMap<Price, GroupedTrades>,
    exact_trades: FxHashMap<Price, GroupedTrades>,
    pub poc: Option<PointOfControl>,
    delta_summary: BarDeltaSummary,
    /// Trades are known to be missing from this footprint (feed gap).
    gapped: bool,
}

/// Aggregated directional trade quantities and counts for one footprint.
///
/// Keeping this summary alongside the grouped trades makes the footprint the
/// single source of truth for indicator inputs as well as rendering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TradeSummary {
    pub buy_count: u64,
    pub sell_count: u64,
    pub buy_qty: Qty,
    pub sell_qty: Qty,
}

impl KlineTrades {
    pub fn new() -> Self {
        Self {
            trades: FxHashMap::default(),
            exact_trades: FxHashMap::default(),
            poc: None,
            delta_summary: BarDeltaSummary::default(),
            gapped: false,
        }
    }

    pub fn first_trade_t(&self) -> Option<UnixMs> {
        self.trades.values().map(|group| group.first_time).min()
    }

    pub fn last_trade_t(&self) -> Option<UnixMs> {
        self.trades.values().map(|group| group.last_time).max()
    }

    /// Ordered-path delta summary for this bar (see [`BarDeltaSummary`]).
    /// `event_count == 0` means no observed trade coverage for this bar.
    pub fn bar_delta_summary(&self) -> BarDeltaSummary {
        let mut summary = self.delta_summary;
        summary.incomplete |= self.gapped;
        summary
    }

    /// Flags that trades are missing from this footprint, so its delta and
    /// volume breakdown are never presented as complete.
    pub fn mark_gapped(&mut self) {
        self.gapped = true;
    }

    pub fn trade_summary(&self) -> Option<TradeSummary> {
        if self.trades.is_empty() {
            return None;
        }

        let mut summary = TradeSummary::default();
        for group in self.trades.values() {
            summary.buy_count = summary.buy_count.saturating_add(group.buy_count as u64);
            summary.sell_count = summary.sell_count.saturating_add(group.sell_count as u64);
            summary.buy_qty = saturating_qty_add(summary.buy_qty, group.buy_qty);
            summary.sell_qty = saturating_qty_add(summary.sell_qty, group.sell_qty);
        }

        // Trades were observed, but none carried a sided aggressor: every
        // directional quantity would be a fabricated zero, so the summary
        // is unavailable (`None`), matching the no-trades case above.
        if summary.buy_count == 0 && summary.sell_count == 0 {
            return None;
        }

        Some(summary)
    }

    /// Add trade to the bin at the step multiple computed with side-based rounding.
    /// Intended for order-book ladder/quotes; Floor for sells, ceil for buys.
    /// Unknown sides round to the nearest step without side bias.
    pub fn add_trade_to_side_bin(&mut self, trade: &Trade, step: PriceStep) {
        self.delta_summary.push_aggressor(trade.side, trade.qty);
        if trade.qty.units < 0 {
            return;
        }
        let price = if trade.side.is_unknown() {
            trade.price.round_to_step(step)
        } else {
            trade.price.round_to_side_step(trade.side.is_sell(), step)
        };

        self.trades
            .entry(price)
            .and_modify(|group| group.add_trade(trade))
            .or_insert_with(|| GroupedTrades::new(trade));
    }

    /// Add trade to the bin at the nearest step multiple (side-agnostic).
    /// Ties (exactly half a step) round up to the higher multiple.
    /// Intended for footprint/OHLC trade aggregation
    pub fn add_trade_to_nearest_bin(&mut self, trade: &Trade, step: PriceStep) {
        self.delta_summary.push_aggressor(trade.side, trade.qty);
        if trade.qty.units < 0 {
            return;
        }
        self.exact_trades
            .entry(trade.price)
            .and_modify(|group| group.add_trade(trade))
            .or_insert_with(|| GroupedTrades::new(trade));
        let price = trade.price.round_to_step(step);

        self.trades
            .entry(price)
            .and_modify(|group| group.add_trade(trade))
            .or_insert_with(|| GroupedTrades::new(trade));
    }

    pub fn price_side_breakdowns(&self) -> std::collections::BTreeMap<Price, TradeSideBreakdown> {
        self.trades
            .iter()
            .map(|(price, group)| (*price, group.side_breakdown()))
            .collect()
    }

    /// Rebins retained exact-price trades without replaying individual trades.
    pub fn regroup(&mut self, step: PriceStep) {
        let previous = self.delta_summary;
        // Side-bin bars never populate `exact_trades`. There is nothing to
        // re-bin, so keep the existing bins instead of emptying them while the
        // summary still claims coverage; only the ordered path is lost.
        if self.exact_trades.is_empty() {
            let mut collapsed = previous;
            collapsed.delta_high = collapsed.delta;
            collapsed.delta_low = collapsed.delta;
            collapsed.ordered_extrema = false;
            self.delta_summary = collapsed;
            return;
        }
        let previous_poc_status = self.poc.map(|poc| poc.status);
        self.trades.clear();
        self.poc = None;
        let mut rebuilt = BarDeltaSummary::default();
        let mut saturated = false;
        for group in self.exact_trades.values() {
            let (group_dir, group_dir_sat) =
                saturating_qty_add_clamped(group.buy_qty, group.sell_qty);
            let (group_total, group_total_sat) =
                saturating_qty_add_clamped(group_dir, group.unknown_qty);
            let (total_qty, total_sat) = saturating_qty_add_clamped(rebuilt.total_qty, group_total);
            let (buy_qty, buy_sat) = saturating_qty_add_clamped(rebuilt.buy_qty, group.buy_qty);
            let (sell_qty, sell_sat) = saturating_qty_add_clamped(rebuilt.sell_qty, group.sell_qty);
            let (nb, nb_sat) =
                saturating_qty_add_clamped(rebuilt.native_buy_qty, group.native_buy_qty);
            let (ns, ns_sat) =
                saturating_qty_add_clamped(rebuilt.native_sell_qty, group.native_sell_qty);
            let (ib, ib_sat) =
                saturating_qty_add_clamped(rebuilt.inferred_buy_qty, group.inferred_buy_qty);
            let (is_qty, is_sat) =
                saturating_qty_add_clamped(rebuilt.inferred_sell_qty, group.inferred_sell_qty);
            let (unk, unk_sat) = saturating_qty_add_clamped(rebuilt.unknown_qty, group.unknown_qty);

            rebuilt.total_qty = total_qty;
            rebuilt.buy_qty = buy_qty;
            rebuilt.sell_qty = sell_qty;
            rebuilt.native_buy_qty = nb;
            rebuilt.native_sell_qty = ns;
            rebuilt.inferred_buy_qty = ib;
            rebuilt.inferred_sell_qty = is_qty;
            rebuilt.unknown_qty = unk;
            rebuilt.buy_count = rebuilt.buy_count.saturating_add(group.buy_count as u64);
            rebuilt.sell_count = rebuilt.sell_count.saturating_add(group.sell_count as u64);
            rebuilt.native_count = rebuilt
                .native_count
                .saturating_add((group.native_buy_count + group.native_sell_count) as u64);
            rebuilt.inferred_count = rebuilt
                .inferred_count
                .saturating_add((group.inferred_buy_count + group.inferred_sell_count) as u64);
            rebuilt.unknown_count = rebuilt
                .unknown_count
                .saturating_add(group.unknown_count as u64);
            saturated |= group_dir_sat
                || group_total_sat
                || total_sat
                || buy_sat
                || sell_sat
                || nb_sat
                || ns_sat
                || ib_sat
                || is_sat
                || unk_sat;
        }
        rebuilt.event_count = previous.event_count;
        rebuilt.rejected_events = previous.rejected_events;
        let (delta, delta_sat) = saturating_qty_sub_clamped(rebuilt.buy_qty, rebuilt.sell_qty);
        rebuilt.delta = delta;
        rebuilt.incomplete = previous.incomplete || saturated || delta_sat;
        // Collapsed extrema: consumers must gate on `ordered_extrema` before
        // displaying high/low as intrabar excursions.
        rebuilt.delta_high = rebuilt.delta;
        rebuilt.delta_low = rebuilt.delta;
        rebuilt.ordered_extrema = false;
        self.delta_summary = rebuilt;
        for (&price, group) in &self.exact_trades {
            self.trades
                .entry(price.round_to_step(step))
                .and_modify(|current| current.merge(group))
                .or_insert_with(|| group.clone());
        }
        self.calculate_poc();
        if let (Some(status), Some(poc)) = (previous_poc_status, &mut self.poc) {
            poc.status = status;
        }
    }

    /// Max of some extracted qty across price levels within [`lowest`, `highest`].
    fn max_qty_by<F>(&self, highest: Price, lowest: Price, f: F) -> Qty
    where
        F: Fn(&GroupedTrades) -> Qty,
    {
        let mut max_qty = Qty::default();
        for (price, group) in &self.trades {
            if *price >= lowest && *price <= highest {
                max_qty = max_qty.max(f(group));
            }
        }
        max_qty
    }

    /// Max cluster qty considering only price levels within [`lowest`, `highest`].
    /// Used by the aggregate visible-range computation where the viewport may
    /// show only a subset of each bar's full price range (y-pan/zoom).
    pub fn max_cluster_qty(&self, cluster_kind: ClusterKind, highest: Price, lowest: Price) -> Qty {
        self.max_qty_by(highest, lowest, |group| group.max_cluster_qty(cluster_kind))
    }

    /// Max cluster qty across all price levels in this bar (unfiltered).
    /// Used for per-bar individual scaling, the full bar should contribute.
    pub fn max_cluster_qty_all(&self, cluster_kind: ClusterKind) -> Qty {
        self.trades
            .values()
            .map(|group| group.max_cluster_qty(cluster_kind))
            .max()
            .unwrap_or_default()
    }

    /// This bar's rows joined onto `step`, for drawing. Only the rows and their
    /// point of control are filled in.
    pub fn grouped_rows(&self, step: PriceStep) -> Self {
        let mut rows = Self::default();
        for (price, group) in &self.trades {
            rows.trades
                .entry(price.round_to_step(step))
                .and_modify(|current| current.merge(group))
                .or_insert_with(|| group.clone());
        }
        rows.calculate_poc();
        rows
    }

    /// Selects the highest-volume row and resets its fill status.
    /// For equal positive volumes, chooses the highest price. Sets `poc` to
    /// `None` when no row has positive volume.
    pub fn calculate_poc(&mut self) {
        if self.trades.is_empty() {
            self.poc = None;
            return;
        }

        let mut max_volume = Qty::ZERO;
        let mut poc_price = None;

        for (price, group) in &self.trades {
            let total_volume = group.total_qty();
            if total_volume <= Qty::ZERO {
                continue;
            }
            if total_volume > max_volume
                || (total_volume == max_volume && poc_price.is_none_or(|current| *price > current))
            {
                max_volume = total_volume;
                poc_price = Some(*price);
            }
        }

        let Some(poc_price) = poc_price else {
            self.poc = None;
            return;
        };

        self.poc = Some(PointOfControl {
            price: poc_price,
            volume: max_volume,
            status: NPoc::default(),
        });
    }

    pub fn set_poc_status(&mut self, status: NPoc) {
        if let Some(poc) = &mut self.poc {
            poc.status = status;
        }
    }

    pub fn poc_price(&self) -> Option<Price> {
        self.poc.map(|poc| poc.price)
    }

    pub fn clear(&mut self) {
        self.delta_summary = BarDeltaSummary::default();
        self.trades.clear();
        self.exact_trades.clear();
        self.poc = None;
        self.gapped = false;
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default, Deserialize, Serialize)]
pub enum ClusterKind {
    #[default]
    BidAsk,
    VolumeProfile,
    DeltaProfile,
    Table,
}

impl ClusterKind {
    pub const ALL: [ClusterKind; 4] = [
        ClusterKind::BidAsk,
        ClusterKind::VolumeProfile,
        ClusterKind::DeltaProfile,
        ClusterKind::Table,
    ];
}

impl std::fmt::Display for ClusterKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterKind::BidAsk => write!(f, "Bid/Ask"),
            ClusterKind::VolumeProfile => write!(f, "Volume Profile"),
            ClusterKind::DeltaProfile => write!(f, "Delta Profile"),
            ClusterKind::Table => write!(f, "Table"),
        }
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub enum ClusterScaling {
    #[default]
    /// Scale based on the maximum quantity in the visible range.
    VisibleRange,
    /// Blend global VisibleRange and per-cluster Individual using a weight in [0.0, 1.0].
    /// weight = fraction of global contribution (1.0 == all-global, 0.0 == all-individual).
    Hybrid { weight: f32 },
    /// Scale based only on the maximum quantity inside the datapoint (per-candle).
    Datapoint,
}

impl ClusterScaling {
    pub const ALL: [ClusterScaling; 3] = [
        ClusterScaling::VisibleRange,
        ClusterScaling::Hybrid { weight: 0.2 },
        ClusterScaling::Datapoint,
    ];

    /// Blend the global visible-range max qty with the per-candle individual max qty
    /// according to the scaling strategy.
    pub fn effective_qty(self, visible_max: f64, individual_max: Qty) -> f64 {
        match self {
            ClusterScaling::VisibleRange => Qty::scale_or_one(visible_max),
            ClusterScaling::Datapoint => individual_max.to_scale_or_one(),
            ClusterScaling::Hybrid { weight } => {
                let w = weight.clamp(0.0, 1.0) as f64;
                Qty::scale_or_one(visible_max * w + individual_max.to_f64() * (1.0 - w))
            }
        }
    }
}

impl std::fmt::Display for ClusterScaling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClusterScaling::VisibleRange => write!(f, "Visible Range"),
            ClusterScaling::Hybrid { weight } => write!(f, "Hybrid (weight: {:.2})", weight),
            ClusterScaling::Datapoint => write!(f, "Per-candle"),
        }
    }
}

impl std::cmp::Eq for ClusterScaling {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum StackedImbalanceSide {
    Buy,
    Sell,
}

/// Explicit policy governing diagonal imbalance evaluation when the opposite-side
/// diagonal level has zero volume (`opposite_qty == Qty::ZERO`).
///
/// Zero opposite-side volume is never silently treated as qualified or as an
/// infinite ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ZeroDenominatorPolicy {
    /// Opposite-side zero volume disqualifies the candidate level.
    #[default]
    Disqualify,
    /// Opposite-side zero volume qualifies the candidate level provided its own
    /// directional volume is strictly positive and clears `min_volume`.
    QualifyIfMinVolumeMet,
    /// Substitutes a positive floor denominator for zero opposite-side volume
    /// when checking `own_qty > floor * min_ratio` (still requiring `own_qty > 0`
    /// and `own_qty >= min_volume`). A non-positive floor disqualifies.
    FloorDenominator(Qty),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StackedImbalanceConfig {
    /// Minimum ratio `own_qty / opposite_qty` that must be strictly exceeded (`>`).
    pub min_ratio: f64,
    /// Minimum directional volume required on the qualifying side at each level (`>=`, and `> Qty::ZERO`).
    pub min_volume: Qty,
    /// Minimum number of consecutive qualifying price levels on the same side to form a zone.
    pub min_consecutive_levels: usize,
    /// Number of `PriceStep` levels to offset diagonally for the opposite-side comparison.
    /// Standard diagonal imbalance uses `1` (`P - step` for Buy, `P + step` for Sell).
    pub diagonal_steps: u32,
    /// Explicit policy when the opposite-side diagonal level has zero volume.
    pub zero_denominator_policy: ZeroDenominatorPolicy,
    /// Whether inferred aggressor sides (`InferredBuy`/`InferredSell`) contribute alongside
    /// native aggressor sides. Unknown-side volume never contributes regardless of this flag.
    pub include_inferred: bool,
}

impl Default for StackedImbalanceConfig {
    fn default() -> Self {
        Self {
            min_ratio: 3.0,
            min_volume: Qty::ZERO,
            min_consecutive_levels: 3,
            diagonal_steps: 1,
            zero_denominator_policy: ZeroDenominatorPolicy::Disqualify,
            include_inferred: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackedImbalanceLevel {
    pub price: Price,
    pub side_qty: Qty,
    pub opposite_qty: Qty,
    pub side_breakdown: TradeSideBreakdown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackedImbalanceZone {
    pub side: StackedImbalanceSide,
    pub low_price: Price,
    pub high_price: Price,
    pub levels: Vec<StackedImbalanceLevel>,
    pub side_breakdown: TradeSideBreakdown,
}

impl StackedImbalanceZone {
    pub fn len(&self) -> usize {
        self.levels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.levels.is_empty()
    }

    pub fn prices(&self) -> impl Iterator<Item = Price> + '_ {
        self.levels.iter().map(|level| level.price)
    }

    pub fn contains_price(&self, price: Price) -> bool {
        self.levels.iter().any(|level| level.price == price)
    }

    pub fn total_side_qty(&self) -> Qty {
        self.levels.iter().fold(Qty::ZERO, |acc, level| {
            saturating_qty_add(acc, level.side_qty)
        })
    }

    pub fn total_opposite_qty(&self) -> Qty {
        self.levels.iter().fold(Qty::ZERO, |acc, level| {
            saturating_qty_add(acc, level.opposite_qty)
        })
    }
}

#[inline]
fn merge_side_breakdown(target: &mut TradeSideBreakdown, src: &TradeSideBreakdown) {
    target.native_buy = saturating_qty_add(target.native_buy, src.native_buy);
    target.native_sell = saturating_qty_add(target.native_sell, src.native_sell);
    target.inferred_buy = saturating_qty_add(target.inferred_buy, src.inferred_buy);
    target.inferred_sell = saturating_qty_add(target.inferred_sell, src.inferred_sell);
    target.unknown = saturating_qty_add(target.unknown, src.unknown);
}

#[inline]
fn directional_side_qty(
    breakdown: &TradeSideBreakdown,
    side: StackedImbalanceSide,
    include_inferred: bool,
) -> Qty {
    match (side, include_inferred) {
        (StackedImbalanceSide::Buy, true) => {
            saturating_qty_add(breakdown.native_buy, breakdown.inferred_buy)
        }
        (StackedImbalanceSide::Buy, false) => breakdown.native_buy,
        (StackedImbalanceSide::Sell, true) => {
            saturating_qty_add(breakdown.native_sell, breakdown.inferred_sell)
        }
        (StackedImbalanceSide::Sell, false) => breakdown.native_sell,
    }
}

/// Whether `own` is strictly more than `opposite * min_ratio`. Compared in whole
/// units, because 1.15 has no exact `f64` and 115 would beat 100 at 15%.
pub fn exceeds_min_ratio(own: Qty, opposite: Qty, min_ratio: f64) -> bool {
    const RATIO_SCALE: i128 = 1_000_000_000;
    if !min_ratio.is_finite() || min_ratio < 0.0 || own <= Qty::ZERO {
        return false;
    }
    if opposite <= Qty::ZERO {
        return true;
    }
    let scaled = (min_ratio * RATIO_SCALE as f64).round();
    if !scaled.is_finite() || scaled >= i128::MAX as f64 {
        return false;
    }
    let ratio = scaled as i128;
    let Some(lhs) = i128::from(own.units).checked_mul(RATIO_SCALE) else {
        return false;
    };
    let Some(rhs) = i128::from(opposite.units).checked_mul(ratio) else {
        return false;
    };
    lhs > rhs
}

fn qualifies_diagonal(own_qty: Qty, opposite_qty: Qty, config: &StackedImbalanceConfig) -> bool {
    if own_qty <= Qty::ZERO || own_qty < config.min_volume {
        return false;
    }
    if opposite_qty <= Qty::ZERO {
        return match config.zero_denominator_policy {
            ZeroDenominatorPolicy::Disqualify => false,
            ZeroDenominatorPolicy::QualifyIfMinVolumeMet => true,
            ZeroDenominatorPolicy::FloorDenominator(floor) => {
                floor > Qty::ZERO && exceeds_min_ratio(own_qty, floor, config.min_ratio)
            }
        };
    }
    exceeds_min_ratio(own_qty, opposite_qty, config.min_ratio)
}

fn flush_stacked_run(
    run: &mut Vec<StackedImbalanceLevel>,
    min_consecutive_levels: usize,
    side: StackedImbalanceSide,
    out: &mut Vec<StackedImbalanceZone>,
) {
    if run.len() < min_consecutive_levels {
        run.clear();
        return;
    }
    let levels = std::mem::take(run);
    let low_price = levels[0].price;
    let high_price = levels[levels.len() - 1].price;
    let mut side_breakdown = TradeSideBreakdown::default();
    for level in &levels {
        merge_side_breakdown(&mut side_breakdown, &level.side_breakdown);
    }
    out.push(StackedImbalanceZone {
        side,
        low_price,
        high_price,
        levels,
        side_breakdown,
    });
}

fn collect_side_stacked_zones(
    levels: &std::collections::BTreeMap<Price, TradeSideBreakdown>,
    step: PriceStep,
    side: StackedImbalanceSide,
    config: &StackedImbalanceConfig,
    out: &mut Vec<StackedImbalanceZone>,
) {
    let diagonal_offset = match side {
        StackedImbalanceSide::Buy => -i64::from(config.diagonal_steps),
        StackedImbalanceSide::Sell => i64::from(config.diagonal_steps),
    };
    let opposite_side = match side {
        StackedImbalanceSide::Buy => StackedImbalanceSide::Sell,
        StackedImbalanceSide::Sell => StackedImbalanceSide::Buy,
    };

    let mut run: Vec<StackedImbalanceLevel> = Vec::new();
    for (&price, &breakdown) in levels {
        let own_qty = directional_side_qty(&breakdown, side, config.include_inferred);
        let Some(opp_price) = price.checked_add_steps(diagonal_offset, step) else {
            flush_stacked_run(&mut run, config.min_consecutive_levels, side, out);
            continue;
        };
        let opp_qty = levels.get(&opp_price).map_or(Qty::ZERO, |opp_breakdown| {
            directional_side_qty(opp_breakdown, opposite_side, config.include_inferred)
        });

        if qualifies_diagonal(own_qty, opp_qty, config) {
            if let Some(last) = run.last()
                && last.price.checked_add_steps(1, step) != Some(price)
            {
                flush_stacked_run(&mut run, config.min_consecutive_levels, side, out);
            }
            run.push(StackedImbalanceLevel {
                price,
                side_qty: own_qty,
                opposite_qty: opp_qty,
                side_breakdown: breakdown,
            });
        } else {
            flush_stacked_run(&mut run, config.min_consecutive_levels, side, out);
        }
    }
    flush_stacked_run(&mut run, config.min_consecutive_levels, side, out);
}

impl KlineTrades {
    fn uncoalesced_level_breakdowns(
        &self,
        step: PriceStep,
    ) -> std::collections::BTreeMap<Price, TradeSideBreakdown> {
        let mut levels = std::collections::BTreeMap::new();
        let source = if self.exact_trades.is_empty() {
            &self.trades
        } else {
            &self.exact_trades
        };
        for (&price, group) in source {
            let level_price = price.round_to_step(step);
            let breakdown = group.side_breakdown();
            levels
                .entry(level_price)
                .and_modify(|existing| merge_side_breakdown(existing, &breakdown))
                .or_insert(breakdown);
        }
        levels
    }

    /// Average volume of the traded rows when trades are grouped by `step`.
    pub fn mean_row_volume(&self, step: PriceStep) -> f64 {
        let rows = self.uncoalesced_level_breakdowns(step).len();
        if rows == 0 {
            return 0.0;
        }
        self.delta_summary.total_qty.to_f64() / rows as f64
    }

    /// Compute stacked footprint imbalance zones from the pre-coalescing bar profile.
    ///
    /// When exact-price trades are retained, levels are grouped by `step` directly
    /// from `exact_trades`, keeping zone membership invariant across display
    /// coalescing (`regroup` / screen pixel coalescing).
    pub fn stacked_imbalance_zones(
        &self,
        step: PriceStep,
        config: &StackedImbalanceConfig,
    ) -> Vec<StackedImbalanceZone> {
        if step.units <= 0
            || config.min_consecutive_levels == 0
            || config.diagonal_steps == 0
            || !config.min_ratio.is_finite()
            || config.min_ratio < 0.0
        {
            return Vec::new();
        }

        let levels = self.uncoalesced_level_breakdowns(step);
        if levels.is_empty() {
            return Vec::new();
        }

        let mut zones = Vec::new();
        collect_side_stacked_zones(&levels, step, StackedImbalanceSide::Buy, config, &mut zones);
        collect_side_stacked_zones(
            &levels,
            step,
            StackedImbalanceSide::Sell,
            config,
            &mut zones,
        );
        zones.sort_by_key(|zone| (zone.low_price, zone.high_price, zone.side));
        zones
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::unit::MinTicksize;

    #[test]
    fn trade_side_from_bool_matches_is_sell_convention() {
        assert_eq!(TradeSide::from(true), TradeSide::Sell);
        assert_eq!(TradeSide::from(false), TradeSide::Buy);
    }

    #[test]
    fn bar_delta_summary_fixture_f1_arrival_order() {
        let events = [
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Sell, Qty::from_f64(8.0)),
            (TradeSide::Buy, Qty::from_f64(2.0)),
        ];
        let summary = BarDeltaSummary::from_events(events);

        assert_eq!(summary.total_qty, Qty::from_f64(15.0));
        assert_eq!(summary.buy_qty, Qty::from_f64(7.0));
        assert_eq!(summary.sell_qty, Qty::from_f64(8.0));
        assert_eq!(summary.unknown_qty, Qty::ZERO);
        assert_eq!(summary.delta, Qty::from_f64(-1.0));
        assert_eq!(summary.delta_high, Qty::from_f64(5.0));
        assert_eq!(summary.delta_low, Qty::from_f64(-3.0));
        assert!(!summary.incomplete);
        assert_eq!(summary.buy_count, 2);
        assert_eq!(summary.sell_count, 1);
        assert_eq!(summary.unknown_count, 0);
    }

    #[test]
    fn bar_delta_summary_unknown_side_marks_incomplete() {
        let events = [
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Unknown, Qty::from_f64(8.0)),
            (TradeSide::Buy, Qty::from_f64(2.0)),
        ];
        let summary = BarDeltaSummary::from_events(events);

        assert_eq!(summary.total_qty, Qty::from_f64(15.0));
        assert_eq!(summary.buy_qty, Qty::from_f64(7.0));
        assert_eq!(summary.sell_qty, Qty::ZERO);
        assert_eq!(summary.unknown_qty, Qty::from_f64(8.0));
        assert_eq!(summary.delta, Qty::from_f64(7.0));
        assert_eq!(summary.delta_high, Qty::from_f64(7.0));
        assert_eq!(summary.delta_low, Qty::ZERO);
        assert!(summary.incomplete);
        assert_eq!(summary.unknown_count, 1);
    }

    #[test]
    fn bar_delta_summary_arrival_order_differs_from_sorted_order() {
        let arrival_order = [
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Sell, Qty::from_f64(8.0)),
            (TradeSide::Buy, Qty::from_f64(2.0)),
        ];
        let sorted_order = [
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Buy, Qty::from_f64(2.0)),
            (TradeSide::Sell, Qty::from_f64(8.0)),
        ];

        let arrival_summary = BarDeltaSummary::from_events(arrival_order);
        let sorted_summary = BarDeltaSummary::from_events(sorted_order);

        assert_eq!(arrival_summary.delta, sorted_summary.delta);
        assert_eq!(arrival_summary.delta_high, Qty::from_f64(5.0));
        assert_eq!(sorted_summary.delta_high, Qty::from_f64(7.0));
        assert_ne!(arrival_summary.delta_high, sorted_summary.delta_high);
    }

    #[test]
    fn clear_resets_coverage_so_replay_cannot_double_count() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut kline_trades = KlineTrades::new();
        kline_trades.add_trade_to_nearest_bin(
            &Trade::native(
                UnixMs::new(1),
                false,
                Price::from_f32(100.0),
                Qty::from_f64(5.0),
            ),
            step,
        );
        kline_trades.clear();
        assert_eq!(kline_trades.bar_delta_summary().event_count, 0);
        assert_eq!(kline_trades.bar_delta_summary().total_qty, Qty::ZERO);
        // Replaying after a clear starts a fresh ordered path.
        kline_trades.add_trade_to_nearest_bin(
            &Trade::native(
                UnixMs::new(2),
                true,
                Price::from_f32(101.0),
                Qty::from_f64(8.0),
            ),
            step,
        );
        assert_eq!(
            kline_trades.bar_delta_summary().total_qty,
            Qty::from_f64(8.0)
        );
        assert_eq!(kline_trades.bar_delta_summary().delta, Qty::from_f64(-8.0));
        assert!(kline_trades.bar_delta_summary().ordered_extrema);
    }

    #[test]
    fn trade_after_regroup_cannot_rearm_ordered_extrema() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut kline_trades = KlineTrades::new();
        for (time, is_sell, price, qty) in [
            (1, false, 100.0, 5.0),
            (2, true, 101.0, 8.0),
            (3, false, 100.0, 2.0),
        ] {
            kline_trades.add_trade_to_nearest_bin(
                &Trade::native(
                    UnixMs::new(time),
                    is_sell,
                    Price::from_f32(price),
                    Qty::from_f64(qty),
                ),
                step,
            );
        }
        kline_trades.regroup(step);
        assert!(!kline_trades.bar_delta_summary().ordered_extrema);
        kline_trades.add_trade_to_nearest_bin(
            &Trade::native(
                UnixMs::new(4),
                false,
                Price::from_f32(100.0),
                Qty::from_f64(1.0),
            ),
            step,
        );
        // Still collapsed: a new trade must not pretend the old path survived.
        assert!(!kline_trades.bar_delta_summary().ordered_extrema);
        assert_eq!(kline_trades.bar_delta_summary().delta, Qty::from_f64(0.0));
    }

    /// Regroup on a bar with only exact-price trades must preserve totals and
    /// buckets while collapsing the ordered path. (Unknown-side prints cannot
    /// enter `KlineTrades` until adapters emit them; that branch is covered by
    /// `BarDeltaSummary` unit tests and remains a documented integration gap.)
    #[test]
    fn regroup_preserves_buckets_and_collapses_extrema() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut kline_trades = KlineTrades::new();
        for (time, is_sell, price, qty) in [
            (1, false, 100.0, 5.0),
            (2, false, 100.0, 2.0),
            (3, true, 101.0, 8.0),
        ] {
            kline_trades.add_trade_to_nearest_bin(
                &Trade::native(
                    UnixMs::new(time),
                    is_sell,
                    Price::from_f32(price),
                    Qty::from_f64(qty),
                ),
                step,
            );
        }
        kline_trades.regroup(step);
        let after = kline_trades.bar_delta_summary();
        assert_eq!(after.total_qty, Qty::from_f64(15.0));
        assert_eq!(after.buy_qty, Qty::from_f64(7.0));
        assert_eq!(after.sell_qty, Qty::from_f64(8.0));
        assert_eq!(after.delta, Qty::from_f64(-1.0));
        assert_eq!(after.delta_high, after.delta);
        assert_eq!(after.delta_low, after.delta);
        assert!(!after.ordered_extrema);
        assert_eq!(after.event_count, 3);
        assert!(!kline_trades.trades.is_empty());
    }

    #[test]
    fn side_bin_bar_survives_regroup_with_collapsed_extrema() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut kline_trades = KlineTrades::new();
        for (time, is_sell, price, qty) in [
            (1, false, 100.0, 5.0),
            (2, true, 101.0, 8.0),
            (3, false, 100.0, 2.0),
        ] {
            kline_trades.add_trade_to_side_bin(
                &Trade::native(
                    UnixMs::new(time),
                    is_sell,
                    Price::from_f32(price),
                    Qty::from_f64(qty),
                ),
                step,
            );
        }
        let before = kline_trades.bar_delta_summary();
        assert_eq!(before.delta, Qty::from_f64(-1.0));
        assert!(before.ordered_extrema);

        kline_trades.regroup(step);
        let after = kline_trades.bar_delta_summary();
        // exact_trades is empty for side-bin bars; coverage must not vanish.
        assert_eq!(after.event_count, 3);
        assert_eq!(after.delta, Qty::from_f64(-1.0));
        assert_eq!(after.buy_count, 2);
        assert_eq!(after.sell_count, 1);
        assert!(!after.ordered_extrema);
        assert_eq!(after.delta_high, after.delta);
        assert_eq!(after.delta_low, after.delta);
        // Bucket invariants survive the collapse.
        assert_eq!(after.buy_qty, Qty::from_f64(7.0));
        assert_eq!(after.sell_qty, Qty::from_f64(8.0));
        assert_eq!(after.total_qty, Qty::from_f64(15.0));
        assert_eq!(
            after.buy_qty + after.sell_qty + after.unknown_qty,
            after.total_qty
        );

        // A trade after regroup accumulates from the true bar volume.
        kline_trades.add_trade_to_side_bin(
            &Trade::native(
                UnixMs::new(4),
                false,
                Price::from_f32(100.0),
                Qty::from_f64(1.0),
            ),
            step,
        );
        let extended = kline_trades.bar_delta_summary();
        assert_eq!(extended.buy_qty, Qty::from_f64(8.0));
        assert_eq!(extended.delta, Qty::from_f64(0.0));
        assert_eq!(extended.total_qty, Qty::from_f64(16.0));
        assert!(!extended.ordered_extrema);
    }

    #[test]
    fn empty_summary_means_missing_coverage_not_observed_zero() {
        let summary = BarDeltaSummary::from_events(std::iter::empty());
        assert_eq!(summary.event_count, 0);
        assert_eq!(summary.total_qty, Qty::ZERO);
        // No ordered path exists because nothing was observed.
        assert!(!summary.ordered_extrema);

        let one = BarDeltaSummary::from_events([(TradeSide::Buy, Qty::from_f64(5.0))]);
        assert_eq!(one.event_count, 1);
        assert!(one.ordered_extrema);
    }

    #[test]
    fn two_fresh_reducers_are_deterministic() {
        let events = [
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Unknown, Qty::from_f64(1.5)),
            (TradeSide::Sell, Qty::from_f64(8.0)),
            (TradeSide::Buy, Qty::from_f64(2.25)),
        ];
        let a = BarDeltaSummary::from_events(events);
        let b = BarDeltaSummary::from_events(events);
        assert_eq!(a, b);
        assert!(a.incomplete);
        assert_eq!(a.event_count, 4);
    }

    #[test]
    fn kline_trades_poc_and_bin_quantities() {
        let step = PriceStep::from(MinTicksize::new(0));
        let p100 = Price::from_f32(100.0);
        let p101 = Price::from_f32(101.0);

        let trades = [
            Trade::native(UnixMs::new(1_000), false, p100, Qty::from_f64(5.0)),
            Trade::native(UnixMs::new(2_000), true, p101, Qty::from_f64(8.0)),
            Trade::native(UnixMs::new(3_000), false, p100, Qty::from_f64(2.0)),
        ];

        let mut kline_trades = KlineTrades::new();
        for trade in &trades {
            kline_trades.add_trade_to_nearest_bin(trade, step);
        }
        kline_trades.calculate_poc();

        let poc = kline_trades.poc.expect("POC should be calculated");
        assert_eq!(poc.price, p101);
        assert_eq!(poc.volume, Qty::from_f64(8.0));

        let at_100 = kline_trades
            .trades
            .get(&p100)
            .expect("price 100 bin should exist");
        assert_eq!(at_100.buy_qty, Qty::from_f64(7.0));
        assert_eq!(at_100.sell_qty, Qty::ZERO);

        let at_101 = kline_trades
            .trades
            .get(&p101)
            .expect("price 101 bin should exist");
        assert_eq!(at_101.buy_qty, Qty::ZERO);
        assert_eq!(at_101.sell_qty, Qty::from_f64(8.0));

        // Summary and bins agree: the bar-level ordered path is the same trades.
        let summary = kline_trades.bar_delta_summary();
        assert_eq!(summary.total_qty, Qty::from_f64(15.0));
        assert_eq!(summary.delta, Qty::from_f64(-1.0));
        assert_eq!(summary.delta_high, Qty::from_f64(5.0));
        assert_eq!(summary.delta_low, Qty::from_f64(-3.0));
        assert_eq!(summary.event_count, 3);
        assert!(summary.ordered_extrema);
        assert!(!summary.incomplete);

        // A re-bin cannot reconstruct arrival order; it must say so instead of
        // silently serving wrong extrema.
        kline_trades.regroup(step);
        let regrouped = kline_trades.bar_delta_summary();
        assert_eq!(regrouped.total_qty, Qty::from_f64(15.0));
        assert_eq!(regrouped.delta, Qty::from_f64(-1.0));
        assert!(!regrouped.ordered_extrema);
    }

    #[test]
    fn grouped_rows_keeps_total_buy_and_sell_qty_and_sets_the_poc() {
        let native = PriceStep::from(MinTicksize::new(0));
        // Ten native ticks per row: 100 and 101 join the 100 row, 110 stands alone.
        let row_step = PriceStep {
            units: native.units * 10,
        };
        let trades = [
            Trade::native(
                UnixMs::new(1_000),
                false,
                Price::from_f32(100.0),
                Qty::from_f64(5.0),
            ),
            Trade::native(
                UnixMs::new(2_000),
                false,
                Price::from_f32(101.0),
                Qty::from_f64(3.0),
            ),
            Trade::native(
                UnixMs::new(3_000),
                true,
                Price::from_f32(110.0),
                Qty::from_f64(4.0),
            ),
        ];

        let mut kline_trades = KlineTrades::new();
        for trade in &trades {
            kline_trades.add_trade_to_nearest_bin(trade, native);
        }
        let grouped = kline_trades.grouped_rows(row_step);

        // Totals are preserved when rows are joined.
        let native_summary = kline_trades.bar_delta_summary();
        let grouped_buy = grouped
            .trades
            .values()
            .fold(Qty::ZERO, |acc, g| saturating_qty_add(acc, g.buy_qty));
        let grouped_sell = grouped
            .trades
            .values()
            .fold(Qty::ZERO, |acc, g| saturating_qty_add(acc, g.sell_qty));
        assert_eq!(grouped_buy, native_summary.buy_qty);
        assert_eq!(grouped_sell, native_summary.sell_qty);
        assert_eq!(grouped_buy, Qty::from_f64(8.0));
        assert_eq!(grouped_sell, Qty::from_f64(4.0));
        assert_eq!(grouped.trades.len(), 2);

        // The joined 100 row holds 8 bought, the largest row, so it is the POC.
        let joined = grouped
            .trades
            .get(&Price::from_f32(100.0))
            .expect("100 and 101 join the 100 row");
        assert_eq!(joined.buy_qty, Qty::from_f64(8.0));
        let poc = grouped.poc.expect("grouped rows must set a POC");
        assert_eq!(poc.price, Price::from_f32(100.0));
        assert_eq!(poc.volume, Qty::from_f64(8.0));
    }

    #[test]
    fn saturating_qty_helpers_clamp_and_preserve_in_range() {
        let max_qty = Qty::from_units(i64::MAX);
        let min_qty = Qty::from_units(i64::MIN);
        let one = Qty::from_units(1);

        assert_eq!(
            saturating_qty_add(Qty::from_f64(3.5), Qty::from_f64(1.5)),
            Qty::from_f64(5.0)
        );
        assert_eq!(
            saturating_qty_sub(Qty::from_f64(3.5), Qty::from_f64(5.0)),
            Qty::from_f64(-1.5)
        );
        assert_eq!(saturating_qty_add(max_qty, one), max_qty);
        assert_eq!(saturating_qty_add(max_qty, max_qty), max_qty);
        assert_eq!(saturating_qty_sub(min_qty, one), min_qty);
        assert_eq!(saturating_qty_sub(Qty::ZERO, min_qty), max_qty);
    }

    #[test]
    fn bar_delta_summary_push_saturates_huge_quantities_without_panic() {
        let huge = Qty::from_units(i64::MAX - 10);
        let max_qty = Qty::from_units(i64::MAX);
        let min_qty = Qty::from_units(i64::MIN);

        let mut summary = BarDeltaSummary::default();
        summary.push(TradeSide::Buy, huge);
        assert!(!summary.incomplete);
        summary.push(TradeSide::Buy, huge);
        assert_eq!(summary.total_qty, max_qty);
        assert_eq!(summary.buy_qty, max_qty);
        assert_eq!(summary.delta, max_qty);
        assert_eq!(summary.delta_high, max_qty);
        assert_eq!(summary.event_count, 2);
        assert!(summary.incomplete);

        let mut sell_summary = BarDeltaSummary::default();
        sell_summary.push(TradeSide::Sell, huge);
        assert!(!sell_summary.incomplete);
        sell_summary.push(TradeSide::Sell, huge);
        assert_eq!(sell_summary.total_qty, max_qty);
        assert_eq!(sell_summary.sell_qty, max_qty);
        assert_eq!(sell_summary.delta, min_qty);
        assert_eq!(sell_summary.delta_low, min_qty);
        assert!(sell_summary.incomplete);

        let mut offset_summary = BarDeltaSummary::default();
        offset_summary.push(TradeSide::Buy, huge);
        offset_summary.push(TradeSide::Sell, huge);
        assert_eq!(offset_summary.buy_qty, huge);
        assert_eq!(offset_summary.sell_qty, huge);
        assert_eq!(offset_summary.delta, Qty::ZERO);
        assert_eq!(offset_summary.total_qty, max_qty);
        assert!(offset_summary.incomplete);

        let mut unknown_summary = BarDeltaSummary::default();
        unknown_summary.push(TradeSide::Unknown, huge);
        unknown_summary.push(TradeSide::Unknown, huge);
        assert_eq!(unknown_summary.unknown_qty, max_qty);
        assert_eq!(unknown_summary.total_qty, max_qty);
        assert!(unknown_summary.incomplete);
    }

    #[test]
    fn kline_trades_regroup_saturates_huge_quantities_without_panic() {
        let step = PriceStep::from(MinTicksize::new(0));
        let huge = Qty::from_units(i64::MAX - 5);
        let max_qty = Qty::from_units(i64::MAX);

        let mut kline_trades = KlineTrades::new();
        for (time, is_sell, price) in [
            (1, false, 100.1_f32),
            (2, false, 100.2_f32),
            (3, true, 101.0_f32),
        ] {
            kline_trades.add_trade_to_nearest_bin(
                &Trade::native(UnixMs::new(time), is_sell, Price::from_f32(price), huge),
                step,
            );
        }

        kline_trades.regroup(step);
        let summary = kline_trades.bar_delta_summary();
        assert_eq!(summary.buy_qty, max_qty);
        assert_eq!(summary.sell_qty, huge);
        assert_eq!(summary.total_qty, max_qty);
        assert_eq!(summary.delta, Qty::from_units(5));
        assert_eq!(summary.event_count, 3);
        assert!(summary.incomplete);
        assert!(!summary.ordered_extrema);
        assert_eq!(
            kline_trades
                .trades
                .get(&Price::from_f32(100.0))
                .unwrap()
                .buy_qty,
            max_qty
        );

        let extreme_group = GroupedTrades {
            buy_qty: max_qty,
            sell_qty: Qty::from_units(i64::MIN),
            ..GroupedTrades::default()
        };
        assert_eq!(
            extreme_group.max_cluster_qty(ClusterKind::DeltaProfile),
            max_qty
        );
    }

    #[test]
    fn bar_delta_summary_rejects_negative_qty_in_debug_and_release() {
        let mut empty = BarDeltaSummary::default();
        empty.push(TradeSide::Buy, Qty::from_f64(-2.5));
        assert_eq!(empty.rejected_events, 1);
        assert_eq!(empty.event_count, 0);
        assert_eq!(empty.total_qty, Qty::ZERO);
        assert_eq!(empty.buy_qty, Qty::ZERO);
        assert_eq!(empty.sell_qty, Qty::ZERO);
        assert_eq!(empty.unknown_qty, Qty::ZERO);
        assert_eq!(empty.delta, Qty::ZERO);
        assert_eq!(empty.delta_high, Qty::ZERO);
        assert_eq!(empty.delta_low, Qty::ZERO);
        assert!(empty.incomplete);
        assert!(!empty.ordered_extrema);

        let mut summary = BarDeltaSummary::from_events([
            (TradeSide::Buy, Qty::from_f64(5.0)),
            (TradeSide::Sell, Qty::from_f64(2.0)),
        ]);
        let before = summary;
        summary.push(TradeSide::Sell, Qty::from_f64(-10.0));

        assert_eq!(summary.rejected_events, 1);
        assert_eq!(summary.total_qty, before.total_qty);
        assert_eq!(summary.buy_qty, before.buy_qty);
        assert_eq!(summary.sell_qty, before.sell_qty);
        assert_eq!(summary.unknown_qty, before.unknown_qty);
        assert_eq!(summary.delta, before.delta);
        assert_eq!(summary.delta_high, before.delta_high);
        assert_eq!(summary.delta_low, before.delta_low);
        assert_eq!(summary.buy_count, before.buy_count);
        assert_eq!(summary.sell_count, before.sell_count);
        assert_eq!(summary.unknown_count, before.unknown_count);
        assert_eq!(summary.event_count, before.event_count);
        assert!(summary.incomplete);
        assert_eq!(summary.ordered_extrema, before.ordered_extrema);
    }

    #[test]
    fn kline_trades_rejects_negative_qty_across_all_accumulators_and_regroup() {
        let step = PriceStep::from(MinTicksize::new(0));
        let p100 = Price::from_f32(100.0);
        let p101 = Price::from_f32(101.0);
        let p102 = Price::from_f32(102.0);

        let mut nearest = KlineTrades::new();
        nearest.add_trade_to_nearest_bin(
            &Trade::native(UnixMs::new(1), false, p100, Qty::from_f64(5.0)),
            step,
        );
        nearest.add_trade_to_nearest_bin(
            &Trade::native(UnixMs::new(2), true, p101, Qty::from_f64(2.0)),
            step,
        );
        nearest.add_trade_to_nearest_bin(
            &Trade::native(UnixMs::new(3), true, p102, Qty::from_f64(-50.0)),
            step,
        );
        nearest.add_trade_to_nearest_bin(
            &Trade::native(UnixMs::new(4), false, p100, Qty::from_f64(-3.0)),
            step,
        );
        nearest.calculate_poc();

        let summary = nearest.bar_delta_summary();
        assert_eq!(summary.rejected_events, 2);
        assert_eq!(summary.event_count, 2);
        assert!(summary.incomplete);
        assert_eq!(summary.buy_qty, Qty::from_f64(5.0));
        assert_eq!(summary.sell_qty, Qty::from_f64(2.0));
        assert_eq!(summary.total_qty, Qty::from_f64(7.0));
        assert_eq!(summary.delta, Qty::from_f64(3.0));
        assert!(!nearest.trades.contains_key(&p102));
        assert!(!nearest.exact_trades.contains_key(&p102));
        let bin_100 = nearest.trades.get(&p100).unwrap();
        assert_eq!(bin_100.buy_qty, Qty::from_f64(5.0));
        assert_eq!(bin_100.buy_count, 1);
        assert_eq!(nearest.poc_price(), Some(p100));

        nearest.regroup(step);
        let regrouped = nearest.bar_delta_summary();
        assert_eq!(regrouped.rejected_events, 2);
        assert_eq!(regrouped.event_count, 2);
        assert!(regrouped.incomplete);
        assert!(!regrouped.ordered_extrema);
        assert_eq!(regrouped.buy_qty, Qty::from_f64(5.0));
        assert_eq!(regrouped.sell_qty, Qty::from_f64(2.0));
        assert_eq!(regrouped.total_qty, Qty::from_f64(7.0));
        assert_eq!(regrouped.delta, Qty::from_f64(3.0));
        assert!(!nearest.trades.contains_key(&p102));

        let mut side_bin = KlineTrades::new();
        side_bin.add_trade_to_side_bin(
            &Trade::native(UnixMs::new(1), false, p100, Qty::from_f64(-4.0)),
            step,
        );
        assert!(side_bin.trades.is_empty());
        let side_summary = side_bin.bar_delta_summary();
        assert_eq!(side_summary.rejected_events, 1);
        assert_eq!(side_summary.event_count, 0);
        assert!(side_summary.incomplete);
    }

    #[test]
    fn stacked_imbalance_requires_consecutive_qualifying_levels() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut trades = KlineTrades::new();
        let p = |v: f32| Price::from_f32(v);
        let q = Qty::from_f64;

        // Build buy levels with a 2-level run broken by an exact-ratio (non-exceeding) level,
        // a 3-level qualifying run broken by a sub-min_volume level, and a 2-level run across
        // a missing price-step gap.
        let entries: &[(f32, bool, f64)] = &[
            // 99: opposite sell for 100
            (99.0, true, 10.0),
            // 100, 101: 2 consecutive qualifying buys (35 > 10 * 3, 35 > 5 * 3)
            (100.0, false, 35.0),
            (100.0, true, 5.0),
            (101.0, false, 35.0),
            (101.0, true, 5.0),
            // 102: exact 3.0x ratio (15 == 5 * 3) -> must NOT exceed ratio, breaks run
            (102.0, false, 15.0),
            (102.0, true, 5.0),
            // 103, 104, 105: 3 consecutive qualifying buys
            (103.0, false, 35.0),
            (103.0, true, 5.0),
            (104.0, false, 35.0),
            (104.0, true, 5.0),
            (105.0, false, 35.0),
            (105.0, true, 2.0),
            // 106: ratio passes (8 > 2 * 3) but fails min_volume (8 < 10) -> breaks run
            (106.0, false, 8.0),
            (106.0, true, 5.0),
            // 107, 108: only 2 consecutive qualifying buys
            (107.0, false, 35.0),
            (107.0, true, 5.0),
            (108.0, false, 35.0),
            // 110..112: sell zone (sell at 110..112 vs buy at 111..113)
            (110.0, true, 40.0),
            (111.0, false, 10.0),
            (111.0, true, 40.0),
            (112.0, false, 10.0),
            (112.0, true, 40.0),
            (113.0, false, 10.0),
        ];

        for (i, &(price, is_sell, qty)) in entries.iter().enumerate() {
            trades.add_trade_to_nearest_bin(
                &Trade::native(UnixMs::new(i as u64 + 1), is_sell, p(price), q(qty)),
                step,
            );
        }

        let config = StackedImbalanceConfig {
            min_ratio: 3.0,
            min_volume: q(10.0),
            min_consecutive_levels: 3,
            diagonal_steps: 1,
            zero_denominator_policy: ZeroDenominatorPolicy::Disqualify,
            include_inferred: true,
        };

        let zones = trades.stacked_imbalance_zones(step, &config);
        assert_eq!(zones.len(), 2);

        let buy_zone = &zones[0];
        assert_eq!(buy_zone.side, StackedImbalanceSide::Buy);
        assert_eq!(buy_zone.low_price, p(103.0));
        assert_eq!(buy_zone.high_price, p(105.0));
        assert_eq!(
            buy_zone.prices().collect::<Vec<_>>(),
            vec![p(103.0), p(104.0), p(105.0)]
        );

        let sell_zone = &zones[1];
        assert_eq!(sell_zone.side, StackedImbalanceSide::Sell);
        assert_eq!(sell_zone.low_price, p(110.0));
        assert_eq!(sell_zone.high_price, p(112.0));
        assert_eq!(
            sell_zone.prices().collect::<Vec<_>>(),
            vec![p(110.0), p(111.0), p(112.0)]
        );
    }

    #[test]
    fn stacked_imbalance_gap_breaks_qualifying_run() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut trades = KlineTrades::new();
        let p = |v: f32| Price::from_f32(v);
        let q = Qty::from_f64;

        // Three individually qualifying buy levels at 107, 108, and 110 with tick 109 absent.
        let entries: &[(f32, bool, f64)] = &[
            (106.0, true, 5.0),
            (107.0, false, 35.0),
            (107.0, true, 5.0),
            (108.0, false, 35.0),
            (110.0, false, 35.0),
        ];

        for (i, &(price, is_sell, qty)) in entries.iter().enumerate() {
            trades.add_trade_to_nearest_bin(
                &Trade::native(UnixMs::new(i as u64 + 1), is_sell, p(price), q(qty)),
                step,
            );
        }

        // Explicit QualifyIfMinVolumeMet ensures 110 qualifies despite missing diagonal 109.
        let config = StackedImbalanceConfig {
            min_ratio: 3.0,
            min_volume: q(10.0),
            min_consecutive_levels: 3,
            diagonal_steps: 1,
            zero_denominator_policy: ZeroDenominatorPolicy::QualifyIfMinVolumeMet,
            include_inferred: true,
        };

        // Prove 107, 108, and 110 all individually qualify with min run = 1.
        let min_run_one = StackedImbalanceConfig {
            min_consecutive_levels: 1,
            ..config
        };
        let single_zones = trades.stacked_imbalance_zones(step, &min_run_one);
        assert_eq!(single_zones.len(), 2);
        assert_eq!(single_zones[0].side, StackedImbalanceSide::Buy);
        assert_eq!(
            single_zones[0].prices().collect::<Vec<_>>(),
            vec![p(107.0), p(108.0)]
        );
        assert_eq!(single_zones[1].side, StackedImbalanceSide::Buy);
        assert_eq!(single_zones[1].prices().collect::<Vec<_>>(), vec![p(110.0)]);

        // Absent tick 109 must break adjacency so 107, 108, 110 do NOT form a 3-level zone.
        assert!(trades.stacked_imbalance_zones(step, &config).is_empty());

        // Contiguous positive control: filling tick 109 bridges 107..=110 into one zone.
        let mut contiguous_trades = trades.clone();
        contiguous_trades.add_trade_to_nearest_bin(
            &Trade::native(UnixMs::new(10), false, p(109.0), q(35.0)),
            step,
        );
        let contiguous_zones = contiguous_trades.stacked_imbalance_zones(step, &config);
        assert_eq!(contiguous_zones.len(), 1);
        assert_eq!(contiguous_zones[0].side, StackedImbalanceSide::Buy);
        assert_eq!(contiguous_zones[0].low_price, p(107.0));
        assert_eq!(contiguous_zones[0].high_price, p(110.0));
        assert_eq!(
            contiguous_zones[0].prices().collect::<Vec<_>>(),
            vec![p(107.0), p(108.0), p(109.0), p(110.0)]
        );
    }

    #[test]
    fn stacked_imbalance_zero_opposite_volume_follows_declared_policy() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut trades = KlineTrades::new();
        let p = |v: f32| Price::from_f32(v);
        let q = Qty::from_f64;

        // 100, 101, 102 have strong buy volume (25) with zero opposite sell volume.
        // 105 has buy volume (5) below min_volume (10); 106, 107 have buy volume (25).
        for (i, &(price, qty)) in [
            (100.0, 25.0),
            (101.0, 25.0),
            (102.0, 25.0),
            (105.0, 5.0),
            (106.0, 25.0),
            (107.0, 25.0),
        ]
        .iter()
        .enumerate()
        {
            trades.add_trade_to_nearest_bin(
                &Trade::native(UnixMs::new(i as u64 + 1), false, p(price), q(qty)),
                step,
            );
        }

        // Declared default policy: Disqualify zero denominator (never treated as infinite ratio).
        let default_config = StackedImbalanceConfig {
            min_volume: q(10.0),
            ..StackedImbalanceConfig::default()
        };
        assert_eq!(
            default_config.zero_denominator_policy,
            ZeroDenominatorPolicy::Disqualify
        );
        assert!(
            trades
                .stacked_imbalance_zones(step, &default_config)
                .is_empty()
        );

        // Explicit policy: QualifyIfMinVolumeMet allows 100..=102, while 105 still fails min_volume.
        let qualify_config = StackedImbalanceConfig {
            zero_denominator_policy: ZeroDenominatorPolicy::QualifyIfMinVolumeMet,
            ..default_config
        };
        let zones = trades.stacked_imbalance_zones(step, &qualify_config);
        assert_eq!(zones.len(), 1);
        assert_eq!(zones[0].side, StackedImbalanceSide::Buy);
        assert_eq!(zones[0].low_price, p(100.0));
        assert_eq!(zones[0].high_price, p(102.0));

        // Explicit policy: FloorDenominator evaluates ratio against the floor.
        let strict_floor = StackedImbalanceConfig {
            zero_denominator_policy: ZeroDenominatorPolicy::FloorDenominator(q(10.0)),
            ..default_config
        };
        assert!(
            trades
                .stacked_imbalance_zones(step, &strict_floor)
                .is_empty()
        );

        let passing_floor = StackedImbalanceConfig {
            zero_denominator_policy: ZeroDenominatorPolicy::FloorDenominator(q(5.0)),
            ..default_config
        };
        let floor_zones = trades.stacked_imbalance_zones(step, &passing_floor);
        assert_eq!(floor_zones.len(), 1);
        assert_eq!(floor_zones[0].low_price, p(100.0));
        assert_eq!(floor_zones[0].high_price, p(102.0));

        // Non-positive floor still disqualifies.
        let zero_floor = StackedImbalanceConfig {
            zero_denominator_policy: ZeroDenominatorPolicy::FloorDenominator(Qty::ZERO),
            ..default_config
        };
        assert!(trades.stacked_imbalance_zones(step, &zero_floor).is_empty());
    }

    #[test]
    fn stacked_imbalance_ignores_unknown_side_volume() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut trades = KlineTrades::new();
        let p = |v: f32| Price::from_f32(v);
        let q = Qty::from_f64;

        let inputs = [
            // 99: small native sell + massive unknown volume (unknown must not inflate sell).
            Trade::native(UnixMs::new(1), true, p(99.0), q(5.0)),
            Trade::unknown(UnixMs::new(2), p(99.0), q(500.0)),
            // 100..=102: native + inferred buys clear 3x opposite sell (5.0).
            Trade::native(UnixMs::new(3), false, p(100.0), q(20.0)),
            Trade::inferred(UnixMs::new(4), false, p(100.0), q(15.0)),
            Trade::native(UnixMs::new(5), true, p(100.0), q(5.0)),
            Trade::native(UnixMs::new(6), false, p(101.0), q(20.0)),
            Trade::inferred(UnixMs::new(7), false, p(101.0), q(15.0)),
            Trade::native(UnixMs::new(8), true, p(101.0), q(5.0)),
            Trade::native(UnixMs::new(9), false, p(102.0), q(35.0)),
            Trade::unknown(UnixMs::new(10), p(102.0), q(500.0)),
            // 103..=105: unknown-only levels must never qualify even under QualifyIfMinVolumeMet.
            Trade::unknown(UnixMs::new(11), p(103.0), q(500.0)),
            Trade::unknown(UnixMs::new(12), p(104.0), q(500.0)),
            Trade::unknown(UnixMs::new(13), p(105.0), q(500.0)),
            // 106..=108: native buys facing unknown-only 105 (zero directional sell at 105).
            Trade::native(UnixMs::new(14), false, p(106.0), q(20.0)),
            Trade::native(UnixMs::new(15), false, p(107.0), q(20.0)),
            Trade::native(UnixMs::new(16), false, p(108.0), q(20.0)),
        ];

        for trade in &inputs {
            trades.add_trade_to_nearest_bin(trade, step);
        }

        // Under QualifyIfMinVolumeMet, 103..=105 still must NOT qualify because unknown is
        // never treated as directional buy/sell; 106..=108 also wait on min_volume=25.
        let config = StackedImbalanceConfig {
            min_ratio: 3.0,
            min_volume: q(25.0),
            min_consecutive_levels: 3,
            diagonal_steps: 1,
            zero_denominator_policy: ZeroDenominatorPolicy::QualifyIfMinVolumeMet,
            include_inferred: true,
        };

        let zones = trades.stacked_imbalance_zones(step, &config);
        assert_eq!(zones.len(), 1);
        let zone = &zones[0];
        assert_eq!(zone.side, StackedImbalanceSide::Buy);
        assert_eq!(zone.low_price, p(100.0));
        assert_eq!(zone.high_price, p(102.0));
        assert_eq!(zone.side_breakdown.native_buy, q(75.0));
        assert_eq!(zone.side_breakdown.inferred_buy, q(30.0));
        assert_eq!(zone.side_breakdown.native_sell, q(10.0));
        assert_eq!(zone.side_breakdown.inferred_sell, Qty::ZERO);
        assert_eq!(zone.side_breakdown.unknown, q(500.0));

        // Excluding inferred sides keeps native and inferred separated: 100 and 101 drop to
        // native_buy=20 < min_volume(25), so no 3-level zone remains.
        let native_only = StackedImbalanceConfig {
            include_inferred: false,
            ..config
        };
        assert!(
            trades
                .stacked_imbalance_zones(step, &native_only)
                .is_empty()
        );
    }

    #[test]
    fn stacked_imbalance_zone_membership_is_coalescing_invariant() {
        use crate::chart::Basis;
        use crate::chart::kline::SeriesColor;
        use crate::chart::kline::series::KlineSeries;
        use exchange::adapter::Exchange;
        use exchange::{Kline, Ticker, TickerInfo, Timeframe, Volume};

        let base_step = PriceStep::from(MinTicksize::new(0));
        let coarse_step = PriceStep::from(MinTicksize::new(1));
        let mut trades = KlineTrades::new();
        let p = |v: f64| Price::from_f64(v);
        let q = Qty::from_f64;

        // Sub-step exact prices round to base_step=1.0 (99, 100, 101, 102, 103).
        let raw_trades = [
            Trade::native(UnixMs::new(1), true, p(99.1), q(5.0)),
            Trade::native(UnixMs::new(2), false, p(100.2), q(20.0)),
            Trade::native(UnixMs::new(3), false, p(100.3), q(15.0)),
            Trade::native(UnixMs::new(4), true, p(100.1), q(5.0)),
            Trade::native(UnixMs::new(5), false, p(101.2), q(35.0)),
            Trade::native(UnixMs::new(6), true, p(101.4), q(5.0)),
            Trade::native(UnixMs::new(7), false, p(102.1), q(35.0)),
        ];
        for trade in &raw_trades {
            trades.add_trade_to_nearest_bin(trade, base_step);
        }

        let config = StackedImbalanceConfig {
            min_ratio: 3.0,
            min_volume: q(10.0),
            min_consecutive_levels: 3,
            diagonal_steps: 1,
            zero_denominator_policy: ZeroDenominatorPolicy::Disqualify,
            include_inferred: true,
        };

        let before_coalescing = trades.stacked_imbalance_zones(base_step, &config);
        assert_eq!(before_coalescing.len(), 1);
        assert_eq!(
            before_coalescing[0].prices().collect::<Vec<_>>(),
            vec![p(100.0), p(101.0), p(102.0)]
        );

        // Coalesce/aggregate display bins onto a 10x coarser step.
        trades.regroup(coarse_step);
        let after_coalescing = trades.stacked_imbalance_zones(base_step, &config);
        assert_eq!(before_coalescing, after_coalescing);

        // Verify via KlineSeries across set_tick_size aggregation changes as well.
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let bar_time = UnixMs::new(60_000);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, base_step);
        let kline = Kline::new(
            bar_time,
            99.0,
            103.0,
            99.0,
            102.0,
            Volume::TotalOnly(q(115.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);
        let timed_trades: Vec<Trade> = raw_trades
            .iter()
            .enumerate()
            .map(|(i, t)| Trade {
                time: UnixMs::new(bar_time.as_u64() + i as u64 + 1),
                ..*t
            })
            .collect();
        series.insert_time_trades(&timed_trades);

        let series_before = series.stacked_imbalance_zones(0, &config);
        assert_eq!(series_before, before_coalescing);

        series.set_tick_size(coarse_step);
        let series_after = series.stacked_imbalance_zones(0, &config);
        assert_eq!(series_before, series_after);
    }

    #[test]
    fn volume_exactly_at_the_ratio_is_not_an_imbalance() {
        for percent in 1..=1_000usize {
            let config = crate::chart::kline::FootprintImbalanceConfig::default()
                .with_threshold_percent(percent)
                .stacked_imbalance_config();
            for unit in [1, 1_000_000, 123_456_789] {
                let opposite = Qty::from_units(100 * unit);
                let at = (100 + percent as i64) * unit;
                assert!(!qualifies_diagonal(Qty::from_units(at), opposite, &config));
                assert!(qualifies_diagonal(
                    Qty::from_units(at + 1),
                    opposite,
                    &config
                ));
            }
        }
    }
}
