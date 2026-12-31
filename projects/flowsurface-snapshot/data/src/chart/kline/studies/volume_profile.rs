use super::{MAX_PROFILE_PRICE_ROWS, StudyDataSource};
use crate::chart::Basis;
use crate::chart::kline::poc::{NPoc, PocLineTracker, PocProfile, PointOfControl};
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
        let poc_index = self
            .levels
            .iter()
            .enumerate()
            .filter(|(_, level)| level.total_qty() > Qty::ZERO)
            .max_by(|(left_idx, left), (right_idx, right)| {
                left.total_qty()
                    .cmp(&right.total_qty())
                    .then_with(|| left.price.cmp(&right.price))
                    .then_with(|| left_idx.cmp(right_idx))
            })
            .map(|(index, _)| index)?;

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
    price_step: PriceStep,
}

impl ProfileAccumulator {
    pub(crate) fn new(price_step: PriceStep) -> Self {
        Self {
            levels: BTreeMap::new(),
            max_qty: Qty::ZERO,
            poc: None,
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
        if self.poc.is_none_or(|current| {
            total_qty > current.volume || (total_qty == current.volume && price > current.price)
        }) {
            self.poc = Some(PointOfControl {
                price,
                volume: total_qty,
                status: NPoc::None,
            });
        } else if self.poc.is_some_and(|current| current.price == price)
            && let Some(poc) = self.poc.as_mut()
        {
            poc.volume = total_qty;
        }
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
            poc: self.poc,
            price_step: self.price_step,
        }
    }

    pub(crate) fn finish(self) -> Option<ProfileDistribution> {
        if self.levels.is_empty() {
            return None;
        }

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
            poc: self.poc,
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
        self.poc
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

    pub const fn scope(self) -> VolumeProfileScope {
        match self {
            Self::Session => VolumeProfileScope::Session,
            Self::Weekly => VolumeProfileScope::Weekly,
        }
    }

    pub const fn label(self) -> &'static str {
        self.scope().label()
    }
}

impl Display for VolumeProfileAnchor {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VolumeProfileScope {
    Viewport,
    Session,
    Weekly,
}

impl VolumeProfileScope {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Viewport => "Viewport",
            Self::Session => "Session",
            Self::Weekly => "Weekly",
        }
    }

    pub const fn is_viewport(self) -> bool {
        matches!(self, Self::Viewport)
    }

    pub const fn is_session(self) -> bool {
        matches!(self, Self::Session)
    }

    pub const fn is_weekly(self) -> bool {
        matches!(self, Self::Weekly)
    }

    pub const fn is_anchored(self) -> bool {
        matches!(self, Self::Session | Self::Weekly)
    }
}

impl Display for VolumeProfileScope {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VolumeProfileStatus {
    Developing,
    Complete,
    Incomplete,
}

impl VolumeProfileStatus {
    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }

    pub const fn is_incomplete(self) -> bool {
        matches!(self, Self::Incomplete)
    }

    pub const fn is_developing(self) -> bool {
        matches!(self, Self::Developing)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Developing => "Developing",
            Self::Complete => "Complete",
            Self::Incomplete => "Incomplete",
        }
    }
}

impl Display for VolumeProfileStatus {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileGap {
    pub start: UnixMs,
    pub end: UnixMs,
    pub missing_buckets: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileCoverage {
    pub expected_buckets: usize,
    pub present_buckets: usize,
    pub missing_buckets: usize,
    pub gaps: Vec<ProfileGap>,
    pub status: VolumeProfileStatus,
}

impl ProfileCoverage {
    pub fn is_complete(&self) -> bool {
        self.status.is_complete() && self.missing_buckets == 0 && self.gaps.is_empty()
    }

    pub fn is_incomplete(&self) -> bool {
        self.status.is_incomplete()
    }

    pub fn is_developing(&self) -> bool {
        self.status.is_developing()
    }

    pub fn has_gaps(&self) -> bool {
        self.missing_buckets > 0 || !self.gaps.is_empty()
    }

    pub fn coverage_ratio(&self) -> f64 {
        if self.expected_buckets == 0 {
            0.0
        } else {
            self.present_buckets as f64 / self.expected_buckets as f64
        }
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

#[derive(Debug, Clone)]
pub struct ScopedVolumeProfile {
    scope: VolumeProfileScope,
    start: UnixMs,
    end: UnixMs,
    distribution: ProfileDistribution,
    poc: Option<PointOfControl>,
    value_area: Option<ProfileValueArea>,
    delta_profile: DeltaProfile,
    coverage: ProfileCoverage,
}

impl ScopedVolumeProfile {
    fn from_distribution(
        scope: VolumeProfileScope,
        start: UnixMs,
        end: UnixMs,
        distribution: ProfileDistribution,
        value_area_percent: u8,
        coverage: ProfileCoverage,
    ) -> Self {
        let poc = distribution.poc.or_else(|| {
            distribution
                .levels
                .iter()
                .filter(|level| level.total_qty() > Qty::ZERO)
                .max_by(|left, right| {
                    left.total_qty()
                        .cmp(&right.total_qty())
                        .then_with(|| left.price.cmp(&right.price))
                })
                .map(|level| PointOfControl {
                    price: level.price,
                    volume: level.total_qty(),
                    status: NPoc::None,
                })
        });
        let value_area = distribution.value_area(value_area_percent);
        let delta_profile = distribution.delta_profile();
        Self {
            scope,
            start,
            end,
            distribution,
            poc,
            value_area,
            delta_profile,
            coverage,
        }
    }

    pub const fn scope(&self) -> VolumeProfileScope {
        self.scope
    }

    pub const fn scope_label(&self) -> &'static str {
        self.scope.label()
    }

    pub const fn is_viewport(&self) -> bool {
        self.scope.is_viewport()
    }

    pub const fn is_anchored(&self) -> bool {
        self.scope.is_anchored()
    }

    pub const fn start(&self) -> UnixMs {
        self.start
    }

    pub const fn end(&self) -> UnixMs {
        self.end
    }

    pub const fn distribution(&self) -> &ProfileDistribution {
        &self.distribution
    }

    pub const fn poc(&self) -> Option<PointOfControl> {
        self.poc
    }

    pub const fn value_area(&self) -> Option<ProfileValueArea> {
        self.value_area
    }

    pub const fn delta_profile(&self) -> &DeltaProfile {
        &self.delta_profile
    }

    pub const fn coverage(&self) -> &ProfileCoverage {
        &self.coverage
    }

    pub fn is_complete(&self) -> bool {
        self.coverage.is_complete()
    }

    pub fn is_incomplete(&self) -> bool {
        self.coverage.is_incomplete()
    }

    pub fn is_developing(&self) -> bool {
        self.coverage.is_developing()
    }

    pub fn has_gaps(&self) -> bool {
        self.coverage.has_gaps()
    }

    pub const fn status(&self) -> VolumeProfileStatus {
        self.coverage.status
    }
}

fn kline_has_volume(bar: &Kline) -> bool {
    !bar.volume.total().is_zero()
}

fn floor_to_ms(time: UnixMs, step_ms: u64) -> UnixMs {
    let step_ms = step_ms.max(1);
    UnixMs::from_millis((time.as_u64() / step_ms) * step_ms)
}

fn min_bar_spacing_ms(bars: &[Kline]) -> Option<u64> {
    let mut times = BTreeSet::new();
    for bar in bars {
        times.insert(bar.time);
    }
    let mut iter = times.into_iter();
    let mut prev = iter.next()?;
    let mut min_spacing: Option<u64> = None;
    for time in iter {
        let diff = time.as_u64().saturating_sub(prev.as_u64());
        if diff > 0 {
            min_spacing = Some(min_spacing.map_or(diff, |current| current.min(diff)));
        }
        prev = time;
    }
    min_spacing
}

pub fn kline_profile_coverage(
    bars: &[Kline],
    start: UnixMs,
    end: UnixMs,
    source_timeframe: Timeframe,
    now: UnixMs,
) -> ProfileCoverage {
    if start >= end {
        return ProfileCoverage {
            expected_buckets: 0,
            present_buckets: 0,
            missing_buckets: 0,
            gaps: Vec::new(),
            status: VolumeProfileStatus::Incomplete,
        };
    }

    let caller_step_ms = source_timeframe.to_milliseconds().max(1);
    let min_spacing = min_bar_spacing_ms(bars);
    let coarser_than_bars = min_spacing.is_some_and(|spacing| spacing < caller_step_ms);
    let unaligned_bar = bars
        .iter()
        .filter(|bar| bar.time >= start && bar.time < end)
        .any(|bar| bar.time.floor_to(source_timeframe) != bar.time);
    let timeframe_mismatch = coarser_than_bars || unaligned_bar;

    let effective_step_ms = min_spacing
        .map_or(caller_step_ms, |spacing| caller_step_ms.min(spacing))
        .max(1);

    let expected_end = end.min(floor_to_ms(now, effective_step_ms)).max(start);
    let present = bars
        .iter()
        .filter(|bar| bar.time >= start && bar.time < end && kline_has_volume(bar))
        .map(|bar| floor_to_ms(bar.time, effective_step_ms))
        .collect::<BTreeSet<_>>();

    let mut expected_buckets = 0usize;
    let mut present_buckets = 0usize;
    let mut missing_buckets = 0usize;
    let mut gaps = Vec::new();
    let mut open_gap: Option<(UnixMs, usize)> = None;
    let mut bucket = start;

    while bucket < expected_end {
        let next = bucket.saturating_add(effective_step_ms).min(expected_end);
        if next <= bucket {
            break;
        }
        expected_buckets += 1;
        if present.contains(&floor_to_ms(bucket, effective_step_ms)) {
            present_buckets += 1;
            if let Some((gap_start, count)) = open_gap.take() {
                gaps.push(ProfileGap {
                    start: gap_start,
                    end: bucket,
                    missing_buckets: count,
                });
            }
        } else {
            missing_buckets += 1;
            match &mut open_gap {
                Some((_, count)) => *count += 1,
                None => open_gap = Some((bucket, 1)),
            }
        }
        bucket = next;
    }

    if let Some((gap_start, count)) = open_gap {
        gaps.push(ProfileGap {
            start: gap_start,
            end: expected_end,
            missing_buckets: count,
        });
    }

    let status = if timeframe_mismatch || missing_buckets > 0 {
        VolumeProfileStatus::Incomplete
    } else if end <= now && expected_buckets > 0 {
        VolumeProfileStatus::Complete
    } else if end <= now {
        VolumeProfileStatus::Incomplete
    } else {
        VolumeProfileStatus::Developing
    };

    ProfileCoverage {
        expected_buckets,
        present_buckets,
        missing_buckets,
        gaps,
        status,
    }
}

pub fn kline_viewport_volume_profile(
    bars: &[Kline],
    earliest: UnixMs,
    latest: UnixMs,
    source_timeframe: Timeframe,
    tick_size: PriceStep,
    value_area_percent: u8,
    now: UnixMs,
) -> Option<ScopedVolumeProfile> {
    if tick_size.units <= 0 || earliest >= latest {
        return None;
    }

    let distribution =
        kline_volume_profile(bars, earliest, latest, tick_size).unwrap_or_else(|| {
            ProfileDistribution {
                price_step: tick_size,
                ..ProfileDistribution::default()
            }
        });
    let coverage = kline_profile_coverage(bars, earliest, latest, source_timeframe, now);
    Some(ScopedVolumeProfile::from_distribution(
        VolumeProfileScope::Viewport,
        earliest,
        latest,
        distribution,
        value_area_percent,
        coverage,
    ))
}

pub fn kline_session_volume_profile(
    bars: &[Kline],
    anchor: VolumeProfileAnchor,
    session_start: UnixMs,
    source_timeframe: Timeframe,
    tick_size: PriceStep,
    value_area_percent: u8,
    now: UnixMs,
) -> Option<ScopedVolumeProfile> {
    if tick_size.units <= 0 {
        return None;
    }

    let start = anchor.floor(session_start);
    let end = anchor.offset(start, 1);
    if start >= end {
        return None;
    }

    let distribution =
        kline_volume_profile(bars, start, end, tick_size).unwrap_or_else(|| ProfileDistribution {
            price_step: tick_size,
            ..ProfileDistribution::default()
        });
    let coverage = kline_profile_coverage(bars, start, end, source_timeframe, now);
    Some(ScopedVolumeProfile::from_distribution(
        anchor.scope(),
        start,
        end,
        distribution,
        value_area_percent,
        coverage,
    ))
}

pub fn kline_session_volume_profiles(
    bars: &[Kline],
    anchor: VolumeProfileAnchor,
    earliest: UnixMs,
    latest: UnixMs,
    source_timeframe: Timeframe,
    tick_size: PriceStep,
    value_area_percent: u8,
    now: UnixMs,
) -> Vec<ScopedVolumeProfile> {
    if tick_size.units <= 0 || earliest >= latest {
        return Vec::new();
    }

    let mut start = anchor.floor(earliest);
    let mut profiles = Vec::new();
    while start < latest {
        let end = anchor.offset(start, 1);
        if end <= start {
            break;
        }
        if end > earliest
            && let Some(profile) = kline_session_volume_profile(
                bars,
                anchor,
                start,
                source_timeframe,
                tick_size,
                value_area_percent,
                now,
            )
        {
            profiles.push(profile);
        }
        start = end;
    }
    profiles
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

    fn session_fixture_bars() -> Vec<Kline> {
        // 2026-01-05 (Monday) 24h UTC session in 4h buckets: 00:00, 04:00, 08:00, 12:00, 16:00, 20:00.
        // Levels:
        //   100.0 -> buy=10, sell=10 (total=20,  delta=  0)
        //   101.0 -> buy=30, sell=10 (total=40,  delta=+20)
        //   102.0 -> buy=65, sell=35 (total=100, delta=+30) <- Session POC & Delta POC
        //   103.0 -> buy=20, sell=40 (total=60,  delta=-20)
        //   104.0 -> buy=10, sell=20 (total=30,  delta=-10)
        //   105.0 -> buy= 5, sell= 5 (total=10,  delta=  0)
        // Totals: buy=140, sell=120, total=260, net delta=+20.
        // 70% VA target = ceil(260 * 70 / 100) = 182.
        // Start POC=102 (100) -> +103 (60 => 160) -> +101 (40 => 200 >= 182) => VAL=101, VAH=103.
        vec![
            kline_at(utc_ms(2026, 1, 5, 0, 0), 100.0, 10.0, 10.0),
            kline_at(utc_ms(2026, 1, 5, 4, 0), 101.0, 30.0, 10.0),
            kline_at(utc_ms(2026, 1, 5, 8, 0), 102.0, 65.0, 35.0),
            kline_at(utc_ms(2026, 1, 5, 12, 0), 103.0, 20.0, 40.0),
            kline_at(utc_ms(2026, 1, 5, 16, 0), 104.0, 10.0, 20.0),
            kline_at(utc_ms(2026, 1, 5, 20, 0), 105.0, 5.0, 5.0),
        ]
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
    fn session_profile_matches_hand_checked_poc_value_area_and_delta() {
        let bars = session_fixture_bars();
        let session_start = utc_ms(2026, 1, 5, 0, 0);
        let session_end = utc_ms(2026, 1, 6, 0, 0);
        let tick_size = PriceStep {
            units: Price::from_f64(1.0).units,
        };

        let profile = kline_session_volume_profile(
            &bars,
            VolumeProfileAnchor::Session,
            session_start,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            session_end,
        )
        .expect("session profile is constructed");

        assert_eq!(profile.scope, VolumeProfileScope::Session);
        assert_eq!(profile.scope_label(), "Session");
        assert!(!profile.is_viewport());
        assert!(profile.is_anchored());
        assert_eq!(profile.start, session_start);
        assert_eq!(profile.end, session_end);

        // Coverage checks: complete 6/6 buckets, zero gaps.
        assert_eq!(profile.status(), VolumeProfileStatus::Complete);
        assert!(profile.is_complete());
        assert!(!profile.is_incomplete());
        assert!(!profile.has_gaps());
        assert_eq!(profile.coverage.expected_buckets, 6);
        assert_eq!(profile.coverage.present_buckets, 6);
        assert_eq!(profile.coverage.missing_buckets, 0);
        assert!(profile.coverage.gaps.is_empty());

        // Hand-checked POC.
        let poc = profile.poc.expect("POC exists");
        assert_eq!(poc.price, Price::from_f64(102.0));
        assert_eq!(poc.volume, Qty::from_f64(100.0));

        // Hand-checked 70% Value Area.
        let va = profile.value_area.expect("value area exists");
        assert_eq!(va.percent, 70);
        assert_eq!(va.val, Price::from_f64(101.0));
        assert_eq!(va.vah, Price::from_f64(103.0));
        assert_eq!(va.volume, Qty::from_f64(200.0));
        assert_eq!(va.total_volume, Qty::from_f64(260.0));

        // Hand-checked Delta Profile.
        assert_eq!(profile.delta_profile.total_buy_qty, Qty::from_f64(140.0));
        assert_eq!(profile.delta_profile.total_sell_qty, Qty::from_f64(120.0));
        assert_eq!(profile.delta_profile.total_delta, Qty::from_f64(20.0));
        assert_eq!(profile.delta_profile.max_abs_delta, Qty::from_f64(30.0));
        assert_eq!(
            profile.delta_profile.delta_poc,
            Some(Price::from_f64(102.0))
        );
        assert_eq!(
            profile.delta_profile.max_positive_delta,
            Some((Price::from_f64(102.0), Qty::from_f64(30.0)))
        );
        assert_eq!(
            profile.delta_profile.max_negative_delta,
            Some((Price::from_f64(103.0), Qty::from_f64(-20.0)))
        );
    }

    #[test]
    fn weekly_profile_matches_hand_checked_poc_value_area_and_delta() {
        // Week starting Monday 2026-01-05 .. Monday 2026-01-12 (7 daily bars).
        // Levels:
        //   200 -> Mon: buy=15, sell= 5 (total=20, delta=+10)
        //   201 -> Tue: buy=25, sell=15 (total=40, delta=+10)
        //   202 -> Wed: buy=10, sell=70 (total=80, delta=-60) <- Weekly POC & negative delta POC
        //   203 -> Thu: buy=35, sell=15 (total=50, delta=+20)
        //   204 -> Fri: buy=10, sell=20 (total=30, delta=-10)
        //   205 -> Sat: buy= 5, sell= 5 (total=10, delta=  0)
        //   206 -> Sun: buy= 5, sell= 5 (total=10, delta=  0)
        // Totals: buy=105, sell=135, total=240, net delta=-30.
        // 70% VA target = ceil(240 * 70 / 100) = 168.
        // Start POC=202 (80) -> +203 (50 => 130) -> +201 (40 => 170 >= 168) => VAL=201, VAH=203.
        let bars = vec![
            kline_at(utc_ms(2026, 1, 5, 0, 0), 200.0, 15.0, 5.0),
            kline_at(utc_ms(2026, 1, 6, 0, 0), 201.0, 25.0, 15.0),
            kline_at(utc_ms(2026, 1, 7, 0, 0), 202.0, 10.0, 70.0),
            kline_at(utc_ms(2026, 1, 8, 0, 0), 203.0, 35.0, 15.0),
            kline_at(utc_ms(2026, 1, 9, 0, 0), 204.0, 10.0, 20.0),
            kline_at(utc_ms(2026, 1, 10, 0, 0), 205.0, 5.0, 5.0),
            kline_at(utc_ms(2026, 1, 11, 0, 0), 206.0, 5.0, 5.0),
        ];
        let week_start = utc_ms(2026, 1, 5, 0, 0);
        let week_end = utc_ms(2026, 1, 12, 0, 0);
        let mid_week_anchor = utc_ms(2026, 1, 8, 12, 0);
        let tick_size = PriceStep {
            units: Price::from_f64(1.0).units,
        };

        let profile = kline_session_volume_profile(
            &bars,
            VolumeProfileAnchor::Weekly,
            mid_week_anchor,
            Timeframe::D1,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            week_end,
        )
        .expect("weekly profile is constructed");

        assert_eq!(profile.scope, VolumeProfileScope::Weekly);
        assert_eq!(profile.scope_label(), "Weekly");
        assert_eq!(profile.start, week_start);
        assert_eq!(profile.end, week_end);
        assert!(profile.is_complete());
        assert_eq!(profile.coverage.expected_buckets, 7);
        assert_eq!(profile.coverage.present_buckets, 7);

        let poc = profile.poc.expect("weekly POC exists");
        assert_eq!(poc.price, Price::from_f64(202.0));
        assert_eq!(poc.volume, Qty::from_f64(80.0));

        let va = profile.value_area.expect("weekly value area exists");
        assert_eq!(va.val, Price::from_f64(201.0));
        assert_eq!(va.vah, Price::from_f64(203.0));
        assert_eq!(va.volume, Qty::from_f64(170.0));
        assert_eq!(va.total_volume, Qty::from_f64(240.0));

        assert_eq!(profile.delta_profile.total_buy_qty, Qty::from_f64(105.0));
        assert_eq!(profile.delta_profile.total_sell_qty, Qty::from_f64(135.0));
        assert_eq!(profile.delta_profile.total_delta, Qty::from_f64(-30.0));
        assert_eq!(profile.delta_profile.max_abs_delta, Qty::from_f64(60.0));
        assert_eq!(
            profile.delta_profile.delta_poc,
            Some(Price::from_f64(202.0))
        );
        assert_eq!(
            profile.delta_profile.max_positive_delta,
            Some((Price::from_f64(203.0), Qty::from_f64(20.0)))
        );
        assert_eq!(
            profile.delta_profile.max_negative_delta,
            Some((Price::from_f64(202.0), Qty::from_f64(-60.0)))
        );
    }

    #[test]
    fn viewport_profile_is_labelled_distinctly_and_differs_from_session_profile() {
        let bars = session_fixture_bars();
        let viewport_start = utc_ms(2026, 1, 5, 12, 0);
        let viewport_end = utc_ms(2026, 1, 6, 0, 0);
        let tick_size = PriceStep {
            units: Price::from_f64(1.0).units,
        };

        let viewport = kline_viewport_volume_profile(
            &bars,
            viewport_start,
            viewport_end,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            viewport_end,
        )
        .expect("viewport profile is constructed");

        let sessions = kline_session_volume_profiles(
            &bars,
            VolumeProfileAnchor::Session,
            viewport_start,
            viewport_end,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            viewport_end,
        );
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];

        // Negative guard: viewport must never be labelled or surfaced as a session profile.
        assert_eq!(viewport.scope, VolumeProfileScope::Viewport);
        assert_eq!(viewport.scope_label(), "Viewport");
        assert!(viewport.is_viewport());
        assert!(!viewport.is_anchored());
        assert_ne!(viewport.scope, session.scope);
        assert_ne!(viewport.scope_label(), session.scope_label());

        // Viewport values reflect only [12:00, 24:00):
        //   103 -> buy=20, sell=40 (total=60, delta=-20) <- Viewport POC
        //   104 -> buy=10, sell=20 (total=30, delta=-10)
        //   105 -> buy= 5, sell= 5 (total=10, delta=  0)
        // Total=100, 70% target=70 -> 103 (60) + 104 (30) = 90 => VAL=103, VAH=104.
        // Net delta = 35 - 65 = -30.
        let vp_poc = viewport.poc.expect("viewport POC exists");
        let sess_poc = session.poc.expect("session POC exists");
        assert_eq!(vp_poc.price, Price::from_f64(103.0));
        assert_eq!(vp_poc.volume, Qty::from_f64(60.0));
        assert_ne!(vp_poc.price, sess_poc.price);
        assert_ne!(vp_poc.volume, sess_poc.volume);

        let vp_va = viewport.value_area.expect("viewport value area exists");
        let sess_va = session.value_area.expect("session value area exists");
        assert_eq!(vp_va.val, Price::from_f64(103.0));
        assert_eq!(vp_va.vah, Price::from_f64(104.0));
        assert_ne!((vp_va.val, vp_va.vah), (sess_va.val, sess_va.vah));

        assert_eq!(viewport.delta_profile.total_delta, Qty::from_f64(-30.0));
        assert_eq!(
            viewport.delta_profile.delta_poc,
            Some(Price::from_f64(103.0))
        );
        assert_ne!(
            viewport.delta_profile.total_delta,
            session.delta_profile.total_delta
        );
        assert_ne!(
            viewport.delta_profile.delta_poc,
            session.delta_profile.delta_poc
        );

        // Session profile returned for the same viewport window still represents the full day.
        assert_eq!(session.scope, VolumeProfileScope::Session);
        assert_eq!(session.scope_label(), "Session");
        assert_eq!(sess_poc.price, Price::from_f64(102.0));
        assert_eq!(sess_va.val, Price::from_f64(101.0));
        assert_eq!(sess_va.vah, Price::from_f64(103.0));
        assert_eq!(session.delta_profile.total_delta, Qty::from_f64(20.0));
    }

    #[test]
    fn gapped_session_is_marked_incomplete_and_never_complete() {
        let mut bars = session_fixture_bars();
        // Drop the 08:00 bar to introduce a 4h gap inside the session.
        bars.retain(|bar| bar.time != utc_ms(2026, 1, 5, 8, 0));

        let session_start = utc_ms(2026, 1, 5, 0, 0);
        let session_end = utc_ms(2026, 1, 6, 0, 0);
        let tick_size = PriceStep {
            units: Price::from_f64(1.0).units,
        };

        let gapped = kline_session_volume_profile(
            &bars,
            VolumeProfileAnchor::Session,
            session_start,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            session_end,
        )
        .expect("gapped session profile is constructed");

        assert_eq!(gapped.status(), VolumeProfileStatus::Incomplete);
        assert!(!gapped.is_complete());
        assert!(gapped.is_incomplete());
        assert!(gapped.has_gaps());
        assert_eq!(gapped.coverage.expected_buckets, 6);
        assert_eq!(gapped.coverage.present_buckets, 5);
        assert_eq!(gapped.coverage.missing_buckets, 1);
        assert_eq!(
            gapped.coverage.gaps,
            vec![ProfileGap {
                start: utc_ms(2026, 1, 5, 8, 0),
                end: utc_ms(2026, 1, 5, 12, 0),
                missing_buckets: 1,
            }]
        );

        // Passing only a viewport slice of bars to a session calculation must also mark it
        // incomplete rather than presenting partial coverage as a complete session.
        let viewport_only_bars = session_fixture_bars()
            .into_iter()
            .filter(|bar| bar.time >= utc_ms(2026, 1, 5, 12, 0))
            .collect::<Vec<_>>();
        let partial_as_session = kline_session_volume_profile(
            &viewport_only_bars,
            VolumeProfileAnchor::Session,
            session_start,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            session_end,
        )
        .expect("partial session profile is constructed");
        assert_eq!(partial_as_session.status(), VolumeProfileStatus::Incomplete);
        assert!(!partial_as_session.is_complete());
        assert_eq!(partial_as_session.coverage.missing_buckets, 3);
        assert_eq!(
            partial_as_session.coverage.gaps,
            vec![ProfileGap {
                start: utc_ms(2026, 1, 5, 0, 0),
                end: utc_ms(2026, 1, 5, 12, 0),
                missing_buckets: 3,
            }]
        );

        // An ongoing session without gaps up to `now` is Developing, not Complete.
        let mid_session_now = utc_ms(2026, 1, 5, 12, 0);
        let contiguous_prefix = session_fixture_bars()
            .into_iter()
            .filter(|bar| bar.time < mid_session_now)
            .collect::<Vec<_>>();
        let developing = kline_session_volume_profile(
            &contiguous_prefix,
            VolumeProfileAnchor::Session,
            session_start,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            mid_session_now,
        )
        .expect("developing session profile is constructed");
        assert_eq!(developing.status(), VolumeProfileStatus::Developing);
        assert!(!developing.is_complete());
        assert!(!developing.has_gaps());
        assert_eq!(developing.coverage.expected_buckets, 3);
        assert_eq!(developing.coverage.present_buckets, 3);
    }

    #[test]
    fn coarser_timeframe_and_zero_volume_bar_yield_incomplete_coverage() {
        let session_start = utc_ms(2026, 1, 5, 0, 0);
        let session_end = utc_ms(2026, 1, 6, 0, 0);
        let tick_size = PriceStep {
            units: Price::from_f64(1.0).units,
        };

        // 1) Coarser timeframe than the actual 4h bars (all 6 present, caller passes D1):
        // must yield Incomplete, never Complete.
        let full_4h_bars = session_fixture_bars();
        let coarse_coverage = kline_profile_coverage(
            &full_4h_bars,
            session_start,
            session_end,
            Timeframe::D1,
            session_end,
        );
        assert_eq!(coarse_coverage.status, VolumeProfileStatus::Incomplete);
        assert!(!coarse_coverage.is_complete());
        assert!(coarse_coverage.is_incomplete());
        assert_eq!(coarse_coverage.expected_buckets, 6);
        assert_eq!(coarse_coverage.present_buckets, 6);

        let coarse_profile = kline_session_volume_profile(
            &full_4h_bars,
            VolumeProfileAnchor::Session,
            session_start,
            Timeframe::D1,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            session_end,
        )
        .expect("coarse-timeframe profile is constructed");
        assert_eq!(coarse_profile.status(), VolumeProfileStatus::Incomplete);
        assert!(!coarse_profile.is_complete());
        assert!(coarse_profile.is_incomplete());

        // 2) Sparse 4h bars evaluated with D1 must not floor-dedupe to Complete.
        let sparse_4h_bars = vec![full_4h_bars[0], full_4h_bars[1]];
        let sparse_coarse = kline_profile_coverage(
            &sparse_4h_bars,
            session_start,
            session_end,
            Timeframe::D1,
            session_end,
        );
        assert_eq!(sparse_coarse.status, VolumeProfileStatus::Incomplete);
        assert!(!sparse_coarse.is_complete());
        assert_eq!(sparse_coarse.expected_buckets, 6);
        assert_eq!(sparse_coarse.present_buckets, 2);
        assert_eq!(sparse_coarse.missing_buckets, 4);

        // 3) Zero-volume bar must count as missing in coverage and be excluded from distribution.
        let mut with_zero_vol = session_fixture_bars();
        with_zero_vol[2] = Kline {
            time: utc_ms(2026, 1, 5, 8, 0),
            open: Price::from_f64(999.0),
            high: Price::from_f64(999.0),
            low: Price::from_f64(999.0),
            close: Price::from_f64(999.0),
            volume: Volume::BuySell(Qty::ZERO, Qty::ZERO),
        };
        let zero_vol_profile = kline_session_volume_profile(
            &with_zero_vol,
            VolumeProfileAnchor::Session,
            session_start,
            Timeframe::H4,
            tick_size,
            DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
            session_end,
        )
        .expect("profile with zero-volume bar is constructed");
        assert_eq!(zero_vol_profile.status(), VolumeProfileStatus::Incomplete);
        assert!(!zero_vol_profile.is_complete());
        assert!(zero_vol_profile.is_incomplete());
        assert!(zero_vol_profile.has_gaps());
        assert_eq!(zero_vol_profile.coverage().expected_buckets, 6);
        assert_eq!(zero_vol_profile.coverage().present_buckets, 5);
        assert_eq!(zero_vol_profile.coverage().missing_buckets, 1);
        assert_eq!(
            zero_vol_profile.coverage().gaps,
            vec![ProfileGap {
                start: utc_ms(2026, 1, 5, 8, 0),
                end: utc_ms(2026, 1, 5, 12, 0),
                missing_buckets: 1,
            }]
        );
        assert!(
            zero_vol_profile
                .distribution()
                .levels
                .iter()
                .all(|level| level.price != Price::from_f64(999.0))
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
        // Equal volumes: the higher price wins the POC tie.
        assert_eq!(dist.poc.map(|poc| poc.price), Some(Price::from_f64(103.0)));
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
