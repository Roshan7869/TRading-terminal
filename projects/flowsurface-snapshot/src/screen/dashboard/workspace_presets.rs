//! The five professional workspaces offered under "New workspace" in the
//! layout manager. Each one is a linked set of panes (one link group, so
//! choosing an instrument once fills the whole workspace) with the studies,
//! indicators and pane settings its purpose needs. Live workspaces open
//! empty until an instrument is chosen; demo workspaces are bound to the
//! offline demo ticker through the same path a restored demo layout uses.

use super::{Dashboard, demo::FeedSource, pane};
use data::chart::kline::studies::ProfileDisplay;
use data::{
    chart::{
        Basis,
        heatmap::Config as HeatmapConfig,
        heatmap::indicators::HeatmapIndicatorConfig,
        kline::{
            AutoLevel, ChartOptions, ChartSettings, Config as KlineConfig, FootprintConfig,
            FootprintImbalanceConfig, FootprintPocConfig, IndicatorConfig, IndicatorId,
            IndicatorInstance, IndicatorInstanceId, KlineStudy, LegendVisibility, PanelConfig,
            SettingsSnapshot, StudyDataSource, ThresholdMode, VolumeProfileSchedule,
            composition::ChartComposition, panel_config_from_spec, studies::analysis::NodeSettings,
        },
    },
    layout::pane::{LinkGroup, Settings, VisualConfig},
    panel::{ladder, tape_flow::GroupWindow, timesales},
};
use exchange::Timeframe;
use iced::widget::pane_grid::{self, Configuration};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceTemplate {
    Context,
    Liquidity,
    Footprint,
    Auction,
    Replay,
    Paper,
}

impl WorkspaceTemplate {
    pub const ALL: [Self; 6] = [
        Self::Context,
        Self::Liquidity,
        Self::Footprint,
        Self::Auction,
        Self::Replay,
        Self::Paper,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Context => "Context",
            Self::Liquidity => "Liquidity",
            Self::Footprint => "Footprint",
            Self::Auction => "Auction",
            Self::Replay => "Replay",
            Self::Paper => "Paper",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Context => "4h, 1h and 15m charts with session profile, VWAP and 30m TPO",
            Self::Liquidity => "Large heatmap with walls and icebergs, ladder and tape",
            Self::Footprint => {
                "5m bid x ask footprint with imbalance, bar statistics, delta candles, CVD and auto big trades"
            }
            Self::Auction => {
                "5m footprint with New York session profile and nodes, liquidity walls, auto big trades, ladder and tape"
            }
            Self::Replay => "5m footprint, heatmap, ladder and tape with the replay drawer open",
            Self::Paper => {
                "5m chart with volume, ladder and tape with the paper orders drawer open"
            }
        }
    }

    /// Layout name for the live workspace; demo workspaces add a suffix.
    pub const fn layout_name(self) -> &'static str {
        self.name()
    }

    /// Layout name for the demo variant of this workspace.
    pub fn demo_layout_name(self) -> String {
        format!("{} (Demo)", self.name())
    }

    /// The workspace on live panes (empty until an instrument is chosen) or
    /// on the offline demo feed.
    pub fn dashboard(self, demo: bool) -> Dashboard {
        let feed = if demo {
            FeedSource::Demo
        } else {
            FeedSource::None
        };
        let mut dash = Dashboard::from_config(
            self.configuration(feed),
            Vec::new(),
            ChartSettings::default(),
        );
        // A demo feed is bound and stepped once by `from_config`.
        if let Some(drawer) = self.drawer() {
            dash.toggle_drawer(drawer);
        }
        dash
    }

    /// Drawer opened with the workspace, so its panel shows at once.
    fn drawer(self) -> Option<super::DrawerKind> {
        match self {
            Self::Replay => Some(super::DrawerKind::Replay),
            Self::Paper => Some(super::DrawerKind::PaperOrders),
            Self::Context | Self::Liquidity | Self::Footprint | Self::Auction => None,
        }
    }

    pub fn configuration(self, feed: FeedSource) -> Configuration<pane::State> {
        match self {
            Self::Context => context_configuration(feed),
            Self::Liquidity => liquidity_configuration(feed),
            Self::Footprint => footprint_configuration(feed),
            Self::Auction => auction_configuration(feed),
            Self::Replay => replay_configuration(feed),
            Self::Paper => paper_configuration(feed),
        }
    }
}

fn leaf(state: pane::State) -> Configuration<pane::State> {
    Configuration::Pane(state)
}

/// `a` is the top (horizontal split) or left (vertical split) side.
fn split(
    axis: pane_grid::Axis,
    ratio: f32,
    a: Configuration<pane::State>,
    b: Configuration<pane::State>,
) -> Configuration<pane::State> {
    Configuration::Split {
        axis,
        ratio,
        a: Box::new(a),
        b: Box::new(b),
    }
}

fn linked_pane(
    content: pane::Content,
    settings: Settings,
    feed: FeedSource,
) -> Configuration<pane::State> {
    leaf(pane::State::from_config(
        content,
        Vec::new(),
        settings,
        Some(LinkGroup::A),
        feed,
    ))
}

fn timed(basis: Timeframe) -> Settings {
    Settings {
        selected_basis: Some(Basis::Time(basis)),
        ..Settings::default()
    }
}

fn visual(config: VisualConfig) -> Settings {
    Settings {
        visual_config: Some(config),
        ..Settings::default()
    }
}

fn kline_pane(basis: Timeframe, spec: KlineSpec, feed: FeedSource) -> Configuration<pane::State> {
    linked_pane(
        pane::Content::Kline {
            chart: None,
            layout: Some(kline_config(spec)),
        },
        timed(basis),
        feed,
    )
}

fn heatmap_pane(
    config: HeatmapConfig,
    indicators: HeatmapIndicatorConfig,
    feed: FeedSource,
) -> Configuration<pane::State> {
    linked_pane(
        pane::Content::ShaderHeatmap(pane::HeatmapContent::Parked(indicators)),
        visual(VisualConfig::Heatmap(config)),
        feed,
    )
}

fn ladder_pane(config: ladder::Config, feed: FeedSource) -> Configuration<pane::State> {
    linked_pane(
        pane::Content::Ladder(None),
        visual(VisualConfig::Ladder(config)),
        feed,
    )
}

fn tape_pane(config: timesales::Config, feed: FeedSource) -> Configuration<pane::State> {
    linked_pane(
        pane::Content::TimeAndSales(None),
        visual(VisualConfig::TimeAndSales(config)),
        feed,
    )
}

// Chart composition

/// One indicator on a chart: its catalog ID and, when it differs from the
/// catalog default, its input values as JSON.
struct IndicatorSpec {
    id: &'static str,
    inputs: Option<serde_json::Value>,
}

fn indicator(id: &'static str) -> IndicatorSpec {
    IndicatorSpec { id, inputs: None }
}

fn indicator_with(id: &'static str, inputs: serde_json::Value) -> IndicatorSpec {
    IndicatorSpec {
        id,
        inputs: Some(inputs),
    }
}

struct KlineSpec {
    options: ChartOptions,
    indicators: Vec<IndicatorSpec>,
    studies: Vec<KlineStudy>,
    /// Cumulative panel boundaries, used when there is one per gap between
    /// the panels; otherwise the splits follow the panel count.
    splits: Option<Vec<f32>>,
}

/// Panels and splits come from the registered indicator recipes. An
/// indicator the catalog cannot place is left out together with its
/// instance, so the saved panels and instances always agree.
fn kline_config(spec: KlineSpec) -> Box<KlineConfig> {
    let mut composition = ChartComposition::prototype_kline();
    let mut instances = Vec::new();
    for entry in spec.indicators {
        let kind = IndicatorId::parse(entry.id).expect("static indicator ID is valid");
        let id = IndicatorInstanceId::default_for(&kind);
        if !composition.add_indicator(id, kind.clone()) {
            log::warn!("workspace indicator {} is not in the catalog", entry.id);
            continue;
        }
        let mut instance = IndicatorInstance::new(id, kind);
        if let Some(inputs) = entry.inputs {
            instance.config = IndicatorConfig::from_value(inputs);
        }
        instances.push(instance);
    }

    let panels: Vec<PanelConfig> = composition
        .panels
        .iter()
        .map(panel_config_from_spec)
        .collect();
    let mut splits = composition.splits.clone();
    match spec.splits {
        Some(explicit) if explicit.len() + 1 == panels.len() => splits = explicit,
        _ if splits.len() + 1 != panels.len() => splits = even_splits(panels.len()),
        _ => {}
    }

    let active_studies = spec.studies.iter().map(|study| study.id()).collect();
    Box::new(KlineConfig {
        settings: SettingsSnapshot {
            options: spec.options,
            panels,
            splits,
            active_studies,
            study_configs: spec.studies,
            indicator_instances: instances,
            ..Default::default()
        },
        ..Default::default()
    })
}

/// Split positions that give the panels equal height, with the main chart
/// taking the larger share when there are three or more panels.
fn even_splits(count: usize) -> Vec<f32> {
    match count {
        0 | 1 => Vec::new(),
        3 => vec![0.70, 0.85],
        count => (1..count)
            .map(|index| index as f32 / count as f32)
            .collect(),
    }
}

/// Candles without footprint, the chart a context or paper view needs.
fn candle_options() -> ChartOptions {
    ChartOptions {
        trade_data_requested: false,
        footprint: FootprintConfig::default().with_visible(false),
        ..ChartOptions::default()
    }
}

/// Bid x ask footprint with trades on, the same options the Orderflow
/// first-boot chart uses. Order-flow signals stay off until switched on.
fn footprint_options() -> ChartOptions {
    ChartOptions {
        trade_data_requested: true,
        legend_visibility: LegendVisibility::KeepLegendAndValuesVisible,
        footprint: FootprintConfig::default()
            .with_poc(
                FootprintPocConfig::default()
                    .with_show_poc(true)
                    .with_show_npoc(true),
            )
            .with_imbalance(FootprintImbalanceConfig::default().with_show(true)),
        ..ChartOptions::default()
    }
}

fn find_study(predicate: impl Fn(&KlineStudy) -> bool) -> KlineStudy {
    KlineStudy::ALL
        .iter()
        .copied()
        .find(|study| predicate(study))
        .expect("bundled study default exists")
}

/// Daily session volume profile with high and low volume nodes.
fn session_profile_with_nodes() -> KlineStudy {
    match find_study(|study| {
        matches!(
            study,
            KlineStudy::VolumeProfile {
                source: StudyDataSource::Kline,
                schedule: VolumeProfileSchedule::Recurring { .. },
                ..
            }
        )
    }) {
        KlineStudy::VolumeProfile {
            source,
            colors,
            width_percent,
            opacity_percent,
            visible,
            ..
        } => KlineStudy::VolumeProfile {
            source,
            schedule: VolumeProfileSchedule::Recurring {
                interval: Timeframe::D1,
            },
            colors: colors.with_nodes(NodeSettings {
                enabled: true,
                ..NodeSettings::defaults()
            }),
            width_percent,
            opacity_percent,
            visible,
        },
        other => other,
    }
}

/// New York session volume profile with high and low volume nodes and developing
/// lines. It is the only profile study on the Auction chart: profile sources
/// are exclusive per pane.
fn session_profile_new_york() -> KlineStudy {
    match find_study(|study| {
        matches!(
            study,
            KlineStudy::VolumeProfile {
                source: StudyDataSource::Kline,
                schedule: VolumeProfileSchedule::Session(_),
                ..
            }
        )
    }) {
        KlineStudy::VolumeProfile {
            source,
            schedule,
            colors,
            width_percent,
            opacity_percent,
            visible,
        } => KlineStudy::VolumeProfile {
            source,
            schedule,
            colors: colors
                .with_nodes(NodeSettings {
                    enabled: true,
                    ..NodeSettings::defaults()
                })
                .with_show_developing(true)
                .with_display(ProfileDisplay::ValueArea),
            width_percent,
            opacity_percent,
            visible,
        },
        other => other,
    }
}

fn tpo_profile() -> KlineStudy {
    find_study(|study| {
        matches!(
            study,
            KlineStudy::TpoProfile {
                source: StudyDataSource::Kline,
                ..
            }
        )
    })
}

// Workspaces

/// A 2 x 2 grid: 4h (order blocks, volume) and 1h (session profile with
/// nodes, key levels) on top; 15m (anchored VWAP with bands, market
/// structure) and a 30m TPO chart underneath.
fn context_configuration(feed: FeedSource) -> Configuration<pane::State> {
    let four_hour = kline_pane(
        Timeframe::H4,
        KlineSpec {
            options: candle_options(),
            indicators: vec![indicator("core.order-blocks"), indicator("core.volume")],
            splits: None,
            studies: Vec::new(),
        },
        feed,
    );
    let one_hour = kline_pane(
        Timeframe::H1,
        KlineSpec {
            options: candle_options(),
            indicators: vec![indicator("core.key-levels"), indicator("core.volume")],
            splits: None,
            studies: vec![session_profile_with_nodes()],
        },
        feed,
    );
    let fifteen_minute = kline_pane(
        Timeframe::M15,
        KlineSpec {
            options: candle_options(),
            indicators: vec![
                indicator_with(
                    "core.anchored-vwap",
                    serde_json::json!({ "show_bands": true }),
                ),
                indicator("core.market-structure"),
            ],
            splits: None,
            studies: Vec::new(),
        },
        feed,
    );
    let thirty_minute_tpo = kline_pane(
        Timeframe::M30,
        KlineSpec {
            options: candle_options(),
            indicators: Vec::new(),
            splits: None,
            studies: vec![tpo_profile()],
        },
        feed,
    );
    split(
        pane_grid::Axis::Horizontal,
        0.5,
        split(pane_grid::Axis::Vertical, 0.5, four_hour, one_hour),
        split(
            pane_grid::Axis::Vertical,
            0.5,
            fifteen_minute,
            thirty_minute_tpo,
        ),
    )
}

/// Large heatmap with walls, icebergs and the normalised OFI, and a ladder
/// with pull/stack and near/far summary above a tape at 100 ms grouping.
fn liquidity_configuration(feed: FeedSource) -> Configuration<pane::State> {
    let mut heatmap_indicators = HeatmapIndicatorConfig::default();
    heatmap_indicators.multi_level_ofi = true;
    let heatmap = heatmap_pane(
        HeatmapConfig {
            show_walls: true,
            show_icebergs: true,
            ..HeatmapConfig::default()
        },
        heatmap_indicators,
        feed,
    );
    let ladder = ladder_pane(
        ladder::Config {
            show_pull_stack: true,
            show_liquidity_summary: true,
            show_icebergs: true,
            ..ladder::Config::default()
        },
        feed,
    );
    let tape = tape_pane(
        timesales::Config {
            show_speed: true,
            group_window: GroupWindow::Ms100,
            ..timesales::Config::default()
        },
        feed,
    );
    split(
        pane_grid::Axis::Vertical,
        0.68,
        heatmap,
        split(pane_grid::Axis::Horizontal, 0.6, ladder, tape),
    )
}

/// 5m bid x ask footprint with imbalance, stacked imbalance zones, POC,
/// bar statistics, delta candles
/// and CVD panels. Ladder and tape sit in a narrow column on the right.
fn footprint_configuration(feed: FeedSource) -> Configuration<pane::State> {
    let KlineSpec {
        options,
        indicators,
        mut studies,
        splits,
    } = footprint_spec();
    studies.push(auto_big_trades());
    let chart = kline_pane(
        Timeframe::M5,
        KlineSpec {
            options,
            indicators,
            studies,
            splits,
        },
        feed,
    );
    footprint_column(chart, feed)
}

/// Big trades with an automatic limit (about 6 bubbles per hour), so only
/// the few trades that matter cover the chart.
pub(super) fn auto_big_trades() -> KlineStudy {
    match find_study(|study| study.big_trades().is_some()) {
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
            mode: ThresholdMode::Auto(AutoLevel::Strong),
            show_size_text: false,
        },
        other => other,
    }
}

/// 5m footprint with the New York session volume profile (nodes and developing
/// lines). The chart is the footprint layout, with ladder and tape on the right.
fn auction_configuration(feed: FeedSource) -> Configuration<pane::State> {
    let footprint = footprint_spec();
    let chart = kline_pane(
        Timeframe::M5,
        KlineSpec {
            options: footprint_options(),
            indicators: footprint.indicators,
            splits: footprint.splits,
            studies: vec![
                session_profile_new_york(),
                liquidity_study(),
                auto_big_trades(),
            ],
        },
        feed,
    );
    footprint_column(chart, feed)
}

/// The liquidity heatmap, on, with walls and iceberg candidates from its defaults.
pub(super) fn liquidity_study() -> KlineStudy {
    find_study(|study| study.liquidity().is_some()).with_visibility(true)
}

/// Chart on the left (78% of the width); ladder over tape on the right.
fn footprint_column(
    chart: Configuration<pane::State>,
    feed: FeedSource,
) -> Configuration<pane::State> {
    split(
        pane_grid::Axis::Vertical,
        0.78,
        chart,
        split(
            pane_grid::Axis::Horizontal,
            0.6,
            ladder_pane(ladder::Config::default(), feed),
            tape_pane(timesales::Config::default(), feed),
        ),
    )
}

/// Cumulative panel boundaries of the footprint chart: price 64%, bar
/// statistics 12%, delta candles 13%, cumulative volume delta 11%.
pub(super) const FOOTPRINT_SPLITS: [f32; 3] = [0.64, 0.76, 0.89];

fn footprint_spec() -> KlineSpec {
    KlineSpec {
        options: footprint_options(),
        indicators: vec![
            indicator("core.bar-statistics"),
            indicator("core.delta-candles"),
            indicator("core.cumulative-volume-delta"),
        ],
        splits: Some(FOOTPRINT_SPLITS.to_vec()),
        studies: vec![find_study(|study| {
            matches!(
                study,
                KlineStudy::VolumeProfile {
                    source: StudyDataSource::Trades,
                    schedule: VolumeProfileSchedule::VisibleRange,
                    ..
                }
            )
        })],
    }
}

/// Footprint chart, heatmap, ladder and tape. The replay drawer opens with
/// the workspace; the panes sit above it.
fn replay_configuration(feed: FeedSource) -> Configuration<pane::State> {
    let chart = kline_pane(Timeframe::M5, footprint_spec(), feed);
    let heatmap = heatmap_pane(
        HeatmapConfig::default(),
        HeatmapIndicatorConfig::default(),
        feed,
    );
    let ladder = ladder_pane(ladder::Config::default(), feed);
    let tape = tape_pane(timesales::Config::default(), feed);
    split(
        pane_grid::Axis::Horizontal,
        0.62,
        split(pane_grid::Axis::Vertical, 0.62, chart, heatmap),
        split(pane_grid::Axis::Vertical, 0.5, ladder, tape),
    )
}

/// 5m chart with volume beside a ladder and tape column. The paper orders
/// drawer (order ticket, positions and journal) opens with the workspace.
fn paper_configuration(feed: FeedSource) -> Configuration<pane::State> {
    let chart = kline_pane(
        Timeframe::M5,
        KlineSpec {
            options: candle_options(),
            indicators: vec![indicator("core.volume")],
            splits: None,
            studies: Vec::new(),
        },
        feed,
    );
    split(
        pane_grid::Axis::Vertical,
        0.7,
        chart,
        split(
            pane_grid::Axis::Horizontal,
            0.6,
            ladder_pane(ladder::Config::default(), feed),
            tape_pane(timesales::Config::default(), feed),
        ),
    )
}

/// The indicator catalog is installed at startup. Tests install the bundled
/// sources once, without touching the user's indicator folder.
#[cfg(test)]
pub(crate) fn install_bundled_catalog_for_tests() {
    use data::{IndicatorCatalogPaths, initialize_indicator_catalog_with_paths};
    use std::sync::Once;

    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let paths = IndicatorCatalogPaths {
            bundled_directory: None,
            installed_directory: std::env::temp_dir().join(format!(
                "flowsurface-workspace-presets-{}",
                std::process::id()
            )),
            additional_files: Vec::new(),
        };
        initialize_indicator_catalog_with_paths(&paths).expect("bundled catalog");
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::dashboard::demo::FeedSource;
    use iced::window;

    use data::chart::kline::{KlineStudy, LayerSource};
    use data::layout::pane::{ContentKind, LinkGroup};
    use exchange::adapter::StreamKind;

    fn kinds(dash: &Dashboard) -> Vec<ContentKind> {
        let mut kinds: Vec<ContentKind> = dash
            .panes
            .iter()
            .map(|(_, state)| state.content.kind())
            .collect();
        kinds.sort_by_key(|kind| kind.to_string());
        kinds
    }

    fn kline_timeframes(dash: &Dashboard) -> Vec<Timeframe> {
        let mut frames: Vec<Timeframe> = dash
            .panes
            .iter()
            .filter(|(_, state)| state.content.kind() == ContentKind::CandlestickChart)
            .filter_map(|(_, state)| match state.settings.selected_basis {
                Some(Basis::Time(timeframe)) => Some(timeframe),
                _ => None,
            })
            .collect();
        frames.sort();
        frames
    }

    fn pane_settings_of(
        dash: &Dashboard,
        kind: ContentKind,
    ) -> Vec<data::layout::pane::VisualConfig> {
        dash.panes
            .iter()
            .filter(|(_, state)| state.content.kind() == kind)
            .filter_map(|(_, state)| state.settings.visual_config.clone())
            .collect()
    }

    fn kline_config_of(dash: &Dashboard, timeframe: Timeframe) -> KlineConfig {
        let state = dash
            .panes
            .iter()
            .map(|(_, state)| state)
            .find(|state| {
                state.content.kind() == ContentKind::CandlestickChart
                    && state.settings.selected_basis == Some(Basis::Time(timeframe))
            })
            .expect("kline pane for timeframe");
        match &state.content {
            pane::Content::Kline {
                layout: Some(config),
                ..
            } => (**config).clone(),
            other => panic!("expected kline layout, got {:?}", other.kind()),
        }
    }

    #[test]
    fn every_template_builds_its_panes_in_one_link_group() {
        install_bundled_catalog_for_tests();
        let expected = [
            (WorkspaceTemplate::Context, 4),
            (WorkspaceTemplate::Liquidity, 3),
            (WorkspaceTemplate::Footprint, 3),
            (WorkspaceTemplate::Replay, 4),
            (WorkspaceTemplate::Paper, 3),
        ];
        for (template, count) in expected {
            let dash = template.dashboard(false);
            assert_eq!(dash.panes.len(), count, "{}", template.name());
            assert!(
                dash.panes
                    .iter()
                    .all(|(_, state)| state.link_group == Some(LinkGroup::A)),
                "{} panes must share link group A",
                template.name()
            );
            assert!(
                dash.panes
                    .iter()
                    .all(|(_, state)| state.feed_source() == FeedSource::None),
                "{} live panes stay unconnected until an instrument is chosen",
                template.name()
            );
            assert!(!dash.is_demo_active());
            // Footprint is the Orderflow shape; the others are not.
            assert_eq!(
                dash.is_orderflow_preset(),
                template == WorkspaceTemplate::Footprint,
                "{}",
                template.name()
            );
        }
    }

    #[test]
    fn context_has_linked_timeframes_and_its_studies() {
        install_bundled_catalog_for_tests();
        let dash = WorkspaceTemplate::Context.dashboard(false);
        assert_eq!(
            kline_timeframes(&dash),
            vec![Timeframe::M15, Timeframe::M30, Timeframe::H1, Timeframe::H4]
        );

        let hourly = kline_config_of(&dash, Timeframe::H1);
        let profile = hourly
            .settings
            .study_configs
            .iter()
            .find_map(|study| match study {
                KlineStudy::VolumeProfile {
                    schedule: VolumeProfileSchedule::Recurring { .. },
                    colors,
                    ..
                } => Some(*colors),
                _ => None,
            })
            .expect("1h session volume profile");
        assert!(
            profile.nodes.enabled,
            "1h profile shows HVN and LVN markers"
        );

        let fifteen = kline_config_of(&dash, Timeframe::M15);
        let vwap = fifteen
            .settings
            .indicator_instances
            .iter()
            .find(|instance| instance.kind.id() == "core.anchored-vwap")
            .expect("15m anchored VWAP");
        assert_eq!(vwap.config.value()["show_bands"], serde_json::json!(true));
        assert!(
            fifteen
                .settings
                .indicator_instances
                .iter()
                .any(|instance| instance.kind.id() == "core.market-structure")
        );

        let four_hour = kline_config_of(&dash, Timeframe::H4);
        assert!(
            four_hour
                .settings
                .indicator_instances
                .iter()
                .any(|instance| instance.kind.id() == "core.order-blocks")
        );

        let tpo = kline_config_of(&dash, Timeframe::M30);
        assert!(
            tpo.settings
                .study_configs
                .iter()
                .any(|study| study.is_tpo_profile()),
            "30m chart carries the TPO profile"
        );
    }

    #[test]
    fn indicator_panels_match_their_instances() {
        install_bundled_catalog_for_tests();
        for template in [
            WorkspaceTemplate::Context,
            WorkspaceTemplate::Footprint,
            WorkspaceTemplate::Paper,
        ] {
            let dash = template.dashboard(false);
            for (_, state) in dash.panes.iter() {
                let pane::Content::Kline {
                    layout: Some(config),
                    ..
                } = &state.content
                else {
                    continue;
                };
                let panels = &config.settings.panels;
                assert_eq!(config.settings.splits.len() + 1, panels.len());
                for instance in &config.settings.indicator_instances {
                    let placed = panels.iter().any(|panel| {
                        panel.layers.iter().any(|layer| {
                            matches!(
                                &layer.source,
                                LayerSource::IndicatorOutput(output)
                                    if output.instance_id == instance.id
                            )
                        })
                    });
                    assert!(
                        placed,
                        "{} instance must draw on a panel",
                        instance.kind.id()
                    );
                }
            }
        }
    }

    #[test]
    fn liquidity_turns_on_walls_icebergs_ofi_pull_stack_and_tape_speed() {
        install_bundled_catalog_for_tests();
        let dash = WorkspaceTemplate::Liquidity.dashboard(false);
        let heatmap = pane_settings_of(&dash, ContentKind::ShaderHeatmap);
        let VisualConfig::Heatmap(heatmap) = heatmap[0] else {
            panic!("heatmap visual config");
        };
        assert!(heatmap.show_walls && heatmap.show_icebergs);
        let indicators = dash
            .panes
            .iter()
            .find_map(|(_, state)| state.content.heatmap_indicator_config().cloned())
            .expect("heatmap indicators");
        assert!(indicators.multi_level_ofi, "normalised OFI indicator is on");

        let ladder = pane_settings_of(&dash, ContentKind::Ladder);
        let VisualConfig::Ladder(ladder) = ladder[0] else {
            panic!("ladder visual config");
        };
        assert!(ladder.show_pull_stack && ladder.show_liquidity_summary);

        let tape = pane_settings_of(&dash, ContentKind::TimeAndSales);
        let VisualConfig::TimeAndSales(tape) = tape[0] else {
            panic!("tape visual config");
        };
        assert!(tape.show_speed);
        assert_eq!(tape.group_window, GroupWindow::Ms100);
    }

    #[test]
    fn auction_carries_a_visible_liquidity_study_between_profile_and_big_trades() {
        install_bundled_catalog_for_tests();
        let dash = WorkspaceTemplate::Auction.dashboard(false);
        let config = kline_config_of(&dash, Timeframe::M5);
        let studies = &config.settings.study_configs;
        let liquidity_at = studies
            .iter()
            .position(|study| study.liquidity().is_some())
            .expect("liquidity study");
        let study = studies[liquidity_at];
        assert!(study.visible());
        let settings = study.liquidity().expect("liquidity settings");
        assert!(settings.show_walls);
        assert!(settings.show_icebergs);
        assert_eq!(settings.wall_multiple, 5);

        let profile_at = studies
            .iter()
            .position(|study| matches!(study, KlineStudy::VolumeProfile { .. }))
            .expect("session profile");
        let big_at = studies
            .iter()
            .position(|study| study.big_trades().is_some())
            .expect("big trades");
        assert!(profile_at < liquidity_at && liquidity_at < big_at);
        assert!(
            WorkspaceTemplate::Auction
                .description()
                .contains("liquidity walls")
        );
    }

    #[test]
    fn auction_chart_wants_the_depth_stream_and_trades_for_its_walls() {
        install_bundled_catalog_for_tests();
        let dash = WorkspaceTemplate::Auction.dashboard(true);
        let state = dash
            .panes
            .iter()
            .map(|(_, state)| state)
            .find(|state| {
                state.content.kind() == ContentKind::CandlestickChart
                    && state.settings.selected_basis == Some(Basis::Time(Timeframe::M5))
            })
            .expect("auction chart");
        let pane::Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            panic!("auction chart is a candle chart");
        };
        assert!(chart.trade_data_enabled());
        let streams = chart.desired_streams();
        let trades = streams
            .iter()
            .filter(|stream| matches!(stream, StreamKind::Trades { .. }))
            .count();
        let depth = streams
            .iter()
            .filter(|stream| matches!(stream, StreamKind::Depth { .. }))
            .count();
        assert_eq!(trades, 1, "{streams:?}");
        assert_eq!(depth, 1, "{streams:?}");
    }

    #[test]
    fn footprint_and_auction_carry_one_auto_big_trades_study() {
        install_bundled_catalog_for_tests();
        for template in [WorkspaceTemplate::Footprint, WorkspaceTemplate::Auction] {
            let dash = template.dashboard(false);
            let config = kline_config_of(&dash, Timeframe::M5);
            let big = config
                .settings
                .study_configs
                .iter()
                .filter(|study| study.big_trades().is_some())
                .copied()
                .collect::<Vec<_>>();
            assert_eq!(big.len(), 1, "{}", template.name());
            assert!(big[0].visible());
            let bubbles = big[0].big_trades().expect("big trades");
            assert_eq!(bubbles.mode, ThresholdMode::Auto(AutoLevel::Strong));
            assert!(!bubbles.show_size_text, "the numbers stay readable");
        }
        for template in [WorkspaceTemplate::Replay, WorkspaceTemplate::Paper] {
            let dash = template.dashboard(false);
            let config = kline_config_of(&dash, Timeframe::M5);
            assert!(
                config
                    .settings
                    .study_configs
                    .iter()
                    .all(|study| study.big_trades().is_none()),
                "{}",
                template.name()
            );
        }
    }

    #[test]
    fn footprint_uses_five_minute_bid_ask_with_bar_statistics_and_delta() {
        install_bundled_catalog_for_tests();
        let dash = WorkspaceTemplate::Footprint.dashboard(false);
        assert_eq!(kline_timeframes(&dash), vec![Timeframe::M5]);
        assert!(
            dash.panes
                .iter()
                .any(|(_, state)| state.is_orderflow_footprint()),
            "5m chart opens as bid x ask footprint"
        );
        let config = kline_config_of(&dash, Timeframe::M5);
        let options = config.settings.options;
        assert!(options.footprint.imbalance.show);
        assert!(options.footprint.poc.show_poc);
        assert!(!options.footprint.signals.show, "signals start off");
        assert_eq!(
            options.legend_visibility,
            LegendVisibility::KeepLegendAndValuesVisible
        );
        for id in [
            "core.bar-statistics",
            "core.delta-candles",
            "core.cumulative-volume-delta",
        ] {
            assert!(
                config
                    .settings
                    .indicator_instances
                    .iter()
                    .any(|instance| instance.kind.id() == id),
                "footprint carries {id}"
            );
        }
        assert!(
            !config
                .settings
                .indicator_instances
                .iter()
                .any(|instance| instance.kind.id() == "core.volume-delta"),
            "footprint no longer carries the plain volume delta histogram"
        );
        // Price keeps 64% of the height; the table, delta candles and CVD share the rest.
        assert_eq!(config.settings.panels.len(), 4);
        assert_eq!(config.settings.splits, FOOTPRINT_SPLITS.to_vec());
    }

    #[test]
    fn replay_and_paper_open_their_drawers() {
        install_bundled_catalog_for_tests();
        let replay = WorkspaceTemplate::Replay.dashboard(false);
        assert_eq!(
            replay.drawer_open_kind(),
            Some(super::super::DrawerKind::Replay)
        );
        assert_eq!(kline_timeframes(&replay), vec![Timeframe::M5]);

        let paper = WorkspaceTemplate::Paper.dashboard(false);
        assert_eq!(
            paper.drawer_open_kind(),
            Some(super::super::DrawerKind::PaperOrders)
        );
        assert_eq!(kline_timeframes(&paper), vec![Timeframe::M5]);
    }

    fn without_streams(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                map.remove("stream_type");
                map.values_mut().for_each(without_streams);
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(without_streams),
            _ => {}
        }
    }

    #[test]
    fn presets_survive_a_save_and_load_round_trip() {
        install_bundled_catalog_for_tests();
        for template in WorkspaceTemplate::ALL {
            for demo in [false, true] {
                let dash = template.dashboard(demo);
                let saved = data::Dashboard::from(&dash);
                let json = serde_json::to_string(&saved).expect("serialize workspace");
                let loaded: data::Dashboard =
                    serde_json::from_str(&json).expect("deserialize workspace");
                let restored = Dashboard::from_config(
                    crate::layout::configuration(loaded.pane),
                    Vec::new(),
                    ChartSettings::default(),
                );

                assert_eq!(
                    restored.panes.len(),
                    dash.panes.len(),
                    "{}",
                    template.name()
                );
                assert_eq!(kinds(&restored), kinds(&dash), "{}", template.name());
                assert_eq!(
                    kline_timeframes(&restored),
                    kline_timeframes(&dash),
                    "{}",
                    template.name()
                );
                // Stream lists are runtime subscriptions: a warmed-up demo
                // adds profile sources, so only the saved settings are compared.
                let mut resaved = serde_json::to_value(data::Dashboard::from(&restored))
                    .expect("serialize restored");
                let mut original = serde_json::to_value(&saved).expect("serialize saved");
                without_streams(&mut resaved);
                without_streams(&mut original);
                assert_eq!(
                    resaved,
                    original,
                    "{} must keep its settings through a round trip",
                    template.name()
                );
            }
        }
    }

    #[test]
    fn auction_five_minute_demo_chart_gets_trades_in_its_recent_bars() {
        install_bundled_catalog_for_tests();
        let mut dash = WorkspaceTemplate::Auction.dashboard(true);
        dash.step_demo(window::Id::unique(), std::time::Instant::now());
        let state = dash
            .panes
            .iter()
            .map(|(_, state)| state)
            .find(|state| {
                state.content.kind() == ContentKind::CandlestickChart
                    && state.settings.selected_basis == Some(Basis::Time(Timeframe::M5))
            })
            .expect("auction chart");
        let pane::Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            panic!("auction chart must be initialized");
        };
        let points: Vec<_> = chart
            .series()
            .first()
            .expect("base series")
            .points()
            .collect();
        // The 5m chart has a 1m helper stream; its seed must still span hours of 5m bars.
        let with_trades = points
            .iter()
            .rev()
            .take(12)
            .filter(|point| point.bar_delta_summary().event_count > 0)
            .count();
        assert!(
            with_trades >= 10,
            "only {with_trades} of the last 12 five-minute bars have footprint trades"
        );
    }

    #[test]
    fn demo_variants_feed_every_pane() {
        install_bundled_catalog_for_tests();
        for template in WorkspaceTemplate::ALL {
            let mut dash = template.dashboard(true);
            assert!(dash.is_demo_active(), "{}", template.name());
            // The next tick paints what the opening step loaded.
            dash.step_demo(window::Id::unique(), std::time::Instant::now());
            for (_, state) in dash.panes.iter() {
                assert_eq!(state.feed_source(), FeedSource::Demo);
                let snapshot = state.ui_snapshot();
                match snapshot.content_kind {
                    ContentKind::CandlestickChart => {
                        let chart = snapshot.chart.as_ref().expect("demo chart snapshot");
                        assert!(chart.bar_count > 0, "{} chart bars", template.name());
                        assert!(
                            chart.latest_time.is_some(),
                            "{} live bar on every timeframe",
                            template.name()
                        );
                    }
                    ContentKind::ShaderHeatmap => {
                        let heatmap = snapshot.heatmap.as_ref().expect("demo heatmap snapshot");
                        assert!(heatmap.depth_level_count > 0, "{} depth", template.name());
                    }
                    ContentKind::Ladder => {
                        let ladder = snapshot.ladder.as_ref().expect("demo ladder snapshot");
                        assert!(!ladder.bids.is_empty() && !ladder.asks.is_empty());
                    }
                    ContentKind::TimeAndSales => {
                        let tape = snapshot.tape.as_ref().expect("demo tape snapshot");
                        assert!(!tape.rows.is_empty(), "{} tape rows", template.name());
                    }
                    other => panic!("unexpected demo pane {other:?}"),
                }
            }
            assert!(
                dash.streams.combined_used().next().is_none(),
                "{} demo opens no live stream",
                template.name()
            );
        }
    }

    #[test]
    fn auction_has_one_new_york_session_profile_on_its_five_minute_chart() {
        install_bundled_catalog_for_tests();
        let live = WorkspaceTemplate::Auction.dashboard(false);
        assert_eq!(kline_timeframes(&live), vec![Timeframe::M5]);

        let config = kline_config_of(&live, Timeframe::M5);
        let profiles = config
            .settings
            .study_configs
            .iter()
            .filter(|study| matches!(study, KlineStudy::VolumeProfile { .. }))
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(profiles.len(), 1, "profile sources are exclusive per pane");
        let KlineStudy::VolumeProfile {
            source,
            schedule,
            colors,
            ..
        } = profiles[0]
        else {
            unreachable!("filtered to volume profiles");
        };
        assert_eq!(source, StudyDataSource::Kline);
        assert_eq!(
            schedule,
            VolumeProfileSchedule::Session(data::session::SessionKind::NewYorkCash)
        );
        assert!(
            colors.nodes.enabled,
            "session profile shows HVN and LVN markers"
        );
        assert!(
            colors.show_developing,
            "session profile draws developing lines"
        );
        assert_eq!(
            colors.display,
            ProfileDisplay::ValueArea,
            "session profile draws its value area"
        );

        // The study must still be active once the chart is built.
        let demo = WorkspaceTemplate::Auction.dashboard(true);
        let chart = demo
            .panes
            .iter()
            .find_map(|(_, state)| match &state.content {
                pane::Content::Kline {
                    chart: Some(chart), ..
                } if chart.basis() == Basis::Time(Timeframe::M5) => Some(chart),
                _ => None,
            })
            .expect("5m chart is built");
        let active = chart
            .studies()
            .filter(|study| study.volume_profile_schedule().is_some())
            .collect::<Vec<_>>();
        assert_eq!(
            active.len(),
            1,
            "the session profile stays active on the chart"
        );
        assert!(matches!(
            active[0].volume_profile_schedule(),
            Some(VolumeProfileSchedule::Session(_))
        ));
    }

    #[test]
    fn demo_context_fills_session_and_tpo_profiles() {
        install_bundled_catalog_for_tests();
        let mut dash = WorkspaceTemplate::Context.dashboard(true);
        for _ in 0..3 {
            dash.step_demo(window::Id::unique(), std::time::Instant::now());
        }
        let mut session = None;
        let mut tpo = None;
        for (_, state) in dash.panes.iter() {
            let pane::Content::Kline {
                chart: Some(chart), ..
            } = &state.content
            else {
                continue;
            };
            assert!(
                !chart.has_pending_fetch(),
                "{:?} chart must not keep re-requesting its profile source",
                chart.basis()
            );
            let (tpo_profiles, session_profiles) = chart.study_profile_counts();
            match chart.basis() {
                Basis::Time(Timeframe::H1) => session = Some(session_profiles),
                Basis::Time(Timeframe::M30) => tpo = Some(tpo_profiles),
                _ => {}
            }
        }
        assert!(
            session.is_some_and(|count| count > 0),
            "1h session profile must draw in the demo, got {session:?}"
        );
        assert!(
            tpo.is_some_and(|count| count > 0),
            "30m TPO profile must draw in the demo, got {tpo:?}"
        );
    }

    #[test]
    fn each_template_has_a_unique_demo_name_and_description_is_one_line() {
        let names: std::collections::BTreeSet<_> =
            WorkspaceTemplate::ALL.iter().map(|t| t.name()).collect();
        assert_eq!(names.len(), WorkspaceTemplate::ALL.len());
        for template in WorkspaceTemplate::ALL {
            assert!(!template.description().contains('\n'));
            assert_ne!(template.demo_layout_name(), template.layout_name());
        }
    }

    #[test]
    fn even_splits_match_the_panel_count() {
        assert!(even_splits(1).is_empty());
        assert_eq!(even_splits(3), vec![0.70, 0.85]);
        assert_eq!(even_splits(4).len(), 3);
    }
}
