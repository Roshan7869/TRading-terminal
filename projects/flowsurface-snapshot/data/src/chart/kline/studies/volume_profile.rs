use super::{MAX_PROFILE_PRICE_ROWS, StudyDataSource};
use crate::chart::Basis;
use crate::chart::kline::poc::{NPoc, PocLineTracker, PocProfile, PointOfControl, busiest_row};
use crate::chart::kline::studies::analysis::NodeSettings;
use crate::config::theme::{ThemeColor, ThemeColorRole, ThemeColorShade};
use crate::session::{self, SessionKind};
use chrono::Datelike;
use exchange::{
    Kline, Timeframe, UnixMs,
    unit::price::{Price, PriceStep},
    unit::qty::Qty,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};

pub const DEFAULT_RECURRING_VOLUME_PROFILE_INTERVAL: Timeframe = Timeframe::M15;
pub const MIN_RECURRING_VOLUME_PROFILE_BASIS_MULTIPLIER: u64 = 4;
pub const DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT: u8 = 14;
pub const DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT: u8 = 20;
pub const DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT: u8 = 55;
pub const MIN_VOLUME_PROFILE_OPACITY_PERCENT: u8 = 5;
pub const MAX_VOLUME_PROFILE_OPACITY_PERCENT: u8 = 100;
pub const MIN_VOLUME_PROFILE_WIDTH_PERCENT: u8 = 5;
pub const MAX_VOLUME_PROFILE_WIDTH_PERCENT: u8 = 100;
pub const DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT: u8 = 70;
pub const MIN_VOLUME_PROFILE_VALUE_AREA_PERCENT: u8 = 5;
pub const MAX_VOLUME_PROFILE_VALUE_AREA_PERCENT: u8 = 100;

pub(super) fn default_volume_profile_width_percent() -> u8 {
    DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT
}

const fn default_show_volume_profile_poc() -> bool {
    false
}

const fn default_show_volume_profile_npoc() -> bool {
    true
}

const fn default_show_volume_profile_developing() -> bool {
    false
}

/// How a volume profile is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProfileDisplay {
    /// Buy and sell volume side by side, as before.
    #[default]
    BuySell,
    /// One bar of total volume per row, coloured by the value area.
    ValueArea,
    /// Only the delta of each row.
    Delta,
    /// Value area bars with the row's total volume written on them.
    Values,
}

impl Display for ProfileDisplay {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BuySell => formatter.write_str("Buy / sell"),
            Self::ValueArea => formatter.write_str("Value area"),
            Self::Delta => formatter.write_str("Delta"),
            Self::Values => formatter.write_str("Values"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeProfileColorSlot {
    Buy,
    Sell,
    NakedPoc,
    FilledPoc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeProfileColorSpec {
    pub label: &'static str,
    pub slot: VolumeProfileColorSlot,
}

const VOLUME_PROFILE_COLOR_SPECS: [VolumeProfileColorSpec; 4] = [
    VolumeProfileColorSpec {
        label: "Buy volume",
        slot: VolumeProfileColorSlot::Buy,
    },
    VolumeProfileColorSpec {
        label: "Sell volume",
        slot: VolumeProfileColorSlot::Sell,
    },
    VolumeProfileColorSpec {
        label: "NPOC",
        slot: VolumeProfileColorSlot::NakedPoc,
    },
    VolumeProfileColorSpec {
        label: "POC",
        slot: VolumeProfileColorSlot::FilledPoc,
    },
];

const KLINE_VOLUME_PROFILE_COLOR_SPECS: [VolumeProfileColorSpec; 4] = [
    VolumeProfileColorSpec {
        label: "Up volume",
        slot: VolumeProfileColorSlot::Buy,
    },
    VolumeProfileColorSpec {
        label: "Down volume",
        slot: VolumeProfileColorSlot::Sell,
    },
    VolumeProfileColorSpec {
        label: "NPOC",
        slot: VolumeProfileColorSlot::NakedPoc,
    },
    VolumeProfileColorSpec {
        label: "POC",
        slot: VolumeProfileColorSlot::FilledPoc,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeProfileColorConfig {
    pub buy: ThemeColor,
    pub sell: ThemeColor,
    pub naked_poc: ThemeColor,
    pub filled_poc: ThemeColor,
    #[serde(default = "default_show_volume_profile_poc")]
    pub show_poc: bool,
    #[serde(default = "default_show_volume_profile_npoc")]
    pub show_npoc: bool,
    /// Developing POC and value area lines through the current recurring period.
    #[serde(default = "default_show_volume_profile_developing")]
    pub show_developing: bool,
    /// High and low volume node markers.
    #[serde(default)]
    pub nodes: NodeSettings,
    #[serde(default)]
    pub display: ProfileDisplay,
}

impl Default for VolumeProfileColorConfig {
    fn default() -> Self {
        Self::defaults()
    }
}

impl VolumeProfileColorConfig {
    pub const fn defaults() -> Self {
        Self {
            buy: ThemeColor::new(ThemeColorRole::Neutral, ThemeColorShade::Strong),
            sell: ThemeColor::new(ThemeColorRole::Neutral, ThemeColorShade::Base),
            naked_poc: ThemeColor::new(ThemeColorRole::Danger, ThemeColorShade::Strong),
            filled_poc: ThemeColor::new(ThemeColorRole::Warning, ThemeColorShade::Base),
            show_poc: true,
            show_npoc: true,
            show_developing: false,
            nodes: NodeSettings::defaults(),
            display: ProfileDisplay::BuySell,
        }
    }

    pub const fn color_specs() -> &'static [VolumeProfileColorSpec] {
        &VOLUME_PROFILE_COLOR_SPECS
    }

    pub fn color_specs_for_source(
        source: StudyDataSource,
        schedule: VolumeProfileSchedule,
    ) -> &'static [VolumeProfileColorSpec] {
        let specs = match source {
            StudyDataSource::Kline => &KLINE_VOLUME_PROFILE_COLOR_SPECS,
            StudyDataSource::Trades => &VOLUME_PROFILE_COLOR_SPECS,
            StudyDataSource::OrderBook => return &[],
        };
        match schedule {
            VolumeProfileSchedule::VisibleRange => &specs[..2],
            VolumeProfileSchedule::Recurring { .. } | VolumeProfileSchedule::Session(_) => specs,
        }
    }

    pub const fn color_for(self, slot: VolumeProfileColorSlot) -> ThemeColor {
        match slot {
            VolumeProfileColorSlot::Buy => self.buy,
            VolumeProfileColorSlot::Sell => self.sell,
            VolumeProfileColorSlot::NakedPoc => self.naked_poc,
            VolumeProfileColorSlot::FilledPoc => self.filled_poc,
        }
    }

    pub const fn with_color(self, slot: VolumeProfileColorSlot, color: ThemeColor) -> Self {
        match slot {
            VolumeProfileColorSlot::Buy => Self { buy: color, ..self },
            VolumeProfileColorSlot::Sell => Self {
                sell: color,
                ..self
            },
            VolumeProfileColorSlot::NakedPoc => Self {
                naked_poc: color,
                ..self
            },
            VolumeProfileColorSlot::FilledPoc => Self {
                filled_poc: color,
                ..self
            },
        }
    }

    pub const fn with_show_poc(self, show_poc: bool) -> Self {
        Self { show_poc, ..self }
    }

    pub const fn with_show_npoc(self, show_npoc: bool) -> Self {
        Self { show_npoc, ..self }
    }

    pub const fn with_show_developing(self, show_developing: bool) -> Self {
        Self {
            show_developing,
            ..self
        }
    }

    pub const fn with_nodes(self, nodes: NodeSettings) -> Self {
        Self { nodes, ..self }
    }

    pub const fn with_display(self, display: ProfileDisplay) -> Self {
        Self { display, ..self }
    }
}

/// Longest bar a session profile accepts. The New York session opens on a
/// 30-minute edge, so only bars of 1 to 30 minutes fit it.
const fn session_max_basis_ms(kind: SessionKind) -> u64 {
    match kind {
        SessionKind::NewYorkCash => 30 * 60_000,
        SessionKind::Week => 4 * 3_600_000,
    }
}

/// Look-back for a session profile's POC lines. A New York session is under
/// 24 hours; a week is 7 days.
const fn session_profile_lookback_ms(kind: SessionKind) -> u64 {
    match kind {
        SessionKind::NewYorkCash => 86_400_000,
        SessionKind::Week => 7 * 86_400_000,
    }
}

/// Groups bars into profiles. Not saved: the schedule is what gets saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProfilePeriod {
    /// Fixed-length periods that start on a multiple of the timeframe.
    Fixed(Timeframe),
    /// The window of a market session. Bars outside it join no profile.
    Session(SessionKind),
}

impl ProfilePeriod {
    /// Window `(start, end)` that holds this bar time, or `None` when no
    /// window holds it.
    pub fn window_of(self, time: UnixMs) -> Option<(UnixMs, UnixMs)> {
        match self {
            Self::Fixed(interval) => {
                let start = time.floor_to(interval);
                Some((start, start.saturating_add(interval.to_milliseconds())))
            }
            Self::Session(kind) => {
                session::session_containing(kind, time).map(|window| (window.start, window.end))
            }
        }
    }

    /// How far back a visible profile can start and still be drawn.
    pub fn lookback_ms(self) -> u64 {
        match self {
            Self::Fixed(interval) => interval.to_milliseconds(),
            Self::Session(kind) => session_profile_lookback_ms(kind),
        }
    }

    /// End of the window that starts at `start`. For a session this is the
    /// session close, not `start` plus an interval.
    pub fn window_end(self, start: UnixMs) -> UnixMs {
        self.window_of(start).map_or(start, |(_, end)| end)
    }

    /// Windows `(start, end)` that overlap the range `[start, end)`, in time order.
    pub fn windows_overlapping(self, start: UnixMs, end: UnixMs) -> Vec<(UnixMs, UnixMs)> {
        match self {
            Self::Fixed(interval) => {
                let mut windows = Vec::new();
                let mut window_start = start.floor_to(interval);
                let window_end = end
                    .saturating_sub(1)
                    .floor_to(interval)
                    .offset_by_timeframe(interval, 1);
                while window_start < window_end {
                    let next = window_start.offset_by_timeframe(interval, 1);
                    if next <= window_start {
                        break;
                    }
                    windows.push((window_start, next));
                    window_start = next;
                }
                windows
            }
            Self::Session(kind) => session::windows_overlapping(kind, start, end)
                .into_iter()
                .map(|window| (window.start, window.end))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeProfileSchedule {
    VisibleRange,
    Recurring { interval: Timeframe },
    Session(SessionKind),
}

impl VolumeProfileSchedule {
    pub(super) const fn default_opacity_percent(self) -> u8 {
        match self {
            Self::VisibleRange => DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT,
            Self::Recurring { .. } | Self::Session(_) => {
                DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT
            }
        }
    }

    /// The profile grouping for this schedule. `None` for a visible range profile.
    pub fn period(self) -> Option<ProfilePeriod> {
        match self {
            Self::VisibleRange => None,
            Self::Recurring { interval } => Some(ProfilePeriod::Fixed(interval)),
            Self::Session(kind) => Some(ProfilePeriod::Session(kind)),
        }
    }

    pub fn recurring_intervals_for(basis: Basis) -> Vec<Timeframe> {
        let Some(minimum_interval) = Self::minimum_recurring_interval(basis) else {
            return Vec::new();
        };

        Timeframe::KLINE
            .iter()
            .copied()
            .filter(|interval| interval.to_milliseconds() >= minimum_interval.to_milliseconds())
            .collect()
    }

    pub fn minimum_recurring_interval(basis: Basis) -> Option<Timeframe> {
        let Basis::Time(basis_interval) = basis else {
            return None;
        };

        let minimum_interval_ms = basis_interval
            .to_milliseconds()
            .saturating_mul(MIN_RECURRING_VOLUME_PROFILE_BASIS_MULTIPLIER);

        Timeframe::KLINE
            .iter()
            .copied()
            .find(|interval| interval.to_milliseconds() >= minimum_interval_ms)
    }

    pub fn is_available(self, basis: Basis) -> bool {
        match (self, basis) {
            (Self::VisibleRange, Basis::Time(_)) => true,
            (Self::VisibleRange, Basis::Tick(_) | Basis::Bar(_)) => false,
            (Self::Recurring { .. }, Basis::Time(_)) => {
                Self::minimum_recurring_interval(basis).is_some()
            }
            (Self::Recurring { .. }, Basis::Tick(_) | Basis::Bar(_)) => false,
            (Self::Session(kind), Basis::Time(tf)) => {
                tf.to_milliseconds() <= session_max_basis_ms(kind)
            }
            (Self::Session(_), Basis::Tick(_) | Basis::Bar(_)) => false,
        }
    }

    pub fn is_interval_available(self, basis: Basis) -> bool {
        match (self, basis) {
            (Self::VisibleRange, _) => self.is_available(basis),
            (Self::Recurring { interval }, Basis::Time(_)) => {
                Self::minimum_recurring_interval(basis).is_some_and(|minimum_interval| {
                    interval.to_milliseconds() >= minimum_interval.to_milliseconds()
                })
            }
            (Self::Recurring { .. }, Basis::Tick(_) | Basis::Bar(_)) => false,
            (Self::Session(_), _) => self.is_available(basis),
        }
    }
}

impl Display for VolumeProfileSchedule {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VisibleRange => formatter.write_str("Visible Range"),
            Self::Recurring { interval } => write!(formatter, "Recurring {interval}"),
            Self::Session(kind) => write!(formatter, "{kind}"),
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub struct ProfileLevel {
    pub price: Price,
    pub positive_qty: Qty,
    pub negative_qty: Qty,
    pub unknown_qty: Qty,
}

impl ProfileLevel {
    pub fn total_qty(self) -> Qty {
        self.positive_qty + self.negative_qty + self.unknown_qty
    }

    pub fn classified_qty(self) -> Qty {
        self.positive_qty + self.negative_qty
    }

    pub fn delta_qty(self) -> Qty {
        Qty::from_units(
            self.positive_qty
                .units
                .saturating_sub(self.negative_qty.units),
        )
    }

    pub fn abs_delta_qty(self) -> Qty {
        Qty::from_units(self.delta_qty().units.saturating_abs())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProfileDistribution {
    pub levels: Vec<ProfileLevel>,
    pub max_qty: Qty,
    pub poc: Option<PointOfControl>,
    pub price_step: PriceStep,
}

impl ProfileDistribution {
    pub fn total_unknown_qty(&self) -> Qty {
        saturating_qty_from_i128(
            self.levels
                .iter()
                .map(|level| i128::from(level.unknown_qty.units))
                .sum(),
        )
    }

    pub fn total_volume(&self) -> Qty {
        saturating_qty_from_i128(
            self.levels
                .iter()
                .map(|level| i128::from(level.total_qty().units))
                .sum(),
        )
    }

    pub fn total_buy_qty(&self) -> Qty {
        saturating_qty_from_i128(
            self.levels
                .iter()
                .map(|level| i128::from(level.positive_qty.units))
                .sum(),
        )
    }

    pub fn total_sell_qty(&self) -> Qty {
        saturating_qty_from_i128(
            self.levels
                .iter()
                .map(|level| i128::from(level.negative_qty.units))
                .sum(),
        )
    }

    pub fn total_delta(&self) -> Qty {
        let total_buy: i128 = self
            .levels
            .iter()
            .map(|level| i128::from(level.positive_qty.units))
            .sum();
        let total_sell: i128 = self
            .levels
            .iter()
            .map(|level| i128::from(level.negative_qty.units))
            .sum();
        saturating_qty_from_i128(total_buy - total_sell)
    }

    pub fn value_area(&self, value_area_percent: u8) -> Option<ProfileValueArea> {
        let percent = value_area_percent.clamp(
            MIN_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            MAX_VOLUME_PROFILE_VALUE_AREA_PERCENT,
        );
        let (poc_price, _) = busiest_row(
            self.levels
                .iter()
                .map(|level| (level.price, level.total_qty())),
        )?;
        let poc_index = self
            .levels
            .iter()
            .position(|level| level.price == poc_price)?;

        let total_units: i128 = self
            .levels
            .iter()
            .map(|level| i128::from(level.total_qty().units))
            .sum();
        if total_units <= 0 {
            return None;
        }

        let target_units = (total_units * i128::from(percent) + 99) / 100;
        let mut low = poc_index;
        let mut high = poc_index;
        let mut covered_units = i128::from(self.levels[poc_index].total_qty().units);

        while covered_units < target_units {
            let lower = (low > 0).then(|| i128::from(self.levels[low - 1].total_qty().units));
            let upper = (high + 1 < self.levels.len())
                .then(|| i128::from(self.levels[high + 1].total_qty().units));
            match (lower, upper) {
                (None, None) => break,
                (Some(lower_vol), None) => {
                    low -= 1;
                    covered_units += lower_vol;
                }
                (None, Some(upper_vol)) => {
                    high += 1;
                    covered_units += upper_vol;
                }
                (Some(lower_vol), Some(upper_vol)) if lower_vol == upper_vol => {
                    let lower_distance = poc_index - (low - 1);
                    let upper_distance = (high + 1) - poc_index;
                    if upper_distance <= lower_distance {
                        high += 1;
                        covered_units += upper_vol;
                    } else {
                        low -= 1;
                        covered_units += lower_vol;
                    }
                }
                (Some(lower_vol), Some(upper_vol)) if lower_vol > upper_vol => {
                    low -= 1;
                    covered_units += lower_vol;
                }
                (Some(_), Some(upper_vol)) => {
                    high += 1;
                    covered_units += upper_vol;
                }
            }
        }

        Some(ProfileValueArea {
            vah: self.levels[high].price,
            val: self.levels[low].price,
            percent,
            volume: saturating_qty_from_i128(covered_units),
            total_volume: saturating_qty_from_i128(total_units),
        })
    }

    pub fn delta_profile(&self) -> DeltaProfile {
        let mut levels = Vec::with_capacity(self.levels.len());
        let mut total_buy: i128 = 0;
        let mut total_sell: i128 = 0;
        let mut total_unknown: i128 = 0;
        let mut max_abs_delta = Qty::ZERO;
        let mut delta_poc = None;
        let mut max_positive_delta: Option<(Price, Qty)> = None;
        let mut max_negative_delta: Option<(Price, Qty)> = None;

        for &level in &self.levels {
            let buy_qty = level.positive_qty;
            let sell_qty = level.negative_qty;
            let unknown_qty = level.unknown_qty;
            let delta_qty = level.delta_qty();
            let abs_delta = level.abs_delta_qty();

            total_buy += i128::from(buy_qty.units);
            total_sell += i128::from(sell_qty.units);
            total_unknown += i128::from(unknown_qty.units);

            if abs_delta > Qty::ZERO
                && (abs_delta > max_abs_delta
                    || (abs_delta == max_abs_delta
                        && delta_poc.is_none_or(|current_price| level.price > current_price)))
            {
                max_abs_delta = abs_delta;
                delta_poc = Some(level.price);
            }

            if delta_qty > Qty::ZERO
                && max_positive_delta.is_none_or(|(best_price, best_delta)| {
                    delta_qty > best_delta || (delta_qty == best_delta && level.price > best_price)
                })
            {
                max_positive_delta = Some((level.price, delta_qty));
            }

            if delta_qty < Qty::ZERO
                && max_negative_delta.is_none_or(|(best_price, best_delta)| {
                    delta_qty < best_delta || (delta_qty == best_delta && level.price > best_price)
                })
            {
                max_negative_delta = Some((level.price, delta_qty));
            }

            levels.push(DeltaProfileLevel {
                price: level.price,
                buy_qty,
                sell_qty,
                unknown_qty,
                delta_qty,
            });
        }

        DeltaProfile {
            levels,
            total_buy_qty: saturating_qty_from_i128(total_buy),
            total_sell_qty: saturating_qty_from_i128(total_sell),
            total_unknown_qty: saturating_qty_from_i128(total_unknown),
            total_delta: saturating_qty_from_i128(total_buy - total_sell),
            max_abs_delta,
            delta_poc,
            max_positive_delta,
            max_negative_delta,
        }
    }
}

fn saturating_qty_from_i128(units: i128) -> Qty {
    Qty::from_units(units.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
}

#[derive(Clone)]
pub(crate) struct ProfileAccumulator {
    levels: BTreeMap<Price, (Qty, Qty, Qty)>,
    max_qty: Qty,
    poc: Option<PointOfControl>,
    /// Another row holds as much as the POC row, so `poc` must be settled.
    tied: bool,
    price_step: PriceStep,
}

impl ProfileAccumulator {
    pub(crate) fn new(price_step: PriceStep) -> Self {
        Self {
            levels: BTreeMap::new(),
            max_qty: Qty::ZERO,
            poc: None,
            tied: false,
            price_step,
        }
    }

    pub(crate) fn add_volume(&mut self, price: Price, positive_qty: Qty, negative_qty: Qty) {
        self.add_volume_with_unknown(price, positive_qty, negative_qty, Qty::ZERO);
    }

    pub(crate) fn add_volume_with_unknown(
        &mut self,
        price: Price,
        positive_qty: Qty,
        negative_qty: Qty,
        unknown_qty: Qty,
    ) {
        let level = self
            .levels
            .entry(price)
            .or_insert((Qty::ZERO, Qty::ZERO, Qty::ZERO));
        level.0 += positive_qty;
        level.1 += negative_qty;
        level.2 += unknown_qty;

        let total_qty = level.0 + level.1 + level.2;
        self.max_qty = self.max_qty.max(total_qty);
        if self.poc.is_none_or(|current| total_qty > current.volume) {
            self.tied = false;
            self.poc = Some(PointOfControl {
                price,
                volume: total_qty,
                status: NPoc::None,
            });
        } else if self.poc.is_some_and(|current| current.price == price)
            && let Some(poc) = self.poc.as_mut()
        {
            poc.volume = total_qty;
        } else if self.poc.is_some_and(|current| current.volume == total_qty) {
            self.tied = true;
        }
    }

    fn settled_poc(&self) -> Option<PointOfControl> {
        let poc = self.poc?;
        if !self.tied {
            return Some(poc);
        }
        let rows = self
            .levels
            .iter()
            .map(|(price, (buy, sell, unknown))| (*price, *buy + *sell + *unknown));
        let (price, volume) = busiest_row(rows)?;
        Some(PointOfControl {
            price,
            volume,
            status: poc.status,
        })
    }

    pub(crate) fn distribution(&self) -> ProfileDistribution {
        ProfileDistribution {
            levels: self
                .levels
                .iter()
                .map(
                    |(&price, &(positive_qty, negative_qty, unknown_qty))| ProfileLevel {
                        price,
                        positive_qty,
                        negative_qty,
                        unknown_qty,
                    },
                )
                .collect(),
            max_qty: self.max_qty,
            poc: self.settled_poc(),
            price_step: self.price_step,
        }
    }

    pub(crate) fn finish(self) -> Option<ProfileDistribution> {
        if self.levels.is_empty() {
            return None;
        }

        let poc = self.settled_poc();
        let levels = self
            .levels
            .into_iter()
            .map(
                |(price, (positive_qty, negative_qty, unknown_qty))| ProfileLevel {
                    price,
                    positive_qty,
                    negative_qty,
                    unknown_qty,
                },
            )
            .collect();
        Some(ProfileDistribution {
            levels,
            max_qty: self.max_qty,
            poc,
            price_step: self.price_step,
        })
    }

    pub(crate) fn add_kline(&mut self, bar: &Kline) {
        let tick_size = self.price_step;
        let (up_total, down_total, unknown_total) = match bar.volume {
            exchange::Volume::BuySell(buy, sell) => (buy, sell, Qty::ZERO),
            exchange::Volume::Classified {
                native_buy,
                native_sell,
                inferred_buy,
                inferred_sell,
                unknown,
            } => (
                native_buy + inferred_buy,
                native_sell + inferred_sell,
                unknown,
            ),
            exchange::Volume::TotalOnly(total) => (Qty::ZERO, Qty::ZERO, total),
        };
        if up_total.is_zero() && down_total.is_zero() && unknown_total.is_zero() {
            return;
        }

        let low = bar.low.floor_to_step(tick_size);
        let high = bar.high.floor_to_step(tick_size);
        let Some(row_count) = Price::steps_between_inclusive(low, high, tick_size) else {
            return;
        };
        if row_count == 0 {
            return;
        }
        let row_count = i64::try_from(row_count).unwrap_or(i64::MAX);
        let up_row_volume = up_total.units / row_count;
        let up_remainder = up_total.units % row_count;
        let down_row_volume = down_total.units / row_count;
        let down_remainder = down_total.units % row_count;
        let unknown_row_volume = unknown_total.units / row_count;
        let unknown_remainder = unknown_total.units % row_count;

        for index in 0..row_count {
            let Some(price) = low.checked_add_steps(index, tick_size) else {
                break;
            };
            self.add_volume_with_unknown(
                price,
                Qty::from_units(up_row_volume + if index < up_remainder { 1 } else { 0 }),
                Qty::from_units(down_row_volume + if index < down_remainder { 1 } else { 0 }),
                Qty::from_units(unknown_row_volume + if index < unknown_remainder { 1 } else { 0 }),
            );
        }
    }
}

impl PocProfile for ProfileAccumulator {
    fn price_range(&self) -> Option<(Price, Price)> {
        self.levels
            .first_key_value()
            .zip(self.levels.last_key_value())
            .map(|((low, _), (high, _))| (*low, *high))
    }

    fn poc(&self) -> Option<PointOfControl> {
        self.settled_poc()
    }

    fn set_poc_status(&mut self, status: NPoc) {
        if let Some(poc) = self.poc.as_mut() {
            poc.status = status;
        }
    }
}

impl PocProfile for ProfileDistribution {
    fn price_range(&self) -> Option<(Price, Price)> {
        self.levels
            .first()
            .zip(self.levels.last())
            .map(|(low, high)| (low.price, high.price))
    }

    fn poc(&self) -> Option<PointOfControl> {
        self.poc
    }

    fn set_poc_status(&mut self, status: NPoc) {
        if let Some(poc) = self.poc.as_mut() {
            poc.status = status;
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnchoredProfileDistribution {
    pub start: UnixMs,
    pub end: UnixMs,
    pub distribution: ProfileDistribution,
}

impl AnchoredProfileDistribution {
    pub fn value_area(&self, value_area_percent: u8) -> Option<ProfileValueArea> {
        self.distribution.value_area(value_area_percent)
    }

    pub fn delta_profile(&self) -> DeltaProfile {
        self.distribution.delta_profile()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VolumeProfileAnchor {
    Session,
    Weekly,
}

impl VolumeProfileAnchor {
    pub const ALL: [Self; 2] = [Self::Session, Self::Weekly];

    pub fn floor(self, time: UnixMs) -> UnixMs {
        match self {
            Self::Session => time.floor_to(Timeframe::D1),
            Self::Weekly => {
                let Some(date_time) = time.as_datetime_utc() else {
                    return time.floor_to(Timeframe::D1);
                };
                let days_from_monday = u64::from(date_time.weekday().num_days_from_monday());
                UnixMs::new(
                    time.floor_to(Timeframe::D1)
                        .as_u64()
                        .saturating_sub(days_from_monday * Timeframe::D1.to_milliseconds()),
                )
            }
        }
    }

    pub fn offset(self, time: UnixMs, periods: i64) -> UnixMs {
        match self {
            Self::Session => time.offset_by_timeframe(Timeframe::D1, periods),
            Self::Weekly => time.offset_by_timeframe(Timeframe::D1, periods.saturating_mul(7)),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Weekly => "Weekly",
        }
    }
}

impl Display for VolumeProfileAnchor {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileValueArea {
    pub vah: Price,
    pub val: Price,
    pub percent: u8,
    pub volume: Qty,
    pub total_volume: Qty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeltaProfileLevel {
    pub price: Price,
    pub buy_qty: Qty,
    pub sell_qty: Qty,
    pub unknown_qty: Qty,
    pub delta_qty: Qty,
}

impl DeltaProfileLevel {
    pub fn abs_delta(self) -> Qty {
        Qty::from_units(self.delta_qty.units.saturating_abs())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeltaProfile {
    pub levels: Vec<DeltaProfileLevel>,
    pub total_buy_qty: Qty,
    pub total_sell_qty: Qty,
    pub total_unknown_qty: Qty,
    pub total_delta: Qty,
    pub max_abs_delta: Qty,
    pub delta_poc: Option<Price>,
    pub max_positive_delta: Option<(Price, Qty)>,
    pub max_negative_delta: Option<(Price, Qty)>,
}

fn kline_has_volume(bar: &Kline) -> bool {
    !bar.volume.total().is_zero()
}

pub fn kline_volume_profile(
    bars: &[Kline],
    earliest: UnixMs,
    latest: UnixMs,
    tick_size: PriceStep,
) -> Option<ProfileDistribution> {
    if tick_size.units <= 0 || earliest >= latest {
        return None;
    }

    let mut range: Option<(Price, Price)> = None;
    for bar in bars
        .iter()
        .filter(|bar| bar.time >= earliest && bar.time < latest && kline_has_volume(bar))
    {
        range = Some(match range {
            Some((low, high)) => (low.min(bar.low), high.max(bar.high)),
            None => (bar.low, bar.high),
        });
    }
    let (low, high) = range?;
    let price_step = tick_size.coarsened_to_fit(low, high, MAX_PROFILE_PRICE_ROWS)?;
    let mut accumulator = ProfileAccumulator::new(price_step);
    for &bar in bars
        .iter()
        .filter(|bar| bar.time >= earliest && bar.time < latest && kline_has_volume(bar))
    {
        accumulator.add_kline(&bar);
    }
    accumulator.finish()
}

pub fn recurring_kline_volume_profiles(
    bars: &[Kline],
    period: ProfilePeriod,
    earliest: UnixMs,
    latest: UnixMs,
    tick_size: PriceStep,
) -> Vec<AnchoredProfileDistribution> {
    if tick_size.units <= 0 || earliest >= latest {
        return Vec::new();
    }

    let mut index = RecurringKlineProfileIndex::new(period, tick_size);
    index.update(bars);
    index.visible_profiles(earliest, latest)
}

#[derive(Default)]
struct KlineProfileSession {
    bars: BTreeMap<UnixMs, Kline>,
    distribution: Option<ProfileDistribution>,
}

impl PocProfile for KlineProfileSession {
    fn price_range(&self) -> Option<(Price, Price)> {
        self.distribution.as_ref()?.price_range()
    }

    fn poc(&self) -> Option<PointOfControl> {
        self.distribution.as_ref()?.poc
    }

    fn set_poc_status(&mut self, status: NPoc) {
        if let Some(distribution) = &mut self.distribution {
            distribution.set_poc_status(status);
        }
    }
}

/// Retained candle sessions and their calculated volume distributions and POC lines.
pub struct RecurringKlineProfileIndex {
    period: ProfilePeriod,
    tick_size: PriceStep,
    profiles: BTreeMap<UnixMs, KlineProfileSession>,
    poc_lines: PocLineTracker,
}

impl RecurringKlineProfileIndex {
    pub fn new(period: ProfilePeriod, tick_size: PriceStep) -> Self {
        Self {
            period,
            tick_size,
            profiles: BTreeMap::new(),
            poc_lines: PocLineTracker::default(),
        }
    }

    /// Retained sessions that have a distribution to draw.
    pub fn distribution_count(&self) -> usize {
        self.profiles
            .values()
            .filter(|profile| profile.distribution.is_some())
            .count()
    }

    /// Start of the window that holds this bar time, or `None` when no window holds it.
    fn window_start(&self, time: UnixMs) -> Option<UnixMs> {
        self.period.window_of(time).map(|(start, _)| start)
    }

    /// Replaces a complete retained candle snapshot outside the live update path.
    /// Bars outside every window are ignored, so they never cause a rebuild.
    pub fn update(&mut self, bars: &[Kline]) -> bool {
        let bars = bars
            .iter()
            .filter(|bar| self.window_start(bar.time).is_some())
            .map(|bar| (bar.time, *bar))
            .collect::<BTreeMap<_, _>>();
        if self
            .profiles
            .values()
            .map(|profile| profile.bars.len())
            .sum::<usize>()
            == bars.len()
            && bars.values().all(|bar| {
                self.window_start(bar.time)
                    .and_then(|start| self.profiles.get(&start))
                    .and_then(|profile| profile.bars.get(&bar.time))
                    == Some(bar)
            })
        {
            return false;
        }
        self.profiles.clear();
        self.poc_lines = PocLineTracker::default();
        self.upsert_bars(&bars.into_values().collect::<Vec<_>>());
        true
    }

    pub fn upsert_bars(&mut self, bars: &[Kline]) -> bool {
        if bars.is_empty() {
            return false;
        }
        let previous_latest = self.latest_profile_range();
        let mut changed = BTreeSet::new();
        for &bar in bars {
            let Some(start) = self.window_start(bar.time) else {
                continue;
            };
            let profile = self.profiles.entry(start).or_default();
            if profile.bars.get(&bar.time) == Some(&bar) {
                continue;
            }
            profile.bars.insert(bar.time, bar);
            changed.insert(start);
        }
        self.recalculate_profiles(changed, previous_latest, false)
    }

    pub fn retain_range(&mut self, start: UnixMs, end: UnixMs) -> bool {
        let previous_latest = self.latest_profile_range();
        let mut changed = BTreeSet::new();
        let previous_count = self.profiles.len();
        self.profiles.retain(|profile_start, profile| {
            let previous_len = profile.bars.len();
            profile.bars.retain(|time, _| *time >= start && *time < end);
            if profile.bars.is_empty() {
                return false;
            }
            if profile.bars.len() != previous_len {
                changed.insert(*profile_start);
            }
            true
        });
        self.recalculate_profiles(
            changed,
            previous_latest,
            self.profiles.len() != previous_count,
        )
    }

    fn latest_profile_range(&self) -> Option<(UnixMs, (Price, Price))> {
        self.profiles
            .iter()
            .rev()
            .find_map(|(&start, profile)| profile.price_range().map(|range| (start, range)))
    }

    fn recalculate_profiles(
        &mut self,
        changed: BTreeSet<UnixMs>,
        previous_latest: Option<(UnixMs, (Price, Price))>,
        removed: bool,
    ) -> bool {
        for &start in &changed {
            let profile = self
                .profiles
                .get_mut(&start)
                .expect("changed profile exists");
            let bars = profile.bars.values().copied().collect::<Vec<_>>();
            profile.distribution =
                kline_volume_profile(&bars, start, self.period.window_end(start), self.tick_size);
        }
        if changed.is_empty() && !removed {
            return false;
        }

        let append_only = !removed
            && previous_latest.is_none_or(|(latest, (low, high))| {
                changed.iter().all(|start| *start >= latest)
                    && self
                        .profiles
                        .get(&latest)
                        .and_then(PocProfile::price_range)
                        .is_some_and(|(next_low, next_high)| next_low <= low && next_high >= high)
            });
        if append_only {
            for start in changed {
                self.poc_lines.process_profile(&mut self.profiles, start);
            }
        } else {
            self.poc_lines.rebuild(&mut self.profiles);
        }
        true
    }

    pub fn visible_profiles(
        &self,
        earliest: UnixMs,
        latest: UnixMs,
    ) -> Vec<AnchoredProfileDistribution> {
        if earliest >= latest {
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
                .and_then(|profile| profile.distribution.clone())
                .map(|distribution| AnchoredProfileDistribution {
                    start,
                    end,
                    distribution,
                })
        })
        .collect()
    }

    /// The newest retained session with a distribution, wherever it lies. A
    /// session left of the visible range is not in `visible_profiles`, but its
    /// value area and newest POC still run into the view.
    pub fn latest_profile(&self) -> Option<AnchoredProfileDistribution> {
        self.profiles.iter().rev().find_map(|(&start, profile)| {
            profile
                .distribution
                .clone()
                .map(|distribution| AnchoredProfileDistribution {
                    start,
                    end: self.period.window_end(start),
                    distribution,
                })
        })
    }
}

/// Windows `(start, end)` to draw for a visible range, in time order.
///
/// A session profile can start up to a day before the range (the look-back).
/// That profile is kept only when it still overlaps the range, or when a
/// visible POC line points at it.
pub(crate) fn visible_period_windows(
    period: ProfilePeriod,
    poc_lines: &PocLineTracker,
    profiles: &BTreeMap<UnixMs, impl PocProfile>,
    earliest: UnixMs,
    latest: UnixMs,
) -> Vec<(UnixMs, UnixMs)> {
    let starts = poc_lines.visible_starts(period.lookback_ms(), earliest, latest, profiles);
    let poc_line_starts = match period {
        ProfilePeriod::Fixed(_) => BTreeSet::new(),
        ProfilePeriod::Session(_) => poc_lines.poc_line_starts(earliest, latest),
    };
    starts
        .into_iter()
        .filter_map(|start| {
            let end = period.window_end(start);
            let keep = match period {
                ProfilePeriod::Fixed(_) => true,
                ProfilePeriod::Session(_) => end > earliest || poc_line_starts.contains(&start),
            };
            keep.then_some((start, end))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::Volume;

    fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> UnixMs {
        let date = chrono::NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
        let dt = date
            .and_hms_opt(hour, min, 0)
            .expect("valid time")
            .and_utc();
        UnixMs::from_millis(u64::try_from(dt.timestamp_millis()).expect("non-negative timestamp"))
    }

    #[test]
    fn saved_color_config_without_developing_lines_still_loads_with_them_off() {
        let saved = r##"{"buy":{"role":"Secondary","shade":"Strong"},"sell":{"role":"Secondary","shade":"Soft"},"naked_poc":{"role":"Warning","shade":"Strong"},"filled_poc":{"role":"Neutral","shade":"Strong"},"show_poc":true,"show_npoc":false}"##;
        let config: VolumeProfileColorConfig = serde_json::from_str(saved).unwrap();
        assert!(config.show_poc && !config.show_npoc);
        assert!(!config.show_developing);
        let round_trip = serde_json::to_string(&config.with_show_developing(true)).unwrap();
        let reloaded: VolumeProfileColorConfig = serde_json::from_str(&round_trip).unwrap();
        assert!(reloaded.show_developing);
    }

    #[test]
    fn saved_color_config_without_display_loads_as_buy_sell() {
        let saved = r##"{"buy":{"role":"Secondary","shade":"Strong"},"sell":{"role":"Secondary","shade":"Soft"},"naked_poc":{"role":"Warning","shade":"Strong"},"filled_poc":{"role":"Neutral","shade":"Strong"},"show_poc":true,"show_npoc":false,"show_developing":false}"##;
        let config: VolumeProfileColorConfig = serde_json::from_str(saved).unwrap();
        assert_eq!(config.display, ProfileDisplay::BuySell);
        let round_trip =
            serde_json::to_string(&config.with_display(ProfileDisplay::Values)).unwrap();
        let reloaded: VolumeProfileColorConfig = serde_json::from_str(&round_trip).unwrap();
        assert_eq!(reloaded.display, ProfileDisplay::Values);
        assert_eq!(
            serde_json::from_str::<ProfileDisplay>(r#""ValueArea""#).unwrap(),
            ProfileDisplay::ValueArea
        );
    }

    #[test]
    fn delta_profile_tracks_unknown_side_volume_without_dropping_it() {
        let tick_size = PriceStep {
            units: Price::from_f64(1.0).units,
        };
        let t0 = utc_ms(2026, 1, 5, 0, 0);
        let t1 = utc_ms(2026, 1, 5, 4, 0);
        let bars = vec![
            Kline {
                time: t0,
                open: Price::from_f64(100.0),
                high: Price::from_f64(100.0),
                low: Price::from_f64(100.0),
                close: Price::from_f64(100.0),
                volume: Volume::Classified {
                    native_buy: Qty::from_f64(10.0),
                    native_sell: Qty::from_f64(4.0),
                    inferred_buy: Qty::from_f64(2.0),
                    inferred_sell: Qty::from_f64(1.0),
                    unknown: Qty::from_f64(5.0),
                },
            },
            Kline {
                time: t1,
                open: Price::from_f64(101.0),
                high: Price::from_f64(101.0),
                low: Price::from_f64(101.0),
                close: Price::from_f64(101.0),
                volume: Volume::Classified {
                    native_buy: Qty::ZERO,
                    native_sell: Qty::ZERO,
                    inferred_buy: Qty::ZERO,
                    inferred_sell: Qty::ZERO,
                    unknown: Qty::from_f64(8.0),
                },
            },
        ];

        let dist = kline_volume_profile(&bars, t0, utc_ms(2026, 1, 6, 0, 0), tick_size)
            .expect("distribution with unknown volume exists");
        assert_eq!(dist.total_volume(), Qty::from_f64(30.0));
        assert_eq!(dist.total_unknown_qty(), Qty::from_f64(13.0));
        assert_eq!(dist.total_buy_qty(), Qty::from_f64(12.0));
        assert_eq!(dist.total_sell_qty(), Qty::from_f64(5.0));
        assert_eq!(dist.total_delta(), Qty::from_f64(7.0));

        let delta = dist.delta_profile();
        assert_eq!(delta.total_buy_qty, Qty::from_f64(12.0));
        assert_eq!(delta.total_sell_qty, Qty::from_f64(5.0));
        assert_eq!(delta.total_unknown_qty, Qty::from_f64(13.0));
        assert_eq!(delta.total_delta, Qty::from_f64(7.0));
        assert_eq!(delta.delta_poc, Some(Price::from_f64(100.0)));
        assert_eq!(delta.levels.len(), 2);
        assert_eq!(delta.levels[0].unknown_qty, Qty::from_f64(5.0));
        assert_eq!(delta.levels[0].delta_qty, Qty::from_f64(7.0));
        assert_eq!(delta.levels[1].unknown_qty, Qty::from_f64(8.0));
        assert_eq!(delta.levels[1].delta_qty, Qty::ZERO);
    }

    fn one_price_step() -> PriceStep {
        PriceStep {
            units: Price::from_f64(1.0).units,
        }
    }

    #[test]
    fn total_only_bars_produce_drawable_levels_with_poc() {
        let bars: Vec<Kline> = (0..4)
            .map(|index| {
                let price = Price::from_f64(100.0 + index as f64);
                Kline {
                    time: utc_ms(2026, 1, 5, index as u32, 0),
                    open: price,
                    high: price,
                    low: price,
                    close: price,
                    volume: Volume::TotalOnly(Qty::from_f64(100.0)),
                }
            })
            .collect();

        let dist = kline_volume_profile(
            &bars,
            utc_ms(2026, 1, 5, 0, 0),
            utc_ms(2026, 1, 6, 0, 0),
            one_price_step(),
        )
        .expect("total-only bars produce a distribution");
        assert_eq!(dist.levels.len(), 4);
        assert!(
            dist.levels
                .iter()
                .all(|level| level.total_qty() > Qty::ZERO)
        );
        assert!(
            dist.levels
                .iter()
                .all(|level| level.classified_qty() == Qty::ZERO)
        );
        assert_eq!(dist.max_qty, Qty::from_f64(100.0));
        assert_eq!(dist.total_volume(), Qty::from_f64(400.0));
        // Evenly spread volume has its POC in the middle row.
        assert_eq!(dist.poc.map(|poc| poc.price), Some(Price::from_f64(102.0)));
    }

    #[test]
    fn mixed_level_counts_unknown_in_total_and_poc_but_not_classified() {
        let mut accumulator = ProfileAccumulator::new(one_price_step());
        let level_a = Price::from_f64(100.0);
        let level_b = Price::from_f64(101.0);
        accumulator.add_volume_with_unknown(
            level_a,
            Qty::from_f64(10.0),
            Qty::ZERO,
            Qty::from_f64(30.0),
        );
        accumulator.add_volume(level_b, Qty::from_f64(5.0), Qty::from_f64(5.0));
        let dist = accumulator.finish().expect("levels exist");

        let a = dist.levels[0];
        assert_eq!(a.total_qty(), Qty::from_f64(40.0));
        assert_eq!(a.classified_qty(), Qty::from_f64(10.0));
        assert_eq!(dist.max_qty, Qty::from_f64(40.0));
        assert_eq!(dist.poc.map(|poc| poc.price), Some(level_a));
        assert_eq!(dist.poc.map(|poc| poc.volume), Some(Qty::from_f64(40.0)));
    }

    #[test]
    fn unknown_only_level_is_listed_in_delta_profile_without_sides() {
        let mut accumulator = ProfileAccumulator::new(one_price_step());
        accumulator.add_volume(Price::from_f64(100.0), Qty::from_f64(5.0), Qty::ZERO);
        accumulator.add_volume_with_unknown(
            Price::from_f64(101.0),
            Qty::ZERO,
            Qty::ZERO,
            Qty::from_f64(7.0),
        );
        let dist = accumulator.finish().expect("levels exist");
        let delta = dist.delta_profile();

        assert_eq!(delta.levels.len(), 2);
        let unknown_only = delta.levels[1];
        assert_eq!(unknown_only.price, Price::from_f64(101.0));
        assert_eq!(unknown_only.unknown_qty, Qty::from_f64(7.0));
        assert_eq!(unknown_only.buy_qty, Qty::ZERO);
        assert_eq!(unknown_only.sell_qty, Qty::ZERO);
        assert_eq!(delta.total_unknown_qty, Qty::from_f64(7.0));
        assert!(dist.value_area(70).is_some());
    }
}

#[cfg(test)]
mod period_tests {
    use super::*;
    use crate::session::SessionKind;
    use exchange::Volume;

    const NY: ProfilePeriod = ProfilePeriod::Session(SessionKind::NewYorkCash);

    fn utc_ms(year: i32, month: u32, day: u32, hour: u32, min: u32) -> UnixMs {
        let date = chrono::NaiveDate::from_ymd_opt(year, month, day).expect("valid date");
        let dt = date
            .and_hms_opt(hour, min, 0)
            .expect("valid time")
            .and_utc();
        UnixMs::from_millis(u64::try_from(dt.timestamp_millis()).expect("non-negative timestamp"))
    }

    fn bar(time: UnixMs, price: f64, buy: f64, sell: f64) -> Kline {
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

    fn one_step() -> PriceStep {
        PriceStep {
            units: Price::from_f64(1.0).units,
        }
    }

    /// Monday 2024-01-15 bars: 14:25 out, 14:30 in, 20:55 in, 21:00 out.
    fn monday_bars() -> Vec<Kline> {
        vec![
            bar(utc_ms(2024, 1, 15, 14, 25), 99.0, 7.0, 0.0),
            bar(utc_ms(2024, 1, 15, 14, 30), 100.0, 5.0, 0.0),
            bar(utc_ms(2024, 1, 15, 20, 55), 101.0, 3.0, 2.0),
            bar(utc_ms(2024, 1, 15, 21, 0), 200.0, 9.0, 0.0),
        ]
    }

    fn total_volume(profile: &AnchoredProfileDistribution) -> Qty {
        profile.distribution.total_volume()
    }

    #[test]
    fn session_profile_takes_only_bars_inside_the_window() {
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        assert!(index.update(&monday_bars()));

        let profiles =
            index.visible_profiles(utc_ms(2024, 1, 15, 14, 0), utc_ms(2024, 1, 15, 22, 0));
        assert_eq!(profiles.len(), 1);
        let profile = &profiles[0];
        assert_eq!(profile.start, utc_ms(2024, 1, 15, 14, 30));
        assert_eq!(profile.end, utc_ms(2024, 1, 15, 21, 0));
        // The 14:25 bar (7) and the 21:00 bar (9) are outside, so only 5 + 5 counts.
        assert_eq!(total_volume(profile), Qty::from_f64(10.0));
        assert!(
            profile
                .distribution
                .price_range()
                .is_some_and(|(_, high)| high < Price::from_f64(150.0))
        );
    }

    #[test]
    fn two_sessions_give_two_profiles_keyed_by_their_starts() {
        let mut bars = monday_bars();
        bars.extend([
            bar(utc_ms(2024, 1, 16, 14, 30), 100.0, 4.0, 0.0),
            bar(utc_ms(2024, 1, 16, 20, 55), 100.0, 0.0, 1.0),
        ]);
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        index.update(&bars);
        let profiles = index.visible_profiles(utc_ms(2024, 1, 15, 0, 0), utc_ms(2024, 1, 17, 0, 0));
        let starts = profiles
            .iter()
            .map(|profile| profile.start)
            .collect::<Vec<_>>();
        assert_eq!(
            starts,
            vec![utc_ms(2024, 1, 15, 14, 30), utc_ms(2024, 1, 16, 14, 30)]
        );
        assert_eq!(total_volume(&profiles[1]), Qty::from_f64(5.0));
    }

    #[test]
    fn saturday_bars_give_no_profile_and_no_panic() {
        let bars = vec![
            bar(utc_ms(2024, 1, 13, 15, 0), 100.0, 5.0, 5.0),
            bar(utc_ms(2024, 1, 14, 15, 0), 100.0, 5.0, 5.0),
        ];
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        index.update(&bars);
        assert_eq!(index.distribution_count(), 0);
        assert!(
            index
                .visible_profiles(utc_ms(2024, 1, 12, 0, 0), utc_ms(2024, 1, 16, 0, 0))
                .is_empty()
        );
    }

    #[test]
    fn second_update_with_the_same_bars_changes_nothing() {
        let bars = monday_bars();
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        assert!(index.update(&bars));
        assert!(!index.update(&bars));
        assert!(!index.update(&bars));
    }

    #[test]
    fn profile_drawn_only_by_the_look_back_is_dropped() {
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        index.update(&monday_bars());
        // Tuesday 14:00 to 15:00: Monday's session ended on Monday, so it is not drawn.
        let profiles =
            index.visible_profiles(utc_ms(2024, 1, 16, 14, 0), utc_ms(2024, 1, 16, 15, 0));
        assert!(profiles.is_empty());
    }

    #[test]
    fn latest_session_is_found_off_screen_with_its_newest_poc_status() {
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        index.update(&monday_bars());
        // Tuesday 14:00 to 15:00 shows neither session, yet Monday is still the latest.
        assert!(
            index
                .visible_profiles(utc_ms(2024, 1, 16, 14, 0), utc_ms(2024, 1, 16, 15, 0))
                .is_empty()
        );
        let latest = index
            .latest_profile()
            .expect("monday session is the latest");
        assert_eq!(latest.start, utc_ms(2024, 1, 15, 14, 30));
        assert_eq!(latest.end, utc_ms(2024, 1, 15, 21, 0));
        assert_eq!(total_volume(&latest), Qty::from_f64(10.0));
        // With no later session the POC has no line yet: the view draws it as naked.
        assert_eq!(
            latest.distribution.poc.map(|poc| poc.status),
            Some(NPoc::None)
        );
    }

    #[test]
    fn no_latest_session_without_a_distribution() {
        let mut index = RecurringKlineProfileIndex::new(NY, one_step());
        index.update(&[bar(utc_ms(2024, 1, 13, 15, 0), 100.0, 5.0, 5.0)]);
        assert!(index.latest_profile().is_none());
    }

    #[test]
    fn fixed_daily_profile_matches_the_per_day_volume_profile() {
        // Deterministic pseudo-random bars over five days, some with no volume.
        let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let day0 = utc_ms(2024, 1, 15, 0, 0);
        let mut bars = Vec::new();
        for _ in 0..600 {
            let time =
                UnixMs::from_millis(day0.as_u64() + (next() % (5 * 86_400_000)) / 60_000 * 60_000);
            let price = 100.0 + (next() % 40) as f64;
            let buy = (next() % 50) as f64;
            let sell = (next() % 50) as f64;
            bars.push(bar(time, price, buy, sell));
        }
        // Klines have one bar per time, so keep the first bar for each time.
        bars.sort_by_key(|bar| bar.time);
        bars.dedup_by_key(|bar| bar.time);
        let period = ProfilePeriod::Fixed(Timeframe::D1);
        let mut index = RecurringKlineProfileIndex::new(period, one_step());
        index.update(&bars);

        for day in 0..5 {
            let start = UnixMs::from_millis(day0.as_u64() + day * 86_400_000);
            let end = start.offset_by_timeframe(Timeframe::D1, 1);
            let expected = kline_volume_profile(&bars, start, end, one_step());
            let actual = index
                .visible_profiles(start, end)
                .into_iter()
                .find(|profile| profile.start == start)
                .map(|profile| profile.distribution);
            match (expected, actual) {
                (None, None) => {}
                (Some(expected), Some(actual)) => {
                    assert_eq!(expected.total_volume(), actual.total_volume(), "day {day}");
                    assert_eq!(
                        expected.poc.map(|poc| poc.price),
                        actual.poc.map(|poc| poc.price),
                        "day {day}"
                    );
                    let levels = |distribution: &ProfileDistribution| {
                        distribution
                            .levels
                            .iter()
                            .map(|level| (level.price, level.total_qty()))
                            .collect::<Vec<_>>()
                    };
                    assert_eq!(levels(&expected), levels(&actual), "day {day}");
                }
                (expected, actual) => panic!(
                    "day {day}: expected {} profile, got {}",
                    expected.is_some(),
                    actual.is_some()
                ),
            }
        }
    }

    #[test]
    fn session_windows_for_a_friday_to_monday_range_are_two() {
        let windows = NY.windows_overlapping(utc_ms(2024, 1, 19, 0, 0), utc_ms(2024, 1, 22, 23, 0));
        assert_eq!(
            windows,
            vec![
                (utc_ms(2024, 1, 19, 14, 30), utc_ms(2024, 1, 19, 21, 0)),
                (utc_ms(2024, 1, 22, 14, 30), utc_ms(2024, 1, 22, 21, 0)),
            ]
        );
    }

    #[test]
    fn fixed_windows_are_the_interval_grid() {
        let windows = ProfilePeriod::Fixed(Timeframe::H1)
            .windows_overlapping(utc_ms(2024, 1, 15, 10, 30), utc_ms(2024, 1, 15, 12, 0));
        assert_eq!(
            windows,
            vec![
                (utc_ms(2024, 1, 15, 10, 0), utc_ms(2024, 1, 15, 11, 0)),
                (utc_ms(2024, 1, 15, 11, 0), utc_ms(2024, 1, 15, 12, 0)),
            ]
        );
    }

    #[test]
    fn session_profile_needs_a_basis_of_30_minutes_or_less() {
        let schedule = VolumeProfileSchedule::Session(SessionKind::NewYorkCash);
        assert!(schedule.is_available(Basis::Time(Timeframe::M5)));
        assert!(schedule.is_available(Basis::Time(Timeframe::M30)));
        assert!(!schedule.is_available(Basis::Time(Timeframe::H1)));
        assert!(!schedule.is_interval_available(Basis::Time(Timeframe::H1)));
        assert!(!schedule.is_available(Basis::Tick(crate::aggr::TickCount(100))));
        assert_eq!(schedule.period(), Some(NY));
        assert_eq!(VolumeProfileSchedule::VisibleRange.period(), None);
        assert_eq!(schedule.to_string(), "New York session");
    }

    #[test]
    fn schedules_serialize_old_and_new_forms() {
        let recurring = VolumeProfileSchedule::Recurring {
            interval: Timeframe::D1,
        };
        let json = serde_json::to_string(&recurring).unwrap();
        let reloaded: VolumeProfileSchedule = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded, recurring);

        let session = VolumeProfileSchedule::Session(SessionKind::NewYorkCash);
        let json = serde_json::to_string(&session).unwrap();
        let reloaded: VolumeProfileSchedule = serde_json::from_str(&json).unwrap();
        assert_eq!(reloaded, session);
    }
}
