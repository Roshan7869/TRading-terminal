use crate::chart::Basis;
use crate::chart::kline::footprint::{StackedImbalanceConfig, StackedImbalanceZone};
use crate::chart::kline::series::KlineSeries;
use exchange::{
    InstrumentId, Kline, SessionTag, Timeframe, UnixMs, UpdateCoverage,
    adapter::Venue,
    unit::price::{Price, PriceStep},
};
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{Display, Formatter};

/// Distinguishes scanner-detected order blocks from footprint imbalance zones
/// so the two zone families are never merged or conflated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ZoneKind {
    OrderBlock,
    FootprintImbalance,
}

/// Directional bias of a detected order block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum OrderBlockDirection {
    /// Bearish last opposing bar before bullish displacement upward (demand zone).
    Bullish,
    /// Bullish last opposing bar before bearish displacement downward (supply zone).
    Bearish,
}

/// Monotonic lifecycle states for a confirmed order block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum OrderBlockState {
    Fresh,
    Touched,
    Mitigated,
    Invalidated,
    Expired,
}

impl OrderBlockState {
    pub const ALL: [Self; 5] = [
        Self::Fresh,
        Self::Touched,
        Self::Mitigated,
        Self::Invalidated,
        Self::Expired,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "Fresh",
            Self::Touched => "Touched",
            Self::Mitigated => "Mitigated",
            Self::Invalidated => "Invalidated",
            Self::Expired => "Expired",
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Fresh | Self::Touched)
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Mitigated | Self::Invalidated | Self::Expired)
    }

    pub const fn is_fresh(self) -> bool {
        matches!(self, Self::Fresh)
    }

    pub const fn is_touched(self) -> bool {
        matches!(self, Self::Touched)
    }

    pub const fn is_mitigated(self) -> bool {
        matches!(self, Self::Mitigated)
    }

    pub const fn is_invalidated(self) -> bool {
        matches!(self, Self::Invalidated)
    }

    pub const fn is_expired(self) -> bool {
        matches!(self, Self::Expired)
    }
}

impl Display for OrderBlockState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Selects how the order block zone's price boundaries are derived from the
/// opposing origin bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ZonePriceMode {
    #[default]
    FullCandle,
    Body,
}

/// Selects how a bar invalidates an active order block at its distal edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum InvalidationMode {
    /// Bullish OB invalidated on `close < low_price`; bearish on `close > high_price`.
    #[default]
    CloseBeyond,
    /// Bullish OB invalidated on `low < low_price`; bearish on `high > high_price`.
    WickBeyond,
}

/// Completion state of an input bar. Only `Completed` bars participate in
/// detection, confirmation, or zone lifecycle transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BarStatus {
    Forming,
    Completed,
}

/// Input bar supplied to [`OrderBlockScanner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScannerBar {
    pub index: usize,
    pub kline: Kline,
    pub status: BarStatus,
}

impl ScannerBar {
    pub const fn completed(index: usize, kline: Kline) -> Self {
        Self {
            index,
            kline,
            status: BarStatus::Completed,
        }
    }

    pub const fn forming(index: usize, kline: Kline) -> Self {
        Self {
            index,
            kline,
            status: BarStatus::Forming,
        }
    }
}

/// Configurable thresholds governing displacement detection and zone lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OrderBlockConfig {
    /// Number of prior completed bars before the confirming bar used to
    /// compute the prior range `[prior_low, prior_high]` (`>= 1`).
    pub prior_range_bars: usize,
    /// Maximum completed bars before the confirming bar to search backward for
    /// the last opposing candle (`>= 1`).
    pub opposing_bar_lookback: usize,
    /// Minimum close breakout beyond `prior_high` / `prior_low` as a multiple
    /// of `prior_high - prior_low` (`>= 0.0`).
    pub min_breakout_range_ratio: f64,
    /// Minimum close breakout beyond `prior_high` / `prior_low` in `PriceStep`
    /// ticks (`>= 1`, ensuring a strict break beyond the prior range).
    pub min_breakout_ticks: u32,
    /// Minimum `|close - open| / (high - low)` ratio on the confirming bar
    /// (`0.0..=1.0`).
    pub min_body_ratio: f64,
    /// Minimum confirming bar range `(high - low)` relative to the mean range
    /// of the `prior_range_bars` window (`>= 0.0`; `0.0` disables scaling).
    pub min_range_multiplier: f64,
    /// Price span extracted from the opposing bar (`FullCandle` or `Body`).
    pub zone_price_mode: ZonePriceMode,
    /// Penetration depth from proximal toward distal boundary required to
    /// transition into `Mitigated` (`(0.0, 1.0]`).
    pub mitigation_depth_ratio: f64,
    /// Whether invalidation requires a close or wick strictly beyond the
    /// distal edge.
    pub invalidation_mode: InvalidationMode,
    /// Maximum completed bars after `confirmation_index` that a zone remains
    /// active before expiring on bar `confirmation_index + max_age_bars + 1`.
    pub max_age_bars: usize,
}

impl Default for OrderBlockConfig {
    fn default() -> Self {
        Self {
            prior_range_bars: 5,
            opposing_bar_lookback: 5,
            min_breakout_range_ratio: 0.25,
            min_breakout_ticks: 1,
            min_body_ratio: 0.5,
            min_range_multiplier: 1.2,
            zone_price_mode: ZonePriceMode::FullCandle,
            mitigation_depth_ratio: 0.5,
            invalidation_mode: InvalidationMode::CloseBeyond,
            max_age_bars: 50,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrderBlockConfigError {
    ZeroPriorRangeBars,
    ZeroOpposingBarLookback,
    ZeroMinBreakoutTicks,
    InvalidBreakoutRangeRatio,
    InvalidMinBodyRatio,
    InvalidRangeMultiplier,
    InvalidMitigationDepthRatio,
    ZeroMaxAgeBars,
}

impl Display for OrderBlockConfigError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ZeroPriorRangeBars => "prior_range_bars must be at least 1",
            Self::ZeroOpposingBarLookback => "opposing_bar_lookback must be at least 1",
            Self::ZeroMinBreakoutTicks => "min_breakout_ticks must be at least 1",
            Self::InvalidBreakoutRangeRatio => {
                "min_breakout_range_ratio must be finite and non-negative"
            }
            Self::InvalidMinBodyRatio => "min_body_ratio must be finite and in 0.0..=1.0",
            Self::InvalidRangeMultiplier => "min_range_multiplier must be finite and non-negative",
            Self::InvalidMitigationDepthRatio => {
                "mitigation_depth_ratio must be finite and in (0.0, 1.0]"
            }
            Self::ZeroMaxAgeBars => "max_age_bars must be at least 1",
        })
    }
}

impl std::error::Error for OrderBlockConfigError {}

impl OrderBlockConfig {
    pub fn validate(&self) -> Result<(), OrderBlockConfigError> {
        if self.prior_range_bars == 0 {
            return Err(OrderBlockConfigError::ZeroPriorRangeBars);
        }
        if self.opposing_bar_lookback == 0 {
            return Err(OrderBlockConfigError::ZeroOpposingBarLookback);
        }
        if self.min_breakout_ticks == 0 {
            return Err(OrderBlockConfigError::ZeroMinBreakoutTicks);
        }
        if !self.min_breakout_range_ratio.is_finite() || self.min_breakout_range_ratio < 0.0 {
            return Err(OrderBlockConfigError::InvalidBreakoutRangeRatio);
        }
        if !self.min_body_ratio.is_finite() || !(0.0..=1.0).contains(&self.min_body_ratio) {
            return Err(OrderBlockConfigError::InvalidMinBodyRatio);
        }
        if !self.min_range_multiplier.is_finite() || self.min_range_multiplier < 0.0 {
            return Err(OrderBlockConfigError::InvalidRangeMultiplier);
        }
        if !self.mitigation_depth_ratio.is_finite()
            || self.mitigation_depth_ratio <= 0.0
            || self.mitigation_depth_ratio > 1.0
        {
            return Err(OrderBlockConfigError::InvalidMitigationDepthRatio);
        }
        if self.max_age_bars == 0 {
            return Err(OrderBlockConfigError::ZeroMaxAgeBars);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScannerError {
    InvalidConfig(OrderBlockConfigError),
    InvalidPriceStep(PriceStep),
    InvalidBarRange { bar_index: usize },
    AlreadyCompletedBar { bar_index: usize },
    OutOfOrderBar { expected: usize, got: usize },
}

impl Display for ScannerError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConfig(err) => write!(f, "invalid scanner config: {err}"),
            Self::InvalidPriceStep(step) => {
                write!(f, "price_step must be positive, got {} units", step.units)
            }
            Self::InvalidBarRange { bar_index } => {
                write!(f, "bar {bar_index} has high < low")
            }
            Self::AlreadyCompletedBar { bar_index } => {
                write!(
                    f,
                    "bar {bar_index} is already completed and cannot be rewritten"
                )
            }
            Self::OutOfOrderBar { expected, got } => {
                write!(f, "out-of-order bar index: expected {expected}, got {got}")
            }
        }
    }
}

impl std::error::Error for ScannerError {}

impl From<OrderBlockConfigError> for ScannerError {
    fn from(value: OrderBlockConfigError) -> Self {
        Self::InvalidConfig(value)
    }
}

/// Bar index and timestamp at which a zone lifecycle event occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarEventRef {
    pub bar_index: usize,
    pub time: UnixMs,
}

/// Append-only state transition record for an [`OrderBlock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBlockTransition {
    pub bar_index: usize,
    pub time: UnixMs,
    pub from: Option<OrderBlockState>,
    pub to: OrderBlockState,
}

/// Confirmed displacement order block with append-only lifecycle history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderBlock {
    pub id: u64,
    pub direction: OrderBlockDirection,
    pub origin_index: usize,
    pub origin_time: UnixMs,
    pub confirmation_index: usize,
    pub confirmation_time: UnixMs,
    pub low_price: Price,
    pub high_price: Price,
    pub prior_range: (Price, Price),
    pub breakout_units: i64,
    pub state: OrderBlockState,
    pub touched_at: Option<BarEventRef>,
    pub closed_at: Option<BarEventRef>,
    pub transitions: Vec<OrderBlockTransition>,
}

impl OrderBlock {
    pub const fn kind(&self) -> ZoneKind {
        ZoneKind::OrderBlock
    }

    /// Price threshold inside `[low_price, high_price]` where the zone
    /// transitions to `Mitigated` when reached without invalidation.
    pub fn mitigation_price(&self, mitigation_depth_ratio: f64) -> Price {
        let span = i128::from(self.high_price.units) - i128::from(self.low_price.units);
        let depth = ((span as f64) * mitigation_depth_ratio)
            .round()
            .clamp(0.0, span as f64) as i128;
        let target_units = match self.direction {
            OrderBlockDirection::Bullish => i128::from(self.high_price.units) - depth,
            OrderBlockDirection::Bearish => i128::from(self.low_price.units) + depth,
        };
        Price::from_units(target_units as i64)
    }

    /// Returns the zone's state as of `bar_index` from its append-only
    /// transition log, or `None` prior to `confirmation_index`.
    pub fn state_at(&self, bar_index: usize) -> Option<OrderBlockState> {
        if bar_index < self.confirmation_index {
            return None;
        }
        let mut current = None;
        for transition in &self.transitions {
            if transition.bar_index <= bar_index {
                current = Some(transition.to);
            } else {
                break;
            }
        }
        current
    }

    fn apply_transition(&mut self, bar_index: usize, time: UnixMs, next: OrderBlockState) {
        if self.state.is_terminal() || self.state == next {
            return;
        }
        let prev = self.state;
        self.state = next;
        let event_ref = BarEventRef { bar_index, time };
        match next {
            OrderBlockState::Fresh => {}
            OrderBlockState::Touched => {
                if self.touched_at.is_none() {
                    self.touched_at = Some(event_ref);
                }
            }
            OrderBlockState::Mitigated
            | OrderBlockState::Invalidated
            | OrderBlockState::Expired => {
                self.closed_at = Some(event_ref);
            }
        }
        self.transitions.push(OrderBlockTransition {
            bar_index,
            time,
            from: Some(prev),
            to: next,
        });
    }
}

/// Summary of work performed by a single [`OrderBlockScanner::push_bar`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StepOutcome {
    pub accepted: bool,
    pub confirmed_zone_id: Option<u64>,
    pub transitioned_zones: usize,
}

/// Footprint stacked imbalance zone wrapper kept separate from order blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootprintImbalanceEntry {
    pub bar_index: usize,
    pub time: UnixMs,
    pub zone: StackedImbalanceZone,
}

impl FootprintImbalanceEntry {
    pub const fn kind(&self) -> ZoneKind {
        ZoneKind::FootprintImbalance
    }
}

/// Combined scan result over a [`KlineSeries`] keeping order blocks and
/// footprint imbalance zones in strictly separate collections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesZoneScan {
    pub closed_bar_count: usize,
    pub order_blocks: Vec<OrderBlock>,
    pub footprint_imbalance_zones: Vec<FootprintImbalanceEntry>,
}

/// Stateful completed-bar scanner for displacement order blocks.
///
/// Only `BarStatus::Completed` bars mutate state; forming bars are ignored,
/// already-completed bar indices cannot be rewritten, and terminal zone states
/// (`Mitigated`, `Invalidated`, `Expired`) are immutable.
#[derive(Debug, Clone)]
pub struct OrderBlockScanner {
    price_step: PriceStep,
    config: OrderBlockConfig,
    completed_bars: Vec<Kline>,
    order_blocks: Vec<OrderBlock>,
    emitted_origins: BTreeSet<(usize, OrderBlockDirection)>,
    next_id: u64,
}

impl OrderBlockScanner {
    pub fn new(price_step: PriceStep, config: OrderBlockConfig) -> Result<Self, ScannerError> {
        config.validate()?;
        if price_step.units <= 0 {
            return Err(ScannerError::InvalidPriceStep(price_step));
        }
        Ok(Self {
            price_step,
            config,
            completed_bars: Vec::new(),
            order_blocks: Vec::new(),
            emitted_origins: BTreeSet::new(),
            next_id: 1,
        })
    }

    pub fn config(&self) -> &OrderBlockConfig {
        &self.config
    }

    pub fn price_step(&self) -> PriceStep {
        self.price_step
    }

    pub fn completed_bar_count(&self) -> usize {
        self.completed_bars.len()
    }

    pub fn order_blocks(&self) -> &[OrderBlock] {
        &self.order_blocks
    }

    pub fn active_order_blocks(&self) -> impl Iterator<Item = &OrderBlock> {
        self.order_blocks.iter().filter(|ob| ob.state.is_active())
    }

    /// Convenience wrapper that pushes the next sequential completed bar.
    pub fn push_completed_kline(&mut self, kline: Kline) -> Result<StepOutcome, ScannerError> {
        let index = self.completed_bars.len();
        self.push_bar(ScannerBar::completed(index, kline))
    }

    /// Convenience wrapper representing the currently forming bar; guaranteed to
    /// leave all scanner state untouched.
    pub fn push_forming_kline(&mut self, kline: Kline) -> StepOutcome {
        let index = self.completed_bars.len();
        let _ = ScannerBar::forming(index, kline);
        StepOutcome::default()
    }

    /// Ingests one bar. Forming bars are ignored without side effects;
    /// completed bars must arrive strictly in sequential index order.
    pub fn push_bar(&mut self, bar: ScannerBar) -> Result<StepOutcome, ScannerError> {
        if bar.kline.high < bar.kline.low {
            return Err(ScannerError::InvalidBarRange {
                bar_index: bar.index,
            });
        }

        let expected = self.completed_bars.len();
        if bar.index < expected {
            return Err(ScannerError::AlreadyCompletedBar {
                bar_index: bar.index,
            });
        }

        if bar.status == BarStatus::Forming {
            if bar.index > expected {
                return Err(ScannerError::OutOfOrderBar {
                    expected,
                    got: bar.index,
                });
            }
            return Ok(StepOutcome::default());
        }

        if bar.index != expected {
            return Err(ScannerError::OutOfOrderBar {
                expected,
                got: bar.index,
            });
        }

        let transitioned_zones = self.advance_active_zones(bar.index, bar.kline);
        let confirmed_zone_id = self.detect_and_confirm(bar.index, bar.kline);
        self.completed_bars.push(bar.kline);

        Ok(StepOutcome {
            accepted: true,
            confirmed_zone_id,
            transitioned_zones,
        })
    }

    fn advance_active_zones(&mut self, bar_index: usize, kline: Kline) -> usize {
        let mut transitioned = 0;
        let max_age = self.config.max_age_bars;
        let mitigation_ratio = self.config.mitigation_depth_ratio;
        let invalidation_mode = self.config.invalidation_mode;

        // Zones are stored in confirmation order and every one has expired
        // `max_age + 1` bars after confirmation, so older zones are skipped.
        // This keeps long histories linear instead of quadratic.
        let first_live = self.order_blocks.partition_point(|zone| {
            bar_index.saturating_sub(zone.confirmation_index) > max_age.saturating_add(1)
        });
        for zone in &mut self.order_blocks[first_live..] {
            if zone.state.is_terminal() || bar_index <= zone.confirmation_index {
                continue;
            }
            let prev_state = zone.state;

            if bar_index - zone.confirmation_index > max_age {
                zone.apply_transition(bar_index, kline.time, OrderBlockState::Expired);
            } else if is_invalidated(zone, kline, invalidation_mode) {
                zone.apply_transition(bar_index, kline.time, OrderBlockState::Invalidated);
            } else {
                let mitigation_price = zone.mitigation_price(mitigation_ratio);
                if hits_mitigation(zone.direction, kline, mitigation_price) {
                    if zone.state == OrderBlockState::Fresh {
                        zone.apply_transition(bar_index, kline.time, OrderBlockState::Touched);
                    }
                    zone.apply_transition(bar_index, kline.time, OrderBlockState::Mitigated);
                } else if zone.state == OrderBlockState::Fresh && touches_zone(zone, kline) {
                    zone.apply_transition(bar_index, kline.time, OrderBlockState::Touched);
                }
            }

            if zone.state != prev_state {
                transitioned += 1;
            }
        }

        transitioned
    }

    fn detect_and_confirm(&mut self, confirm_index: usize, confirming: Kline) -> Option<u64> {
        if confirm_index < self.config.prior_range_bars {
            return None;
        }

        let bar_range_units = i128::from(confirming.high.units) - i128::from(confirming.low.units);
        if bar_range_units <= 0 {
            return None;
        }

        let direction = match confirming.close.units.cmp(&confirming.open.units) {
            std::cmp::Ordering::Greater => OrderBlockDirection::Bullish,
            std::cmp::Ordering::Less => OrderBlockDirection::Bearish,
            std::cmp::Ordering::Equal => return None,
        };

        let window_start = confirm_index - self.config.prior_range_bars;
        let prior_window = &self.completed_bars[window_start..confirm_index];
        let (prior_low, prior_high, range_sum) = prior_range_stats(prior_window)?;
        let prior_range_units = i128::from(prior_high.units) - i128::from(prior_low.units);

        let body_units =
            (i128::from(confirming.close.units) - i128::from(confirming.open.units)).abs();
        if (body_units as f64) + 1e-12 < self.config.min_body_ratio * (bar_range_units as f64) {
            return None;
        }

        if self.config.min_range_multiplier > 0.0 {
            let avg_prior_range = (range_sum as f64) / (prior_window.len() as f64);
            if (bar_range_units as f64) + 1e-12 < self.config.min_range_multiplier * avg_prior_range
            {
                return None;
            }
        }

        let breakout_units = match direction {
            OrderBlockDirection::Bullish => {
                i128::from(confirming.close.units) - i128::from(prior_high.units)
            }
            OrderBlockDirection::Bearish => {
                i128::from(prior_low.units) - i128::from(confirming.close.units)
            }
        };

        let min_tick_units =
            i128::from(self.config.min_breakout_ticks) * i128::from(self.price_step.units);
        if breakout_units <= 0
            || breakout_units < min_tick_units
            || (breakout_units as f64) + 1e-12
                < (prior_range_units as f64) * self.config.min_breakout_range_ratio
        {
            return None;
        }

        let origin_index = self.find_last_opposing_bar(confirm_index, direction)?;
        if !self.emitted_origins.insert((origin_index, direction)) {
            return None;
        }

        let origin_bar = self.completed_bars[origin_index];
        let (low_price, high_price) = zone_bounds(origin_bar, self.config.zone_price_mode);
        let id = self.next_id;
        self.next_id += 1;

        self.order_blocks.push(OrderBlock {
            id,
            direction,
            origin_index,
            origin_time: origin_bar.time,
            confirmation_index: confirm_index,
            confirmation_time: confirming.time,
            low_price,
            high_price,
            prior_range: (prior_low, prior_high),
            breakout_units: i64::try_from(breakout_units).unwrap_or(i64::MAX),
            state: OrderBlockState::Fresh,
            touched_at: None,
            closed_at: None,
            transitions: vec![OrderBlockTransition {
                bar_index: confirm_index,
                time: confirming.time,
                from: None,
                to: OrderBlockState::Fresh,
            }],
        });

        Some(id)
    }

    fn find_last_opposing_bar(
        &self,
        confirm_index: usize,
        direction: OrderBlockDirection,
    ) -> Option<usize> {
        let search_start = confirm_index.saturating_sub(self.config.opposing_bar_lookback);
        (search_start..confirm_index)
            .rev()
            .find(|&idx| is_opposing_bar(self.completed_bars[idx], direction))
    }
}

fn prior_range_stats(bars: &[Kline]) -> Option<(Price, Price, i128)> {
    let first = bars.first()?;
    let mut low = first.low;
    let mut high = first.high;
    let mut range_sum: i128 = 0;

    for bar in bars {
        low = low.min(bar.low);
        high = high.max(bar.high);
        range_sum += i128::from(bar.high.units) - i128::from(bar.low.units);
    }

    Some((low, high, range_sum))
}

fn is_opposing_bar(bar: Kline, direction: OrderBlockDirection) -> bool {
    match direction {
        OrderBlockDirection::Bullish => bar.close < bar.open,
        OrderBlockDirection::Bearish => bar.close > bar.open,
    }
}

fn zone_bounds(bar: Kline, mode: ZonePriceMode) -> (Price, Price) {
    match mode {
        ZonePriceMode::FullCandle => (bar.low, bar.high),
        ZonePriceMode::Body => (bar.open.min(bar.close), bar.open.max(bar.close)),
    }
}

fn is_invalidated(zone: &OrderBlock, bar: Kline, mode: InvalidationMode) -> bool {
    match (zone.direction, mode) {
        (OrderBlockDirection::Bullish, InvalidationMode::CloseBeyond) => bar.close < zone.low_price,
        (OrderBlockDirection::Bullish, InvalidationMode::WickBeyond) => bar.low < zone.low_price,
        (OrderBlockDirection::Bearish, InvalidationMode::CloseBeyond) => {
            bar.close > zone.high_price
        }
        (OrderBlockDirection::Bearish, InvalidationMode::WickBeyond) => bar.high > zone.high_price,
    }
}

fn hits_mitigation(direction: OrderBlockDirection, bar: Kline, mitigation_price: Price) -> bool {
    match direction {
        OrderBlockDirection::Bullish => bar.low <= mitigation_price,
        OrderBlockDirection::Bearish => bar.high >= mitigation_price,
    }
}

fn touches_zone(zone: &OrderBlock, bar: Kline) -> bool {
    match zone.direction {
        OrderBlockDirection::Bullish => bar.low <= zone.high_price && bar.high >= zone.low_price,
        OrderBlockDirection::Bearish => bar.high >= zone.low_price && bar.low <= zone.high_price,
    }
}

/// Scans a slice of [`ScannerBar`]s using only `BarStatus::Completed` bars.
pub fn scan_bars(
    bars: &[ScannerBar],
    price_step: PriceStep,
    config: OrderBlockConfig,
) -> Result<Vec<OrderBlock>, ScannerError> {
    let mut scanner = OrderBlockScanner::new(price_step, config)?;
    for &bar in bars {
        scanner.push_bar(bar)?;
    }
    Ok(scanner.order_blocks)
}

/// Determines how many leading bars in `series` have closed as of `as_of`.
///
/// Mirrors the chart's closed-bar invariant: any bar with a successor is
/// closed, while the final bar is closed only once its time interval (`as_of`)
/// or tick-count accumulation has completed.
pub fn closed_bar_count_in_series(series: &KlineSeries, as_of: UnixMs) -> usize {
    let point_count = series.point_count();
    if point_count == 0 {
        return 0;
    }
    let last_index = point_count - 1;
    let Some(last) = series.point_at(last_index) else {
        return 0;
    };
    let last_closed = match series.basis() {
        Basis::Time(timeframe) => {
            last.kline
                .time
                .as_u64()
                .saturating_add(timeframe.to_milliseconds())
                <= as_of.as_u64()
        }
        Basis::Tick(count) => last.bar_delta_summary().event_count >= u64::from(count.0),
        Basis::Bar(_) => series.trade_bar_is_full(last_index),
    };
    if last_closed { point_count } else { last_index }
}

/// Scans completed bars of a [`KlineSeries`] for order blocks while keeping
/// footprint stacked imbalance zones in a separate collection.
pub fn scan_kline_series(
    series: &KlineSeries,
    as_of: UnixMs,
    ob_config: OrderBlockConfig,
    imbalance_config: Option<&StackedImbalanceConfig>,
) -> Result<SeriesZoneScan, ScannerError> {
    let closed_bar_count = closed_bar_count_in_series(series, as_of);
    let mut scanner = OrderBlockScanner::new(series.tick_size(), ob_config)?;
    let mut footprint_imbalance_zones = Vec::new();

    for index in 0..closed_bar_count {
        let Some(point) = series.point_at(index) else {
            break;
        };
        scanner.push_bar(ScannerBar::completed(index, *point.kline))?;
        if let Some(cfg) = imbalance_config {
            for zone in series.stacked_imbalance_zones(index, cfg) {
                footprint_imbalance_zones.push(FootprintImbalanceEntry {
                    bar_index: index,
                    time: point.kline.time,
                    zone,
                });
            }
        }
    }

    Ok(SeriesZoneScan {
        closed_bar_count,
        order_blocks: scanner.order_blocks,
        footprint_imbalance_zones,
    })
}

/// Hard bound on configured local alert rules per scanner instance.
pub const MAX_ALERT_RULES: usize = 128;
/// Hard bound on retained alert history entries (oldest entries are evicted FIFO).
pub const MAX_ALERT_HISTORY: usize = 256;
/// Hard bound on the persisted deduplication seen-set (oldest keys are evicted FIFO).
pub const MAX_ALERT_DEDUPE_SEEN: usize = 1024;

/// Composite rule key identifying a scanner alert rule by
/// `(venue, instrument, timeframe, zone_id, transition)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AlertRuleKey {
    pub venue: Venue,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub zone_id: String,
    pub transition: OrderBlockState,
}

impl AlertRuleKey {
    pub fn new(
        instrument: InstrumentId,
        timeframe: Timeframe,
        zone_id: impl Into<String>,
        transition: OrderBlockState,
    ) -> Self {
        Self {
            venue: instrument.venue,
            instrument,
            timeframe,
            zone_id: zone_id.into(),
            transition,
        }
    }

    pub fn from_parts(
        venue: Venue,
        instrument: InstrumentId,
        timeframe: Timeframe,
        zone_id: impl Into<String>,
        transition: OrderBlockState,
    ) -> Self {
        Self {
            venue,
            instrument,
            timeframe,
            zone_id: zone_id.into(),
            transition,
        }
    }

    pub fn matches_transition(&self, event: &ObservedZoneTransition) -> bool {
        self.venue == event.venue
            && self.instrument == event.instrument
            && self.timeframe == event.timeframe
            && self.zone_id == event.zone_id
            && self.transition == event.transition.to
    }
}

impl Display for AlertRuleKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} {} {} -> {}",
            self.venue, self.instrument, self.timeframe, self.zone_id, self.transition
        )
    }
}

/// Configured local alert rule with independent enable and mute flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertRule {
    pub id: u64,
    pub key: AlertRuleKey,
    pub enabled: bool,
    pub muted: bool,
}

impl AlertRule {
    pub fn summary_line(&self, availability: AlertAvailability) -> String {
        let state = match availability {
            AlertAvailability::Unavailable(reason) => format!("unavailable ({reason})"),
            AlertAvailability::Available => {
                if !self.enabled {
                    "disabled".to_string()
                } else if self.muted {
                    "muted".to_string()
                } else {
                    "armed".to_string()
                }
            }
        };
        format!("#{} [{}] {}", self.id, state, self.key)
    }
}

/// Deduplication identity combining the rule key (which holds venue, instrument,
/// timeframe, zone identity, and transition) with the confirming bar timestamp.
///
/// Using the confirming bar's timestamp rather than scan generation or relative
/// buffer index ensures both duplicate bar deliveries and reconnect replays
/// (`clear_state` + re-ingest with the same bar timestamps) resolve to the same key.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AlertDedupeKey {
    pub rule_key: AlertRuleKey,
    pub confirming_bar_time: UnixMs,
}

impl AlertDedupeKey {
    pub fn new(rule_key: AlertRuleKey, confirming_bar_time: UnixMs) -> Self {
        Self {
            rule_key,
            confirming_bar_time,
        }
    }

    pub fn zone_id(&self) -> &str {
        &self.rule_key.zone_id
    }

    pub fn transition(&self) -> OrderBlockState {
        self.rule_key.transition
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertRuleError {
    TooManyRules,
    DuplicateRule,
    EmptyZoneId,
}

impl Display for AlertRuleError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooManyRules => "maximum alert rule limit reached",
            Self::DuplicateRule => "alert rule already exists for this key",
            Self::EmptyZoneId => "zone identity cannot be empty",
        })
    }
}

impl std::error::Error for AlertRuleError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertUnavailableReason {
    AnalyticsPaused,
    MissingLag,
    MissingCoverage,
    GappedCoverage,
    StaleCoverage,
    StaleGeneration,
}

impl Display for AlertUnavailableReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AnalyticsPaused => "analytics paused",
            Self::MissingLag => "unknown lag",
            Self::MissingCoverage => "missing coverage",
            Self::GappedCoverage => "gapped coverage",
            Self::StaleCoverage => "stale coverage",
            Self::StaleGeneration => "stale generation",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertAvailability {
    Available,
    Unavailable(AlertUnavailableReason),
}

impl AlertAvailability {
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Validates required feed-quality inputs before evaluating any alert rules.
pub fn check_alert_availability(
    analytics_paused: bool,
    event_lag_ms: Option<u64>,
    coverage: Option<UpdateCoverage>,
    scan_generation: u64,
    current_generation: u64,
) -> AlertAvailability {
    if scan_generation != current_generation {
        return AlertAvailability::Unavailable(AlertUnavailableReason::StaleGeneration);
    }
    if analytics_paused {
        return AlertAvailability::Unavailable(AlertUnavailableReason::AnalyticsPaused);
    }
    if event_lag_ms.is_none() {
        return AlertAvailability::Unavailable(AlertUnavailableReason::MissingLag);
    }
    match coverage {
        None => AlertAvailability::Unavailable(AlertUnavailableReason::MissingCoverage),
        Some(UpdateCoverage::Gapped) => {
            AlertAvailability::Unavailable(AlertUnavailableReason::GappedCoverage)
        }
        Some(UpdateCoverage::Stale) => {
            AlertAvailability::Unavailable(AlertUnavailableReason::StaleCoverage)
        }
        Some(UpdateCoverage::Complete | UpdateCoverage::Snapshot | UpdateCoverage::Partial) => {
            AlertAvailability::Available
        }
    }
}

/// Zone lifecycle transition observed during a production scan of completed bars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedZoneTransition {
    pub venue: Venue,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub zone_id: String,
    pub direction: OrderBlockDirection,
    pub low_price: Price,
    pub high_price: Price,
    pub min_ticksize: exchange::unit::MinTicksize,
    pub transition: OrderBlockTransition,
    pub generation: Option<u64>,
    pub session: Option<SessionTag>,
    pub coverage: Option<UpdateCoverage>,
    pub stale: bool,
}

/// Recorded alert entry in bounded scanner history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertHistoryEntry {
    pub id: u64,
    pub rule_id: u64,
    pub rule_key: AlertRuleKey,
    pub bar_time: UnixMs,
    pub recorded_at_ms: UnixMs,
    pub bar_index: usize,
    pub generation: u64,
    pub lower: Price,
    pub upper: Price,
    pub min_ticksize: exchange::unit::MinTicksize,
    pub transition: OrderBlockState,
}

impl AlertHistoryEntry {
    pub fn summary_line(&self, time_label: &str) -> String {
        format!(
            "{} | {} {} [{}..{}] | {} | rule #{} ({})",
            time_label,
            self.rule_key.instrument,
            self.rule_key.timeframe,
            self.lower.to_string(self.min_ticksize),
            self.upper.to_string(self.min_ticksize),
            self.transition,
            self.rule_id,
            self.rule_key.zone_id,
        )
    }
}

/// Bounded local alert rule engine with deduplication and retained history.
///
/// Retention bounds:
/// - `rules`: capped at [`MAX_ALERT_RULES`].
/// - `history`: FIFO ring capped at [`MAX_ALERT_HISTORY`] with explicit
///   `history_evicted_count`.
/// - `seen_order` / `seen_set`: FIFO ring capped at [`MAX_ALERT_DEDUPE_SEEN`]
///   with explicit `dedupe_evicted_count`. Preserved across `clear_state`
///   reconnect resets so identical replayed transitions do not re-alert.
#[derive(Debug, Clone)]
pub struct AlertEngine {
    rules: Vec<AlertRule>,
    next_rule_id: u64,
    history: VecDeque<AlertHistoryEntry>,
    next_history_id: u64,
    history_evicted_count: u64,
    seen_order: VecDeque<AlertDedupeKey>,
    seen_set: FxHashSet<AlertDedupeKey>,
    dedupe_evicted_count: u64,
    deduped_count: u64,
    suppressed_muted_count: u64,
    suppressed_disabled_count: u64,
    suppressed_unavailable_count: u64,
    stale_generation_rejected_count: u64,
}

impl Default for AlertEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AlertEngine {
    pub fn new() -> Self {
        Self {
            rules: Vec::new(),
            next_rule_id: 1,
            history: VecDeque::new(),
            next_history_id: 1,
            history_evicted_count: 0,
            seen_order: VecDeque::new(),
            seen_set: FxHashSet::default(),
            dedupe_evicted_count: 0,
            deduped_count: 0,
            suppressed_muted_count: 0,
            suppressed_disabled_count: 0,
            suppressed_unavailable_count: 0,
            stale_generation_rejected_count: 0,
        }
    }

    pub fn rules(&self) -> &[AlertRule] {
        &self.rules
    }

    pub fn history(&self) -> &VecDeque<AlertHistoryEntry> {
        &self.history
    }

    pub fn history_evicted_count(&self) -> u64 {
        self.history_evicted_count
    }

    pub fn dedupe_len(&self) -> usize {
        self.seen_order.len()
    }

    pub fn dedupe_evicted_count(&self) -> u64 {
        self.dedupe_evicted_count
    }

    pub fn deduped_count(&self) -> u64 {
        self.deduped_count
    }

    pub fn suppressed_muted_count(&self) -> u64 {
        self.suppressed_muted_count
    }

    pub fn suppressed_disabled_count(&self) -> u64 {
        self.suppressed_disabled_count
    }

    pub fn suppressed_unavailable_count(&self) -> u64 {
        self.suppressed_unavailable_count
    }

    pub fn stale_generation_rejected_count(&self) -> u64 {
        self.stale_generation_rejected_count
    }

    pub fn note_stale_generation(&mut self) {
        self.stale_generation_rejected_count =
            self.stale_generation_rejected_count.saturating_add(1);
    }

    pub fn add_rule(&mut self, key: AlertRuleKey) -> Result<u64, AlertRuleError> {
        self.add_rule_with_baseline(key, &[])
    }

    /// Adds a rule and marks any already-observed transitions matching it as
    /// seen so only transitions occurring after creation can trigger alerts.
    pub fn add_rule_with_baseline(
        &mut self,
        key: AlertRuleKey,
        existing_transitions: &[ObservedZoneTransition],
    ) -> Result<u64, AlertRuleError> {
        if key.zone_id.trim().is_empty() {
            return Err(AlertRuleError::EmptyZoneId);
        }
        if self.rules.iter().any(|existing| existing.key == key) {
            return Err(AlertRuleError::DuplicateRule);
        }
        if self.rules.len() >= MAX_ALERT_RULES {
            return Err(AlertRuleError::TooManyRules);
        }
        let id = self.next_rule_id;
        self.next_rule_id = self.next_rule_id.saturating_add(1);
        self.mark_baseline_seen(&key, existing_transitions);
        self.rules.push(AlertRule {
            id,
            key,
            enabled: true,
            muted: false,
        });
        Ok(id)
    }

    pub fn set_rule_enabled(&mut self, rule_id: u64, enabled: bool) -> bool {
        self.set_rule_enabled_with_baseline(rule_id, enabled, &[])
    }

    pub fn set_rule_enabled_with_baseline(
        &mut self,
        rule_id: u64,
        enabled: bool,
        existing_transitions: &[ObservedZoneTransition],
    ) -> bool {
        let Some(pos) = self.rules.iter().position(|r| r.id == rule_id) else {
            return false;
        };
        let was_enabled = self.rules[pos].enabled;
        self.rules[pos].enabled = enabled;
        if !was_enabled && enabled {
            let key = self.rules[pos].key.clone();
            self.mark_baseline_seen(&key, existing_transitions);
        }
        true
    }

    pub fn set_rule_muted(&mut self, rule_id: u64, muted: bool) -> bool {
        self.set_rule_muted_with_baseline(rule_id, muted, &[])
    }

    pub fn set_rule_muted_with_baseline(
        &mut self,
        rule_id: u64,
        muted: bool,
        existing_transitions: &[ObservedZoneTransition],
    ) -> bool {
        let Some(pos) = self.rules.iter().position(|r| r.id == rule_id) else {
            return false;
        };
        let was_muted = self.rules[pos].muted;
        self.rules[pos].muted = muted;
        if was_muted && !muted {
            let key = self.rules[pos].key.clone();
            self.mark_baseline_seen(&key, existing_transitions);
        }
        true
    }

    pub fn delete_rule(&mut self, rule_id: u64) -> bool {
        let before = self.rules.len();
        self.rules.retain(|r| r.id != rule_id);
        self.rules.len() != before
    }

    fn mark_baseline_seen(
        &mut self,
        key: &AlertRuleKey,
        existing_transitions: &[ObservedZoneTransition],
    ) {
        for event in existing_transitions {
            if key.matches_transition(event) {
                self.record_seen(AlertDedupeKey::new(key.clone(), event.transition.time));
            }
        }
    }

    /// Evaluates observed zone transitions from a completed scan against all
    /// configured rules, enforcing generation-epoch checks, feed availability,
    /// per-rule mute/enable state, and bounded deduplication.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_scan_transitions(
        &mut self,
        scan_generation: u64,
        current_generation: u64,
        recorded_at_ms: UnixMs,
        analytics_paused: bool,
        event_lag_ms: Option<u64>,
        coverage_lookup: impl Fn(InstrumentId) -> Option<UpdateCoverage>,
        transitions: &[ObservedZoneTransition],
    ) -> Vec<AlertHistoryEntry> {
        if scan_generation != current_generation {
            self.note_stale_generation();
            return Vec::new();
        }
        if self.rules.is_empty() || transitions.is_empty() {
            return Vec::new();
        }

        let mut emitted = Vec::new();
        for event in transitions {
            if event.stale {
                self.note_stale_generation();
                continue;
            }
            if let Some(row_gen) = event.generation
                && row_gen != current_generation
            {
                self.note_stale_generation();
                continue;
            }
            let effective_coverage = event.coverage.or_else(|| coverage_lookup(event.instrument));
            let availability = check_alert_availability(
                analytics_paused,
                event_lag_ms,
                effective_coverage,
                event.generation.unwrap_or(scan_generation),
                current_generation,
            );

            for rule_idx in 0..self.rules.len() {
                if !self.rules[rule_idx].key.matches_transition(event) {
                    continue;
                }
                let rule_id = self.rules[rule_idx].id;
                let rule_key = self.rules[rule_idx].key.clone();
                let enabled = self.rules[rule_idx].enabled;
                let muted = self.rules[rule_idx].muted;
                let dedupe_key = AlertDedupeKey::new(rule_key.clone(), event.transition.time);

                if !availability.is_available() {
                    if self.record_seen(dedupe_key) {
                        self.suppressed_unavailable_count =
                            self.suppressed_unavailable_count.saturating_add(1);
                    }
                    continue;
                }
                if !enabled {
                    if self.record_seen(dedupe_key) {
                        self.suppressed_disabled_count =
                            self.suppressed_disabled_count.saturating_add(1);
                    }
                    continue;
                }
                if muted {
                    if self.record_seen(dedupe_key) {
                        self.suppressed_muted_count = self.suppressed_muted_count.saturating_add(1);
                    }
                    continue;
                }
                if !self.record_seen(dedupe_key) {
                    self.deduped_count = self.deduped_count.saturating_add(1);
                    continue;
                }

                let entry = AlertHistoryEntry {
                    id: self.next_history_id,
                    rule_id,
                    rule_key,
                    bar_time: event.transition.time,
                    recorded_at_ms,
                    bar_index: event.transition.bar_index,
                    generation: scan_generation,
                    lower: event.low_price,
                    upper: event.high_price,
                    min_ticksize: event.min_ticksize,
                    transition: event.transition.to,
                };
                self.next_history_id = self.next_history_id.saturating_add(1);
                self.push_history(entry.clone());
                emitted.push(entry);
            }
        }
        emitted
    }

    fn record_seen(&mut self, key: AlertDedupeKey) -> bool {
        if self.seen_set.contains(&key) {
            return false;
        }
        while self.seen_order.len() >= MAX_ALERT_DEDUPE_SEEN {
            if let Some(oldest) = self.seen_order.pop_front() {
                self.seen_set.remove(&oldest);
                self.dedupe_evicted_count = self.dedupe_evicted_count.saturating_add(1);
            }
        }
        self.seen_set.insert(key.clone());
        self.seen_order.push_back(key);
        true
    }

    fn push_history(&mut self, entry: AlertHistoryEntry) {
        while self.history.len() >= MAX_ALERT_HISTORY {
            self.history.pop_front();
            self.history_evicted_count = self.history_evicted_count.saturating_add(1);
        }
        self.history.push_back(entry);
    }
}

/// Explicit label for missing scanner inputs; never fabricated as `0` or blank.
pub const UNAVAILABLE_LABEL: &str = "unavailable";

const FLOW_UNITS_PER_POINT: i64 = 100_000;
const DISTANCE_MAX_POINTS: i64 = 10_000;
const DISTANCE_POINTS_PER_TICK: i64 = 5;
const DISTANCE_TICKS_AT_ZERO: i64 = 2_000;
const FRESHNESS_MAX_POINTS: i64 = 5_000;
const FLOW_MAX_POINTS: i64 = 5_000;

/// Distance from `price` to the nearest zone bound, in whole min ticks
/// (0 when inside the zone). Sub-tick remainders round up so a price one
/// fraction of a tick outside the bound is not reported as inside.
pub fn distance_ticks(
    price: Price,
    lower: Price,
    upper: Price,
    min_ticksize: exchange::unit::MinTicksize,
) -> u64 {
    if price.units >= lower.units && price.units <= upper.units {
        return 0;
    }
    let diff: i128 = if price.units < lower.units {
        i128::from(lower.units) - i128::from(price.units)
    } else {
        i128::from(price.units) - i128::from(upper.units)
    };
    let step = i128::from(Price::min_tick_units(min_ticksize)).max(1);
    ((diff + step - 1) / step) as u64
}

pub fn distance_contribution(distance_ticks: u64) -> i64 {
    let ticks = i64::try_from(distance_ticks).unwrap_or(i64::MAX);
    (DISTANCE_MAX_POINTS - ticks.min(DISTANCE_TICKS_AT_ZERO) * DISTANCE_POINTS_PER_TICK).max(0)
}

pub fn freshness_contribution(age_ms: u64) -> i64 {
    FRESHNESS_MAX_POINTS - (age_ms / 10).min(FRESHNESS_MAX_POINTS as u64) as i64
}

pub fn flow_contribution(observed_flow_units: i64) -> i64 {
    (observed_flow_units / FLOW_UNITS_PER_POINT).clamp(-FLOW_MAX_POINTS, FLOW_MAX_POINTS)
}

pub fn format_optional_coverage(coverage: Option<UpdateCoverage>) -> String {
    coverage.map_or_else(|| UNAVAILABLE_LABEL.to_string(), |c| c.to_string())
}

pub fn format_optional_session(session: Option<SessionTag>) -> String {
    session.map_or_else(|| UNAVAILABLE_LABEL.to_string(), |s| s.to_string())
}

pub fn format_optional_lag_ms(lag_ms: Option<u64>) -> String {
    lag_ms.map_or_else(|| UNAVAILABLE_LABEL.to_string(), |ms| format!("{ms}ms"))
}

/// Timestamped scanner input bar carrying provenance and completeness metadata.
/// A present `session` stamp is re-derived by [`HardenedScanner::push_feed_bar`]
/// from the bar timestamp (series session basis), never trusted as caller-guessed;
/// `None` stays unavailable rather than fabricated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScannerFeedBar {
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub price_step: PriceStep,
    pub min_ticksize: exchange::unit::MinTicksize,
    pub kline: Kline,
    pub status: BarStatus,
    pub generation: u64,
    pub session: Option<SessionTag>,
    pub coverage: Option<UpdateCoverage>,
    pub event_lag_ms: Option<u64>,
    pub observed_flow_units: Option<i64>,
}

/// Reason a feed bar was rejected from mutating scanner state or earlier rankings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedRejectReason {
    OutOfOrderTimestamp {
        last_time: UnixMs,
        got_time: UnixMs,
    },
    TimestampSealed {
        sealed_watermark: UnixMs,
        got_time: UnixMs,
    },
    StaleGeneration {
        expected: u64,
        got: u64,
    },
    StaleCoverage,
    FormingBar,
}

/// Scanner row stamped with generation, session, coverage, and alert availability.
/// Missing inputs remain `None` and format as `"unavailable"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StampedScannerRow {
    pub rank: usize,
    pub bar_time: UnixMs,
    pub zone_id: String,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub lower: Price,
    pub upper: Price,
    pub min_ticksize: exchange::unit::MinTicksize,
    pub generation: u64,
    pub session: Option<SessionTag>,
    pub coverage: Option<UpdateCoverage>,
    pub event_lag_ms: Option<u64>,
    pub stale: bool,
    pub distance_ticks: Option<u64>,
    pub age_ms: Option<u64>,
    pub observed_flow_units: Option<i64>,
    pub distance_contribution: Option<i64>,
    pub freshness_contribution: Option<i64>,
    pub flow_contribution: Option<i64>,
    pub total: Option<i64>,
    pub total_is_partial: bool,
    pub alert_availability: AlertAvailability,
}

impl StampedScannerRow {
    #[allow(clippy::too_many_arguments)]
    pub fn unavailable_placeholder(
        rank: usize,
        bar_time: UnixMs,
        zone_id: impl Into<String>,
        instrument: InstrumentId,
        timeframe: Timeframe,
        lower: Price,
        upper: Price,
        min_ticksize: exchange::unit::MinTicksize,
        generation: u64,
    ) -> Self {
        Self {
            rank,
            bar_time,
            zone_id: zone_id.into(),
            instrument,
            timeframe,
            lower,
            upper,
            min_ticksize,
            generation,
            session: None,
            coverage: None,
            event_lag_ms: None,
            stale: false,
            distance_ticks: None,
            age_ms: None,
            observed_flow_units: None,
            distance_contribution: None,
            freshness_contribution: None,
            flow_contribution: None,
            total: None,
            total_is_partial: true,
            alert_availability: AlertAvailability::Unavailable(AlertUnavailableReason::MissingLag),
        }
    }

    pub fn session_label(&self) -> String {
        format_optional_session(self.session)
    }

    pub fn coverage_label(&self) -> String {
        format_optional_coverage(self.coverage)
    }

    pub fn lag_label(&self) -> String {
        format_optional_lag_ms(self.event_lag_ms)
    }

    pub fn flow_label(&self) -> String {
        self.observed_flow_units
            .map_or_else(|| UNAVAILABLE_LABEL.to_string(), |units| units.to_string())
    }

    pub fn total_label(&self) -> String {
        self.total
            .map_or_else(|| UNAVAILABLE_LABEL.to_string(), |total| total.to_string())
    }

    pub fn summary_line(&self) -> String {
        let distance = match (self.distance_ticks, self.distance_contribution) {
            (Some(ticks), Some(points)) => format!("dist {ticks}t ({points:+})"),
            _ => format!("dist {UNAVAILABLE_LABEL}"),
        };
        let freshness = match self.freshness_contribution {
            Some(points) => format!("fresh {}ms ({points:+})", self.age_ms.unwrap_or(0)),
            None => format!("fresh {UNAVAILABLE_LABEL}"),
        };
        let flow = match (self.observed_flow_units, self.flow_contribution) {
            (Some(units), Some(points)) => format!("flow {units} ({points:+})"),
            _ => format!("flow {UNAVAILABLE_LABEL}"),
        };
        let total = match (self.total, self.total_is_partial) {
            (Some(total), true) => format!("partial total {total}"),
            (Some(total), false) => format!("total {total}"),
            (None, _) => format!("total {UNAVAILABLE_LABEL}"),
        };
        let stale_tag = if self.stale { " | STALE" } else { "" };
        format!(
            "#{} {} {} [{}..{}] {distance} + {freshness} + {flow} = {total} | gen {}{} | session {} | coverage {} | lag {}",
            self.rank,
            self.instrument,
            self.timeframe,
            self.lower.to_string(self.min_ticksize),
            self.upper.to_string(self.min_ticksize),
            self.generation,
            stale_tag,
            self.session_label(),
            self.coverage_label(),
            self.lag_label(),
        )
    }
}

/// Outcome of feeding one [`ScannerFeedBar`] into [`HardenedScanner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedStepResult {
    pub accepted: bool,
    pub reject_reason: Option<FeedRejectReason>,
    pub snapshot_time: Option<UnixMs>,
    pub stale_row: Option<StampedScannerRow>,
    pub emitted_alerts: Vec<AlertHistoryEntry>,
}

#[derive(Debug, Clone)]
struct SeriesInputState {
    ob_scanner: OrderBlockScanner,
    min_ticksize: exchange::unit::MinTicksize,
    last_completed_time: Option<UnixMs>,
    last_price: Option<Price>,
    last_seen_ms: Option<UnixMs>,
    last_generation: Option<u64>,
    last_session: Option<SessionTag>,
    last_coverage: Option<UpdateCoverage>,
    last_lag_ms: Option<u64>,
    cumulative_flow_units: Option<i64>,
}

/// Hardened multi-series scanner that stamps rows with `(generation, session,
/// coverage)`, preserves strict input order so later or out-of-order bars never
/// rewrite earlier rankings, suppresses alerts from stale/incomplete rows, and
/// surfaces `"unavailable"` instead of fabricated values for missing inputs.
#[derive(Debug, Clone)]
pub struct HardenedScanner {
    config: OrderBlockConfig,
    current_generation: u64,
    analytics_paused: bool,
    series: BTreeMap<(InstrumentId, Timeframe), SeriesInputState>,
    latest_global_time: Option<UnixMs>,
    rankings_by_time: BTreeMap<UnixMs, Vec<StampedScannerRow>>,
    stale_rows: Vec<StampedScannerRow>,
    alert_engine: AlertEngine,
}

impl HardenedScanner {
    pub fn new(config: OrderBlockConfig, initial_generation: u64) -> Result<Self, ScannerError> {
        config.validate()?;
        Ok(Self {
            config,
            current_generation: initial_generation,
            analytics_paused: false,
            series: BTreeMap::new(),
            latest_global_time: None,
            rankings_by_time: BTreeMap::new(),
            stale_rows: Vec::new(),
            alert_engine: AlertEngine::new(),
        })
    }

    pub fn current_generation(&self) -> u64 {
        self.current_generation
    }

    pub fn set_generation(&mut self, generation: u64) {
        self.current_generation = generation;
    }

    pub fn set_analytics_paused(&mut self, paused: bool) {
        self.analytics_paused = paused;
    }

    pub fn add_alert_rule(&mut self, key: AlertRuleKey) -> Result<u64, AlertRuleError> {
        self.alert_engine.add_rule(key)
    }

    pub fn rankings_at(&self, time: UnixMs) -> Option<&[StampedScannerRow]> {
        self.rankings_by_time.get(&time).map(Vec::as_slice)
    }

    pub fn latest_rankings(&self) -> Option<(UnixMs, &[StampedScannerRow])> {
        self.rankings_by_time
            .iter()
            .next_back()
            .map(|(time, rows)| (*time, rows.as_slice()))
    }

    pub fn stale_rows(&self) -> &[StampedScannerRow] {
        &self.stale_rows
    }

    pub fn alert_history(&self) -> &VecDeque<AlertHistoryEntry> {
        self.alert_engine.history()
    }

    pub fn alert_engine(&self) -> &AlertEngine {
        &self.alert_engine
    }

    fn build_stale_row(
        &self,
        bar: &ScannerFeedBar,
        availability: AlertAvailability,
    ) -> StampedScannerRow {
        let mut row = StampedScannerRow::unavailable_placeholder(
            0,
            bar.kline.time,
            format!(
                "stale:{}:{}:{}",
                bar.instrument,
                bar.timeframe.to_milliseconds(),
                bar.kline.time.as_u64()
            ),
            bar.instrument,
            bar.timeframe,
            bar.kline.low,
            bar.kline.high,
            bar.min_ticksize,
            bar.generation,
        );
        row.session = bar.session;
        row.coverage = bar.coverage;
        row.event_lag_ms = bar.event_lag_ms;
        row.observed_flow_units = bar.observed_flow_units;
        row.stale = true;
        row.alert_availability = availability;
        row
    }

    pub fn push_feed_bar(&mut self, bar: ScannerFeedBar) -> Result<FeedStepResult, ScannerError> {
        // Session identity is never caller-guessed: a present session stamp is
        // re-derived from the bar timestamp using the series session basis
        // (UTC day floor, matching `KlineSeries` session anchoring), never the
        // machine-local midnight. A missing (`None`) session stays missing and
        // renders unavailable downstream.
        let mut bar = bar;
        if bar.session.is_some() {
            bar.session = Some(SessionTag::from_exchange_time(bar.kline.time));
        }
        if bar.kline.high < bar.kline.low {
            return Err(ScannerError::InvalidBarRange { bar_index: 0 });
        }
        if bar.status == BarStatus::Forming {
            return Ok(FeedStepResult {
                accepted: false,
                reject_reason: Some(FeedRejectReason::FormingBar),
                snapshot_time: None,
                stale_row: None,
                emitted_alerts: Vec::new(),
            });
        }

        if bar.generation < self.current_generation {
            self.alert_engine.note_stale_generation();
            let stale_row = self.build_stale_row(
                &bar,
                AlertAvailability::Unavailable(AlertUnavailableReason::StaleGeneration),
            );
            self.stale_rows.push(stale_row.clone());
            return Ok(FeedStepResult {
                accepted: false,
                reject_reason: Some(FeedRejectReason::StaleGeneration {
                    expected: self.current_generation,
                    got: bar.generation,
                }),
                snapshot_time: None,
                stale_row: Some(stale_row),
                emitted_alerts: Vec::new(),
            });
        }
        if bar.generation > self.current_generation {
            self.current_generation = bar.generation;
        }

        if bar.coverage == Some(UpdateCoverage::Stale) {
            let stale_row = self.build_stale_row(
                &bar,
                AlertAvailability::Unavailable(AlertUnavailableReason::StaleCoverage),
            );
            self.stale_rows.push(stale_row.clone());
            return Ok(FeedStepResult {
                accepted: false,
                reject_reason: Some(FeedRejectReason::StaleCoverage),
                snapshot_time: None,
                stale_row: Some(stale_row),
                emitted_alerts: Vec::new(),
            });
        }

        let key = (bar.instrument, bar.timeframe);
        if let Some(existing) = self.series.get(&key)
            && let Some(last_time) = existing.last_completed_time
            && bar.kline.time <= last_time
        {
            let stale_row = self.build_stale_row(
                &bar,
                AlertAvailability::Unavailable(AlertUnavailableReason::StaleGeneration),
            );
            self.stale_rows.push(stale_row.clone());
            return Ok(FeedStepResult {
                accepted: false,
                reject_reason: Some(FeedRejectReason::OutOfOrderTimestamp {
                    last_time,
                    got_time: bar.kline.time,
                }),
                snapshot_time: None,
                stale_row: Some(stale_row),
                emitted_alerts: Vec::new(),
            });
        }

        if let Some(watermark) = self.latest_global_time
            && bar.kline.time < watermark
        {
            let stale_row = self.build_stale_row(
                &bar,
                AlertAvailability::Unavailable(AlertUnavailableReason::StaleGeneration),
            );
            self.stale_rows.push(stale_row.clone());
            return Ok(FeedStepResult {
                accepted: false,
                reject_reason: Some(FeedRejectReason::TimestampSealed {
                    sealed_watermark: watermark,
                    got_time: bar.kline.time,
                }),
                snapshot_time: None,
                stale_row: Some(stale_row),
                emitted_alerts: Vec::new(),
            });
        }

        if !self.series.contains_key(&key) {
            self.series.insert(
                key,
                SeriesInputState {
                    ob_scanner: OrderBlockScanner::new(bar.price_step, self.config)?,
                    min_ticksize: bar.min_ticksize,
                    last_completed_time: None,
                    last_price: None,
                    last_seen_ms: None,
                    last_generation: None,
                    last_session: None,
                    last_coverage: None,
                    last_lag_ms: None,
                    cumulative_flow_units: None,
                },
            );
        }

        let step_ms = bar.timeframe.to_milliseconds();
        let entry = self.series.get_mut(&key).expect("series initialized");
        let prev_transition_counts: Vec<(u64, usize)> = entry
            .ob_scanner
            .order_blocks()
            .iter()
            .map(|ob| (ob.id, ob.transitions.len()))
            .collect();
        if let Some(last_time) = entry.last_completed_time
            && bar.kline.time.as_u64().saturating_sub(last_time.as_u64()) != step_ms
        {
            // Time gap: reset detection buffer rather than splicing across missing bars.
            entry.ob_scanner = OrderBlockScanner::new(bar.price_step, self.config)?;
        }

        let next_idx = entry.ob_scanner.completed_bar_count();
        entry
            .ob_scanner
            .push_bar(ScannerBar::completed(next_idx, bar.kline))?;
        entry.last_completed_time = Some(bar.kline.time);
        entry.last_price = Some(bar.kline.close);
        entry.last_seen_ms = Some(bar.kline.time);
        entry.last_generation = Some(bar.generation);
        entry.last_session = bar.session;
        entry.last_coverage = bar.coverage;
        entry.last_lag_ms = bar.event_lag_ms;
        if let Some(flow) = bar.observed_flow_units {
            entry.cumulative_flow_units = Some(
                entry
                    .cumulative_flow_units
                    .unwrap_or(0)
                    .saturating_add(flow),
            );
        }

        let new_transitions = collect_new_transitions(
            &bar,
            entry.ob_scanner.order_blocks(),
            &prev_transition_counts,
        );

        let snapshot_time = bar.kline.time;
        self.latest_global_time = Some(
            self.latest_global_time
                .map_or(snapshot_time, |wm| wm.max(snapshot_time)),
        );

        let rows = self.build_ranked_rows(snapshot_time);
        // Only write the current frontier timestamp (`snapshot_time >= latest_global_time`),
        // preserving every earlier timestamp's ranking snapshot untouched.
        self.rankings_by_time.insert(snapshot_time, rows);

        let emitted_alerts = self.alert_engine.evaluate_scan_transitions(
            bar.generation,
            self.current_generation,
            snapshot_time,
            self.analytics_paused,
            bar.event_lag_ms,
            |_| bar.coverage,
            &new_transitions,
        );

        Ok(FeedStepResult {
            accepted: true,
            reject_reason: None,
            snapshot_time: Some(snapshot_time),
            stale_row: None,
            emitted_alerts,
        })
    }

    fn build_ranked_rows(&self, snapshot_time: UnixMs) -> Vec<StampedScannerRow> {
        let mut rows = Vec::new();
        for (&(instrument, timeframe), state) in &self.series {
            let Some(row_gen) = state.last_generation else {
                continue;
            };
            let row_stale = row_gen < self.current_generation
                || state.last_coverage == Some(UpdateCoverage::Stale);
            let availability = check_alert_availability(
                self.analytics_paused,
                state.last_lag_ms,
                state.last_coverage,
                row_gen,
                self.current_generation,
            );
            for block in state.ob_scanner.active_order_blocks() {
                let zone_id = format!(
                    "prod:{}:{}:{:?}:{}",
                    instrument,
                    timeframe.to_milliseconds(),
                    block.direction,
                    block.origin_time.as_u64()
                );
                let distance_ticks_val = state.last_price.map(|price| {
                    distance_ticks(price, block.low_price, block.high_price, state.min_ticksize)
                });
                let distance_pts = distance_ticks_val.map(distance_contribution);
                let age_ms = state
                    .last_seen_ms
                    .map(|seen| snapshot_time.as_u64().saturating_sub(seen.as_u64()));
                let freshness_pts = age_ms.map(freshness_contribution);
                let flow_pts = state.cumulative_flow_units.map(flow_contribution);
                let total = match (distance_pts, freshness_pts, flow_pts) {
                    (None, None, None) => None,
                    _ => Some(
                        distance_pts.unwrap_or(0)
                            + freshness_pts.unwrap_or(0)
                            + flow_pts.unwrap_or(0),
                    ),
                };
                let total_is_partial = distance_pts.is_none()
                    || freshness_pts.is_none()
                    || flow_pts.is_none()
                    || state.last_coverage.is_none()
                    || state.last_session.is_none()
                    || state.last_lag_ms.is_none();
                rows.push(StampedScannerRow {
                    rank: 0,
                    bar_time: snapshot_time,
                    zone_id,
                    instrument,
                    timeframe,
                    lower: block.low_price,
                    upper: block.high_price,
                    min_ticksize: state.min_ticksize,
                    generation: row_gen,
                    session: state.last_session,
                    coverage: state.last_coverage,
                    event_lag_ms: state.last_lag_ms,
                    stale: row_stale,
                    distance_ticks: distance_ticks_val,
                    age_ms,
                    observed_flow_units: state.cumulative_flow_units,
                    distance_contribution: distance_pts,
                    freshness_contribution: freshness_pts,
                    flow_contribution: flow_pts,
                    total,
                    total_is_partial,
                    alert_availability: availability,
                });
            }
        }
        rows.sort_by(|a, b| {
            // Superseded-generation / stale-coverage rows never rank above
            // current-generation rows, regardless of score.
            a.stale
                .cmp(&b.stale)
                .then_with(|| b.generation.cmp(&a.generation))
                .then_with(|| b.total.cmp(&a.total))
                .then_with(|| a.instrument.cmp(&b.instrument))
                .then_with(|| a.zone_id.cmp(&b.zone_id))
                .then_with(|| a.lower.units.cmp(&b.lower.units))
                .then_with(|| a.upper.units.cmp(&b.upper.units))
                .then_with(|| {
                    a.timeframe
                        .to_milliseconds()
                        .cmp(&b.timeframe.to_milliseconds())
                })
        });
        for (idx, row) in rows.iter_mut().enumerate() {
            row.rank = idx + 1;
        }
        rows
    }
}

fn collect_new_transitions(
    bar: &ScannerFeedBar,
    blocks: &[OrderBlock],
    prev_counts: &[(u64, usize)],
) -> Vec<ObservedZoneTransition> {
    let mut out = Vec::new();
    for block in blocks {
        let prev_len = prev_counts
            .iter()
            .find(|(id, _)| *id == block.id)
            .map_or(0, |(_, len)| *len);
        let zone_id = format!(
            "prod:{}:{}:{:?}:{}",
            bar.instrument,
            bar.timeframe.to_milliseconds(),
            block.direction,
            block.origin_time.as_u64()
        );
        for &transition in block.transitions.iter().skip(prev_len) {
            out.push(ObservedZoneTransition {
                venue: bar.instrument.venue,
                instrument: bar.instrument,
                timeframe: bar.timeframe,
                zone_id: zone_id.clone(),
                direction: block.direction,
                low_price: block.low_price,
                high_price: block.high_price,
                min_ticksize: bar.min_ticksize,
                transition,
                generation: Some(bar.generation),
                session: bar.session,
                coverage: bar.coverage,
                stale: bar.coverage == Some(UpdateCoverage::Stale),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::kline::series::{KlineSeries, SeriesColor};
    use exchange::{
        Ticker, TickerInfo, Timeframe, Trade, Volume, adapter::Exchange, unit::MinTicksize,
        unit::qty::Qty,
    };

    const STEP: PriceStep = PriceStep {
        units: 10_000_000_000, // 0.1
    };

    fn kline_at(bar_index: usize, open: f64, high: f64, low: f64, close: f64) -> Kline {
        let time = UnixMs::new((bar_index as u64 + 1) * 60_000);
        Kline::new(
            time,
            open,
            high,
            low,
            close,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            MinTicksize { power: -1 },
        )
    }

    fn base_config() -> OrderBlockConfig {
        OrderBlockConfig {
            prior_range_bars: 4,
            opposing_bar_lookback: 4,
            min_breakout_range_ratio: 0.25,
            min_breakout_ticks: 1,
            min_body_ratio: 0.5,
            min_range_multiplier: 1.2,
            zone_price_mode: ZonePriceMode::FullCandle,
            mitigation_depth_ratio: 0.5,
            invalidation_mode: InvalidationMode::CloseBeyond,
            max_age_bars: 10,
        }
    }

    #[test]
    fn displacement_fixture_confirms_last_opposing_bar_only_after_confirming_bar_closes() {
        let mut scanner = OrderBlockScanner::new(STEP, base_config()).expect("valid config");

        // Bars 0..=3 establish prior range [100.0, 104.0]; bar 2 is an earlier
        // bearish bar and bar 3 is the LAST opposing bearish bar before the move.
        let setup_bars = [
            kline_at(0, 101.0, 104.0, 100.5, 103.0),
            kline_at(1, 103.0, 103.5, 101.0, 102.0),
            kline_at(2, 102.0, 102.5, 100.5, 101.0),
            kline_at(3, 101.5, 102.0, 100.0, 100.5), // last opposing bar [100.0, 102.0]
        ];
        for (idx, bar) in setup_bars.into_iter().enumerate() {
            let outcome = scanner
                .push_bar(ScannerBar::completed(idx, bar))
                .expect("setup bar");
            assert_eq!(outcome.confirmed_zone_id, None);
        }
        assert!(scanner.order_blocks().is_empty());

        // Bar 4 is bullish but still inside prior range -> must NOT emit candidate.
        let non_displacing = kline_at(4, 100.5, 103.5, 100.5, 103.0);
        let outcome = scanner
            .push_bar(ScannerBar::completed(4, non_displacing))
            .expect("non-displacing bar");
        assert_eq!(outcome.confirmed_zone_id, None);
        assert!(
            scanner.order_blocks().is_empty(),
            "candidate must not be emitted before displacement confirms"
        );

        // Bar 5 while still forming breaks above prior high 104.0, but because
        // it is Forming, NO candidate may be emitted yet.
        let confirming = kline_at(5, 103.0, 109.0, 103.0, 108.0);
        let forming_outcome = scanner
            .push_bar(ScannerBar::forming(5, confirming))
            .expect("forming bar");
        assert!(!forming_outcome.accepted);
        assert_eq!(forming_outcome.confirmed_zone_id, None);
        assert!(
            scanner.order_blocks().is_empty(),
            "forming confirming bar must not emit an order block candidate"
        );

        // Once bar 5 closes as Completed, bar 3 (last opposing bar) is marked
        // as a Fresh candidate confirmed at bar 5.
        let closed_outcome = scanner
            .push_bar(ScannerBar::completed(5, confirming))
            .expect("completed confirming bar");
        assert!(closed_outcome.accepted);
        let ob_id = closed_outcome
            .confirmed_zone_id
            .expect("confirming bar should emit candidate");

        assert_eq!(scanner.order_blocks().len(), 1);
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.id, ob_id);
        assert_eq!(ob.kind(), ZoneKind::OrderBlock);
        assert_eq!(ob.direction, OrderBlockDirection::Bullish);
        assert_eq!(ob.origin_index, 3);
        assert_eq!(ob.confirmation_index, 5);
        assert_eq!(ob.low_price, Price::from_f64(100.0));
        assert_eq!(ob.high_price, Price::from_f64(102.0));
        assert_eq!(ob.state, OrderBlockState::Fresh);
        assert_eq!(ob.state_at(4), None);
        assert_eq!(ob.state_at(5), Some(OrderBlockState::Fresh));
    }

    #[test]
    fn bullish_lifecycle_fresh_touched_mitigated_and_terminal_immutability() {
        let mut scanner = OrderBlockScanner::new(STEP, base_config()).expect("valid config");
        let bars = [
            kline_at(0, 101.0, 104.0, 100.5, 103.0),
            kline_at(1, 103.0, 103.5, 101.0, 102.0),
            kline_at(2, 102.0, 102.5, 100.5, 101.0),
            kline_at(3, 101.5, 102.0, 100.0, 100.5), // OB [100.0, 102.0], mid = 101.0
            kline_at(4, 100.5, 108.5, 100.5, 108.0), // confirms at bar 4
        ];
        for bar in bars {
            scanner.push_completed_kline(bar).expect("seed bar");
        }
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Fresh);

        // Forming bar dipping into the zone must NOT transition state.
        let forming_touch = kline_at(5, 107.0, 107.0, 101.2, 104.0);
        let out = scanner.push_forming_kline(forming_touch);
        assert!(!out.accepted);
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Fresh);

        // Bar 5 completed touches proximal half (101.5 > 101.0 midpoint) -> Touched.
        scanner
            .push_completed_kline(kline_at(5, 107.0, 107.0, 101.5, 104.0))
            .expect("touch bar");
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.state, OrderBlockState::Touched);
        assert_eq!(ob.touched_at.map(|e| e.bar_index), Some(5));
        assert_eq!(ob.closed_at, None);

        // Bar 6 stays above mitigation depth -> stays Touched without duplicate transition.
        scanner
            .push_completed_kline(kline_at(6, 104.0, 105.0, 101.2, 103.5))
            .expect("second touch bar");
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Touched);
        assert_eq!(scanner.order_blocks()[0].transitions.len(), 2);

        // Bar 7 penetrates to midpoint 101.0 and closes inside/above 100.0 -> Mitigated.
        scanner
            .push_completed_kline(kline_at(7, 103.5, 104.0, 101.0, 102.5))
            .expect("mitigation bar");
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.state, OrderBlockState::Mitigated);
        assert_eq!(ob.closed_at.map(|e| e.bar_index), Some(7));

        // Bar 8 closes strictly below 100.0 -> terminal Mitigated state must NOT be rewritten.
        scanner
            .push_completed_kline(kline_at(8, 102.5, 102.5, 95.0, 96.0))
            .expect("post-mitigation breakdown bar");
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.state, OrderBlockState::Mitigated);
        assert_eq!(ob.closed_at.map(|e| e.bar_index), Some(7));
        assert_eq!(ob.state_at(4), Some(OrderBlockState::Fresh));
        assert_eq!(ob.state_at(5), Some(OrderBlockState::Touched));
        assert_eq!(ob.state_at(7), Some(OrderBlockState::Mitigated));
        assert_eq!(ob.state_at(8), Some(OrderBlockState::Mitigated));
        assert_eq!(
            ob.transitions
                .iter()
                .map(|t| (t.bar_index, t.to))
                .collect::<Vec<_>>(),
            vec![
                (4, OrderBlockState::Fresh),
                (5, OrderBlockState::Touched),
                (7, OrderBlockState::Mitigated),
            ]
        );
    }

    #[test]
    fn bearish_displacement_and_invalidation_lifecycle() {
        let mut scanner = OrderBlockScanner::new(STEP, base_config()).expect("valid config");
        let bars = [
            kline_at(0, 103.0, 104.0, 100.0, 101.0),
            kline_at(1, 101.0, 103.5, 100.5, 102.0),
            kline_at(2, 102.0, 103.0, 100.5, 101.5),
            kline_at(3, 101.5, 104.0, 101.0, 103.0), // last opposing bullish bar [101.0, 104.0]
            kline_at(4, 103.0, 103.0, 94.0, 95.0),   // bearish displacement confirms at bar 4
        ];
        for bar in bars {
            scanner.push_completed_kline(bar).expect("seed bar");
        }
        assert_eq!(scanner.order_blocks().len(), 1);
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.direction, OrderBlockDirection::Bearish);
        assert_eq!(ob.origin_index, 3);
        assert_eq!(ob.state, OrderBlockState::Fresh);

        // Bar 5 reaches into proximal bottom (101.5 < 102.5 mid) -> Touched.
        scanner
            .push_completed_kline(kline_at(5, 96.0, 101.5, 96.0, 99.0))
            .expect("touch bar");
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Touched);

        // Bar 6 closes strictly above 104.0 -> Invalidated.
        scanner
            .push_completed_kline(kline_at(6, 99.0, 106.0, 99.0, 105.0))
            .expect("invalidation bar");
        assert_eq!(
            scanner.order_blocks()[0].state,
            OrderBlockState::Invalidated
        );
        assert_eq!(
            scanner.order_blocks()[0].closed_at.map(|e| e.bar_index),
            Some(6)
        );

        // Bar 7 returns inside the zone -> must NOT rewrite Invalidated state.
        scanner
            .push_completed_kline(kline_at(7, 105.0, 105.0, 101.0, 102.0))
            .expect("post-invalidation bar");
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.state, OrderBlockState::Invalidated);
        assert_eq!(ob.closed_at.map(|e| e.bar_index), Some(6));
        assert_eq!(ob.state_at(4), Some(OrderBlockState::Fresh));
        assert_eq!(ob.state_at(5), Some(OrderBlockState::Touched));
        assert_eq!(ob.state_at(6), Some(OrderBlockState::Invalidated));
        assert_eq!(ob.state_at(7), Some(OrderBlockState::Invalidated));
    }

    #[test]
    fn expiry_lifecycle_and_immutability_after_expiry() {
        let mut cfg = base_config();
        cfg.max_age_bars = 3;
        let mut scanner = OrderBlockScanner::new(STEP, cfg).expect("valid config");

        let bars = [
            kline_at(0, 101.0, 104.0, 100.5, 103.0),
            kline_at(1, 103.0, 103.5, 101.0, 102.0),
            kline_at(2, 102.0, 102.5, 100.5, 101.0),
            kline_at(3, 101.5, 102.0, 100.0, 100.5),
            kline_at(4, 100.5, 108.5, 100.5, 108.0), // confirms at bar 4
        ];
        for bar in bars {
            scanner.push_completed_kline(bar).expect("seed bar");
        }

        // Bars 5, 6, 7 stay above 102.0 -> active through age 3.
        for idx in 5..=7 {
            scanner
                .push_completed_kline(kline_at(idx, 107.0, 108.0, 105.0, 107.5))
                .expect("active idle bar");
            assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Fresh);
        }

        // Forming bar at index 8 (age 4 > 3) must NOT expire it prematurely.
        scanner.push_forming_kline(kline_at(8, 107.0, 107.5, 106.0, 106.5));
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Fresh);

        // Completed bar at index 8 expires it even if it touches/breaks the zone.
        scanner
            .push_completed_kline(kline_at(8, 107.0, 107.0, 101.0, 101.5))
            .expect("expiry bar");
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Expired);
        assert_eq!(
            scanner.order_blocks()[0].closed_at.map(|e| e.bar_index),
            Some(8)
        );

        // Bar 9 closes below 100.0 -> must NOT rewrite Expired to Invalidated.
        scanner
            .push_completed_kline(kline_at(9, 101.5, 101.5, 95.0, 96.0))
            .expect("post-expiry bar");
        assert_eq!(scanner.order_blocks()[0].state, OrderBlockState::Expired);
        assert_eq!(
            scanner.order_blocks()[0].closed_at.map(|e| e.bar_index),
            Some(8)
        );
    }

    #[test]
    fn configurable_displacement_thresholds_gate_detection() {
        // Confirming bar closes only 0.4 above prior high 104.0 (prior range 4.0 -> 0.1x).
        let bars = [
            ScannerBar::completed(0, kline_at(0, 101.0, 104.0, 100.5, 103.0)),
            ScannerBar::completed(1, kline_at(1, 103.0, 103.5, 101.0, 102.0)),
            ScannerBar::completed(2, kline_at(2, 102.0, 102.5, 100.5, 101.0)),
            ScannerBar::completed(3, kline_at(3, 101.5, 102.0, 100.0, 100.5)),
            ScannerBar::completed(4, kline_at(4, 100.5, 104.6, 100.5, 104.4)),
        ];

        // Default min_breakout_range_ratio (0.25) rejects 0.4 / 4.0 = 0.10 breakout.
        let strict_obs = scan_bars(&bars, STEP, base_config()).expect("strict scan");
        assert!(strict_obs.is_empty());

        // Lowering min_breakout_range_ratio to 0.05 and min_range_multiplier to 1.0 accepts it.
        let mut permissive_cfg = base_config();
        permissive_cfg.min_breakout_range_ratio = 0.05;
        permissive_cfg.min_range_multiplier = 1.0;
        let permissive_obs = scan_bars(&bars, STEP, permissive_cfg).expect("permissive scan");
        assert_eq!(permissive_obs.len(), 1);
        assert_eq!(permissive_obs[0].origin_index, 3);
    }

    #[test]
    fn rejects_rewriting_completed_bars_and_prevents_duplicate_origin_confirmation() {
        let mut scanner = OrderBlockScanner::new(STEP, base_config()).expect("valid config");
        let bars = [
            kline_at(0, 101.0, 104.0, 100.5, 103.0),
            kline_at(1, 103.0, 103.5, 101.0, 102.0),
            kline_at(2, 102.0, 102.5, 100.5, 101.0),
            kline_at(3, 101.5, 102.0, 100.0, 100.5),
            kline_at(4, 100.5, 108.5, 100.5, 108.0), // confirms bar 3 at bar 4
        ];
        for bar in bars {
            scanner.push_completed_kline(bar).expect("seed bar");
        }
        assert_eq!(scanner.order_blocks().len(), 1);

        // Attempting to rewrite completed bar 4 fails with AlreadyCompletedBar.
        let err = scanner
            .push_bar(ScannerBar::completed(
                4,
                kline_at(4, 100.5, 101.0, 99.0, 99.5),
            ))
            .expect_err("cannot rewrite completed bar");
        assert_eq!(err, ScannerError::AlreadyCompletedBar { bar_index: 4 });

        // Out-of-order bar 6 before bar 5 fails.
        let err = scanner
            .push_bar(ScannerBar::completed(
                6,
                kline_at(6, 108.0, 112.0, 108.0, 111.0),
            ))
            .expect_err("cannot skip bar index");
        assert_eq!(
            err,
            ScannerError::OutOfOrderBar {
                expected: 5,
                got: 6
            }
        );

        // Bar 5 is another huge bullish bar: it must NOT re-emit bar 3 or
        // overwrite bar 3's confirmation_index = 4.
        let outcome = scanner
            .push_completed_kline(kline_at(5, 108.0, 115.0, 108.0, 114.5))
            .expect("follow-through bar");
        assert_eq!(outcome.confirmed_zone_id, None);
        assert_eq!(scanner.order_blocks().len(), 1);
        assert_eq!(scanner.order_blocks()[0].confirmation_index, 4);
    }

    #[test]
    fn order_blocks_remain_distinct_from_footprint_imbalance_zones() {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            1.0,
            None,
        );
        let basis = Basis::Time(Timeframe::M1);
        let tick_size = PriceStep::from(ticker_info.min_ticksize);
        let mut series =
            KlineSeries::new_with_basis(ticker_info, SeriesColor::default(), basis, tick_size);

        let dt = Timeframe::M1.to_milliseconds();
        // Bar 0..=3 form consolidation [100.0, 104.0]; bar 3 is bearish OB [100.0, 102.0].
        // Bar 4 confirms bullish displacement [100.5 -> 108.0].
        // Bar 5 is a non-displacing range bar that carries a stacked buy footprint imbalance
        // zone at [106.2, 106.4], AND bar 3 also carries an overlapping stacked buy imbalance
        // zone at [100.2, 100.4] inside [100.0, 102.0].
        // Bar 6 is a forming bar that must be excluded by `as_of`.
        let klines = [
            Kline::new(
                UnixMs::new(dt),
                101.0,
                104.0,
                100.5,
                103.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(2 * dt),
                103.0,
                103.5,
                101.0,
                102.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(3 * dt),
                102.0,
                102.5,
                100.5,
                101.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(4 * dt),
                101.5,
                102.0,
                100.0,
                100.5,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(5 * dt),
                100.5,
                108.5,
                100.5,
                108.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(6 * dt),
                106.0,
                107.0,
                106.0,
                106.5,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
            Kline::new(
                UnixMs::new(7 * dt),
                106.5,
                120.0,
                90.0,
                91.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker_info.min_ticksize,
            ),
        ];
        series.insert_klines(&klines, basis);

        // Seed diagonal buy stacked imbalance on bar 3 (overlapping OB [100.0, 102.0])
        // and bar 5 (no displacement on bar 5).
        let mut trades = Vec::new();
        for bar_time_mult in [4_u64, 6_u64] {
            let t = UnixMs::new(bar_time_mult * dt);
            let base = if bar_time_mult == 4 { 100.1 } else { 106.1 };
            for i in 0..4 {
                let p = Price::from_f64(base + (i as f64) * 0.1);
                trades.push(Trade::native(t, true, p, Qty::from_f64(1.0)));
                trades.push(Trade::native(t, false, p, Qty::from_f64(10.0)));
            }
        }
        // Also seed a stacked imbalance on forming bar 6 (mult 7) to ensure it is ignored.
        let t_forming = UnixMs::new(7 * dt);
        for i in 0..4 {
            let p = Price::from_f64(105.0 + (i as f64) * 0.1);
            trades.push(Trade::native(t_forming, true, p, Qty::from_f64(1.0)));
            trades.push(Trade::native(t_forming, false, p, Qty::from_f64(10.0)));
        }
        series.insert_time_trades(&trades);

        let imbalance_cfg = StackedImbalanceConfig::default();
        // `as_of` = 7 * dt + 10_000 (midway through bar 6, so bars 0..=5 are closed, bar 6 is forming).
        let as_of = UnixMs::new(7 * dt + 10_000);
        let scan = scan_kline_series(&series, as_of, base_config(), Some(&imbalance_cfg))
            .expect("series scan");

        assert_eq!(scan.closed_bar_count, 6);
        // Exactly 1 order block (origin bar 3, confirmed bar 4), NOT merged with bar 5's
        // footprint imbalance zone and NOT altered by bar 3's footprint imbalance bounds.
        assert_eq!(scan.order_blocks.len(), 1);
        let ob = &scan.order_blocks[0];
        assert_eq!(ob.kind(), ZoneKind::OrderBlock);
        assert_eq!(ob.origin_index, 3);
        assert_eq!(ob.low_price, Price::from_f64(100.0));
        assert_eq!(ob.high_price, Price::from_f64(102.0));
        // Forming bar 6 crashed to 91.0, which must NOT invalidate the OB while bar 6 is forming.
        assert_eq!(ob.state, OrderBlockState::Fresh);

        // Exactly 2 footprint imbalance zones (from closed bars 3 and 5), kept separate.
        assert_eq!(scan.footprint_imbalance_zones.len(), 2);
        assert!(
            scan.footprint_imbalance_zones
                .iter()
                .all(|z| z.kind() == ZoneKind::FootprintImbalance)
        );
        assert_eq!(scan.footprint_imbalance_zones[0].bar_index, 3);
        assert_eq!(scan.footprint_imbalance_zones[1].bar_index, 5);
    }

    #[test]
    fn body_zone_mode_wick_invalidation_and_config_validation() {
        let mut bad_cfg = base_config();
        bad_cfg.prior_range_bars = 0;
        assert_eq!(
            OrderBlockScanner::new(STEP, bad_cfg).unwrap_err(),
            ScannerError::InvalidConfig(OrderBlockConfigError::ZeroPriorRangeBars)
        );

        let mut cfg = base_config();
        cfg.zone_price_mode = ZonePriceMode::Body;
        cfg.invalidation_mode = InvalidationMode::WickBeyond;

        let mut scanner = OrderBlockScanner::new(STEP, cfg).expect("valid config");
        let bars = [
            kline_at(0, 101.0, 104.0, 100.5, 103.0),
            kline_at(1, 103.0, 103.5, 101.0, 102.0),
            kline_at(2, 102.0, 102.5, 100.5, 101.0),
            kline_at(3, 101.5, 102.0, 100.0, 100.5), // body [100.5, 101.5]
            kline_at(4, 100.5, 108.5, 100.5, 108.0), // confirms at bar 4
        ];
        for bar in bars {
            scanner.push_completed_kline(bar).expect("seed bar");
        }
        let ob = &scanner.order_blocks()[0];
        assert_eq!(ob.low_price, Price::from_f64(100.5));
        assert_eq!(ob.high_price, Price::from_f64(101.5));

        // Wick below body low (100.2 < 100.5) invalidates immediately even when close > 100.5.
        scanner
            .push_completed_kline(kline_at(5, 106.0, 106.0, 100.2, 102.0))
            .expect("wick invalidation bar");
        assert_eq!(
            scanner.order_blocks()[0].state,
            OrderBlockState::Invalidated
        );
    }

    fn test_instrument() -> InstrumentId {
        InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ))
    }

    fn observed_transition(
        inst: InstrumentId,
        zone_id: &str,
        bar_index: usize,
        bar_time_ms: u64,
        from: Option<OrderBlockState>,
        to: OrderBlockState,
    ) -> ObservedZoneTransition {
        ObservedZoneTransition {
            venue: inst.venue,
            instrument: inst,
            timeframe: Timeframe::M5,
            zone_id: zone_id.to_string(),
            direction: OrderBlockDirection::Bullish,
            low_price: Price::from_f64(100.0),
            high_price: Price::from_f64(102.0),
            min_ticksize: MinTicksize { power: -1 },
            transition: OrderBlockTransition {
                bar_index,
                time: UnixMs::new(bar_time_ms),
                from,
                to,
            },
            generation: None,
            session: None,
            coverage: None,
            stale: false,
        }
    }

    #[test]
    fn alert_engine_dedupes_duplicate_and_replay_and_respects_bounds() {
        let inst = test_instrument();
        let mut engine = AlertEngine::new();
        let key = AlertRuleKey::new(inst, Timeframe::M5, "zone-1", OrderBlockState::Touched);
        let rule_id = engine.add_rule(key.clone()).expect("add rule");
        assert_eq!(
            engine.add_rule(key.clone()),
            Err(AlertRuleError::DuplicateRule)
        );

        let event = observed_transition(
            inst,
            "zone-1",
            7,
            700_000,
            Some(OrderBlockState::Fresh),
            OrderBlockState::Touched,
        );
        // Stale generation -> no alert.
        let stale = engine.evaluate_scan_transitions(
            1,
            2,
            UnixMs::new(700_250),
            false,
            Some(50),
            |_| Some(UpdateCoverage::Complete),
            std::slice::from_ref(&event),
        );
        assert!(stale.is_empty());
        assert_eq!(engine.stale_generation_rejected_count(), 1);
        assert!(engine.history().is_empty());

        // Missing coverage -> no alert.
        let no_cov = engine.evaluate_scan_transitions(
            2,
            2,
            UnixMs::new(700_250),
            false,
            Some(50),
            |_| None,
            std::slice::from_ref(&event),
        );
        assert!(no_cov.is_empty());
        assert_eq!(engine.suppressed_unavailable_count(), 1);
        assert!(engine.history().is_empty());

        // Fresh event with a distinct timestamp + valid coverage -> alerts once.
        let event_valid = observed_transition(
            inst,
            "zone-1",
            8,
            800_000,
            Some(OrderBlockState::Fresh),
            OrderBlockState::Touched,
        );
        let emitted = engine.evaluate_scan_transitions(
            3,
            3,
            UnixMs::new(800_250),
            false,
            Some(50),
            |_| Some(UpdateCoverage::Complete),
            std::slice::from_ref(&event_valid),
        );
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].rule_id, rule_id);
        assert_eq!(engine.history().len(), 1);

        // Duplicate delivery and later generation replay with same confirming bar time -> 0 new alerts.
        let replay = engine.evaluate_scan_transitions(
            9,
            9,
            UnixMs::new(900_000),
            false,
            Some(50),
            |_| Some(UpdateCoverage::Complete),
            &[event_valid],
        );
        assert!(replay.is_empty());
        assert_eq!(engine.history().len(), 1);
        assert_eq!(engine.deduped_count(), 1);

        // Bounded history & dedupe eviction tracking.
        for idx in 0..(MAX_ALERT_DEDUPE_SEEN + 10) {
            let zone = format!("zone-cap-{idx}");
            let k = AlertRuleKey::new(inst, Timeframe::M5, &zone, OrderBlockState::Fresh);
            let mut local = AlertEngine::new();
            local.add_rule(k).unwrap();
            let _ = local;
            engine.record_seen(AlertDedupeKey::new(
                AlertRuleKey::new(inst, Timeframe::M5, &zone, OrderBlockState::Fresh),
                UnixMs::new(1_000_000 + idx as u64),
            ));
        }
        assert_eq!(engine.dedupe_len(), MAX_ALERT_DEDUPE_SEEN);
        assert!(engine.dedupe_evicted_count() > 0);
    }

    #[test]
    fn alert_engine_mute_and_delete_and_history_eviction() {
        let inst = test_instrument();
        let mut engine = AlertEngine::new();
        let r_touched = engine
            .add_rule(AlertRuleKey::new(
                inst,
                Timeframe::M5,
                "z1",
                OrderBlockState::Touched,
            ))
            .unwrap();
        let r_mitigated = engine
            .add_rule(AlertRuleKey::new(
                inst,
                Timeframe::M5,
                "z1",
                OrderBlockState::Mitigated,
            ))
            .unwrap();

        assert!(engine.set_rule_muted(r_touched, true));
        let ev_touched = observed_transition(
            inst,
            "z1",
            5,
            500_000,
            Some(OrderBlockState::Fresh),
            OrderBlockState::Touched,
        );
        let emitted = engine.evaluate_scan_transitions(
            1,
            1,
            UnixMs::new(500_100),
            false,
            Some(25),
            |_| Some(UpdateCoverage::Complete),
            std::slice::from_ref(&ev_touched),
        );
        assert!(emitted.is_empty());
        assert_eq!(engine.suppressed_muted_count(), 1);

        // Unmute and re-scan the same bar -> muted transition must NOT backfill.
        assert!(engine.set_rule_muted(r_touched, false));
        let ev_mitigated = observed_transition(
            inst,
            "z1",
            6,
            600_000,
            Some(OrderBlockState::Touched),
            OrderBlockState::Mitigated,
        );
        let emitted2 = engine.evaluate_scan_transitions(
            2,
            2,
            UnixMs::new(600_100),
            false,
            Some(25),
            |_| Some(UpdateCoverage::Complete),
            &[ev_touched, ev_mitigated],
        );
        assert_eq!(emitted2.len(), 1);
        assert_eq!(emitted2[0].rule_id, r_mitigated);
        assert_eq!(emitted2[0].transition, OrderBlockState::Mitigated);

        // Fill history past MAX_ALERT_HISTORY to verify FIFO eviction count.
        for i in 0..MAX_ALERT_HISTORY + 5 {
            engine.push_history(AlertHistoryEntry {
                id: 100 + i as u64,
                rule_id: r_mitigated,
                rule_key: AlertRuleKey::new(inst, Timeframe::M5, "z1", OrderBlockState::Mitigated),
                bar_time: UnixMs::new(700_000 + i as u64),
                recorded_at_ms: UnixMs::new(700_100 + i as u64),
                bar_index: 10 + i,
                generation: 2,
                lower: Price::from_f64(100.0),
                upper: Price::from_f64(102.0),
                min_ticksize: MinTicksize { power: -1 },
                transition: OrderBlockState::Mitigated,
            });
        }
        assert_eq!(engine.history().len(), MAX_ALERT_HISTORY);
        assert_eq!(engine.history_evicted_count(), 6);

        assert!(engine.delete_rule(r_touched));
        assert!(!engine.delete_rule(r_touched));
    }

    #[test]
    fn hardened_scanner_stamps_rows_preserves_earlier_rankings_and_suppresses_stale_alerts() {
        let btc_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let eth_info = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let btc = btc_info.instrument_id();
        let eth = eth_info.instrument_id();

        let mut scanner = HardenedScanner::new(base_config(), 2).expect("valid config");

        let make_feed = |info: TickerInfo,
                         idx: usize,
                         open: f64,
                         high: f64,
                         low: f64,
                         close: f64,
                         generation: u64,
                         coverage: Option<UpdateCoverage>,
                         lag_ms: Option<u64>,
                         flow: Option<i64>| {
            let kline = kline_at(idx, open, high, low, close);
            ScannerFeedBar {
                instrument: info.instrument_id(),
                timeframe: Timeframe::M1,
                price_step: STEP,
                min_ticksize: info.min_ticksize,
                kline,
                status: BarStatus::Completed,
                generation,
                session: Some(SessionTag::from_exchange_time(kline.time)),
                coverage,
                event_lag_ms: lag_ms,
                observed_flow_units: flow,
            }
        };

        let btc_seed = [
            (101.0, 104.0, 100.5, 103.0),
            (103.0, 103.5, 101.0, 102.0),
            (102.0, 102.5, 100.5, 101.0),
            (101.5, 102.0, 100.0, 100.5),
            (100.5, 108.5, 100.5, 108.0), // confirms BTC OB [100.0, 102.0] at idx 4
        ];
        let eth_seed = [
            (201.0, 204.0, 200.5, 203.0),
            (203.0, 203.5, 201.0, 202.0),
            (202.0, 202.5, 200.5, 201.0),
            (201.5, 202.0, 200.0, 200.5),
            (201.0, 203.5, 200.5, 203.0), // stays inside [200.0, 204.0], no breakout yet at idx 4
        ];

        for idx in 0..5 {
            let (bo, bh, bl, bc) = btc_seed[idx];
            let res_b = scanner
                .push_feed_bar(make_feed(
                    btc_info,
                    idx,
                    bo,
                    bh,
                    bl,
                    bc,
                    2,
                    Some(UpdateCoverage::Complete),
                    Some(40),
                    Some(200_000),
                ))
                .expect("btc seed");
            assert!(res_b.accepted);

            let (eo, eh, el, ec) = eth_seed[idx];
            let res_e = scanner
                .push_feed_bar(make_feed(
                    eth_info,
                    idx,
                    eo,
                    eh,
                    el,
                    ec,
                    2,
                    Some(UpdateCoverage::Complete),
                    Some(40),
                    Some(100_000),
                ))
                .expect("eth seed");
            assert!(res_e.accepted);
        }

        let t4 = kline_at(4, 0.0, 0.0, 0.0, 0.0).time;
        let rankings_t4_initial = scanner
            .rankings_at(t4)
            .expect("rankings at t4 must exist")
            .to_vec();
        assert_eq!(rankings_t4_initial.len(), 1);
        assert_eq!(rankings_t4_initial[0].instrument, btc);
        assert_eq!(rankings_t4_initial[0].generation, 2);
        assert_eq!(
            rankings_t4_initial[0].session,
            Some(SessionTag::from_exchange_time(t4))
        );
        assert_eq!(
            rankings_t4_initial[0].coverage,
            Some(UpdateCoverage::Complete)
        );
        assert!(!rankings_t4_initial[0].stale);

        let btc_zone_id = rankings_t4_initial[0].zone_id.clone();
        scanner
            .add_alert_rule(AlertRuleKey::new(
                btc,
                Timeframe::M1,
                btc_zone_id.clone(),
                OrderBlockState::Touched,
            ))
            .unwrap();
        scanner
            .add_alert_rule(AlertRuleKey::new(
                btc,
                Timeframe::M1,
                btc_zone_id.clone(),
                OrderBlockState::Mitigated,
            ))
            .unwrap();

        // Later bar at idx 5: ETH confirms its OB (closer to its zone -> higher score)
        // while BTC touches its OB -> Touched alert emits at t5.
        let res_btc_5 = scanner
            .push_feed_bar(make_feed(
                btc_info,
                5,
                108.0,
                108.0,
                101.5,
                107.0,
                2,
                Some(UpdateCoverage::Complete),
                Some(40),
                Some(200_000),
            ))
            .expect("btc bar 5");
        assert!(res_btc_5.accepted);
        assert_eq!(res_btc_5.emitted_alerts.len(), 1);
        assert_eq!(
            res_btc_5.emitted_alerts[0].transition,
            OrderBlockState::Touched
        );

        let res_eth_5 = scanner
            .push_feed_bar(make_feed(
                eth_info,
                5,
                202.5,
                209.0,
                202.5,
                208.5,
                2,
                Some(UpdateCoverage::Complete),
                Some(40),
                Some(500_000),
            ))
            .expect("eth bar 5");
        assert!(res_eth_5.accepted);

        let t5 = kline_at(5, 0.0, 0.0, 0.0, 0.0).time;
        let rankings_t5 = scanner.rankings_at(t5).expect("rankings at t5").to_vec();
        assert_eq!(rankings_t5.len(), 2);
        assert!(rankings_t5.iter().any(|r| r.instrument == eth));
        assert_eq!(
            scanner.rankings_at(t4).expect("rankings at t4 preserved"),
            rankings_t4_initial.as_slice(),
            "later bars must NEVER rewrite rankings for earlier timestamp t4"
        );

        // Stale-generation bar at idx 6 (gen 1 < current 2) hitting mitigation ->
        // rejected, stamped stale, NEVER alerts, and earlier rankings unchanged.
        let stale_gen_res = scanner
            .push_feed_bar(make_feed(
                btc_info,
                6,
                107.0,
                107.0,
                100.8,
                102.5,
                1,
                Some(UpdateCoverage::Complete),
                Some(40),
                Some(200_000),
            ))
            .expect("stale gen handled");
        assert!(!stale_gen_res.accepted);
        assert_eq!(
            stale_gen_res.reject_reason,
            Some(FeedRejectReason::StaleGeneration {
                expected: 2,
                got: 1,
            })
        );
        assert!(stale_gen_res.emitted_alerts.is_empty());
        let stale_row = stale_gen_res.stale_row.expect("stale row stamped");
        assert!(stale_row.stale);
        assert_eq!(stale_row.generation, 1);
        assert_eq!(
            stale_row.alert_availability,
            AlertAvailability::Unavailable(AlertUnavailableReason::StaleGeneration)
        );
        assert_eq!(scanner.alert_history().len(), 1);
        assert_eq!(
            scanner.rankings_at(t4).unwrap(),
            rankings_t4_initial.as_slice()
        );
        assert_eq!(scanner.rankings_at(t5).unwrap(), rankings_t5.as_slice());

        // Stale-coverage bar at idx 6 -> never alerts, earlier rankings unchanged.
        let stale_cov_res = scanner
            .push_feed_bar(make_feed(
                btc_info,
                6,
                107.0,
                107.0,
                100.8,
                102.5,
                2,
                Some(UpdateCoverage::Stale),
                Some(40),
                Some(200_000),
            ))
            .expect("stale cov handled");
        assert!(!stale_cov_res.accepted);
        assert_eq!(
            stale_cov_res.reject_reason,
            Some(FeedRejectReason::StaleCoverage)
        );
        assert!(stale_cov_res.emitted_alerts.is_empty());
        assert_eq!(scanner.alert_history().len(), 1);

        // Out-of-order bar (timestamp idx 3 < t5) -> rejected, never alerts, earlier rankings unchanged.
        let ooo_res = scanner
            .push_feed_bar(make_feed(
                btc_info,
                3,
                107.0,
                107.0,
                100.8,
                102.5,
                2,
                Some(UpdateCoverage::Complete),
                Some(40),
                Some(200_000),
            ))
            .expect("out of order handled");
        assert!(!ooo_res.accepted);
        assert!(matches!(
            ooo_res.reject_reason,
            Some(FeedRejectReason::OutOfOrderTimestamp { .. })
        ));
        assert!(ooo_res.emitted_alerts.is_empty());
        assert_eq!(scanner.alert_history().len(), 1);
        assert_eq!(
            scanner.rankings_at(t4).unwrap(),
            rankings_t4_initial.as_slice()
        );
        assert_eq!(scanner.rankings_at(t5).unwrap(), rankings_t5.as_slice());

        // A caller-guessed session stamp is re-derived from the bar timestamp
        // (series session basis), never trusted as supplied.
        let guessed_session = SessionTag::ContinuousUtc {
            day_start: UnixMs::new(86_400_000),
        };
        let mut guessed_bar = make_feed(
            btc_info,
            6,
            108.0,
            108.0,
            101.5,
            107.0,
            2,
            Some(UpdateCoverage::Complete),
            Some(40),
            Some(200_000),
        );
        guessed_bar.session = Some(guessed_session);
        let t6 = guessed_bar.kline.time;
        let res_guessed = scanner
            .push_feed_bar(guessed_bar)
            .expect("guessed session bar");
        assert!(res_guessed.accepted);
        let rows_t6 = scanner.rankings_at(t6).expect("rankings at t6");
        let btc_row_t6 = rows_t6
            .iter()
            .find(|r| r.instrument == btc)
            .expect("btc row at t6");
        assert_eq!(
            btc_row_t6.session,
            Some(SessionTag::from_exchange_time(t6)),
            "session must be derived from the bar timestamp, not caller-guessed"
        );
        assert_ne!(btc_row_t6.session, Some(guessed_session));

        // Advancing the generation via ETH makes BTC's row superseded: it must
        // never rank above the current-generation ETH row, whatever its score,
        // and earlier snapshots stay untouched.
        let res_eth_6 = scanner
            .push_feed_bar(make_feed(
                eth_info,
                6,
                208.5,
                209.0,
                208.0,
                208.5,
                3,
                Some(UpdateCoverage::Complete),
                Some(40),
                Some(100_000),
            ))
            .expect("eth gen3 bar");
        assert!(res_eth_6.accepted);
        let rows_after_advance = scanner
            .rankings_at(t6)
            .expect("rankings at t6 after generation advance")
            .to_vec();
        assert_eq!(rows_after_advance.len(), 2);
        assert_eq!(rows_after_advance[0].instrument, eth);
        assert_eq!(rows_after_advance[0].generation, 3);
        assert!(!rows_after_advance[0].stale);
        assert_eq!(rows_after_advance[1].instrument, btc);
        assert_eq!(rows_after_advance[1].generation, 2);
        assert!(rows_after_advance[1].stale);
        assert!(
            rows_after_advance[0].rank < rows_after_advance[1].rank,
            "current-generation rows must rank above superseded-generation rows"
        );
        assert_eq!(
            scanner.rankings_at(t4).unwrap(),
            rankings_t4_initial.as_slice()
        );
        assert_eq!(scanner.rankings_at(t5).unwrap(), rankings_t5.as_slice());
    }

    #[test]
    fn hardened_scanner_missing_inputs_read_unavailable_and_never_alert() {
        let btc_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let btc = btc_info.instrument_id();
        let mut scanner = HardenedScanner::new(base_config(), 1).expect("valid config");

        let seed = [
            (101.0, 104.0, 100.5, 103.0),
            (103.0, 103.5, 101.0, 102.0),
            (102.0, 102.5, 100.5, 101.0),
            (101.5, 102.0, 100.0, 100.5),
            (100.5, 108.5, 100.5, 108.0),
        ];
        for (idx, &(o, h, l, c)) in seed.iter().enumerate() {
            let kline = kline_at(idx, o, h, l, c);
            scanner
                .push_feed_bar(ScannerFeedBar {
                    instrument: btc,
                    timeframe: Timeframe::M1,
                    price_step: STEP,
                    min_ticksize: btc_info.min_ticksize,
                    kline,
                    status: BarStatus::Completed,
                    generation: 1,
                    session: Some(SessionTag::from_exchange_time(kline.time)),
                    coverage: Some(UpdateCoverage::Complete),
                    event_lag_ms: Some(25),
                    observed_flow_units: None,
                })
                .expect("seed bar");
        }
        let t4 = kline_at(4, 0.0, 0.0, 0.0, 0.0).time;
        let zone_id = scanner.rankings_at(t4).unwrap()[0].zone_id.clone();
        scanner
            .add_alert_rule(AlertRuleKey::new(
                btc,
                Timeframe::M1,
                zone_id,
                OrderBlockState::Touched,
            ))
            .unwrap();

        // Touching bar at idx 5 arrives with missing coverage, missing session, missing lag, missing flow.
        let touch_kline = kline_at(5, 108.0, 108.0, 101.5, 104.0);
        let res = scanner
            .push_feed_bar(ScannerFeedBar {
                instrument: btc,
                timeframe: Timeframe::M1,
                price_step: STEP,
                min_ticksize: btc_info.min_ticksize,
                kline: touch_kline,
                status: BarStatus::Completed,
                generation: 1,
                session: None,
                coverage: None,
                event_lag_ms: None,
                observed_flow_units: None,
            })
            .expect("missing-input bar");
        assert!(res.accepted);
        assert!(
            res.emitted_alerts.is_empty(),
            "missing coverage/lag must never alert"
        );
        assert!(scanner.alert_history().is_empty());

        let t5 = touch_kline.time;
        let rows_t5 = scanner.rankings_at(t5).expect("t5 rankings");
        assert_eq!(rows_t5.len(), 1);
        let row = &rows_t5[0];
        assert_eq!(row.generation, 1);
        assert_eq!(row.session, None);
        assert_eq!(row.coverage, None);
        assert_eq!(row.event_lag_ms, None);
        assert_eq!(row.observed_flow_units, None);
        assert_eq!(row.session_label(), "unavailable");
        assert_eq!(row.coverage_label(), "unavailable");
        assert_eq!(row.lag_label(), "unavailable");
        assert_eq!(row.flow_label(), "unavailable");
        let summary = row.summary_line();
        assert!(summary.contains("session unavailable"), "{summary}");
        assert!(summary.contains("coverage unavailable"), "{summary}");
        assert!(summary.contains("lag unavailable"), "{summary}");
        assert!(summary.contains("flow unavailable"), "{summary}");
        assert!(!summary.contains("flow 0"), "{summary}");
        assert!(!summary.contains("lag 0"), "{summary}");

        // A row with no scoring inputs at all must read total unavailable, never 0.
        let empty_score_row = StampedScannerRow::unavailable_placeholder(
            1,
            t5,
            "z-empty",
            btc,
            Timeframe::M5,
            Price::from_f64(100.0),
            Price::from_f64(102.0),
            btc_info.min_ticksize,
            1,
        );
        assert_eq!(empty_score_row.total, None);
        assert_eq!(empty_score_row.total_label(), "unavailable");
        assert!(empty_score_row.summary_line().contains("total unavailable"));
    }
}
