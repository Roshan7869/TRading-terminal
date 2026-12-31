//! Workspace presets used at first boot and when opening a new workspace.
//!
//! [`WorkspacePreset::Orderflow`] is the current first-boot preset while
//! enabled: a Bid x Ask footprint pane with a linked right column holding
//! the depth ladder and the tape. [`WorkspacePreset::Blank`] retains the
//! previous multi-starter layout and is the rollback target: setting
//! [`ORDERFLOW_PRESET_ENABLED`] to `false` makes first boot fall back to
//! Blank. [`WorkspacePreset::Demo`] provides the same workspace shape as an
//! offline deterministic DEMO, populated through the production update
//! path and bound to the demo ticker.

use super::{Dashboard, demo::FeedSource, pane};
use data::{
    chart::kline::{
        AxisBinding, BarMode, ChartOptions, ChartSettings, Config as KlineConfig, FootprintConfig,
        FootprintImbalanceConfig, FootprintPocConfig, HistogramMode, IndicatorId,
        IndicatorInstance, IndicatorInstanceId, IndicatorOutputRef, KlineStudy, KlineStudyId,
        LayerConfig, LayerDataKind, LayerSource, LegendVisibility, MarkKind, OrderFlowSignalConfig,
        PanelConfig, PanelScaleMode, SettingsSnapshot, StudyDataSource, ValuePrecision,
        composition::{ChartComposition, PanelId},
        panel_config_from_spec,
    },
    layout::pane::{LinkGroup, Settings},
};
use iced::widget::pane_grid::{self, Configuration};

/// Rollback switch for the Orderflow first-boot preset.
pub const ORDERFLOW_PRESET_ENABLED: bool = true;

pub const fn orderflow_preset_enabled() -> bool {
    ORDERFLOW_PRESET_ENABLED
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspacePreset {
    Blank,
    Orderflow,
    Demo,
}

impl WorkspacePreset {
    pub fn first_boot() -> Self {
        Self::first_boot_with_enabled(orderflow_preset_enabled())
    }

    pub const fn first_boot_with_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Orderflow
        } else {
            Self::Blank
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Blank => "Blank",
            Self::Orderflow => "Orderflow",
            Self::Demo => "Demo (Offline)",
        }
    }

    /// Name given to the layout created from this preset.
    pub fn layout_name(self) -> &'static str {
        match self {
            Self::Blank => "Layout 1",
            Self::Orderflow => "Orderflow",
            Self::Demo => "Demo (Offline)",
        }
    }

    pub fn dashboard(self) -> Dashboard {
        match self {
            Self::Demo => Dashboard::demo(),
            Self::Blank | Self::Orderflow => {
                Dashboard::from_config(self.configuration(), Vec::new(), ChartSettings::default())
            }
        }
    }

    pub fn configuration(self) -> Configuration<pane::State> {
        match self {
            Self::Blank => Configuration::Split {
                axis: pane_grid::Axis::Vertical,
                ratio: 0.8,
                a: Box::new(Configuration::Split {
                    axis: pane_grid::Axis::Horizontal,
                    ratio: 0.4,
                    a: Box::new(Configuration::Split {
                        axis: pane_grid::Axis::Vertical,
                        ratio: 0.5,
                        a: Box::new(Configuration::Pane(pane::State::default())),
                        b: Box::new(Configuration::Pane(pane::State::default())),
                    }),
                    b: Box::new(Configuration::Split {
                        axis: pane_grid::Axis::Vertical,
                        ratio: 0.5,
                        a: Box::new(Configuration::Pane(pane::State::default())),
                        b: Box::new(Configuration::Pane(pane::State::default())),
                    }),
                }),
                b: Box::new(Configuration::Pane(pane::State::default())),
            },
            Self::Orderflow => orderflow_workspace_configuration(FeedSource::None),
            Self::Demo => orderflow_workspace_configuration(FeedSource::Demo),
        }
    }
}

/// Footprint pane on the left and a linked right column (depth ladder
/// above the tape) shared by the Orderflow and DEMO presets. Every pane
/// sits in link group A, so one instrument switch moves the whole
/// workspace with a single subscription generation. Any right-column pane
/// can be switched to the heatmap through the existing pane content
/// picker without leaving the link group.
///
/// The DEMO preset (`FeedSource::Demo`) additionally carries a Scanner
/// pane at the bottom of the right column, so the offline DEMO shows the
/// scanner seeded from the demo klines through its normal ingest path.
/// The Orderflow/live preset is unchanged: exactly the footprint, ladder
/// and tape panes, which `Dashboard::is_orderflow_preset` requires.
fn orderflow_workspace_configuration(feed_source: FeedSource) -> Configuration<pane::State> {
    let right_column = if feed_source == FeedSource::Demo {
        Configuration::Split {
            axis: pane_grid::Axis::Horizontal,
            ratio: 0.4,
            a: Box::new(Configuration::Pane(pane::State::from_config(
                pane::Content::Ladder(None),
                Vec::new(),
                Settings::default(),
                Some(LinkGroup::A),
                feed_source,
            ))),
            b: Box::new(Configuration::Split {
                axis: pane_grid::Axis::Horizontal,
                ratio: 0.55,
                a: Box::new(Configuration::Pane(pane::State::from_config(
                    pane::Content::TimeAndSales(None),
                    Vec::new(),
                    Settings::default(),
                    Some(LinkGroup::A),
                    feed_source,
                ))),
                b: Box::new(Configuration::Pane(pane::State::from_config(
                    pane::Content::Scanner(None),
                    Vec::new(),
                    Settings::default(),
                    Some(LinkGroup::A),
                    feed_source,
                ))),
            }),
        }
    } else {
        Configuration::Split {
            axis: pane_grid::Axis::Horizontal,
            ratio: 0.55,
            a: Box::new(Configuration::Pane(pane::State::from_config(
                pane::Content::Ladder(None),
                Vec::new(),
                Settings::default(),
                Some(LinkGroup::A),
                feed_source,
            ))),
            b: Box::new(Configuration::Pane(pane::State::from_config(
                pane::Content::TimeAndSales(None),
                Vec::new(),
                Settings::default(),
                Some(LinkGroup::A),
                feed_source,
            ))),
        }
    };
    Configuration::Split {
        axis: pane_grid::Axis::Vertical,
        ratio: 0.76,
        a: Box::new(Configuration::Pane(pane::State::from_config(
            pane::Content::Kline {
                chart: None,
                layout: Some(orderflow_kline_config()),
            },
            Vec::new(),
            Settings::default(),
            Some(LinkGroup::A),
            feed_source,
        ))),
        b: Box::new(right_column),
    }
}

fn indicator_layer(
    id: u32,
    name: &str,
    instance_id: IndicatorInstanceId,
    channel_id: &str,
    data_kind: LayerDataKind,
    mark: MarkKind,
    axis: AxisBinding,
) -> LayerConfig {
    LayerConfig {
        id,
        name: name.to_owned(),
        source: LayerSource::IndicatorOutput(IndicatorOutputRef::new(
            instance_id,
            channel_id.to_owned(),
        )),
        data_kind,
        mark: Some(mark),
        axis,
        ..LayerConfig::default()
    }
}

/// Persisted chart config for the Orderflow pane: Bid x Ask footprint with
/// POC and naked POC lines, diagonal imbalance markers, always-visible bar
/// statistics, the visible-range trade volume profile on the price axis,
/// a volume sub-panel, and cumulative volume delta in its own panel below
/// the footprint. Trade data is on.
pub fn orderflow_kline_config() -> Box<KlineConfig> {
    let volume_kind = IndicatorId::parse("core.volume").expect("static ID is valid");
    let cvd_kind = IndicatorId::parse("core.cumulative-volume-delta").expect("static ID is valid");
    let volume_id = IndicatorInstanceId::default_for(&volume_kind);
    let cvd_id = IndicatorInstanceId::default_for(&cvd_kind);

    // Prefer the composition built from the registered indicator recipes;
    // fall back to hand-built panels with the same instance/channel
    // bindings when the catalog is not installed (e.g. in unit tests).
    let mut composition = ChartComposition::prototype_kline();
    let volume_added = composition.add_indicator(volume_id, volume_kind.clone());
    let cvd_added = composition.add_indicator(cvd_id, cvd_kind.clone());
    let mut panels: Vec<PanelConfig> = composition
        .panels
        .iter()
        .map(panel_config_from_spec)
        .collect();
    let mut splits = composition.splits.clone();

    if !volume_added {
        let volume_panel = PanelConfig {
            id: PanelId::Aux(uuid::Uuid::from_u64_pair(
                0x9e37_79b9_7f4a_7c15,
                0x0000_0000_0000_0001,
            )),
            presentation: data::chart::kline::PanelPresentation::Plot,
            title: Some("Volume".to_owned()),
            value_precision: Some(ValuePrecision::BaseTickerMinQty),
            base_layer: Some(2),
            preferred_scale: PanelScaleMode::FitVisibleIncludeZero,
            layers: vec![indicator_layer(
                2,
                "Volume",
                volume_id,
                "value",
                LayerDataKind::Histogram,
                MarkKind::Bar(BarMode::Histogram(HistogramMode::Plain)),
                AxisBinding::Primary,
            )],
            ..PanelConfig::default()
        };
        panels.insert(1.min(panels.len()), volume_panel);
    }
    if !cvd_added {
        panels.push(PanelConfig {
            id: PanelId::Aux(uuid::Uuid::from_u64_pair(
                0x9e37_79b9_7f4a_7c15,
                0x0000_0000_0000_0002,
            )),
            presentation: data::chart::kline::PanelPresentation::Plot,
            title: Some("Cumulative Volume Delta".to_owned()),
            value_precision: Some(ValuePrecision::BaseTickerMinQty),
            base_layer: Some(3),
            preferred_scale: PanelScaleMode::Absolute,
            layers: vec![
                indicator_layer(
                    3,
                    "Cumulative Volume Delta",
                    cvd_id,
                    "value",
                    LayerDataKind::Scalar,
                    MarkKind::Line,
                    AxisBinding::Primary,
                ),
                indicator_layer(
                    4,
                    "CVD change",
                    cvd_id,
                    "change",
                    LayerDataKind::Scalar,
                    MarkKind::Bar(BarMode::Regular),
                    AxisBinding::Secondary,
                ),
            ],
            ..PanelConfig::default()
        });
    }
    if splits.len() + 1 != panels.len() {
        splits = match panels.len() {
            3 => vec![0.70, 0.85],
            count => (1..count)
                .map(|index| index as f32 / count.max(1) as f32)
                .collect(),
        };
    }

    let profile_study = KlineStudy::ALL
        .iter()
        .copied()
        .find(|study| {
            study.id() == KlineStudyId::VolumeProfileVisibleRange(StudyDataSource::Trades)
        })
        .expect("visible-range trade volume profile default exists");
    // Liquidity (heatmap, walls, icebergs) and big trades are on from the
    // start, so the first chart shows the whole order flow.
    let studies = vec![
        profile_study,
        super::workspace_presets::liquidity_study(),
        super::workspace_presets::auto_big_trades(),
    ];

    Box::new(KlineConfig {
        settings: SettingsSnapshot {
            options: ChartOptions {
                trade_data_requested: true,
                legend_visibility: LegendVisibility::KeepLegendAndValuesVisible,
                candlestick: Default::default(),
                footprint: FootprintConfig::default()
                    .with_poc(
                        FootprintPocConfig::default()
                            .with_show_poc(true)
                            .with_show_npoc(true),
                    )
                    .with_imbalance(FootprintImbalanceConfig::default().with_show(true))
                    .with_signals(OrderFlowSignalConfig {
                        show: true,
                        ..Default::default()
                    }),
            },
            panels,
            splits,
            active_studies: studies.iter().map(|study| study.id()).collect(),
            study_configs: studies,
            indicator_instances: vec![
                IndicatorInstance::new(volume_id, volume_kind),
                IndicatorInstance::new(cvd_id, cvd_kind),
            ],
            ..Default::default()
        },
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::chart::kline::{LayerSource, LegendVisibility, composition::PanelId};

    #[test]
    fn preset_enables_poc_profile_and_diagonal_markers() {
        let config = orderflow_kline_config();
        let footprint = config.settings.options.footprint;
        assert!(footprint.poc.show_poc, "POC line must be enabled");
        assert!(footprint.poc.show_npoc, "naked POC lines must be enabled");
        assert!(
            footprint.imbalance.show,
            "diagonal imbalance markers must be enabled"
        );

        let visible_profile = data::chart::kline::KlineStudyId::VolumeProfileVisibleRange(
            data::chart::kline::StudyDataSource::Trades,
        );
        assert!(
            config.settings.active_studies.contains(&visible_profile),
            "visible-range trade volume profile must be active for the price axis"
        );
        assert!(config.settings.study_configs.iter().any(|study| {
            study.visible()
                && study.volume_profile_schedule()
                    == Some(
                        data::chart::kline::studies::volume_profile::VolumeProfileSchedule::VisibleRange,
                    )
        }));

        // The preset opens as a workspace: footprint plus a linked right
        // column of depth ladder and tape (switchable to the heatmap via
        // the existing pane content picker, which keeps the link group).
        let dash = Dashboard::orderflow();
        let kinds: Vec<_> = dash
            .panes
            .iter()
            .map(|(_, state)| state.content.kind())
            .collect();
        assert!(kinds.contains(&data::layout::pane::ContentKind::CandlestickChart));
        assert!(kinds.contains(&data::layout::pane::ContentKind::Ladder));
        assert!(kinds.contains(&data::layout::pane::ContentKind::TimeAndSales));
        assert!(
            dash.panes
                .iter()
                .all(|(_, state)| state.link_group == Some(LinkGroup::A)),
            "right column panes must share link group A with the footprint"
        );
    }

    #[test]
    fn demo_preset_adds_scanner_pane_orderflow_preset_unchanged() {
        // Non-demo (Orderflow/live) preset stays exactly three panes with
        // no Scanner, so `is_orderflow_preset` still holds for it.
        let orderflow = Dashboard::orderflow();
        assert_eq!(orderflow.panes.len(), 3);
        assert!(orderflow.is_orderflow_preset());
        assert!(orderflow.panes.iter().all(|(_, state)| {
            state.content.kind() != data::layout::pane::ContentKind::Scanner
        }));

        // The Demo preset gains a Scanner pane (bottom of the right
        // column), bound to the DEMO source like every other demo pane.
        let demo = Dashboard::demo_with_anchor(1_700_000_000_000);
        assert_eq!(demo.panes.len(), 4);
        assert!(!demo.is_orderflow_preset());
        assert!(demo.panes.iter().any(|(_, state)| {
            state.content.kind() == data::layout::pane::ContentKind::Scanner
                && state.feed_source() == FeedSource::Demo
                && state.link_group == Some(LinkGroup::A)
        }));
    }

    #[test]
    fn preset_places_cvd_below_footprint_and_bar_stats() {
        let config = orderflow_kline_config();
        assert_eq!(
            config.settings.options.legend_visibility,
            LegendVisibility::KeepLegendAndValuesVisible,
            "bar statistics (always-visible legend values) must be enabled"
        );

        let cvd_kind = data::chart::kline::IndicatorId::parse("core.cumulative-volume-delta")
            .expect("static CVD id is valid");
        let cvd_instance = config
            .settings
            .indicator_instances
            .iter()
            .find(|instance| instance.kind == cvd_kind)
            .expect("preset must carry a CVD indicator instance");
        assert_eq!(cvd_instance.kind.id(), "core.cumulative-volume-delta");

        let main_index = config
            .settings
            .panels
            .iter()
            .position(|panel| panel.id == PanelId::Main)
            .expect("preset must have a main panel");
        let cvd_index = config
            .settings
            .panels
            .iter()
            .position(|panel| {
                panel.layers.iter().any(|layer| {
                    matches!(
                        &layer.source,
                        LayerSource::IndicatorOutput(output)
                            if output.instance_id == cvd_instance.id
                                && output.channel_id == "value"
                    )
                })
            })
            .expect("preset must place a CVD panel below the footprint");
        assert!(
            cvd_index > main_index,
            "CVD panel must sit below the footprint (main) panel"
        );
        assert_eq!(
            config.settings.splits.len() + 1,
            config.settings.panels.len(),
            "panel splits must match the panel count"
        );
    }

    #[test]
    fn drawer_surfaces_exist_and_state_availability_honestly() {
        use super::super::{Dashboard, DrawerKind};
        let mut dash = Dashboard::orderflow();
        let surfaces = dash.drawer_surfaces();
        let kinds: Vec<DrawerKind> = surfaces.iter().map(|surface| surface.kind).collect();
        assert_eq!(
            kinds,
            vec![
                DrawerKind::Alerts,
                DrawerKind::MarketScan,
                DrawerKind::Options,
                DrawerKind::Replay,
                DrawerKind::PaperOrders,
                DrawerKind::Positions,
                DrawerKind::Journal,
                DrawerKind::Research,
                DrawerKind::Assistant,
            ]
        );
        for surface in &surfaces {
            // The market intelligence drawers are wired; their live feed
            // state is drawn inside the drawer itself.
            let wired = matches!(
                surface.kind,
                DrawerKind::Alerts
                    | DrawerKind::MarketScan
                    | DrawerKind::Options
                    | DrawerKind::Assistant
            );
            assert_eq!(
                !surface
                    .availability
                    .to_ascii_lowercase()
                    .contains("unavailable"),
                wired,
                "{} must state its availability honestly, got {:?}",
                surface.title,
                surface.availability
            );
            assert!(
                !surface.detail.trim().is_empty(),
                "{} must explain what is not wired",
                surface.title
            );
            assert!(
                !surface.availability.contains("LIVE")
                    && !surface.detail.contains("orders are placed"),
                "{} must not claim a live/broker capability",
                surface.title
            );
        }

        assert_eq!(dash.drawer_open_kind(), None);
        dash.toggle_drawer(DrawerKind::Alerts);
        assert_eq!(dash.drawer_open_kind(), Some(DrawerKind::Alerts));
        dash.toggle_drawer(DrawerKind::Alerts);
        assert_eq!(dash.drawer_open_kind(), None);
    }
}
