use super::viewport::{BarUnitWindow, TickIndex, XAxis};
use crate::aggr::{
    bars::BarRule,
    ticks::{TickAccumulation, TickAggr},
    time::TimeSeries,
};
use crate::chart::kline::IndicatorUpdateScope;
use crate::chart::kline::bar::KlineDataPoint;
use crate::chart::kline::footprint::{
    BarDeltaSummary, ClusterKind, KlineTrades, StackedImbalanceConfig, StackedImbalanceZone,
};
use crate::chart::kline::indicators::OpenInterestSeries;
use crate::chart::kline::orderflow::ValueAreaCache;
use crate::chart::kline::poc::{NPoc, NakedPocIndex, PocFillAt, PocLineTracker, PointOfControl};
use crate::chart::kline::studies::analysis::base_amount;
pub use crate::chart::kline::studies::big_trades::BigTradeEntry;
use crate::chart::kline::studies::big_trades::{AutoStatus, BigTradesCache, BigTradesSetup};
use crate::chart::kline::studies::volume_profile::{
    AnchoredProfileDistribution, ProfileAccumulator, ProfileDistribution, ProfileLevel,
    ProfilePeriod, ScopedVolumeProfile, VolumeProfileAnchor, kline_session_volume_profile,
    kline_session_volume_profiles, kline_viewport_volume_profile, visible_period_windows,
};
use crate::chart::kline::{LineStrokeStyle, MAX_LINE_WIDTH, MIN_LINE_WIDTH};
use crate::chart::{Basis, PlotData};
use crate::config::theme::{ThemeAccent, ThemeColor, ThemeColorRole, ThemeColorShade};
use crate::session;
use exchange::{
    Kline, SizeUnit, TickerInfo, Timeframe, Trade, UnixMs,
    adapter::MarketKind,
    unit::{
        Price, PriceStep,
        qty::{Qty, volume_size_unit},
    },
};
use indicator_engine::{ChartFrame, IndicatorFrame, InstrumentContext, TimeOrTick, TradeAggregate};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

const NAKED_POC_LINE_END: UnixMs = UnixMs::new(u64::MAX);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KlineIndexChange {
    None,
    Prefix(usize),
    Explicit(Vec<Option<usize>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KlineUpdate {
    pub scope: IndicatorUpdateScope,
    pub index_change: KlineIndexChange,
}

struct KlineIndexSnapshot {
    count: usize,
    pure_prefix: bool,
    pure_tail: bool,
    previous_times: Option<Vec<UnixMs>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum SeriesColor {
    Theme(ThemeColor),
    Custom(iced_core::Color),
}

impl SeriesColor {
    pub const fn theme(accent: Option<ThemeAccent>, shade: ThemeColorShade) -> Self {
        Self::Theme(ThemeColor::with_accent(
            ThemeColorRole::Neutral,
            accent,
            shade,
        ))
    }

    pub const fn with_accent(accent: ThemeAccent) -> Self {
        Self::theme(Some(accent), ThemeColorShade::Base)
    }

    pub fn theme_color(self) -> Option<ThemeColor> {
        match self {
            Self::Theme(color) => Some(color),
            Self::Custom(_) => None,
        }
    }

    pub fn accent_value(self) -> Option<ThemeAccent> {
        self.theme_color().and_then(|color| color.accent)
    }

    pub fn is_default(self) -> bool {
        self == Self::default()
    }
}

impl Default for SeriesColor {
    fn default() -> Self {
        Self::with_accent(ThemeAccent::Four)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FootprintPocLine {
    pub start: UnixMs,
    pub poc: PointOfControl,
}

/// Finds the profile window of each trade. Trades come in time order, so the
/// last window found, or the gap found after a miss, usually answers the next
/// trade without a date calculation.
struct PeriodCursor {
    period: ProfilePeriod,
    /// Last window found: `(start, end)`.
    window: Option<(UnixMs, UnixMs)>,
    /// Time range `[from, until)` with no window (outside every session).
    gap: Option<(UnixMs, UnixMs)>,
}

impl PeriodCursor {
    fn new(period: ProfilePeriod) -> Self {
        Self {
            period,
            window: None,
            gap: None,
        }
    }

    fn window_of(&mut self, time: UnixMs) -> Option<(UnixMs, UnixMs)> {
        if let Some((start, end)) = self.window
            && start <= time
            && time < end
        {
            return Some((start, end));
        }
        if let Some((from, until)) = self.gap
            && from <= time
            && time < until
        {
            return None;
        }
        match self.period {
            ProfilePeriod::Fixed(_) => self.period.window_of(time),
            ProfilePeriod::Session(kind) => match self.period.window_of(time) {
                Some(window) => {
                    self.window = Some(window);
                    Some(window)
                }
                None => {
                    // No session holds `time`, so none holds the times up to the next one.
                    let until = session::session_after(kind, time)
                        .map_or(UnixMs::new(u64::MAX), |next| next.start);
                    self.gap = Some((time, until));
                    None
                }
            },
        }
    }
}

#[derive(Clone)]
struct RecurringProfileCache {
    period: ProfilePeriod,
    exact_profiles: BTreeMap<UnixMs, FxHashMap<Price, (Qty, Qty)>>,
    projections: BTreeMap<PriceStep, RecurringProfileProjection>,
}

impl RecurringProfileCache {
    fn new(period: ProfilePeriod) -> Self {
        Self {
            period,
            exact_profiles: BTreeMap::new(),
            projections: BTreeMap::new(),
        }
    }

    fn insert_trades(&mut self, trades: &[Trade]) {
        let mut cursor = PeriodCursor::new(self.period);
        for trade in trades {
            let Some((start, _)) = cursor.window_of(trade.time) else {
                continue;
            };
            let row = self
                .exact_profiles
                .entry(start)
                .or_default()
                .entry(trade.price)
                .or_default();
            match trade.side {
                exchange::AggressorSide::NativeBuy | exchange::AggressorSide::InferredBuy => {
                    row.0 += trade.qty;
                }
                exchange::AggressorSide::NativeSell | exchange::AggressorSide::InferredSell => {
                    row.1 += trade.qty;
                }
                exchange::AggressorSide::Unknown => {}
            }
        }
        for projection in self.projections.values_mut() {
            projection.insert_trades(trades);
        }
    }

    fn configure_steps(&mut self, steps: &BTreeSet<PriceStep>) {
        self.projections.retain(|step, _| steps.contains(step));
        for &step in steps {
            if self.projections.contains_key(&step) {
                continue;
            }
            let mut projection = RecurringProfileProjection::new(self.period, step);
            for (&start, rows) in &self.exact_profiles {
                let mut profile = ProfileAccumulator::new(step);
                for (&price, &(buy, sell)) in rows {
                    profile.add_volume(price.round_to_step(step), buy, sell);
                }
                projection.profiles.insert(start, profile);
            }
            projection.rebuild_poc_statuses();
            self.projections.insert(step, projection);
        }
    }
}

#[derive(Clone)]
struct RecurringProfileProjection {
    period: ProfilePeriod,
    tick_size: PriceStep,
    profiles: BTreeMap<UnixMs, ProfileAccumulator>,
    poc_lines: PocLineTracker,
}

impl RecurringProfileProjection {
    fn new(period: ProfilePeriod, tick_size: PriceStep) -> Self {
        Self {
            period,
            tick_size,
            profiles: BTreeMap::new(),
            poc_lines: PocLineTracker::default(),
        }
    }

    /// Adds one trade to its window. Returns the window start, or `None` when
    /// the trade lies outside every window.
    fn add_trade(&mut self, trade: &Trade, cursor: &mut PeriodCursor) -> Option<UnixMs> {
        let (start, _) = cursor.window_of(trade.time)?;
        let price = trade.price.round_to_step(self.tick_size);
        let (buy_qty, sell_qty, unknown_qty) = match trade.side {
            exchange::AggressorSide::NativeBuy | exchange::AggressorSide::InferredBuy => {
                (trade.qty, Qty::ZERO, Qty::ZERO)
            }
            exchange::AggressorSide::NativeSell | exchange::AggressorSide::InferredSell => {
                (Qty::ZERO, trade.qty, Qty::ZERO)
            }
            exchange::AggressorSide::Unknown => (Qty::ZERO, Qty::ZERO, trade.qty),
        };
        self.profiles
            .entry(start)
            .or_insert_with(|| ProfileAccumulator::new(self.tick_size))
            .add_volume_with_unknown(price, buy_qty, sell_qty, unknown_qty);
        Some(start)
    }

    fn insert_trades(&mut self, trades: &[Trade]) {
        let mut affected_starts = BTreeSet::new();
        let mut cursor = PeriodCursor::new(self.period);
        for trade in trades {
            if let Some(start) = self.add_trade(trade, &mut cursor) {
                affected_starts.insert(start);
            }
        }

        if affected_starts.len() == 1
            && self.profiles.keys().next_back().copied() == affected_starts.first().copied()
        {
            let start = affected_starts
                .first()
                .copied()
                .expect("affected profile is present");
            self.poc_lines.process_profile(&mut self.profiles, start);
        } else if !affected_starts.is_empty() {
            self.rebuild_poc_statuses();
        }
    }

    fn rebuild_poc_statuses(&mut self) {
        self.poc_lines.rebuild(&mut self.profiles);
    }

    fn visible_profiles(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Vec<AnchoredProfileDistribution> {
        if earliest > latest {
            return Vec::new();
        }

        visible_period_windows(
            self.period,
            &self.poc_lines,
            &self.profiles,
            earliest,
            latest,
        )
        .into_iter()
        .filter_map(|(start, end)| {
            self.profiles
                .get(&start)
                .map(|profile| AnchoredProfileDistribution {
                    start,
                    end,
                    distribution: profile.distribution(),
                })
        })
        .collect()
    }
}

#[derive(Default, Clone)]
struct VisibleTradeProfileRow {
    buy_qty: Qty,
    sell_qty: Qty,
    unknown_qty: Qty,
    footprint_rows: usize,
}

#[derive(Clone)]
struct VisibleTradeProfileCache {
    earliest: UnixMs,
    latest: UnixMs,
    price_step: PriceStep,
    rows: BTreeMap<Price, VisibleTradeProfileRow>,
    snapshot: Option<Arc<ProfileDistribution>>,
}

impl VisibleTradeProfileCache {
    fn new(earliest: UnixMs, latest: UnixMs, price_step: PriceStep) -> Self {
        Self {
            earliest,
            latest,
            price_step,
            rows: BTreeMap::new(),
            snapshot: None,
        }
    }

    fn adjust_volume(
        &mut self,
        price: Price,
        buy: Qty,
        sell: Qty,
        unknown: Qty,
        footprint_rows: isize,
    ) {
        if buy.is_zero() && sell.is_zero() && unknown.is_zero() && footprint_rows == 0 {
            return;
        }
        let row = self.rows.entry(price).or_default();
        row.buy_qty += buy;
        row.sell_qty += sell;
        row.unknown_qty += unknown;
        // Count footprint entries so zero-volume rows retain full-rebuild semantics.
        row.footprint_rows = row
            .footprint_rows
            .checked_add_signed(footprint_rows)
            .expect("visible profile footprint count underflowed");
        if row.footprint_rows == 0 {
            assert!(row.buy_qty.is_zero() && row.sell_qty.is_zero() && row.unknown_qty.is_zero());
            self.rows.remove(&price);
        }
        self.snapshot = None;
    }

    fn apply_footprint(&mut self, footprint: &KlineTrades, direction: isize) {
        for (&price, group) in &footprint.trades {
            let (buy, sell, unknown) = if direction > 0 {
                (group.buy_qty, group.sell_qty, group.unknown_qty)
            } else {
                (
                    Qty::ZERO - group.buy_qty,
                    Qty::ZERO - group.sell_qty,
                    Qty::ZERO - group.unknown_qty,
                )
            };
            self.adjust_volume(
                price.floor_to_step(self.price_step),
                buy,
                sell,
                unknown,
                direction,
            );
        }
    }

    fn apply_range(
        &mut self,
        series: &TimeSeries<KlineDataPoint>,
        earliest: UnixMs,
        latest: UnixMs,
        direction: isize,
    ) {
        if earliest <= latest {
            for (_, point) in series.datapoints.range(earliest..=latest) {
                self.apply_footprint(&point.footprint, direction);
            }
        }
    }

    fn move_range(
        &mut self,
        series: &TimeSeries<KlineDataPoint>,
        earliest: UnixMs,
        latest: UnixMs,
    ) {
        if earliest > self.earliest {
            self.apply_range(
                series,
                self.earliest,
                self.latest.min(earliest.saturating_sub(1)),
                -1,
            );
        }
        if latest < self.latest {
            self.apply_range(
                series,
                self.earliest.max(latest.saturating_add(1)),
                self.latest,
                -1,
            );
        }
        if earliest < self.earliest {
            self.apply_range(
                series,
                earliest,
                latest.min(self.earliest.saturating_sub(1)),
                1,
            );
        }
        if latest > self.latest {
            self.apply_range(
                series,
                earliest.max(self.latest.saturating_add(1)),
                latest,
                1,
            );
        }
        self.earliest = earliest;
        self.latest = latest;
    }

    fn insert_trades(&mut self, series: &TimeSeries<KlineDataPoint>, trades: &[Trade]) {
        let mut new_rows = BTreeSet::new();
        for run in trades.chunk_by(|left, right| {
            left.time.floor_to(series.interval) == right.time.floor_to(series.interval)
        }) {
            let time = run[0].time.floor_to(series.interval);
            if time < self.earliest || time > self.latest {
                continue;
            }
            let Some(point) = series.datapoints.get(&time) else {
                continue;
            };
            for trade in run {
                let price = trade.price.round_to_step(series.tick_size);
                let new_row =
                    !point.footprint.trades.contains_key(&price) && new_rows.insert((time, price));
                let (buy, sell, unknown) = match trade.side {
                    exchange::AggressorSide::NativeBuy | exchange::AggressorSide::InferredBuy => {
                        (trade.qty, Qty::ZERO, Qty::ZERO)
                    }
                    exchange::AggressorSide::NativeSell | exchange::AggressorSide::InferredSell => {
                        (Qty::ZERO, trade.qty, Qty::ZERO)
                    }
                    exchange::AggressorSide::Unknown => (Qty::ZERO, Qty::ZERO, trade.qty),
                };
                self.adjust_volume(
                    price.floor_to_step(self.price_step),
                    buy,
                    sell,
                    unknown,
                    isize::from(new_row),
                );
            }
        }
    }

    fn insert_buckets(&mut self, series: &TimeSeries<KlineDataPoint>, times: &[UnixMs]) {
        for time in times {
            if *time >= self.earliest && *time <= self.latest {
                self.apply_footprint(&series.datapoints[time].footprint, 1);
            }
        }
    }

    fn distribution(&mut self) -> Option<Arc<ProfileDistribution>> {
        if self.rows.is_empty() {
            return None;
        }
        if self.snapshot.is_none() {
            let mut distribution = ProfileDistribution {
                levels: Vec::with_capacity(self.rows.len()),
                price_step: self.price_step,
                ..ProfileDistribution::default()
            };
            for (&price, row) in &self.rows {
                let volume = row.buy_qty + row.sell_qty + row.unknown_qty;
                distribution.max_qty = distribution.max_qty.max(volume);
                if distribution.poc.is_none_or(|poc| {
                    volume > poc.volume || (volume == poc.volume && price > poc.price)
                }) {
                    distribution.poc = Some(PointOfControl {
                        price,
                        volume,
                        status: NPoc::None,
                    });
                }
                distribution.levels.push(ProfileLevel {
                    price,
                    positive_qty: row.buy_qty,
                    negative_qty: row.sell_qty,
                    unknown_qty: row.unknown_qty,
                });
            }
            self.snapshot = Some(Arc::new(distribution));
        }
        self.snapshot.clone()
    }
}

#[derive(Clone, Copy)]
pub struct KlineSeriesPoint<'a> {
    pub index: usize,
    pub kline: &'a Kline,
    pub footprint: &'a KlineTrades,
}

pub enum KlineSeriesPoints<'a> {
    Time(std::iter::Enumerate<std::collections::btree_map::Values<'a, UnixMs, KlineDataPoint>>),
    Tick(std::iter::Enumerate<std::slice::Iter<'a, TickAccumulation>>),
}

impl<'a> KlineSeriesPoint<'a> {
    /// F013: expose the bar's ordered delta summary to studies and widgets.
    /// `event_count == 0` means no observed coverage; when
    /// `ordered_extrema` is false the high/low are collapsed and must not be
    /// rendered as intrabar excursions.
    pub fn bar_delta_summary(&self) -> crate::chart::kline::footprint::BarDeltaSummary {
        self.footprint.bar_delta_summary()
    }

    pub fn stacked_imbalance_zones(
        &self,
        step: PriceStep,
        config: &StackedImbalanceConfig,
    ) -> Vec<StackedImbalanceZone> {
        self.footprint.stacked_imbalance_zones(step, config)
    }
}

impl<'a> Iterator for KlineSeriesPoints<'a> {
    type Item = KlineSeriesPoint<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Time(iter) => iter.next().map(|(index, point)| KlineSeriesPoint {
                index,
                kline: &point.kline,
                footprint: &point.footprint,
            }),
            Self::Tick(iter) => iter.next().map(|(index, point)| KlineSeriesPoint {
                index,
                kline: &point.kline,
                footprint: &point.footprint,
            }),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Time(iter) => iter.size_hint(),
            Self::Tick(iter) => iter.size_hint(),
        }
    }
}

impl<'a> DoubleEndedIterator for KlineSeriesPoints<'a> {
    fn next_back(&mut self) -> Option<Self::Item> {
        match self {
            Self::Time(iter) => iter.next_back().map(|(index, point)| KlineSeriesPoint {
                index,
                kline: &point.kline,
                footprint: &point.footprint,
            }),
            Self::Tick(iter) => iter.next_back().map(|(index, point)| KlineSeriesPoint {
                index,
                kline: &point.kline,
                footprint: &point.footprint,
            }),
        }
    }
}

impl<'a> ExactSizeIterator for KlineSeriesPoints<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Time(iter) => iter.len(),
            Self::Tick(iter) => iter.len(),
        }
    }
}

#[derive(Clone)]
pub struct KlineSeries {
    pub ticker_info: TickerInfo,
    data: PlotData<KlineDataPoint>,
    time_index: Vec<UnixMs>,
    naked_pocs: NakedPocIndex<usize>,
    color: SeriesColor,
    line_width: u8,
    stroke_style: LineStrokeStyle,
    raw_trades: Vec<Trade>,
    /// Arrival ordinal of `raw_trades[0]`. Tick bars number trades by ordinal.
    raw_base: usize,
    /// Time basis: the first retained bucket time that raw trades were trimmed to.
    raw_floor: Option<UnixMs>,
    raw_trade_runs: Vec<Range<usize>>,
    trade_sequence_id: uuid::Uuid,
    open_interest: Option<OpenInterestSeries>,
    trade_time_range: Option<(UnixMs, UnixMs)>,
    recurring_profile_caches: BTreeMap<ProfilePeriod, RecurringProfileCache>,
    visible_profile_cache: Option<VisibleTradeProfileCache>,
    big_trades_cache: Option<BigTradesCache>,
    vwap_moments: VwapMomentsCache,
    /// Time ranges (inclusive) in which live trades are known to be missing.
    trade_gaps: Vec<(UnixMs, UnixMs)>,
    value_areas: ValueAreaCache,
}

impl KlineSeries {
    pub(crate) fn value_areas(&self) -> &ValueAreaCache {
        &self.value_areas
    }

    pub fn bar_unit_window(
        &self,
        x_axis: XAxis,
        min_x_unit: i64,
        max_x_unit: i64,
    ) -> BarUnitWindow {
        let (start_index, end_index) = match x_axis {
            XAxis::Time { .. } => {
                let Some((earliest, latest)) = x_axis
                    .bucket_start(min_x_unit)
                    .zip(x_axis.bucket_end(max_x_unit))
                else {
                    return BarUnitWindow::from_units(Vec::new(), 0);
                };
                let range = self.time_index_range(earliest, latest);
                (range.start, range.end)
            }
            XAxis::Tick { .. } => {
                let point_count = self.point_count();
                let point_count_i64 = i64::try_from(point_count).unwrap_or(i64::MAX);
                let start = min_x_unit
                    .saturating_add(point_count_i64.saturating_sub(1))
                    .max(0);
                let end = max_x_unit
                    .saturating_add(point_count_i64)
                    .min(point_count_i64);
                (
                    usize::try_from(start)
                        .unwrap_or(point_count)
                        .min(point_count),
                    usize::try_from(end).unwrap_or(point_count).min(point_count),
                )
            }
        };

        let values = (start_index..end_index)
            .filter_map(|index| match x_axis {
                XAxis::Time { .. } => self
                    .time_at_index(index)
                    .map(|time| x_axis.unit_from_time(time)),
                XAxis::Tick { .. } => {
                    let point_count = self.point_count();
                    let from_latest = point_count.saturating_sub(1).saturating_sub(index) as u64;
                    Some(x_axis.unit_from_tick(TickIndex::from_u64(from_latest)))
                }
            })
            .collect();

        BarUnitWindow::from_units(values, start_index)
    }

    pub fn bar_at_or_before_unit(&self, x_axis: XAxis, target_unit: i64) -> Option<&Kline> {
        match x_axis {
            XAxis::Time { .. } => {
                let bucket_end = x_axis.bucket_end(target_unit)?;
                self.bar_at_or_before_time(bucket_end)
            }
            XAxis::Tick { .. } => {
                let point_count = self.point_count();
                let from_latest = x_axis
                    .tick_from_unit(target_unit)
                    .map(|index| index.as_u64())
                    .and_then(|index| usize::try_from(index).ok())
                    .unwrap_or_default();
                let index = point_count.checked_sub(from_latest.checked_add(1)?)?;
                self.point_at(index).map(|point| point.kline)
            }
        }
    }

    pub fn bar_unit_at_index(&self, axis: XAxis, point_index: usize) -> Option<i64> {
        if point_index >= self.point_count() {
            return None;
        }
        match axis {
            XAxis::Time { .. } => self
                .time_at_index(point_index)
                .map(|time| axis.unit_from_time(time)),
            XAxis::Tick { .. } => Some(
                axis.unit_from_tick(TickIndex::from_u64(
                    self.point_count()
                        .saturating_sub(1)
                        .saturating_sub(point_index) as u64,
                )),
            ),
        }
    }

    pub fn bar_index_at_or_before_unit(&self, axis: XAxis, target_unit: i64) -> Option<usize> {
        match axis {
            XAxis::Time { .. } => self.bar_index_at_or_before_time(axis.bucket_end(target_unit)?),
            XAxis::Tick { .. } => {
                let from_latest = axis
                    .tick_from_unit(target_unit)
                    .and_then(|index| usize::try_from(index.as_u64()).ok())
                    .unwrap_or_default();
                self.point_count().checked_sub(from_latest.checked_add(1)?)
            }
        }
    }

    pub fn new_with_basis(
        ticker_info: TickerInfo,
        color: SeriesColor,
        basis: Basis,
        tick_size: PriceStep,
    ) -> Self {
        let data = empty_plot_data_with_trades(basis, tick_size, ticker_info, &[]);
        let vwap_moments = VwapMomentsCache::for_data(&data, &[], reported_qty_unit(ticker_info));
        Self {
            ticker_info,
            data,
            time_index: Vec::new(),
            naked_pocs: NakedPocIndex::default(),
            color,
            line_width: MIN_LINE_WIDTH,
            stroke_style: LineStrokeStyle::Solid,
            trade_gaps: Vec::new(),
            raw_trades: Vec::new(),
            raw_base: 0,
            raw_floor: None,
            raw_trade_runs: Vec::new(),
            trade_sequence_id: uuid::Uuid::new_v4(),
            open_interest: None,
            trade_time_range: None,
            recurring_profile_caches: BTreeMap::new(),
            visible_profile_cache: None,
            big_trades_cache: None,
            vwap_moments,
            value_areas: ValueAreaCache::default(),
        }
    }

    pub fn color(&self) -> SeriesColor {
        self.color
    }

    pub fn basis(&self) -> Basis {
        self.data.basis()
    }

    pub fn tick_size(&self) -> PriceStep {
        self.data.tick_size()
    }

    pub fn point_count(&self) -> usize {
        self.data.len()
    }

    pub(crate) fn qty_unit(&self) -> SizeUnit {
        reported_qty_unit(self.ticker_info)
    }

    pub fn time_index_range(&self, earliest: UnixMs, latest: UnixMs) -> Range<usize> {
        if earliest > latest {
            return 0..0;
        }

        self.time_index.partition_point(|time| *time < earliest)
            ..self.time_index.partition_point(|time| *time <= latest)
    }

    pub fn klines_in_range(&self, start: UnixMs, end: UnixMs) -> Vec<Kline> {
        if start >= end {
            return Vec::new();
        }
        let latest = end.saturating_sub(1);
        let indices = self.time_index_range(start, latest);
        let mut bars = Vec::with_capacity(indices.len());
        self.for_each_point_in_range(indices, Some((start, latest)), |point| {
            bars.push(*point.kline);
        });
        bars
    }

    pub fn points(&self) -> KlineSeriesPoints<'_> {
        match &self.data {
            PlotData::TimeBased(series) => {
                KlineSeriesPoints::Time(series.datapoints.values().enumerate())
            }
            PlotData::TickBased(series) => {
                KlineSeriesPoints::Tick(series.datapoints.iter().enumerate())
            }
        }
    }

    fn bar_at_or_before_time(&self, time: UnixMs) -> Option<&Kline> {
        let PlotData::TimeBased(series) = &self.data else {
            return None;
        };
        series
            .datapoints
            .range(..=time)
            .next_back()
            .map(|(_, point)| &point.kline)
    }

    fn bar_index_at_or_before_time(&self, time: UnixMs) -> Option<usize> {
        matches!(&self.data, PlotData::TimeBased(_))
            .then(|| {
                self.time_index
                    .partition_point(|candidate| *candidate <= time)
            })
            .and_then(|index| index.checked_sub(1))
    }

    pub fn point_at(&self, index: usize) -> Option<KlineSeriesPoint<'_>> {
        match &self.data {
            PlotData::TimeBased(series) => self
                .time_index
                .get(index)
                .and_then(|time| series.datapoints.get(time))
                .map(|point| KlineSeriesPoint {
                    index,
                    kline: &point.kline,
                    footprint: &point.footprint,
                }),
            PlotData::TickBased(series) => {
                series.datapoints.get(index).map(|point| KlineSeriesPoint {
                    index,
                    kline: &point.kline,
                    footprint: &point.footprint,
                })
            }
        }
    }

    pub fn for_each_point_in_range<F>(
        &self,
        point_range: Range<usize>,
        time_range: Option<(UnixMs, UnixMs)>,
        mut f: F,
    ) where
        F: FnMut(KlineSeriesPoint<'_>),
    {
        let end = point_range.end.min(self.point_count());
        if point_range.start >= end {
            return;
        }

        match &self.data {
            PlotData::TimeBased(series) => {
                let Some((start_time, end_time)) = time_range else {
                    return;
                };
                for (index, (_, point)) in
                    (point_range.start..end).zip(series.datapoints.range(start_time..=end_time))
                {
                    f(KlineSeriesPoint {
                        index,
                        kline: &point.kline,
                        footprint: &point.footprint,
                    });
                }
            }
            PlotData::TickBased(series) => {
                for (offset, point) in series.datapoints[point_range.start..end].iter().enumerate()
                {
                    f(KlineSeriesPoint {
                        index: point_range.start + offset,
                        kline: &point.kline,
                        footprint: &point.footprint,
                    });
                }
            }
        }
    }

    pub fn first_point(&self) -> Option<KlineSeriesPoint<'_>> {
        self.points().next()
    }

    pub fn latest_point(&self) -> Option<KlineSeriesPoint<'_>> {
        self.points().next_back()
    }

    pub fn committed_points(&self) -> impl Iterator<Item = KlineSeriesPoint<'_>> {
        self.points().take(self.point_count().saturating_sub(1))
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn max_cluster_qty_in_point_range(
        &self,
        cluster_kind: ClusterKind,
        point_range: Range<usize>,
        lowest: Price,
        highest: Price,
    ) -> Qty {
        if lowest > highest {
            return Qty::ZERO;
        }

        let point_count = self.point_count();
        let start = point_range.start.min(point_count);
        let end = point_range.end.min(point_count);
        if start >= end {
            return Qty::ZERO;
        }

        match &self.data {
            PlotData::TimeBased(series) => {
                let Some(first_time) = self.time_index.get(start).copied() else {
                    return Qty::ZERO;
                };
                let Some(last_time) = self.time_index.get(end - 1).copied() else {
                    return Qty::ZERO;
                };
                series.max_qty_ts_range(cluster_kind, first_time, last_time, highest, lowest)
            }
            PlotData::TickBased(series) => {
                let reverse_start = point_count - end;
                let reverse_end = point_count - start;
                series.max_qty_idx_range(
                    cluster_kind,
                    reverse_start,
                    reverse_end - 1,
                    highest,
                    lowest,
                )
            }
        }
    }

    pub fn trade_sequence_id(&self) -> uuid::Uuid {
        self.trade_sequence_id
    }

    pub fn set_aggregation_basis(&mut self, basis: Basis, preserve_raw_trades: bool) {
        let preserve_raw_trades = preserve_raw_trades && self.basis().is_time() == basis.is_time();
        let raw_trades = if preserve_raw_trades {
            self.raw_trades.clone()
        } else {
            Vec::new()
        };
        self.data =
            empty_plot_data_with_trades(basis, self.tick_size(), self.ticker_info, &raw_trades);
        self.vwap_moments = VwapMomentsCache::for_data(
            &self.data,
            &raw_trades,
            reported_qty_unit(self.ticker_info),
        );
        let previous_base = std::mem::take(&mut self.raw_base);
        self.raw_floor = None;
        if !preserve_raw_trades {
            self.trade_gaps.clear();
            self.raw_trades.clear();
            self.raw_trade_runs.clear();
            self.trade_sequence_id = uuid::Uuid::new_v4();
            self.reset_big_trades_cache();
        } else if previous_base != 0 {
            self.refold_big_trades_cache();
        }
        self.trim_raw_to_retained_bars();
        self.time_index.clear();
        self.clear_profile_caches();
        self.trade_time_range = calculate_trade_time_range(&self.raw_trades);
        self.open_interest = None;
        self.rebuild_footprint_pocs();
        self.apply_trade_gaps();
    }

    pub fn has_directional_volume(&self, trade_data_enabled: bool) -> bool {
        self.points().any(|point| {
            point.kline.volume.is_directional()
                || (trade_data_enabled && point.footprint.trade_summary().is_some())
        })
    }

    fn indicator_chart_frame(
        &self,
        index: usize,
        time: UnixMs,
        trade_data_enabled: bool,
    ) -> ChartFrame {
        let point = match self.basis() {
            Basis::Time(_) => match &self.data {
                PlotData::TimeBased(series) => series
                    .datapoints
                    .get(&time)
                    .map(|point| (&point.kline, &point.footprint)),
                PlotData::TickBased(_) => None,
            },
            Basis::Tick(_) | Basis::Bar(_) => self
                .point_at(index)
                .map(|point| (point.kline, point.footprint)),
        };
        let footprint = point.as_ref().map(|(_, footprint)| *footprint);
        let trade = trade_data_enabled
            .then(|| self.trade_totals(footprint))
            .flatten();
        let trade_buy_qty = trade.map_or(0.0, |trade| trade.buy_qty);
        let trade_sell_qty = trade.map_or(0.0, |trade| trade.sell_qty);
        let (buy_qty, sell_qty, directional_volume_available) = point
            .as_ref()
            .and_then(|(kline, _)| kline.volume.buy_sell())
            .map(|(buy, sell)| (buy.to_f64(), sell.to_f64(), true))
            .unwrap_or((trade_buy_qty, trade_sell_qty, trade.is_some()));
        // Delta is trade-derived: when the host withholds trade data, the
        // frame must not present numeric delta figures at all.
        let summary = point
            .filter(|_| trade_data_enabled)
            .map(|(_, fp)| fp.bar_delta_summary());
        let (delta, delta_high, delta_low, delta_incomplete, delta_coverage) = match summary {
            Some(summary) if summary.event_count > 0 => {
                // Extrema are confirmed-path excursions. On a bar with
                // unknown-side volume they are not the true extremes, so they
                // surface as Na rather than as exact numbers.
                let extrema_known = summary.ordered_extrema && !summary.incomplete;
                // A bar whose trades are all unknown-side has no signed
                // delta at all: surface it as unavailable (`None`), not as
                // a zero that would read as a balanced bar.
                let sided = summary.buy_count > 0 || summary.sell_count > 0;
                (
                    sided.then(|| summary.delta.to_f64()),
                    extrema_known.then(|| summary.delta_high.to_f64()),
                    extrema_known.then(|| summary.delta_low.to_f64()),
                    summary.incomplete,
                    true,
                )
            }
            _ => (None, None, None, false, false),
        };
        let vwap_moments = trade_data_enabled
            .then(|| self.bar_vwap_moments(index, time))
            .flatten();
        let (vwap, vwap_upper, vwap_lower, vwap_incomplete, vwap_coverage) =
            bar_trade_vwap_moments(vwap_moments, summary);
        // Session VWAP is the cumulative venue-session anchor: moments are
        // summed over every bar in the current venue session up to and
        // including this bar (see `session_vwap_moments`). It is suppressed
        // entirely when trade data is disabled, like the per-bar fields.
        let session_vwap_moments = if trade_data_enabled {
            point.and_then(|(kline, _)| {
                let effective_index = match self.basis() {
                    // Resolve the bar's position from its own timestamp so
                    // the scan bounds do not depend on a caller-supplied
                    // index agreeing with `time`.
                    Basis::Time(_) => self
                        .time_index
                        .binary_search(&kline.time)
                        .ok()
                        .unwrap_or(index),
                    Basis::Tick(_) | Basis::Bar(_) => index,
                };
                self.session_vwap_moments(effective_index, kline.time)
            })
        } else {
            None
        };
        // The cumulative moments already fold every in-session bar's
        // footprint-summary incompleteness in, so no per-bar summary is
        // passed here; `bar_trade_vwap_moments` applies the same
        // population-sigma band math as the per-bar anchor.
        let (
            session_vwap,
            session_vwap_upper,
            session_vwap_lower,
            session_vwap_incomplete,
            session_vwap_coverage,
        ) = bar_trade_vwap_moments(session_vwap_moments, None);
        ChartFrame {
            open: point.as_ref().map(|(kline, _)| kline.open.to_f64()),
            high: point.as_ref().map(|(kline, _)| kline.high.to_f64()),
            low: point.as_ref().map(|(kline, _)| kline.low.to_f64()),
            close: point.as_ref().map(|(kline, _)| kline.close.to_f64()),
            volume: point
                .as_ref()
                .map(|(kline, _)| kline.volume.total().to_f64()),
            base_volume: point.as_ref().and_then(|(kline, _)| {
                base_amount(kline.volume.total(), kline.close, self.qty_unit())
                    .filter(|volume| volume.is_finite())
            }),
            directional_volume_available,
            buy_qty,
            sell_qty,
            trade,
            delta,
            delta_high,
            delta_low,
            delta_incomplete,
            delta_coverage,
            vwap,
            vwap_upper,
            vwap_lower,
            vwap_incomplete,
            vwap_coverage,
            session_vwap,
            session_vwap_upper,
            session_vwap_lower,
            session_vwap_incomplete,
            session_vwap_coverage,
        }
    }

    /// Cumulative venue-session trade moments (`W = Σq`, `S1 = Σp·q`,
    /// `S2 = Σp²·q`) over all bars in the current venue session up to and
    /// including `index`, summed from the existing per-bar moments cache.
    ///
    /// The session boundary is the series' own session definition —
    /// `VolumeProfileAnchor::Session::floor`, i.e. `floor_to(D1)` of the
    /// venue (UTC) calendar — never local machine midnight. Bars are
    /// time-ordered (time basis) / arrival-ordered (tick basis), so the
    /// session floor is monotonic in bar index and the backward scan stops
    /// at the first bar of the previous session: nothing leaks across the
    /// boundary, and an empty first bar of a new session yields `W == 0`
    /// (no coverage). Summing the maintained per-bar cache on read keeps
    /// the result correct under trade backfill into historical bars,
    /// footprint regrouping, and aggregation-basis rebuilds, which all
    /// maintain that cache; incompleteness is folded in per bar exactly as
    /// the per-bar anchor defines it (moments flag OR footprint-summary
    /// flag), so an incomplete bar earlier in the session suppresses the
    /// session bands until the next venue session resets it.
    fn session_vwap_moments(&self, index: usize, current_time: UnixMs) -> Option<BarVwapMoments> {
        let session_start = VolumeProfileAnchor::Session.floor(current_time);
        let mut cumulative = BarVwapMoments::default();
        let mut cursor = index;
        while let Some(point) = self.point_at(cursor) {
            if VolumeProfileAnchor::Session.floor(point.kline.time) != session_start {
                break;
            }
            if let Some(moments) = self.bar_vwap_moments(cursor, point.kline.time) {
                cumulative.w += moments.w;
                cumulative.s1 += moments.s1;
                cumulative.s2 += moments.s2;
                cumulative.incomplete |= moments.incomplete;
            }
            if point.footprint.bar_delta_summary().incomplete {
                cumulative.incomplete = true;
            }
            if cursor == 0 {
                break;
            }
            cursor -= 1;
        }
        Some(cumulative)
    }

    fn bar_vwap_moments(&self, index: usize, time: UnixMs) -> Option<BarVwapMoments> {
        match (&self.data, &self.vwap_moments) {
            (PlotData::TimeBased(_), VwapMomentsCache::Time(map)) => map.get(&time).copied(),
            (PlotData::TickBased(_), VwapMomentsCache::Tick(moments)) => {
                moments.get(index).copied()
            }
            _ => None,
        }
    }

    fn indicator_frame_basis(&self) -> TimeOrTick {
        match self.basis() {
            Basis::Time(_) => TimeOrTick::Time,
            Basis::Tick(_) | Basis::Bar(_) => TimeOrTick::Tick,
        }
    }

    fn trade_totals(&self, footprint: Option<&KlineTrades>) -> Option<TradeAggregate> {
        let summary = footprint?.trade_summary()?;
        Some(TradeAggregate {
            buy_qty: summary.buy_qty.to_f64(),
            sell_qty: summary.sell_qty.to_f64(),
            buy_count: summary.buy_count,
            sell_count: summary.sell_count,
        })
    }

    pub fn indicator_frame(
        &self,
        index: usize,
        time: UnixMs,
        open_interest: Option<f64>,
        trade_data_enabled: bool,
    ) -> IndicatorFrame {
        IndicatorFrame {
            index,
            time: time.as_u64() as i64,
            basis: self.indicator_frame_basis(),
            instrument: InstrumentContext {
                min_tick: Some(self.ticker_info.tick_step().to_f64_lossy()),
            },
            chart: self.indicator_chart_frame(index, time, trade_data_enabled),
            open_interest,
            series_inputs: Vec::new().into(),
        }
    }

    pub fn set_color(&mut self, color: iced_core::Color) -> bool {
        self.set_series_color(SeriesColor::Custom(color))
    }

    pub fn set_series_color(&mut self, color: SeriesColor) -> bool {
        if self.color == color {
            return false;
        }

        self.color = color;
        true
    }

    pub fn line_width(&self) -> u8 {
        self.line_width
    }

    pub fn stroke_style(&self) -> LineStrokeStyle {
        self.stroke_style
    }

    pub fn set_line_width(&mut self, width: u8) -> bool {
        let width = width.clamp(MIN_LINE_WIDTH, MAX_LINE_WIDTH);
        if self.line_width == width {
            return false;
        }
        self.line_width = width;
        true
    }

    pub fn set_stroke_style(&mut self, stroke_style: LineStrokeStyle) -> bool {
        if self.stroke_style == stroke_style {
            return false;
        }
        self.stroke_style = stroke_style;
        true
    }

    pub fn time_at_index(&self, index: usize) -> Option<UnixMs> {
        match self.basis() {
            Basis::Time(_) => self.time_index.get(index).copied(),
            Basis::Tick(_) | Basis::Bar(_) => self.point_at(index).map(|point| point.kline.time),
        }
    }

    fn index_snapshot(&self, klines: &[Kline]) -> KlineIndexSnapshot {
        let count = self.point_count();
        let first = self.first_point().map(|point| point.kline.time);
        let last = self.latest_point().map(|point| point.kline.time);
        let pure_prefix = first.is_some_and(|first| {
            klines.iter().any(|kline| kline.time < first)
                && klines
                    .iter()
                    .all(|kline| kline.time < first || self.contains_time(kline.time))
        });
        let pure_tail = last.is_some_and(|last| {
            klines.iter().any(|kline| kline.time > last)
                && klines
                    .iter()
                    .all(|kline| kline.time > last || self.contains_time(kline.time))
        });
        let all_existing =
            !pure_prefix && !pure_tail && klines.iter().all(|kline| self.contains_time(kline.time));
        let previous_times = (count > 0 && !pure_prefix && !pure_tail && !all_existing)
            .then(|| self.points().map(|point| point.kline.time).collect());

        KlineIndexSnapshot {
            count,
            pure_prefix,
            pure_tail,
            previous_times,
        }
    }

    fn index_change_since(&self, snapshot: KlineIndexSnapshot) -> KlineIndexChange {
        let count = self.point_count();
        if count <= snapshot.count || snapshot.count == 0 {
            return KlineIndexChange::None;
        }

        let inserted = count - snapshot.count;
        if snapshot.pure_prefix {
            return KlineIndexChange::Prefix(inserted);
        }
        if snapshot.pure_tail {
            return KlineIndexChange::None;
        }

        let Some(previous_times) = snapshot.previous_times else {
            return KlineIndexChange::None;
        };
        let mut previous_index = 0;
        let current_indices = self
            .points()
            .map(|point| point.kline.time)
            .map(|time| {
                while previous_index < previous_times.len() && previous_times[previous_index] < time
                {
                    previous_index += 1;
                }
                if previous_index < previous_times.len() && previous_times[previous_index] == time {
                    Some(previous_index)
                } else {
                    None
                }
            })
            .collect();

        KlineIndexChange::Explicit(current_indices)
    }

    fn contains_time(&self, time: UnixMs) -> bool {
        match &self.data {
            PlotData::TimeBased(series) => series.datapoints.contains_key(&time),
            PlotData::TickBased(_) => false,
        }
    }

    pub fn insert_klines(&mut self, klines: &[Kline], basis: Basis) -> Option<KlineUpdate> {
        if klines.is_empty() {
            return None;
        }
        if self.basis() != basis {
            self.set_aggregation_basis(basis, false);
        }
        let index_snapshot = self.index_snapshot(klines);

        let report = match &mut self.data {
            PlotData::TimeBased(series) => series.insert_klines_report(klines),
            PlotData::TickBased(_) => {
                return Some(KlineUpdate {
                    scope: IndicatorUpdateScope::Full,
                    index_change: KlineIndexChange::None,
                });
            }
        }?;

        self.insert_time_index_entries(&report.inserted_timestamps);

        self.backfill_new_buckets(&report.inserted_timestamps);
        self.apply_trade_gaps();

        let scope = match report.ordered_change {
            crate::aggr::time::OrderedChange::Tail { from } => {
                let start = self.time_index(from).unwrap_or(0);
                self.update_footprint_pocs(start..self.point_count());
                IndicatorUpdateScope::From(start.saturating_sub(1))
            }
            crate::aggr::time::OrderedChange::Rebuild => {
                self.rebuild_footprint_pocs();
                IndicatorUpdateScope::Full
            }
        };
        self.trim_raw_to_retained_time();

        Some(KlineUpdate {
            scope,
            index_change: self.index_change_since(index_snapshot),
        })
    }

    /// Missing candle intervals within an aligned, half-open time range.
    pub fn missing_kline_ranges(&self, start: UnixMs, end: UnixMs) -> Vec<(UnixMs, UnixMs)> {
        let Basis::Time(timeframe) = self.basis() else {
            return Vec::new();
        };
        if start >= end {
            return Vec::new();
        }

        let indices = self.time_index_range(start, end.saturating_sub(1));
        let mut ranges = Vec::new();
        let mut cursor = start;
        for &time in &self.time_index[indices] {
            if cursor < time {
                ranges.push((cursor, time));
            }
            cursor = time.offset_by_timeframe(timeframe, 1).min(end);
        }
        if cursor < end {
            ranges.push((cursor, end));
        }
        ranges
    }

    pub fn missing_kline_range(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        match &self.data {
            PlotData::TimeBased(series) => series.missing_kline_range(earliest, latest),
            PlotData::TickBased(_) => None,
        }
    }

    pub fn update_latest_kline(&mut self, kline: &Kline, basis: Basis) -> Option<KlineUpdate> {
        if self.basis() != basis {
            self.set_aggregation_basis(basis, false);
        }
        let index_snapshot = self.index_snapshot(std::slice::from_ref(kline));
        let previous_kline = self.latest_point().map(|point| *point.kline);
        let previous_latest = previous_kline.map(|kline| kline.time);
        let previous_len = self.point_count();
        let mut inserted_new_bucket = false;

        let scope = match (&mut self.data, previous_latest) {
            (PlotData::TimeBased(series), None) => {
                let report = series.insert_klines_report(std::slice::from_ref(kline));
                inserted_new_bucket = report
                    .as_ref()
                    .is_some_and(|report| report.inserted_timestamps.contains(&kline.time));
                Some(IndicatorUpdateScope::From(0))
            }
            (PlotData::TimeBased(series), Some(latest)) if kline.time >= latest => {
                let report = series.insert_klines_report(std::slice::from_ref(kline));
                inserted_new_bucket = report
                    .as_ref()
                    .is_some_and(|report| report.inserted_timestamps.contains(&kline.time));
                Some(IndicatorUpdateScope::From(if kline.time > latest {
                    previous_len
                } else {
                    previous_len.saturating_sub(1)
                }))
            }
            (PlotData::TimeBased(series), Some(_)) => {
                let report = series.insert_klines_report(std::slice::from_ref(kline));
                inserted_new_bucket = report
                    .as_ref()
                    .is_some_and(|report| report.inserted_timestamps.contains(&kline.time));
                Some(IndicatorUpdateScope::Full)
            }
            (PlotData::TickBased(_), _) => None,
        }?;

        if inserted_new_bucket {
            self.insert_time_index_entries(std::slice::from_ref(&kline.time));
        }

        if inserted_new_bucket {
            self.backfill_new_buckets(std::slice::from_ref(&kline.time));
            self.apply_trade_gaps();
        }

        match previous_kline {
            Some(previous) if kline.time < previous.time => self.rebuild_footprint_pocs(),
            Some(previous) if kline.time == previous.time => {
                let step = self.tick_size();
                let previous_low = previous.low.round_to_step(step);
                let previous_high = previous.high.round_to_step(step);
                let low = kline.low.round_to_step(step);
                let high = kline.high.round_to_step(step);
                if low > previous_low || high < previous_high {
                    self.rebuild_footprint_pocs();
                } else if (low, high) != (previous_low, previous_high) {
                    self.update_footprint_pocs(previous_len.saturating_sub(1)..self.point_count());
                }
            }
            _ => self.update_footprint_pocs(previous_len..self.point_count()),
        }
        self.trim_raw_to_retained_time();

        Some(KlineUpdate {
            scope,
            index_change: self.index_change_since(index_snapshot),
        })
    }

    pub fn indicator_source_index_for_visual(&self, visual_index: usize) -> Option<usize> {
        (visual_index < self.point_count()).then_some(visual_index)
    }

    pub fn insert_tick_trades(&mut self, trades: &[Trade]) -> IndicatorUpdateScope {
        if !matches!(self.data, PlotData::TickBased(_)) {
            return IndicatorUpdateScope::From(self.point_count());
        }
        if trades.is_empty() {
            return IndicatorUpdateScope::From(self.point_count());
        }
        merge_trade_time_range(&mut self.trade_time_range, trades);
        self.append_raw_trades(trades);
        self.fold_big_trades_cache();
        self.recurring_profile_caches.clear();
        let (first_updated, previous_trades, evicted) = {
            let PlotData::TickBased(tick_aggr) = &mut self.data else {
                unreachable!("tick basis checked above");
            };
            let previous_bars = tick_aggr.datapoints.len();
            let previous_trades = tick_aggr.first_trade(previous_bars);
            let insert = tick_aggr.insert_trades(trades);
            let first_updated = insert.first_updated.unwrap_or(previous_bars);
            (first_updated, previous_trades, insert.evicted)
        };
        if evicted > 0 {
            self.vwap_moments.drop_front(evicted);
            self.rebuild_footprint_pocs();
            self.trim_raw_to_retained_bars();
        }
        let PlotData::TickBased(tick_aggr) = &self.data else {
            unreachable!("tick basis checked above");
        };
        self.vwap_moments.push_bars(
            tick_aggr,
            first_updated,
            previous_trades,
            trades,
            reported_qty_unit(self.ticker_info),
        );
        self.update_footprint_pocs(first_updated..self.point_count());
        self.apply_trade_gaps();
        if evicted > 0 {
            // Every bar index moved.
            return IndicatorUpdateScope::Full;
        }
        IndicatorUpdateScope::From(first_updated)
    }

    pub fn insert_time_trades(&mut self, trades: &[Trade]) -> IndicatorUpdateScope {
        if !matches!(self.data, PlotData::TimeBased(_)) {
            return IndicatorUpdateScope::From(self.point_count());
        }
        if trades.is_empty() {
            return IndicatorUpdateScope::From(self.point_count());
        }
        merge_trade_time_range(&mut self.trade_time_range, trades);
        self.append_raw_trades(trades);
        self.fold_big_trades_cache();
        let PlotData::TimeBased(series) = &mut self.data else {
            unreachable!("time basis checked above");
        };
        if let Some(cache) = &mut self.visible_profile_cache {
            cache.insert_trades(series, trades);
        }
        let interval = series.interval;
        for run in trades
            .chunk_by(|left, right| left.time.floor_to(interval) == right.time.floor_to(interval))
        {
            let rounded_time = run[0].time.floor_to(interval);
            if series.datapoints.contains_key(&rounded_time) {
                for trade in run {
                    self.vwap_moments.push_time(
                        rounded_time,
                        trade,
                        reported_qty_unit(self.ticker_info),
                    );
                }
            }
        }
        let report = series.insert_trades_existing_buckets_report(trades);
        if let Some(report) = &report {
            self.update_changed_footprint_pocs(&report.previous_poc_prices);
        }
        self.update_recurring_profile_caches(trades);
        self.apply_trade_gaps();
        self.trim_raw_to_retained_time();
        IndicatorUpdateScope::From(
            report
                .map(|report| self.first_bar_at_or_after(report.earliest_updated))
                .unwrap_or_else(|| self.point_count()),
        )
    }

    /// Records that trades are missing between the latest trade seen so far
    /// and `resumed_at`. Every footprint bar touching that range is flagged
    /// incomplete, including bars created later. Call before inserting the
    /// batch that follows the gap.
    pub fn mark_trade_gap(&mut self, resumed_at: UnixMs) {
        const MAX_TRADE_GAPS: usize = 64;

        let from = self
            .trade_time_range
            .map_or(resumed_at, |(_, latest)| latest.min(resumed_at));
        match self.trade_gaps.last_mut() {
            Some(last) if from <= last.1 && resumed_at >= last.0 => {
                *last = (last.0.min(from), last.1.max(resumed_at));
            }
            _ => self.trade_gaps.push((from, resumed_at)),
        }
        // Folding the two oldest ranges together only over-reports gaps.
        if self.trade_gaps.len() > MAX_TRADE_GAPS {
            let (first_from, _) = self.trade_gaps.remove(0);
            self.trade_gaps[0].0 = first_from;
        }
        self.apply_trade_gaps();
    }

    fn apply_trade_gaps(&mut self) {
        if self.trade_gaps.is_empty() {
            return;
        }
        match &mut self.data {
            PlotData::TimeBased(series) => {
                let interval = series.interval;
                for &(from, to) in &self.trade_gaps {
                    let start = from.floor_to(interval);
                    for point in series.datapoints.range_mut(start..=to).map(|(_, p)| p) {
                        point.footprint.mark_gapped();
                    }
                }
            }
            PlotData::TickBased(series) => {
                let rule = series.rule;
                let min_tick = self.ticker_info.min_ticksize.into();
                for &(from, to) in &self.trade_gaps {
                    for bar in series.datapoints.iter_mut().rev() {
                        let end = bar.footprint.last_trade_t().unwrap_or(bar.kline.time);
                        if end < from {
                            break;
                        }
                        // A bar that filled up before the gap lost nothing.
                        if bar.kline.time <= to && !(end <= from && bar.is_full(rule, min_tick)) {
                            bar.footprint.mark_gapped();
                        }
                    }
                }
            }
        }
    }

    pub fn set_tick_size(&mut self, tick_size: PriceStep) {
        if self.tick_size() == tick_size {
            return;
        }
        match &mut self.data {
            PlotData::TimeBased(series) => series.change_tick_size(tick_size),
            PlotData::TickBased(series) => series.change_tick_size(tick_size),
        }
        self.rebuild_footprint_pocs();
        self.apply_trade_gaps();
        self.visible_profile_cache = None;
    }

    pub fn configure_recurring_profile_intervals(
        &mut self,
        periods: &[(ProfilePeriod, PriceStep)],
    ) {
        let mut desired = BTreeMap::<ProfilePeriod, BTreeSet<PriceStep>>::new();
        for &(period, step) in periods {
            desired.entry(period).or_default().insert(step);
        }
        self.recurring_profile_caches
            .retain(|period, _| desired.contains_key(period));
        for (period, steps) in desired {
            if !self.recurring_profile_caches.contains_key(&period) {
                let cache = self.build_recurring_profile_cache(period);
                self.recurring_profile_caches.insert(period, cache);
            }
            self.recurring_profile_caches
                .get_mut(&period)
                .expect("recurring source initialized")
                .configure_steps(&steps);
        }
    }

    pub fn stacked_imbalance_zones(
        &self,
        index: usize,
        config: &StackedImbalanceConfig,
    ) -> Vec<StackedImbalanceZone> {
        let base_step = self.ticker_info.tick_step();
        self.stacked_imbalance_zones_at_step(index, base_step, config)
    }

    pub fn stacked_imbalance_zones_at_step(
        &self,
        index: usize,
        step: PriceStep,
        config: &StackedImbalanceConfig,
    ) -> Vec<StackedImbalanceZone> {
        self.point_at(index)
            .map(|point| point.stacked_imbalance_zones(step, config))
            .unwrap_or_default()
    }

    pub fn footprint_poc_lines(&self, earliest: UnixMs, latest: UnixMs) -> Vec<FootprintPocLine> {
        if earliest > latest {
            return Vec::new();
        }
        let tick_basis = !self.basis().is_time();
        self.points()
            .filter_map(|point| {
                let start = if tick_basis {
                    UnixMs::new(point.index as u64)
                } else {
                    point.kline.time
                };
                let poc = point.footprint.poc?;
                let end = match poc.status {
                    NPoc::None | NPoc::Naked => NAKED_POC_LINE_END,
                    NPoc::Filled {
                        at: PocFillAt::Time(time),
                    } => time,
                    NPoc::Filled {
                        at: PocFillAt::TickBar(index),
                    } => UnixMs::new(index as u64),
                };
                (start <= latest && end >= earliest).then_some(FootprintPocLine { start, poc })
            })
            .collect()
    }

    fn footprint_mut(&mut self, index: usize) -> &mut KlineTrades {
        match &mut self.data {
            PlotData::TimeBased(series) => {
                &mut series
                    .datapoints
                    .get_mut(&self.time_index[index])
                    .expect("time index refers to an existing candle")
                    .footprint
            }
            PlotData::TickBased(series) => &mut series.datapoints[index].footprint,
        }
    }

    fn register_footprint_poc(&mut self, index: usize) {
        let Some(poc) = self.footprint_mut(index).poc.as_mut() else {
            return;
        };
        if poc.status != NPoc::None {
            return;
        }
        poc.status = NPoc::Naked;
        let price = poc.price;
        self.naked_pocs.insert(price, index);
    }

    fn update_changed_footprint_pocs(&mut self, previous_prices: &BTreeMap<UnixMs, Option<Price>>) {
        let Some((&first, _)) = previous_prices.first_key_value() else {
            return;
        };
        let start = self.time_index(first).expect("changed POC candle exists");
        let mut end = start;
        // Keep unrelated POCs out of the historical scan, including those born later.
        let mut unaffected = std::mem::take(&mut self.naked_pocs);
        for (&time, &previous_price) in previous_prices {
            let index = self.time_index(time).expect("changed POC candle exists");
            end = index + 1;
            if let Some(price) = previous_price {
                unaffected.remove(price, &index);
            }
        }
        self.update_footprint_pocs(start..end);
        unaffected.extend(std::mem::take(&mut self.naked_pocs));
        self.naked_pocs = unaffected;
    }

    fn update_footprint_pocs(&mut self, activation_range: Range<usize>) {
        let count = self.point_count();
        if activation_range.start >= count {
            return;
        }
        let step = self.tick_size();
        if let Some(previous) = activation_range.start.checked_sub(1) {
            self.register_footprint_poc(previous);
        }
        for index in activation_range.start..count {
            let bar = *self.point_at(index).expect("POC candle exists").kline;
            let at = match self.basis() {
                Basis::Time(_) => PocFillAt::Time(bar.time),
                Basis::Tick(_) | Basis::Bar(_) => PocFillAt::TickBar(index),
            };
            for touched in self
                .naked_pocs
                .take_touched(bar.low.round_to_step(step), bar.high.round_to_step(step))
            {
                self.footprint_mut(touched)
                    .set_poc_status(NPoc::Filled { at });
            }
            // Only a subsequent candle can touch this candle's POC.
            if index < activation_range.end && index + 1 < count {
                self.register_footprint_poc(index);
            }
            if index + 1 >= activation_range.end && self.naked_pocs.is_empty() {
                break;
            }
        }
    }

    fn rebuild_footprint_pocs(&mut self) {
        self.naked_pocs.clear();
        match &mut self.data {
            PlotData::TimeBased(series) => {
                for point in series.datapoints.values_mut() {
                    point.set_poc_status(NPoc::None);
                }
            }
            PlotData::TickBased(series) => {
                for point in &mut series.datapoints {
                    point.set_poc_status(NPoc::None);
                }
            }
        }
        self.update_footprint_pocs(0..self.point_count());
    }

    fn clear_profile_caches(&mut self) {
        self.recurring_profile_caches.clear();
        self.visible_profile_cache = None;
    }

    fn insert_time_index_entries(&mut self, timestamps: &[UnixMs]) {
        let Some(&first_timestamp) = timestamps.first() else {
            return;
        };
        if self
            .time_index
            .last()
            .is_none_or(|last| first_timestamp > *last)
        {
            self.time_index.extend_from_slice(timestamps);
            return;
        }

        let existing = std::mem::take(&mut self.time_index);
        self.time_index = merge_sorted_time_index(&existing, timestamps);
    }

    fn update_recurring_profile_caches(&mut self, trades: &[Trade]) {
        if trades.is_empty() {
            return;
        }

        for cache in self.recurring_profile_caches.values_mut() {
            cache.insert_trades(trades);
        }
    }

    fn build_recurring_profile_cache(&self, period: ProfilePeriod) -> RecurringProfileCache {
        let mut cache = RecurringProfileCache::new(period);
        cache.insert_trades(&self.raw_trades);
        cache
    }

    pub fn trade_time_range(&self) -> Option<(UnixMs, UnixMs)> {
        self.trade_time_range
    }

    fn append_raw_trades(&mut self, trades: &[Trade]) {
        let start = self.raw_trades.len();
        self.raw_trades.extend_from_slice(trades);
        if matches!(self.data, PlotData::TickBased(_)) {
            return;
        }
        self.extend_raw_trade_runs(start);
    }

    /// Drops raw trades older than the first retained bar (tick basis), so
    /// `raw_trades` and the ordinals of the bars stay in step.
    fn trim_raw_to_retained_bars(&mut self) {
        let PlotData::TickBased(bars) = &self.data else {
            return;
        };
        let keep = bars.retained_first_trade();
        let drop = keep
            .saturating_sub(self.raw_base)
            .min(self.raw_trades.len());
        if drop == 0 {
            return;
        }
        self.raw_trades.drain(..drop);
        self.raw_base += drop;
        if let Some(cache) = self.big_trades_cache.as_mut() {
            cache.drop_before(self.raw_base, drop);
        }
    }

    /// Time basis: once the series is at its bar limit, drops raw trades older
    /// than the first retained bucket. Earlier trades may be loaded ahead of
    /// their candles, so the trim waits for the limit.
    fn trim_raw_to_retained_time(&mut self) {
        let PlotData::TimeBased(series) = &self.data else {
            return;
        };
        if series.datapoints.len() < series.max_history() {
            return;
        }
        let Some(first) = series.first_time() else {
            return;
        };
        // Each trim walks every raw trade, so it runs once per 10 percent of the
        // bars, as for tick bars.
        let margin = series
            .interval
            .to_milliseconds()
            .saturating_mul(series.max_history() as u64 / 10);
        if self.raw_trades.is_empty()
            || self
                .raw_floor
                .is_some_and(|floor| first <= floor.saturating_add(margin))
        {
            return;
        }
        let before = self.raw_trades.len();
        self.raw_trades.retain(|trade| trade.time >= first);
        let dropped = before - self.raw_trades.len();
        self.raw_floor = Some(first);
        if dropped == 0 {
            return;
        }
        self.raw_base += dropped;
        self.raw_trade_runs.clear();
        self.extend_raw_trade_runs(0);
        if let Some(cache) = self.big_trades_cache.as_mut() {
            cache.drop_before_time(first, dropped);
        }
    }

    fn extend_raw_trade_runs(&mut self, start: usize) {
        for index in start..self.raw_trades.len() {
            if let Some(run) = self.raw_trade_runs.last_mut()
                && self.raw_trades[index].time >= self.raw_trades[index - 1].time
            {
                run.end = index + 1;
            } else {
                self.raw_trade_runs.push(index..index + 1);
            }
        }
    }

    fn backfill_new_buckets(&mut self, newborn: &[UnixMs]) {
        let Some((&earliest, &latest)) = newborn.iter().min().zip(newborn.iter().max()) else {
            return;
        };
        let PlotData::TimeBased(series) = &mut self.data else {
            return;
        };
        let interval = series.interval;
        let trades = self.raw_trade_runs.iter().flat_map(|run| {
            let trades = &self.raw_trades[run.clone()];
            let start = trades.partition_point(|trade| trade.time.floor_to(interval) < earliest);
            let end = trades.partition_point(|trade| trade.time.floor_to(interval) <= latest);
            trades[start..end].iter()
        });
        series.backfill_new_buckets(trades, newborn);
        if !self.raw_trade_runs.is_empty() {
            let newborn_times: FxHashSet<UnixMs> = newborn.iter().copied().collect();
            for run in &self.raw_trade_runs {
                let trades = &self.raw_trades[run.clone()];
                let start =
                    trades.partition_point(|trade| trade.time.floor_to(interval) < earliest);
                let end = trades.partition_point(|trade| trade.time.floor_to(interval) <= latest);
                for trade in &trades[start..end] {
                    let rounded_time = trade.time.floor_to(interval);
                    if newborn_times.contains(&rounded_time)
                        && series.datapoints.contains_key(&rounded_time)
                    {
                        self.vwap_moments.push_time(
                            rounded_time,
                            trade,
                            reported_qty_unit(self.ticker_info),
                        );
                    }
                }
            }
        }
        if let Some(cache) = &mut self.visible_profile_cache {
            cache.insert_buckets(series, newborn);
        }
    }

    /// Rebuilds the big-trade cache for `threshold`, or drops it when no study needs it.
    /// Linear in `raw_trades`, which is the cost the caller opts into off the live path.
    pub fn configure_big_trades(&mut self, setup: Option<BigTradesSetup>) {
        let Some(setup) = setup else {
            self.big_trades_cache = None;
            return;
        };
        if self
            .big_trades_cache
            .as_ref()
            .is_some_and(|cache| cache.matches(setup))
        {
            return;
        }
        self.big_trades_cache = Some(BigTradesCache::new(
            setup,
            &self.raw_trades,
            self.raw_base,
            &self.ticker_info,
            self.basis(),
        ));
    }

    /// Learning progress of the automatic bubble limit, when the cache uses one.
    pub fn big_trades_auto_status(&self) -> Option<AutoStatus> {
        self.big_trades_cache.as_ref()?.auto_status()
    }

    /// Requires a time-based series; tick-series entries follow trade arrival order.
    pub fn big_trades_in_time_range(&self, start: UnixMs, end: UnixMs) -> &[BigTradeEntry] {
        if start > end {
            return &[];
        }
        self.big_trades_cache
            .as_ref()
            .map_or(&[], |cache| cache.in_time_range(start, end))
    }

    /// Whether the trade-built bar at `index` has met its closing rule.
    pub fn trade_bar_is_full(&self, index: usize) -> bool {
        matches!(&self.data, PlotData::TickBased(bars) if bars.is_bar_full(index))
    }

    /// Arrival ordinal of the first trade in a trade-built bar.
    pub fn trade_bar_first_trade(&self, index: usize) -> usize {
        match &self.data {
            PlotData::TimeBased(_) => 0,
            PlotData::TickBased(bars) => bars.first_trade(index),
        }
    }

    /// Trade-built bar holding the trade with this arrival ordinal.
    pub fn trade_bar_of_trade(&self, ordinal: usize) -> usize {
        match &self.data {
            PlotData::TimeBased(_) => 0,
            PlotData::TickBased(bars) => bars.bar_of_trade(ordinal),
        }
    }

    pub fn big_trades_in_index_range(&self, lo: usize, hi: usize) -> &[BigTradeEntry] {
        if lo >= hi {
            return &[];
        }
        self.big_trades_cache
            .as_ref()
            .map_or(&[], |cache| cache.in_index_range(lo, hi))
    }

    fn fold_big_trades_cache(&mut self) {
        let basis = self.basis();
        let Self {
            raw_trades,
            raw_base,
            ticker_info,
            big_trades_cache,
            ..
        } = self;
        if let Some(cache) = big_trades_cache {
            cache.fold(raw_trades, *raw_base, ticker_info, basis);
        }
    }

    fn reset_big_trades_cache(&mut self) {
        if let Some(cache) = self.big_trades_cache.as_mut() {
            cache.clear();
        }
    }

    /// Rebuilds the big-trade entries from every raw trade, with ordinals from 0.
    fn refold_big_trades_cache(&mut self) {
        let basis = self.basis();
        let Self {
            raw_trades,
            ticker_info,
            big_trades_cache,
            ..
        } = self;
        if let Some(cache) = big_trades_cache {
            cache.clear();
            cache.fold(raw_trades, 0, ticker_info, basis);
        }
    }

    /// Retained trades in arrival order. Position `i` has ordinal
    /// `raw_trade_base() + i`.
    pub fn raw_trades(&self) -> &[Trade] {
        &self.raw_trades
    }

    /// Number of trades trimmed so far. On trade-built bars this is the arrival
    /// ordinal of `raw_trades()[0]`.
    pub fn raw_trade_base(&self) -> usize {
        self.raw_base
    }

    pub fn suggest_trade_fetch_range(
        &self,
        visible_earliest: UnixMs,
        visible_latest: UnixMs,
    ) -> Option<(UnixMs, UnixMs)> {
        match &self.data {
            PlotData::TimeBased(series) => {
                series.suggest_trade_fetch_range(visible_earliest, visible_latest)
            }
            PlotData::TickBased(_) => None,
        }
    }

    pub fn prepare_trade_price_distribution(
        &mut self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
    ) {
        if earliest > latest {
            self.visible_profile_cache = None;
            return;
        }
        if let PlotData::TimeBased(series) = &self.data {
            let cached = &mut self.visible_profile_cache;
            if cached
                .as_ref()
                .is_none_or(|cache| cache.price_step != tick_size)
            {
                let mut cache = VisibleTradeProfileCache::new(earliest, latest, tick_size);
                cache.apply_range(series, earliest, latest, 1);
                *cached = Some(cache);
            }
            let cache = cached.as_mut().expect("visible profile cache initialized");
            cache.move_range(series, earliest, latest);
            cache.distribution();
        }
    }

    pub fn trade_price_distribution(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
    ) -> Option<Arc<ProfileDistribution>> {
        if earliest > latest {
            return None;
        }
        if let Some(cache) = &self.visible_profile_cache
            && (cache.earliest, cache.latest, cache.price_step) == (earliest, latest, tick_size)
            && (cache.snapshot.is_some() || cache.rows.is_empty())
        {
            return cache.snapshot.clone();
        }

        self.calculate_trade_price_distribution(earliest, latest, tick_size)
            .map(Arc::new)
    }

    fn calculate_trade_price_distribution(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
    ) -> Option<ProfileDistribution> {
        let mut profile = ProfileAccumulator::new(tick_size);

        let tick_basis = !self.basis().is_time();
        for point in self.points() {
            let in_range = if tick_basis {
                let index = point.index as u64;
                index >= earliest.as_u64() && index <= latest.as_u64()
            } else {
                point.kline.time >= earliest && point.kline.time <= latest
            };
            if in_range {
                for (&price, group) in &point.footprint.trades {
                    profile.add_volume(
                        price.floor_to_step(tick_size),
                        group.buy_qty,
                        group.sell_qty,
                    );
                }
            }
        }

        profile.finish()
    }

    pub fn recurring_trade_price_distributions(
        &self,
        period: ProfilePeriod,
        tick_size: PriceStep,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Vec<AnchoredProfileDistribution> {
        self.recurring_profile_caches
            .get(&period)
            .and_then(|cache| cache.projections.get(&tick_size))
            .map(|projection| projection.visible_profiles(earliest, latest))
            .unwrap_or_default()
    }

    fn scoped_profile_timeframe(&self, bars: &[Kline]) -> Option<Timeframe> {
        match self.basis() {
            Basis::Time(timeframe) => Some(timeframe),
            Basis::Tick(_) | Basis::Bar(_) => infer_bar_timeframe(bars),
        }
    }

    pub fn viewport_volume_profile(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
        value_area_percent: u8,
        now: UnixMs,
    ) -> Option<ScopedVolumeProfile> {
        if earliest >= latest {
            return None;
        }
        let bars = self.klines_in_range(earliest, latest);
        let source_timeframe = self.scoped_profile_timeframe(&bars)?;
        kline_viewport_volume_profile(
            &bars,
            earliest,
            latest,
            source_timeframe,
            tick_size,
            value_area_percent,
            now,
        )
    }

    pub fn session_volume_profile(
        &self,
        anchor: VolumeProfileAnchor,
        session_start: UnixMs,
        tick_size: PriceStep,
        value_area_percent: u8,
        now: UnixMs,
    ) -> Option<ScopedVolumeProfile> {
        let start = anchor.floor(session_start);
        let end = anchor.offset(start, 1);
        if start >= end {
            return None;
        }
        let bars = self.klines_in_range(start, end);
        let source_timeframe = self.scoped_profile_timeframe(&bars)?;
        kline_session_volume_profile(
            &bars,
            anchor,
            session_start,
            source_timeframe,
            tick_size,
            value_area_percent,
            now,
        )
    }

    pub fn session_volume_profiles(
        &self,
        anchor: VolumeProfileAnchor,
        earliest: UnixMs,
        latest: UnixMs,
        tick_size: PriceStep,
        value_area_percent: u8,
        now: UnixMs,
    ) -> Vec<ScopedVolumeProfile> {
        if earliest >= latest {
            return Vec::new();
        }
        let range_start = anchor.floor(earliest);
        let last_anchor_start = anchor.floor(latest.saturating_sub(1));
        let range_end = anchor.offset(last_anchor_start, 1);
        if range_start >= range_end {
            return Vec::new();
        }
        let bars = self.klines_in_range(range_start, range_end);
        let Some(source_timeframe) = self.scoped_profile_timeframe(&bars) else {
            return Vec::new();
        };
        kline_session_volume_profiles(
            &bars,
            anchor,
            earliest,
            latest,
            source_timeframe,
            tick_size,
            value_area_percent,
            now,
        )
    }

    pub fn insert_open_interest(&mut self, series: &OpenInterestSeries) {
        self.open_interest
            .get_or_insert_with(OpenInterestSeries::default)
            .merge(series);
    }

    pub fn open_interest_range(&self) -> Option<(UnixMs, UnixMs)> {
        self.open_interest.as_ref()?.covered_range()
    }

    pub fn open_interest(&self) -> Option<&OpenInterestSeries> {
        self.open_interest.as_ref()
    }

    fn first_bar_at_or_after(&self, time: UnixMs) -> usize {
        self.time_index
            .partition_point(|candidate| *candidate < time)
    }

    fn time_index(&self, time: UnixMs) -> Option<usize> {
        self.time_index.binary_search(&time).ok()
    }
}

/// Per-bar trade moments (`W = Σq`, `S1 = Σp·q`, `S2 = Σp²·q` in `f64`)
/// accumulated incrementally from exact incoming trades rather than
/// step-rounded footprint buckets, so `indicator_chart_frame` stays O(1) and
/// moments do not shift when the footprint display step is regrouped.
#[derive(Debug, Clone, Copy, Default)]
struct BarVwapMoments {
    w: f64,
    s1: f64,
    s2: f64,
    incomplete: bool,
}

impl BarVwapMoments {
    /// Weights each trade by its base-asset quantity, so the VWAP matches
    /// `Σ(p·q_base) / Σq_base` whichever unit the feed reports `qty` in.
    /// A quote-valued trade at a non-positive price has no base quantity.
    fn push(&mut self, trade: &Trade, unit: SizeUnit) {
        if trade.qty.units < 0 {
            self.incomplete = true;
            return;
        }
        let Some(q) = base_amount(trade.qty, trade.price, unit) else {
            return;
        };
        if q.is_nan() || q <= 0.0 {
            return;
        }
        let p = trade.price.to_f64();
        let next_w = self.w + q;
        let next_s1 = self.s1 + p * q;
        let next_s2 = self.s2 + p * p * q;
        if next_w.is_finite() && next_s1.is_finite() && next_s2.is_finite() {
            self.w = next_w;
            self.s1 = next_s1;
            self.s2 = next_s2;
        } else {
            self.incomplete = true;
        }
    }
}

#[derive(Debug, Clone)]
enum VwapMomentsCache {
    Time(FxHashMap<UnixMs, BarVwapMoments>),
    Tick(Vec<BarVwapMoments>),
}

impl VwapMomentsCache {
    fn for_data(data: &PlotData<KlineDataPoint>, raw_trades: &[Trade], unit: SizeUnit) -> Self {
        match data {
            PlotData::TimeBased(_) => Self::Time(FxHashMap::default()),
            PlotData::TickBased(bars) => {
                let mut cache = Self::Tick(Vec::new());
                cache.push_bars(bars, 0, 0, raw_trades, unit);
                cache
            }
        }
    }

    fn push_time(&mut self, time: UnixMs, trade: &Trade, unit: SizeUnit) {
        if let Self::Time(map) = self {
            map.entry(time).or_default().push(trade, unit);
        }
    }

    /// Drops the moments of the `n` oldest bars, matching bars evicted from the front.
    fn drop_front(&mut self, n: usize) {
        if let Self::Tick(moments) = self {
            moments.drain(..n.min(moments.len()));
        }
    }

    /// Folds `trades`, whose first has arrival ordinal `start`, into the bars
    /// the aggregator put them in.
    fn push_bars(
        &mut self,
        bars: &TickAggr,
        first_bar: usize,
        start: usize,
        trades: &[Trade],
        unit: SizeUnit,
    ) {
        let Self::Tick(moments) = self else {
            return;
        };
        debug_assert!((0..bars.datapoints.len()).all(|i| {
            bars.first_trade(i + 1) == bars.first_trade(i) + bars.datapoints[i].tick_count
        }));
        moments.resize_with(bars.datapoints.len(), BarVwapMoments::default);
        for (index, bar) in moments.iter_mut().enumerate().skip(first_bar) {
            let from = bars.first_trade(index).saturating_sub(start);
            let to = bars.first_trade(index + 1).saturating_sub(start);
            for trade in trades.get(from..to).unwrap_or_default() {
                bar.push(trade, unit);
            }
        }
    }
}

/// Computes per-bar trade-weighted VWAP and population 1-sigma bands from
/// cached exact-trade moments (`W = Σq`, `S1 = Σp·q`, `S2 = Σp²·q` in `f64`).
///
/// This helper computes the per-bar anchor only; the separate venue-session
/// anchor (`session_vwap_moments`) sums the same moments over the current
/// venue session and reuses this band math. Returns
/// `(None, None, None, false, false)` when `W == 0` or trade data is
/// disabled. Incomplete bars keep numeric `vwap` when `W > 0` and suppress
/// `vwap_upper`/`vwap_lower` to `None` with `vwap_incomplete = true`.
fn bar_trade_vwap_moments(
    moments: Option<BarVwapMoments>,
    summary: Option<BarDeltaSummary>,
) -> (Option<f64>, Option<f64>, Option<f64>, bool, bool) {
    let Some(moments) = moments else {
        return (None, None, None, false, false);
    };
    if !(moments.w > 0.0
        && moments.w.is_finite()
        && moments.s1.is_finite()
        && moments.s2.is_finite())
    {
        return (None, None, None, false, false);
    }
    let vwap = moments.s1 / moments.w;
    if !vwap.is_finite() {
        return (None, None, None, false, false);
    }
    let mut incomplete = moments.incomplete || summary.is_some_and(|s| s.incomplete);
    let (vwap_upper, vwap_lower) = if incomplete {
        (None, None)
    } else {
        let var = (moments.s2 / moments.w - vwap * vwap).max(0.0);
        let sigma = var.sqrt();
        if sigma.is_finite() {
            (Some(vwap + sigma), Some(vwap - sigma))
        } else {
            incomplete = true;
            (None, None)
        }
    };
    (Some(vwap), vwap_upper, vwap_lower, incomplete, true)
}

fn merge_sorted_time_index(existing: &[UnixMs], timestamps: &[UnixMs]) -> Vec<UnixMs> {
    let mut merged = Vec::with_capacity(existing.len().saturating_add(timestamps.len()));
    let mut existing_index = 0;
    let mut timestamp_index = 0;

    while existing_index < existing.len() || timestamp_index < timestamps.len() {
        let next = match (
            existing.get(existing_index),
            timestamps.get(timestamp_index),
        ) {
            (Some(existing), Some(timestamp)) if existing <= timestamp => {
                existing_index += 1;
                *existing
            }
            (Some(_), Some(timestamp)) => {
                timestamp_index += 1;
                *timestamp
            }
            (Some(existing), None) => {
                existing_index += 1;
                *existing
            }
            (None, Some(timestamp)) => {
                timestamp_index += 1;
                *timestamp
            }
            (None, None) => break,
        };
        if merged.last().copied() != Some(next) {
            merged.push(next);
        }
    }

    merged
}

/// Unit of the quantities the adapters report for `ticker_info`.
fn reported_qty_unit(ticker_info: TickerInfo) -> SizeUnit {
    // Adapters report inverse perpetuals in quote value whatever the setting.
    if ticker_info.market_type() == MarketKind::InversePerps {
        SizeUnit::Quote
    } else {
        volume_size_unit()
    }
}

fn empty_plot_data_with_trades(
    basis: Basis,
    tick_size: PriceStep,
    ticker_info: TickerInfo,
    raw_trades: &[Trade],
) -> PlotData<KlineDataPoint> {
    let trade_built = |rule: BarRule| {
        let unit = reported_qty_unit(ticker_info);
        PlotData::TickBased(TickAggr::new(
            rule,
            tick_size,
            ticker_info.tick_step(),
            unit,
            raw_trades,
        ))
    };
    match basis {
        Basis::Time(interval) => {
            PlotData::TimeBased(TimeSeries::<KlineDataPoint>::new(interval, tick_size, &[]))
        }
        Basis::Tick(count) => trade_built(count.into()),
        Basis::Bar(size) => trade_built(size.into()),
    }
}

fn infer_bar_timeframe(bars: &[Kline]) -> Option<Timeframe> {
    let mut times = BTreeSet::new();
    for bar in bars {
        times.insert(bar.time);
    }
    let mut iter = times.into_iter();
    let mut prev = iter.next()?;
    let mut min_spacing_ms: Option<u64> = None;
    for time in iter {
        let diff = time.as_u64().saturating_sub(prev.as_u64());
        if diff > 0 {
            min_spacing_ms = Some(min_spacing_ms.map_or(diff, |current| current.min(diff)));
        }
        prev = time;
    }
    Timeframe::try_from(min_spacing_ms?).ok()
}

fn calculate_trade_time_range(trades: &[Trade]) -> Option<(UnixMs, UnixMs)> {
    trades
        .iter()
        .map(|trade| trade.time)
        .fold(None, |range, time| {
            Some(match range {
                Some((min, max)) => (min.min(time), max.max(time)),
                None => (time, time),
            })
        })
}

fn merge_trade_time_range(range: &mut Option<(UnixMs, UnixMs)>, trades: &[Trade]) {
    let Some((batch_min, batch_max)) =
        trades
            .iter()
            .map(|trade| trade.time)
            .fold(None::<(UnixMs, UnixMs)>, |range, time| {
                Some(match range {
                    Some((min, max)) => (min.min(time), max.max(time)),
                    None => (time, time),
                })
            })
    else {
        return;
    };
    *range = Some(match *range {
        Some((min, max)) => (min.min(batch_min), max.max(batch_max)),
        None => (batch_min, batch_max),
    });
}

pub struct KlineWindows<'a> {
    pub series: &'a [KlineSeries],
    pub windows: &'a [BarUnitWindow],
    pub axis: XAxis,
}

impl KlineWindows<'_> {
    pub fn for_each_point(
        &self,
        min_x_unit: i64,
        max_x_unit: i64,
        mut f: impl FnMut(usize, usize, &KlineSeries, i64, KlineSeriesPoint<'_>),
    ) {
        for (series_index, series) in self.series.iter().enumerate() {
            let Some(units) = self.windows.get(series_index) else {
                continue;
            };
            let range = units.index_range(min_x_unit, max_x_unit);
            let (start, end) = (range.start, range.end);
            let end = end.min(series.point_count().saturating_sub(units.start_index()));
            if start >= end {
                continue;
            }

            let time_range = match self.axis {
                XAxis::Time { .. } => self
                    .axis
                    .bucket_start(units.values()[start])
                    .zip(self.axis.bucket_end(units.values()[end - 1])),
                XAxis::Tick { .. } => None,
            };
            let global_range = units.global_range(start..end);
            series.for_each_point_in_range(global_range, time_range, |point| {
                let Some(local_index) = point.index.checked_sub(units.start_index()) else {
                    return;
                };
                if (start..end).contains(&local_index) {
                    f(
                        series_index,
                        point.index,
                        series,
                        units.values()[local_index],
                        point,
                    );
                }
            });
        }
    }

    pub fn unit_at_index(&self, series_index: usize, point_index: usize) -> Option<i64> {
        let series = self.series.get(series_index)?;
        if point_index >= series.point_count() {
            return None;
        }
        self.windows
            .get(series_index)
            .and_then(|units| units.unit_at_global_index(point_index))
            .or_else(|| series.bar_unit_at_index(self.axis, point_index))
    }

    pub fn for_each_output(
        &self,
        min: i64,
        max: i64,
        offset: i64,
        mut f: impl FnMut(&KlineSeries, usize, i64),
    ) {
        let Some(series) = self.series.first() else {
            return;
        };
        let Some(units) = self.windows.first() else {
            return;
        };
        let end = series
            .point_count()
            .saturating_sub(units.start_index())
            .min(units.values().len());
        for local_index in units.output_range(self.axis, min, max, offset, end) {
            let Some(index) = units.global_index(local_index) else {
                continue;
            };
            f(
                series,
                index,
                self.axis.output_unit(units.values()[local_index], offset),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{Ticker, Volume, adapter::Exchange, unit::MinTicksize};

    fn fixed_setup(threshold: u64) -> BigTradesSetup {
        BigTradesSetup {
            cluster: crate::chart::kline::ClusterSettings::defaults(),
            mode: crate::chart::kline::ThresholdMode::Fixed,
            fixed: threshold,
        }
    }

    /// Tick series of 5-trade bars whose history is capped at `cap` bars.
    fn capped_tick_series(cap: usize) -> KlineSeries {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let mut series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            Basis::Tick(crate::aggr::TickCount(5)),
            ticker_info.tick_step(),
        );
        let unit = reported_qty_unit(ticker_info);
        series.data = PlotData::TickBased(
            TickAggr::new(
                crate::aggr::TickCount(5),
                ticker_info.tick_step(),
                ticker_info.tick_step(),
                unit,
                &[],
            )
            .with_max_history(cap),
        );
        series.vwap_moments = VwapMomentsCache::for_data(&series.data, &[], unit);
        series
    }

    fn capped_tape(count: u64) -> Vec<Trade> {
        (0..count)
            .map(|i| {
                Trade::native(
                    UnixMs::new(1_000 + i),
                    i % 3 == 0,
                    Price::from_f64(100.0 + (i % 7) as f64),
                    Qty::from_f64(1.0 + (i % 4) as f64),
                )
            })
            .collect()
    }

    #[test]
    fn dropped_tick_bars_rebuild_indicators_and_the_trade_tpo() {
        use crate::chart::kline::{TpoBoundaryEdits, TpoProfileSettings, TradeTpoCache};

        let mut series = capped_tick_series(3);
        let tape = capped_tape(60);
        assert_eq!(
            series.insert_tick_trades(&tape[..15]),
            IndicatorUpdateScope::From(0)
        );
        let settings = TpoProfileSettings {
            anchor: crate::chart::kline::TpoAnchor::default(),
            letter_period: Timeframe::M30,
            price_step: series.tick_size(),
            value_area_percent: 70,
        };
        let mut tpo = TradeTpoCache::new(
            series.raw_trades(),
            series.raw_trade_base(),
            settings,
            TpoBoundaryEdits::default(),
        )
        .unwrap();
        assert!(tpo.sync(series.raw_trades(), series.raw_trade_base()));

        assert_eq!(
            series.insert_tick_trades(&tape[15..20]),
            IndicatorUpdateScope::Full
        );
        assert_eq!(series.raw_trades().len(), 15);
        assert!(!tpo.sync(series.raw_trades(), series.raw_trade_base()));
    }

    #[test]
    fn capped_tick_series_keeps_moments_and_raw_trades_on_their_bars() {
        let mut series = capped_tick_series(3);
        let tape = capped_tape(5_000);
        for (batch, chunk) in tape.chunks(37).enumerate() {
            series.insert_tick_trades(chunk);
            let fed = tape.len().min((batch + 1) * 37);
            let PlotData::TickBased(bars) = &series.data else {
                panic!("trade-built series");
            };
            assert!(bars.datapoints.len() <= 3);
            assert_eq!(series.raw_trade_base() + series.raw_trades().len(), fed);
            let VwapMomentsCache::Tick(moments) = &series.vwap_moments else {
                panic!("trade-built series");
            };
            assert_eq!(moments.len(), bars.datapoints.len(), "batch {batch}");
            for (index, bar) in bars.datapoints.iter().enumerate() {
                let first = bars.first_trade(index);
                let own = &tape[first..first + bar.tick_count];
                let base = |trade: &Trade| match reported_qty_unit(series.ticker_info) {
                    SizeUnit::Base => trade.qty.to_f64(),
                    SizeUnit::Quote => trade.qty.to_f64() / trade.price.to_f64(),
                };
                let w: f64 = own.iter().map(base).sum();
                let s1: f64 = own
                    .iter()
                    .map(|trade| trade.price.to_f64() * base(trade))
                    .sum();
                assert!(
                    (moments[index].w - w).abs() < 1e-6,
                    "batch {batch} bar {index}"
                );
                assert!(
                    (moments[index].s1 - s1).abs() < 1e-6 * s1.max(1.0),
                    "batch {batch} bar {index}"
                );
            }
        }
    }

    #[test]
    fn long_tick_runs_keep_raw_trades_bounded_by_the_retained_bars() {
        let mut series = capped_tick_series(100);
        let tape = capped_tape(20_000);
        for chunk in tape.chunks(1_000) {
            series.insert_tick_trades(chunk);
        }
        let PlotData::TickBased(bars) = &series.data else {
            panic!("trade-built series");
        };
        assert!(bars.datapoints.len() <= 110);
        assert!(series.raw_trades().len() <= 110 * 5);
        assert_eq!(
            series.raw_trade_base() + series.raw_trades().len(),
            tape.len()
        );
        assert_eq!(series.raw_trade_base(), bars.first_trade(0));
    }

    #[test]
    fn a_big_trade_stays_on_its_own_bar_after_older_bars_are_dropped() {
        let mut series = capped_tick_series(100);
        // Notional is 10 or 1000 (base) and 10 or 1 (quote): the threshold of 5 splits both.
        series.configure_big_trades(Some(fixed_setup(5)));
        let tape: Vec<Trade> = (0..1_300u64)
            .map(|i| {
                let qty = if i % 10 == 0 { 10.0 } else { 1.0 };
                Trade::native(
                    UnixMs::new(1_000 + i),
                    false,
                    Price::from_f64(100.0),
                    Qty::from_f64(qty),
                )
            })
            .collect();
        for chunk in tape.chunks(50) {
            series.insert_tick_trades(chunk);
        }
        assert!(series.raw_trade_base() > 0);
        let PlotData::TickBased(bars) = &series.data else {
            panic!("trade-built series");
        };
        let entries = series.big_trades_in_index_range(0, usize::MAX);
        assert!(entries.iter().any(|entry| entry.index == 1_000));
        for entry in entries {
            let bar = series.trade_bar_of_trade(entry.index);
            let first = bars.first_trade(bar);
            assert!(first <= entry.index && entry.index < first + bars.datapoints[bar].tick_count);
        }
    }

    #[test]
    fn preserved_raw_trades_rebase_to_ordinal_zero_on_a_new_tick_basis() {
        let mut series = capped_tick_series(3);
        series.configure_big_trades(Some(fixed_setup(3)));
        let tape = capped_tape(400);
        for chunk in tape.chunks(37) {
            series.insert_tick_trades(chunk);
        }
        assert!(series.raw_trade_base() > 0);

        series.set_aggregation_basis(Basis::Tick(crate::aggr::TickCount(2)), true);
        assert_eq!(series.raw_trade_base(), 0);
        let tick_size = series.tick_size();
        let PlotData::TickBased(bars) = &series.data else {
            panic!("trade-built series");
        };
        let rebuilt = TickAggr::new(
            crate::aggr::TickCount(2),
            tick_size,
            series.ticker_info.tick_step(),
            reported_qty_unit(series.ticker_info),
            series.raw_trades(),
        );
        assert_eq!(bars.datapoints.len(), rebuilt.datapoints.len());
        for (index, (a, b)) in bars.datapoints.iter().zip(&rebuilt.datapoints).enumerate() {
            assert_eq!(a.tick_count, b.tick_count, "bar {index}");
            assert_eq!(a.first_trade, b.first_trade, "bar {index}");
        }
        for entry in series.big_trades_in_index_range(0, usize::MAX) {
            let bar = series.trade_bar_of_trade(entry.index);
            assert!(bars.first_trade(bar) <= entry.index);
        }
    }

    #[test]
    fn time_basis_raw_trades_are_trimmed_to_the_first_retained_bucket() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let tick_size = ticker_info.tick_step();
        let basis = Basis::Time(Timeframe::M1);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);
        series.data = PlotData::TimeBased(
            TimeSeries::<KlineDataPoint>::new(Timeframe::M1, tick_size, &[]).with_max_history(3),
        );
        let price = Price::from_f64(100.0);
        let klines: Vec<Kline> = (0..10u64)
            .map(|minute| Kline {
                time: UnixMs::new(minute * 60_000),
                open: price,
                high: price,
                low: price,
                close: price,
                volume: Volume::empty_classified(),
            })
            .collect();
        series.insert_klines(&klines, basis);

        let trades: Vec<Trade> = (0..120u64)
            .map(|i| {
                Trade::native(
                    UnixMs::new(i * 5_000),
                    i % 2 == 0,
                    price,
                    Qty::from_f64(1.0),
                )
            })
            .collect();
        series.insert_time_trades(&trades);

        let first_bucket = UnixMs::new(7 * 60_000);
        assert_eq!(
            series.trade_time_range(),
            Some((UnixMs::new(0), UnixMs::new(595_000)))
        );
        assert!(
            series
                .raw_trades()
                .iter()
                .all(|trade| trade.time >= first_bucket)
        );
        assert_eq!(
            series.raw_trades().len(),
            trades
                .iter()
                .filter(|trade| trade.time >= first_bucket)
                .count()
        );
    }

    #[test]
    fn trade_bar_series_keeps_per_bar_moments_across_live_batches_and_rebasing() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let size = crate::aggr::bars::BarSize::Volume(crate::aggr::bars::BarQty::whole(10));
        let mut series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            Basis::Bar(size),
            ticker_info.tick_step(),
        );
        let trade = |price: f64, qty: f64| {
            Trade::native(
                UnixMs::new(1),
                false,
                Price::from_f64(price),
                Qty::from_f64(qty),
            )
        };
        // Quantities arrive in quote value by default: 4, 6 and 3 base.
        series.insert_tick_trades(&[trade(100.0, 400.0)]);
        series.insert_tick_trades(&[trade(102.0, 612.0), trade(110.0, 330.0)]);

        let check = |series: &KlineSeries| {
            assert_eq!(series.basis(), Basis::Bar(size));
            assert_eq!(series.point_count(), 2);
            assert!(series.trade_bar_is_full(0));
            assert!(!series.trade_bar_is_full(1));
            assert_eq!(series.trade_bar_first_trade(1), 2);
            assert_eq!(series.trade_bar_of_trade(1), 0);
            let VwapMomentsCache::Tick(moments) = &series.vwap_moments else {
                panic!("trade-built series");
            };
            assert_eq!(moments.len(), 2);
        };
        check(&series);
        series.set_aggregation_basis(Basis::Bar(size), true);
        check(&series);
    }

    fn fixture_time_series() -> (KlineSeries, UnixMs) {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let bar_time = UnixMs::new(60_000);
        let kline = Kline::new(
            bar_time,
            100.0,
            101.0,
            100.0,
            100.0,
            Volume::TotalOnly(Qty::from_f64(15.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);

        let trades = [
            Trade::native(bar_time, false, Price::from_f64(100.0), Qty::from_f64(5.0)),
            Trade::native(bar_time, true, Price::from_f64(101.0), Qty::from_f64(8.0)),
            Trade::native(bar_time, false, Price::from_f64(100.0), Qty::from_f64(2.0)),
        ];
        series.insert_time_trades(&trades);
        (series, bar_time)
    }

    fn data_tick_count(count: u16) -> crate::aggr::TickCount {
        crate::aggr::TickCount(count)
    }

    fn incomplete_bars(series: &KlineSeries) -> Vec<bool> {
        (0..series.point_count())
            .map(|index| {
                series
                    .point_at(index)
                    .expect("bar")
                    .bar_delta_summary()
                    .incomplete
            })
            .collect()
    }

    fn buy_at(time: u64) -> Trade {
        Trade::native(
            UnixMs::new(time),
            false,
            Price::from_f64(100.0),
            Qty::from_f64(1.0),
        )
    }

    #[test]
    fn trade_gap_flags_only_touched_time_bars_including_later_ones() {
        let (mut series, _) = fixture_time_series();
        let kline = |time: u64, series: &KlineSeries| {
            Kline::new(
                UnixMs::new(time),
                100.0,
                101.0,
                100.0,
                100.0,
                Volume::TotalOnly(Qty::from_f64(1.0)),
                series.ticker_info.min_ticksize,
            )
        };

        // The batch after the gap lands in a bar that does not exist yet.
        series.mark_trade_gap(UnixMs::new(185_000));
        series.insert_time_trades(&[buy_at(185_000)]);
        assert_eq!(incomplete_bars(&series), vec![true]);

        let later = [
            kline(120_000, &series),
            kline(180_000, &series),
            kline(240_000, &series),
        ];
        series.insert_klines(&later, Basis::Time(Timeframe::M1));
        assert_eq!(incomplete_bars(&series), vec![true, true, true, false]);
        let resumed = series.point_at(2).expect("bar").bar_delta_summary();
        assert_eq!(resumed.total_qty, Qty::from_f64(1.0));

        series.set_tick_size(PriceStep {
            units: Price::from_f64(10.0).units,
        });
        assert_eq!(incomplete_bars(&series), vec![true, true, true, false]);
    }

    #[test]
    fn trade_gap_flags_survive_tick_size_change() {
        let (mut series, _) = fixture_time_series();
        series.mark_trade_gap(UnixMs::new(185_000));
        series.insert_time_trades(&[buy_at(185_000)]);
        let flagged = incomplete_bars(&series);
        assert!(flagged.contains(&true));

        series.set_tick_size(PriceStep {
            units: Price::from_f64(10.0).units,
        });
        assert_eq!(incomplete_bars(&series), flagged);
    }

    #[test]
    fn trade_gap_flags_survive_preserved_basis_rebuild() {
        let ticker_info = fixture_time_series().0.ticker_info;
        let basis = Basis::Tick(data_tick_count(2));
        let mut series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            basis,
            PriceStep::from(ticker_info.min_ticksize),
        );
        series.insert_tick_trades(&[buy_at(1_000), buy_at(2_000)]);
        series.mark_trade_gap(UnixMs::new(9_000));
        series.insert_tick_trades(&[buy_at(9_000), buy_at(9_001), buy_at(9_002)]);
        let flagged = incomplete_bars(&series);
        assert_eq!(flagged, vec![false, true, false]);

        series.set_aggregation_basis(basis, true);
        assert_eq!(incomplete_bars(&series), flagged);
    }

    #[test]
    fn trade_gap_on_tick_basis_spares_bars_filled_before_it() {
        let (fixture, _) = fixture_time_series();
        let ticker_info = fixture.ticker_info;
        let mut series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            Basis::Tick(data_tick_count(2)),
            PriceStep::from(ticker_info.min_ticksize),
        );
        series.insert_tick_trades(&[buy_at(1_000), buy_at(2_000)]);

        series.mark_trade_gap(UnixMs::new(9_000));
        series.insert_tick_trades(&[buy_at(9_000), buy_at(9_001), buy_at(9_002)]);

        assert_eq!(incomplete_bars(&series), vec![false, true, false]);
    }

    /// The `fixture_time_series` trades, with quantities in the unit the feed
    /// reports for the linear ticker, so VWAP tests see base weights either way.
    fn vwap_fixture_series() -> (KlineSeries, UnixMs) {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let bar_time = UnixMs::new(60_000);
        let kline = Kline::new(
            bar_time,
            100.0,
            101.0,
            100.0,
            100.0,
            Volume::TotalOnly(Qty::from_f64(15.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);

        let trades = [
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                bar_time,
                true,
                Price::from_f64(101.0),
                reported_qty(ticker_info, 101.0, 8.0),
            ),
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 2.0),
            ),
        ];
        series.insert_time_trades(&trades);
        (series, bar_time)
    }

    /// `base_qty` of the asset traded at `price`, in the unit the feed reports
    /// for `ticker_info`: base as is, or quote value for quote-reported feeds.
    fn reported_qty(ticker_info: TickerInfo, price: f64, base_qty: f64) -> Qty {
        match reported_qty_unit(ticker_info) {
            SizeUnit::Base => Qty::from_f64(base_qty),
            SizeUnit::Quote => Qty::from_f64(base_qty * price),
        }
    }

    // Unknown-side volume is covered at the `BarDeltaSummary` layer in
    // `chart::kline::footprint::tests::bar_delta_summary_unknown_side_marks_incomplete`
    // and, end to end through the indicator frame, by
    // `unknown_side_volume_reports_unavailable_not_zero_delta` below.

    #[test]
    fn indicator_frame_exposes_ordered_delta_and_extrema_for_fixture_bar() {
        let (series, bar_time) = fixture_time_series();
        let frame = series.indicator_frame(0, bar_time, None, true).chart;

        assert_eq!(frame.delta, Some(-1.0));
        assert_eq!(frame.delta_high, Some(5.0));
        assert_eq!(frame.delta_low, Some(-3.0));
        assert!(!frame.delta_incomplete);
        assert!(frame.delta_coverage);
    }

    #[test]
    fn indicator_frame_suppresses_delta_when_trade_data_disabled() {
        let (series, bar_time) = fixture_time_series();
        let frame = series.indicator_frame(0, bar_time, None, false).chart;

        assert_eq!(frame.delta, None);
        assert_eq!(frame.delta_high, None);
        assert_eq!(frame.delta_low, None);
        assert!(!frame.delta_incomplete);
        assert!(!frame.delta_coverage);
        // The pre-existing trade-totals gate must hold too: disabling trade
        // data also withholds the TradeAggregate and directional quantities.
        assert!(frame.trade.is_none());
        assert_eq!(frame.buy_qty, 0.0);
        assert_eq!(frame.sell_qty, 0.0);
    }

    #[test]
    fn unknown_side_volume_reports_unavailable_not_zero_delta() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let bar_time = UnixMs::new(60_000);
        let kline = Kline::new(
            bar_time,
            100.0,
            101.0,
            100.0,
            100.0,
            Volume::TotalOnly(Qty::from_f64(15.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);
        series.insert_time_trades(&[
            Trade::unknown(bar_time, Price::from_f64(100.0), Qty::from_f64(9.0)),
            Trade::unknown(bar_time, Price::from_f64(101.0), Qty::from_f64(6.0)),
        ]);

        // Trades were observed, but none carried a sided aggressor: the
        // footprint must not claim a directional summary of zeros.
        let point = series.point_at(0).expect("fixture bar");
        assert_eq!(
            point.footprint.trade_summary(),
            None,
            "unknown-only bar must not claim directional availability"
        );
        assert!(!series.has_directional_volume(true));

        let frame = series.indicator_frame(0, bar_time, None, true);
        assert!(!frame.chart.directional_volume_available);
        assert!(frame.chart.trade.is_none());
        assert_eq!(
            frame.field(indicator_engine::FrameField::ChartBuyQty),
            indicator_engine::Value::Na,
            "buy quantity must read unavailable (na), not 0"
        );
        assert_eq!(
            frame.field(indicator_engine::FrameField::ChartSellQty),
            indicator_engine::Value::Na,
            "sell quantity must read unavailable (na), not 0"
        );
        assert_eq!(
            frame.chart.delta, None,
            "unknown-side delta must read unavailable, not zero"
        );
        assert_eq!(frame.chart.delta_high, None);
        assert_eq!(frame.chart.delta_low, None);
        assert!(frame.chart.delta_incomplete);
        assert!(frame.chart.delta_coverage);
    }

    #[test]
    fn indicator_frame_collapses_extrema_after_series_regroup() {
        let (mut series, bar_time) = fixture_time_series();
        // MinTicksize::new(1) is 10^1 = step 10; assert the ordered baseline
        // first so the collapse is proven by this test alone.
        let before = series.indicator_frame(0, bar_time, None, true).chart;
        assert_eq!(before.delta_high, Some(5.0));
        assert_eq!(before.delta_low, Some(-3.0));
        series.set_tick_size(PriceStep::from(MinTicksize::new(1)));
        let frame = series.indicator_frame(0, bar_time, None, true).chart;

        assert_eq!(frame.delta, Some(-1.0));
        assert_eq!(frame.delta_high, None);
        assert_eq!(frame.delta_low, None);
        assert!(!frame.delta_incomplete);
        assert!(frame.delta_coverage);
    }

    #[test]
    fn indicator_frame_vwap_missing_coverage_exposes_na() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut empty_series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);
        let bar_time = UnixMs::new(60_000);
        let kline = Kline::new(
            bar_time,
            100.0,
            102.0,
            100.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(7.0)),
            ticker_info.min_ticksize,
        );
        empty_series.insert_klines(&[kline], basis);

        let empty_frame = empty_series.indicator_frame(0, bar_time, None, true);
        assert_eq!(empty_frame.chart.vwap, None);
        assert_eq!(empty_frame.chart.vwap_upper, None);
        assert_eq!(empty_frame.chart.vwap_lower, None);
        assert!(!empty_frame.chart.vwap_incomplete);
        assert!(!empty_frame.chart.vwap_coverage);
        assert_eq!(
            empty_frame.field(indicator_engine::FrameField::ChartVwap),
            indicator_engine::Value::Na
        );
        assert_eq!(
            empty_frame.field(indicator_engine::FrameField::ChartVwapUpper),
            indicator_engine::Value::Na
        );
        assert_eq!(
            empty_frame.field(indicator_engine::FrameField::ChartVwapLower),
            indicator_engine::Value::Na
        );
        assert_eq!(
            empty_frame.field(indicator_engine::FrameField::ChartVwapIncomplete),
            indicator_engine::Value::Bool(false)
        );
        assert_eq!(
            empty_frame.field(indicator_engine::FrameField::ChartVwapCoverage),
            indicator_engine::Value::Bool(false)
        );

        let (series, fixture_time) = fixture_time_series();
        let disabled_frame = series.indicator_frame(0, fixture_time, None, false);
        assert_eq!(disabled_frame.chart.vwap, None);
        assert_eq!(disabled_frame.chart.vwap_upper, None);
        assert_eq!(disabled_frame.chart.vwap_lower, None);
        assert!(!disabled_frame.chart.vwap_incomplete);
        assert!(!disabled_frame.chart.vwap_coverage);
        assert_eq!(
            disabled_frame.field(indicator_engine::FrameField::ChartVwap),
            indicator_engine::Value::Na
        );
    }

    #[test]
    fn indicator_frame_vwap_known_buckets_exact_moments() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);
        let bar_time = UnixMs::new(60_000);
        let kline = Kline::new(
            bar_time,
            100.0,
            102.0,
            100.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(7.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);
        series.insert_time_trades(&[
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                bar_time,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 2.0),
            ),
        ]);

        let frame = series.indicator_frame(0, bar_time, None, true);
        let expected_vwap: f64 = (100.0 * 5.0 + 102.0 * 2.0) / 7.0;
        let expected_var: f64 = ((100.0 * 100.0 * 5.0 + 102.0 * 102.0 * 2.0) / 7.0
            - expected_vwap * expected_vwap)
            .max(0.0);
        let expected_sigma = expected_var.sqrt();

        assert!(frame.chart.vwap_coverage);
        assert!(!frame.chart.vwap_incomplete);
        assert!(expected_var >= 0.0);
        let vwap = frame.chart.vwap.expect("vwap present");
        let upper = frame.chart.vwap_upper.expect("vwap_upper present");
        let lower = frame.chart.vwap_lower.expect("vwap_lower present");
        assert!((vwap - expected_vwap).abs() < 1e-9);
        assert!(upper.is_finite() && lower.is_finite());
        assert!(((upper - vwap) - (vwap - lower)).abs() < 1e-9);
        assert!((upper - (vwap + expected_sigma)).abs() < 1e-9);
        assert!((lower - (vwap - expected_sigma)).abs() < 1e-9);
    }

    #[test]
    fn vwap_moments_weight_by_base_quantity_in_either_unit() {
        let time = UnixMs::new(60_000);
        let base = Trade::native(time, false, Price::from_f64(100.0), Qty::from_f64(5.0));
        let quote = Trade::native(time, false, Price::from_f64(100.0), Qty::from_f64(500.0));
        let mut in_base = BarVwapMoments::default();
        let mut in_quote = BarVwapMoments::default();
        in_base.push(&base, SizeUnit::Base);
        in_quote.push(&quote, SizeUnit::Quote);

        assert!((in_base.w - 5.0).abs() < 1e-9);
        assert!((in_quote.w - in_base.w).abs() < 1e-9);
        assert!((in_quote.s1 - in_base.s1).abs() < 1e-9);
        assert!((in_quote.s2 - in_base.s2).abs() < 1e-9);
    }

    #[test]
    fn vwap_moments_skip_quote_trades_without_a_positive_price() {
        let time = UnixMs::new(60_000);
        let free = Trade::native(time, false, Price::from_f64(0.0), Qty::from_f64(500.0));
        let mut moments = BarVwapMoments::default();
        moments.push(&free, SizeUnit::Quote);

        assert_eq!(moments.w, 0.0);
        assert!(!moments.incomplete);
    }

    #[test]
    fn indicator_frame_vwap_uses_base_quantity_for_quote_reported_feeds() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSD", Exchange::BinanceInverse),
            1.0,
            1.0,
            None,
        );
        assert_eq!(ticker_info.market_type(), MarketKind::InversePerps);
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);
        let bar_time = UnixMs::new(60_000);
        // Inverse perpetuals report quote value: 500 + 204 = 704 across two prices.
        let kline = Kline::new(
            bar_time,
            100.0,
            102.0,
            100.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(704.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);
        series.insert_time_trades(&[
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                Qty::from_f64(500.0),
            ),
            Trade::native(bar_time, true, Price::from_f64(102.0), Qty::from_f64(204.0)),
        ]);

        let frame = series.indicator_frame(0, bar_time, None, true);
        // Base quantities are 5 and 2, so the VWAP is (100*5 + 102*2) / 7.
        let expected_vwap = 704.0 / 7.0;
        let vwap = frame.chart.vwap.expect("vwap present");
        assert!((vwap - expected_vwap).abs() < 1e-9, "vwap {vwap}");
        assert_eq!(frame.chart.volume, Some(704.0));
        let base_volume = frame.chart.base_volume.expect("base volume present");
        assert!((base_volume - 704.0 / 102.0).abs() < 1e-9);

        let beyond_bars = series.indicator_frame(1, UnixMs::new(120_000), None, true);
        assert_eq!(beyond_bars.chart.base_volume, None);
    }

    #[test]
    fn indicator_frame_vwap_canonical_fixture_bar() {
        let (series, bar_time) = vwap_fixture_series();
        let frame = series.indicator_frame(0, bar_time, None, true);
        let expected_vwap: f64 = (100.0 * 7.0 + 101.0 * 8.0) / 15.0;
        let expected_sigma: f64 = ((100.0 * 100.0 * 7.0 + 101.0 * 101.0 * 8.0) / 15.0
            - expected_vwap * expected_vwap)
            .max(0.0)
            .sqrt();

        assert!(frame.chart.vwap_coverage);
        assert!(!frame.chart.vwap_incomplete);
        let vwap = frame.chart.vwap.expect("canonical vwap present");
        let upper = frame.chart.vwap_upper.expect("canonical upper present");
        let lower = frame.chart.vwap_lower.expect("canonical lower present");
        assert!((vwap - expected_vwap).abs() < 1e-9);
        assert!((upper - (expected_vwap + expected_sigma)).abs() < 1e-9);
        assert!((lower - (expected_vwap - expected_sigma)).abs() < 1e-9);
        match frame.field(indicator_engine::FrameField::ChartVwap) {
            indicator_engine::Value::Float(value) => assert!((value - expected_vwap).abs() < 1e-9),
            other => panic!("expected Float for ChartVwap, got {other:?}"),
        }
    }

    #[test]
    fn indicator_frame_vwap_incomplete_bar_suppresses_bands_and_sets_flag() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);
        let bar_time = UnixMs::new(60_000);
        let kline = Kline::new(
            bar_time,
            100.0,
            102.0,
            100.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(7.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);
        series.insert_time_trades(&[
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(bar_time, true, Price::from_f64(105.0), Qty::from_units(-1)),
            Trade::native(
                bar_time,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 2.0),
            ),
        ]);

        let frame = series.indicator_frame(0, bar_time, None, true);
        let expected_vwap: f64 = (100.0 * 5.0 + 102.0 * 2.0) / 7.0;
        assert!(frame.chart.vwap_coverage);
        assert!(frame.chart.vwap_incomplete);
        let vwap = frame
            .chart
            .vwap
            .expect("incomplete bar still exposes vwap over observed trades");
        assert!((vwap - expected_vwap).abs() < 1e-9);
        assert_eq!(frame.chart.vwap_upper, None);
        assert_eq!(frame.chart.vwap_lower, None);
        assert_eq!(
            frame.field(indicator_engine::FrameField::ChartVwapIncomplete),
            indicator_engine::Value::Bool(true)
        );
        assert_eq!(
            frame.field(indicator_engine::FrameField::ChartVwapUpper),
            indicator_engine::Value::Na
        );
        assert_eq!(
            frame.field(indicator_engine::FrameField::ChartVwapLower),
            indicator_engine::Value::Na
        );
    }

    #[test]
    fn indicator_frame_vwap_preserves_exact_moments_across_sub_step_and_regroup() {
        // 1) Coarser regroup on canonical fixture bar collapses delta extrema but
        // preserves exact trade VWAP and bands rather than shifting to bin keys.
        let (mut series, bar_time) = vwap_fixture_series();
        let expected_vwap: f64 = (100.0 * 7.0 + 101.0 * 8.0) / 15.0;
        let expected_sigma: f64 = ((100.0 * 100.0 * 7.0 + 101.0 * 101.0 * 8.0) / 15.0
            - expected_vwap * expected_vwap)
            .max(0.0)
            .sqrt();

        series.set_tick_size(PriceStep::from(MinTicksize::new(1)));
        let regrouped = series.indicator_frame(0, bar_time, None, true).chart;
        assert_eq!(regrouped.delta_high, None);
        assert_eq!(regrouped.delta_low, None);
        assert!(regrouped.vwap_coverage);
        assert!(!regrouped.vwap_incomplete);
        assert!((regrouped.vwap.expect("vwap after regroup") - expected_vwap).abs() < 1e-9);
        assert!(
            (regrouped.vwap_upper.expect("upper after regroup") - (expected_vwap + expected_sigma))
                .abs()
                < 1e-9
        );
        assert!(
            (regrouped.vwap_lower.expect("lower after regroup") - (expected_vwap - expected_sigma))
                .abs()
                < 1e-9
        );

        // 2) Sub-step trade prices (100.25 and 101.75 with footprint step=1.0)
        // must accumulate at exact trade prices rather than rounded bins (100/102).
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.01,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let mut sub_step_series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            basis,
            PriceStep::from(MinTicksize::new(0)),
        );
        let kline = Kline::new(
            bar_time,
            100.0,
            102.0,
            100.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(7.0)),
            ticker_info.min_ticksize,
        );
        sub_step_series.insert_klines(&[kline], basis);
        sub_step_series.insert_time_trades(&[
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.25),
                reported_qty(ticker_info, 100.25, 5.0),
            ),
            Trade::native(
                bar_time,
                true,
                Price::from_f64(101.75),
                reported_qty(ticker_info, 101.75, 2.0),
            ),
        ]);
        let exact_frame = sub_step_series
            .indicator_frame(0, bar_time, None, true)
            .chart;
        let exact_vwap: f64 = (100.25 * 5.0 + 101.75 * 2.0) / 7.0;
        let exact_var: f64 =
            (100.25 * 100.25 * 5.0 + 101.75 * 101.75 * 2.0) / 7.0 - exact_vwap * exact_vwap;
        let exact_sigma = exact_var.max(0.0).sqrt();
        assert!((exact_frame.vwap.expect("sub-step vwap") - exact_vwap).abs() < 1e-9);
        assert!(
            (exact_frame.vwap_upper.expect("sub-step upper") - (exact_vwap + exact_sigma)).abs()
                < 1e-9
        );
        assert!(
            (exact_frame.vwap_lower.expect("sub-step lower") - (exact_vwap - exact_sigma)).abs()
                < 1e-9
        );
    }

    #[test]
    fn indicator_frame_vwap_tick_basis_and_trade_before_kline_backfill() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);
        let bar_time = UnixMs::new(60_000);

        // Trades arriving before their kline bucket must backfill into vwap_moments.
        series.insert_time_trades(&[
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                bar_time,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 2.0),
            ),
        ]);
        let kline = Kline::new(
            bar_time,
            100.0,
            102.0,
            100.0,
            102.0,
            Volume::TotalOnly(Qty::from_f64(7.0)),
            ticker_info.min_ticksize,
        );
        series.insert_klines(&[kline], basis);

        let time_frame = series.indicator_frame(0, bar_time, None, true).chart;
        let expected_vwap: f64 = (100.0 * 5.0 + 102.0 * 2.0) / 7.0;
        assert!(time_frame.vwap_coverage);
        assert!((time_frame.vwap.expect("backfilled vwap") - expected_vwap).abs() < 1e-9);

        // Tick basis via insert_tick_trades and Tick->Tick basis switch with
        // preserve_raw_trades = true.
        let mut tick_series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            Basis::Tick(crate::aggr::TickCount(2)),
            tick_size,
        );
        tick_series.insert_tick_trades(&[
            Trade::native(
                bar_time,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                bar_time,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 2.0),
            ),
        ]);
        let tick2 = tick_series.indicator_frame(0, bar_time, None, true).chart;
        assert!(tick2.vwap_coverage);
        assert!((tick2.vwap.expect("tick2 vwap") - expected_vwap).abs() < 1e-9);

        tick_series.set_aggregation_basis(Basis::Tick(crate::aggr::TickCount(1)), true);
        let tick0 = tick_series.indicator_frame(0, bar_time, None, true).chart;
        let tick1 = tick_series.indicator_frame(1, bar_time, None, true).chart;
        assert!((tick0.vwap.expect("tick0 vwap") - 100.0).abs() < 1e-9);
        assert!((tick0.vwap_upper.expect("tick0 upper") - 100.0).abs() < 1e-9);
        assert!((tick0.vwap_lower.expect("tick0 lower") - 100.0).abs() < 1e-9);
        assert!((tick1.vwap.expect("tick1 vwap") - 102.0).abs() < 1e-9);
    }

    #[test]
    fn kline_series_volume_profile_methods_distinguish_viewport_from_session() {
        use crate::chart::kline::studies::ScopedVolumeProfile as StudiesScopedVolumeProfile;
        use crate::chart::kline::{
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            ScopedVolumeProfile as KlineScopedVolumeProfile,
            VolumeProfileAnchor as KlineVolumeProfileAnchor,
            VolumeProfileScope as KlineVolumeProfileScope,
            VolumeProfileStatus as KlineVolumeProfileStatus,
        };

        fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> UnixMs {
            let date = chrono::NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
            let dt = date
                .and_hms_opt(hour, min, 0)
                .expect("valid time")
                .and_utc();
            UnixMs::from_millis(
                u64::try_from(dt.timestamp_millis()).expect("non-negative timestamp"),
            )
        }

        fn kline_at(time: UnixMs, price: f64, buy: f64, sell: f64) -> Kline {
            let p = Price::from_f64(price);
            Kline {
                time,
                open: p,
                high: p,
                low: p,
                close: p,
                volume: Volume::BuySell(Qty::from_f64(buy), Qty::from_f64(sell)),
            }
        }

        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::H4);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let bars = vec![
            kline_at(utc_ms(2026, 1, 5, 0, 0), 100.0, 10.0, 10.0),
            kline_at(utc_ms(2026, 1, 5, 4, 0), 101.0, 30.0, 10.0),
            kline_at(utc_ms(2026, 1, 5, 8, 0), 102.0, 65.0, 35.0),
            kline_at(utc_ms(2026, 1, 5, 12, 0), 103.0, 20.0, 40.0),
            kline_at(utc_ms(2026, 1, 5, 16, 0), 104.0, 10.0, 20.0),
            kline_at(utc_ms(2026, 1, 5, 20, 0), 105.0, 5.0, 5.0),
        ];
        series.insert_klines(&bars, basis);

        let viewport_start = utc_ms(2026, 1, 5, 12, 0);
        let viewport_end = utc_ms(2026, 1, 6, 0, 0);
        let viewport: KlineScopedVolumeProfile = series
            .viewport_volume_profile(
                viewport_start,
                viewport_end,
                tick_size,
                DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
                viewport_end,
            )
            .expect("series viewport profile is constructed");
        let session: StudiesScopedVolumeProfile = series
            .session_volume_profile(
                KlineVolumeProfileAnchor::Session,
                viewport_start,
                tick_size,
                DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
                viewport_end,
            )
            .expect("series session profile is constructed");
        let sessions = series.session_volume_profiles(
            KlineVolumeProfileAnchor::Session,
            viewport_start,
            viewport_end,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            viewport_end,
        );
        assert_eq!(sessions.len(), 1);

        assert_eq!(viewport.scope(), KlineVolumeProfileScope::Viewport);
        assert_eq!(viewport.scope_label(), "Viewport");
        assert!(viewport.is_viewport());
        assert!(!viewport.is_anchored());
        assert_eq!(viewport.start(), viewport_start);
        assert_eq!(viewport.end(), viewport_end);

        assert_eq!(session.scope(), KlineVolumeProfileScope::Session);
        assert_eq!(session.scope_label(), "Session");
        assert!(!session.is_viewport());
        assert!(session.is_anchored());
        assert_eq!(session.start(), utc_ms(2026, 1, 5, 0, 0));
        assert_eq!(session.end(), viewport_end);
        assert!(session.is_complete());
        assert_eq!(session.status(), KlineVolumeProfileStatus::Complete);
        assert_eq!(session.coverage().expected_buckets, 6);
        assert_eq!(session.coverage().present_buckets, 6);
        assert!(!session.distribution().levels.is_empty());

        let vp_poc = viewport.poc().expect("viewport POC exists");
        let sess_poc = session.poc().expect("session POC exists");
        assert_eq!(vp_poc.price, Price::from_f64(103.0));
        assert_eq!(sess_poc.price, Price::from_f64(102.0));
        assert_ne!(vp_poc.price, sess_poc.price);

        let vp_va = viewport.value_area().expect("viewport value area exists");
        let sess_va = session.value_area().expect("session value area exists");
        assert_eq!(
            (vp_va.val, vp_va.vah),
            (Price::from_f64(103.0), Price::from_f64(104.0))
        );
        assert_eq!(
            (sess_va.val, sess_va.vah),
            (Price::from_f64(101.0), Price::from_f64(103.0))
        );
        assert_ne!((vp_va.val, vp_va.vah), (sess_va.val, sess_va.vah));

        assert_eq!(viewport.delta_profile().total_delta, Qty::from_f64(-30.0));
        assert_eq!(session.delta_profile().total_delta, Qty::from_f64(20.0));
        assert_ne!(
            viewport.delta_profile().total_delta,
            session.delta_profile().total_delta
        );

        assert_eq!(
            sessions[0].poc().map(|p| p.price),
            Some(Price::from_f64(102.0))
        );
        assert_eq!(sessions[0].scope_label(), "Session");

        // Weekly anchored scope from the same KlineSeries reflects incomplete week coverage.
        let weekly = series
            .session_volume_profile(
                KlineVolumeProfileAnchor::Weekly,
                viewport_start,
                tick_size,
                DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
                utc_ms(2026, 1, 12, 0, 0),
            )
            .expect("weekly profile is constructed");
        assert_eq!(weekly.scope(), KlineVolumeProfileScope::Weekly);
        assert_eq!(weekly.scope_label(), "Weekly");
        assert!(weekly.is_incomplete());
        assert!(weekly.has_gaps());

        // Tick basis must not guess a caller timeframe.
        let mut tick_series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            Basis::Tick(crate::aggr::TickCount(2)),
            tick_size,
        );
        tick_series.insert_tick_trades(&[
            Trade::native(
                utc_ms(2026, 1, 5, 0, 0),
                false,
                Price::from_f64(100.0),
                Qty::from_f64(5.0),
            ),
            Trade::native(
                utc_ms(2026, 1, 5, 0, 1),
                true,
                Price::from_f64(102.0),
                Qty::from_f64(2.0),
            ),
        ]);
        assert!(
            tick_series
                .viewport_volume_profile(
                    utc_ms(2026, 1, 5, 0, 0),
                    utc_ms(2026, 1, 5, 1, 0),
                    tick_size,
                    DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
                    utc_ms(2026, 1, 5, 1, 0),
                )
                .is_none()
        );
    }

    #[test]
    fn indicator_frame_session_vwap_equal_volumes_population_sigma_and_per_bar_separation() {
        fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> UnixMs {
            let date = chrono::NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
            let dt = date
                .and_hms_opt(hour, min, 0)
                .expect("valid time")
                .and_utc();
            UnixMs::from_millis(
                u64::try_from(dt.timestamp_millis()).expect("non-negative timestamp"),
            )
        }

        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let t0 = utc_ms(2026, 1, 5, 10, 0);
        let t1 = utc_ms(2026, 1, 5, 10, 1);
        let t2 = utc_ms(2026, 1, 5, 10, 2);
        series.insert_klines(
            &[
                Kline::new(
                    t0,
                    100.0,
                    100.0,
                    100.0,
                    100.0,
                    Volume::TotalOnly(Qty::from_f64(5.0)),
                    ticker_info.min_ticksize,
                ),
                Kline::new(
                    t1,
                    100.0,
                    100.0,
                    100.0,
                    100.0,
                    Volume::TotalOnly(Qty::ZERO),
                    ticker_info.min_ticksize,
                ),
                Kline::new(
                    t2,
                    102.0,
                    102.0,
                    102.0,
                    102.0,
                    Volume::TotalOnly(Qty::from_f64(5.0)),
                    ticker_info.min_ticksize,
                ),
            ],
            basis,
        );
        series.insert_time_trades(&[
            Trade::native(
                t0,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                t2,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 5.0),
            ),
        ]);

        // Bar 0: single price 100 -> session mean 100, population sigma 0.
        let frame0 = series.indicator_frame(0, t0, None, true).chart;
        assert!(frame0.session_vwap_coverage);
        assert!(!frame0.session_vwap_incomplete);
        assert!((frame0.session_vwap.expect("bar0 session_vwap") - 100.0).abs() < 1e-12);
        assert!((frame0.session_vwap_upper.expect("bar0 upper") - 100.0).abs() < 1e-12);
        assert!((frame0.session_vwap_lower.expect("bar0 lower") - 100.0).abs() < 1e-12);

        // Bar 1 (empty bar in same session): per-bar vwap is None, session_vwap carries forward.
        let frame1 = series.indicator_frame(1, t1, None, true).chart;
        assert_eq!(frame1.vwap, None);
        assert!(!frame1.vwap_coverage);
        assert!(frame1.session_vwap_coverage);
        assert!((frame1.session_vwap.expect("bar1 session_vwap") - 100.0).abs() < 1e-12);

        // Bar 2: equal volumes at 100 and 102 -> session mean 101, population sigma 1 (not sample sqrt(2)),
        // while per-bar vwap remains strictly bar 2's 102.
        let frame2 = series.indicator_frame(2, t2, None, true);
        assert!((frame2.chart.vwap.expect("per-bar vwap") - 102.0).abs() < 1e-12);
        assert!((frame2.chart.vwap_upper.expect("per-bar upper") - 102.0).abs() < 1e-12);
        assert!((frame2.chart.vwap_lower.expect("per-bar lower") - 102.0).abs() < 1e-12);

        assert!(frame2.chart.session_vwap_coverage);
        assert!(!frame2.chart.session_vwap_incomplete);
        let mean = frame2.chart.session_vwap.expect("bar2 session_vwap");
        let upper = frame2.chart.session_vwap_upper.expect("bar2 upper");
        let lower = frame2.chart.session_vwap_lower.expect("bar2 lower");
        assert!((mean - 101.0).abs() < 1e-12);
        assert!((upper - 102.0).abs() < 1e-12);
        assert!((lower - 100.0).abs() < 1e-12);
        assert!(((upper - mean) - 1.0).abs() < 1e-12);
        assert!(((upper - mean) - std::f64::consts::SQRT_2).abs() > 0.1);
        assert_eq!(
            frame2.field(indicator_engine::FrameField::ChartSessionVwap),
            indicator_engine::Value::Float(101.0)
        );
        assert_eq!(
            frame2.field(indicator_engine::FrameField::ChartSessionVwapUpper),
            indicator_engine::Value::Float(102.0)
        );
        assert_eq!(
            frame2.field(indicator_engine::FrameField::ChartSessionVwapLower),
            indicator_engine::Value::Float(100.0)
        );

        // Trade data disabled must suppress session_vwap as well.
        let disabled = series.indicator_frame(2, t2, None, false).chart;
        assert_eq!(disabled.session_vwap, None);
        assert_eq!(disabled.session_vwap_upper, None);
        assert_eq!(disabled.session_vwap_lower, None);
        assert!(!disabled.session_vwap_incomplete);
        assert!(!disabled.session_vwap_coverage);
    }

    #[test]
    fn indicator_frame_session_vwap_resets_at_venue_session_boundary_not_machine_midnight() {
        use chrono::TimeZone;

        fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> UnixMs {
            let date = chrono::NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
            let dt = date
                .and_hms_opt(hour, min, 0)
                .expect("valid time")
                .and_utc();
            UnixMs::from_millis(
                u64::try_from(dt.timestamp_millis()).expect("non-negative timestamp"),
            )
        }

        // Timestamps spanning:
        // - UTC+05:30 machine midnight (18:30 UTC on 2026-01-05) -> MUST NOT reset
        // - Venue session boundary (00:00 UTC on 2026-01-06) -> MUST reset, even though
        //   23:59 UTC and 00:00 UTC fall on the same calendar day in non-UTC machine timezones.
        let t_pre_ist_midnight = utc_ms(2026, 1, 5, 18, 29);
        let t_post_ist_midnight = utc_ms(2026, 1, 5, 18, 31);
        let t_end_venue_s1 = utc_ms(2026, 1, 5, 23, 59);
        let t_start_venue_s2_empty = utc_ms(2026, 1, 6, 0, 0);
        let t_venue_s2_trade1 = utc_ms(2026, 1, 6, 0, 1);
        let t_venue_s2_trade2 = utc_ms(2026, 1, 6, 0, 2);

        // Verify that non-UTC machine offsets (east +05:30 and west -05:00) put
        // t_end_venue_s1 and t_start_venue_s2_empty on the SAME machine day.
        for offset_secs in [5 * 3600 + 1800, -5 * 3600] {
            let tz = chrono::FixedOffset::east_opt(offset_secs).expect("valid offset");
            let d1 = tz
                .timestamp_millis_opt(t_end_venue_s1.as_u64() as i64)
                .single()
                .unwrap()
                .date_naive();
            let d2 = tz
                .timestamp_millis_opt(t_start_venue_s2_empty.as_u64() as i64)
                .single()
                .unwrap()
                .date_naive();
            assert_eq!(d1, d2, "both timestamps share the same non-UTC machine day");
        }
        if chrono::Local::now().offset().local_minus_utc() != 0 {
            let d1 = chrono::Local
                .timestamp_millis_opt(t_end_venue_s1.as_u64() as i64)
                .single()
                .unwrap()
                .date_naive();
            let d2 = chrono::Local
                .timestamp_millis_opt(t_start_venue_s2_empty.as_u64() as i64)
                .single()
                .unwrap()
                .date_naive();
            assert_eq!(d1, d2, "host local timezone shares the same machine day");
        }

        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let times = [
            t_pre_ist_midnight,
            t_post_ist_midnight,
            t_end_venue_s1,
            t_start_venue_s2_empty,
            t_venue_s2_trade1,
            t_venue_s2_trade2,
        ];
        let klines: Vec<Kline> = times
            .iter()
            .map(|&t| {
                Kline::new(
                    t,
                    100.0,
                    200.0,
                    100.0,
                    200.0,
                    Volume::TotalOnly(Qty::from_f64(5.0)),
                    ticker_info.min_ticksize,
                )
            })
            .collect();
        series.insert_klines(&klines, basis);
        series.insert_time_trades(&[
            Trade::native(
                t_pre_ist_midnight,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                t_post_ist_midnight,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 5.0),
            ),
            Trade::native(
                t_end_venue_s1,
                true,
                Price::from_f64(101.0),
                reported_qty(ticker_info, 101.0, 10.0),
            ),
            // No trades at t_start_venue_s2_empty!
            Trade::native(
                t_venue_s2_trade1,
                false,
                Price::from_f64(200.0),
                reported_qty(ticker_info, 200.0, 4.0),
            ),
            Trade::native(
                t_venue_s2_trade2,
                true,
                Price::from_f64(202.0),
                reported_qty(ticker_info, 202.0, 4.0),
            ),
        ]);

        // Across machine midnight (18:29 -> 18:31 UTC), session moments MUST NOT reset.
        let post_ist = series
            .indicator_frame(1, t_post_ist_midnight, None, true)
            .chart;
        assert!((post_ist.session_vwap.expect("post IST session_vwap") - 101.0).abs() < 1e-12);
        assert!((post_ist.session_vwap_upper.expect("post IST upper") - 102.0).abs() < 1e-12);
        assert!((post_ist.session_vwap_lower.expect("post IST lower") - 100.0).abs() < 1e-12);

        // At 23:59 UTC: still session 1 -> mean 101, sigma = sqrt((5*1 + 5*1 + 10*0)/20) = sqrt(0.5).
        let end_s1 = series.indicator_frame(2, t_end_venue_s1, None, true).chart;
        let expected_s1_sigma = 0.5_f64.sqrt();
        assert!((end_s1.session_vwap.expect("end s1 session_vwap") - 101.0).abs() < 1e-12);
        assert!(
            (end_s1.session_vwap_upper.expect("end s1 upper") - (101.0 + expected_s1_sigma)).abs()
                < 1e-12
        );
        assert!(
            (end_s1.session_vwap_lower.expect("end s1 lower") - (101.0 - expected_s1_sigma)).abs()
                < 1e-12
        );

        // At 00:00 UTC (next venue session, empty bar): MUST reset cleanly with NO leakage from session 1.
        let start_s2 = series
            .indicator_frame(3, t_start_venue_s2_empty, None, true)
            .chart;
        assert_eq!(start_s2.session_vwap, None);
        assert_eq!(start_s2.session_vwap_upper, None);
        assert_eq!(start_s2.session_vwap_lower, None);
        assert!(!start_s2.session_vwap_coverage);
        assert!(!start_s2.session_vwap_incomplete);

        // First trade of session 2 at 200 -> mean 200, sigma 0.
        let s2_t1 = series
            .indicator_frame(4, t_venue_s2_trade1, None, true)
            .chart;
        assert!((s2_t1.session_vwap.expect("s2 t1 session_vwap") - 200.0).abs() < 1e-12);
        assert!((s2_t1.session_vwap_upper.expect("s2 t1 upper") - 200.0).abs() < 1e-12);
        assert!((s2_t1.session_vwap_lower.expect("s2 t1 lower") - 200.0).abs() < 1e-12);

        // Equal volumes at 200 and 202 in session 2 -> mean 201, population sigma 1.
        let s2_t2 = series
            .indicator_frame(5, t_venue_s2_trade2, None, true)
            .chart;
        assert!((s2_t2.session_vwap.expect("s2 t2 session_vwap") - 201.0).abs() < 1e-12);
        assert!((s2_t2.session_vwap_upper.expect("s2 t2 upper") - 202.0).abs() < 1e-12);
        assert!((s2_t2.session_vwap_lower.expect("s2 t2 lower") - 200.0).abs() < 1e-12);

        // Tick basis must also reset on the venue session boundary without leakage.
        let mut tick_series = KlineSeries::new_with_basis(
            ticker_info,
            SeriesColor::default(),
            Basis::Tick(crate::aggr::TickCount(2)),
            tick_size,
        );
        tick_series.insert_tick_trades(&[
            Trade::native(
                t_pre_ist_midnight,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                t_post_ist_midnight,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 5.0),
            ),
            Trade::native(
                t_venue_s2_trade1,
                false,
                Price::from_f64(200.0),
                reported_qty(ticker_info, 200.0, 4.0),
            ),
            Trade::native(
                t_venue_s2_trade2,
                true,
                Price::from_f64(202.0),
                reported_qty(ticker_info, 202.0, 4.0),
            ),
        ]);
        let tick_s1 = tick_series
            .indicator_frame(0, t_pre_ist_midnight, None, true)
            .chart;
        assert!((tick_s1.session_vwap.expect("tick s1 mean") - 101.0).abs() < 1e-12);
        assert!((tick_s1.session_vwap_upper.expect("tick s1 upper") - 102.0).abs() < 1e-12);
        assert!((tick_s1.session_vwap_lower.expect("tick s1 lower") - 100.0).abs() < 1e-12);

        let tick_s2 = tick_series
            .indicator_frame(1, t_venue_s2_trade1, None, true)
            .chart;
        assert!((tick_s2.session_vwap.expect("tick s2 mean") - 201.0).abs() < 1e-12);
        assert!((tick_s2.session_vwap_upper.expect("tick s2 upper") - 202.0).abs() < 1e-12);
        assert!((tick_s2.session_vwap_lower.expect("tick s2 lower") - 200.0).abs() < 1e-12);
    }

    #[test]
    fn indicator_frame_session_vwap_incomplete_resets_across_venue_session() {
        fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> UnixMs {
            let date = chrono::NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
            let dt = date
                .and_hms_opt(hour, min, 0)
                .expect("valid time")
                .and_utc();
            UnixMs::from_millis(
                u64::try_from(dt.timestamp_millis()).expect("non-negative timestamp"),
            )
        }

        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let s1_t0 = utc_ms(2026, 1, 5, 23, 50);
        let s1_t1 = utc_ms(2026, 1, 5, 23, 55);
        let s2_t0 = utc_ms(2026, 1, 6, 0, 0);
        let s2_t1 = utc_ms(2026, 1, 6, 0, 5);
        series.insert_klines(
            &[s1_t0, s1_t1, s2_t0, s2_t1]
                .into_iter()
                .map(|t| {
                    Kline::new(
                        t,
                        100.0,
                        102.0,
                        100.0,
                        102.0,
                        Volume::TotalOnly(Qty::from_f64(5.0)),
                        ticker_info.min_ticksize,
                    )
                })
                .collect::<Vec<_>>(),
            basis,
        );
        series.insert_time_trades(&[
            Trade::unknown(
                s1_t0,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                s1_t1,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 5.0),
            ),
            Trade::native(
                s2_t0,
                false,
                Price::from_f64(100.0),
                reported_qty(ticker_info, 100.0, 5.0),
            ),
            Trade::native(
                s2_t1,
                true,
                Price::from_f64(102.0),
                reported_qty(ticker_info, 102.0, 5.0),
            ),
        ]);

        // Within session 1, unknown-side trade marks subsequent bar in session 1 incomplete.
        let f_s1_t1 = series.indicator_frame(1, s1_t1, None, true).chart;
        assert!(f_s1_t1.session_vwap_coverage);
        assert!(f_s1_t1.session_vwap_incomplete);
        assert!((f_s1_t1.session_vwap.expect("s1 mean") - 101.0).abs() < 1e-12);
        assert_eq!(f_s1_t1.session_vwap_upper, None);
        assert_eq!(f_s1_t1.session_vwap_lower, None);

        // Session 2 starts fresh: incomplete flag resets and population bands are valid.
        let f_s2_t1 = series.indicator_frame(3, s2_t1, None, true).chart;
        assert!(f_s2_t1.session_vwap_coverage);
        assert!(!f_s2_t1.session_vwap_incomplete);
        assert!((f_s2_t1.session_vwap.expect("s2 mean") - 101.0).abs() < 1e-12);
        assert!((f_s2_t1.session_vwap_upper.expect("s2 upper") - 102.0).abs() < 1e-12);
        assert!((f_s2_t1.session_vwap_lower.expect("s2 lower") - 100.0).abs() < 1e-12);
    }

    #[test]
    fn session_trade_profile_skips_trades_outside_the_window_like_the_bar_profile() {
        let period = ProfilePeriod::Session(crate::session::SessionKind::NewYorkCash);
        let step = PriceStep {
            units: Price::from_f64(1.0).units,
        };
        let trade_at = |time_ms: u64, qty: f64| Trade {
            time: UnixMs::new(time_ms),
            is_sell: false,
            price: Price::from_f64(100.0),
            qty: Qty::from_f64(qty),
            side: exchange::AggressorSide::NativeBuy,
        };
        // 2024-01-15 (Monday, winter time): 14:25Z out, 14:30Z in, 20:55Z in, 21:00Z out.
        let monday_1425 = 1_705_328_700_000;
        let monday_1430 = monday_1425 + 5 * 60_000;
        let monday_2055 = monday_1430 + 385 * 60_000;
        let monday_2100 = monday_2055 + 5 * 60_000;
        let trades = [
            trade_at(monday_1425, 7.0),
            trade_at(monday_1430, 5.0),
            trade_at(monday_2055, 3.0),
            trade_at(monday_2100, 9.0),
        ];

        let mut cache = RecurringProfileCache::new(period);
        cache.insert_trades(&trades);
        cache.configure_steps(&BTreeSet::from([step]));
        let projected = cache.projections[&step].visible_profiles(
            UnixMs::new(monday_1430 - 3_600_000),
            UnixMs::new(monday_2100 + 3_600_000),
        );
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].start, UnixMs::new(monday_1430));
        assert_eq!(projected[0].end, UnixMs::new(monday_2100));
        assert_eq!(projected[0].distribution.total_volume(), Qty::from_f64(8.0));
        assert_eq!(cache.exact_profiles.len(), 1);
    }

    #[test]
    fn recurring_profile_keeps_unknown_side_trades_as_volume() {
        let mut projection = RecurringProfileProjection::new(
            ProfilePeriod::Fixed(Timeframe::M1),
            PriceStep {
                units: Price::from_f64(1.0).units,
            },
        );
        let trade = Trade {
            time: UnixMs::new(60_000),
            is_sell: false,
            price: Price::from_f64(100.0),
            qty: Qty::from_f64(7.0),
            side: exchange::AggressorSide::Unknown,
        };
        let mut cursor = PeriodCursor::new(projection.period);
        let start = projection
            .add_trade(&trade, &mut cursor)
            .expect("fixed windows hold every trade");
        let distribution = projection.profiles[&start].distribution();
        let level = distribution.levels[0];

        assert_eq!(level.unknown_qty, Qty::from_f64(7.0));
        assert_eq!(level.total_qty(), Qty::from_f64(7.0));
        assert_eq!(distribution.max_qty, Qty::from_f64(7.0));
    }

    #[test]
    fn visible_profile_footprint_removal_also_removes_unknown_volume() {
        let price = Price::from_f64(100.0);
        let mut footprint = KlineTrades::default();
        footprint.trades.insert(
            price,
            crate::chart::kline::footprint::GroupedTrades {
                unknown_qty: Qty::from_f64(7.0),
                ..Default::default()
            },
        );
        let mut cache = VisibleTradeProfileCache::new(
            UnixMs::new(0),
            UnixMs::new(1_000),
            PriceStep {
                units: Price::from_f64(1.0).units,
            },
        );

        cache.apply_footprint(&footprint, 1);
        let added = cache.distribution().expect("unknown volume is visible");
        assert_eq!(added.levels[0].unknown_qty, Qty::from_f64(7.0));

        cache.apply_footprint(&footprint, -1);
        assert!(cache.distribution().is_none());
    }
}
