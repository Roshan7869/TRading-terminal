use std::collections::BTreeMap;

use rustc_hash::FxHashSet;

use crate::chart::Basis;
use crate::chart::heatmap::HeatmapDataPoint;
use crate::chart::kline::bar::KlineDataPoint;
use crate::chart::kline::footprint::{ClusterKind, KlineTrades};

use exchange::unit::{Price, PriceStep, Qty};
use exchange::{Kline, Timeframe, Trade, UnixMs};

pub trait DataPoint {
    fn add_trade(&mut self, trade: &Trade, step: PriceStep);

    fn clear_trades(&mut self);
}

/// Default upper bound on retained buckets in [`TimeSeries::datapoints`].
pub const MAX_BAR_HISTORY: usize = 50_000;

#[derive(Clone)]
pub struct TimeSeries<D: DataPoint> {
    pub datapoints: BTreeMap<UnixMs, D>,
    pub interval: Timeframe,
    pub tick_size: PriceStep,
    max_history: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrderedChange {
    Tail { from: UnixMs },
    Rebuild,
}

#[derive(Debug, Clone)]
pub(crate) struct KlineInsertReport {
    pub inserted_timestamps: Vec<UnixMs>,
    pub ordered_change: OrderedChange,
}

pub(crate) struct TradeInsertReport {
    pub earliest_updated: UnixMs,
    pub previous_poc_prices: BTreeMap<UnixMs, Option<Price>>,
}

impl<D: DataPoint> TimeSeries<D> {
    pub fn max_history(&self) -> usize {
        self.max_history
    }

    pub(crate) fn first_time(&self) -> Option<UnixMs> {
        self.datapoints.first_key_value().map(|(time, _)| *time)
    }

    /// Sets the retained bucket limit (minimum 1) and trims older buckets immediately.
    pub fn with_max_history(mut self, max_history: usize) -> Self {
        self.max_history = max_history.max(1);
        self.enforce_history_cap();
        self
    }

    fn enforce_history_cap(&mut self) -> usize {
        let mut evicted = 0;
        while self.datapoints.len() > self.max_history {
            if self.datapoints.pop_first().is_some() {
                evicted += 1;
            } else {
                break;
            }
        }
        evicted
    }

    pub fn timerange(&self) -> (UnixMs, UnixMs) {
        let earliest = self
            .datapoints
            .keys()
            .next()
            .copied()
            .unwrap_or(UnixMs::ZERO);
        let latest = self
            .datapoints
            .keys()
            .last()
            .copied()
            .unwrap_or(UnixMs::ZERO);

        (earliest, latest)
    }

    /// Ensures a datapoint bucket exists at `rounded_t` and ingests all trades into it.
    pub fn ingest_trades_bucket(&mut self, rounded_t: UnixMs, trades: &[Trade], step: PriceStep)
    where
        D: Default,
    {
        if !self.datapoints.contains_key(&rounded_t)
            && self.datapoints.len() >= self.max_history
            && self
                .datapoints
                .first_key_value()
                .is_some_and(|(earliest, _)| rounded_t < *earliest)
        {
            return;
        }

        let bucket = self.datapoints.entry(rounded_t).or_default();

        for trade in trades {
            bucket.add_trade(trade, step);
        }
        self.enforce_history_cap();
    }

    pub fn clear_trades(&mut self) {
        for data_point in self.datapoints.values_mut() {
            data_point.clear_trades();
        }
    }

    fn align_down_to_phase(time: UnixMs, phase: UnixMs, interval: u64) -> UnixMs {
        if time >= phase {
            let t = time.as_u64();
            let p = phase.as_u64();
            UnixMs::new(t.saturating_sub((t - p) % interval))
        } else {
            phase
        }
    }
}

impl TimeSeries<KlineDataPoint> {
    pub fn new(interval: Timeframe, tick_size: PriceStep, klines: &[Kline]) -> Self {
        let mut timeseries = Self {
            datapoints: BTreeMap::new(),
            interval,
            tick_size,
            max_history: MAX_BAR_HISTORY,
        };

        timeseries.insert_klines(klines);
        timeseries
    }

    pub fn insert_klines(&mut self, klines: &[Kline]) {
        let _ = self.insert_klines_report(klines);
    }

    pub(crate) fn insert_klines_report(&mut self, klines: &[Kline]) -> Option<KlineInsertReport> {
        if klines.is_empty() {
            return None;
        }

        let previous_latest = self.datapoints.keys().next_back().copied();
        let mut inserted_timestamps = Vec::new();
        let mut changed_existing = false;

        for kline in klines {
            let entry = self.datapoints.entry(kline.time);
            match entry {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(KlineDataPoint {
                        kline: *kline,
                        footprint: KlineTrades::new(),
                    });
                    inserted_timestamps.push(kline.time);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().kline = *kline;
                    changed_existing = true;
                }
            }
        }

        let evicted = self.enforce_history_cap();
        if evicted > 0 {
            inserted_timestamps.retain(|timestamp| self.datapoints.contains_key(timestamp));
        }
        inserted_timestamps.sort_unstable();

        let ordered_change = if evicted == 0
            && !changed_existing
            && inserted_timestamps
                .iter()
                .all(|timestamp| previous_latest.is_none_or(|latest| *timestamp > latest))
        {
            OrderedChange::Tail {
                from: inserted_timestamps
                    .iter()
                    .copied()
                    .min()
                    .unwrap_or_else(|| previous_latest.unwrap_or(UnixMs::ZERO)),
            }
        } else {
            OrderedChange::Rebuild
        };

        Some(KlineInsertReport {
            inserted_timestamps,
            ordered_change,
        })
    }

    pub(crate) fn missing_kline_range(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        if self.datapoints.is_empty() {
            return None;
        }

        let interval = self.interval.to_milliseconds();
        if interval == 0 {
            return None;
        }

        let (series_earliest, series_latest) = self.timerange();
        let phase = UnixMs::new(series_earliest.as_u64() % interval);
        let check_earliest =
            Self::align_down_to_phase(earliest.max(series_earliest), phase, interval)
                .max(series_earliest);
        let check_latest = Self::align_down_to_phase(latest.min(series_latest), phase, interval)
            .min(series_latest);

        if check_earliest >= check_latest {
            return None;
        }

        let mut first_missing = None;
        let mut last_missing = None;
        let mut time = check_earliest;
        const MAX_INTEGRITY_SCAN: u64 = 1_000_000;

        for _ in 0..MAX_INTEGRITY_SCAN {
            if time >= check_latest {
                break;
            }
            if !self.datapoints.contains_key(&time) {
                first_missing.get_or_insert(time);
                last_missing = Some(time);
            }
            time = time.saturating_add(interval);
        }

        first_missing.zip(last_missing)
    }

    pub(crate) fn insert_trades_existing_buckets_report(
        &mut self,
        buffer: &[Trade],
    ) -> Option<TradeInsertReport> {
        if buffer.is_empty() {
            return None;
        }
        let mut updated_times = FxHashSet::default();

        for run in buffer.chunk_by(|left, right| {
            left.time.floor_to(self.interval) == right.time.floor_to(self.interval)
        }) {
            let rounded_time = run[0].time.floor_to(self.interval);
            if let Some(entry) = self.datapoints.get_mut(&rounded_time) {
                updated_times.insert(rounded_time);
                for trade in run {
                    entry.add_trade(trade, self.tick_size);
                }
            }
        }

        let earliest_updated = updated_times.iter().copied().min()?;
        let mut previous_poc_prices = BTreeMap::new();
        for time in updated_times {
            if let Some(data_point) = self.datapoints.get_mut(&time) {
                let previous = data_point.footprint.poc;
                data_point.calculate_poc();
                let previous_price = previous.map(|poc| poc.price);
                if previous_price == data_point.poc_price() {
                    if let Some(previous) = previous {
                        data_point.set_poc_status(previous.status);
                    }
                } else {
                    previous_poc_prices.insert(time, previous_price);
                }
            }
        }
        Some(TradeInsertReport {
            earliest_updated,
            previous_poc_prices,
        })
    }

    pub fn backfill_new_buckets<'a>(
        &mut self,
        trades: impl IntoIterator<Item = &'a Trade>,
        newborn: &[UnixMs],
    ) {
        if newborn.is_empty() {
            return;
        }

        let newborn_times = newborn.iter().copied().collect::<FxHashSet<UnixMs>>();
        let mut updated_times = FxHashSet::default();

        for trade in trades {
            let rounded_time = trade.time.floor_to(self.interval);
            if newborn_times.contains(&rounded_time)
                && let Some(entry) = self.datapoints.get_mut(&rounded_time)
            {
                updated_times.insert(rounded_time);
                entry.add_trade(trade, self.tick_size);
            }
        }

        for time in updated_times {
            if let Some(data_point) = self.datapoints.get_mut(&time) {
                data_point.calculate_poc();
            }
        }
    }

    pub fn change_tick_size(&mut self, tick_size: PriceStep) {
        self.tick_size = tick_size;
        for point in self.datapoints.values_mut() {
            point.footprint.regroup(tick_size);
        }
    }

    pub fn suggest_trade_fetch_range(
        &self,
        visible_earliest: UnixMs,
        visible_latest: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        if self.datapoints.is_empty() {
            return None;
        }

        self.find_trade_gap()
            .and_then(|(last_t_before_gap, first_t_after_gap)| {
                if last_t_before_gap.is_none() && first_t_after_gap.is_none() {
                    return None;
                }
                let (data_earliest, data_latest) = self.timerange();

                let gap_start = last_t_before_gap.map_or(data_earliest, |t| t.saturating_add(1));

                let fetch_from = gap_start
                    .max(visible_earliest)
                    .floor_to(self.interval)
                    .max(gap_start);

                let fetch_to = match first_t_after_gap {
                    Some(t) => t.saturating_sub(1),
                    None => data_latest.min(visible_latest),
                };

                if fetch_from < fetch_to {
                    if gap_start < visible_earliest {
                        let interval_ms = self.interval.to_milliseconds();
                        if fetch_to.as_u64().saturating_sub(fetch_from.as_u64()) < interval_ms {
                            return None;
                        }
                    }
                    Some((fetch_from, fetch_to))
                } else {
                    None
                }
            })
    }

    fn find_trade_gap(&self) -> Option<(Option<UnixMs>, Option<UnixMs>)> {
        let empty_kline_time = self
            .datapoints
            .iter()
            .rev()
            .find(|(_, dp)| dp.footprint.trades.is_empty())
            .map(|(&time, _)| time);

        if let Some(target_time) = empty_kline_time {
            let last_t_before_gap = self
                .datapoints
                .range(..target_time)
                .rev()
                .find_map(|(_, dp)| dp.last_trade_time());

            let first_t_after_gap = self
                .datapoints
                .range(target_time.saturating_add(1)..)
                .find_map(|(_, dp)| dp.first_trade_time());

            Some((last_t_before_gap, first_t_after_gap))
        } else {
            None
        }
    }

    pub fn max_qty_ts_range(
        &self,
        cluster_kind: ClusterKind,
        earliest: UnixMs,
        latest: UnixMs,
        highest: Price,
        lowest: Price,
    ) -> Qty {
        let mut max_cluster_qty: Qty = Qty::default();

        self.datapoints
            .range(earliest..=latest)
            .for_each(|(_, dp)| {
                max_cluster_qty =
                    max_cluster_qty.max(dp.max_cluster_qty(cluster_kind, highest, lowest));
            });

        max_cluster_qty
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnsupportedBasisError {
    pub basis: Basis,
}

impl std::fmt::Display for UnsupportedBasisError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "heatmap time series requires a time basis, got {:?}",
            self.basis
        )
    }
}

impl std::error::Error for UnsupportedBasisError {}

impl TimeSeries<HeatmapDataPoint> {
    pub fn try_new(basis: Basis, tick_size: PriceStep) -> Result<Self, UnsupportedBasisError> {
        let timeframe = match basis {
            Basis::Time(interval) => interval,
            Basis::Tick(_) | Basis::Bar(_) => return Err(UnsupportedBasisError { basis }),
        };

        Ok(Self {
            datapoints: BTreeMap::new(),
            interval: timeframe,
            tick_size,
            max_history: MAX_BAR_HISTORY,
        })
    }

    pub fn new(basis: Basis, tick_size: PriceStep) -> Self {
        match Self::try_new(basis, tick_size) {
            Ok(series) => series,
            Err(err) => {
                let fallback = Timeframe::MS500;
                log::warn!("{err}; falling back to {fallback}");
                Self {
                    datapoints: BTreeMap::new(),
                    interval: fallback,
                    tick_size,
                    max_history: MAX_BAR_HISTORY,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggr::TickCount;
    use exchange::Volume;

    fn sample_kline(time_ms: u64, price: i64) -> Kline {
        let p = Price { units: price * 100 };
        Kline {
            time: UnixMs::new(time_ms),
            open: p,
            high: p,
            low: p,
            close: p,
            volume: Volume::empty_classified(),
        }
    }

    #[test]
    fn heatmap_timeseries_handles_non_time_basis_without_panicking() {
        let basis = Basis::Tick(TickCount(10));
        let step = PriceStep { units: 100 };

        let err = TimeSeries::<HeatmapDataPoint>::try_new(basis, step)
            .err()
            .expect("non-time basis must return UnsupportedBasisError");
        assert_eq!(err, UnsupportedBasisError { basis });

        let fallback = TimeSeries::<HeatmapDataPoint>::new(basis, step);
        assert_eq!(fallback.interval, Timeframe::MS500);
        assert!(fallback.datapoints.is_empty());
    }

    #[test]
    fn kline_timeseries_evicts_oldest_bars_when_cap_exceeded() {
        let step = PriceStep { units: 100 };
        let series = TimeSeries::<KlineDataPoint>::new(Timeframe::M1, step, &[]);
        assert_eq!(series.max_history(), MAX_BAR_HISTORY);

        let mut series = series.with_max_history(3);
        let klines: Vec<Kline> = (1..=5).map(|i| sample_kline(i * 60_000, 100)).collect();
        let report = series.insert_klines_report(&klines).expect("report");

        assert_eq!(series.datapoints.len(), 3);
        assert_eq!(report.ordered_change, OrderedChange::Rebuild);
        assert_eq!(
            series.datapoints.keys().copied().collect::<Vec<_>>(),
            vec![
                UnixMs::new(180_000),
                UnixMs::new(240_000),
                UnixMs::new(300_000),
            ]
        );
        assert_eq!(
            report.inserted_timestamps,
            vec![
                UnixMs::new(180_000),
                UnixMs::new(240_000),
                UnixMs::new(300_000),
            ]
        );

        let trimmed = series.with_max_history(2);
        assert_eq!(
            trimmed.datapoints.keys().copied().collect::<Vec<_>>(),
            vec![UnixMs::new(240_000), UnixMs::new(300_000)]
        );
    }

    #[test]
    fn heatmap_timeseries_ingest_respects_history_cap() {
        let step = PriceStep { units: 100 };
        let mut series = TimeSeries::<HeatmapDataPoint>::new(Basis::Time(Timeframe::MS500), step)
            .with_max_history(3);

        for ts in [1_000u64, 2_000, 3_000, 4_000, 5_000] {
            let trade = Trade::native(
                UnixMs::new(ts),
                false,
                Price { units: 10_000 },
                Qty::from_units(10),
            );
            series.ingest_trades_bucket(UnixMs::new(ts), &[trade], step);
        }

        assert_eq!(
            series.datapoints.keys().copied().collect::<Vec<_>>(),
            vec![UnixMs::new(3_000), UnixMs::new(4_000), UnixMs::new(5_000)]
        );

        // Stale bucket older than the retained window is ignored.
        let stale = Trade::native(
            UnixMs::new(500),
            false,
            Price { units: 10_000 },
            Qty::from_units(10),
        );
        series.ingest_trades_bucket(UnixMs::new(500), &[stale], step);
        assert_eq!(
            series.datapoints.keys().copied().collect::<Vec<_>>(),
            vec![UnixMs::new(3_000), UnixMs::new(4_000), UnixMs::new(5_000)]
        );
    }
}
