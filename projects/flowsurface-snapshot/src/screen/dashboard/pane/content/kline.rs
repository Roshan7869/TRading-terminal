mod drawing;
mod fetch;
mod history;
mod indicator_browser;
mod layout;
pub(in crate::screen::dashboard::pane) mod liquidity;
mod presentation;
mod print_jump;
mod profile;
mod rebuild;
mod settings;
mod studies;
mod template;
mod toolbar;
mod updates;
mod viewport;

pub use template::{ChartTemplate, TemplateStatus};

use crate::connector::fetcher::FetchSpec;
use crate::layout::ChartResourcesMessage;
use crate::screen::dashboard::pane::ChartAction;
use crate::style;
use crate::theme::{ThemeAccents, ThemeState};
use crate::widget::chart::kline::studies::StudyObjectEvent;
use crate::widget::chart::kline::{
    IndicatorPresentationContext, KlineWidget, KlineWidgetEvent, MIN_FULL_CACHE_REFRESH_INTERVAL,
    PanelInteraction,
};
use crate::widget::inspector::{InspectorBody, InspectorContent, InspectorFooter};
use crate::widget::series_editor;
use crate::window::PixelRatio;
use iced::widget::canvas::{self, Canvas, Path, Stroke};

use super::scanner::ZoneHighlight;
use drawing::{DrawingMessage, DrawingState, DrawingTools, DrawingUpdate};
use fetch::FetchCoordinator;
use layout::{IndicatorRebuildReason, IndicatorState};
use settings::{InspectorEffect, InspectorState, SettingsContext};
pub(crate) use studies::StudyCommand;
use studies::{StudyChange, StudySnapshot, StudyState};
use updates::DataUpdateEffect;
use viewport::{FootprintFitInputs, FootprintStatus, ViewportState};

pub use fetch::FetchUpdate;
pub use layout::{IndicatorCommand, IndicatorInputCommand, IndicatorStyleCommand};
pub use settings::Message as SettingsMessage;
pub use updates::DataUpdate;

use data::chart::kline::studies::analysis::AnalysisCache;
use data::chart::{
    Basis,
    kline::viewport::PanelValueScale,
    kline::{
        self as persisted, CandlestickConfig, ChartOptions, ChartSettings,
        DEFAULT_HORIZONTAL_SPACING_PX, FetchBatch, FetchPlanInput, FootprintImbalanceConfig,
        FootprintPocConfig, HorizontalWorld, IndicatorId, IndicatorInputSource,
        IndicatorInstanceId, IndicatorInstanceStore, IndicatorOutputRef, KlineData, KlineStudy,
        LegendVisibility, LineStrokeStyle, SeriesColor, SettingsSnapshot,
        composition::{
            ChartComposition, DEFAULT_MIN_PANEL_RATIO, MarkKind, PanelId, PanelScaleMode,
        },
        footprint::{ClusterKind, ClusterScaling},
        indicators::manifest,
        series::{KlineSeries, KlineWindows},
        viewport::{BarUnitWindow, XAxis, YUnit, YUnitRange},
        visible_window,
    },
};
use data::snapshot::ChartSnapshot;

use data::paper::PaperChartMarker;
use data::research::trade_marks::TradeMarks;
use exchange::adapter::StreamKind;
use exchange::depth::Depth;
use exchange::unit::{Price, PriceStep, Qty};
use exchange::{InstrumentId, TickMultiplier, TickerInfo, Timeframe, UnixMs};

use std::sync::Arc;
use std::time::Instant;

const DEFAULT_HORIZONTAL_OFFSET_UNITS: f32 = 8.0;
const DEFAULT_TICK_MULTIPLIER: TickMultiplier = TickMultiplier(25);
const FLOATING_TOOLBAR_MARGIN: f32 = 8.0;
const FLOATING_TOOLBAR_HANDLE_WIDTH: f32 = 28.0;
const FLOATING_TOOLBAR_HEIGHT: f32 = 36.0;
const SETTINGS_SIDEBAR_WIDTH: f32 = 240.0;

pub enum Action {
    RemoveSeries(TickerInfo),
    RequestFetch(Vec<FetchSpec>),
    OpenUrl(String),
    OpenNetworkSettings,
    FocusWidget(iced::widget::Id),
    SharedChartResources(Box<ChartResourcesMessage>),
    /// A big-trade bubble was clicked: bring its time up on linked tapes.
    ShowOnTape {
        instrument: InstrumentId,
        time: UnixMs,
    },
}

#[derive(Debug, Clone)]
pub enum Message {
    Chart(KlineWidgetEvent),
    Drawing(drawing::Event),
    ToggleDrawingSidebar,
    CloseContextualSettings,
    SeriesEditor(series_editor::Message),
    IndicatorBrowser(indicator_browser::Message),
    IndicatorRebuildCompleted { job_id: u64 },
    Settings(SettingsMessage),
    OpenNetworkSettings,
    FitFootprintRequested,
}

pub struct KlineChart {
    pub selected_preset: Option<uuid::Uuid>,
    basis: Basis,
    viewport: ViewportState,
    options: ChartOptions,
    data: KlineData,
    indicators: IndicatorState,
    fetch: FetchCoordinator,
    drawings: DrawingState,
    studies: StudyState,
    analysis: AnalysisCache,
    inspector: InspectorState,
    indicator_browser: indicator_browser::State,
    drawing_sidebar_visible: bool,
    settings_reconfigure_pending: bool,
    render_invalidation: RenderInvalidation,
    last_maintenance_at: Instant,
    analytics_paused: bool,
    indicator_evaluations: u64,
    /// Zone highlighted from a linked scanner pane (exact bounds).
    /// Applied only by the dashboard for panes sharing the scanner's
    /// link group; survives new bars/trades until replaced or
    /// cleared.
    scanner_zone_highlight: Option<ZoneHighlight>,
    /// Ledger-driven paper chart markers for instruments this chart
    /// carries (see `set_paper_chart_markers`); refreshed by the
    /// dashboard from the paper ledger fold after every fill.
    paper_markers: Vec<PaperChartMarker>,
    /// Journal fill currently selected in the paper drawer, highlighted
    /// at its exact ledger/replay timestamp.
    paper_fill_highlight: Option<PaperFillHighlight>,
    replay_worker_scan: Option<data::replay::ReplayWorkerScan>,
    snapshot: Arc<ChartSnapshot>,
    /// Print picked on a linked tape, marked for a moment.
    print_mark: Option<print_jump::PrintMark>,
    /// Research trades the dashboard asked this chart to show. Drawn only while
    /// the chart's market and timeframe match them (see `accepts_research_trade_marks`).
    research_trade_marks: Option<Arc<TradeMarks>>,
    /// Order book grid behind the liquidity heatmap. Present while the study is on and
    /// the chart is on a time basis.
    liquidity: Option<liquidity::LiquidityLayer>,
}

/// Canvas band marking the selected scanner zone at its exact
/// price bounds on the primary plot. Bounds are mapped through the
/// same display transform the widget uses to paint candles
/// (`PanelScaleMode::value_to_display` over the widget's active
/// primary domain: padded autoscale units or the manual viewport,
/// percent/log aware, inverted aware), anchored at the plot's top
/// edge. Non-interactive: `update` never captures, so chart
/// pan/zoom/drawing input underneath is unaffected.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ScannerZoneBand {
    lower: f64,
    upper: f64,
    min_display: f32,
    max_display: f32,
    scale_mode: PanelScaleMode,
    anchor: Option<f32>,
    log_scale_enabled: bool,
    inverted: bool,
    plot_height: Option<f32>,
}

impl ScannerZoneBand {
    fn y_for(&self, price: f64, height: f32) -> f32 {
        if height <= 0.0 {
            return 0.0;
        }
        let display =
            self.scale_mode
                .value_to_display(price as f32, self.anchor, self.log_scale_enabled);
        let range = (self.max_display - self.min_display).abs().max(1e-6);
        let ratio = (display - self.min_display) / range;
        let screen_ratio = if self.inverted { ratio } else { 1.0 - ratio };
        screen_ratio * height
    }

    /// Pixel `(top, bottom)` of the band within a canvas of the
    /// given height, clamped to the measured plot height when
    /// known (the canvas spans the whole chart stack, whose
    /// primary plot starts at its top edge).
    fn y_range(&self, bounds_height: f32) -> (f32, f32) {
        let height = self
            .plot_height
            .filter(|height| *height > 0.0)
            .unwrap_or(bounds_height);
        if height <= 0.0 {
            return (0.0, 0.0);
        }
        let upper_y = self.y_for(self.upper, height).clamp(0.0, height);
        let lower_y = self.y_for(self.lower, height).clamp(0.0, height);
        (upper_y.min(lower_y), upper_y.max(lower_y))
    }
}

/// 5%-per-side padding of primary domain units, mirroring the
/// widget's `padded_primary_domain_units` (including the footprint
/// tick/outer-padding terms) so the band domain matches the domain
/// candles are painted with.
fn padded_scanner_domain_units(
    min_unit: i64,
    max_unit: i64,
    plot_height: f32,
    footprint_tick_units: Option<i64>,
) -> (i64, i64) {
    let mut padded_min = min_unit.min(max_unit);
    let mut padded_max = min_unit.max(max_unit);

    if let Some(tick_units) = footprint_tick_units {
        let half_tick_units = tick_units.saturating_add(1) / 2;
        padded_min = padded_min.saturating_sub(half_tick_units);
        padded_max = padded_max.saturating_add(half_tick_units);
    }

    let span = padded_min.abs_diff(padded_max);
    let base_padding = if span == 0 {
        padded_max.unsigned_abs().max(1).saturating_add(199) / 200
    } else {
        span.saturating_mul(5).saturating_add(99) / 100
    };
    let base_padding = i64::try_from(base_padding).unwrap_or(i64::MAX).max(1);

    let outer_padding = if footprint_tick_units.is_some() && plot_height > f32::EPSILON {
        let provisional_span = span.saturating_add((base_padding as u64).saturating_mul(2));
        (4.0 * provisional_span as f32 / plot_height).ceil() as i64
    } else {
        0
    };
    let padding = base_padding.saturating_add(outer_padding);

    padded_min = padded_min.saturating_sub(padding);
    padded_max = padded_max.saturating_add(padding);
    (padded_min, padded_max)
}

/// Maximum number of paper markers drawn on one chart at a time (the
/// most recent ones by ledger order). Stored markers are not truncated.
pub const MAX_DISPLAYED_PAPER_MARKERS: usize = 128;

/// A paper journal fill selected in the bottom drawer, to be
/// highlighted on the linked chart at its exact fill price and ledger
/// timestamp (and its captured replay position, when it has one).
#[derive(Debug, Clone, PartialEq)]
pub struct PaperFillHighlight {
    pub ledger_event_index: u64,
    pub fill_id: u64,
    pub order_id: u64,
    pub instrument: InstrumentId,
    pub fill_price: Price,
    pub ledger_time: UnixMs,
    pub replay_time: Option<UnixMs>,
}

impl PaperFillHighlight {
    /// Replay position this fill maps to: the captured replay clock,
    /// otherwise its ledger timestamp.
    pub fn replay_target(&self) -> UnixMs {
        self.replay_time.unwrap_or(self.ledger_time)
    }

    pub fn label(&self, min_ticksize: exchange::unit::MinTicksize) -> String {
        let replay = self
            .replay_time
            .map_or_else(|| "—".to_string(), |time| format!("{}ms", time.as_u64()));
        format!(
            "Paper fill #{} order #{} ledger #{} @{}ms replay @{} price {}",
            self.fill_id,
            self.order_id,
            self.ledger_event_index,
            self.ledger_time.as_u64(),
            replay,
            self.fill_price.to_string(min_ticksize),
        )
    }
}

/// Canvas line for one paper chart marker at its exact fill price,
/// mapped through the same display domain as the scanner zone band.
/// Non-interactive, like the band.
#[derive(Debug, Clone, PartialEq)]
struct PaperMarkerLine {
    band: ScannerZoneBand,
    selected: bool,
}

impl canvas::Program<Message> for PaperMarkerLine {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        _event: &iced::Event,
        _bounds: iced::Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        None
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        theme: &iced::Theme,
        bounds: iced::Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> Vec<canvas::Geometry<iced::Renderer>> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        if bounds.width > 0.0 && bounds.height > 0.0 {
            let (top, _) = self.band.y_range(bounds.height);
            let palette = theme.extended_palette();
            let (color, width) = if self.selected {
                (palette.primary.base.color.scale_alpha(0.95), 2.0)
            } else {
                (palette.primary.base.color.scale_alpha(0.55), 1.0)
            };
            frame.stroke(
                &Path::line(
                    iced::Point::new(0.0, top),
                    iced::Point::new(bounds.width, top),
                ),
                Stroke::default().with_color(color).with_width(width),
            );
        }
        vec![frame.into_geometry()]
    }
}

impl canvas::Program<Message> for ScannerZoneBand {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        _event: &iced::Event,
        _bounds: iced::Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        None
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &iced::Renderer,
        theme: &iced::Theme,
        bounds: iced::Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> Vec<canvas::Geometry<iced::Renderer>> {
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let (top, bottom) = self.y_range(bounds.height);
        if bottom > top && bounds.width > 0.0 {
            let palette = theme.extended_palette();
            let fill_color = palette.primary.base.color.scale_alpha(0.18);
            frame.fill_rectangle(
                iced::Point::new(0.0, top),
                iced::Size::new(bounds.width, bottom - top),
                fill_color,
            );
            let line_color = palette.primary.base.color.scale_alpha(0.9);
            for y in [top, bottom] {
                frame.stroke(
                    &Path::line(iced::Point::new(0.0, y), iced::Point::new(bounds.width, y)),
                    Stroke::default().with_color(line_color).with_width(1.0),
                );
            }
        }
        vec![frame.into_geometry()]
    }
}

struct PreparedSettings {
    primary_scale_inverted: bool,
    primary_series_style: Option<persisted::PrimarySeriesStyle>,
    options: ChartOptions,
    studies: StudySnapshot,
    composition: ChartComposition,
    instances: IndicatorInstanceStore,
}

impl PreparedSettings {
    fn from_snapshot(snapshot: &SettingsSnapshot, basis: Basis) -> Result<Self, String> {
        let instances = snapshot.indicator_instance_store();
        let composition = if snapshot.panels.is_empty() {
            let mut composition = ChartComposition::prototype_kline();
            let volume = IndicatorId::parse("core.volume").expect("static ID is valid");
            if let Some(instance) = instances
                .instances()
                .iter()
                .find(|instance| instance.kind == volume)
            {
                let _ = composition.add_indicator(instance.id, volume);
            }
            composition
        } else {
            ChartComposition::from_parts(
                snapshot
                    .panels
                    .iter()
                    .map(persisted::panel_spec_from_config)
                    .collect(),
                snapshot.splits.clone(),
            )
            .ok_or("A chart must have exactly one price panel.")?
        };

        Ok(Self {
            primary_scale_inverted: snapshot.primary_scale_inverted,
            primary_series_style: snapshot.primary_series_style,
            options: snapshot.options,
            studies: StudySnapshot::from_settings(snapshot).normalized_for_basis(basis),
            composition,
            instances,
        })
    }

    fn settings_snapshot(&self) -> SettingsSnapshot {
        SettingsSnapshot {
            primary_scale_inverted: self.primary_scale_inverted,
            primary_series_style: self.primary_series_style,
            options: self.options,
            panels: self
                .composition
                .panels
                .iter()
                .map(persisted::panel_config_from_spec)
                .collect(),
            splits: self.composition.splits.clone(),
            active_studies: self.studies.active.clone(),
            study_configs: self.studies.configs.clone(),
            tpo_profile_edits: self.studies.edits.clone(),
            indicator_instances: self.instances.instances().to_vec(),
        }
    }
}

impl KlineChart {
    pub fn new(basis: Basis, tickers: &[TickerInfo]) -> Self {
        let base_ticker = tickers
            .first()
            .copied()
            .expect("Kline chart requires a base ticker");
        let tick_multiplier = DEFAULT_TICK_MULTIPLIER;
        let indicators = IndicatorState::new();

        let mut chart = Self {
            selected_preset: None,
            basis,
            viewport: ViewportState::default(),
            options: ChartOptions::default(),
            data: KlineData::new(base_ticker, tick_multiplier),
            indicators,
            fetch: FetchCoordinator::new(&[]),
            drawings: DrawingState::default(),
            analysis: AnalysisCache::default(),
            studies: StudyState::default(),
            inspector: InspectorState::default(),
            indicator_browser: indicator_browser::State::default(),
            drawing_sidebar_visible: true,
            last_maintenance_at: Instant::now(),
            render_invalidation: RenderInvalidation::new(),
            settings_reconfigure_pending: false,
            analytics_paused: false,
            indicator_evaluations: 0,
            scanner_zone_highlight: None,
            paper_markers: Vec::new(),
            paper_fill_highlight: None,
            replay_worker_scan: None,
            print_mark: None,
            research_trade_marks: None,
            liquidity: None,
            snapshot: Arc::new(ChartSnapshot {
                base_instrument: base_ticker.instrument_id(),
                series_instruments: Vec::new(),
                bar_count: 0,
                raw_trade_count: 0,
                latest_price: None,
                latest_time: None,
                price_range: None,
                native_buy_qty: Qty::ZERO,
                native_sell_qty: Qty::ZERO,
                inferred_buy_qty: Qty::ZERO,
                inferred_sell_qty: Qty::ZERO,
                unknown_qty: Qty::ZERO,
                indicator_evaluations: 0,
                analytics_paused: false,
            }),
        };

        let _ = chart.data.add_ticker(base_ticker, chart.basis);
        for ticker in tickers.iter().copied() {
            if ticker != base_ticker {
                let _ = chart.data.add_ticker(ticker, chart.basis);
            }
        }

        let selected_tickers = chart.data.selected_tickers();
        chart.fetch.rebuild_handlers(&selected_tickers);
        chart.data.configure_series_for_basis(chart.basis);
        chart.drawings.tools.set_basis(basis);
        chart.sync_tick_drawing_sequence();
        chart
            .indicators
            .composition
            .sync_comparison_sources(chart.data.base_ticker(), &selected_tickers);
        chart.refresh_indicator_presentation();
        chart.refresh_snapshot();
        chart
    }

    /// Settings of the liquidity study while it is on and the chart is on a time basis.
    fn liquidity_settings(&self) -> Option<data::chart::kline::LiquidityConfig> {
        if !self.basis.is_time() {
            return None;
        }
        self.studies.active_liquidity()?.liquidity()
    }

    /// The heatmap to paint: only while the study is shown on a time basis.
    fn liquidity_paint(&self) -> Option<crate::widget::chart::kline::studies::LiquidityPaint<'_>> {
        let Basis::Time(timeframe) = self.basis else {
            return None;
        };
        let study = self.studies.active_liquidity()?;
        if !study.visible() {
            return None;
        }
        let config = study.liquidity()?;
        let layer = self.liquidity.as_ref()?;
        Some(crate::widget::chart::kline::studies::LiquidityPaint {
            source: layer,
            opacity_percent: config.opacity_percent,
            contrast: config.contrast,
            timeframe,
        })
    }

    /// The walls and candidates to draw: only while the study is shown on a time basis.
    fn liquidity_marks_object(
        &self,
    ) -> Option<crate::widget::chart::kline::studies::LiquidityMarksObject<'_>> {
        let Basis::Time(timeframe) = self.basis else {
            return None;
        };
        let study = self.studies.active_liquidity()?;
        if !study.visible() {
            return None;
        }
        let config = study.liquidity()?;
        if !(config.show_walls || config.show_icebergs) {
            return None;
        }
        let marks = self.liquidity.as_ref()?.marks()?;
        Some(
            crate::widget::chart::kline::studies::LiquidityMarksObject::new(
                marks,
                timeframe,
                config.show_walls,
                config.show_icebergs,
            ),
        )
    }

    /// Creates, updates or drops the liquidity layer to match the studies and basis.
    fn sync_liquidity_layer(&mut self) {
        let (Some(config), Basis::Time(timeframe)) = (self.liquidity_settings(), self.basis) else {
            self.liquidity = None;
            return;
        };
        // Walls and icebergs are measured on the chart's rows, like the footprint.
        let marks =
            (config.show_walls || config.show_icebergs).then_some(liquidity::MarkSettings {
                step: self.data.tick_size(),
                min_tick: PriceStep::from(self.data.base_ticker().min_ticksize),
                range_bps: config.range_bps,
                wall_multiple: u32::from(config.wall_multiple),
            });
        match self.liquidity.as_mut() {
            Some(layer) => {
                layer.set_range_bps(config.range_bps);
                layer.sync_marks(marks);
            }
            None => {
                let min_tick = PriceStep::from(self.data.base_ticker().min_ticksize);
                let mut layer = liquidity::LiquidityLayer::new(
                    timeframe.to_milliseconds(),
                    min_tick,
                    config.range_bps,
                );
                layer.sync_marks(marks);
                self.liquidity = Some(layer);
            }
        }
    }

    pub(super) fn has_liquidity_layer(&self) -> bool {
        self.liquidity.is_some()
    }

    #[cfg(test)]
    pub(crate) fn liquidity_marks(&self) -> Vec<data::chart::kline::LiquidityMark> {
        self.liquidity
            .as_ref()
            .and_then(|layer| layer.marks())
            .map(|marks| marks.marks().copied().collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn liquidity_column_count(&self) -> Option<usize> {
        self.liquidity.as_ref().map(|layer| layer.column_count())
    }

    /// Applies one live book to the liquidity layer. `None` when there is no layer.
    pub(super) fn ingest_liquidity_book(
        &mut self,
        depth: &Depth,
        time: UnixMs,
        meta: liquidity::BookMeta,
    ) -> Option<liquidity::BookOutcome> {
        let layer = self.liquidity.as_mut()?;
        let outcome = layer.ingest_live(depth, time, meta, Instant::now());
        if outcome.redraw {
            self.render_invalidation.invalidate();
        }
        Some(outcome)
    }

    pub(super) fn ingest_replay_book(
        &mut self,
        depth: Option<&Depth>,
        as_of: UnixMs,
        trades: &[exchange::Trade],
    ) {
        if let Some(layer) = self.liquidity.as_mut() {
            layer.ingest_replay(depth, as_of, trades);
        }
    }

    /// Takes the layer out so a rebuild of the chart keeps it.
    pub(super) fn take_liquidity_layer(&mut self) -> Option<liquidity::LiquidityLayer> {
        self.liquidity.take()
    }

    pub(super) fn restore_liquidity_layer(&mut self, layer: Option<liquidity::LiquidityLayer>) {
        if layer.is_some() {
            self.liquidity = layer;
        }
    }

    pub(super) fn clear_liquidity(&mut self) {
        if let Some(layer) = self.liquidity.as_mut() {
            layer.clear();
        }
    }

    /// A stream dropped. `None` means every stream. Losing the depth stream
    /// breaks the heatmap and the marks; losing the trades only the marks.
    pub(super) fn mark_liquidity_disconnected(&mut self, stream: Option<&StreamKind>) {
        let base = self.data.base_ticker();
        let Some(layer) = self.liquidity.as_mut() else {
            return;
        };
        match stream {
            None => layer.mark_disconnected(),
            Some(StreamKind::Depth { ticker_info, .. }) if *ticker_info == base => {
                layer.mark_disconnected();
            }
            Some(StreamKind::Trades { ticker_info, .. }) if *ticker_info == base => {
                layer.break_marks();
            }
            Some(_) => {}
        }
    }

    fn refresh_snapshot(&mut self) {
        let base_series = self.data.base_series();
        let mut bar_count = 0usize;
        let mut raw_trade_count = 0usize;
        let mut latest_price = None;
        let mut latest_time = None;
        let mut min_low: Option<Price> = None;
        let mut max_high: Option<Price> = None;
        let mut native_buy_qty = Qty::ZERO;
        let mut native_sell_qty = Qty::ZERO;
        let mut inferred_buy_qty = Qty::ZERO;
        let mut inferred_sell_qty = Qty::ZERO;
        let mut unknown_qty = Qty::ZERO;

        if let Some(series) = base_series {
            bar_count = series.point_count();
            raw_trade_count = series.raw_trades().len();
            if let Some(last) = series.latest_point() {
                latest_price = Some(last.kline.close);
                latest_time = Some(last.kline.time);
            }
            for point in series.points() {
                min_low = Some(min_low.map_or(point.kline.low, |m| m.min(point.kline.low)));
                max_high = Some(max_high.map_or(point.kline.high, |m| m.max(point.kline.high)));
                let delta = point.footprint.bar_delta_summary();
                native_buy_qty += delta.native_buy_qty;
                native_sell_qty += delta.native_sell_qty;
                inferred_buy_qty += delta.inferred_buy_qty;
                inferred_sell_qty += delta.inferred_sell_qty;
                unknown_qty += delta.unknown_qty;
            }
        }

        self.snapshot = Arc::new(ChartSnapshot {
            base_instrument: self.data.base_ticker().instrument_id(),
            series_instruments: self
                .data
                .series()
                .iter()
                .map(|s| s.ticker_info.instrument_id())
                .collect(),
            bar_count,
            raw_trade_count,
            latest_price,
            latest_time,
            price_range: min_low.zip(max_high),
            native_buy_qty,
            native_sell_qty,
            inferred_buy_qty,
            inferred_sell_qty,
            unknown_qty,
            indicator_evaluations: self.indicator_evaluations,
            analytics_paused: self.analytics_paused,
        });
    }

    pub fn snapshot(&self) -> Arc<ChartSnapshot> {
        Arc::clone(&self.snapshot)
    }

    /// `(TPO profiles, session profiles with a distribution)`.
    #[cfg(test)]
    pub(crate) fn study_profile_counts(&self) -> (usize, usize) {
        self.studies.profile_counts()
    }

    /// Whether a history or profile fetch is still waiting for its answer.
    #[cfg(test)]
    pub(crate) fn has_pending_fetch(&self) -> bool {
        !self.fetch.pending_activity().is_empty()
    }

    pub fn horizontal_world(&self) -> HorizontalWorld {
        self.viewport.horizontal_world
    }

    pub fn replay_worker_scan(&self) -> Option<&data::replay::ReplayWorkerScan> {
        self.replay_worker_scan.as_ref()
    }

    pub fn set_replay_worker_scan(&mut self, scan: Option<&data::replay::ReplayWorkerScan>) {
        self.replay_worker_scan = scan.cloned();
    }

    /// The scanner zone currently highlighted in this chart, with
    /// its exact bounds.
    pub fn scanner_zone_highlight(&self) -> Option<&ZoneHighlight> {
        self.scanner_zone_highlight.as_ref()
    }

    /// Whether this chart could highlight `highlight` (valid bounds
    /// for an instrument it carries), regardless of whether the
    /// highlight is already applied.
    pub fn accepts_scanner_zone_highlight(&self, highlight: &ZoneHighlight) -> bool {
        highlight.is_valid()
            && self
                .data
                .series()
                .iter()
                .any(|series| series.ticker_info.instrument_id() == highlight.instrument)
    }

    /// Replace (or clear, with `None`) the scanner-zone highlight.
    ///
    /// Returns `true` only when the highlight actually changed.
    /// A `Some` value this chart does not accept (inverted bounds,
    /// or an instrument it does not carry) CLEARS any previous
    /// highlight instead of leaving it stale: the dashboard asked
    /// this chart to show a different zone, and a zone with no
    /// exact position on this chart's scale must not leave the old
    /// zone highlighted. The dashboard only calls this for charts
    /// linked to the selecting scanner pane.
    pub fn set_scanner_zone_highlight(&mut self, highlight: Option<ZoneHighlight>) -> bool {
        match highlight {
            None => {
                if self.scanner_zone_highlight.take().is_some() {
                    self.render_invalidation.invalidate();
                    true
                } else {
                    false
                }
            }
            Some(highlight) => {
                if !self.accepts_scanner_zone_highlight(&highlight) {
                    if self.scanner_zone_highlight.take().is_some() {
                        self.render_invalidation.invalidate();
                        return true;
                    }
                    return false;
                }
                if self.scanner_zone_highlight.as_ref() == Some(&highlight) {
                    return false;
                }
                self.scanner_zone_highlight = Some(highlight);
                self.render_invalidation.invalidate();
                true
            }
        }
    }

    /// Whether this chart could show `marker` (positive price for an
    /// instrument it carries).
    pub fn accepts_paper_marker(&self, marker: &PaperChartMarker) -> bool {
        marker.price.units > 0
            && self
                .data
                .series()
                .iter()
                .any(|series| series.ticker_info.instrument_id() == marker.instrument)
    }

    /// Replace the ledger-driven paper markers shown on this chart.
    /// Markers for instruments this chart does not carry (or with a
    /// non-positive price) are dropped, never shown on the wrong
    /// instrument's scale. Returns `true` only when the shown set
    /// actually changed.
    pub fn set_paper_chart_markers(&mut self, markers: &[PaperChartMarker]) -> bool {
        let accepted: Vec<PaperChartMarker> = markers
            .iter()
            .filter(|marker| self.accepts_paper_marker(marker))
            .cloned()
            .collect();
        if self.paper_markers == accepted {
            return false;
        }
        self.paper_markers = accepted;
        self.render_invalidation.invalidate();
        true
    }

    /// Replace the research trade marks this chart is asked to show. Returns
    /// `true` only when the request changed.
    pub fn set_research_trade_marks(&mut self, marks: Option<Arc<TradeMarks>>) -> bool {
        let same = match (&self.research_trade_marks, &marks) {
            (None, None) => true,
            (Some(current), Some(next)) => Arc::ptr_eq(current, next),
            _ => false,
        };
        if same {
            return false;
        }
        self.research_trade_marks = marks;
        self.render_invalidation.invalidate();
        true
    }

    /// Whether `marks` belong on this chart: a time basis whose symbol, market
    /// and timeframe match the run. Tick, volume, delta and range charts never do.
    pub fn accepts_research_trade_marks(&self, marks: &TradeMarks) -> bool {
        match self.basis {
            Basis::Time(timeframe) => marks.matches(self.base_ticker_info().ticker, timeframe),
            Basis::Tick(_) | Basis::Bar(_) => false,
        }
    }

    /// Earliest candle loaded for the base series, to check that the history
    /// reaches a trade.
    pub fn first_loaded_time(&self) -> Option<UnixMs> {
        self.data
            .series()
            .first()?
            .first_point()
            .map(|point| point.kline.time)
    }

    #[cfg(test)]
    pub fn research_trade_marks(&self) -> Option<&TradeMarks> {
        self.research_trade_marks.as_deref()
    }

    fn research_trade_marks_for_view(&self) -> Option<&TradeMarks> {
        self.research_trade_marks
            .as_deref()
            .filter(|marks| self.accepts_research_trade_marks(marks))
    }

    pub fn paper_chart_markers(&self) -> &[PaperChartMarker] {
        &self.paper_markers
    }

    /// The journal fill currently highlighted on this chart.
    pub fn paper_fill_highlight(&self) -> Option<&PaperFillHighlight> {
        self.paper_fill_highlight.as_ref()
    }

    /// Whether this chart could highlight `highlight` (positive price
    /// for an instrument it carries).
    pub fn accepts_paper_fill_highlight(&self, highlight: &PaperFillHighlight) -> bool {
        highlight.fill_price.units > 0
            && self
                .data
                .series()
                .iter()
                .any(|series| series.ticker_info.instrument_id() == highlight.instrument)
    }

    /// Replace (or clear, with `None`) the selected paper fill.
    /// Mirrors `set_scanner_zone_highlight`: a fill this chart cannot
    /// show clears any previous paper fill highlight instead of
    /// leaving it stale.
    pub fn set_paper_fill_highlight(&mut self, highlight: Option<PaperFillHighlight>) -> bool {
        match highlight {
            None => {
                if self.paper_fill_highlight.take().is_some() {
                    self.render_invalidation.invalidate();
                    true
                } else {
                    false
                }
            }
            Some(highlight) => {
                if !self.accepts_paper_fill_highlight(&highlight) {
                    if self.paper_fill_highlight.take().is_some() {
                        self.render_invalidation.invalidate();
                        return true;
                    }
                    return false;
                }
                if self.paper_fill_highlight.as_ref() == Some(&highlight) {
                    return false;
                }
                self.paper_fill_highlight = Some(highlight);
                self.render_invalidation.invalidate();
                true
            }
        }
    }

    fn paper_fill_highlight_label(&self) -> Option<String> {
        let highlight = self.paper_fill_highlight.as_ref()?;
        let min_ticksize = self
            .data
            .series()
            .iter()
            .find(|series| series.ticker_info.instrument_id() == highlight.instrument)
            .map(|series| series.ticker_info.min_ticksize)
            .unwrap_or_else(|| self.data.base_ticker().min_ticksize);
        Some(highlight.label(min_ticksize))
    }

    /// Display band for one paper marker at its exact fill price,
    /// through the same domain mapping as the scanner band (a
    /// degenerate `[price, price]` highlight; only its instrument's
    /// series position is used by the domain computation).
    fn paper_marker_band(&self, marker: &PaperChartMarker) -> Option<ScannerZoneBand> {
        let synthetic = ZoneHighlight {
            zone_id: "paper-marker".to_string(),
            instrument: marker.instrument,
            timeframe: Timeframe::M5,
            lower: marker.price,
            upper: marker.price,
        };
        let (min_display, max_display, scale_mode, anchor, log_scale_enabled) =
            self.scanner_highlight_display_domain(&synthetic)?;
        Some(ScannerZoneBand {
            lower: marker.price.to_f64(),
            upper: marker.price.to_f64(),
            min_display,
            max_display,
            scale_mode,
            anchor,
            log_scale_enabled,
            inverted: self.viewport.primary_scale_inverted,
            plot_height: self.viewport.plot_height,
        })
    }

    /// The visible band for the current scanner highlight: the
    /// highlight's exact `[lower, upper]` price bounds mapped onto
    /// pixels through the widget's own primary-domain/display
    /// mapping (see `scanner_highlight_display_domain`). Recomputed
    /// from the live highlight on every view, so a rescan that
    /// rebuilds the zone at new bounds (or new bars) moves the band
    /// with it. `None` when nothing is highlighted or no domain can
    /// be measured yet.
    fn scanner_zone_band(&self) -> Option<ScannerZoneBand> {
        let highlight = self.scanner_zone_highlight.as_ref()?;
        let (min_display, max_display, scale_mode, anchor, log_scale_enabled) =
            self.scanner_highlight_display_domain(highlight)?;
        Some(ScannerZoneBand {
            lower: highlight.lower.to_f64(),
            upper: highlight.upper.to_f64(),
            min_display,
            max_display,
            scale_mode,
            anchor,
            log_scale_enabled,
            inverted: self.viewport.primary_scale_inverted,
            plot_height: self.viewport.plot_height,
        })
    }

    /// `(min_display, max_display, scale_mode, anchor, log_enabled)`
    /// for mapping the highlight onto pixels exactly as the widget
    /// paints candles: the autoscale x-window actually scrolled to
    /// (`XAxis::visible_window` at the autoscale plot width), the
    /// participating series' values (base OHLC when the primary
    /// mark is candle/bar-like, close-only otherwise and for
    /// non-base series), 5%-padded domain units via
    /// `PanelValueScale`, the percent domain/anchors of
    /// `WindowDomains::percent_scale_state`, and the manual primary
    /// viewport when one is active (percent always autoscales).
    fn scanner_highlight_display_domain(
        &self,
        highlight: &ZoneHighlight,
    ) -> Option<(f32, f32, PanelScaleMode, Option<f32>, bool)> {
        let series = self.data.series();
        let highlight_index = series
            .iter()
            .position(|series| series.ticker_info.instrument_id() == highlight.instrument)?;
        let primary_panel_id = self.indicators.composition.primary_panel_id()?;
        let scale_mode = self
            .indicators
            .composition
            .panel_effective_scale_mode(primary_panel_id)
            .unwrap_or(PanelScaleMode::Absolute);
        let value_scale = PanelValueScale::new(
            self.indicators
                .composition
                .panel_value_precision(primary_panel_id),
            Some(series.first()?.ticker_info),
        );
        let axis = XAxis::for_series(self.basis, series)?;
        let data_bounds = axis.data_bounds(series)?;
        let autoscale_width = match self.viewport.plot_width {
            Some(width) => (width + self.autoscale_plot_width_offset()).max(1.0),
            None => {
                (self.visible_points() as f32 * self.viewport.horizontal_world.spacing()).max(1.0)
            }
        };
        let (autoscale_min, autoscale_max, _) = self
            .viewport
            .horizontal_world
            .visible_window(data_bounds, autoscale_width);
        let primary_mark = self
            .indicators
            .composition
            .panel_effective_mark(primary_panel_id)
            .unwrap_or(MarkKind::Candle);
        let include_footprint_range = self.trade_data_enabled() && self.options.footprint.visible;
        let include_primary_ohlc_range = !primary_mark.is_line_like() || include_footprint_range;
        let plot_height = self.viewport.plot_height.unwrap_or(0.0);
        let composition = &self.indicators.composition;
        let visible_series: Vec<bool> = series
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                index == 0
                    || composition
                        .comparison_layer(entry.ticker_info)
                        .is_some_and(|layer| layer.visible)
            })
            .collect();

        struct DomainParts {
            padded_units: (i64, i64),
            percent_override: Option<(f32, f32)>,
            series_anchors: Vec<Option<f32>>,
            primary_anchor: Option<f32>,
        }

        let compute_domain = |min_unit: i64, max_unit: i64| -> Option<DomainParts> {
            let source_offsets = self.indicators.instances.source_offsets();
            let (source_min, source_max) = axis.source_window(min_unit, max_unit, &source_offsets);
            let bar_units: Vec<BarUnitWindow> = series
                .iter()
                .map(|entry| entry.bar_unit_window(axis, source_min, source_max))
                .collect();
            let windows = KlineWindows {
                series,
                windows: &bar_units,
                axis,
            };

            // Per-series percent anchors: first close in the window.
            let mut series_anchors = vec![None; series.len()];
            let mut first_units = vec![i64::MAX; series.len()];
            windows.for_each_point(min_unit, max_unit, |index, _, _, unit, point| {
                if unit < first_units[index] {
                    first_units[index] = unit;
                    series_anchors[index] = Some(point.kline.close.to_f32_lossy());
                }
            });
            let primary_anchor = series_anchors.first().copied().flatten();

            // Percent display-domain override (multi-series percent
            // only), mirroring `primary_percent_domain`.
            let percent_override = if scale_mode.uses_series_percent_anchors(series.len()) {
                let mut min_pct: Option<f64> = None;
                let mut max_pct: Option<f64> = None;
                let footprint_half_tick = series
                    .first()
                    .map(|entry| entry.tick_size().to_f32_lossy() * 0.5)
                    .unwrap_or(0.0);
                windows.for_each_point(min_unit, max_unit, |index, _, _, _, point| {
                    if !visible_series[index] {
                        return;
                    }
                    let Some(anchor) =
                        series_anchors[index].filter(|anchor| anchor.abs() > f32::EPSILON)
                    else {
                        return;
                    };
                    let anchor = f64::from(anchor);
                    let mut emit_pct = |value: f32| {
                        let pct = ((f64::from(value) / anchor) - 1.0) * 100.0;
                        min_pct = Some(min_pct.map_or(pct, |current| current.min(pct)));
                        max_pct = Some(max_pct.map_or(pct, |current| current.max(pct)));
                    };
                    if index == 0 && include_primary_ohlc_range {
                        emit_pct(point.kline.low.to_f32_lossy());
                        emit_pct(point.kline.high.to_f32_lossy());
                    } else {
                        emit_pct(point.kline.close.to_f32_lossy());
                    }
                    if index == 0 && include_footprint_range {
                        for price in point.footprint.trades.keys() {
                            let price = price.to_f32_lossy();
                            emit_pct(price - footprint_half_tick);
                            emit_pct(price + footprint_half_tick);
                        }
                    }
                });
                let min_pct = min_pct?;
                let max_pct = max_pct?;
                let pad = if (max_pct - min_pct).abs() <= f64::EPSILON {
                    max_pct.abs().max(1.0)
                } else {
                    (max_pct - min_pct).abs() * 0.05
                };
                Some(((min_pct - pad) as f32, (max_pct + pad) as f32))
            } else {
                None
            };
            if scale_mode.uses_series_percent_anchors(series.len()) && percent_override.is_none() {
                return None;
            }
            let state_anchors = if scale_mode.uses_series_percent_anchors(series.len()) {
                series_anchors.clone()
            } else if scale_mode.uses_percent_base() {
                vec![primary_anchor; series.len()]
            } else {
                vec![None; series.len()]
            };

            // Price extrema over participating series in the window.
            let mut min_price: Option<Price> = None;
            let mut max_price: Option<Price> = None;
            let mut has_footprint_rows = false;
            windows.for_each_point(min_unit, max_unit, |index, _, _, _, point| {
                if !visible_series[index] {
                    return;
                }
                let (low, high) = if index == 0 && include_primary_ohlc_range {
                    (point.kline.low, point.kline.high)
                } else {
                    (point.kline.close, point.kline.close)
                };
                min_price = Some(min_price.map_or(low, |current| current.min(low)));
                max_price = Some(max_price.map_or(high, |current| current.max(high)));
                if index == 0 && include_footprint_range {
                    for price in point.footprint.trades.keys() {
                        has_footprint_rows = true;
                        min_price = Some(min_price.map_or(*price, |current| current.min(*price)));
                        max_price = Some(max_price.map_or(*price, |current| current.max(*price)));
                    }
                }
            });
            let min_unit_price = value_scale.price_to_unit(min_price?).0;
            let max_unit_price = value_scale.price_to_unit(max_price?).0;
            let footprint_tick_units = has_footprint_rows.then(|| {
                let zero_unit = value_scale.price_to_unit(Price::from_units(0));
                let tick_value = series
                    .first()
                    .map(|entry| Price::from_units(entry.tick_size().units))
                    .unwrap_or_else(|| Price::from_units(0));
                let tick_unit = value_scale.price_to_unit(tick_value);
                i64::try_from(tick_unit.0.abs_diff(zero_unit.0))
                    .unwrap_or(i64::MAX)
                    .max(1)
            });
            let padded_units = padded_scanner_domain_units(
                min_unit_price,
                max_unit_price,
                plot_height,
                footprint_tick_units,
            );
            Some(DomainParts {
                padded_units,
                percent_override,
                series_anchors: state_anchors,
                primary_anchor,
            })
        };

        let mut parts = compute_domain(autoscale_min, autoscale_max);
        if parts.is_none() {
            // Widget fallback: window ending at the data maximum.
            let fallback_min = data_bounds
                .1
                .saturating_sub(autoscale_max.saturating_sub(autoscale_min));
            parts = compute_domain(fallback_min, data_bounds.1);
        }
        let parts = parts?;

        let autoscale_values = value_scale.values_f32(YUnitRange::new(
            YUnit(parts.padded_units.0),
            YUnit(parts.padded_units.1),
        ));
        let log_scale_enabled = matches!(scale_mode, PanelScaleMode::Logarithmic)
            && autoscale_values.0 > f32::EPSILON
            && autoscale_values.1 > f32::EPSILON;

        if let Some((min_display, max_display)) = parts.percent_override {
            return Some((
                min_display,
                max_display,
                scale_mode,
                parts.series_anchors.get(highlight_index).copied().flatten(),
                log_scale_enabled,
            ));
        }

        let active_values = if !scale_mode
            .primary_autoscale_enabled(self.viewport.primary.is_auto())
            && let Some(range) = self.viewport.primary.range()
        {
            value_scale.values_f32(range)
        } else {
            autoscale_values
        };
        let display_anchor = if scale_mode.uses_percent_base() {
            parts.primary_anchor
        } else {
            None
        };
        let min_display =
            scale_mode.value_to_display(active_values.0, display_anchor, log_scale_enabled);
        let max_display =
            scale_mode.value_to_display(active_values.1, display_anchor, log_scale_enabled);
        let anchor = if scale_mode.uses_percent_base() {
            parts.series_anchors.get(highlight_index).copied().flatten()
        } else {
            None
        };
        Some((
            min_display,
            max_display,
            scale_mode,
            anchor,
            log_scale_enabled,
        ))
    }

    fn scanner_zone_highlight_label(&self) -> Option<String> {
        let highlight = self.scanner_zone_highlight.as_ref()?;
        let min_ticksize = self
            .data
            .series()
            .iter()
            .find(|series| series.ticker_info.instrument_id() == highlight.instrument)
            .map(|series| series.ticker_info.min_ticksize)
            .unwrap_or_else(|| self.data.base_ticker().min_ticksize);
        Some(format!(
            "Scanner zone {} [{}..{}]",
            highlight.zone_id,
            highlight.lower.to_string(min_ticksize),
            highlight.upper.to_string(min_ticksize),
        ))
    }

    pub fn mark_trade_gap(&mut self, ticker_info: &TickerInfo, resumed: &[exchange::Trade]) {
        self.data.mark_trade_gap(ticker_info, resumed);
        if *ticker_info == self.data.base_ticker()
            && let Some(layer) = self.liquidity.as_mut()
        {
            layer.break_marks();
        }
        self.render_invalidation.invalidate();
    }

    pub fn set_analytics_paused(&mut self, paused: bool) {
        if self.analytics_paused != paused {
            self.analytics_paused = paused;
            if !paused {
                self.indicators
                    .mark_rebuild_pending(IndicatorRebuildReason::BasisChanged);
                self.recalculate_indicators();
            }
            self.refresh_snapshot();
            self.render_invalidation.invalidate();
        }
    }

    pub fn clear_state(&mut self) {
        self.print_mark = None;
        let base_ticker = self.data.base_ticker();
        let multiplier = self.data.tick_multiplier();
        self.data = KlineData::new(base_ticker, multiplier);
        let _ = self.data.add_ticker(base_ticker, self.basis);
        self.data.configure_series_for_basis(self.basis);
        self.drawings = DrawingState::default();
        self.drawings.tools.set_basis(self.basis);
        self.studies.reset_runtime(self.basis);
        self.liquidity = None;
        self.sync_liquidity_layer();
        self.fetch = FetchCoordinator::new(&[base_ticker]);
        // The new series starts without the indicator and study caches, so
        // big trades and session profiles would stay empty until an edit.
        self.reconcile_indicator_layout(true);
        self.analytics_paused = false;
        self.indicator_evaluations = 0;
        self.scanner_zone_highlight = None;
        self.paper_markers.clear();
        self.paper_fill_highlight = None;
        self.replay_worker_scan = None;
        self.viewport.reset_autoscale();
        self.viewport.reset_for_new_data();
        self.refresh_indicator_presentation();
        self.refresh_snapshot();
        self.render_invalidation.invalidate();
    }

    pub fn new_with_config(
        basis: Basis,
        tickers: &[TickerInfo],
        config: &persisted::Config,
    ) -> Self {
        let mut chart = Self::new(basis, tickers);
        chart.apply_persisted_config(config);
        chart.viewport.reset_autoscale();
        chart.sync_liquidity_layer();
        chart
    }

    pub fn update(
        &mut self,
        message: Message,
        chart_settings: &mut ChartSettings,
    ) -> Option<Action> {
        match message {
            Message::IndicatorRebuildCompleted { job_id } => {
                self.complete_indicator_rebuild(job_id);
            }
            Message::ToggleDrawingSidebar => {
                if !self.close_contextual_settings() {
                    self.drawing_sidebar_visible = !self.drawing_sidebar_visible;
                    self.render_invalidation.invalidate();
                }
            }
            Message::CloseContextualSettings => {
                self.close_contextual_settings();
            }
            Message::IndicatorBrowser(message) => match message {
                indicator_browser::Message::OpenCatalog => {
                    self.indicator_browser.open_catalog();
                    return Some(Action::SharedChartResources(Box::new(
                        ChartResourcesMessage::IndicatorCatalog(manifest::Message::Open),
                    )));
                }
                indicator_browser::Message::Back => {
                    self.indicator_browser.go_back();
                    return Some(Action::FocusWidget(self.indicator_browser.search_box_id()));
                }
                indicator_browser::Message::CatalogSearchChanged(query) => {
                    self.indicator_browser.set_catalog_query(query);
                }
                indicator_browser::Message::ToggleCatalogEntry(id) => {
                    self.indicator_browser.toggle_catalog_entry(id);
                }
                indicator_browser::Message::Catalog(message) => {
                    return Some(Action::SharedChartResources(Box::new(
                        ChartResourcesMessage::IndicatorCatalog(message),
                    )));
                }
                indicator_browser::Message::SearchChanged(query) => {
                    self.indicator_browser.set_search_query(query);
                }
                indicator_browser::Message::ToggleIndicator(indicator) => {
                    return self.apply_browser_action(ChartCommand::AddIndicator(indicator));
                }
                indicator_browser::Message::ToggleStudy(study) => {
                    return self
                        .apply_browser_action(ChartCommand::Study(StudyCommand::Toggle(study)));
                }
            },
            Message::OpenNetworkSettings => return Some(Action::OpenNetworkSettings),
            Message::FitFootprintRequested => {
                self.fit_footprint();
            }
            Message::Settings(message) => {
                let effect = self
                    .with_settings_context(|inspector, context| inspector.update(message, context));
                let action = self.apply_inspector_effect(effect);
                self.reconcile_settings_target();
                return action;
            }
            Message::SeriesEditor(message) => {
                let effect = self.with_settings_context(|inspector, context| {
                    inspector.update(SettingsMessage::SeriesEditor(message), context)
                });
                let action = self.apply_inspector_effect(effect);
                self.reconcile_settings_target();
                return action;
            }
            Message::Drawing(message) => {
                let update = self.drawings.update(message, &mut chart_settings.drawing);
                self.apply_drawing_update(update);
            }
            Message::Chart(event) => {
                match event {
                    KlineWidgetEvent::Drawing(event) => {
                        let update = self
                            .drawings
                            .handle_widget_drawing_event(event, &chart_settings.drawing);
                        self.apply_drawing_update(update);
                    }
                    KlineWidgetEvent::Study(StudyObjectEvent::BigTradeClicked(time)) => {
                        return Some(Action::ShowOnTape {
                            instrument: self.data.base_ticker().instrument_id(),
                            time,
                        });
                    }
                    KlineWidgetEvent::Study(event) => {
                        let _ = self.apply_command(ChartCommand::StudyInteraction(event));
                    }
                    KlineWidgetEvent::StudySettings(id) => {
                        if self.studies.study(id).is_some() {
                            self.change_settings_target(|inspector| inspector.open_study(id));
                        }
                    }
                    KlineWidgetEvent::StudyVisibilityToggled(id) => {
                        let _ = self
                            .apply_command(ChartCommand::Study(StudyCommand::ToggleVisibility(id)));
                    }
                    KlineWidgetEvent::StudyRemove(id) => {
                        let _ = self.apply_command(ChartCommand::Study(StudyCommand::Remove(id)));
                    }
                    KlineWidgetEvent::StudiesVisibilityToggled => {
                        let _ = self
                            .apply_command(ChartCommand::Study(StudyCommand::ToggleAllVisibility));
                    }
                    KlineWidgetEvent::StudiesExpansionToggled => {
                        let _ =
                            self.apply_command(ChartCommand::Study(StudyCommand::ToggleExpansion));
                    }
                    KlineWidgetEvent::StudiesRemove => {
                        let _ = self.apply_command(ChartCommand::Study(StudyCommand::RemoveAll));
                    }
                    KlineWidgetEvent::UndoRequested => return self.undo_edit(),
                    KlineWidgetEvent::RedoRequested => return self.redo_edit(),
                    KlineWidgetEvent::EscapePressed => {
                        let _ = self.handle_escape();
                    }
                    KlineWidgetEvent::PrimaryScaleInversionRequested => {
                        self.drawings.finish_pending_edit();
                        self.viewport.primary_scale_inverted =
                            !self.viewport.primary_scale_inverted;
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PanelInteraction(interaction) => match interaction {
                        PanelInteraction::YViewportChanged { panel_id, range } => {
                            let composition = &self.indicators.composition;
                            if self.viewport.set_panel_range(composition, panel_id, range) {
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::YViewportReset { panel_id } => {
                            let composition = &self.indicators.composition;
                            if self.viewport.reset_panel_range(composition, panel_id) {
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::SplitChanged { index, split } => {
                            self.drawings.finish_pending_edit();
                            if self.indicators.composition.set_split(
                                index,
                                split,
                                DEFAULT_MIN_PANEL_RATIO,
                            ) {
                                self.drawings.clear_history();
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::MoveUp { index } => {
                            self.drawings.finish_pending_edit();
                            if index > 0 && self.indicators.composition.move_panel(index, index - 1)
                            {
                                self.refresh_indicator_presentation();
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::MoveDown { index } => {
                            self.drawings.finish_pending_edit();
                            let target = index.saturating_add(1);
                            if target < self.indicators.composition.panels.len()
                                && self.indicators.composition.move_panel(index, target)
                            {
                                self.refresh_indicator_presentation();
                                self.render_invalidation.invalidate();
                            }
                        }
                        PanelInteraction::Close { index } => {
                            self.close_panel_at_index(index);
                        }
                    },
                    KlineWidgetEvent::HorizontalWorldChanged(world) => {
                        self.viewport.mark_manual_horizontal(world);
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::HorizontalOffsetChanged(offset) => {
                        self.viewport.mark_manual_offset(offset);
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PlotWidthChanged(plot_width) => {
                        if self.viewport.plot_width == Some(plot_width) {
                            return None;
                        }

                        self.viewport.plot_width = Some(plot_width);
                        self.maybe_fit_footprint_initial();
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PlotSizeChanged {
                        width_px,
                        height_px,
                    } => {
                        if self.viewport.plot_width == Some(width_px)
                            && self.viewport.plot_height == Some(height_px)
                        {
                            return None;
                        }

                        self.viewport.plot_width = Some(width_px);
                        self.viewport.plot_height = Some(height_px);
                        self.maybe_fit_footprint_initial();
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::PrimaryAutoscaleDisabled => {
                        if self.viewport.primary.disable() {
                            self.render_invalidation.invalidate();
                        }
                    }
                    KlineWidgetEvent::PrimaryAutoscaleToggled => {
                        self.indicators.composition.primary_panel_id()?;
                        if self
                            .viewport
                            .toggle_primary_autoscale(&self.indicators.composition)
                        {
                            self.render_invalidation.invalidate();
                        }
                    }
                    KlineWidgetEvent::PrimaryScaleModeCycleRequested => {
                        self.drawings.finish_pending_edit();
                        let primary_panel_id = self.indicators.composition.primary_panel_id()?;
                        let panel = self.indicators.composition.panel(primary_panel_id)?;

                        if panel.uses_multi_source() {
                            // Multi-source primary scale is forced to percent.
                            return None;
                        }

                        let next_scale = match panel.preferred_scale {
                            PanelScaleMode::Absolute => PanelScaleMode::Logarithmic,
                            PanelScaleMode::Logarithmic => PanelScaleMode::PercentFromBase,
                            PanelScaleMode::PercentFromBase => PanelScaleMode::Absolute,
                            PanelScaleMode::FitVisible | PanelScaleMode::FitVisibleIncludeZero => {
                                PanelScaleMode::Absolute
                            }
                        };

                        if self
                            .indicators
                            .composition
                            .set_panel_preferred_scale(primary_panel_id, next_scale)
                        {
                            self.viewport.primary.reset();

                            self.refresh_indicator_presentation();
                            self.render_invalidation.invalidate();
                        }
                    }
                    KlineWidgetEvent::TickerSettings(ticker) => {
                        let is_base_ticker = ticker == self.data.base_ticker();
                        self.change_settings_target(|inspector| {
                            if is_base_ticker {
                                inspector.open_candlestick();
                            } else {
                                inspector.open_series(ticker);
                            }
                        });
                    }
                    KlineWidgetEvent::FootprintSettings => {
                        self.change_settings_target(InspectorState::open_footprint);
                    }
                    KlineWidgetEvent::TickerVisibilityToggled(ticker_info) => {
                        let command = if ticker_info == self.data.base_ticker() {
                            ChartCommand::SetCandlestickVisible {
                                visible: !self.options.candlestick.visible,
                            }
                        } else {
                            ChartCommand::ToggleComparisonVisibility { ticker_info }
                        };
                        let _ = self.apply_command(command);
                    }
                    KlineWidgetEvent::FootprintsVisibilityToggled => {
                        let _ = self.apply_command(ChartCommand::SetFootprintVisible {
                            visible: !self.options.footprint.visible,
                        });
                    }
                    KlineWidgetEvent::IndicatorSettings(id) => {
                        if let Some(indicator) = self.indicator_kind(id) {
                            self.change_settings_target(|inspector| {
                                inspector.open_indicator(id, indicator);
                            });
                        }
                    }
                    KlineWidgetEvent::IndicatorVisibilityToggled(id) => {
                        let _ = self.apply_command(ChartCommand::indicator_style(
                            IndicatorStyleCommand::ToggleVisibility(id),
                        ));
                    }
                    KlineWidgetEvent::IndicatorRemove(id) => {
                        let _ = self.apply_command(ChartCommand::RemoveIndicator(id));
                    }
                    KlineWidgetEvent::TickerRemove(ticker) if ticker != self.data.base_ticker() => {
                        return Some(Action::RemoveSeries(ticker));
                    }
                    KlineWidgetEvent::TickerRemove(_ticker) => {}
                    KlineWidgetEvent::XAxisDoubleClick => {
                        let world = HorizontalWorld::new(
                            DEFAULT_HORIZONTAL_SPACING_PX,
                            DEFAULT_HORIZONTAL_OFFSET_UNITS,
                        );
                        self.viewport.mark_manual_horizontal(world);
                        self.render_invalidation.invalidate();
                    }
                    KlineWidgetEvent::DeletePressed => {
                        let update = self.drawings.update(
                            drawing::Event::Tools(DrawingMessage::DeleteSelectedDrawing),
                            &mut chart_settings.drawing,
                        );
                        self.apply_drawing_update(update);
                    }
                }
                self.reconcile_settings_target();
            }
        }
        self.prepare_visible_trade_profile();
        None
    }

    pub fn view<'a>(
        &'a self,
        timezone: data::UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        inspector_open: bool,
    ) -> iced::Element<'a, Message> {
        let theme_accents = theme.accents();
        let chart: iced::Element<'_, Message> =
            if self.data.series().iter().all(KlineSeries::is_empty) {
                iced::widget::center(iced::widget::text("Waiting for data...").size(16)).into()
            } else {
                let indicator_presentation = self
                    .indicator_presentation_context()
                    .with_rebuild_in_flight_ids(self.indicators.rebuild_in_flight_ids())
                    .with_pending_input_ids(
                        self.indicators.pending_input_ids(&self.data, &self.fetch),
                    );
                let trade_data_enabled = self.trade_data_enabled();
                let drawing_snapshot = self.drawings.tools.snapshot().with_analysis(&self.analysis);
                let chart = KlineWidget::new(
                    self.data.series(),
                    self.data.indicator_host(),
                    self.basis,
                    &self.indicators.composition,
                    &self.indicators.instances,
                    indicator_presentation,
                    theme,
                )
                .with_drawing_snapshot(drawing_snapshot)
                .with_candlestick_config(self.options.candlestick)
                .with_footprint_config(self.options.footprint)
                .with_trade_data_enabled(trade_data_enabled)
                .with_research_trade_marks(self.research_trade_marks_for_view())
                .with_liquidity(self.liquidity_paint());
                let chart = self
                    .studies
                    .configure_widget(
                        chart,
                        self.basis,
                        &self.data,
                        trade_data_enabled,
                        self.render_invalidation.revision(),
                        &self.analysis,
                        self.liquidity_marks_object(),
                    )
                    .with_legend_visibility(self.options.legend_visibility);

                let chart: iced::Element<'_, Message> = chart
                    .with_coordinate_state(self.viewport.horizontal_world, pixel_ratio)
                    .with_primary_viewport(self.viewport.primary)
                    .with_primary_scale_inverted(self.viewport.primary_scale_inverted)
                    .with_known_plot_width(self.viewport.plot_width)
                    .with_known_plot_height(self.viewport.plot_height)
                    .with_autoscale_plot_width_offset(self.autoscale_plot_width_offset())
                    .with_indicator_ranges(self.viewport.indicator_y_ranges.as_slice())
                    .with_timezone(timezone)
                    .with_version(
                        self.render_invalidation
                            .revision()
                            .wrapping_add(self.studies.runtime_revision()),
                    )
                    .with_should_capture_escape(inspector_open || self.can_handle_escape())
                    .into();

                iced::widget::container(chart)
                    .width(iced::Length::Fill)
                    .height(iced::Length::Fill)
                    .padding(1)
                    .into()
            };

        let chart = {
            let chart_stack = iced::widget::Stack::new()
                .width(iced::Length::Fill)
                .height(iced::Length::Fill)
                .push(chart)
                .push(self.drawings.view(theme_accents).map(Message::Drawing));

            // Visible canvas marking: the highlighted scanner zone
            // is drawn as a band at its exact price bounds on the
            // plot itself (in addition to the status label below).
            let chart_stack = if let Some(band) = self.scanner_zone_band() {
                chart_stack.push(
                    Canvas::new(band)
                        .width(iced::Length::Fill)
                        .height(iced::Length::Fill),
                )
            } else {
                chart_stack
            };

            let chart_stack = match self.print_mark_overlay() {
                Some(mark) => chart_stack.push(mark),
                None => chart_stack,
            };

            // Ledger-driven paper markers drawn at their exact fill
            // prices (most recent ones, bounded), with the selected
            // journal fill's marker emphasized.
            let chart_stack = {
                let mut stack = chart_stack;
                let start = self
                    .paper_markers
                    .len()
                    .saturating_sub(MAX_DISPLAYED_PAPER_MARKERS);
                for marker in &self.paper_markers[start..] {
                    let Some(band) = self.paper_marker_band(marker) else {
                        continue;
                    };
                    let selected = self.paper_fill_highlight.as_ref().is_some_and(|fill| {
                        fill.ledger_event_index == marker.ledger_event_index
                            && fill.fill_id == marker.fill_id.unwrap_or(u64::MAX)
                    });
                    stack = stack.push(
                        Canvas::new(PaperMarkerLine { band, selected })
                            .width(iced::Length::Fill)
                            .height(iced::Length::Fill),
                    );
                }
                stack
            };

            let fetch_activity = self.fetch.pending_activity();
            let mut lines = iced::widget::column![].spacing(2);
            let mut has_status = false;
            for activity in fetch_activity {
                let line = match activity {
                    fetch::FetchActivity::Kline => "Fetching Klines...".to_string(),
                    fetch::FetchActivity::Trades { fetched } => {
                        format!("Fetching Trades... {fetched} fetched")
                    }
                    fetch::FetchActivity::OpenInterest => "Fetching Open Interest...".to_string(),
                };
                lines = lines.push(iced::widget::text(line).size(12));
                has_status = true;
            }
            if let Some(label) = self.scanner_zone_highlight_label() {
                has_status = true;
                lines = lines.push(iced::widget::text(label).size(12));
            }
            if !self.paper_markers.is_empty() {
                has_status = true;
                lines = lines.push(
                    iced::widget::text(format!(
                        "Paper markers: {} (PAPER simulated)",
                        self.paper_markers.len()
                    ))
                    .size(12),
                );
            }
            if let Some(label) = self.paper_fill_highlight_label() {
                has_status = true;
                lines = lines.push(iced::widget::text(label).size(12));
            }
            if self.footprint_wanted() {
                let status = self.footprint_status();
                if matches!(status, FootprintStatus::ClusterOverview { .. }) {
                    has_status = true;
                    lines = lines.push(iced::widget::text(status.label()).size(12));
                    lines = lines.push(
                        iced::widget::button(iced::widget::text("Fit footprint").size(12))
                            .on_press(Message::FitFootprintRequested)
                            .padding([2, 6]),
                    );
                }
            }
            let status_overlay: Option<iced::Element<'_, Message>> = has_status.then(|| {
                iced::widget::row![
                    iced::widget::space::horizontal(),
                    iced::widget::opaque(
                        iced::widget::container(lines)
                            .style(style::chart_info_tooltip)
                            .padding([4, 8])
                    ),
                ]
                .padding(8)
                .into()
            });

            let chart_stack = if let Some(status_overlay) = status_overlay {
                chart_stack.push(status_overlay)
            } else {
                chart_stack
            };

            chart_stack.clip(true).into()
        };

        let drawing_sidebar_collapsed = self.viewport.plot_width.is_some_and(|width| {
            viewport::drawing_sidebar_collapsed(
                width,
                self.drawings.tools.sidebar_width(),
                self.drawing_sidebar_visible,
            )
        });
        let sidebar = if self.has_settings_target() {
            self.contextual_settings_sidebar(theme_accents)
        } else if self.drawing_sidebar_visible && !drawing_sidebar_collapsed {
            Some(
                self.drawings
                    .sidebar_view(&self.indicators.composition)
                    .map(Message::Drawing),
            )
        } else {
            None
        };
        let Some(sidebar) = sidebar else {
            return chart;
        };

        iced::widget::row![
            sidebar,
            iced::widget::rule::vertical(1.0).style(style::split_ruler),
            chart,
        ]
        .width(iced::Length::Fill)
        .height(iced::Length::Fill)
        .into()
    }

    pub fn invalidate(&mut self, now: Option<Instant>) -> Option<ChartAction> {
        self.expire_print_mark();

        if let Some(ts) = now {
            self.last_maintenance_at = ts;

            if self.flush_settings_update() {
                self.render_invalidation.invalidate();
            }

            if !self.analytics_paused && self.studies.rebuild(self.basis, &self.data, UnixMs::now())
            {
                self.render_invalidation.invalidate();
            }

            let action = self
                .request_fetch_action(true)
                .map(ChartAction::RequestFetch);
            if !self.analytics_paused {
                self.recalculate_indicators();
                self.preview_clean_indicators();
            }
            self.redraw_data_if_due(ts);
            self.prepare_visible_trade_profile();
            self.refresh_snapshot();
            return action;
        }

        self.render_invalidation.invalidate();
        self.prepare_visible_trade_profile();
        None
    }

    pub fn rebuild_indicators(&mut self) -> Option<iced::Task<Message>> {
        if self.analytics_paused {
            return None;
        }
        if let Some(job_id) = self.indicators.pending_rebuild_job() {
            self.complete_indicator_rebuild(job_id);
        }
        if self.settings_reconfigure_pending {
            return None;
        }

        let trade_data_enabled = self.trade_data_enabled();
        let worker =
            self.indicators
                .begin_full_rebuild(&self.data, &self.fetch, trade_data_enabled)?;
        self.refresh_indicator_presentation();
        self.render_invalidation.invalidate();
        Some(iced::Task::perform(worker, |job_id| {
            Message::IndicatorRebuildCompleted { job_id }
        }))
    }

    fn complete_indicator_rebuild(&mut self, job_id: u64) {
        if self.analytics_paused {
            return;
        }
        let trade_data_enabled = self.trade_data_enabled();
        if self
            .indicators
            .complete_full_rebuild(&mut self.data, job_id, trade_data_enabled)
        {
            self.indicator_evaluations = self.indicator_evaluations.saturating_add(1);
            self.render_invalidation.invalidate();
        }
        self.refresh_indicator_presentation();
        self.refresh_snapshot();
    }

    fn request_settings_update(&mut self, policy: UpdatePolicy) {
        match policy {
            UpdatePolicy::Redraw => self.render_invalidation.invalidate(),
            UpdatePolicy::DeferredReconfigure => self.settings_reconfigure_pending = true,
            UpdatePolicy::ImmediateReconfigure => {
                self.settings_reconfigure_pending = true;
                self.flush_settings_update();
                self.render_invalidation.invalidate();
            }
        }
    }

    fn flush_settings_update(&mut self) -> bool {
        if !std::mem::take(&mut self.settings_reconfigure_pending) {
            return false;
        }

        self.data.configure_series_for_basis(self.basis);
        self.reconcile_indicator_layout(false);
        self.sync_tick_drawing_sequence();
        self.prune_stale_indicator_y_ranges();
        self.refresh_indicator_presentation();
        true
    }

    pub fn pane_settings_view(&self) -> InspectorContent<'static, Message> {
        super::settings::kline_cfg_view(
            self.trade_data_enabled(),
            self.options.legend_visibility,
            self.trade_data_setting_lock_reason(),
        )
    }

    pub fn indicator_browser_view<'a>(
        &'a self,
        catalog: &'a manifest::State,
    ) -> iced::Element<'a, Message> {
        self.indicator_browser
            .view(self, catalog)
            .map(Message::IndicatorBrowser)
    }

    pub fn indicator_browser_go_back(&mut self) -> bool {
        self.indicator_browser.go_back()
    }

    pub fn indicator_browser_title(&self) -> &'static str {
        self.indicator_browser.title()
    }

    pub fn indicator_browser_focus_id(&self) -> iced::widget::Id {
        self.indicator_browser.search_box_id()
    }

    pub fn indicator_kind(&self, id: IndicatorInstanceId) -> Option<IndicatorId> {
        self.indicators.indicator_kind(id)
    }

    pub(super) fn preserve_indicator_browser_state_from(&mut self, source: &Self) {
        self.indicator_browser = source.indicator_browser.clone();
    }

    fn autoscale_plot_width_offset(&self) -> f32 {
        let drawing_sidebar_collapsed = self.viewport.plot_width.is_some_and(|width| {
            viewport::drawing_sidebar_collapsed(
                width,
                self.drawings.tools.sidebar_width(),
                self.drawing_sidebar_visible,
            )
        });
        let width = if self.has_settings_target() {
            SETTINGS_SIDEBAR_WIDTH
        } else if self.drawing_sidebar_visible && !drawing_sidebar_collapsed {
            self.drawings.tools.sidebar_width()
        } else {
            return 0.0;
        };
        (width - DrawingTools::compact_sidebar_width()).max(0.0)
    }

    fn has_settings_target(&self) -> bool {
        self.inspector.has_contextual_target()
    }

    pub fn base_ticker_info(&self) -> TickerInfo {
        self.data.base_ticker()
    }

    pub fn series(&self) -> &[KlineSeries] {
        self.data.series()
    }

    pub fn studies(&self) -> impl Iterator<Item = KlineStudy> + Clone + '_ {
        self.studies.active()
    }

    pub fn basis(&self) -> Basis {
        self.basis
    }

    pub fn selected_indicators(&self) -> Vec<IndicatorInstanceId> {
        self.indicators.selected_indicators()
    }

    pub fn last_maintenance_at(&self) -> Instant {
        self.last_maintenance_at
    }

    pub fn tick_multiplier(&self) -> TickMultiplier {
        self.data.tick_multiplier()
    }

    pub fn footprint_config(&self) -> data::chart::kline::FootprintConfig {
        self.options.footprint
    }

    /// Fit the footprint to the visible data: back to autoscale, with the
    /// horizontal spacing recomputed from the measured fit inputs (same
    /// function as the first-open fit). The pan offset is preserved; a
    /// saved candle-only mode (footprint hidden) keeps the plain reset.
    pub fn fit_footprint(&mut self) {
        // Measure the visible range before resetting autoscale, so an
        // explicit Fit sizes text from the range actually on screen.
        let inputs = self.footprint_wanted().then(|| self.footprint_fit_inputs());
        self.viewport.reset_autoscale();
        if let Some(inputs) = inputs {
            self.viewport.apply_explicit_footprint_fit(&inputs);
        } else {
            self.viewport.horizontal_world = HorizontalWorld::new(
                DEFAULT_HORIZONTAL_SPACING_PX,
                DEFAULT_HORIZONTAL_OFFSET_UNITS,
            );
        }
        self.render_invalidation.invalidate();
    }

    /// Footprint mode is wanted only when it is visible and trade data is
    /// enabled; a saved candle-only configuration is respected as-is.
    fn footprint_wanted(&self) -> bool {
        self.options.footprint.visible && self.trade_data_enabled()
    }

    pub(super) fn footprint_status(&self) -> FootprintStatus {
        let inputs = self.footprint_fit_inputs();
        self.viewport
            .footprint_status(self.footprint_wanted(), &inputs)
    }

    /// Visible price range in chart ticks from a manually zoomed primary
    /// Y viewport (absolute scale only; other modes have no linear
    /// price-per-tick to measure against).
    fn manual_visible_range_ticks(&self, tick_size: f64) -> Option<f32> {
        if !tick_size.is_finite() || tick_size <= 0.0 {
            return None;
        }
        let panel_id = self.indicators.composition.primary_panel_id()?;
        if self
            .indicators
            .composition
            .panel_effective_scale_mode(panel_id)
            != Some(PanelScaleMode::Absolute)
        {
            return None;
        }
        let range = self.viewport.primary.range()?;
        let precision = self
            .indicators
            .composition
            .panel_value_precision(panel_id)?;
        let scale = PanelValueScale::new(Some(precision), Some(self.data.base_ticker()));
        let (min_value, max_value) = scale.values(range);
        let span_ticks = (max_value - min_value).abs() / tick_size;
        span_ticks.is_finite().then_some(span_ticks as f32)
    }

    fn footprint_fit_inputs(&self) -> FootprintFitInputs {
        const RECENT_BARS: usize = 64;
        let mut tick_size = 0.0f64;
        let mut visible_range_ticks = 0.0f32;
        let mut max_label_chars = 0usize;
        if let Some(series) = self.data.base_series() {
            tick_size = series.tick_size().to_f64_lossy();
            let start = series.point_count().saturating_sub(RECENT_BARS);
            for point in series.points().skip(start) {
                for group in point.footprint.trades.values() {
                    let sell = group.sell_qty.to_f64();
                    let buy = group.buy_qty.to_f64();
                    let formatted =
                        |value: f64| data::util::abbr_large_numbers(value).chars().count();
                    let chars = match self.options.footprint.cluster_kind {
                        ClusterKind::BidAsk => {
                            let compact = |value| data::util::abbr_compact(value).chars().count();
                            compact(sell).max(compact(buy))
                        }
                        ClusterKind::VolumeProfile => {
                            let total = sell + buy;
                            if total > 0.0 { formatted(total) } else { 0 }
                        }
                        ClusterKind::DeltaProfile => formatted(buy - sell),
                        ClusterKind::Table => formatted(sell).max(formatted(buy)),
                    };
                    max_label_chars = max_label_chars.max(chars);
                }
            }
            visible_range_ticks = self
                .manual_visible_range_ticks(tick_size)
                .unwrap_or_else(|| {
                    if !tick_size.is_finite() || tick_size <= 0.0 {
                        return 0.0;
                    }
                    let visible_count =
                        usize::try_from(self.visible_points()).unwrap_or(usize::MAX);
                    let visible_start = series.point_count().saturating_sub(visible_count.max(1));
                    let mut min_price = f64::INFINITY;
                    let mut max_price = f64::NEG_INFINITY;
                    for point in series.points().skip(visible_start) {
                        min_price = min_price.min(point.kline.low.to_f64());
                        max_price = max_price.max(point.kline.high.to_f64());
                        for price in point.footprint.trades.keys() {
                            let value = price.to_f64();
                            min_price = min_price.min(value);
                            max_price = max_price.max(value);
                        }
                    }
                    if min_price.is_finite() && max_price.is_finite() && max_price >= min_price {
                        ((max_price - min_price) / tick_size) as f32
                    } else {
                        0.0
                    }
                });
        }
        let plot_width_px = self.viewport.plot_width.unwrap_or(0.0);
        let plot_height_px = self.viewport.plot_height.unwrap_or(0.0);
        // Measured pixels per tick: plot height over the visible price
        // range. Zero only when either measurement is unavailable.
        let row_height_px = if plot_height_px.is_finite()
            && plot_height_px > 0.0
            && visible_range_ticks.is_finite()
            && visible_range_ticks > 0.0
        {
            plot_height_px / visible_range_ticks
        } else {
            0.0
        };
        FootprintFitInputs {
            plot_width_px,
            plot_height_px,
            row_height_px,
            tick_size,
            visible_range_ticks,
            max_label_chars,
        }
    }

    /// One-time first-open fit (Orderflow/DEMO presets and other fresh
    /// footprint charts): fires when the plot width and data are first
    /// measured, never after manual zoom/pan, never for candle-only mode.
    fn maybe_fit_footprint_initial(&mut self) {
        if self.viewport.plot_width.is_none() {
            return;
        }
        let inputs = self.footprint_fit_inputs();
        if self
            .viewport
            .maybe_apply_initial_footprint_fit(&inputs, self.footprint_wanted())
        {
            self.render_invalidation.invalidate();
        }
    }

    fn contextual_settings_sidebar(
        &self,
        theme_accents: ThemeAccents,
    ) -> Option<iced::Element<'_, Message>> {
        let title = self
            .inspector
            .contextual_title(self.settings_view_context())?;

        let back = iced::widget::button(style::icon_text(style::Icon::Return, 14))
            .on_press(Message::CloseContextualSettings)
            .style(|theme, status| style::button::transparent(theme, status, false));

        let header = iced::widget::row![
            crate::widget::text::section(title)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(iced::Length::Fill),
            back,
        ]
        .align_y(iced::Alignment::Center)
        .spacing(8);

        Some(
            iced::widget::container(iced::widget::column![
                header,
                iced::widget::rule::horizontal(1.0).style(style::split_ruler),
                iced::widget::responsive(move |size| {
                    let Some((tab, body)) = self
                        .inspector
                        .contextual_content(self.settings_view_context(), theme_accents)
                    else {
                        return iced::widget::column![].into();
                    };
                    let footer = self
                        .inspector
                        .footer_view(self.settings_view_context(), tab);
                    let footer_height = footer.as_ref().map_or(0.0, |(height, _)| *height);
                    let mut content = iced::widget::column![InspectorBody::view(
                        body,
                        (size.height - footer_height).max(0.0),
                    )];
                    if let Some((height, footer)) = footer {
                        content = content.push(InspectorFooter::view(footer, height));
                    }
                    content.into()
                }),
            ])
            .width(SETTINGS_SIDEBAR_WIDTH)
            .height(iced::Length::Fill)
            .padding([4, 8])
            .style(style::chart_sidebar_container)
            .into(),
        )
    }

    fn can_handle_escape(&self) -> bool {
        self.has_settings_target()
            || self.inspector.is_confirming_reset()
            || self.drawings.tools.can_handle_escape()
    }

    fn change_settings_target(&mut self, change: impl FnOnce(&mut InspectorState)) {
        self.flush_settings_update();
        change(&mut self.inspector);
        self.render_invalidation.invalidate();
    }

    fn close_contextual_settings(&mut self) -> bool {
        if !self.has_settings_target() {
            return false;
        }
        self.change_settings_target(InspectorState::close_contextual_settings);
        true
    }

    pub fn go_back(&mut self) -> bool {
        self.inspector.dismiss_reset_confirmation() || self.close_contextual_settings()
    }

    pub fn left_sidebar_visible(&self) -> bool {
        self.has_settings_target() || self.drawing_sidebar_visible
    }

    fn remove_ticker(&mut self, ticker_info: TickerInfo) -> bool {
        if ticker_info == self.data.base_ticker() || !self.data.remove_ticker(ticker_info) {
            return false;
        }

        let was_multi_source = self.indicators.composition.primary_uses_multi_source();
        self.fetch.remove_ticker(ticker_info);
        let selected_tickers = self.data.selected_tickers();
        self.indicators
            .composition
            .sync_comparison_sources(self.data.base_ticker(), &selected_tickers);
        if was_multi_source
            && !self.indicators.composition.primary_uses_multi_source()
            && self
                .indicators
                .composition
                .restore_primary_scale_after_comparisons()
        {
            self.viewport.primary.reset();
        }

        self.indicators.mark_for_candle_ticker(
            &self.data,
            ticker_info,
            IndicatorRebuildReason::IndicatorStructureChanged,
        );
        if self
            .scanner_zone_highlight
            .as_ref()
            .is_some_and(|highlight| highlight.instrument == ticker_info.instrument_id())
        {
            self.scanner_zone_highlight = None;
        }
        true
    }

    fn indicator_presentation_context(&self) -> IndicatorPresentationContext {
        self.indicators.presentation_context()
    }

    fn indicator_history_requirement(
        &self,
        active_indicators: &[IndicatorInstanceId],
        visible_points: u64,
    ) -> persisted::IndicatorHistoryRequirement {
        let reference_time = match self.basis {
            Basis::Time(timeframe) => visible_window(
                self.data.series(),
                self.viewport.horizontal_world.offset(),
                timeframe,
                visible_points,
            )
            .map(|(start, _)| start)
            .unwrap_or_else(UnixMs::now),
            Basis::Tick(_) | Basis::Bar(_) => UnixMs::now(),
        };
        self.indicators
            .history_requirement(active_indicators, self.basis, reference_time)
    }

    fn recalculate_indicators(&mut self) -> bool {
        if self.analytics_paused {
            return false;
        }
        let trade_data_enabled = self.trade_data_enabled();
        let changed = self
            .indicators
            .recalculate(&mut self.data, &self.fetch, trade_data_enabled);
        if changed {
            self.indicator_evaluations = self.indicator_evaluations.saturating_add(1);
            self.refresh_indicator_presentation();
            self.render_invalidation.invalidate();
        }
        changed
    }

    fn preview_clean_indicators(&mut self) -> bool {
        if self.analytics_paused {
            return false;
        }
        let trade_data_enabled = self.trade_data_enabled();
        let changed = self
            .indicators
            .preview_clean(&mut self.data, trade_data_enabled);
        if changed {
            self.indicator_evaluations = self.indicator_evaluations.saturating_add(1);
            self.refresh_indicator_presentation();
            self.render_invalidation.invalidate();
        }
        changed
    }

    fn reconcile_indicator_layout(&mut self, rebuild_all: bool) {
        let selected_tickers = self.data.selected_tickers();
        self.indicators
            .composition
            .sync_comparison_sources(self.data.base_ticker(), &selected_tickers);
        let _ = self.indicators.reconcile_attached_indicator_placements();
        let active_indicators = self.indicators.selected_indicators();
        self.configure_indicator_runtimes(&active_indicators, rebuild_all);
        self.studies
            .configure_caches(self.basis, &mut self.data, &mut self.fetch);
    }

    fn configure_indicator_runtimes(
        &mut self,
        active_indicators: &[IndicatorInstanceId],
        rebuild_all: bool,
    ) {
        let changed_indicator_ids = self
            .data
            .configure_indicators(&self.indicators.instances, active_indicators);
        self.indicators.retain_dirty_for(active_indicators);
        if rebuild_all {
            self.indicators
                .mark_rebuild_pending(IndicatorRebuildReason::IndicatorStructureChanged);
        }
        for id in changed_indicator_ids {
            let reason = self
                .indicators
                .rebuild_reason(id)
                .unwrap_or(IndicatorRebuildReason::IndicatorStructureChanged);
            self.indicators
                .mark_with_dependents(&self.data, &[id], reason);
        }
    }

    fn refresh_indicator_presentation(&mut self) {
        let trade_data_enabled = self.trade_data_enabled();
        self.indicators
            .refresh_presentation(&self.data, self.basis, trade_data_enabled);
    }

    fn reconcile_settings_target(&mut self) {
        let was_open = self.has_settings_target();
        self.with_settings_context(|inspector, context| {
            inspector.reconcile_missing_target(context)
        });
        if was_open && !self.has_settings_target() {
            self.flush_settings_update();
            self.render_invalidation.invalidate();
        }
    }

    fn settings_view_context(&self) -> SettingsContext<'_> {
        SettingsContext {
            basis: self.basis,
            options: &self.options,
            data: &self.data,
            indicators: &self.indicators,
            studies: &self.studies,
            trade_data_enabled: self.trade_data_enabled(),
        }
    }

    fn with_settings_context<R>(
        &mut self,
        update: impl for<'a> FnOnce(&mut InspectorState, &SettingsContext<'a>) -> R,
    ) -> R {
        let trade_data_enabled = self.trade_data_enabled();
        let context = SettingsContext::new(
            self.basis,
            &self.options,
            &self.data,
            &self.indicators,
            &self.studies,
            trade_data_enabled,
        );
        update(&mut self.inspector, &context)
    }

    pub fn handle_escape(&mut self) -> bool {
        if self.go_back() {
            return true;
        }

        let update = self.drawings.handle_escape();
        if matches!(update, DrawingUpdate::None) {
            return false;
        }

        self.apply_drawing_update(update);
        true
    }

    fn reconcile_data_requirements(&mut self, previous: DataRequirements) {
        let current = self.data_requirements();
        if previous.trades != current.trades {
            self.indicators.mark_for_inputs(
                &self.data,
                &[
                    IndicatorInputSource::Trades,
                    IndicatorInputSource::DirectionalVolume,
                ],
                IndicatorRebuildReason::TradeDataModeChanged,
            );
        }
        if previous.trades && !current.trades {
            self.fetch.clear_pending_trade_requests();
        }
        if !current.open_interest {
            self.fetch.clear_open_interest_requests();
        }
    }

    fn sync_tick_drawing_sequence(&mut self) {
        let sequence_id = if self.basis.is_time() {
            None
        } else {
            self.data
                .base_series()
                .map(|series| series.trade_sequence_id())
        };
        if self.drawings.tools.sync_tick_sequence(sequence_id) {
            self.drawings.clear_history();
        }
    }

    pub(super) fn redraw_data_if_due(&mut self, now: Instant) {
        let revision = self.render_invalidation.revision();
        self.render_invalidation.flush_data_redraw_if_due(now);
        if self.render_invalidation.revision() != revision {
            self.prepare_visible_trade_profile();
        }
    }

    fn prepare_visible_trade_profile(&mut self) {
        if !self.studies.active().any(|study| {
            study.visible()
                && study.source() == data::chart::kline::StudyDataSource::Trades
                && study.volume_profile_schedule()
                    == Some(data::chart::kline::VolumeProfileSchedule::VisibleRange)
        }) {
            return;
        }
        let (Basis::Time(_), Some(width)) = (self.basis, self.viewport.plot_width) else {
            return;
        };
        let Some(axis) = XAxis::for_series(self.basis, self.data.series()) else {
            return;
        };
        let Some(data_bounds) = axis.data_bounds(self.data.series()) else {
            return;
        };
        let (left, right, _) = self
            .viewport
            .horizontal_world
            .visible_window(data_bounds, width);
        if let (Some(earliest), Some(latest)) =
            (axis.time_from_unit(left), axis.time_from_unit(right))
        {
            self.data.prepare_trade_price_distribution(earliest, latest);
        }
    }

    fn request_fetch_action(&mut self, allow_trade: bool) -> Option<Vec<FetchSpec>> {
        let horizontal_offset = self.viewport.horizontal_world.offset();
        let visible_points = self.visible_points();
        let active_indicators = self.selected_indicators();
        let data_requirements = self.data_requirements();

        let history_requirement =
            self.indicator_history_requirement(&active_indicators, visible_points);
        let base_ticker = self.data.base_ticker();

        let input = FetchPlanInput {
            basis: self.basis,
            horizontal_offset,
            base_ticker,
            series: self.data.series(),
            open_interest_required: data_requirements.open_interest,
            trade_data_required: data_requirements.trades,
            trade_fetch_enabled: crate::connector::fetcher::is_trade_fetch_enabled(
                base_ticker.exchange(),
            ),
            visible_points,
            history_requirement,
            now: UnixMs::now(),
        };

        let mut batches = input.desired_fetch_batches();

        if allow_trade && let Some(range) = input.desired_trade_fetch_range(base_ticker) {
            batches.push(FetchBatch {
                range,
                tickers: vec![base_ticker],
            });
        }

        let window = match self.basis {
            Basis::Time(timeframe) => visible_window(
                self.data.series(),
                horizontal_offset,
                timeframe,
                visible_points,
            ),
            Basis::Tick(_) | Basis::Bar(_) => None,
        };
        let study_ranges = self.studies.fetch_ranges(
            self.basis,
            &self.data,
            window,
            UnixMs::now(),
            &mut self.fetch,
            &mut batches,
        );

        let mut requests = self.fetch.collect_requests(
            batches
                .into_iter()
                .map(|batch| (batch.range, batch.tickers)),
            self.basis,
        );

        requests.extend(self.fetch.collect_requests(study_ranges, self.basis));

        if requests.is_empty() {
            return None;
        }
        Some(requests)
    }

    fn visible_points(&self) -> u64 {
        let Some(plot_width) = self.viewport.plot_width else {
            return 2;
        };

        let spacing = self.viewport.horizontal_world.spacing();
        let autoscale_plot_width = plot_width + self.autoscale_plot_width_offset();
        let visible_units = (autoscale_plot_width / spacing).max(1.0).ceil() as u64;
        visible_units.saturating_add(1).max(2)
    }

    fn prune_stale_indicator_y_ranges(&mut self) {
        let composition = &self.indicators.composition;
        self.viewport
            .indicator_y_ranges
            .retain(|panel_id| composition.panel(panel_id).is_some());
    }

    fn set_basis(&mut self, basis: Basis) {
        self.drawings.finish_pending_edit();
        let previous_basis = self.basis;
        let basis_changed = previous_basis != basis;
        if basis_changed {
            self.drawings.clear_history();
        }
        self.drawings.tools.set_basis(basis);
        self.analysis.history_changed();
        // Tick bars anchor drawings by trade position and the other trade-built
        // bars by bar index, so anchors do not carry across those.
        if basis_changed
            && (matches!(previous_basis, Basis::Bar(_)) || matches!(basis, Basis::Bar(_)))
        {
            self.drawings.tools.clear_tick_drawings();
        }
        if !basis.is_time() {
            let base_ticker = self.data.base_ticker();
            let secondary_tickers = self
                .data
                .selected_tickers()
                .into_iter()
                .filter(|ticker| *ticker != base_ticker)
                .collect::<Vec<_>>();
            for ticker in secondary_tickers {
                self.remove_ticker(ticker);
            }
        }
        let preserve_raw_trades = matches!(
            (previous_basis, basis),
            (Basis::Time(_), Basis::Time(_))
                | (
                    Basis::Tick(_) | Basis::Bar(_),
                    Basis::Tick(_) | Basis::Bar(_)
                )
        );
        self.basis = basis;
        self.studies.set_basis(basis);
        self.liquidity = None;
        self.sync_liquidity_layer();

        self.data.reset_for_basis(self.basis, preserve_raw_trades);
        self.sync_tick_drawing_sequence();
        self.indicators
            .mark_rebuild_pending(IndicatorRebuildReason::BasisChanged);
        if basis_changed {
            self.fetch.reset_for_basis_change();
        } else {
            let selected_tickers = self.data.selected_tickers();
            self.fetch.rebuild_handlers(&selected_tickers);
        }
    }

    fn undo_edit(&mut self) -> Option<Action> {
        if self.drawings.undo() {
            self.render_invalidation.invalidate();
        }
        None
    }

    fn redo_edit(&mut self) -> Option<Action> {
        if self.drawings.redo() {
            self.render_invalidation.invalidate();
        }
        None
    }

    fn close_panel_at_index(&mut self, index: usize) -> bool {
        self.drawings.finish_pending_edit();
        let previous_requirements = self.data_requirements();

        let Some(panel) = self.indicators.composition.panels.get(index) else {
            return false;
        };
        if panel.id.is_main() {
            return false;
        }

        let panel_id = panel.id;
        let indicator_ids = panel
            .layers
            .iter()
            .filter_map(|layer| layer.source.indicator_output())
            .map(|output| output.instance_id)
            .fold(Vec::new(), |mut ids, id| {
                if !ids.contains(&id) {
                    ids.push(id);
                }
                ids
            });
        let before_drawings = self.drawings.tools.edit_state();

        let _ = self.drawings.tools.prune_panel_drawings(panel_id);

        let mut indicator_removed = false;
        for id in indicator_ids {
            indicator_removed |= self.indicators.remove_indicator_instance(id);
        }
        let panel_removed = self.indicators.composition.panel(panel_id).is_some()
            && self.indicators.composition.remove_panel(panel_id);
        let changed = indicator_removed || panel_removed;

        if !changed {
            self.drawings.tools.restore_edit_state(before_drawings);
            return false;
        }

        self.reconcile_data_requirements(previous_requirements);
        let _ = self.viewport.indicator_y_ranges.reset(panel_id);
        self.drawings.clear_history();
        self.request_settings_update(UpdatePolicy::ImmediateReconfigure);
        true
    }

    fn apply_browser_action(&mut self, command: ChartCommand) -> Option<Action> {
        match self.apply_command(command) {
            Some(ChartAction::RequestFetch(fetch)) => Some(Action::RequestFetch(fetch)),
            _ => None,
        }
    }

    fn apply_inspector_effect(&mut self, effect: InspectorEffect) -> Option<Action> {
        match effect {
            InspectorEffect::None => None,
            InspectorEffect::Command(command) => match self.apply_command_inner(command) {
                Some(ChartAction::RequestFetch(fetch)) => Some(Action::RequestFetch(fetch)),
                _ => None,
            },
            InspectorEffect::StudyConfigurator(message) => {
                let command = self.studies.update_configurator(message)?;
                let _ = self.apply_command_inner(ChartCommand::Study(command));
                None
            }
            InspectorEffect::OpenUrl(url) => Some(Action::OpenUrl(url)),
        }
    }

    pub fn apply_fetch_update(&mut self, update: FetchUpdate) -> bool {
        match update {
            FetchUpdate::Failed(req_id) => self.fetch.mark_failed(req_id),
            FetchUpdate::TradeFetchNoData {
                ticker_info,
                req_id,
            } => self.fetch.mark_no_data(ticker_info, req_id),
            FetchUpdate::FetchHandle { req_id, handle } => self.fetch.set_handle(req_id, handle),
        }
    }

    pub fn apply_data(&mut self, update: DataUpdate<'_>) {
        if let Some(timeframe) = update.kline_timeframe()
            && self.basis != Basis::Time(timeframe)
        {
            if !self.analytics_paused {
                self.apply_study_kline_update(&update);
            }
            return;
        }

        if let DataUpdate::LiveTrades {
            ticker_info,
            trades,
        } = &update
            && **ticker_info == self.data.base_ticker()
            && let Some(layer) = self.liquidity.as_mut()
        {
            layer.ingest_trades(trades);
        }

        let trade_data_enabled = self.trade_data_enabled();
        let effect = update.apply(
            self.basis,
            &mut self.data,
            &mut self.fetch,
            &mut self.indicators,
            trade_data_enabled,
            self.analytics_paused,
        );
        self.sync_tick_drawing_sequence();
        match effect {
            DataUpdateEffect::Unchanged => {}
            DataUpdateEffect::HistoricalChanged => {
                self.render_invalidation.invalidate();
            }
            DataUpdateEffect::LiveChanged => {
                if !self.analytics_paused {
                    self.indicator_evaluations = self.indicator_evaluations.saturating_add(1);
                }
                self.render_invalidation.request_data_redraw();
                self.redraw_data_if_due(Instant::now());
            }
        }
        match effect {
            DataUpdateEffect::Unchanged => {}
            DataUpdateEffect::HistoricalChanged => self.analysis.history_changed(),
            DataUpdateEffect::LiveChanged => self.analysis.live_changed(),
        }
        if !self.analytics_paused {
            self.studies
                .apply_data_update(&update, &effect, self.data.base_ticker());
        }
        if !matches!(effect, DataUpdateEffect::Unchanged) {
            self.refresh_indicator_presentation();
            if !self.render_invalidation.data_redraw_pending {
                self.prepare_visible_trade_profile();
            }
            self.refresh_snapshot();
            self.maybe_fit_footprint_initial();
        }
    }

    fn apply_study_kline_update(&mut self, update: &DataUpdate<'_>) {
        let applied = match update {
            DataUpdate::LiveKline {
                timeframe,
                ticker_info,
                kline,
            } => self.studies.apply_live_kline(
                self.basis,
                &self.data,
                *timeframe,
                **ticker_info,
                kline,
            ),
            DataUpdate::HistoricalKlines {
                req_id,
                timeframe,
                ticker_info,
                klines,
                is_batches_done,
                has_data,
            } => {
                let is_study_request =
                    req_id.is_some_and(|req_id| self.fetch.is_profile_request(req_id));
                let applied = is_study_request
                    && self.studies.insert_historical_klines(
                        self.basis,
                        &self.data,
                        &mut self.fetch,
                        *req_id,
                        *timeframe,
                        *ticker_info,
                        klines,
                        *is_batches_done,
                        *has_data,
                    );
                if !applied {
                    log::warn!(
                        "Ignoring stale kline fetch for timeframe {:?}; chart basis = {:?}",
                        timeframe,
                        self.basis
                    );
                }
                applied
            }
            _ => false,
        };
        if applied {
            self.render_invalidation.request_data_redraw();
        }
    }

    pub fn apply_command(&mut self, command: ChartCommand) -> Option<ChartAction> {
        let action = self.apply_command_inner(command);
        self.reconcile_settings_target();
        self.prepare_visible_trade_profile();
        action
    }

    fn apply_command_inner(&mut self, command: ChartCommand) -> Option<ChartAction> {
        let mut request_fetch = false;
        let previous_requirements = self.data_requirements();
        let previous_panels = self
            .indicators
            .composition
            .panels
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();

        let policy = match command {
            ChartCommand::SetBasis(basis) => {
                self.set_basis(basis);
                Some(UpdatePolicy::ImmediateReconfigure)
            }
            ChartCommand::SetTradeDataEnabled(enabled) => self
                .apply_trade_data_enabled(enabled)
                .then_some(UpdatePolicy::ImmediateReconfigure),
            ChartCommand::SetLegendVisibility(visibility) => self
                .apply_legend_visibility(visibility)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetCandlestickConfig { config } => {
                let changed = self.options.candlestick != config;
                self.options.candlestick = config;
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::ResetCandlestickSettings => {
                let default_style = self.options.candlestick.with_default_style();
                let config_changed = self.options.candlestick != default_style;
                let mark_changed = self.indicators.composition.reset_primary_mark();
                let ticker_info = self.data.base_ticker();
                let series_changed = self.data.reset_series_style(ticker_info);
                self.options.candlestick = default_style;
                (config_changed || mark_changed || series_changed).then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetCandlestickMark { mark } => self
                .indicators
                .composition
                .set_primary_mark(mark)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetCandlestickVisible { visible } => {
                let changed = self.options.candlestick.visible != visible;
                self.options.candlestick = self.options.candlestick.with_visible(visible);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintVisible { visible } => {
                let changed = self.options.footprint.visible != visible;
                self.options.footprint = self.options.footprint.with_visible(visible);
                changed.then_some(UpdatePolicy::DeferredReconfigure)
            }
            ChartCommand::SetFootprintClusterKind { kind } => {
                let changed = self.options.footprint.cluster_kind != kind;
                self.options.footprint = self.options.footprint.with_cluster_kind(kind);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintClusterScaling { scaling } => {
                let changed = self.options.footprint.cluster_scaling != scaling;
                self.options.footprint = self.options.footprint.with_cluster_scaling(scaling);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintImbalanceConfig { config } => {
                let changed = self.options.footprint.imbalance != config;
                self.options.footprint = self.options.footprint.with_imbalance(config);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetFootprintPocConfig { config } => {
                let changed = self.options.footprint.poc != config;
                self.options.footprint = self.options.footprint.with_poc(config);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetOrderFlowSignalConfig { config } => {
                let changed = self.options.footprint.signals != config;
                self.options.footprint = self.options.footprint.with_signals(config);
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::ResetFootprintSettings => {
                let default_options = self.options.footprint.with_default_options();
                let changed = self.options.footprint != default_options;
                self.options.footprint = default_options;
                changed.then_some(UpdatePolicy::Redraw)
            }
            ChartCommand::SetTickMultiplier { multiplier } => {
                let changed = self.data.set_tick_multiplier(multiplier);
                self.sync_liquidity_layer();
                changed.then_some(UpdatePolicy::ImmediateReconfigure)
            }
            ChartCommand::AddIndicator(kind) => {
                let change = self.indicators.add_indicator(kind, self.basis, &self.data);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::AddIndicatorOnSource {
                kind,
                input_id,
                source,
            } => {
                let change = self
                    .indicators
                    .add_indicator_on_source(kind, input_id, source, self.basis, &self.data);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::RemoveIndicator(id) => {
                let change = self.indicators.remove_indicator(id);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::Indicator(command) => {
                let change = self.indicators.apply(command);
                let (policy, fetch) = change.apply(&mut self.indicators, &self.data);
                request_fetch = fetch;
                policy
            }
            ChartCommand::Study(command) => self.apply_study_command(command),
            ChartCommand::StudyInteraction(event) => {
                self.studies
                    .apply_interaction(event, self.basis, &self.data);
                Some(UpdatePolicy::Redraw)
            }
            ChartCommand::ToggleComparisonVisibility { ticker_info } => self
                .indicators
                .composition
                .toggle_comparison_visibility(ticker_info)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetSeriesColor { ticker_info, color } => self
                .data
                .set_series_color(ticker_info, color)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetSeriesLineWidth { ticker_info, width } => self
                .data
                .set_series_line_width(ticker_info, width)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::SetSeriesStrokeStyle {
                ticker_info,
                stroke_style,
            } => self
                .data
                .set_series_stroke_style(ticker_info, stroke_style)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::ResetSeriesSettings { ticker_info } => self
                .data
                .reset_series_style(ticker_info)
                .then_some(UpdatePolicy::Redraw),
            ChartCommand::AddTicker { ticker_info } => {
                let changed = ticker_info != self.data.base_ticker()
                    && self.data.add_ticker(ticker_info, self.basis);
                if changed {
                    self.fetch.add_ticker(ticker_info);
                    let selected_tickers = self.data.selected_tickers();
                    self.indicators
                        .composition
                        .sync_comparison_sources(self.data.base_ticker(), &selected_tickers);
                    self.indicators.mark_for_candle_ticker(
                        &self.data,
                        ticker_info,
                        IndicatorRebuildReason::IndicatorStructureChanged,
                    );
                }
                changed.then_some(UpdatePolicy::ImmediateReconfigure)
            }
            ChartCommand::RemoveTicker { ticker_info } => self
                .remove_ticker(ticker_info)
                .then_some(UpdatePolicy::ImmediateReconfigure),
        };

        self.reconcile_data_requirements(previous_requirements);
        let removed_panels = previous_panels
            .into_iter()
            .filter(|panel_id| self.indicators.composition.panel(*panel_id).is_none())
            .collect();
        self.prune_drawings_for_removed_panels(removed_panels);

        if let Some(policy) = policy {
            self.request_settings_update(policy);
            if policy != UpdatePolicy::ImmediateReconfigure {
                self.refresh_indicator_presentation();
            }
            if request_fetch && policy == UpdatePolicy::ImmediateReconfigure {
                return self
                    .request_fetch_action(false)
                    .map(ChartAction::RequestFetch);
            }
        }
        None
    }

    fn apply_drawing_update(&mut self, update: DrawingUpdate) {
        if update == DrawingUpdate::AtomicEdit {
            self.analysis.retain_drawings(
                self.drawings
                    .tools
                    .snapshot()
                    .entities
                    .iter()
                    .map(|drawing| drawing.id),
            );
        }
        if update.should_bump() {
            self.render_invalidation.invalidate();
        }
    }

    fn apply_trade_data_enabled(&mut self, enabled: bool) -> bool {
        if !enabled && self.trade_data_setting_lock_reason().is_some() {
            return false;
        }
        self.options.set_trade_data_requested(enabled, self.basis)
    }

    fn apply_legend_visibility(&mut self, visibility: LegendVisibility) -> bool {
        let changed = self.options.legend_visibility != visibility;
        self.options.legend_visibility = visibility;
        changed
    }

    fn apply_study_command(&mut self, command: StudyCommand) -> Option<UpdatePolicy> {
        let previous_ids = self
            .studies
            .active()
            .map(|study| study.id())
            .collect::<Vec<_>>();
        let change = self
            .studies
            .apply(command, self.basis, self.trade_data_enabled());
        self.sync_liquidity_layer();
        let policy = match change {
            StudyChange::Unchanged => return None,
            StudyChange::Visual => UpdatePolicy::Redraw,
            StudyChange::Reconfigure => UpdatePolicy::DeferredReconfigure,
        };
        Some(
            if previous_ids
                .into_iter()
                .eq(self.studies.active().map(|study| study.id()))
            {
                policy
            } else {
                UpdatePolicy::ImmediateReconfigure
            },
        )
    }

    fn apply_shared_settings(&mut self, settings: PreparedSettings) {
        self.settings_reconfigure_pending = false;
        let previous_requirements = self.data_requirements();
        self.indicators.instances = settings.instances;
        self.indicators.composition = settings.composition;

        self.viewport.primary_scale_inverted = settings.primary_scale_inverted;
        if let Some(style) = settings.primary_series_style {
            let ticker = self.data.base_ticker();
            let _ = self.data.set_series_color(ticker, style.color);
            let _ = self.data.set_series_line_width(ticker, style.line_width);
            let _ = self
                .data
                .set_series_stroke_style(ticker, style.stroke_style);
        }

        self.options = settings.options;
        self.studies.restore_snapshot(settings.studies);
        self.sync_liquidity_layer();

        self.reconcile_indicator_layout(true);
        self.sync_tick_drawing_sequence();
        self.prune_stale_indicator_y_ranges();
        self.reconcile_data_requirements(previous_requirements);
        self.viewport.arm_initial_fit_if_not_manual();
    }

    fn apply_persisted_config(&mut self, config: &persisted::Config) {
        let Ok(settings) = PreparedSettings::from_snapshot(&config.settings, self.basis) else {
            log::error!("Ignoring saved chart with an invalid panel composition");
            return;
        };

        self.selected_preset = config.selected_preset;
        self.drawings.clear_history();
        self.apply_shared_settings(settings);

        self.drawing_sidebar_visible = config.drawing_sidebar_visible;
        self.drawings.floating_toolbar =
            toolbar::FloatingToolbarState::from_position(config.floating_toolbar_position);
        self.drawings.tools =
            DrawingTools::from_parts(config.active_drawing_tool, config.drawings.clone());
        self.drawings.tools.set_basis(self.basis);

        for series_config in &config.series {
            if config.settings.primary_series_style.is_some()
                && series_config.ticker == self.data.base_ticker().ticker
            {
                continue;
            }
            let Some(index) = self
                .data
                .series()
                .iter()
                .position(|series| series.ticker_info.ticker == series_config.ticker)
            else {
                continue;
            };

            let series_color = series_config
                .accent
                .map(|accent| SeriesColor::theme(Some(accent), series_config.shade))
                .or_else(|| series_config.color.map(SeriesColor::Custom))
                .unwrap_or_else(|| SeriesColor::theme(None, series_config.shade));
            let Some(ticker_info) = self
                .data
                .series()
                .get(index)
                .map(|series| series.ticker_info)
            else {
                continue;
            };

            let _ = self.data.set_series_color(ticker_info, series_color);
            let _ = self
                .data
                .set_series_line_width(ticker_info, series_config.line_width);
            let _ = self
                .data
                .set_series_stroke_style(ticker_info, series_config.stroke_style);
        }

        self.indicators.allow_partial_rebuilds();
        self.refresh_indicator_presentation();
        self.render_invalidation.invalidate();
    }

    pub fn apply_settings_snapshot(
        &mut self,
        snapshot: &SettingsSnapshot,
    ) -> Option<Vec<FetchSpec>> {
        let settings = PreparedSettings::from_snapshot(snapshot, self.basis).ok()?;
        self.apply_prepared_settings(settings)
    }

    fn prune_drawings_for_removed_panels(&mut self, removed_panels: Vec<PanelId>) {
        if removed_panels.is_empty() {
            return;
        }

        for panel_id in removed_panels {
            self.drawings.tools.prune_panel_drawings(panel_id);
        }

        self.drawings.clear_history();
    }

    fn apply_prepared_settings(&mut self, settings: PreparedSettings) -> Option<Vec<FetchSpec>> {
        let previous_panels = self
            .indicators
            .composition
            .panels
            .iter()
            .map(|panel| panel.id)
            .collect::<Vec<_>>();
        let removed_panels = previous_panels
            .into_iter()
            .filter(|panel_id| settings.composition.panel(*panel_id).is_none())
            .collect();
        self.prune_drawings_for_removed_panels(removed_panels);

        self.apply_shared_settings(settings);
        let selected_tickers = self.data.selected_tickers();
        self.fetch.rebuild_handlers(&selected_tickers);
        self.refresh_indicator_presentation();
        self.reconcile_settings_target();
        self.render_invalidation.invalidate();

        self.request_fetch_action(false)
    }

    pub fn trade_data_enabled(&self) -> bool {
        self.data_requirements().trades
    }

    fn trade_data_setting_lock_reason(&self) -> Option<&'static str> {
        if !self.basis.is_time() {
            return Some("Trade data is required for trade-built charts");
        }

        self.consumer_data_requirements()
            .trades
            .then_some("Trade data is required by an active indicator or study")
    }

    fn consumer_data_requirements(&self) -> DataRequirements {
        let mut requirements = self
            .indicators
            .data_requirements(self.basis, self.data.base_ticker());
        requirements.trades |= !self.basis.is_time()
            || self.studies.requires_trade_data()
            || self.liquidity_marks_need_trades();
        requirements
    }

    /// Walls and icebergs are measured from live trades, which the heatmap does not need.
    fn liquidity_marks_need_trades(&self) -> bool {
        self.liquidity_settings()
            .is_some_and(|config| config.show_walls || config.show_icebergs)
    }

    fn data_requirements(&self) -> DataRequirements {
        let mut requirements = self.consumer_data_requirements();
        requirements.trades |= self.options.trade_data_requested || self.options.footprint.visible;
        requirements
    }

    pub fn preset_settings(&self) -> SettingsSnapshot {
        self.settings_snapshot().preset_settings()
    }

    pub fn preset_modified(&self, settings: &SettingsSnapshot) -> bool {
        let Ok(applied) = PreparedSettings::from_snapshot(settings, self.basis) else {
            return true;
        };
        let mut applied = applied.settings_snapshot().preset_settings();
        applied.primary_series_style = applied
            .primary_series_style
            .or_else(|| self.primary_series_style());
        self.preset_settings() != applied
    }

    fn prepare_preset_settings(
        &self,
        settings: &SettingsSnapshot,
    ) -> Result<PreparedSettings, String> {
        let missing = settings
            .indicator_instances
            .iter()
            .filter(|instance| !instance.kind.is_registered())
            .map(|instance| instance.kind.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        if !missing.is_empty() {
            return Err(format!(
                "Install these indicators before applying: {}",
                missing.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }

        let prepared =
            PreparedSettings::from_snapshot(&settings.clone().normalized_preset(), self.basis)
                .map_err(|_| "This preset must have exactly one price panel.".to_string())?;
        let active = prepared.composition.selected_indicators();
        if prepared.instances.instances().len() != settings.indicator_instances.len() {
            return Err(
                "This preset contains invalid or duplicate indicator configurations.".into(),
            );
        }
        for instance in prepared.instances.instances() {
            for input in instance.source_bindings.keys() {
                prepared
                    .instances
                    .validate_source_binding(&active, instance.id, input)
                    .map_err(|error| format!("{}: {error}", instance.kind))?;
            }
        }

        Ok(prepared)
    }

    pub fn apply_preset(
        &mut self,
        id: uuid::Uuid,
        settings: &SettingsSnapshot,
    ) -> Result<Option<Action>, String> {
        let mut prepared = self.prepare_preset_settings(settings)?;
        prepared
            .composition
            .copy_comparison_layers_from(&self.indicators.composition);
        prepared.studies.edits = self.studies.snapshot().edits;
        self.selected_preset = Some(id);
        Ok(self
            .apply_prepared_settings(prepared)
            .map(Action::RequestFetch))
    }

    fn primary_series_style(&self) -> Option<persisted::PrimarySeriesStyle> {
        self.data
            .base_series()
            .map(|series| persisted::PrimarySeriesStyle {
                color: series.color(),
                line_width: series.line_width(),
                stroke_style: series.stroke_style(),
            })
    }

    pub fn settings_snapshot(&self) -> SettingsSnapshot {
        let studies = self.studies.snapshot();
        SettingsSnapshot {
            primary_scale_inverted: self.viewport.primary_scale_inverted,
            primary_series_style: self.primary_series_style(),
            options: self.options,
            panels: self
                .indicators
                .composition
                .panels
                .iter()
                .map(persisted::panel_config_from_spec)
                .collect(),
            splits: self.indicators.composition.splits.clone(),
            active_studies: studies.active,
            study_configs: studies.configs,
            tpo_profile_edits: studies.edits,
            indicator_instances: self.indicators.instances.instances().to_vec(),
        }
    }

    pub fn desired_streams(&self) -> Vec<StreamKind> {
        match self.basis {
            Basis::Time(timeframe) => {
                let mut streams = Vec::new();

                if self.data_requirements().trades {
                    streams.push(StreamKind::Trades {
                        ticker_info: self.data.base_ticker(),
                    });
                }
                streams.extend(self.data.selected_tickers().into_iter().map(|ticker_info| {
                    StreamKind::Kline {
                        ticker_info,
                        timeframe,
                    }
                }));

                streams.extend(self.studies.additional_streams(self.basis, &self.data));
                if self.liquidity_settings().is_some() {
                    let ticker_info = self.data.base_ticker();
                    // Same setup as a new ladder, so both share one depth subscription.
                    let ladder = data::layout::pane::PaneSetup::new(
                        data::layout::pane::ContentKind::Ladder,
                        ticker_info,
                        None,
                        None,
                        None,
                    );
                    streams.push(StreamKind::Depth {
                        ticker_info,
                        depth_aggr: ladder.depth_aggr,
                        push_freq: ladder.push_freq,
                    });
                }
                streams
            }
            Basis::Tick(_) | Basis::Bar(_) => vec![StreamKind::Trades {
                ticker_info: self.data.base_ticker(),
            }],
        }
    }

    pub fn serializable_config(&self) -> persisted::Config {
        persisted::Config {
            selected_preset: self.selected_preset,
            settings: self.settings_snapshot(),
            drawings: self.drawings.tools.time_drawings().to_vec(),
            active_drawing_tool: self.drawings.tools.active_tool(),
            floating_toolbar_position: self.drawings.floating_toolbar.position,
            drawing_sidebar_visible: self.drawing_sidebar_visible,
            series: self
                .data
                .series()
                .iter()
                .filter(|series| series.ticker_info != self.data.base_ticker())
                .map(|series| {
                    let color = series.color();
                    persisted::SeriesConfig {
                        ticker: series.ticker_info.ticker,
                        color: match color {
                            SeriesColor::Custom(color) => Some(color),
                            SeriesColor::Theme(_) => None,
                        },
                        accent: color.accent_value(),
                        shade: color
                            .theme_color()
                            .map_or(data::config::theme::ThemeColorShade::Base, |color| {
                                color.shade
                            }),
                        line_width: series.line_width(),
                        stroke_style: series.stroke_style(),
                    }
                })
                .collect(),
        }
    }
}

impl From<KlineWidgetEvent> for Message {
    fn from(event: KlineWidgetEvent) -> Self {
        Self::Chart(event)
    }
}

struct RenderInvalidation {
    revision: u64,
    last_invalidated_at: Instant,
    data_redraw_pending: bool,
}

impl RenderInvalidation {
    fn new() -> Self {
        Self {
            revision: 0,
            last_invalidated_at: Instant::now(),
            data_redraw_pending: false,
        }
    }

    fn revision(&self) -> u64 {
        self.revision
    }

    fn invalidate(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.last_invalidated_at = Instant::now();
        self.data_redraw_pending = false;
    }

    fn request_data_redraw(&mut self) {
        self.data_redraw_pending = true;
    }

    fn flush_data_redraw_if_due(&mut self, now: Instant) {
        if self.data_redraw_pending
            && now.saturating_duration_since(self.last_invalidated_at)
                >= MIN_FULL_CACHE_REFRESH_INTERVAL
        {
            self.invalidate();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DataRequirements {
    trades: bool,
    open_interest: bool,
}

pub enum ChartCommand {
    SetBasis(Basis),
    SetTradeDataEnabled(bool),
    SetLegendVisibility(LegendVisibility),

    SetCandlestickConfig {
        config: CandlestickConfig,
    },
    ResetCandlestickSettings,
    SetCandlestickMark {
        mark: MarkKind,
    },
    SetCandlestickVisible {
        visible: bool,
    },

    SetFootprintVisible {
        visible: bool,
    },
    SetFootprintClusterKind {
        kind: ClusterKind,
    },
    SetFootprintClusterScaling {
        scaling: ClusterScaling,
    },
    SetFootprintImbalanceConfig {
        config: FootprintImbalanceConfig,
    },
    SetFootprintPocConfig {
        config: FootprintPocConfig,
    },
    SetOrderFlowSignalConfig {
        config: data::chart::kline::OrderFlowSignalConfig,
    },
    ResetFootprintSettings,
    SetTickMultiplier {
        multiplier: TickMultiplier,
    },

    AddIndicator(IndicatorId),
    AddIndicatorOnSource {
        kind: IndicatorId,
        input_id: String,
        source: IndicatorOutputRef,
    },
    RemoveIndicator(IndicatorInstanceId),
    Indicator(IndicatorCommand),
    Study(StudyCommand),
    StudyInteraction(StudyObjectEvent),

    ToggleComparisonVisibility {
        ticker_info: TickerInfo,
    },
    SetSeriesColor {
        ticker_info: TickerInfo,
        color: SeriesColor,
    },
    SetSeriesLineWidth {
        ticker_info: TickerInfo,
        width: u8,
    },
    SetSeriesStrokeStyle {
        ticker_info: TickerInfo,
        stroke_style: LineStrokeStyle,
    },
    ResetSeriesSettings {
        ticker_info: TickerInfo,
    },
    AddTicker {
        ticker_info: TickerInfo,
    },
    RemoveTicker {
        ticker_info: TickerInfo,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdatePolicy {
    Redraw,
    DeferredReconfigure,
    ImmediateReconfigure,
}

impl ChartCommand {
    fn indicator_input(command: IndicatorInputCommand) -> Self {
        Self::Indicator(IndicatorCommand::InputChanged(command))
    }

    fn indicator_style(command: IndicatorStyleCommand) -> Self {
        Self::Indicator(IndicatorCommand::StyleChanged(command))
    }
}

#[cfg(test)]
mod tests {
    use super::viewport::FootprintStatus;
    use super::*;
    use crate::screen::dashboard::demo::demo_ticker;
    use crate::screen::dashboard::preset::orderflow_kline_config;
    use data::aggr::TickCount;
    use exchange::Timeframe;

    fn liquidity_study(visible: bool, opacity_percent: u8, range_bps: u16) -> KlineStudy {
        KlineStudy::Liquidity {
            visible,
            opacity_percent,
            range_bps,
            contrast: data::chart::kline::HeatContrast::Auto,
            show_walls: true,
            show_icebergs: true,
            wall_multiple: 5,
        }
    }

    fn study_command(chart: &mut KlineChart, command: StudyCommand) {
        let _ = chart.apply_command(ChartCommand::Study(command));
    }

    /// A fine tick, so a 1% range and a 5% range land on different row steps.
    fn fine_tick_ticker() -> exchange::TickerInfo {
        exchange::TickerInfo::new(
            exchange::Ticker::new("BTCUSDT", exchange::adapter::Exchange::BinanceLinear),
            0.0001,
            0.001,
            None,
        )
    }

    fn liquidity_book(mid: f64) -> exchange::depth::Depth {
        exchange::depth::Depth {
            bids: [(Price::from_f64(mid - 0.01), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(mid + 0.01), Qty::from_f64(3.0))]
                .into_iter()
                .collect(),
        }
    }

    /// Feeds books five seconds apart from `start_ms`, which stay inside the live hold limit.
    fn feed_liquidity(chart: &mut KlineChart, books: u64, first_seq: u64, start_ms: u64) {
        for i in 0..books {
            let meta = liquidity::BookMeta {
                coverage: exchange::UpdateCoverage::Complete,
                sequence: Some(first_seq + i),
                prev_sequence: (i > 0 || first_seq > 1).then(|| first_seq + i - 1),
            };
            let outcome = chart
                .ingest_liquidity_book(
                    &liquidity_book(100.0),
                    UnixMs::new(start_ms + i * 5_000),
                    meta,
                )
                .expect("liquidity layer");
            assert!(outcome.accepted, "book {i}");
        }
    }

    fn depth_streams(chart: &KlineChart) -> usize {
        chart
            .desired_streams()
            .iter()
            .filter(|stream| matches!(stream, StreamKind::Depth { .. }))
            .count()
    }

    #[test]
    fn liquidity_depth_is_wanted_once_on_a_time_chart_while_the_study_is_on() {
        let ticker = fine_tick_ticker();
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        assert_eq!(depth_streams(&chart), 0);

        study_command(
            &mut chart,
            StudyCommand::Toggle(liquidity_study(true, 55, 100)),
        );
        assert_eq!(depth_streams(&chart), 1);
        // A hidden study still collects, so its depth stays wanted.
        study_command(
            &mut chart,
            StudyCommand::ToggleVisibility(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert_eq!(depth_streams(&chart), 1);
        study_command(
            &mut chart,
            StudyCommand::Remove(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert_eq!(depth_streams(&chart), 0);

        let mut tick_chart = KlineChart::new(Basis::Tick(TickCount(50)), &[ticker]);
        study_command(
            &mut tick_chart,
            StudyCommand::Toggle(liquidity_study(true, 55, 100)),
        );
        assert_eq!(depth_streams(&tick_chart), 0);
        assert!(!tick_chart.has_liquidity_layer());
    }

    #[test]
    fn liquidity_layer_lives_with_the_study_and_hidden_still_collects() {
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[fine_tick_ticker()]);
        assert!(!chart.has_liquidity_layer());

        study_command(
            &mut chart,
            StudyCommand::Toggle(liquidity_study(true, 55, 100)),
        );
        assert!(chart.has_liquidity_layer());
        assert!(chart.liquidity_paint().is_some());
        feed_liquidity(&mut chart, 30, 1, 0);
        let shown = chart.liquidity_column_count().expect("layer");
        assert!(shown >= 2, "columns {shown}");

        // Hidden: nothing is painted, but books keep arriving into the grid.
        study_command(
            &mut chart,
            StudyCommand::ToggleVisibility(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert!(chart.liquidity_paint().is_none());
        feed_liquidity(&mut chart, 30, 31, 150_000);
        assert!(chart.liquidity_column_count().expect("layer") > shown);

        // Removing the study drops the layer, and later books go nowhere.
        study_command(
            &mut chart,
            StudyCommand::Remove(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert!(!chart.has_liquidity_layer());
        assert!(
            chart
                .ingest_liquidity_book(
                    &liquidity_book(100.0),
                    UnixMs::new(400_000),
                    liquidity::BookMeta {
                        coverage: exchange::UpdateCoverage::Snapshot,
                        sequence: Some(99),
                        prev_sequence: None,
                    },
                )
                .is_none()
        );
    }

    #[test]
    fn liquidity_range_and_look_changes_keep_the_data_only_when_the_step_holds() {
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[fine_tick_ticker()]);
        study_command(
            &mut chart,
            StudyCommand::Toggle(liquidity_study(true, 55, 100)),
        );
        feed_liquidity(&mut chart, 30, 1, 0);
        let columns = chart.liquidity_column_count().expect("layer");
        assert!(columns >= 2);

        // Opacity and contrast only change the drawing.
        study_command(
            &mut chart,
            StudyCommand::Set(vec![liquidity_study(true, 80, 100)]),
        );
        assert_eq!(chart.liquidity_column_count(), Some(columns));

        // A 1% to 1.1% range keeps the row step, so the columns stay.
        study_command(
            &mut chart,
            StudyCommand::Set(vec![liquidity_study(true, 80, 110)]),
        );
        assert_eq!(chart.liquidity_column_count(), Some(columns));

        // A 5% range needs a coarser row step, so the old columns are dropped.
        study_command(
            &mut chart,
            StudyCommand::Set(vec![liquidity_study(true, 80, 500)]),
        );
        assert_eq!(chart.liquidity_column_count(), Some(0));
    }

    fn study_with_boxes(visible: bool, walls: bool, icebergs: bool) -> KlineStudy {
        KlineStudy::Liquidity {
            visible,
            opacity_percent: 55,
            range_bps: 100,
            contrast: data::chart::kline::HeatContrast::Auto,
            show_walls: walls,
            show_icebergs: icebergs,
            wall_multiple: 5,
        }
    }

    /// A time chart with no trade data: the default footprint asks for trades.
    fn heatmap_chart() -> KlineChart {
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[fine_tick_ticker()]);
        let _ = chart.apply_command(ChartCommand::SetTradeDataEnabled(false));
        chart
    }

    fn trades_streams(chart: &KlineChart) -> usize {
        chart
            .desired_streams()
            .iter()
            .filter(|stream| matches!(stream, StreamKind::Trades { .. }))
            .count()
    }

    fn fine_cents(cents: i64) -> Price {
        Price::from_f64(cents as f64 / 100.0)
    }

    /// Ten bids of one lot from 99.90 and ten asks of one lot from 100.01,
    /// with `lots` on the bid at `wall_cents`.
    fn wall_book(wall_cents: i64, lots: f64) -> Depth {
        let mut bids: std::collections::BTreeMap<Price, Qty> = (9_990..=9_999)
            .map(|cents| (fine_cents(cents), Qty::from_f64(1.0)))
            .collect();
        bids.insert(fine_cents(wall_cents), Qty::from_f64(lots));
        let asks = (10_001..=10_010)
            .map(|cents| (fine_cents(cents), Qty::from_f64(1.0)))
            .collect();
        Depth { bids, asks }
    }

    /// One live book every five seconds from `first` to `first + count`, the
    /// wall at 20 lots.
    fn feed_wall(chart: &mut KlineChart, wall_cents: i64, first: u64, count: u64) {
        for i in first..first + count {
            feed_book(
                chart,
                wall_cents,
                20.0,
                i * 5_000,
                i + 1,
                (i > 0).then_some(i),
            );
        }
    }

    fn feed_book(
        chart: &mut KlineChart,
        wall_cents: i64,
        lots: f64,
        at: u64,
        seq: u64,
        prev: Option<u64>,
    ) -> liquidity::BookOutcome {
        chart
            .ingest_liquidity_book(
                &wall_book(wall_cents, lots),
                UnixMs::new(at),
                liquidity::BookMeta {
                    coverage: exchange::UpdateCoverage::Complete,
                    sequence: Some(seq),
                    prev_sequence: prev,
                },
            )
            .expect("liquidity layer")
    }

    /// A time chart whose 99.95 bid has stood since 5 s, and was listed by
    /// the time of 20 s. Live books refresh the record at most once a second,
    /// so the second pass waits out one redraw tick.
    fn wall_chart(wall_cents: i64) -> KlineChart {
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[fine_tick_ticker()]);
        study_command(
            &mut chart,
            StudyCommand::Toggle(study_with_boxes(true, true, true)),
        );
        feed_wall(&mut chart, wall_cents, 0, 4);
        std::thread::sleep(std::time::Duration::from_millis(1_050));
        feed_wall(&mut chart, wall_cents, 4, 1);
        chart
    }

    fn marks_of(chart: &KlineChart) -> Vec<data::chart::kline::LiquidityMark> {
        chart
            .liquidity
            .as_ref()
            .and_then(|layer| layer.marks())
            .map(|marks| marks.marks().copied().collect())
            .unwrap_or_default()
    }

    fn mark_of(chart: &KlineChart, cents: i64) -> data::chart::kline::LiquidityMark {
        *marks_of(chart)
            .iter()
            .find(|mark| mark.is_bid && mark.price == fine_cents(cents))
            .expect("mark at price")
    }

    fn traded_of(mark: data::chart::kline::LiquidityMark) -> Qty {
        match mark.kind {
            data::chart::kline::LiquidityMarkKind::Wall { traded, .. } => traded,
            other => panic!("not a wall: {other:?}"),
        }
    }

    fn unknown_ranges(chart: &KlineChart, to_ms: u64) -> Vec<data::chart::kline::UnknownRange> {
        let query = data::chart::kline::LiquidityQuery {
            from: UnixMs::new(0),
            to: UnixMs::new(to_ms),
            low: Price::from_f64(0.0),
            high: Price::from_f64(1_000.0),
            min_column_ms: 0,
            min_row_steps: 1,
            contrast: data::chart::kline::HeatContrast::Linear,
        };
        chart
            .liquidity
            .as_ref()
            .expect("liquidity layer")
            .view(query)
            .unknown
            .clone()
    }

    fn sell_trade(at: u64, cents: i64, lots: f64) -> exchange::Trade {
        exchange::Trade::native(
            UnixMs::new(at),
            true,
            fine_cents(cents),
            Qty::from_f64(lots),
        )
    }

    #[test]
    fn liquidity_marks_want_trades_only_while_a_wall_or_iceberg_box_is_on() {
        let mut chart = heatmap_chart();
        assert!(!chart.trade_data_enabled());
        assert_eq!(trades_streams(&chart), 0);

        study_command(
            &mut chart,
            StudyCommand::Toggle(study_with_boxes(true, true, true)),
        );
        assert!(chart.trade_data_enabled());
        assert_eq!(trades_streams(&chart), 1);
        assert_eq!(depth_streams(&chart), 1);
        assert_eq!(
            chart.trade_data_setting_lock_reason(),
            Some("Trade data is required by an active indicator or study")
        );

        // Either box alone keeps the trades.
        for (walls, icebergs) in [(true, false), (false, true)] {
            study_command(
                &mut chart,
                StudyCommand::Set(vec![study_with_boxes(true, walls, icebergs)]),
            );
            assert!(
                chart.trade_data_enabled(),
                "walls {walls} icebergs {icebergs}"
            );
            assert_eq!(trades_streams(&chart), 1);
        }

        // Both off: a heatmap only, with no trades asked for.
        study_command(
            &mut chart,
            StudyCommand::Set(vec![study_with_boxes(true, false, false)]),
        );
        assert!(!chart.trade_data_enabled());
        assert_eq!(trades_streams(&chart), 0);
        assert_eq!(depth_streams(&chart), 1);
        assert_eq!(chart.trade_data_setting_lock_reason(), None);

        // A hidden study is still collecting, so its boxes still want trades.
        study_command(
            &mut chart,
            StudyCommand::Set(vec![study_with_boxes(true, true, true)]),
        );
        study_command(
            &mut chart,
            StudyCommand::ToggleVisibility(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert!(chart.trade_data_enabled());
        assert_eq!(trades_streams(&chart), 1);

        study_command(
            &mut chart,
            StudyCommand::Remove(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert!(!chart.trade_data_enabled());
        assert_eq!(trades_streams(&chart), 0);
    }

    #[test]
    fn a_tick_chart_gets_nothing_from_the_liquidity_study() {
        let mut chart = KlineChart::new(Basis::Tick(TickCount(50)), &[fine_tick_ticker()]);
        study_command(
            &mut chart,
            StudyCommand::Toggle(study_with_boxes(true, true, true)),
        );
        assert!(!chart.liquidity_marks_need_trades());
        assert!(chart.liquidity_marks_object().is_none());
        // The tick basis reads trades by itself: one stream, and no depth.
        assert_eq!(trades_streams(&chart), 1);
        assert_eq!(depth_streams(&chart), 0);
    }

    #[test]
    fn walls_and_a_trades_study_share_one_trades_stream() {
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[fine_tick_ticker()]);
        let big_trades: KlineStudy =
            serde_json::from_str(r#"{"BigTrades":{}}"#).expect("default big trades study");
        study_command(&mut chart, StudyCommand::Toggle(big_trades));
        assert_eq!(trades_streams(&chart), 1);

        study_command(
            &mut chart,
            StudyCommand::Toggle(study_with_boxes(true, true, true)),
        );
        assert_eq!(trades_streams(&chart), 1);
        assert_eq!(depth_streams(&chart), 1);

        // The boxes off leave the study's own trades.
        study_command(
            &mut chart,
            StudyCommand::Set(vec![big_trades, study_with_boxes(true, false, false)]),
        );
        assert_eq!(trades_streams(&chart), 1);
    }

    #[test]
    fn a_heatmap_only_study_joins_a_chart_without_trade_data() {
        let mut chart = heatmap_chart();
        assert!(!chart.trade_data_enabled());
        study_command(
            &mut chart,
            StudyCommand::Toggle(study_with_boxes(true, false, false)),
        );
        assert!(chart.has_liquidity_layer());
        assert!(!chart.trade_data_enabled());
        assert_eq!(trades_streams(&chart), 0);
        assert_eq!(depth_streams(&chart), 1);

        // Walls need trades, but the study still joins a chart without them.
        let mut walls = heatmap_chart();
        study_command(
            &mut walls,
            StudyCommand::Toggle(study_with_boxes(true, true, false)),
        );
        assert!(walls.studies().any(|study| study.liquidity().is_some()));
        assert!(walls.trade_data_enabled());
    }

    #[test]
    fn a_trade_gap_breaks_the_marks_and_not_the_heatmap_hold() {
        let mut chart = wall_chart(9_995);
        assert_eq!(
            mark_of(&chart, 9_995).fate,
            data::chart::kline::MarkFate::Standing
        );

        chart.mark_trade_gap(&fine_tick_ticker(), &[]);
        assert_eq!(
            mark_of(&chart, 9_995).fate,
            data::chart::kline::MarkFate::Unknown
        );
        assert!(unknown_ranges(&chart, 25_000).is_empty());

        // The depth keeps holding through the next book.
        assert!(feed_book(&mut chart, 9_995, 20.0, 25_000, 6, Some(5)).accepted);
        assert!(unknown_ranges(&chart, 30_000).is_empty());
    }

    #[test]
    fn a_trade_gap_on_another_ticker_leaves_the_marks_alone() {
        let mut chart = wall_chart(9_995);
        chart.mark_trade_gap(&demo_ticker(), &[]);
        assert_eq!(
            mark_of(&chart, 9_995).fate,
            data::chart::kline::MarkFate::Standing
        );
    }

    #[test]
    fn a_depth_loss_breaks_both_and_a_trade_loss_only_the_marks() {
        let trades = StreamKind::Trades {
            ticker_info: fine_tick_ticker(),
        };
        let mut lost_trades = wall_chart(9_995);
        lost_trades.mark_liquidity_disconnected(Some(&trades));
        assert_eq!(
            mark_of(&lost_trades, 9_995).fate,
            data::chart::kline::MarkFate::Unknown
        );
        assert!(feed_book(&mut lost_trades, 9_995, 20.0, 25_000, 6, Some(5)).accepted);
        assert!(feed_book(&mut lost_trades, 9_995, 20.0, 30_000, 7, Some(6)).accepted);
        assert!(unknown_ranges(&lost_trades, 35_000).is_empty());

        let depth = depth_streams_of(&wall_chart(9_995));
        let mut lost_depth = wall_chart(9_995);
        lost_depth.mark_liquidity_disconnected(Some(&depth));
        assert_eq!(
            mark_of(&lost_depth, 9_995).fate,
            data::chart::kline::MarkFate::Unknown
        );
        // The feed comes back without a sequence: the wall does not stand again.
        assert!(feed_book(&mut lost_depth, 9_995, 20.0, 25_000, 1, None).accepted);
        assert!(feed_book(&mut lost_depth, 9_995, 20.0, 30_000, 2, Some(1)).accepted);
        assert_eq!(
            mark_of(&lost_depth, 9_995).fate,
            data::chart::kline::MarkFate::Unknown
        );
    }

    fn depth_streams_of(chart: &KlineChart) -> StreamKind {
        *chart
            .desired_streams()
            .iter()
            .find(|stream| matches!(stream, StreamKind::Depth { .. }))
            .expect("depth stream")
    }

    #[test]
    fn live_trades_reach_the_marks_while_paused_and_historical_or_other_tickers_do_not() {
        // Live trades count even while analytics are paused.
        let mut paused = wall_chart(9_995);
        paused.set_analytics_paused(true);
        paused.apply_data(DataUpdate::LiveTrades {
            ticker_info: &fine_tick_ticker(),
            trades: &[sell_trade(20_100, 9_995, 18.0)],
        });
        assert!(feed_book(&mut paused, 9_995, 2.0, 20_100, 6, Some(5)).accepted);
        std::thread::sleep(std::time::Duration::from_millis(1_050));
        assert!(feed_book(&mut paused, 9_995, 2.0, 20_200, 7, Some(6)).accepted);
        let mark = mark_of(&paused, 9_995);
        assert_eq!(
            mark.fate,
            data::chart::kline::MarkFate::Ended(data::panel::liquidity::WallState::Consumed)
        );
        assert_eq!(traded_of(mark), Qty::from_f64(18.0));

        // Historical trades, and live trades of another ticker, are not the tape.
        let mut others = wall_chart(9_995);
        others.apply_data(DataUpdate::HistoricalTrades {
            ticker_info: fine_tick_ticker(),
            trades: &[sell_trade(20_100, 9_995, 18.0)],
            is_batches_done: true,
            req_id: None,
        });
        others.apply_data(DataUpdate::LiveTrades {
            ticker_info: &demo_ticker(),
            trades: &[sell_trade(20_100, 9_995, 18.0)],
        });
        assert!(feed_book(&mut others, 9_995, 2.0, 20_100, 6, Some(5)).accepted);
        std::thread::sleep(std::time::Duration::from_millis(1_050));
        assert!(feed_book(&mut others, 9_995, 2.0, 20_200, 7, Some(6)).accepted);
        let mark = mark_of(&others, 9_995);
        assert_eq!(
            mark.fate,
            data::chart::kline::MarkFate::Ended(data::panel::liquidity::WallState::Withdrawn)
        );
        assert_eq!(traded_of(mark), Qty::ZERO);
    }

    #[test]
    fn a_tick_size_change_restarts_the_marks_and_keeps_the_heatmap_columns() {
        let mut chart = wall_chart(9_995);
        let columns = chart.liquidity_column_count().expect("layer");
        assert!(columns > 0);
        assert_eq!(marks_of(&chart).len(), 1);

        let _ = chart.apply_command(ChartCommand::SetTickMultiplier {
            multiplier: TickMultiplier(2),
        });
        assert!(marks_of(&chart).is_empty());
        assert_eq!(chart.liquidity_column_count(), Some(columns));
    }

    #[test]
    fn a_silence_longer_than_ten_seconds_makes_standing_walls_unknown() {
        let mut chart = wall_chart(9_995);
        assert_eq!(
            mark_of(&chart, 9_995).fate,
            data::chart::kline::MarkFate::Standing
        );
        // Ten seconds after the last book is still held.
        assert!(feed_book(&mut chart, 9_995, 20.0, 30_000, 6, Some(5)).accepted);
        assert_eq!(
            mark_of(&chart, 9_995).fate,
            data::chart::kline::MarkFate::Standing
        );
        assert!(feed_book(&mut chart, 9_995, 20.0, 40_001, 7, Some(6)).accepted);
        assert_eq!(
            mark_of(&chart, 9_995).fate,
            data::chart::kline::MarkFate::Unknown
        );
    }

    #[test]
    fn marks_are_drawn_only_while_the_study_is_shown_on_a_time_chart() {
        let mut chart = wall_chart(9_995);
        assert!(chart.liquidity_marks_object().is_some());

        study_command(
            &mut chart,
            StudyCommand::ToggleVisibility(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert!(chart.liquidity_marks_object().is_none());
        study_command(
            &mut chart,
            StudyCommand::ToggleVisibility(data::chart::kline::KlineStudyId::Liquidity),
        );
        assert!(chart.liquidity_marks_object().is_some());

        study_command(
            &mut chart,
            StudyCommand::Set(vec![study_with_boxes(true, false, false)]),
        );
        assert!(chart.liquidity_marks_object().is_none());
        assert!(chart.has_liquidity_layer());
    }

    fn orderflow_chart() -> KlineChart {
        let ticker = demo_ticker();
        let config = orderflow_kline_config();
        KlineChart::new_with_config(Basis::Time(Timeframe::M5), &[ticker], &config)
    }

    fn send(chart: &mut KlineChart, event: KlineWidgetEvent) {
        let mut settings = ChartSettings::default();
        chart.update(Message::Chart(event), &mut settings);
    }

    const TEST_BAR_MS: u64 = 1_700_000_400_000;

    fn test_kline() -> exchange::Kline {
        exchange::Kline {
            time: UnixMs::from_millis(TEST_BAR_MS),
            open: Price::from_f64(1000.0),
            high: Price::from_f64(1010.0),
            low: Price::from_f64(990.0),
            close: Price::from_f64(1005.0),
            volume: exchange::Volume::BuySell(Qty::from_f64(100.0), Qty::from_f64(100.0)),
        }
    }

    fn insert_test_kline(chart: &mut KlineChart) {
        let ticker = demo_ticker();
        let kline = test_kline();
        chart.apply_data(DataUpdate::HistoricalKlines {
            timeframe: Timeframe::M5,
            ticker_info: ticker,
            klines: std::slice::from_ref(&kline),
            is_batches_done: true,
            has_data: true,
            req_id: None,
        });
    }

    fn send_size(chart: &mut KlineChart, width_px: f32, height_px: f32) {
        send(
            chart,
            KlineWidgetEvent::PlotSizeChanged {
                width_px,
                height_px,
            },
        );
    }

    fn insert_test_trades(chart: &mut KlineChart) {
        insert_test_trades_with_qty(chart, 123_456.0, 654_321.0, 1_000);
    }

    fn insert_test_trades_with_qty(
        chart: &mut KlineChart,
        buy_qty: f64,
        sell_qty: f64,
        offset_ms: u64,
    ) {
        let ticker = demo_ticker();
        let trades = [
            exchange::Trade::native(
                UnixMs::from_millis(TEST_BAR_MS + offset_ms),
                false,
                Price::from_f64(1005.0),
                Qty::from_f64(buy_qty),
            ),
            exchange::Trade::native(
                UnixMs::from_millis(TEST_BAR_MS + offset_ms + 1_000),
                true,
                Price::from_f64(1000.0),
                Qty::from_f64(sell_qty),
            ),
        ];
        chart.apply_data(DataUpdate::LiveTrades {
            ticker_info: &ticker,
            trades: &trades,
        });
    }

    fn insert_test_kline_and_trades(chart: &mut KlineChart) {
        insert_test_kline(chart);
        insert_test_trades(chart);
    }

    #[test]
    fn volume_bar_chart_needs_only_trades_and_builds_from_live_ones() {
        let size = data::aggr::bars::BarSize::VOLUME_PRESETS[0];
        let ticker = demo_ticker();
        let mut chart = KlineChart::new(Basis::Bar(size), &[ticker]);
        assert_eq!(
            chart.desired_streams(),
            vec![StreamKind::Trades {
                ticker_info: ticker
            }]
        );
        assert!(chart.trade_data_enabled());

        insert_test_trades(&mut chart);
        let series = chart.data.base_series().expect("base series");
        assert_eq!(series.basis(), Basis::Bar(size));
        assert!(series.point_count() > 0);
    }

    #[test]
    fn scanner_zone_highlight_exact_bounds_survive_new_bars_and_reject_invalid() {
        use exchange::Ticker;
        use exchange::adapter::Exchange;

        let ticker = demo_ticker();
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        let highlight = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: ticker.instrument_id(),
            timeframe: Timeframe::M5,
            lower: Price::from_f64(1000.0),
            upper: Price::from_f64(1010.0),
        };
        assert!(chart.set_scanner_zone_highlight(Some(highlight.clone())));
        assert_eq!(chart.scanner_zone_highlight(), Some(&highlight));
        // Re-applying the identical highlight is a no-op.
        assert!(!chart.set_scanner_zone_highlight(Some(highlight.clone())));

        // New bars and trades must not move or clear the highlight.
        insert_test_kline(&mut chart);
        insert_test_trades(&mut chart);
        assert_eq!(chart.scanner_zone_highlight(), Some(&highlight));

        // Inverted bounds are rejected AND clear the previous
        // highlight: selecting a zone this chart cannot show must
        // not leave the stale zone highlighted.
        let mut inverted = highlight.clone();
        inverted.lower = Price::from_f64(1011.0);
        assert!(chart.set_scanner_zone_highlight(Some(inverted)));
        assert_eq!(chart.scanner_zone_highlight(), None);
        // With nothing highlighted, a rejected value changes nothing.
        let mut inverted = highlight.clone();
        inverted.lower = Price::from_f64(1011.0);
        assert!(!chart.set_scanner_zone_highlight(Some(inverted)));
        assert_eq!(chart.scanner_zone_highlight(), None);
        assert!(chart.set_scanner_zone_highlight(Some(highlight.clone())));
        assert_eq!(chart.scanner_zone_highlight(), Some(&highlight));

        // A zone for an instrument this chart does not carry also
        // clears the previous highlight rather than leaving it stale.
        let other = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let foreign = ZoneHighlight {
            instrument: other.instrument_id(),
            ..highlight.clone()
        };
        assert!(chart.set_scanner_zone_highlight(Some(foreign)));
        assert_eq!(
            chart.scanner_zone_highlight(),
            None,
            "foreign selection must clear the previous chart highlight"
        );

        assert!(chart.set_scanner_zone_highlight(Some(highlight.clone())));
        assert!(chart.set_scanner_zone_highlight(None));
        assert_eq!(chart.scanner_zone_highlight(), None);
        assert!(!chart.set_scanner_zone_highlight(None));
    }

    #[test]
    fn scanner_zone_band_marks_exact_bounds_and_moves_with_new_bounds() {
        let ticker = demo_ticker();
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        insert_test_kline(&mut chart);

        let highlight = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: ticker.instrument_id(),
            timeframe: Timeframe::M5,
            lower: Price::from_f64(992.0),
            upper: Price::from_f64(1008.0),
        };
        assert!(chart.set_scanner_zone_highlight(Some(highlight.clone())));

        // The canvas band is anchored at the highlight's exact
        // bounds, inside the visible bar range (990..1010 here):
        // `upper` maps above `lower`, and both map inside the plot.
        let band = chart.scanner_zone_band().expect("visible band");
        assert_eq!(band.lower, 992.0);
        assert_eq!(band.upper, 1008.0);
        let (top, bottom) = band.y_range(200.0);
        assert!(top < bottom, "band {top}..{bottom} must have height");
        assert!(top > 0.0 && bottom < 200.0, "band must sit inside the plot");
        assert_eq!(band.y_for(band.upper, 200.0), top);
        assert_eq!(band.y_for(band.lower, 200.0), bottom);

        // New bars do not move the exact bounds.
        insert_test_kline(&mut chart);
        let band = chart.scanner_zone_band().expect("band after new bars");
        assert_eq!((band.lower, band.upper), (992.0, 1008.0));

        // A rescan republishing the zone at new exact bounds moves
        // the band to those bounds.
        let moved = ZoneHighlight {
            lower: Price::from_f64(996.0),
            upper: Price::from_f64(1004.0),
            ..highlight
        };
        assert!(chart.set_scanner_zone_highlight(Some(moved)));
        let band = chart.scanner_zone_band().expect("band after bounds update");
        assert_eq!((band.lower, band.upper), (996.0, 1004.0));
        let (top_after, bottom_after) = band.y_range(200.0);
        assert!(
            top_after > top && bottom_after < bottom,
            "narrower zone must render a strictly inner band: {top_after}..{bottom_after}"
        );

        assert!(chart.set_scanner_zone_highlight(None));
        assert_eq!(chart.scanner_zone_band(), None);
    }

    fn test_bar_at(index: u64, open: f64, high: f64, low: f64, close: f64) -> exchange::Kline {
        exchange::Kline {
            time: UnixMs::from_millis(TEST_BAR_MS + index * 300_000),
            open: Price::from_f64(open),
            high: Price::from_f64(high),
            low: Price::from_f64(low),
            close: Price::from_f64(close),
            volume: exchange::Volume::BuySell(Qty::from_f64(100.0), Qty::from_f64(100.0)),
        }
    }

    fn insert_test_bars(chart: &mut KlineChart, bars: &[exchange::Kline]) {
        let ticker = demo_ticker();
        chart.apply_data(DataUpdate::HistoricalKlines {
            timeframe: Timeframe::M5,
            ticker_info: ticker,
            klines: bars,
            is_batches_done: true,
            has_data: true,
            req_id: None,
        });
    }

    fn assert_band_range(band: &ScannerZoneBand, expected_top: f32, expected_bottom: f32) {
        let (top, bottom) = band.y_range(200.0);
        assert!(
            (top - expected_top).abs() < 0.05,
            "band top {top} != widget mapping {expected_top}"
        );
        assert!(
            (bottom - expected_bottom).abs() < 0.05,
            "band bottom {bottom} != widget mapping {expected_bottom}"
        );
    }

    #[test]
    fn scanner_zone_band_uses_widget_padded_domain() {
        let ticker = demo_ticker();
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        insert_test_bars(&mut chart, &[test_bar_at(0, 1000.0, 1010.0, 990.0, 1005.0)]);
        send_size(&mut chart, 1000.0, 200.0);

        let highlight = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: ticker.instrument_id(),
            timeframe: Timeframe::M5,
            lower: Price::from_f64(992.0),
            upper: Price::from_f64(1008.0),
        };
        assert!(chart.set_scanner_zone_highlight(Some(highlight)));
        let band = chart.scanner_zone_band().expect("visible band");

        // Widget autoscale domain: raw 990..1010 padded 5% per side
        // in tick units -> 989..1011. The raw-range mapping would
        // put the bounds at y=20/180; the padded mapping is exact.
        assert!((band.min_display - 989.0).abs() < 0.01, "{band:?}");
        assert!((band.max_display - 1011.0).abs() < 0.01, "{band:?}");
        assert_band_range(
            &band,
            (1011.0 - 1008.0) / (1011.0 - 989.0) * 200.0,
            (1011.0 - 992.0) / (1011.0 - 989.0) * 200.0,
        );
    }

    #[test]
    fn scanner_zone_band_uses_scrolled_x_window() {
        let ticker = demo_ticker();
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        let bars: Vec<exchange::Kline> = (0..20)
            .map(|index| {
                let low = 1000.0 + 10.0 * index as f64;
                test_bar_at(index, low + 4.0, low + 8.0, low, low + 4.0)
            })
            .collect();
        insert_test_bars(&mut chart, &bars);
        send_size(&mut chart, 100.0, 200.0);
        // Scroll back 10 bars at 10px/bar over a 100px plot: the
        // autoscale window covers bars 0..=9 only (units -19..=-10
        // against the latest-bar anchor).
        send(
            &mut chart,
            KlineWidgetEvent::HorizontalWorldChanged(HorizontalWorld::new(10.0, -10.0)),
        );

        let highlight = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: ticker.instrument_id(),
            timeframe: Timeframe::M5,
            lower: Price::from_f64(1010.0),
            upper: Price::from_f64(1020.0),
        };
        assert!(chart.set_scanner_zone_highlight(Some(highlight)));
        let band = chart.scanner_zone_band().expect("visible band");

        // Window bars 0..=9 span 1000..1098; padded 5% -> 995.1..1102.9.
        assert!((band.min_display - 995.1).abs() < 0.01, "{band:?}");
        assert!((band.max_display - 1102.9).abs() < 0.01, "{band:?}");
        assert_band_range(
            &band,
            (1102.9 - 1020.0) / (1102.9 - 995.1) * 200.0,
            (1102.9 - 1010.0) / (1102.9 - 995.1) * 200.0,
        );
    }

    #[test]
    fn scanner_zone_band_uses_percent_display_domain() {
        let ticker = demo_ticker();
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        insert_test_bars(
            &mut chart,
            &[
                test_bar_at(0, 1000.0, 1010.0, 990.0, 1000.0),
                test_bar_at(1, 1100.0, 1110.0, 1090.0, 1100.0),
            ],
        );
        send_size(&mut chart, 1000.0, 200.0);
        // Absolute -> Logarithmic -> PercentFromBase.
        send(&mut chart, KlineWidgetEvent::PrimaryScaleModeCycleRequested);
        send(&mut chart, KlineWidgetEvent::PrimaryScaleModeCycleRequested);

        let highlight = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: ticker.instrument_id(),
            timeframe: Timeframe::M5,
            lower: Price::from_f64(1000.0),
            upper: Price::from_f64(1100.0),
        };
        assert!(chart.set_scanner_zone_highlight(Some(highlight)));
        let band = chart.scanner_zone_band().expect("visible band");

        // Percent anchor = first visible close (1000). Padded price
        // domain 984..1116 displays as -1.6%..11.6%; the zone bounds
        // display as 0%..10%.
        assert_eq!(band.scale_mode, PanelScaleMode::PercentFromBase);
        assert!((band.min_display - (-1.6)).abs() < 0.01, "{band:?}");
        assert!((band.max_display - 11.6).abs() < 0.01, "{band:?}");
        assert_band_range(
            &band,
            (11.6 - 10.0) / (11.6 - (-1.6)) * 200.0,
            (11.6 - 0.0) / (11.6 - (-1.6)) * 200.0,
        );
    }

    #[test]
    fn preset_first_open_selects_footprint_detail() {
        let mut chart = orderflow_chart();
        insert_test_kline_and_trades(&mut chart);
        send_size(&mut chart, 1000.0, 400.0);

        assert!(chart.trade_data_enabled(), "preset must enable trade data");
        assert_eq!(chart.footprint_status(), FootprintStatus::Footprint);
        assert!(
            chart.viewport.horizontal_world.spacing() >= 24.0,
            "spacing {} must clear the footprint gate",
            chart.viewport.horizontal_world.spacing()
        );
    }

    #[test]
    fn manual_zoom_is_not_overridden_by_refit() {
        let mut chart = orderflow_chart();
        insert_test_kline_and_trades(&mut chart);
        send_size(&mut chart, 1000.0, 400.0);
        assert!(chart.viewport.horizontal_world.spacing() >= 24.0);

        send(
            &mut chart,
            KlineWidgetEvent::HorizontalWorldChanged(HorizontalWorld::new(8.0, 3.0)),
        );
        send_size(&mut chart, 1100.0, 400.0);

        assert_eq!(chart.viewport.horizontal_world.spacing(), 8.0);
    }

    #[test]
    fn fit_action_recomputes_and_narrow_pane_reports_cluster_state() {
        let mut chart = orderflow_chart();
        insert_test_kline_and_trades(&mut chart);
        send_size(&mut chart, 48.0, 400.0);

        chart.fit_footprint();
        assert!(matches!(
            chart.footprint_status(),
            FootprintStatus::ClusterOverview { .. }
        ));
        assert!(
            chart
                .footprint_status()
                .label()
                .contains("Cluster overview"),
            "status label must explain the overview state"
        );

        send_size(&mut chart, 1000.0, 400.0);
        chart.fit_footprint();
        assert_eq!(chart.footprint_status(), FootprintStatus::Footprint);
        assert!(chart.viewport.horizontal_world.spacing() >= 24.0);
    }

    #[test]
    fn fit_uses_measured_row_height_and_visible_range() {
        use super::viewport::{FootprintFitInputs, FootprintFitOutcome, compute_footprint_fit};
        use data::chart::kline::viewport::YUnitRange;
        use data::chart::value::{PanelValuePrecision, PanelValueScale};

        fn assert_spacing(inputs: &FootprintFitInputs, expected: f32) {
            match compute_footprint_fit(inputs) {
                FootprintFitOutcome::Footprint { spacing_px } => {
                    assert!(
                        (spacing_px - expected).abs() < 0.01,
                        "spacing {spacing_px} != expected {expected}"
                    );
                }
                other => panic!("expected Footprint fit, got {other:?}"),
            }
        }

        // Two cluster widths, marker allowances, the 12px candle lane and cell insets.
        fn expected_spacing(chars: usize, text_size_px: f32) -> f32 {
            2.0 * (4.0 + chars as f32 * 0.64 * text_size_px) + 9.0 + 12.0 + 4.0
        }

        let measured = FootprintFitInputs {
            plot_width_px: 1000.0,
            plot_height_px: 80.0,
            row_height_px: 8.0,
            tick_size: 1.0,
            visible_range_ticks: 10.0,
            max_label_chars: 6,
        };
        // row_height 8 is lifted to the 14px readable row -> text size 11;
        // cluster = 4 + 6*0.64*11 = 46.24; spacing = 2*46.24 + 9 + 12 + 4 = 117.48.
        assert_spacing(&measured, expected_spacing(6, 11.0));

        let unmeasured = FootprintFitInputs {
            row_height_px: 0.0,
            ..measured
        };
        // No measured row height: minimum text size 5 (never a
        // width-derived estimate); cluster = 4 + 6*0.64*5 = 23.2;
        // spacing = 2*23.2 + 9 + 12 + 4 = 71.4.
        assert_spacing(&unmeasured, expected_spacing(6, 5.0));

        // Chart level: the fit inputs must carry the row height measured
        // from the plot height over the visible price range. Passing 0
        // here (the old hardcode) fails the exact-spacing assertions.
        let mut chart = orderflow_chart();
        insert_test_kline_and_trades(&mut chart);
        send_size(&mut chart, 1000.0, 400.0);

        let inputs = chart.footprint_fit_inputs();
        assert!(inputs.max_label_chars > 0, "trade labels must be measured");
        assert_eq!(inputs.plot_height_px, 400.0);
        assert_eq!(inputs.plot_width_px, 1000.0);
        // One bar spanning 990..=1010 at a 2.5 chart tick = 8 ticks.
        assert!(
            (inputs.visible_range_ticks - 8.0).abs() < 0.01,
            "visible range {} ticks",
            inputs.visible_range_ticks
        );
        assert!(
            (inputs.row_height_px - 50.0).abs() < 0.01,
            "row height {} must be 400px / 8 ticks",
            inputs.row_height_px
        );
        // Row height 50 -> text size clamped to 11.
        assert_spacing(&inputs, expected_spacing(inputs.max_label_chars, 11.0));
        assert!(
            (chart.viewport.horizontal_world.spacing()
                - expected_spacing(inputs.max_label_chars, 11.0))
            .abs()
                < 0.01,
            "initial fit spacing {}",
            chart.viewport.horizontal_world.spacing()
        );

        // Explicit Fit uses the visible range on screen at click time:
        // zoom the primary Y viewport to 1000..=1010 (10 currency units
        // = 4 chart ticks) in a 32px-high plot -> row height 8, lifted to the
        // 14px readable row -> text 11.
        send_size(&mut chart, 1000.0, 32.0);
        let panel_id = chart
            .indicators
            .composition
            .primary_panel_id()
            .expect("primary panel");
        let scale = PanelValueScale::new(
            Some(PanelValuePrecision::BaseTickerMinTick),
            Some(demo_ticker()),
        );
        let range = YUnitRange::new(
            scale.price_to_unit(Price::from_f64(1000.0)),
            scale.price_to_unit(Price::from_f64(1010.0)),
        );
        send(
            &mut chart,
            KlineWidgetEvent::PanelInteraction(PanelInteraction::YViewportChanged {
                panel_id,
                range,
            }),
        );
        let inputs = chart.footprint_fit_inputs();
        assert!(
            (inputs.visible_range_ticks - 4.0).abs() < 0.01,
            "manual visible range {} ticks",
            inputs.visible_range_ticks
        );
        assert!(
            (inputs.row_height_px - 8.0).abs() < 0.01,
            "manual row height {} must be 32px / 4 ticks",
            inputs.row_height_px
        );

        chart.fit_footprint();
        assert!(
            (chart.viewport.horizontal_world.spacing()
                - expected_spacing(inputs.max_label_chars, 11.0))
            .abs()
                < 0.01,
            "explicit fit spacing {} must use measured row height",
            chart.viewport.horizontal_world.spacing()
        );
    }

    #[test]
    fn live_first_open_refits_when_trade_labels_arrive() {
        let mut chart = orderflow_chart();
        insert_test_kline(&mut chart);
        send_size(&mut chart, 1000.0, 400.0);
        assert_eq!(
            chart.viewport.horizontal_world.spacing(),
            DEFAULT_HORIZONTAL_SPACING_PX,
            "fit must stay pending while no trade labels exist"
        );

        insert_test_trades(&mut chart);
        assert!(
            chart.viewport.horizontal_world.spacing() >= 24.0,
            "fit must apply once trade labels arrive, spacing {}",
            chart.viewport.horizontal_world.spacing()
        );

        // Exactly once: a later manual zoom is not overridden by more
        // trades with wider labels.
        send(
            &mut chart,
            KlineWidgetEvent::HorizontalWorldChanged(HorizontalWorld::new(8.0, 3.0)),
        );
        insert_test_trades_with_qty(&mut chart, 999_999_999.0, 888_888_888.0, 3_000);
        assert_eq!(chart.viewport.horizontal_world.spacing(), 8.0);
    }

    #[test]
    fn status_reflects_actual_geometry_after_manual_zoom_and_resize() {
        let mut chart = orderflow_chart();
        insert_test_kline_and_trades(&mut chart);
        send_size(&mut chart, 1000.0, 400.0);
        assert_eq!(chart.footprint_status(), FootprintStatus::Footprint);

        // Manual zoom-out in a wide pane: the footprint still fits the
        // pane geometry, so the status must not claim "pane too narrow".
        send(
            &mut chart,
            KlineWidgetEvent::HorizontalWorldChanged(HorizontalWorld::new(8.0, 3.0)),
        );
        assert_eq!(
            chart.footprint_status(),
            FootprintStatus::Footprint,
            "wide pane can fit footprint even when zoomed out"
        );

        // Shrinking the pane so two footprint columns no longer fit must
        // flip the status without waiting for a Fit click.
        send_size(&mut chart, 64.0, 400.0);
        assert!(
            matches!(
                chart.footprint_status(),
                FootprintStatus::ClusterOverview { .. }
            ),
            "shrunk pane cannot fit footprint, status {:?}",
            chart.footprint_status()
        );
    }

    #[test]
    fn m53_paper_markers_and_fill_highlight_accept_only_carried_instrument() {
        use data::paper::{PaperChartMarker, PaperLabel, PaperMarkerKind, PaperOrderSide};
        use exchange::Ticker;
        use exchange::adapter::Exchange;

        let ticker = demo_ticker();
        let other = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let mut chart = KlineChart::new(Basis::Time(Timeframe::M5), &[ticker]);
        let marker = |instrument, ledger_event_index, fill_id, price| PaperChartMarker {
            marker_id: ledger_event_index,
            ledger_event_index,
            order_id: 1,
            fill_id: Some(fill_id),
            instrument,
            time: UnixMs::new(1_700_000_460_000),
            price: Price::from_f64(price),
            side: PaperOrderSide::Buy,
            qty: Qty::from_f64(0.5),
            fee_cents: 0,
            gross_realized_pnl_cents: 0,
            net_realized_pnl_cents: 0,
            kind: PaperMarkerKind::FillEntry,
            paper_label: PaperLabel::simulated(),
            label_text: "fill".to_string(),
        };
        let own = marker(ticker.instrument_id(), 2, 1, 1005.0);
        let foreign = marker(other.instrument_id(), 3, 2, 1005.0);

        assert!(chart.set_paper_chart_markers(&[own.clone(), foreign.clone()]));
        assert_eq!(chart.paper_chart_markers(), std::slice::from_ref(&own));
        // Re-applying the same accepted set is a no-op.
        assert!(!chart.set_paper_chart_markers(&[own.clone(), foreign.clone()]));

        let highlight = PaperFillHighlight {
            ledger_event_index: 2,
            fill_id: 1,
            order_id: 1,
            instrument: ticker.instrument_id(),
            fill_price: Price::from_f64(1005.0),
            ledger_time: UnixMs::new(1_700_000_460_000),
            replay_time: Some(UnixMs::new(1_700_000_460_000)),
        };
        assert!(chart.set_paper_fill_highlight(Some(highlight.clone())));
        assert_eq!(chart.paper_fill_highlight(), Some(&highlight));
        assert_eq!(
            chart.paper_fill_highlight_label().expect("label"),
            "Paper fill #1 order #1 ledger #2 @1700000460000ms replay @1700000460000ms price 1005.0"
        );
        insert_test_kline(&mut chart);
        assert_eq!(chart.paper_fill_highlight(), Some(&highlight));

        // A fill for an instrument this chart does not carry clears
        // the highlight instead of leaving the wrong fill highlighted.
        let foreign_highlight = PaperFillHighlight {
            instrument: other.instrument_id(),
            ..highlight.clone()
        };
        assert!(chart.set_paper_fill_highlight(Some(foreign_highlight)));
        assert_eq!(chart.paper_fill_highlight(), None);
        assert!(!chart.set_paper_fill_highlight(Some(PaperFillHighlight {
            instrument: other.instrument_id(),
            ..highlight
        })));
    }

    #[test]
    fn laptop_width_collapses_drawing_sidebar() {
        assert!(super::viewport::drawing_sidebar_collapsed(
            600.0, 200.0, true
        ));
        assert!(!super::viewport::drawing_sidebar_collapsed(
            900.0, 200.0, true
        ));
        assert!(!super::viewport::drawing_sidebar_collapsed(
            600.0, 200.0, false
        ));
    }

    #[test]
    fn research_trade_marks_show_only_on_a_matching_time_chart() {
        use data::research::TradeDirection;
        use data::research::trade_marks::{TradeMark, TradeMarks};
        use exchange::adapter::{MarketKind, Venue};

        let perp = TickerInfo::new(
            exchange::Ticker::new("BTCUSDT", exchange::adapter::Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let mark = TradeMark {
            entry_time: UnixMs::new(3_600_000),
            entry_price: 100.0,
            exit_time: UnixMs::new(7_200_000),
            exit_price: 101.0,
            exit_at_open: false,
            direction: TradeDirection::Long,
            net_bps: 4.0,
        };
        let marks = |symbol: &str, market: MarketKind, timeframe: Timeframe| {
            Arc::new(TradeMarks::new(
                "Test".to_owned(),
                symbol,
                market,
                Venue::Binance,
                timeframe,
                false,
                vec![mark],
            ))
        };
        let hourly = marks("BTCUSDT", MarketKind::LinearPerps, Timeframe::H1);

        let mut chart = KlineChart::new(Basis::Time(Timeframe::H1), &[perp]);
        assert!(chart.accepts_research_trade_marks(&hourly));
        assert!(!chart.accepts_research_trade_marks(&marks(
            "BTCUSDT",
            MarketKind::Spot,
            Timeframe::H1
        )));
        assert!(!chart.accepts_research_trade_marks(&marks(
            "ETHUSDT",
            MarketKind::LinearPerps,
            Timeframe::H1
        )));
        assert!(!chart.accepts_research_trade_marks(&marks(
            "BTCUSDT",
            MarketKind::LinearPerps,
            Timeframe::M5
        )));

        let size = data::aggr::bars::BarSize::VOLUME_PRESETS[0];
        let bar_chart = KlineChart::new(Basis::Bar(size), &[perp]);
        assert!(!bar_chart.accepts_research_trade_marks(&hourly));

        assert!(chart.set_research_trade_marks(Some(hourly.clone())));
        assert!(!chart.set_research_trade_marks(Some(hourly.clone())));
        assert!(chart.research_trade_marks_for_view().is_some());
        assert!(chart.set_research_trade_marks(None));
        assert!(chart.research_trade_marks_for_view().is_none());
    }
}
