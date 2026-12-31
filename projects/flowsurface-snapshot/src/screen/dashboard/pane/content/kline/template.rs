//! Chart templates: one choice sets the footprint and the studies for a view.

use super::studies::StudyCommand;
use super::{Action, ChartCommand, DEFAULT_HORIZONTAL_OFFSET_UNITS, KlineChart};
use crate::screen::dashboard::pane::ChartAction;
use crate::screen::dashboard::workspace_presets::{auto_big_trades, liquidity_study};
use data::chart::Basis;
use data::chart::kline::footprint::ClusterKind;
use data::chart::kline::studies::ProfileDisplay;
use data::chart::kline::{
    DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT,
    DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT, DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
    HorizontalWorld, KlineStudy, StudyDataSource, VolumeProfileColorConfig, VolumeProfileSchedule,
};
use data::session::SessionKind;
use exchange::Timeframe;

const DAY_MS: f32 = 86_400_000.0;
/// Width of a daily or weekly profile, as a share of its period.
const PERIOD_WIDTH_PERCENT: u8 = 30;
const COMPOSITE_WIDTH_PERCENT: u8 = 25;
/// How much of the chart a template shows when it opens.
const DAILY_VIEW_DAYS: f32 = 2.5;
const WEEKLY_VIEW_WEEKS: f32 = 1.5;
const COMPOSITE_VIEW_BARS: f32 = 300.0;

/// A named view: the footprint and the studies set in one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartTemplate {
    OrderFlowVolume,
    OrderFlowBidAsk,
    DailyVolume,
    DailyDelta,
    DailyValues,
    WeeklyVolume,
    WeeklyDelta,
    CompositeVolume,
}

impl ChartTemplate {
    pub const ALL: [Self; 8] = [
        Self::OrderFlowVolume,
        Self::OrderFlowBidAsk,
        Self::DailyVolume,
        Self::DailyDelta,
        Self::DailyValues,
        Self::WeeklyVolume,
        Self::WeeklyDelta,
        Self::CompositeVolume,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::OrderFlowVolume => "Order flow: volume profile",
            Self::OrderFlowBidAsk => "Order flow: bid/ask",
            Self::DailyVolume => "Daily volume profile",
            Self::DailyDelta => "Daily delta profile",
            Self::DailyValues => "Daily profile values",
            Self::WeeklyVolume => "Weekly volume profile",
            Self::WeeklyDelta => "Weekly delta profile",
            Self::CompositeVolume => "Composite volume profile",
        }
    }
}

/// The templates a chart offers on its basis, and the one that matches it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateStatus {
    pub active: Option<ChartTemplate>,
    available: Vec<ChartTemplate>,
}

impl TemplateStatus {
    pub fn is_available(&self, template: ChartTemplate) -> bool {
        self.available.contains(&template)
    }
}

fn profile(
    schedule: VolumeProfileSchedule,
    display: ProfileDisplay,
    width_percent: u8,
) -> KlineStudy {
    let opacity_percent = match schedule {
        VolumeProfileSchedule::VisibleRange => DEFAULT_VISIBLE_VOLUME_PROFILE_OPACITY_PERCENT,
        VolumeProfileSchedule::Recurring { .. } | VolumeProfileSchedule::Session(_) => {
            DEFAULT_RECURRING_VOLUME_PROFILE_OPACITY_PERCENT
        }
    };
    KlineStudy::VolumeProfile {
        source: StudyDataSource::Kline,
        schedule,
        colors: VolumeProfileColorConfig::defaults().with_display(display),
        width_percent,
        opacity_percent,
        visible: true,
    }
}

fn daily(display: ProfileDisplay) -> KlineStudy {
    profile(
        VolumeProfileSchedule::Recurring {
            interval: Timeframe::D1,
        },
        display,
        PERIOD_WIDTH_PERCENT,
    )
}

fn weekly(display: ProfileDisplay) -> KlineStudy {
    profile(
        VolumeProfileSchedule::Session(SessionKind::Week),
        display,
        PERIOD_WIDTH_PERCENT,
    )
}

fn new_york(display: ProfileDisplay) -> KlineStudy {
    profile(
        VolumeProfileSchedule::Session(SessionKind::NewYorkCash),
        display,
        DEFAULT_VOLUME_PROFILE_WIDTH_PERCENT,
    )
}

fn composite() -> KlineStudy {
    profile(
        VolumeProfileSchedule::VisibleRange,
        ProfileDisplay::ValueArea,
        COMPOSITE_WIDTH_PERCENT,
    )
}

/// The template that a visible volume profile of this schedule and display matches.
fn template_for_profile(
    schedule: VolumeProfileSchedule,
    display: ProfileDisplay,
) -> Option<ChartTemplate> {
    match (schedule, display) {
        (
            VolumeProfileSchedule::Recurring {
                interval: Timeframe::D1,
            },
            ProfileDisplay::ValueArea,
        ) => Some(ChartTemplate::DailyVolume),
        (
            VolumeProfileSchedule::Recurring {
                interval: Timeframe::D1,
            },
            ProfileDisplay::Delta,
        ) => Some(ChartTemplate::DailyDelta),
        (
            VolumeProfileSchedule::Recurring {
                interval: Timeframe::D1,
            },
            ProfileDisplay::Values,
        ) => Some(ChartTemplate::DailyValues),
        (VolumeProfileSchedule::Session(SessionKind::Week), ProfileDisplay::ValueArea) => {
            Some(ChartTemplate::WeeklyVolume)
        }
        (VolumeProfileSchedule::Session(SessionKind::Week), ProfileDisplay::Delta) => {
            Some(ChartTemplate::WeeklyDelta)
        }
        (VolumeProfileSchedule::VisibleRange, ProfileDisplay::ValueArea) => {
            Some(ChartTemplate::CompositeVolume)
        }
        _ => None,
    }
}

impl KlineChart {
    pub fn template_status(&self) -> TemplateStatus {
        TemplateStatus {
            active: self.active_template(),
            available: ChartTemplate::ALL
                .into_iter()
                .filter(|template| self.template_available(*template))
                .collect(),
        }
    }

    /// The template that matches the footprint and the visible studies now.
    fn active_template(&self) -> Option<ChartTemplate> {
        let footprint = self.options.footprint;
        if footprint.visible {
            return match footprint.cluster_kind {
                ClusterKind::VolumeProfile => Some(ChartTemplate::OrderFlowVolume),
                ClusterKind::BidAsk => Some(ChartTemplate::OrderFlowBidAsk),
                _ => None,
            };
        }
        self.studies
            .active()
            .filter(|study| study.visible())
            .find_map(|study| match study {
                KlineStudy::VolumeProfile {
                    source: StudyDataSource::Kline,
                    schedule,
                    colors,
                    ..
                } => template_for_profile(schedule, colors.display),
                _ => None,
            })
    }

    /// The profile of the order flow templates: New York session when the
    /// basis holds it, otherwise the daily profile.
    fn order_flow_profile(&self) -> Option<KlineStudy> {
        let new_york = new_york(ProfileDisplay::ValueArea);
        if new_york.is_available(self.basis) {
            return Some(new_york);
        }
        let daily = daily(ProfileDisplay::ValueArea);
        daily.is_interval_available(self.basis).then_some(daily)
    }

    fn template_available(&self, template: ChartTemplate) -> bool {
        let basis = self.basis;
        match template {
            ChartTemplate::OrderFlowVolume | ChartTemplate::OrderFlowBidAsk => {
                self.order_flow_profile().is_some()
            }
            ChartTemplate::DailyVolume | ChartTemplate::DailyDelta | ChartTemplate::DailyValues => {
                daily(ProfileDisplay::ValueArea).is_interval_available(basis)
            }
            ChartTemplate::WeeklyVolume | ChartTemplate::WeeklyDelta => {
                weekly(ProfileDisplay::ValueArea).is_interval_available(basis)
            }
            ChartTemplate::CompositeVolume => composite().is_available(basis),
        }
    }

    /// Applies a template. Returns the fetch that its data needs, if any.
    pub fn apply_template(&mut self, template: ChartTemplate) -> Option<Action> {
        if !self.template_available(template) {
            return None;
        }
        let mut fetch = None;
        for command in self.template_commands(template) {
            if let Some(ChartAction::RequestFetch(requests)) = self.apply_command_inner(command) {
                fetch = Some(requests);
            }
        }
        match template {
            ChartTemplate::OrderFlowVolume | ChartTemplate::OrderFlowBidAsk => self.fit_footprint(),
            ChartTemplate::DailyVolume | ChartTemplate::DailyDelta | ChartTemplate::DailyValues => {
                self.fit_bars_in_view(DAILY_VIEW_DAYS * DAY_MS / self.basis_ms())
            }
            ChartTemplate::WeeklyVolume | ChartTemplate::WeeklyDelta => {
                self.fit_bars_in_view(WEEKLY_VIEW_WEEKS * 7.0 * DAY_MS / self.basis_ms())
            }
            ChartTemplate::CompositeVolume => self.fit_bars_in_view(COMPOSITE_VIEW_BARS),
        }
        fetch.map(Action::RequestFetch)
    }

    /// The commands of a template. Indicators are left as the user set them.
    fn template_commands(&self, template: ChartTemplate) -> Vec<ChartCommand> {
        let mut commands = Vec::new();
        let order_flow_kind = match template {
            ChartTemplate::OrderFlowVolume => Some(ClusterKind::VolumeProfile),
            ChartTemplate::OrderFlowBidAsk => Some(ClusterKind::BidAsk),
            _ => None,
        };
        if let Some(kind) = order_flow_kind {
            if !self.trade_data_enabled() {
                commands.push(ChartCommand::SetTradeDataEnabled(true));
            }
            commands.push(ChartCommand::SetFootprintClusterKind { kind });
            commands.push(ChartCommand::SetFootprintVisible { visible: true });
            let profile = self
                .order_flow_profile()
                .unwrap_or_else(|| daily(ProfileDisplay::ValueArea));
            commands.push(ChartCommand::Study(StudyCommand::Set(vec![
                profile,
                liquidity_study(),
                auto_big_trades(),
            ])));
        } else {
            commands.push(ChartCommand::SetFootprintVisible { visible: false });
            let profile = match template {
                ChartTemplate::DailyVolume => daily(ProfileDisplay::ValueArea),
                ChartTemplate::DailyDelta => daily(ProfileDisplay::Delta),
                ChartTemplate::DailyValues => daily(ProfileDisplay::Values),
                ChartTemplate::WeeklyVolume => weekly(ProfileDisplay::ValueArea),
                ChartTemplate::WeeklyDelta => weekly(ProfileDisplay::Delta),
                _ => composite(),
            };
            commands.push(ChartCommand::Study(StudyCommand::Set(vec![profile])));
        }
        commands
    }

    fn basis_ms(&self) -> f32 {
        match self.basis {
            Basis::Time(timeframe) => timeframe.to_milliseconds() as f32,
            Basis::Tick(_) | Basis::Bar(_) => 1.0,
        }
    }

    /// Autoscale, and the horizontal spacing that puts about `bars` bars on the
    /// plot with the newest bar in view. The spacing is clamped by the viewport.
    fn fit_bars_in_view(&mut self, bars: f32) {
        self.viewport.reset_autoscale();
        if let Some(plot_width) = self
            .viewport
            .plot_width
            .filter(|width| width.is_finite() && *width > 0.0)
            && bars.is_finite()
            && bars > 0.0
        {
            let spacing = plot_width / bars;
            self.viewport.mark_manual_horizontal(HorizontalWorld::new(
                spacing,
                DEFAULT_HORIZONTAL_OFFSET_UNITS,
            ));
        }
        self.render_invalidation.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::aggr::TickCount;
    use exchange::adapter::{Exchange, StreamKind};
    use exchange::{Ticker, TickerInfo};

    fn ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.0001,
            0.001,
            None,
        )
    }

    fn chart(basis: Basis) -> KlineChart {
        KlineChart::new(basis, &[ticker()])
    }

    #[test]
    fn each_template_reads_back_as_active_once_applied() {
        for template in ChartTemplate::ALL {
            let mut chart = chart(Basis::Time(Timeframe::M5));
            assert!(
                chart.template_status().is_available(template),
                "{template:?}"
            );
            let _ = chart.apply_template(template);
            assert_eq!(
                chart.template_status().active,
                Some(template),
                "{template:?}"
            );
        }
    }

    #[test]
    fn a_daily_template_after_order_flow_hides_the_footprint_and_keeps_indicators() {
        let mut chart = chart(Basis::Time(Timeframe::M5));
        let _ = chart.apply_template(ChartTemplate::OrderFlowVolume);
        let indicators = chart.indicators.instances.instances().to_vec();

        let _ = chart.apply_template(ChartTemplate::DailyValues);

        assert!(!chart.options.footprint.visible);
        assert_eq!(
            chart.indicators.instances.instances(),
            indicators.as_slice()
        );
        assert_eq!(
            chart.template_status().active,
            Some(ChartTemplate::DailyValues)
        );
    }

    #[test]
    fn order_flow_templates_ask_for_depth_and_trade_streams() {
        let mut chart = chart(Basis::Time(Timeframe::M5));
        let _ = chart.apply_command(ChartCommand::SetTradeDataEnabled(false));

        let _ = chart.apply_template(ChartTemplate::OrderFlowBidAsk);

        let streams = chart.desired_streams();
        assert!(
            streams
                .iter()
                .any(|stream| matches!(stream, StreamKind::Trades { .. })),
            "{streams:?}"
        );
        assert!(
            streams
                .iter()
                .any(|stream| matches!(stream, StreamKind::Depth { .. })),
            "{streams:?}"
        );
    }

    #[test]
    fn every_template_is_disabled_on_a_tick_basis() {
        let status = chart(Basis::Tick(TickCount(50))).template_status();
        for template in ChartTemplate::ALL {
            assert!(!status.is_available(template), "{template:?}");
        }
    }

    #[test]
    fn weekly_templates_are_disabled_on_a_basis_longer_than_four_hours() {
        let status = chart(Basis::Time(Timeframe::D1)).template_status();
        assert!(!status.is_available(ChartTemplate::WeeklyVolume));
        assert!(!status.is_available(ChartTemplate::WeeklyDelta));
        assert!(status.is_available(ChartTemplate::CompositeVolume));
    }
}
