//! Profile nodes, developing statistics, fixed-range profiles and anchored VWAP.
//!
//! Everything computed over a run of bars is cached and extended as bars are
//! appended; the forming bar is added on top of the closed ones on each change.

use super::volume_profile::{ProfileAccumulator, ProfileDistribution};
use crate::chart::kline::drawing::DrawingId;
use crate::chart::kline::series::KlineSeries;
use crate::session::{SessionKind, session_containing};
use exchange::unit::{Price, PriceStep, Qty};
use exchange::{Kline, SizeUnit, UnixMs};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub const DEFAULT_HVN_PERCENT: u8 = 60;
pub const DEFAULT_LVN_PERCENT: u8 = 35;
pub const MIN_NODE_PROFILE_ROWS: usize = 5;
pub const DEFAULT_DRAWING_VALUE_AREA_PERCENT: u8 = 70;
const MAX_NODE_ROWS: usize = 16_384;
const MAX_RANGE_PROFILE_ROWS: usize = 4_096;
/// Share of a bar's volume its classified trades must reach for the bar to count as covered.
const TRADE_COVERAGE_PERCENT: f64 = 99.0;

/// High and low volume node detection options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NodeSettings {
    pub enabled: bool,
    /// Smallest high volume node, as a percentage of the smoothed profile peak.
    pub hvn_percent: u8,
    /// Largest low volume node, as a percentage of the lower neighbouring high node.
    pub lvn_percent: u8,
}

impl NodeSettings {
    pub const fn defaults() -> Self {
        Self {
            enabled: false,
            hvn_percent: DEFAULT_HVN_PERCENT,
            lvn_percent: DEFAULT_LVN_PERCENT,
        }
    }
}

impl Default for NodeSettings {
    fn default() -> Self {
        Self::defaults()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    High,
    Low,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeNode {
    pub price: Price,
    pub kind: NodeKind,
}

/// Runs of equal values as `(first, last, value)`.
fn runs(values: &[i128]) -> Vec<(usize, usize, i128)> {
    let mut runs: Vec<(usize, usize, i128)> = Vec::new();
    for (index, &value) in values.iter().enumerate() {
        match runs.last_mut() {
            Some((_, last, previous)) if *previous == value => *last = index,
            _ => runs.push((index, index, value)),
        }
    }
    runs
}

/// Nodes of a profile, ordered by price. Rows are smoothed with a 3-row centred
/// mean and a plateau yields one node at its middle row.
pub fn volume_nodes(profile: &ProfileDistribution, settings: NodeSettings) -> Vec<VolumeNode> {
    let step = profile.price_step;
    let (Some(low), Some(high)) = (profile.levels.first(), profile.levels.last()) else {
        return Vec::new();
    };
    let Some(row_count) = Price::steps_between_inclusive(low.price, high.price, step) else {
        return Vec::new();
    };
    if !(MIN_NODE_PROFILE_ROWS..=MAX_NODE_ROWS).contains(&row_count) {
        return Vec::new();
    }

    // Prices between traded rows had no volume, so they are real zero rows.
    let mut rows = vec![0i128; row_count];
    for level in &profile.levels {
        if let Some(index) = Price::steps_between_inclusive(low.price, level.price, step)
            && let Some(row) = rows.get_mut(index - 1)
        {
            *row += i128::from(level.total_qty().units);
        }
    }

    // Scaled by 6 so means over two or three rows stay exact integers.
    let smoothed = (0..row_count)
        .map(|index| {
            let window = &rows[index.saturating_sub(1)..(index + 2).min(row_count)];
            window.iter().sum::<i128>() * 6 / window.len() as i128
        })
        .collect::<Vec<_>>();
    let peak = smoothed.iter().copied().max().unwrap_or_default();
    if peak <= 0 {
        return Vec::new();
    }

    let runs = runs(&smoothed);
    let middle = |first: usize, last: usize| first + (last - first) / 2;
    let is_extreme = |position: usize, above: bool| {
        let value = runs[position].2;
        let beats = |other: Option<&(usize, usize, i128)>| {
            other.is_none_or(|run| if above { value > run.2 } else { value < run.2 })
        };
        beats(position.checked_sub(1).and_then(|i| runs.get(i))) && beats(runs.get(position + 1))
    };

    let highs = (0..runs.len())
        .filter(|&position| {
            is_extreme(position, true)
                && runs[position].2 * 100 >= peak * i128::from(settings.hvn_percent)
        })
        .collect::<Vec<_>>();
    let price_at = |position: usize| {
        let (first, last, _) = runs[position];
        low.price
            .checked_add_steps(middle(first, last) as i64, step)
    };

    let mut nodes = Vec::new();
    for (index, &position) in highs.iter().enumerate() {
        if let Some(&previous) = index.checked_sub(1).and_then(|i| highs.get(i)) {
            let limit = runs[previous].2.min(runs[position].2) * i128::from(settings.lvn_percent);
            let lows = (previous + 1..position)
                .filter(|&between| is_extreme(between, false) && runs[between].2 * 100 <= limit);
            for between in lows {
                if let Some(price) = price_at(between) {
                    nodes.push(VolumeNode {
                        price,
                        kind: NodeKind::Low,
                    });
                }
            }
        }
        if let Some(price) = price_at(position) {
            nodes.push(VolumeNode {
                price,
                kind: NodeKind::High,
            });
        }
    }
    nodes
}

/// Read access to bars in chart order, shared by live series and tests.
pub trait BarSource {
    fn bar_count(&self) -> usize;
    fn bar(&self, index: usize) -> Option<Kline>;
    /// Calls `visit(price, buy, sell)` for each traded price of the bar.
    fn visit_trades(&self, index: usize, visit: &mut dyn FnMut(Price, Qty, Qty));
    /// Unit of bar volumes and trade quantities.
    fn size_unit(&self) -> SizeUnit {
        SizeUnit::Base
    }
    /// Whether bar volumes are sums of the trades themselves, not exchange klines.
    fn trade_built(&self) -> bool {
        false
    }
}

/// `qty` in base asset when it was valued at `price`, or `None` if unknown.
pub(crate) fn base_amount(qty: Qty, price: Price, unit: SizeUnit) -> Option<f64> {
    match unit {
        SizeUnit::Base => Some(qty.to_f64()),
        SizeUnit::Quote => {
            let price = price.to_f64();
            (price > 0.0).then(|| qty.to_f64() / price)
        }
    }
}

fn classified_units(bars: &impl BarSource, index: usize) -> i128 {
    let mut units = 0;
    bars.visit_trades(index, &mut |_, buy, sell| {
        units += i128::from(buy.units) + i128::from(sell.units);
    });
    units
}

impl BarSource for KlineSeries {
    fn bar_count(&self) -> usize {
        self.point_count()
    }

    fn bar(&self, index: usize) -> Option<Kline> {
        self.point_at(index).map(|point| *point.kline)
    }

    fn visit_trades(&self, index: usize, visit: &mut dyn FnMut(Price, Qty, Qty)) {
        if let Some(point) = self.point_at(index) {
            for (&price, group) in &point.footprint.trades {
                visit(price, group.buy_qty, group.sell_qty);
            }
        }
    }

    fn size_unit(&self) -> SizeUnit {
        self.qty_unit()
    }

    fn trade_built(&self) -> bool {
        !self.basis().is_time()
    }
}

/// What a range profile was built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileBasis {
    Trades,
    CandleApproximation,
}

impl ProfileBasis {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Trades => "Trades",
            Self::CandleApproximation => "Candle approx.",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RangeProfile {
    pub distribution: ProfileDistribution,
    pub basis: ProfileBasis,
}

#[derive(Clone)]
struct ProfileSums {
    candles: ProfileAccumulator,
    trades: ProfileAccumulator,
    covered: bool,
}

impl ProfileSums {
    fn new(step: PriceStep) -> Self {
        Self {
            candles: ProfileAccumulator::new(step),
            trades: ProfileAccumulator::new(step),
            covered: true,
        }
    }

    fn add(&mut self, bars: &impl BarSource, index: usize, step: PriceStep) {
        let Some(bar) = bars.bar(index) else {
            self.covered = false;
            return;
        };
        self.candles.add_kline(&bar);
        if !self.covered {
            return;
        }
        // Exchange klines value the whole bar's quote volume at its close, while
        // each trade is valued at its own price, so those are compared in base.
        let unit = if bars.trade_built() {
            SizeUnit::Base
        } else {
            bars.size_unit()
        };
        let mut classified = 0.0;
        bars.visit_trades(index, &mut |price, buy, sell| {
            classified += base_amount(buy + sell, price, unit).unwrap_or_default();
            self.trades.add_volume(price.floor_to_step(step), buy, sell);
        });
        self.covered = base_amount(bar.volume.total(), bar.close, unit)
            .is_some_and(|volume| classified * 100.0 >= volume * TRADE_COVERAGE_PERCENT);
    }

    fn finish(self) -> Option<RangeProfile> {
        let (accumulator, basis) = if self.covered {
            (self.trades, ProfileBasis::Trades)
        } else {
            (self.candles, ProfileBasis::CandleApproximation)
        };
        accumulator.finish().map(|distribution| RangeProfile {
            distribution,
            basis,
        })
    }
}

/// Identifies the closed bars a cached value was built from.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ClosedRun {
    history: u64,
    first: usize,
    first_time: UnixMs,
    count: usize,
    last: Option<Kline>,
    /// Trades of the last bar, which may still arrive after the next bar opens.
    last_trades: i128,
}

impl ClosedRun {
    fn start(history: u64, first: usize, first_time: UnixMs) -> Self {
        Self {
            history,
            first,
            first_time,
            count: 0,
            last: None,
            last_trades: 0,
        }
    }

    /// Whether the cached bars are still a prefix of the bars `first..end`.
    fn extends_to(&self, bars: &impl BarSource, history: u64, first: usize, end: usize) -> bool {
        self.history == history
            && self.first == first
            && first + self.count <= end
            && bars.bar(first).map(|bar| bar.time) == Some(self.first_time)
            && (self.count == 0 || {
                let last = first + self.count - 1;
                bars.bar(last) == self.last && classified_units(bars, last) == self.last_trades
            })
    }

    fn push(&mut self, bars: &impl BarSource, index: usize) {
        self.count += 1;
        self.last = bars.bar(index);
        self.last_trades = classified_units(bars, index);
    }
}

struct RangeState {
    run: ClosedRun,
    step: PriceStep,
    low: Price,
    high: Price,
    closed: ProfileSums,
}

/// Incrementally maintained profile of the bars `first..=last`.
#[derive(Default)]
pub struct RangeProfileBuilder {
    state: Option<RangeState>,
    pub bars_processed: usize,
}

impl RangeProfileBuilder {
    pub fn build(
        &mut self,
        bars: &impl BarSource,
        first: usize,
        last: usize,
        tick_size: PriceStep,
        history: u64,
    ) -> Option<RangeProfile> {
        if tick_size.units <= 0 || first > last || last >= bars.bar_count() {
            return None;
        }
        // The newest bar may still be forming, so it is never cached.
        let closed_end = if last + 1 == bars.bar_count() {
            last
        } else {
            last + 1
        };
        let tail = bars.bar(last)?;
        let reusable = self
            .state
            .as_ref()
            .is_some_and(|state| state.run.extends_to(bars, history, first, closed_end));
        let (mut low, mut high, from) = match (&self.state, reusable) {
            (Some(state), true) => (state.low, state.high, first + state.run.count),
            _ => (tail.low, tail.high, first),
        };
        for index in from..closed_end {
            let bar = bars.bar(index)?;
            low = low.min(bar.low);
            high = high.max(bar.high);
        }
        let step = tick_size.coarsened_to_fit(
            low.min(tail.low),
            high.max(tail.high),
            MAX_RANGE_PROFILE_ROWS,
        )?;

        if !reusable || self.state.as_ref().is_some_and(|state| state.step != step) {
            self.state = Some(RangeState {
                run: ClosedRun::start(history, first, bars.bar(first)?.time),
                step,
                low,
                high,
                closed: ProfileSums::new(step),
            });
        }
        let state = self.state.as_mut()?;
        state.low = low;
        state.high = high;
        for index in first + state.run.count..closed_end {
            state.closed.add(bars, index, step);
            state.run.push(bars, index);
            self.bars_processed += 1;
        }

        let mut sums = state.closed.clone();
        if closed_end == last {
            sums.add(bars, last, step);
            // The forming bar's trades trail its kline, so earlier bars decide.
            if last > first {
                sums.covered = state.closed.covered;
            }
        }
        sums.finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VwapPoint {
    pub vwap: f64,
    pub deviation: f64,
}

#[derive(Debug, Clone, Copy, Default)]
struct VwapSums {
    weight: f64,
    first: f64,
    second: f64,
}

impl VwapSums {
    /// Adds a bar's hlc3, measured from `origin` to keep the variance precise.
    fn add(&mut self, bar: &Kline, origin: f64, unit: SizeUnit) -> Option<VwapPoint> {
        let weight = base_amount(bar.volume.total(), bar.close, unit).unwrap_or_default();
        if weight > 0.0 {
            let price = (bar.high.to_f64() + bar.low.to_f64() + bar.close.to_f64()) / 3.0 - origin;
            self.weight += weight;
            self.first += weight * price;
            self.second += weight * price * price;
        }
        (self.weight > 0.0).then(|| {
            let mean = self.first / self.weight;
            VwapPoint {
                vwap: origin + mean,
                deviation: (self.second / self.weight - mean * mean).max(0.0).sqrt(),
            }
        })
    }
}

/// VWAP from one bar onwards. `points[i]` belongs to bar `first + i` and is
/// `None` until some volume has traded.
#[derive(Default)]
pub struct AnchoredVwap {
    run: Option<ClosedRun>,
    origin: f64,
    sums: VwapSums,
    points: Rc<Vec<Option<VwapPoint>>>,
    pub bars_processed: usize,
}

impl AnchoredVwap {
    pub fn update(
        &mut self,
        bars: &impl BarSource,
        first: usize,
        history: u64,
    ) -> Rc<Vec<Option<VwapPoint>>> {
        let count = bars.bar_count();
        let Some(anchor) = bars.bar(first) else {
            *self = Self::default();
            return self.points.clone();
        };
        let closed_end = count - 1;
        if !self
            .run
            .is_some_and(|run| run.extends_to(bars, history, first, closed_end.max(first)))
        {
            self.run = Some(ClosedRun::start(history, first, anchor.time));
            self.origin = anchor.close.to_f64();
            self.sums = VwapSums::default();
            self.points = Rc::default();
        }
        let Some(run) = self.run.as_mut() else {
            return self.points.clone();
        };
        let points = Rc::make_mut(&mut self.points);
        points.truncate(run.count);
        for index in first + run.count..closed_end {
            let Some(bar) = bars.bar(index) else {
                break;
            };
            points.push(self.sums.add(&bar, self.origin, bars.size_unit()));
            run.push(bars, index);
            self.bars_processed += 1;
        }
        if let Some(forming) = bars.bar(closed_end.max(first)) {
            points.push({ self.sums }.add(&forming, self.origin, bars.size_unit()));
        }
        self.points.clone()
    }
}

/// POC and value area as they stood at the close of one bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevelopingPoint {
    pub time: UnixMs,
    pub poc: Price,
    pub vah: Price,
    pub val: Price,
}

/// Developing POC and value area of one session. Each point uses only the bars
/// up to and including its own.
#[derive(Default)]
pub struct DevelopingProfile {
    run: Option<ClosedRun>,
    key: Option<(PriceStep, bool, u8)>,
    closed: Option<ProfileAccumulator>,
    points: Rc<Vec<DevelopingPoint>>,
    pub bars_processed: usize,
}

impl DevelopingProfile {
    /// `first` is the session's first bar. With `use_trades`, rows come from the
    /// bars' classified trades, otherwise from the candle approximation.
    pub fn update(
        &mut self,
        bars: &impl BarSource,
        first: usize,
        step: PriceStep,
        use_trades: bool,
        value_area_percent: u8,
        history: u64,
    ) -> Rc<Vec<DevelopingPoint>> {
        let count = bars.bar_count();
        let Some(start) = bars.bar(first) else {
            *self = Self::default();
            return self.points.clone();
        };
        let key = (step, use_trades, value_area_percent);
        let closed_end = count - 1;
        if self.key != Some(key)
            || !self
                .run
                .is_some_and(|run| run.extends_to(bars, history, first, closed_end.max(first)))
        {
            self.run = Some(ClosedRun::start(history, first, start.time));
            self.key = Some(key);
            self.closed = Some(ProfileAccumulator::new(step));
            self.points = Rc::default();
        }
        let (Some(run), Some(closed)) = (self.run.as_mut(), self.closed.as_mut()) else {
            return self.points.clone();
        };

        let add = |accumulator: &mut ProfileAccumulator, index: usize| {
            if use_trades {
                bars.visit_trades(index, &mut |price, buy, sell| {
                    accumulator.add_volume(price.floor_to_step(step), buy, sell);
                });
            } else if let Some(bar) = bars.bar(index) {
                accumulator.add_kline(&bar);
            }
        };
        let point = |accumulator: &ProfileAccumulator, time: UnixMs| {
            let distribution = accumulator.distribution();
            let poc = distribution.poc?.price;
            let area = distribution.value_area(value_area_percent)?;
            Some(DevelopingPoint {
                time,
                poc,
                vah: area.vah,
                val: area.val,
            })
        };

        let points = Rc::make_mut(&mut self.points);
        while points
            .last()
            .is_some_and(|last| run.last.is_none_or(|bar| last.time > bar.time))
        {
            points.pop();
        }
        for index in first + run.count..closed_end {
            let Some(bar) = bars.bar(index) else {
                break;
            };
            add(closed, index);
            points.extend(point(closed, bar.time));
            run.push(bars, index);
            self.bars_processed += 1;
        }
        let forming_index = closed_end.max(first);
        if let Some(forming) = bars.bar(forming_index) {
            let mut current = closed.clone();
            add(&mut current, forming_index);
            points.extend(point(&current, forming.time));
        }
        self.points.clone()
    }
}

/// Index of the first bar of the period that holds the latest bar. Periods start
/// at multiples of `period_ms`. `None` when there are no bars.
pub fn current_period_first_index(bars: &impl BarSource, period_ms: u64) -> Option<usize> {
    let latest = bars.bar_count().checked_sub(1)?;
    let period_ms = period_ms.max(1);
    let latest_time = bars.bar(latest)?.time.as_u64();
    let period_start = UnixMs::from_millis((latest_time / period_ms) * period_ms);
    first_index_at_or_after(bars, period_start, latest)
}

/// Index of the first bar of the session that holds the latest bar. `None` when
/// there are no bars, or when the latest bar lies outside every session.
pub fn current_session_first_index(bars: &impl BarSource, kind: SessionKind) -> Option<usize> {
    let latest = bars.bar_count().checked_sub(1)?;
    let window = session_containing(kind, bars.bar(latest)?.time)?;
    first_index_at_or_after(bars, window.start, latest)
}

/// First bar index whose time is at or after `start`, searched up to `latest`.
/// Bars are in time order, so bisection finds it.
fn first_index_at_or_after(bars: &impl BarSource, start: UnixMs, latest: usize) -> Option<usize> {
    let (mut low, mut high) = (0, latest);
    while low < high {
        let middle = low + (high - low) / 2;
        if bars.bar(middle)?.time < start {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Some(low)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RangeKey {
    history: u64,
    live: u64,
    sequence: uuid::Uuid,
    first: usize,
    last: usize,
    count: usize,
    step: PriceStep,
}

#[derive(Default)]
struct RangeEntry {
    builder: RangeProfileBuilder,
    key: Option<RangeKey>,
    profile: Option<Rc<RangeProfile>>,
}

#[derive(Default)]
struct VwapEntry {
    vwap: AnchoredVwap,
    key: Option<(u64, u64, uuid::Uuid, usize, usize)>,
    points: Rc<Vec<Option<VwapPoint>>>,
}

#[derive(Default)]
struct DevelopingEntry {
    profile: DevelopingProfile,
    key: Option<(u64, u64, uuid::Uuid, usize, usize, PriceStep, bool)>,
    points: Rc<Vec<DevelopingPoint>>,
}

/// Per-chart cache of derived drawing and developing-profile data. The chart
/// reports data changes; draws with unchanged data reuse the stored values.
#[derive(Default)]
pub struct AnalysisCache {
    history: Cell<u64>,
    live: Cell<u64>,
    ranges: RefCell<FxHashMap<DrawingId, RangeEntry>>,
    vwaps: RefCell<FxHashMap<DrawingId, VwapEntry>>,
    developing: RefCell<DevelopingEntry>,
}

impl std::fmt::Debug for AnalysisCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AnalysisCache")
    }
}

impl AnalysisCache {
    /// Older bars may have changed.
    pub fn history_changed(&self) {
        self.history.set(self.history.get().wrapping_add(1));
    }

    /// Only the newest bars changed.
    pub fn live_changed(&self) {
        self.live.set(self.live.get().wrapping_add(1));
    }

    pub fn retain_drawings(&self, ids: impl Iterator<Item = DrawingId>) {
        let ids = ids.collect::<FxHashSet<_>>();
        self.ranges.borrow_mut().retain(|id, _| ids.contains(id));
        self.vwaps.borrow_mut().retain(|id, _| ids.contains(id));
    }

    pub fn range_profile(
        &self,
        id: DrawingId,
        series: &KlineSeries,
        first: usize,
        last: usize,
    ) -> Option<Rc<RangeProfile>> {
        let history = self.history.get();
        let count = series.point_count();
        // Older ranges ignore live updates. The last closed bar can still gain trades.
        let includes_latest = last + 2 >= count;
        let key = RangeKey {
            history,
            live: if includes_latest { self.live.get() } else { 0 },
            sequence: series.trade_sequence_id(),
            first,
            last,
            count: if includes_latest { count } else { 0 },
            step: series.tick_size(),
        };
        let mut ranges = self.ranges.borrow_mut();
        let entry = ranges.entry(id).or_default();
        if entry.key != Some(key) {
            if entry.key.is_some_and(|old| old.sequence != key.sequence) {
                entry.builder = RangeProfileBuilder::default();
            }
            entry.profile = entry
                .builder
                .build(series, first, last, key.step, history)
                .map(Rc::new);
            entry.key = Some(key);
        }
        entry.profile.clone()
    }

    pub fn anchored_vwap(
        &self,
        id: DrawingId,
        series: &KlineSeries,
        first: usize,
    ) -> Rc<Vec<Option<VwapPoint>>> {
        let history = self.history.get();
        let key = (
            history,
            self.live.get(),
            series.trade_sequence_id(),
            first,
            series.point_count(),
        );
        let mut vwaps = self.vwaps.borrow_mut();
        let entry = vwaps.entry(id).or_default();
        if entry.key != Some(key) {
            if entry.key.is_some_and(|old| old.2 != key.2) {
                entry.vwap = AnchoredVwap::default();
            }
            // Release the shared copy so appending does not clone the points.
            entry.points = Rc::default();
            entry.points = entry.vwap.update(series, first, history);
            entry.key = Some(key);
        }
        entry.points.clone()
    }

    pub fn developing(
        &self,
        series: &KlineSeries,
        first: usize,
        step: PriceStep,
        use_trades: bool,
    ) -> Rc<Vec<DevelopingPoint>> {
        let history = self.history.get();
        let key = (
            history,
            self.live.get(),
            series.trade_sequence_id(),
            first,
            series.point_count(),
            step,
            use_trades,
        );
        let mut entry = self.developing.borrow_mut();
        if entry.key != Some(key) {
            if entry.key.is_some_and(|old| old.2 != key.2) {
                entry.profile = DevelopingProfile::default();
            }
            entry.points = Rc::default();
            entry.points = entry.profile.update(
                series,
                first,
                step,
                use_trades,
                DEFAULT_DRAWING_VALUE_AREA_PERCENT,
                history,
            );
            entry.key = Some(key);
        }
        entry.points.clone()
    }
}

#[cfg(test)]
mod tests;
