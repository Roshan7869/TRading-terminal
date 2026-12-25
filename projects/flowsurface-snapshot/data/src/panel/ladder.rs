use crate::chart::kline::footprint::{KlineTrades, saturating_qty_add};
use crate::panel::liquidity::{DEFAULT_FAR_BPS, DEFAULT_NEAR_BPS, PullWindow};
use crate::util::ok_or_default;
use exchange::{
    Trade, UnixMs,
    unit::price::{Price, PriceStep},
    unit::qty::Qty,
};

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    time::Duration,
};

const TRADE_RETENTION_MS: u64 = 8 * 60_000;
const CHASE_MIN_VISIBLE_OPACITY: f32 = 0.15;

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct Config {
    pub show_spread: bool,
    #[serde(deserialize_with = "ok_or_default", default)]
    pub show_chase_tracker: bool,
    #[serde(default = "default_true")]
    pub show_book_changes: bool,
    pub trade_retention: Duration,
    #[serde(deserialize_with = "ok_or_default", default)]
    pub min_trade_qty: Qty,
    /// Added and pulled quantity per price over `pull_window`.
    #[serde(default)]
    pub show_pull_stack: bool,
    #[serde(deserialize_with = "ok_or_default", default)]
    pub pull_window: PullWindow,
    /// Near and far depth, balance and concentration.
    #[serde(default)]
    pub show_liquidity_summary: bool,
    #[serde(default = "default_near_bps")]
    pub near_bps: u32,
    #[serde(default = "default_far_bps")]
    pub far_bps: u32,
    #[serde(default)]
    pub show_icebergs: bool,
}

const fn default_near_bps() -> u32 {
    DEFAULT_NEAR_BPS
}

const fn default_far_bps() -> u32 {
    DEFAULT_FAR_BPS
}

impl Default for Config {
    fn default() -> Self {
        Self {
            show_spread: false,
            show_chase_tracker: true,
            show_book_changes: true,
            trade_retention: Duration::from_millis(TRADE_RETENTION_MS),
            min_trade_qty: Qty::ZERO,
            show_pull_stack: false,
            pull_window: PullWindow::default(),
            show_liquidity_summary: false,
            near_bps: DEFAULT_NEAR_BPS,
            far_bps: DEFAULT_FAR_BPS,
            show_icebergs: false,
        }
    }
}

/// Derivation lifecycle state for inferred aggregated book-level changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BookChangeStatus {
    /// Waiting for an initial depth snapshot to establish a baseline book.
    #[default]
    AwaitingSnapshot,
    /// Deriving inferred net level deltas from contiguous synced depth updates.
    Active,
    /// Derivation suspended after depth sequence/coverage loss until snapshot resync.
    Suspended,
}

impl BookChangeStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    pub fn is_suspended(self) -> bool {
        matches!(self, Self::Suspended)
    }
}

impl std::fmt::Display for BookChangeStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AwaitingSnapshot => "Awaiting snapshot",
            Self::Active => "Active",
            Self::Suspended => "Suspended",
        })
    }
}

/// Net aggregated resting-quantity change inferred between consecutive synced
/// L2 depth updates at a grouped price level.
///
/// Aggregated depth carries no individual order IDs, so this represents only
/// net level quantity changes (`new_qty - prev_qty`) and makes no claim about
/// individual resting orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InferredBookChange {
    pub prev_qty: Qty,
    pub new_qty: Qty,
    pub delta_units: i64,
}

impl InferredBookChange {
    pub fn new(prev_qty: Qty, new_qty: Qty) -> Option<Self> {
        if prev_qty == new_qty {
            None
        } else {
            Some(Self {
                prev_qty,
                new_qty,
                delta_units: new_qty.units.saturating_sub(prev_qty.units),
            })
        }
    }

    pub fn abs_delta(self) -> Qty {
        Qty::from_units(self.delta_units.saturating_abs())
    }

    pub fn is_increase(self) -> bool {
        self.delta_units > 0
    }

    pub fn is_decrease(self) -> bool {
        self.delta_units < 0
    }
}

/// Derives per-level aggregated book changes from synced depth updates and
/// suspends derivation across sequence/coverage loss until snapshot resync.
#[derive(Debug, Clone, Default)]
pub struct InferredBookTracker {
    status: BookChangeStatus,
    prev_bids: BTreeMap<Price, Qty>,
    prev_asks: BTreeMap<Price, Qty>,
    bid_changes: BTreeMap<Price, InferredBookChange>,
    ask_changes: BTreeMap<Price, InferredBookChange>,
}

impl InferredBookTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn status(&self) -> BookChangeStatus {
        self.status
    }

    pub fn bid_changes(&self) -> &BTreeMap<Price, InferredBookChange> {
        &self.bid_changes
    }

    pub fn ask_changes(&self) -> &BTreeMap<Price, InferredBookChange> {
        &self.ask_changes
    }

    /// Resets the baseline from a fresh depth snapshot without emitting deltas
    /// against any prior (possibly pre-gap) book state.
    pub fn resync_from_snapshot(
        &mut self,
        grouped_bids: &BTreeMap<Price, Qty>,
        grouped_asks: &BTreeMap<Price, Qty>,
    ) {
        self.status = BookChangeStatus::Active;
        self.prev_bids = grouped_bids.clone();
        self.prev_asks = grouped_asks.clone();
        self.bid_changes.clear();
        self.ask_changes.clear();
    }

    /// Suspends book-change derivation and clears derived changes and baseline so
    /// no delta can continue across a sequence gap.
    pub fn suspend(&mut self) {
        self.status = BookChangeStatus::Suspended;
        self.prev_bids.clear();
        self.prev_asks.clear();
        self.bid_changes.clear();
        self.ask_changes.clear();
    }

    /// Clears state back to uninitialized awaiting-snapshot (e.g. instrument switch).
    pub fn reset_uninit(&mut self) {
        self.status = BookChangeStatus::AwaitingSnapshot;
        self.prev_bids.clear();
        self.prev_asks.clear();
        self.bid_changes.clear();
        self.ask_changes.clear();
    }

    /// Re-baselines after a display price-step regroup without emitting synthetic
    /// deltas when already synced and active.
    pub fn rebaseline(
        &mut self,
        grouped_bids: &BTreeMap<Price, Qty>,
        grouped_asks: &BTreeMap<Price, Qty>,
    ) {
        if self.status != BookChangeStatus::Active {
            return;
        }
        self.prev_bids = grouped_bids.clone();
        self.prev_asks = grouped_asks.clone();
        self.bid_changes.clear();
        self.ask_changes.clear();
    }

    /// [`Self::derive_update`] when only the levels at the given grouped
    /// prices can differ from the previous update.
    pub fn derive_changed(
        &mut self,
        grouped_bids: &BTreeMap<Price, Qty>,
        grouped_asks: &BTreeMap<Price, Qty>,
        changed_bids: &[Price],
        changed_asks: &[Price],
    ) -> bool {
        if self.status != BookChangeStatus::Active {
            return false;
        }

        self.bid_changes = diff_changed_levels(&mut self.prev_bids, grouped_bids, changed_bids);
        self.ask_changes = diff_changed_levels(&mut self.prev_asks, grouped_asks, changed_asks);
        true
    }

    /// Derives inferred net level changes for a contiguous synced depth update.
    /// Returns `false` without deriving changes if not `Active`.
    pub fn derive_update(
        &mut self,
        grouped_bids: &BTreeMap<Price, Qty>,
        grouped_asks: &BTreeMap<Price, Qty>,
    ) -> bool {
        if self.status != BookChangeStatus::Active {
            return false;
        }

        self.bid_changes = diff_side_levels(&self.prev_bids, grouped_bids);
        self.ask_changes = diff_side_levels(&self.prev_asks, grouped_asks);
        self.prev_bids = grouped_bids.clone();
        self.prev_asks = grouped_asks.clone();
        true
    }
}

/// [`diff_side_levels`] restricted to `changed`, updating `prev` in place.
fn diff_changed_levels(
    prev: &mut BTreeMap<Price, Qty>,
    curr: &BTreeMap<Price, Qty>,
    changed: &[Price],
) -> BTreeMap<Price, InferredBookChange> {
    let mut changes = BTreeMap::new();
    for &price in changed {
        let previous = match curr.get(&price) {
            Some(&qty) => prev.insert(price, qty),
            None => prev.remove(&price),
        };
        let new_qty = curr.get(&price).copied().unwrap_or(Qty::ZERO);
        if let Some(change) = InferredBookChange::new(previous.unwrap_or(Qty::ZERO), new_qty) {
            changes.insert(price, change);
        }
    }
    changes
}

fn diff_side_levels(
    prev: &BTreeMap<Price, Qty>,
    curr: &BTreeMap<Price, Qty>,
) -> BTreeMap<Price, InferredBookChange> {
    let mut changes = BTreeMap::new();

    for (price, &new_qty) in curr {
        let prev_qty = prev.get(price).copied().unwrap_or(Qty::ZERO);
        if let Some(change) = InferredBookChange::new(prev_qty, new_qty) {
            changes.insert(*price, change);
        }
    }

    for (price, &prev_qty) in prev {
        if !curr.contains_key(price)
            && let Some(change) = InferredBookChange::new(prev_qty, Qty::ZERO)
        {
            changes.insert(*price, change);
        }
    }

    changes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Up,
    Down,
}

#[derive(Copy, Clone)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    pub fn idx(self) -> usize {
        match self {
            Side::Bid => 0,
            Side::Ask => 1,
        }
    }

    pub fn is_bid(self) -> bool {
        matches!(self, Side::Bid)
    }
}

#[derive(Clone, Default)]
pub struct GroupedDepth {
    pub orders: BTreeMap<Price, Qty>,
    pub chase: ChaseTracker,
}

impl GroupedDepth {
    pub fn new() -> Self {
        Self {
            orders: BTreeMap::new(),
            chase: ChaseTracker::default(),
        }
    }

    pub fn regroup_from_raw(&mut self, levels: &BTreeMap<Price, Qty>, side: Side, step: PriceStep) {
        // Rounding keeps the price order, so a bucket's levels are adjacent and
        // the map can be built in one go instead of searched once per level.
        let mut grouped: Vec<(Price, Qty)> = Vec::with_capacity(levels.len());
        for (price, qty) in levels.iter() {
            if qty.units < 0 {
                continue;
            }
            let grouped_price = price.round_to_side_step(side.is_bid(), step);
            match grouped.last_mut() {
                Some((last, total)) if *last == grouped_price => {
                    *total = saturating_qty_add(*total, *qty);
                }
                _ => grouped.push((grouped_price, saturating_qty_add(Qty::ZERO, *qty))),
            }
        }
        self.orders = grouped.into_iter().collect();
    }

    /// Bring the groups touched by a delta up to date. Equivalent to
    /// [`Self::regroup_from_raw`] on `levels`, provided `self` was grouped
    /// from the book as it was before the raw prices in `changed` changed.
    /// Returns the touched group prices.
    pub fn regroup_changed(
        &mut self,
        levels: &BTreeMap<Price, Qty>,
        changed: impl IntoIterator<Item = Price>,
        side: Side,
        step: PriceStep,
    ) -> Vec<Price> {
        let mut groups: Vec<Price> = changed
            .into_iter()
            .map(|price| price.round_to_side_step(side.is_bid(), step))
            .collect();
        groups.sort_unstable();
        groups.dedup();

        // Bids round down and asks round up, so a group covers `step` raw
        // units starting (bids) or ending (asks) at its own price.
        let span = step.units.max(1) - 1;
        for &group in &groups {
            let (low, high) = if side.is_bid() {
                (group.units, group.units.saturating_add(span))
            } else {
                (group.units.saturating_sub(span), group.units)
            };
            let total = levels
                .range(Price::from_units(low)..=Price::from_units(high))
                .filter(|(_, qty)| qty.units >= 0)
                .fold(None, |total, (_, qty)| {
                    Some(saturating_qty_add(total.unwrap_or_default(), *qty))
                });
            match total {
                Some(total) => self.orders.insert(group, total),
                None => self.orders.remove(&group),
            };
        }
        groups
    }

    pub fn best_price(&self, side: Side) -> Option<Price> {
        match side {
            Side::Bid => self.orders.last_key_value().map(|(p, _)| *p),
            Side::Ask => self.orders.first_key_value().map(|(p, _)| *p),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TradeStore {
    pub raw: VecDeque<Trade>,
    pub grouped: KlineTrades,
    /// Arrival point of the latest feed gap still inside the retained window.
    gap_at: Option<UnixMs>,
}

impl Default for TradeStore {
    fn default() -> Self {
        Self {
            raw: VecDeque::new(),
            grouped: KlineTrades::new(),
            gap_at: None,
        }
    }
}

impl TradeStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    pub fn insert_trades(&mut self, buffer: &[Trade], step: PriceStep) {
        for trade in buffer {
            self.grouped.add_trade_to_side_bin(trade, step);
            self.raw.push_back(*trade);
        }
    }

    /// Records that trades are missing before `resumed_at`.
    pub fn mark_gap(&mut self, resumed_at: UnixMs) {
        self.gap_at = Some(resumed_at);
        self.grouped.mark_gapped();
    }

    pub fn has_gap(&self) -> bool {
        self.gap_at.is_some()
    }

    pub fn rebuild_grouped(&mut self, step: PriceStep) {
        self.grouped.clear();
        if self.has_gap() {
            self.grouped.mark_gapped();
        }
        for trade in &self.raw {
            self.grouped.add_trade_to_side_bin(trade, step);
        }
    }

    pub fn trade_qty_at(&self, price: Price) -> (Qty, Qty) {
        if let Some(g) = self.grouped.trades.get(&price) {
            (g.buy_qty, g.sell_qty)
        } else {
            (Qty::default(), Qty::default())
        }
    }

    pub fn clear(&mut self) {
        self.raw.clear();
        self.grouped.clear();
        self.gap_at = None;
    }

    pub fn price_side_breakdowns(&self) -> BTreeMap<Price, crate::snapshot::TradeSideBreakdown> {
        self.grouped.price_side_breakdowns()
    }

    pub fn price_range(&self) -> Option<(Price, Price)> {
        let mut min_p: Option<Price> = None;
        let mut max_p: Option<Price> = None;
        for &p in self.grouped.trades.keys() {
            min_p = Some(min_p.map_or(p, |cur| cur.min(p)));
            max_p = Some(max_p.map_or(p, |cur| cur.max(p)));
        }
        match (min_p, max_p) {
            (Some(a), Some(b)) => Some((a, b)),
            _ => None,
        }
    }

    /// Returns true if it removed trades and regrouped.
    pub fn maybe_cleanup(&mut self, now_ms: UnixMs, retention: Duration, step: PriceStep) -> bool {
        let Some(oldest) = self.raw.front() else {
            return false;
        };

        let retention_ms = retention.as_millis() as u64;
        if retention_ms == 0 {
            return false;
        }

        // ~1/10th of retention, min 5s
        let cleanup_step_ms = (retention_ms / 10).max(5_000);
        let threshold_ms = retention_ms + cleanup_step_ms;
        if now_ms.saturating_diff(oldest.time) < threshold_ms {
            return false;
        }

        let keep_from_ms = now_ms.saturating_sub(retention_ms);
        let mut removed = 0usize;
        while let Some(trade) = self.raw.front() {
            if trade.time < keep_from_ms {
                self.raw.pop_front();
                removed += 1;
            } else {
                break;
            }
        }

        if removed > 0 {
            if self.gap_at.is_some_and(|at| at < keep_from_ms) {
                self.gap_at = None;
            }
            self.rebuild_grouped(step);
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy, Default)]
enum ChaseProgress {
    #[default]
    Idle,
    Chasing {
        direction: Direction,
        start: Price,
        end: Price,
        /// Number of consecutive moves in the current direction
        consecutive: u32,
    },
    Fading {
        direction: Direction,
        start: Price,
        end: Price,
        /// Consecutive count at the moment fading started
        start_consecutive: u32,
        /// How many unchanged updates we have been fading
        fade_steps: u32,
    },
}

#[derive(Debug, Clone, Default)]
pub struct ChaseTracker {
    /// Last known best price (raw ungrouped)
    last_best: Option<Price>,
    state: ChaseProgress,
    last_update_ms: Option<UnixMs>,
}

impl ChaseTracker {
    pub fn update(
        &mut self,
        current_best: Option<Price>,
        is_bid: bool,
        now_ms: UnixMs,
        max_interval: Duration,
    ) {
        let max_ms = max_interval.as_millis() as u64;
        if let Some(prev) = self.last_update_ms
            && max_ms > 0
            && now_ms.saturating_diff(prev) > max_ms
        {
            self.reset();
        }

        self.last_update_ms = Some(now_ms);

        let Some(current) = current_best else {
            self.reset();
            return;
        };

        if let Some(last) = self.last_best {
            let direction = if is_bid {
                Direction::Up
            } else {
                Direction::Down
            };

            let is_continue = match direction {
                Direction::Up => current > last,
                Direction::Down => current < last,
            };
            let is_reverse = match direction {
                Direction::Up => current < last,
                Direction::Down => current > last,
            };
            let is_unchanged = current == last;

            self.state = match (&self.state, is_continue, is_reverse, is_unchanged) {
                // Continue in same direction while already chasing: extend chase
                (
                    ChaseProgress::Chasing {
                        direction: sdir,
                        start,
                        consecutive,
                        ..
                    },
                    true,
                    _,
                    _,
                ) if *sdir == direction => ChaseProgress::Chasing {
                    direction,
                    start: *start,
                    end: current,
                    consecutive: consecutive.saturating_add(1),
                },
                // Start or restart a chase (from idle or from fading)
                (ChaseProgress::Idle, true, _, _) | (ChaseProgress::Fading { .. }, true, _, _) => {
                    ChaseProgress::Chasing {
                        direction,
                        start: last,
                        end: current,
                        consecutive: 1,
                    }
                }
                // Reversal while chasing -> start fading from the last chase extreme (freeze end)
                (
                    ChaseProgress::Chasing {
                        direction: sdir,
                        start,
                        end,
                        consecutive,
                    },
                    _,
                    true,
                    _,
                ) if *consecutive > 0 => ChaseProgress::Fading {
                    direction: *sdir,
                    start: *start,
                    end: *end, // keep the extreme reached during the chase
                    start_consecutive: *consecutive,
                    fade_steps: 0,
                },
                // Unchanged while chasing -> start fading from the last chase extreme (freeze end)
                (
                    ChaseProgress::Chasing {
                        direction: sdir,
                        start,
                        end,
                        consecutive,
                    },
                    _,
                    _,
                    true,
                ) if *consecutive > 0 => ChaseProgress::Fading {
                    direction: *sdir,
                    start: *start,
                    end: *end, // keep the extreme reached during the chase
                    start_consecutive: *consecutive,
                    fade_steps: 0,
                },
                // Unchanged while fading -> keep fading (decay)
                (
                    ChaseProgress::Fading {
                        direction: sdir,
                        start,
                        end,
                        start_consecutive,
                        fade_steps,
                    },
                    _,
                    _,
                    true,
                ) => ChaseProgress::Fading {
                    direction: *sdir,
                    start: *start,
                    end: *end,
                    start_consecutive: *start_consecutive,
                    fade_steps: fade_steps.saturating_add(1),
                },
                // Reversal while fading -> keep fading and decay
                (
                    ChaseProgress::Fading {
                        direction: sdir,
                        start,
                        end,
                        start_consecutive,
                        fade_steps,
                    },
                    _,
                    true,
                    _,
                ) => ChaseProgress::Fading {
                    direction: *sdir,
                    start: *start,
                    end: *end, // freeze
                    start_consecutive: *start_consecutive,
                    fade_steps: fade_steps.saturating_add(1),
                },
                // Unchanged when idle -> no change
                (ChaseProgress::Idle, _, _, true) => ChaseProgress::Idle,
                _ => self.state,
            };

            if let ChaseProgress::Fading {
                start_consecutive,
                fade_steps,
                ..
            } = self.state
            {
                let base = Self::consecutive_to_alpha(start_consecutive);
                let alpha = base / (1.0 + fade_steps as f32);
                if alpha < CHASE_MIN_VISIBLE_OPACITY {
                    self.state = ChaseProgress::Idle;
                }
            }
        }

        self.last_best = Some(current);
    }

    pub fn reset(&mut self) {
        self.last_best = None;
        self.state = ChaseProgress::Idle;
        self.last_update_ms = None;
    }

    /// Maps consecutive steps n to [0,1): 1 - 1/(1+n)
    fn consecutive_to_alpha(n: u32) -> f32 {
        let nf = n as f32;
        1.0 - 1.0 / (1.0 + nf)
    }

    pub fn segment(&self) -> Option<(Price, Price, f32)> {
        match self.state {
            ChaseProgress::Chasing {
                start,
                end,
                consecutive,
                ..
            } => Some((start, end, Self::consecutive_to_alpha(consecutive))),
            ChaseProgress::Fading {
                start,
                end,
                start_consecutive,
                fade_steps,
                ..
            } => {
                let alpha = {
                    let base = Self::consecutive_to_alpha(start_consecutive);
                    base / (1.0 + fade_steps as f32)
                };
                Some((start, end, alpha))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::unit::MinTicksize;

    #[test]
    fn grouped_depth_regroup_from_raw_saturates_huge_qty_and_preserves_in_range() {
        let step = PriceStep::from(MinTicksize::new(0));
        let huge = Qty::from_units(i64::MAX - 7);
        let max_qty = Qty::from_units(i64::MAX);

        let mut raw = BTreeMap::new();
        raw.insert(Price::from_f32(100.1), huge);
        raw.insert(Price::from_f32(100.2), huge);
        raw.insert(Price::from_f32(99.1), Qty::from_f64(1.25));
        raw.insert(Price::from_f32(99.2), Qty::from_f64(2.75));

        let mut grouped = GroupedDepth::new();
        grouped.regroup_from_raw(&raw, Side::Bid, step);

        assert_eq!(grouped.orders.get(&Price::from_f32(100.0)), Some(&max_qty));
        assert_eq!(
            grouped.orders.get(&Price::from_f32(99.0)),
            Some(&Qty::from_f64(4.0))
        );
    }

    #[test]
    fn grouped_depth_regroup_from_raw_rejects_negative_qty() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut raw = BTreeMap::new();
        raw.insert(Price::from_f32(100.1), Qty::from_f64(-10.0));
        raw.insert(Price::from_f32(100.2), Qty::from_f64(3.5));
        raw.insert(Price::from_f32(100.3), Qty::from_f64(-1.5));
        raw.insert(Price::from_f32(99.1), Qty::from_f64(-2.0));

        let mut grouped = GroupedDepth::new();
        grouped.regroup_from_raw(&raw, Side::Bid, step);

        assert_eq!(
            grouped.orders.get(&Price::from_f32(100.0)),
            Some(&Qty::from_f64(3.5))
        );
        assert!(!grouped.orders.contains_key(&Price::from_f32(99.0)));
    }

    #[test]
    fn inferred_book_tracker_derives_changes_suspends_on_loss_and_resyncs_from_snapshot() {
        let mut tracker = InferredBookTracker::new();
        assert_eq!(tracker.status(), BookChangeStatus::AwaitingSnapshot);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        let mut bids = BTreeMap::from([
            (Price::from_f64(100.0), Qty::from_f64(5.0)),
            (Price::from_f64(99.0), Qty::from_f64(2.0)),
        ]);
        let mut asks = BTreeMap::from([(Price::from_f64(101.0), Qty::from_f64(4.0))]);

        // Incremental update before snapshot must not derive any changes.
        assert!(!tracker.derive_update(&bids, &asks));
        assert_eq!(tracker.status(), BookChangeStatus::AwaitingSnapshot);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        // Snapshot establishes baseline without emitting cross-gap/initial diffs.
        tracker.resync_from_snapshot(&bids, &asks);
        assert_eq!(tracker.status(), BookChangeStatus::Active);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        // Contiguous depth update produces exact aggregated level changes:
        // bid 100.0: 5 -> 8 (+3), bid 99.0: 2 -> 0 (-2), bid 98.0: 0 -> 1.5 (+1.5)
        // ask 101.0: 4 -> 2.5 (-1.5), ask 102.0: 0 -> 3 (+3)
        bids.insert(Price::from_f64(100.0), Qty::from_f64(8.0));
        bids.remove(&Price::from_f64(99.0));
        bids.insert(Price::from_f64(98.0), Qty::from_f64(1.5));
        asks.insert(Price::from_f64(101.0), Qty::from_f64(2.5));
        asks.insert(Price::from_f64(102.0), Qty::from_f64(3.0));

        assert!(tracker.derive_update(&bids, &asks));
        assert_eq!(tracker.status(), BookChangeStatus::Active);
        assert_eq!(
            tracker.bid_changes().get(&Price::from_f64(100.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(5.0),
                new_qty: Qty::from_f64(8.0),
                delta_units: Qty::from_f64(3.0).units,
            })
        );
        assert_eq!(
            tracker.bid_changes().get(&Price::from_f64(99.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(2.0),
                new_qty: Qty::ZERO,
                delta_units: -Qty::from_f64(2.0).units,
            })
        );
        assert_eq!(
            tracker.bid_changes().get(&Price::from_f64(98.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::ZERO,
                new_qty: Qty::from_f64(1.5),
                delta_units: Qty::from_f64(1.5).units,
            })
        );
        assert_eq!(
            tracker.ask_changes().get(&Price::from_f64(101.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(4.0),
                new_qty: Qty::from_f64(2.5),
                delta_units: -Qty::from_f64(1.5).units,
            })
        );
        assert_eq!(
            tracker.ask_changes().get(&Price::from_f64(102.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::ZERO,
                new_qty: Qty::from_f64(3.0),
                delta_units: Qty::from_f64(3.0).units,
            })
        );

        // Sequence loss suspends derivation and clears stale derived changes + baseline.
        tracker.suspend();
        assert_eq!(tracker.status(), BookChangeStatus::Suspended);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        // Derived changes must NOT continue across the gap while suspended.
        bids.insert(Price::from_f64(100.0), Qty::from_f64(12.0));
        assert!(!tracker.derive_update(&bids, &asks));
        assert_eq!(tracker.status(), BookChangeStatus::Suspended);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        // Fresh snapshot resyncs cleanly without diffing against the pre-gap book.
        let snap_bids = BTreeMap::from([(Price::from_f64(100.0), Qty::from_f64(20.0))]);
        let snap_asks = BTreeMap::from([(Price::from_f64(101.0), Qty::from_f64(10.0))]);
        tracker.resync_from_snapshot(&snap_bids, &snap_asks);
        assert_eq!(tracker.status(), BookChangeStatus::Active);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        // Subsequent contiguous update derives relative to the fresh snapshot.
        let next_bids = BTreeMap::from([(Price::from_f64(100.0), Qty::from_f64(18.0))]);
        assert!(tracker.derive_update(&next_bids, &snap_asks));
        assert_eq!(
            tracker.bid_changes().get(&Price::from_f64(100.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(20.0),
                new_qty: Qty::from_f64(18.0),
                delta_units: -Qty::from_f64(2.0).units,
            })
        );
        assert!(tracker.ask_changes().is_empty());
    }

    #[test]
    fn inferred_book_tracker_rebaseline_avoids_spurious_deltas_and_respects_suspension() {
        let mut tracker = InferredBookTracker::new();
        let bids_a = BTreeMap::from([(Price::from_f64(100.0), Qty::from_f64(4.0))]);
        let asks_a = BTreeMap::from([(Price::from_f64(101.0), Qty::from_f64(5.0))]);
        tracker.resync_from_snapshot(&bids_a, &asks_a);

        let regrouped_bids = BTreeMap::from([(Price::from_f64(100.0), Qty::from_f64(9.0))]);
        tracker.rebaseline(&regrouped_bids, &asks_a);
        assert_eq!(tracker.status(), BookChangeStatus::Active);
        assert!(tracker.bid_changes().is_empty() && tracker.ask_changes().is_empty());

        tracker.suspend();
        tracker.rebaseline(&bids_a, &asks_a);
        assert_eq!(tracker.status(), BookChangeStatus::Suspended);
        assert!(!tracker.derive_update(&regrouped_bids, &asks_a));
    }

    #[test]
    fn ladder_config_min_trade_qty_defaults_to_zero_and_roundtrips() {
        let cfg = Config::default();
        assert_eq!(cfg.min_trade_qty, Qty::ZERO);

        let legacy_json = r#"{"show_spread":true,"show_chase_tracker":false,"show_book_changes":false,"trade_retention":{"secs":300,"nanos":0}}"#;
        let legacy: Config = serde_json::from_str(legacy_json).expect("legacy config");
        assert_eq!(legacy.min_trade_qty, Qty::ZERO);
        assert!(!legacy.show_pull_stack && !legacy.show_liquidity_summary);
        assert!(!legacy.show_icebergs);
        assert_eq!((legacy.near_bps, legacy.far_bps), (5, 25));
        assert_eq!(legacy.pull_window, PullWindow::Secs15);

        let updated = Config {
            min_trade_qty: Qty::from_f64(12.5),
            ..cfg
        };
        let encoded = serde_json::to_string(&updated).expect("serialize config");
        let decoded: Config = serde_json::from_str(&encoded).expect("deserialize config");
        assert_eq!(decoded, updated);
    }
}

#[cfg(test)]
mod trade_gap_tests {
    use super::*;

    #[test]
    fn gap_marks_retained_delta_until_it_leaves_the_window() {
        let step = PriceStep {
            units: Price::from_f64(1.0).units,
        };
        let trade = |time: u64| {
            Trade::native(
                UnixMs::new(time),
                false,
                Price::from_f64(100.0),
                Qty::from_f64(1.0),
            )
        };
        let retention = Duration::from_secs(60);
        let mut store = TradeStore::new();
        store.insert_trades(&[trade(1_000)], step);
        store.mark_gap(UnixMs::new(50_000));
        store.insert_trades(&[trade(50_000), trade(100_000)], step);
        assert!(store.grouped.bar_delta_summary().incomplete);

        // Regrouping after old prints expire keeps the flag while the
        // resumption point is still retained.
        assert!(store.maybe_cleanup(UnixMs::new(80_000), retention, step));
        assert!(store.grouped.bar_delta_summary().incomplete);

        assert!(store.maybe_cleanup(UnixMs::new(150_000), retention, step));
        assert!(!store.has_gap());
        assert!(!store.grouped.bar_delta_summary().incomplete);
    }
}
