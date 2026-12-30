use crate::aggr::bars::{BarRule, BarSize};
use crate::chart::kline::footprint::{ClusterKind, KlineTrades};
use crate::chart::kline::poc::NPoc;
use exchange::unit::Qty;
use exchange::unit::price::{Price, PriceStep};
use exchange::{Kline, SizeUnit, Trade, UnixMs, Volume};

#[derive(Debug, Clone)]
pub struct TickAccumulation {
    pub tick_count: usize,
    /// Arrival ordinal of the bar's first trade within the series.
    pub first_trade: usize,
    /// Traded and net classified quantity in base asset, whatever unit trades
    /// arrive in. Volume and delta bars close on these.
    pub base_volume: Qty,
    pub base_delta: Qty,
    /// Time of the newest trade, whose price is the close.
    last_time: UnixMs,
    pub kline: Kline,
    pub footprint: KlineTrades,
}

impl TickAccumulation {
    pub fn new(trade: &Trade, step: PriceStep, unit: SizeUnit) -> Self {
        let mut footprint = KlineTrades::new();
        footprint.add_trade_to_nearest_bin(trade, step);

        let kline = Kline {
            time: trade.time,
            open: trade.price,
            high: trade.price,
            low: trade.price,
            close: trade.price,
            volume: Volume::empty_classified().add_classified_trade(trade.side, trade.qty),
        };

        let mut bar = Self {
            tick_count: 1,
            first_trade: 0,
            base_volume: Qty::ZERO,
            base_delta: Qty::ZERO,
            last_time: trade.time,
            kline,
            footprint,
        };
        bar.count_base(trade, unit);
        bar
    }

    fn count_base(&mut self, trade: &Trade, unit: SizeUnit) {
        let Some(qty) = base_qty(trade, unit) else {
            return;
        };
        self.base_volume.units = self.base_volume.units.saturating_add(qty);
        if !trade.side.is_unknown() {
            let signed = if trade.side.is_sell() { -qty } else { qty };
            self.base_delta.units = self.base_delta.units.saturating_add(signed);
        }
    }

    pub fn update_with_trade(&mut self, trade: &Trade, step: PriceStep, unit: SizeUnit) {
        self.count_base(trade, unit);
        self.tick_count += 1;
        self.kline.high = self.kline.high.max(trade.price);
        self.kline.low = self.kline.low.min(trade.price);
        // A late trade counts in the bar but is not its last price.
        if trade.time >= self.last_time {
            self.kline.close = trade.price;
            self.last_time = trade.time;
        }

        self.kline.volume = self
            .kline
            .volume
            .add_classified_trade(trade.side, trade.qty);

        self.add_trade(trade, step);
    }

    fn add_trade(&mut self, trade: &Trade, step: PriceStep) {
        self.footprint.add_trade_to_nearest_bin(trade, step);
    }

    pub fn max_cluster_qty(&self, cluster_kind: ClusterKind, highest: Price, lowest: Price) -> Qty {
        self.footprint
            .max_cluster_qty(cluster_kind, highest, lowest)
    }

    /// Whether the bar is complete. `min_tick` is the instrument's price tick,
    /// which only range bars read.
    pub fn is_full(&self, rule: BarRule, min_tick: PriceStep) -> bool {
        match rule {
            BarRule::Ticks(count) => self.tick_count >= count.0 as usize,
            BarRule::Sized(BarSize::Volume(size)) => self.base_volume.units >= size.units(),
            BarRule::Sized(BarSize::Delta(size)) => {
                self.base_delta.units.unsigned_abs() >= size.units().unsigned_abs()
            }
            BarRule::Sized(BarSize::Range(ticks)) => {
                self.kline.high.units.saturating_sub(self.kline.low.units)
                    >= range_units(ticks.get(), min_tick)
            }
        }
    }

    /// Whether `trade` belongs to this bar rather than the next one.
    fn accepts(&self, trade: &Trade, rule: BarRule, min_tick: PriceStep) -> bool {
        if self.is_full(rule, min_tick) {
            return false;
        }
        match rule {
            BarRule::Sized(BarSize::Range(ticks)) => {
                let high = self.kline.high.max(trade.price).units;
                let low = self.kline.low.min(trade.price).units;
                high.saturating_sub(low) <= range_units(ticks.get(), min_tick)
            }
            _ => true,
        }
    }

    pub fn poc_price(&self) -> Option<Price> {
        self.footprint.poc_price()
    }

    pub fn set_poc_status(&mut self, status: NPoc) {
        self.footprint.set_poc_status(status);
    }

    pub fn calculate_poc(&mut self) {
        self.footprint.calculate_poc();
    }
}

/// Base-asset units of a trade whose `qty` is in `unit`, rounded to the nearest
/// unit. `None` when it cannot be known.
fn base_qty(trade: &Trade, unit: SizeUnit) -> Option<i64> {
    let qty = trade.qty.units;
    if qty < 0 {
        return None;
    }
    match unit {
        SizeUnit::Base => Some(qty),
        SizeUnit::Quote => {
            let price = i128::from(trade.price.units);
            if price <= 0 {
                return None;
            }
            let one = i128::from(Price::from_f64(1.0).units);
            let base = (i128::from(qty) * one + price / 2) / price;
            Some(i64::try_from(base).unwrap_or(i64::MAX))
        }
    }
}

fn range_units(ticks: u32, min_tick: PriceStep) -> i64 {
    i64::from(ticks).saturating_mul(min_tick.units)
}

/// Default upper bound on retained bars in [`TickAggr::datapoints`].
pub const MAX_BAR_HISTORY: usize = 50_000;

#[derive(Debug, Clone)]
pub struct TickAggr {
    pub datapoints: Vec<TickAccumulation>,
    pub rule: BarRule,
    pub tick_size: PriceStep,
    /// Instrument price tick; `tick_size` is the footprint row step.
    min_tick: PriceStep,
    /// Unit of `Trade::qty`.
    unit: SizeUnit,
    max_history: usize,
}

impl TickAggr {
    pub fn new(
        rule: impl Into<BarRule>,
        tick_size: PriceStep,
        min_tick: PriceStep,
        unit: SizeUnit,
        raw_trades: &[Trade],
    ) -> Self {
        let mut tick_aggr = Self {
            datapoints: Vec::new(),
            rule: rule.into(),
            tick_size,
            min_tick,
            unit,
            max_history: MAX_BAR_HISTORY,
        };

        if !raw_trades.is_empty() {
            tick_aggr.insert_trades(raw_trades);
        }

        tick_aggr
    }

    pub fn max_history(&self) -> usize {
        self.max_history
    }

    /// Sets the retained bar limit (minimum 1) and trims older bars immediately.
    pub fn with_max_history(mut self, max_history: usize) -> Self {
        self.max_history = max_history.max(1);
        self.enforce_history_cap();
        self
    }

    fn enforce_history_cap(&mut self) -> usize {
        let overflow = self.datapoints.len().saturating_sub(self.max_history);
        if overflow > 0 {
            self.datapoints.drain(0..overflow);
        }
        overflow
    }

    pub fn change_tick_size(&mut self, tick_size: PriceStep) {
        self.tick_size = tick_size;
        for point in &mut self.datapoints {
            point.footprint.regroup(tick_size);
        }
    }

    /// Whether bar `index` is closed: a later bar exists, or it met its rule. A
    /// range bar left behind by a gap is closed short of its size.
    pub fn is_bar_full(&self, index: usize) -> bool {
        self.datapoints.get(index).is_some_and(|bar| {
            index + 1 < self.datapoints.len() || bar.is_full(self.rule, self.min_tick)
        })
    }

    /// Arrival ordinal of the first trade in bar `index`; the trade count of
    /// the series once `index` is past the last bar.
    pub fn first_trade(&self, index: usize) -> usize {
        self.datapoints.get(index).map_or_else(
            || {
                self.datapoints
                    .last()
                    .map_or(0, |bar| bar.first_trade + bar.tick_count)
            },
            |bar| bar.first_trade,
        )
    }

    /// Bar holding the trade with this arrival ordinal.
    pub fn bar_of_trade(&self, ordinal: usize) -> usize {
        self.datapoints
            .partition_point(|bar| bar.first_trade <= ordinal)
            .saturating_sub(1)
    }

    pub fn insert_trades(&mut self, buffer: &[Trade]) -> Option<usize> {
        if buffer.is_empty() {
            return None;
        }
        let mut first_updated: Option<usize> = None;
        let mut tail_updated: Option<usize> = None;
        let mut historical_updated = Vec::new();

        for trade in buffer {
            if let Some(last_bar_time) = self.datapoints.last().map(|bar| bar.kline.time)
                && trade.time < last_bar_time
            {
                let bucket_pos = self
                    .datapoints
                    .partition_point(|bar| bar.kline.time <= trade.time);
                if let Some(target_idx) = bucket_pos.checked_sub(1) {
                    self.datapoints[target_idx].update_with_trade(trade, self.tick_size, self.unit);
                    // Keep arrival ordinals contiguous across subsequent bars.
                    for bar in &mut self.datapoints[target_idx + 1..] {
                        bar.first_trade = bar.first_trade.saturating_add(1);
                    }
                    if !historical_updated.contains(&target_idx) {
                        historical_updated.push(target_idx);
                    }
                    first_updated =
                        Some(first_updated.map_or(target_idx, |prev| prev.min(target_idx)));
                } else {
                    log::debug!(
                        "Skipping late trade at {:?} predating earliest tick bar {:?}",
                        trade.time,
                        last_bar_time
                    );
                }
                continue;
            }

            let (rule, min_tick) = (self.rule, self.min_tick);
            let idx = if let Some(last) = self
                .datapoints
                .last_mut()
                .filter(|last| last.accepts(trade, rule, min_tick))
            {
                last.update_with_trade(trade, self.tick_size, self.unit);
                self.datapoints.len() - 1
            } else {
                let mut bar = TickAccumulation::new(trade, self.tick_size, self.unit);
                bar.first_trade = self.first_trade(self.datapoints.len());
                self.datapoints.push(bar);
                self.datapoints.len() - 1
            };
            tail_updated = Some(tail_updated.map_or(idx, |prev| prev.min(idx)));
            first_updated = Some(first_updated.map_or(idx, |prev| prev.min(idx)));
        }

        for idx in historical_updated {
            if tail_updated.is_none_or(|tail| idx < tail)
                && let Some(point) = self.datapoints.get_mut(idx)
            {
                point.calculate_poc();
            }
        }
        if let Some(tail_start) = tail_updated {
            for point in &mut self.datapoints[tail_start..] {
                point.calculate_poc();
            }
        }
        let evicted = self.enforce_history_cap();
        first_updated.map(|idx| idx.saturating_sub(evicted))
    }

    pub fn max_qty_idx_range(
        &self,
        cluster_kind: ClusterKind,
        earliest: usize,
        latest: usize,
        highest: Price,
        lowest: Price,
    ) -> Qty {
        let mut max_cluster_qty: Qty = Qty::default();

        self.datapoints
            .iter()
            .rev()
            .enumerate()
            .filter(|(index, _)| *index <= latest && *index >= earliest)
            .for_each(|(_, dp)| {
                max_cluster_qty =
                    max_cluster_qty.max(dp.max_cluster_qty(cluster_kind, highest, lowest));
            });

        max_cluster_qty
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod late_print_tests {
    use super::*;
    use crate::aggr::TickCount;
    use crate::aggr::bars::BarQty;
    use exchange::AggressorSide::{NativeBuy, NativeSell};

    fn tick_trade(time: u64, price: i64, qty: u32, side: exchange::AggressorSide) -> Trade {
        let mut trade = Trade::native(
            UnixMs::new(time),
            matches!(side, NativeSell),
            Price { units: price * 100 },
            Qty::from_units(BarQty::whole(qty).units()),
        );
        trade.side = side;
        trade
    }

    #[test]
    fn late_prints_route_to_historical_bucket_or_skip_without_inflating_last_bar() {
        let step = PriceStep { units: 100 };
        let mut bars = TickAggr::new(TickCount(2), step, step, SizeUnit::Base, &[]);
        bars.insert_trades(&[
            tick_trade(10, 100, 1, NativeBuy),
            tick_trade(20, 101, 2, NativeBuy),
            tick_trade(30, 102, 3, NativeSell),
        ]);
        assert_eq!(bars.datapoints.len(), 2);
        assert_eq!(bars.datapoints[0].tick_count, 2);
        assert_eq!(bars.datapoints[1].tick_count, 1);
        assert_eq!(bars.datapoints[1].first_trade, 2);

        // Late print belonging to bar 0 (10 <= 25 < 30) routes to bar 0, not bar 1.
        let updated = bars.insert_trades(&[tick_trade(25, 99, 4, NativeSell)]);
        assert_eq!(updated, Some(0));
        assert_eq!(bars.datapoints.len(), 2);
        assert_eq!(bars.datapoints[0].tick_count, 3);
        assert_eq!(bars.datapoints[0].kline.low.units, 99 * 100);
        assert_eq!(
            bars.datapoints[0].base_volume.units,
            BarQty::whole(7).units()
        );
        assert_eq!(bars.datapoints[1].tick_count, 1);
        assert_eq!(
            bars.datapoints[1].base_volume.units,
            BarQty::whole(3).units()
        );
        assert_eq!(bars.datapoints[1].first_trade, 3);
        assert_eq!(bars.first_trade(2), 4);

        // Late print predating bar 0 is skipped without inflating either bar.
        let skipped = bars.insert_trades(&[tick_trade(5, 80, 9, NativeBuy)]);
        assert_eq!(skipped, None);
        assert_eq!(bars.datapoints.len(), 2);
        assert_eq!(bars.datapoints[0].tick_count, 3);
        assert_eq!(bars.datapoints[1].tick_count, 1);
        assert_eq!(bars.first_trade(2), 4);
    }

    #[test]
    fn retention_cap_evicts_oldest_tick_bars_and_preserves_newest() {
        let step = PriceStep { units: 100 };
        let default_bars = TickAggr::new(TickCount(2), step, step, SizeUnit::Base, &[]);
        assert_eq!(default_bars.max_history(), MAX_BAR_HISTORY);

        let mut bars = default_bars.with_max_history(3);
        let mut first_updated = None;
        for i in 0..10u64 {
            first_updated =
                bars.insert_trades(&[tick_trade((i + 1) * 10, 100 + i as i64, 1, NativeBuy)]);
        }

        assert_eq!(bars.datapoints.len(), 3);
        assert!(first_updated.is_some_and(|idx| idx < bars.datapoints.len()));
        assert_eq!(bars.datapoints[0].kline.time, UnixMs::new(50));
        assert_eq!(bars.datapoints[1].kline.time, UnixMs::new(70));
        assert_eq!(bars.datapoints[2].kline.time, UnixMs::new(90));
        assert_eq!(bars.datapoints[0].first_trade, 4);
        assert_eq!(bars.datapoints[1].first_trade, 6);
        assert_eq!(bars.datapoints[2].first_trade, 8);
        assert_eq!(bars.first_trade(3), 10);
        assert_eq!(bars.bar_of_trade(8), 2);

        // Late trade predating the retained window is skipped.
        assert_eq!(
            bars.insert_trades(&[tick_trade(20, 90, 5, NativeSell)]),
            None
        );
        assert_eq!(bars.datapoints.len(), 3);

        // Lowering the cap trims older bars immediately.
        let trimmed = bars.with_max_history(2);
        assert_eq!(trimmed.datapoints.len(), 2);
        assert_eq!(trimmed.datapoints[0].kline.time, UnixMs::new(70));
        assert_eq!(trimmed.datapoints[1].kline.time, UnixMs::new(90));
    }
}
