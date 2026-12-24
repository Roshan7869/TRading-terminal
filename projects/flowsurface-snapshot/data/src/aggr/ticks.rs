use crate::aggr::bars::{BarRule, BarSize};
use crate::chart::kline::footprint::{ClusterKind, KlineTrades};
use crate::chart::kline::poc::NPoc;
use exchange::unit::Qty;
use exchange::unit::price::{Price, PriceStep};
use exchange::{Kline, Trade, Volume};

#[derive(Debug, Clone)]
pub struct TickAccumulation {
    pub tick_count: usize,
    /// Arrival ordinal of the bar's first trade within the series.
    pub first_trade: usize,
    pub kline: Kline,
    pub footprint: KlineTrades,
}

impl TickAccumulation {
    pub fn new(trade: &Trade, step: PriceStep) -> Self {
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

        Self {
            tick_count: 1,
            first_trade: 0,
            kline,
            footprint,
        }
    }

    pub fn update_with_trade(&mut self, trade: &Trade, step: PriceStep) {
        self.tick_count += 1;
        self.kline.high = self.kline.high.max(trade.price);
        self.kline.low = self.kline.low.min(trade.price);
        self.kline.close = trade.price;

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
            BarRule::Sized(BarSize::Volume(size)) => {
                self.footprint.bar_delta_summary().total_qty.units >= size.units()
            }
            BarRule::Sized(BarSize::Delta(size)) => {
                let delta = self.footprint.bar_delta_summary().delta.units;
                delta.unsigned_abs() >= size.units().unsigned_abs()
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

fn range_units(ticks: u32, min_tick: PriceStep) -> i64 {
    i64::from(ticks).saturating_mul(min_tick.units)
}

#[derive(Debug, Clone)]
pub struct TickAggr {
    pub datapoints: Vec<TickAccumulation>,
    pub rule: BarRule,
    pub tick_size: PriceStep,
    /// Instrument price tick; `tick_size` is the footprint row step.
    min_tick: PriceStep,
}

impl TickAggr {
    pub fn new(
        rule: impl Into<BarRule>,
        tick_size: PriceStep,
        min_tick: PriceStep,
        raw_trades: &[Trade],
    ) -> Self {
        let mut tick_aggr = Self {
            datapoints: Vec::new(),
            rule: rule.into(),
            tick_size,
            min_tick,
        };

        if !raw_trades.is_empty() {
            tick_aggr.insert_trades(raw_trades);
        }

        tick_aggr
    }

    pub fn change_tick_size(&mut self, tick_size: PriceStep) {
        self.tick_size = tick_size;
        for point in &mut self.datapoints {
            point.footprint.regroup(tick_size);
        }
    }

    pub fn is_bar_full(&self, index: usize) -> bool {
        self.datapoints
            .get(index)
            .is_some_and(|bar| bar.is_full(self.rule, self.min_tick))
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
        let first_updated = match self.datapoints.len().checked_sub(1) {
            Some(last) if !self.is_bar_full(last) => last,
            _ => self.datapoints.len(),
        };

        for trade in buffer {
            let (rule, min_tick) = (self.rule, self.min_tick);
            if let Some(last) = self
                .datapoints
                .last_mut()
                .filter(|last| last.accepts(trade, rule, min_tick))
            {
                last.update_with_trade(trade, self.tick_size);
            } else {
                let mut bar = TickAccumulation::new(trade, self.tick_size);
                bar.first_trade = self.first_trade(self.datapoints.len());
                self.datapoints.push(bar);
            }
        }
        for point in &mut self.datapoints[first_updated..] {
            point.calculate_poc();
        }
        Some(first_updated)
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
