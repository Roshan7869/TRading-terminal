pub mod analysis;
pub mod big_trades;
pub mod tpo;
pub mod tpo_merge;
pub mod tpo_shape;
pub mod volume_profile;

pub use big_trades::{
    AutoLevel, AutoStatus, BigTradesConfig, BigTradesSetup, ClusterSettings,
    DEFAULT_BIG_TRADES_THRESHOLD, MAX_BIG_TRADES_THRESHOLD, MAX_CLUSTER_TICKS,
    MAX_CLUSTER_WINDOW_MS, MIN_BIG_TRADES_THRESHOLD, ThresholdMode, big_trades_step_count,
    big_trades_step_for_threshold, big_trades_threshold_at_step, big_trades_threshold_label,
};
pub use tpo::{
    DEFAULT_TPO_LETTER_PERIOD, DEFAULT_TPO_VALUE_AREA_PERCENT, MAX_TPO_VALUE_AREA_PERCENT,
    MIN_TPO_VALUE_AREA_PERCENT, TpoColorConfig,
};
pub use volume_profile::{
    DEFAULT_RECURRING_VOLUME_PROFILE_INTERVAL, DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT,
    DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT, DEFAULT_VOLUME_PROFILE_VALUE_AREA_PERCENT,
    DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT, DeltaProfile, DeltaProfileLevel,
    MAX_VOLUME_PROFILE_OPACITY_PERCENT, MAX_VOLUME_PROFILE_VALUE_AREA_PERCENT,
    MAX_VOLUME_PROFILE_WIDTH_PERCENT, MIN_RECURRING_VOLUME_PROFILE_BASIS_MULTIPLIER,
    MIN_VOLUME_PROFILE_OPACITY_PERCENT, MIN_VOLUME_PROFILE_VALUE_AREA_PERCENT,
    MIN_VOLUME_PROFILE_WIDTH_PERCENT, ProfileCoverage, ProfileDisplay, ProfileGap, ProfilePeriod,
    ProfileValueArea, ScopedVolumeProfile, VolumeProfileAnchor, VolumeProfileColorConfig,
    VolumeProfileColorSlot, VolumeProfileColorSpec, VolumeProfileSchedule, VolumeProfileScope,
    VolumeProfileStatus, kline_profile_coverage, kline_session_volume_profile,
    kline_session_volume_profiles, kline_viewport_volume_profile,
};

use self::big_trades::{
    default_big_trades_buy_color, default_big_trades_radius_scale, default_big_trades_sell_color,
    default_big_trades_threshold,
};
use self::tpo::{
    TpoAnchor, default_tpo_anchor, default_tpo_letter_period, default_tpo_value_area_percent,
    default_tpo_visible,
};
use self::volume_profile::default_volume_profile_width_percent;

use crate::chart::Basis;
use crate::chart::kline::liquidity_grid::HeatContrast;
use crate::config::theme::ThemeColor;
use crate::session::SessionKind;
use exchange::Timeframe;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

const MAX_PROFILE_PRICE_ROWS: usize = 4_096;

pub const DEFAULT_LIQUIDITY_OPACITY_PERCENT: u8 = 55;
pub const MIN_LIQUIDITY_OPACITY_PERCENT: u8 = 5;
pub const MAX_LIQUIDITY_OPACITY_PERCENT: u8 = 100;
pub const DEFAULT_LIQUIDITY_RANGE_BPS: u16 = 100;
pub const MIN_LIQUIDITY_RANGE_BPS: u16 = 10;
pub const MAX_LIQUIDITY_RANGE_BPS: u16 = 500;
pub const DEFAULT_LIQUIDITY_WALL_MULTIPLE: u8 = 5;
pub const MIN_LIQUIDITY_WALL_MULTIPLE: u8 = 2;
pub const MAX_LIQUIDITY_WALL_MULTIPLE: u8 = 20;

const fn default_study_visible() -> bool {
    true
}

const fn default_liquidity_opacity_percent() -> u8 {
    DEFAULT_LIQUIDITY_OPACITY_PERCENT
}

const fn default_liquidity_range_bps() -> u16 {
    DEFAULT_LIQUIDITY_RANGE_BPS
}

const fn default_liquidity_show() -> bool {
    true
}

const fn default_liquidity_wall_multiple() -> u8 {
    DEFAULT_LIQUIDITY_WALL_MULTIPLE
}

/// Settings of the order book liquidity heatmap, as read by the chart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiquidityConfig {
    pub opacity_percent: u8,
    pub range_bps: u16,
    pub contrast: HeatContrast,
    pub show_walls: bool,
    pub show_icebergs: bool,
    pub wall_multiple: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StudyDataSource {
    Kline,
    Trades,
    /// Full order book snapshots. Independent of the profile source.
    OrderBook,
}

impl StudyDataSource {
    pub const fn requires_trade_data(self) -> bool {
        matches!(self, Self::Trades)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceConstraint {
    Exclusive(StudyDataSource),
    Independent,
}

impl Display for StudyDataSource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Kline => "Kline",
            Self::Trades => "Trades",
            Self::OrderBook => "Order book",
        })
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
enum PersistedKlineStudy {
    VolumeProfile {
        #[serde(default)]
        source: Option<StudyDataSource>,
        schedule: VolumeProfileSchedule,
        #[serde(default)]
        colors: VolumeProfileColorConfig,
        #[serde(default = "default_volume_profile_width_percent")]
        width_percent: u8,
        opacity_percent: Option<u8>,
        #[serde(default = "default_study_visible")]
        visible: bool,
    },
    TpoProfile {
        #[serde(default)]
        source: Option<StudyDataSource>,
        #[serde(default = "default_tpo_anchor")]
        anchor: TpoAnchor,
        #[serde(default = "default_tpo_letter_period")]
        letter_period: Timeframe,
        #[serde(default = "default_tpo_value_area_percent")]
        value_area_percent: u8,
        #[serde(default = "tpo_merge::default_tpo_merge_sessions")]
        merge_sessions: u8,
        #[serde(default)]
        split_periods: bool,
        #[serde(default)]
        colors: TpoColorConfig,
        #[serde(default = "default_tpo_visible")]
        visible: bool,
    },
    BigTrades {
        #[serde(default = "default_big_trades_threshold")]
        threshold: u64,
        #[serde(default = "default_big_trades_radius_scale")]
        radius_scale: Option<i32>,
        #[serde(default = "default_big_trades_buy_color")]
        buy_color: ThemeColor,
        #[serde(default = "default_big_trades_sell_color")]
        sell_color: ThemeColor,
        #[serde(default = "default_study_visible")]
        visible: bool,
        #[serde(default)]
        cluster: ClusterSettings,
        #[serde(default)]
        mode: ThresholdMode,
        #[serde(default)]
        show_size_text: bool,
    },
    Liquidity {
        #[serde(default = "default_study_visible")]
        visible: bool,
        #[serde(default = "default_liquidity_opacity_percent")]
        opacity_percent: u8,
        #[serde(default = "default_liquidity_range_bps")]
        range_bps: u16,
        #[serde(default)]
        contrast: HeatContrast,
        #[serde(default = "default_liquidity_show")]
        show_walls: bool,
        #[serde(default = "default_liquidity_show")]
        show_icebergs: bool,
        #[serde(default = "default_liquidity_wall_multiple")]
        wall_multiple: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum KlineStudy {
    VolumeProfile {
        source: StudyDataSource,
        schedule: VolumeProfileSchedule,
        #[serde(default)]
        colors: VolumeProfileColorConfig,
        #[serde(default = "default_volume_profile_width_percent")]
        width_percent: u8,
        opacity_percent: u8,
        #[serde(default = "default_study_visible")]
        visible: bool,
    },
    TpoProfile {
        source: StudyDataSource,
        #[serde(default = "default_tpo_anchor")]
        anchor: TpoAnchor,
        #[serde(default = "default_tpo_letter_period")]
        letter_period: Timeframe,
        #[serde(default = "default_tpo_value_area_percent")]
        value_area_percent: u8,
        #[serde(default = "tpo_merge::default_tpo_merge_sessions")]
        merge_sessions: u8,
        #[serde(default)]
        split_periods: bool,
        #[serde(default)]
        colors: TpoColorConfig,
        #[serde(default = "default_tpo_visible")]
        visible: bool,
    },
    BigTrades {
        #[serde(default = "default_big_trades_threshold")]
        threshold: u64,
        #[serde(default = "default_big_trades_radius_scale")]
        radius_scale: Option<i32>,
        #[serde(default = "default_big_trades_buy_color")]
        buy_color: ThemeColor,
        #[serde(default = "default_big_trades_sell_color")]
        sell_color: ThemeColor,
        #[serde(default = "default_study_visible")]
        visible: bool,
        #[serde(default)]
        cluster: ClusterSettings,
        #[serde(default)]
        mode: ThresholdMode,
        #[serde(default)]
        show_size_text: bool,
    },
    Liquidity {
        #[serde(default = "default_study_visible")]
        visible: bool,
        #[serde(default = "default_liquidity_opacity_percent")]
        opacity_percent: u8,
        #[serde(default = "default_liquidity_range_bps")]
        range_bps: u16,
        #[serde(default)]
        contrast: HeatContrast,
        #[serde(default = "default_liquidity_show")]
        show_walls: bool,
        #[serde(default = "default_liquidity_show")]
        show_icebergs: bool,
        #[serde(default = "default_liquidity_wall_multiple")]
        wall_multiple: u8,
    },
}

impl<'de> Deserialize<'de> for KlineStudy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match PersistedKlineStudy::deserialize(deserializer)? {
            PersistedKlineStudy::VolumeProfile {
                source,
                schedule,
                colors,
                width_percent,
                opacity_percent,
                visible,
            } => Ok(Self::VolumeProfile {
                source: source.unwrap_or(StudyDataSource::Trades),
                schedule,
                colors,
                width_percent,
                opacity_percent: opacity_percent
                    .unwrap_or_else(|| schedule.default_opacity_percent()),
                visible,
            }),
            PersistedKlineStudy::TpoProfile {
                source,
                anchor,
                letter_period,
                value_area_percent,
                merge_sessions,
                split_periods,
                colors,
                visible,
            } => Ok(Self::TpoProfile {
                source: source.unwrap_or(StudyDataSource::Kline),
                anchor,
                letter_period,
                value_area_percent: value_area_percent
                    .clamp(MIN_TPO_VALUE_AREA_PERCENT, MAX_TPO_VALUE_AREA_PERCENT),
                merge_sessions: tpo_merge::normalized_merge_sessions(merge_sessions),
                split_periods,
                colors,
                visible,
            }),
            PersistedKlineStudy::BigTrades {
                threshold,
                radius_scale,
                buy_color,
                sell_color,
                visible,
                cluster,
                mode,
                show_size_text,
            } => Ok(Self::BigTrades {
                threshold: threshold.clamp(MIN_BIG_TRADES_THRESHOLD, MAX_BIG_TRADES_THRESHOLD),
                radius_scale: radius_scale.map(|scale| scale.clamp(10, 200)),
                buy_color,
                sell_color,
                visible,
                cluster: cluster.clamped(),
                mode,
                show_size_text,
            }),
            PersistedKlineStudy::Liquidity {
                visible,
                opacity_percent,
                range_bps,
                contrast,
                show_walls,
                show_icebergs,
                wall_multiple,
            } => Ok(Self::Liquidity {
                visible,
                opacity_percent: opacity_percent
                    .clamp(MIN_LIQUIDITY_OPACITY_PERCENT, MAX_LIQUIDITY_OPACITY_PERCENT),
                range_bps: range_bps.clamp(MIN_LIQUIDITY_RANGE_BPS, MAX_LIQUIDITY_RANGE_BPS),
                contrast,
                show_walls,
                show_icebergs,
                wall_multiple: wall_multiple
                    .clamp(MIN_LIQUIDITY_WALL_MULTIPLE, MAX_LIQUIDITY_WALL_MULTIPLE),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum KlineStudyId {
    VolumeProfileVisibleRange(StudyDataSource),
    VolumeProfileRecurring(StudyDataSource),
    VolumeProfileSession(StudyDataSource),
    TpoProfile(StudyDataSource),
    BigTrades,
    Liquidity,
}

impl KlineStudy {
    pub const ALL: [Self; 10] = [
        Self::VolumeProfile {
            source: StudyDataSource::Kline,
            schedule: VolumeProfileSchedule::VisibleRange,
            colors: VolumeProfileColorConfig::defaults(),
            width_percent: DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
            opacity_percent: DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT,
            visible: true,
        },
        Self::TpoProfile {
            source: StudyDataSource::Kline,
            anchor: TpoAnchor::Daily,
            letter_period: DEFAULT_TPO_LETTER_PERIOD,
            value_area_percent: DEFAULT_TPO_VALUE_AREA_PERCENT,
            merge_sessions: tpo_merge::default_tpo_merge_sessions(),
            split_periods: false,
            colors: TpoColorConfig::defaults(),
            visible: true,
        },
        Self::VolumeProfile {
            source: StudyDataSource::Kline,
            schedule: VolumeProfileSchedule::Recurring {
                interval: DEFAULT_RECURRING_VOLUME_PROFILE_INTERVAL,
            },
            colors: VolumeProfileColorConfig::defaults(),
            width_percent: DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
            opacity_percent: DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT,
            visible: true,
        },
        Self::VolumeProfile {
            source: StudyDataSource::Kline,
            schedule: VolumeProfileSchedule::Session(SessionKind::NewYorkCash),
            colors: VolumeProfileColorConfig::defaults(),
            width_percent: DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
            opacity_percent: DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT,
            visible: true,
        },
        Self::VolumeProfile {
            source: StudyDataSource::Trades,
            schedule: VolumeProfileSchedule::VisibleRange,
            colors: VolumeProfileColorConfig::defaults(),
            width_percent: DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
            opacity_percent: DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT,
            visible: true,
        },
        Self::TpoProfile {
            source: StudyDataSource::Trades,
            anchor: TpoAnchor::Daily,
            letter_period: DEFAULT_TPO_LETTER_PERIOD,
            value_area_percent: DEFAULT_TPO_VALUE_AREA_PERCENT,
            merge_sessions: tpo_merge::default_tpo_merge_sessions(),
            split_periods: false,
            colors: TpoColorConfig::defaults(),
            visible: true,
        },
        Self::VolumeProfile {
            source: StudyDataSource::Trades,
            schedule: VolumeProfileSchedule::Recurring {
                interval: DEFAULT_RECURRING_VOLUME_PROFILE_INTERVAL,
            },
            colors: VolumeProfileColorConfig::defaults(),
            width_percent: DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
            opacity_percent: DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT,
            visible: true,
        },
        Self::VolumeProfile {
            source: StudyDataSource::Trades,
            schedule: VolumeProfileSchedule::Session(SessionKind::NewYorkCash),
            colors: VolumeProfileColorConfig::defaults(),
            width_percent: DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
            opacity_percent: DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT,
            visible: true,
        },
        Self::BigTrades {
            threshold: DEFAULT_BIG_TRADES_THRESHOLD,
            radius_scale: default_big_trades_radius_scale(),
            buy_color: default_big_trades_buy_color(),
            sell_color: default_big_trades_sell_color(),
            visible: true,
            cluster: ClusterSettings::defaults(),
            mode: ThresholdMode::Fixed,
            show_size_text: false,
        },
        Self::Liquidity {
            visible: false,
            opacity_percent: DEFAULT_LIQUIDITY_OPACITY_PERCENT,
            range_bps: DEFAULT_LIQUIDITY_RANGE_BPS,
            contrast: HeatContrast::Auto,
            show_walls: true,
            show_icebergs: true,
            wall_multiple: DEFAULT_LIQUIDITY_WALL_MULTIPLE,
        },
    ];

    pub fn defaults() -> Vec<Self> {
        Self::ALL.to_vec()
    }

    fn default_for_type(self) -> Self {
        Self::ALL
            .into_iter()
            .find(|default| default.is_same_type(self))
            .unwrap_or(self)
    }

    pub fn default_for_type_for_basis(self, basis: Basis) -> Self {
        self.default_for_type()
            .normalized_for_basis(basis)
            .unwrap_or_else(|| self.default_for_type())
            .with_visibility(self.visible())
    }

    pub fn with_default_inputs(self, basis: Basis) -> Self {
        self.default_for_type_for_basis(basis).with_style_from(self)
    }

    pub fn with_default_style(self) -> Self {
        self.with_style_from(self.default_for_type())
    }

    fn with_style_from(mut self, other: Self) -> Self {
        match (&mut self, other) {
            (
                Self::VolumeProfile {
                    colors,
                    width_percent,
                    opacity_percent,
                    ..
                },
                Self::VolumeProfile {
                    colors: other_colors,
                    width_percent: other_width,
                    opacity_percent: other_opacity,
                    ..
                },
            ) => {
                *colors = other_colors;
                *width_percent = other_width;
                *opacity_percent = other_opacity;
            }
            (Self::TpoProfile { colors, .. }, Self::TpoProfile { colors: other, .. }) => {
                *colors = other;
            }
            (
                Self::BigTrades {
                    buy_color,
                    sell_color,
                    ..
                },
                Self::BigTrades {
                    buy_color: other_buy,
                    sell_color: other_sell,
                    ..
                },
            ) => {
                *buy_color = other_buy;
                *sell_color = other_sell;
            }
            (
                Self::Liquidity {
                    opacity_percent,
                    contrast,
                    ..
                },
                Self::Liquidity {
                    opacity_percent: other_opacity,
                    contrast: other_contrast,
                    ..
                },
            ) => {
                *opacity_percent = other_opacity;
                *contrast = other_contrast;
            }
            _ => unreachable!("study defaults retain the study type"),
        }
        self
    }

    pub const fn visible(self) -> bool {
        match self {
            Self::VolumeProfile { visible, .. }
            | Self::TpoProfile { visible, .. }
            | Self::BigTrades { visible, .. }
            | Self::Liquidity { visible, .. } => visible,
        }
    }

    pub const fn with_visibility(self, visible: bool) -> Self {
        match self {
            Self::VolumeProfile {
                source,
                schedule,
                colors,
                width_percent,
                opacity_percent,
                ..
            } => Self::VolumeProfile {
                source,
                schedule,
                colors,
                width_percent,
                opacity_percent,
                visible,
            },
            Self::TpoProfile {
                source,
                anchor,
                letter_period,
                value_area_percent,
                merge_sessions,
                split_periods,
                colors,
                ..
            } => Self::TpoProfile {
                source,
                anchor,
                letter_period,
                value_area_percent,
                merge_sessions,
                split_periods,
                colors,
                visible,
            },
            Self::BigTrades {
                threshold,
                radius_scale,
                buy_color,
                sell_color,
                cluster,
                mode,
                show_size_text,
                ..
            } => Self::BigTrades {
                threshold,
                radius_scale,
                buy_color,
                sell_color,
                visible,
                cluster,
                mode,
                show_size_text,
            },
            Self::Liquidity {
                opacity_percent,
                range_bps,
                contrast,
                show_walls,
                show_icebergs,
                wall_multiple,
                ..
            } => Self::Liquidity {
                visible,
                opacity_percent,
                range_bps,
                contrast,
                show_walls,
                show_icebergs,
                wall_multiple,
            },
        }
    }

    pub const fn id(self) -> KlineStudyId {
        match self {
            Self::VolumeProfile {
                source,
                schedule: VolumeProfileSchedule::VisibleRange,
                ..
            } => KlineStudyId::VolumeProfileVisibleRange(source),
            Self::VolumeProfile {
                source,
                schedule: VolumeProfileSchedule::Recurring { .. },
                ..
            } => KlineStudyId::VolumeProfileRecurring(source),
            Self::VolumeProfile {
                source,
                schedule: VolumeProfileSchedule::Session(_),
                ..
            } => KlineStudyId::VolumeProfileSession(source),
            Self::TpoProfile { source, .. } => KlineStudyId::TpoProfile(source),
            Self::BigTrades { .. } => KlineStudyId::BigTrades,
            Self::Liquidity { .. } => KlineStudyId::Liquidity,
        }
    }

    pub fn is_same_type(self, other: Self) -> bool {
        self.id() == other.id()
    }

    pub fn requires_reconfiguration(self, previous: Self) -> bool {
        match (self, previous) {
            (
                Self::VolumeProfile {
                    source,
                    schedule,
                    colors: _,
                    width_percent: _,
                    opacity_percent: _,
                    visible: _,
                },
                Self::VolumeProfile {
                    source: previous_source,
                    schedule: previous_schedule,
                    colors: _,
                    width_percent: _,
                    opacity_percent: _,
                    visible: _,
                },
            ) => (source, schedule) != (previous_source, previous_schedule),
            (
                Self::TpoProfile {
                    source,
                    anchor,
                    letter_period,
                    value_area_percent,
                    colors: _,
                    ..
                },
                Self::TpoProfile {
                    source: previous_source,
                    anchor: previous_anchor,
                    letter_period: previous_letter_period,
                    value_area_percent: previous_value_area_percent,
                    colors: _,
                    ..
                },
            ) => {
                (source, anchor, letter_period, value_area_percent)
                    != (
                        previous_source,
                        previous_anchor,
                        previous_letter_period,
                        previous_value_area_percent,
                    )
            }
            // Opacity, contrast and visibility only change the drawing. Range
            // is applied to the live grid, which keeps its columns when it can.
            (Self::Liquidity { .. }, Self::Liquidity { .. }) => false,
            (
                Self::BigTrades {
                    threshold,
                    radius_scale: _,
                    buy_color: _,
                    sell_color: _,
                    visible,
                    cluster,
                    mode,
                    show_size_text: _,
                },
                Self::BigTrades {
                    threshold: previous_threshold,
                    radius_scale: _,
                    buy_color: _,
                    sell_color: _,
                    visible: previous_visible,
                    cluster: previous_cluster,
                    mode: previous_mode,
                    show_size_text: _,
                },
            ) => {
                (threshold, visible, cluster, mode)
                    != (
                        previous_threshold,
                        previous_visible,
                        previous_cluster,
                        previous_mode,
                    )
            }
            _ => true,
        }
    }

    pub fn is_available(self, basis: Basis) -> bool {
        match self {
            Self::VolumeProfile { schedule, .. } => schedule.is_available(basis),
            Self::TpoProfile { .. } => matches!(basis, Basis::Time(_)),
            Self::BigTrades { .. } => true,
            Self::Liquidity { .. } => matches!(basis, Basis::Time(_)),
        }
    }

    pub fn is_interval_available(self, basis: Basis) -> bool {
        match self {
            Self::VolumeProfile { schedule, .. } => schedule.is_interval_available(basis),
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => {
                self.is_available(basis)
            }
        }
    }

    pub const fn requires_trade_data(self) -> bool {
        self.source().requires_trade_data()
    }

    pub const fn source(self) -> StudyDataSource {
        match self {
            Self::VolumeProfile { source, .. } | Self::TpoProfile { source, .. } => source,
            Self::BigTrades { .. } => StudyDataSource::Trades,
            Self::Liquidity { .. } => StudyDataSource::OrderBook,
        }
    }

    /// How the study relates to the pane's exclusive profile source.
    pub const fn source_constraint(self) -> SourceConstraint {
        match self {
            Self::VolumeProfile { source, .. } | Self::TpoProfile { source, .. } => {
                SourceConstraint::Exclusive(source)
            }
            Self::BigTrades { .. } | Self::Liquidity { .. } => SourceConstraint::Independent,
        }
    }

    pub fn same_family(self, other: Self) -> bool {
        matches!(
            (self, other),
            (
                Self::VolumeProfile {
                    schedule: VolumeProfileSchedule::VisibleRange,
                    ..
                },
                Self::VolumeProfile {
                    schedule: VolumeProfileSchedule::VisibleRange,
                    ..
                },
            ) | (
                Self::VolumeProfile {
                    schedule: VolumeProfileSchedule::Recurring { .. },
                    ..
                },
                Self::VolumeProfile {
                    schedule: VolumeProfileSchedule::Recurring { .. },
                    ..
                },
            ) | (
                Self::VolumeProfile {
                    schedule: VolumeProfileSchedule::Session(_),
                    ..
                },
                Self::VolumeProfile {
                    schedule: VolumeProfileSchedule::Session(_),
                    ..
                },
            ) | (Self::TpoProfile { .. }, Self::TpoProfile { .. })
                | (Self::BigTrades { .. }, Self::BigTrades { .. })
                | (Self::Liquidity { .. }, Self::Liquidity { .. })
        )
    }

    pub fn normalized_for_basis(self, basis: Basis) -> Option<Self> {
        if self.is_interval_available(basis) {
            return Some(self);
        }

        match self {
            Self::VolumeProfile {
                source,
                schedule: VolumeProfileSchedule::Recurring { .. },
                colors,
                width_percent,
                opacity_percent,
                visible,
            } => VolumeProfileSchedule::minimum_recurring_interval(basis).map(|interval| {
                Self::VolumeProfile {
                    source,
                    schedule: VolumeProfileSchedule::Recurring { interval },
                    colors,
                    width_percent,
                    opacity_percent,
                    visible,
                }
            }),
            // A session profile has no coarser fallback: it is unavailable on
            // charts above 30 minutes.
            Self::VolumeProfile { .. } => None,
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => {
                self.is_available(basis).then_some(self)
            }
        }
    }

    pub const fn volume_profile_schedule(self) -> Option<VolumeProfileSchedule> {
        match self {
            Self::VolumeProfile { schedule, .. } => Some(schedule),
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    pub const fn volume_profile_colors(self) -> Option<VolumeProfileColorConfig> {
        match self {
            Self::VolumeProfile { colors, .. } => Some(colors),
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    const fn volume_profile_width_percent(self) -> Option<u8> {
        match self {
            Self::VolumeProfile { width_percent, .. } => Some(width_percent),
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    const fn volume_profile_opacity_percent(self) -> Option<u8> {
        match self {
            Self::VolumeProfile {
                opacity_percent, ..
            } => Some(opacity_percent),
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    pub fn volume_profile_opacity_ratio(self) -> Option<f32> {
        Some(
            f32::from(self.volume_profile_opacity_percent()?.clamp(
                MIN_VOLUME_PROFILE_OPACITY_PERCENT,
                MAX_VOLUME_PROFILE_OPACITY_PERCENT,
            )) / f32::from(MAX_VOLUME_PROFILE_OPACITY_PERCENT),
        )
    }

    pub fn volume_profile_opacity_scale(self) -> Option<f32> {
        let opacity = f32::from(self.volume_profile_opacity_percent()?.clamp(
            MIN_VOLUME_PROFILE_OPACITY_PERCENT,
            MAX_VOLUME_PROFILE_OPACITY_PERCENT,
        ));
        Some(opacity / f32::from(self.volume_profile_schedule()?.default_opacity_percent()))
    }

    pub fn volume_profile_width_ratio(self) -> Option<f32> {
        Some(
            f32::from(self.volume_profile_width_percent()?.clamp(
                MIN_VOLUME_PROFILE_WIDTH_PERCENT,
                MAX_VOLUME_PROFILE_WIDTH_PERCENT,
            )) / f32::from(MAX_VOLUME_PROFILE_WIDTH_PERCENT),
        )
    }

    /// Settings of the liquidity heatmap. `None` for other studies.
    pub const fn liquidity(self) -> Option<LiquidityConfig> {
        match self {
            Self::Liquidity {
                opacity_percent,
                range_bps,
                contrast,
                show_walls,
                show_icebergs,
                wall_multiple,
                ..
            } => Some(LiquidityConfig {
                opacity_percent,
                range_bps,
                contrast,
                show_walls,
                show_icebergs,
                wall_multiple,
            }),
            _ => None,
        }
    }

    pub const fn is_tpo_profile(self) -> bool {
        matches!(self, Self::TpoProfile { .. })
    }

    pub fn big_trades(self) -> Option<BigTradesConfig> {
        match self {
            Self::BigTrades {
                threshold,
                radius_scale,
                buy_color,
                sell_color,
                cluster,
                mode,
                show_size_text,
                ..
            } => Some(BigTradesConfig {
                cluster: cluster.for_threshold(mode),
                threshold,
                mode,
                show_size_text,
                radius_scale,
                buy_color,
                sell_color,
            }),
            _ => None,
        }
    }

    pub const fn tpo_anchor(self) -> Option<TpoAnchor> {
        match self {
            Self::TpoProfile { anchor, .. } => Some(anchor),
            Self::VolumeProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    pub const fn tpo_colors(self) -> Option<TpoColorConfig> {
        match self {
            Self::TpoProfile { colors, .. } => Some(colors),
            Self::VolumeProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    /// Sessions per composite; `None` for studies that are not TPO profiles.
    pub const fn tpo_merge_sessions(self) -> Option<u8> {
        match self {
            Self::TpoProfile { merge_sessions, .. } => Some(merge_sessions),
            Self::VolumeProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    pub const fn tpo_split_periods(self) -> Option<bool> {
        match self {
            Self::TpoProfile { split_periods, .. } => Some(split_periods),
            Self::VolumeProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }

    /// Profile grouping of a recurring or session volume profile. `None` for
    /// other studies.
    pub fn recurring_profile_period(self) -> Option<ProfilePeriod> {
        match self {
            Self::VolumeProfile { schedule, .. } => match schedule {
                VolumeProfileSchedule::Recurring { .. } | VolumeProfileSchedule::Session(_) => {
                    schedule.period()
                }
                VolumeProfileSchedule::VisibleRange => None,
            },
            Self::TpoProfile { .. } | Self::BigTrades { .. } | Self::Liquidity { .. } => None,
        }
    }
}

impl Display for KlineStudy {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VolumeProfile {
                source, schedule, ..
            } => {
                write!(formatter, "{source} Volume Profile ({schedule})")
            }
            Self::TpoProfile {
                source,
                anchor,
                letter_period,
                ..
            } => {
                write!(
                    formatter,
                    "{source} TPO Profile ({anchor}, {letter_period})"
                )
            }
            Self::Liquidity { .. } => write!(formatter, "Liquidity heatmap"),
            Self::BigTrades {
                threshold, mode, ..
            } => match mode {
                ThresholdMode::Fixed => {
                    write!(
                        formatter,
                        "Big Trades ({})",
                        big_trades_threshold_label(*threshold)
                    )
                }
                ThresholdMode::Auto(level) => {
                    write!(formatter, "Big Trades (Auto {})", level.label())
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tpo_study_saved_before_merge_and_split_still_loads_with_defaults() {
        // The JSON a build from before these fields wrote: the same study
        // with the two new keys absent.
        let current = KlineStudy::ALL
            .iter()
            .copied()
            .find(|study| study.is_tpo_profile())
            .expect("default TPO study");
        let mut old = serde_json::to_value(current).expect("serialize TPO study");
        let fields = old
            .get_mut("TpoProfile")
            .and_then(serde_json::Value::as_object_mut)
            .expect("TPO study object");
        fields.remove("merge_sessions");
        fields.remove("split_periods");
        let study: KlineStudy = serde_json::from_value(old).expect("old TPO study JSON parses");
        match study {
            KlineStudy::TpoProfile {
                merge_sessions,
                split_periods,
                ..
            } => {
                assert_eq!(merge_sessions, 1, "saved studies stay unmerged");
                assert!(!split_periods, "saved studies stay stacked");
            }
            other => panic!("unexpected study {other:?}"),
        }
    }

    #[test]
    fn tpo_study_merge_setting_round_trips_and_is_normalized() {
        let study = KlineStudy::ALL
            .iter()
            .copied()
            .find(|study| study.is_tpo_profile())
            .expect("default TPO study");
        let KlineStudy::TpoProfile {
            source,
            anchor,
            letter_period,
            value_area_percent,
            colors,
            visible,
            ..
        } = study
        else {
            unreachable!()
        };
        let edited = KlineStudy::TpoProfile {
            source,
            anchor,
            letter_period,
            value_area_percent,
            merge_sessions: 5,
            split_periods: true,
            colors,
            visible,
        };
        let json = serde_json::to_string(&edited).expect("serialize TPO study");
        let parsed: KlineStudy = serde_json::from_str(&json).expect("parse TPO study");
        assert_eq!(parsed, edited);

        let oversized = json.replace("\"merge_sessions\":5", "\"merge_sessions\":9");
        let clamped: KlineStudy = serde_json::from_str(&oversized).expect("parse clamped");
        assert!(matches!(
            clamped,
            KlineStudy::TpoProfile {
                merge_sessions: 5,
                ..
            }
        ));
    }

    #[test]
    fn recurring_volume_profile_saved_before_sessions_still_loads() {
        let recurring = KlineStudy::ALL
            .iter()
            .copied()
            .find(|study| {
                matches!(
                    study,
                    KlineStudy::VolumeProfile {
                        source: StudyDataSource::Kline,
                        schedule: VolumeProfileSchedule::Recurring { .. },
                        ..
                    }
                )
            })
            .expect("default recurring profile");
        let saved = serde_json::to_string(&recurring).expect("serialize recurring profile");
        let loaded: KlineStudy = serde_json::from_str(&saved).expect("recurring profile loads");
        assert_eq!(loaded, recurring);
        assert_eq!(
            loaded.recurring_profile_period(),
            Some(ProfilePeriod::Fixed(
                DEFAULT_RECURRING_VOLUME_PROFILE_INTERVAL
            ))
        );
    }

    #[test]
    fn session_volume_profile_round_trips_and_has_a_period() {
        let session = KlineStudy::ALL
            .iter()
            .copied()
            .find(|study| {
                matches!(
                    study,
                    KlineStudy::VolumeProfile {
                        source: StudyDataSource::Kline,
                        schedule: VolumeProfileSchedule::Session(_),
                        ..
                    }
                )
            })
            .expect("default session profile");
        let saved = serde_json::to_string(&session).expect("serialize session profile");
        let loaded: KlineStudy = serde_json::from_str(&saved).expect("session profile loads");
        assert_eq!(loaded, session);
        assert_eq!(
            loaded.recurring_profile_period(),
            Some(ProfilePeriod::Session(SessionKind::NewYorkCash))
        );
        assert_eq!(
            session.id(),
            KlineStudyId::VolumeProfileSession(StudyDataSource::Kline)
        );
        assert!(!session.is_interval_available(Basis::Time(Timeframe::H1)));
        assert_eq!(
            session.normalized_for_basis(Basis::Time(Timeframe::H1)),
            None
        );
        assert!(session.is_interval_available(Basis::Time(Timeframe::M5)));
    }

    #[test]
    fn session_and_recurring_profiles_are_different_families() {
        let session = KlineStudy::ALL
            .iter()
            .copied()
            .find(|study| {
                matches!(
                    study.volume_profile_schedule(),
                    Some(VolumeProfileSchedule::Session(_))
                )
            })
            .expect("session profile");
        let recurring = KlineStudy::ALL
            .iter()
            .copied()
            .find(|study| {
                matches!(
                    study.volume_profile_schedule(),
                    Some(VolumeProfileSchedule::Recurring { .. })
                ) && study.source() == session.source()
            })
            .expect("recurring profile");
        assert!(session.same_family(session));
        assert!(!session.same_family(recurring));
    }

    fn big_trades(mode: ThresholdMode, show_size_text: bool) -> KlineStudy {
        match KlineStudy::ALL
            .into_iter()
            .find(|study| study.big_trades().is_some())
            .expect("big trades study")
        {
            KlineStudy::BigTrades {
                threshold,
                radius_scale,
                buy_color,
                sell_color,
                visible,
                cluster,
                ..
            } => KlineStudy::BigTrades {
                threshold,
                radius_scale,
                buy_color,
                sell_color,
                visible,
                cluster,
                mode,
                show_size_text,
            },
            _ => unreachable!("big trades study"),
        }
    }

    #[test]
    fn big_trades_saved_before_modes_load_as_fixed() {
        let study: KlineStudy =
            serde_json::from_str(r#"{"BigTrades":{"threshold":50000}}"#).unwrap();
        let config = study.big_trades().unwrap();
        assert_eq!(config.mode, ThresholdMode::Fixed);
        assert!(!config.show_size_text);
        assert_eq!(config.threshold, 50_000);
    }

    #[test]
    fn big_trades_auto_mode_round_trips() {
        let study = big_trades(ThresholdMode::Auto(AutoLevel::Medium), true);
        let json = serde_json::to_string(&study).unwrap();
        let loaded: KlineStudy = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, study);
        assert_eq!(loaded.to_string(), "Big Trades (Auto medium)");
    }

    #[test]
    fn big_trades_auto_forces_clustering_only_when_read() {
        let study = big_trades(ThresholdMode::Auto(AutoLevel::Strong), false);
        assert!(study.big_trades().unwrap().cluster.enabled);
        // The saved study keeps the user's own choice.
        let KlineStudy::BigTrades { cluster, .. } = study else {
            panic!("big trades study");
        };
        assert!(!cluster.enabled);
    }

    #[test]
    fn big_trades_mode_change_reconfigures_but_size_text_does_not() {
        let fixed = big_trades(ThresholdMode::Fixed, false);
        let auto = big_trades(ThresholdMode::Auto(AutoLevel::Medium), false);
        assert!(auto.requires_reconfiguration(fixed));
        assert!(!big_trades(ThresholdMode::Fixed, true).requires_reconfiguration(fixed));
    }

    fn liquidity(opacity_percent: u8, range_bps: u16, contrast: HeatContrast) -> KlineStudy {
        KlineStudy::Liquidity {
            visible: true,
            opacity_percent,
            range_bps,
            contrast,
            show_walls: true,
            show_icebergs: true,
            wall_multiple: DEFAULT_LIQUIDITY_WALL_MULTIPLE,
        }
    }

    fn tick_count() -> crate::aggr::TickCount {
        crate::aggr::TickCount(50)
    }

    #[test]
    fn liquidity_study_round_trips() {
        let study = liquidity(70, 250, HeatContrast::Linear);
        let json = serde_json::to_string(&study).unwrap();
        let loaded: KlineStudy = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, study);
        assert_eq!(loaded.to_string(), "Liquidity heatmap");
        assert_eq!(loaded.id(), KlineStudyId::Liquidity);
    }

    #[test]
    fn liquidity_study_clamps_and_fills_missing_fields() {
        let study: KlineStudy = serde_json::from_str(r#"{"Liquidity":{}}"#).unwrap();
        assert_eq!(
            study,
            liquidity(55, 100, HeatContrast::Auto).with_visibility(true)
        );

        let study: KlineStudy = serde_json::from_str(
            r#"{"Liquidity":{"visible":false,"opacity_percent":1,"range_bps":9000,"contrast":"Linear"}}"#,
        )
        .unwrap();
        assert_eq!(
            study,
            KlineStudy::Liquidity {
                visible: false,
                opacity_percent: MIN_LIQUIDITY_OPACITY_PERCENT,
                range_bps: MAX_LIQUIDITY_RANGE_BPS,
                contrast: HeatContrast::Linear,
                show_walls: true,
                show_icebergs: true,
                wall_multiple: DEFAULT_LIQUIDITY_WALL_MULTIPLE,
            }
        );

        let study: KlineStudy =
            serde_json::from_str(r#"{"Liquidity":{"opacity_percent":200,"range_bps":1}}"#).unwrap();
        let config = study.liquidity().unwrap();
        assert_eq!(config.opacity_percent, MAX_LIQUIDITY_OPACITY_PERCENT);
        assert_eq!(config.range_bps, MIN_LIQUIDITY_RANGE_BPS);
    }

    #[test]
    fn liquidity_study_saved_before_walls_loads_with_them_on() {
        let saved = r#"{"Liquidity":{"visible":true,"opacity_percent":40,"range_bps":200,"contrast":"Linear"}}"#;
        let study: KlineStudy = serde_json::from_str(saved).unwrap();
        let config = study.liquidity().unwrap();
        assert!(config.show_walls);
        assert!(config.show_icebergs);
        assert_eq!(config.wall_multiple, DEFAULT_LIQUIDITY_WALL_MULTIPLE);
        assert_eq!(config.opacity_percent, 40);
    }

    #[test]
    fn liquidity_wall_settings_round_trip_and_clamp() {
        let study = KlineStudy::Liquidity {
            visible: true,
            opacity_percent: 55,
            range_bps: 100,
            contrast: HeatContrast::Auto,
            show_walls: false,
            show_icebergs: true,
            wall_multiple: 9,
        };
        let json = serde_json::to_string(&study).unwrap();
        let loaded: KlineStudy = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, study);

        let high: KlineStudy =
            serde_json::from_str(r#"{"Liquidity":{"wall_multiple":99,"show_icebergs":false}}"#)
                .unwrap();
        let config = high.liquidity().unwrap();
        assert_eq!(config.wall_multiple, MAX_LIQUIDITY_WALL_MULTIPLE);
        assert!(!config.show_icebergs);
        let low: KlineStudy = serde_json::from_str(r#"{"Liquidity":{"wall_multiple":0}}"#).unwrap();
        assert_eq!(
            low.liquidity().unwrap().wall_multiple,
            MIN_LIQUIDITY_WALL_MULTIPLE
        );
    }

    #[test]
    fn liquidity_wall_inputs_survive_visibility_and_reset_to_defaults_with_inputs() {
        let study = KlineStudy::Liquidity {
            visible: true,
            opacity_percent: 20,
            range_bps: 100,
            contrast: HeatContrast::Linear,
            show_walls: false,
            show_icebergs: false,
            wall_multiple: 12,
        };
        let hidden = study.with_visibility(false);
        assert_eq!(hidden.liquidity(), study.liquidity());
        assert!(!hidden.visible());

        // Style is kept when inputs reset, and the wall inputs go back to their defaults.
        let reset = study.with_default_inputs(Basis::Time(Timeframe::M1));
        let config = reset.liquidity().unwrap();
        assert!(config.show_walls && config.show_icebergs);
        assert_eq!(config.wall_multiple, DEFAULT_LIQUIDITY_WALL_MULTIPLE);
        assert_eq!(config.opacity_percent, 20);
        assert!(!reset.requires_reconfiguration(study));
    }

    #[test]
    fn liquidity_study_is_an_independent_order_book_study() {
        let study = liquidity(55, 100, HeatContrast::Auto);
        assert_eq!(study.source(), StudyDataSource::OrderBook);
        assert!(!study.requires_trade_data());
        assert_eq!(study.source_constraint(), SourceConstraint::Independent);
        assert!(!study.is_tpo_profile());
        assert_eq!(study.volume_profile_schedule(), None);
        assert_eq!(study.tpo_anchor(), None);
        assert!(study.big_trades().is_none());
        assert!(study.is_available(Basis::Time(Timeframe::M1)));
        let tick = Basis::Tick(tick_count());
        assert!(!study.is_available(tick));
        assert_eq!(study.normalized_for_basis(tick), None);
    }

    #[test]
    fn liquidity_study_changes_draw_only_and_default_is_off() {
        let base = liquidity(55, 100, HeatContrast::Auto);
        assert!(!liquidity(80, 100, HeatContrast::Auto).requires_reconfiguration(base));
        assert!(!liquidity(55, 100, HeatContrast::Linear).requires_reconfiguration(base));
        assert!(!base.with_visibility(false).requires_reconfiguration(base));
        assert!(!liquidity(55, 200, HeatContrast::Auto).requires_reconfiguration(base));

        let default = KlineStudy::ALL
            .into_iter()
            .find(|study| study.id() == KlineStudyId::Liquidity)
            .expect("liquidity default");
        assert!(!default.visible());
    }

    #[test]
    fn liquidity_study_style_is_kept_when_inputs_reset() {
        let styled = liquidity(20, 300, HeatContrast::Linear);
        let reset = styled.with_default_inputs(Basis::Time(Timeframe::M1));
        assert_eq!(
            reset.liquidity().unwrap().range_bps,
            DEFAULT_LIQUIDITY_RANGE_BPS
        );
        assert_eq!(reset.liquidity().unwrap().opacity_percent, 20);
        assert_eq!(reset.liquidity().unwrap().contrast, HeatContrast::Linear);
    }
}
