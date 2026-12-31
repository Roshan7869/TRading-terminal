use super::settings::presets::{self as preset_editor, Action as PresetEditorAction};
use crate::layout::{ChartResourcesMessage, SharedChartResources};
use data::layout::presets::Library as PresetLibrary;

use super::content::{
    self, Content,
    heatmap::{HeatmapContent, HeatmapShader},
    kline::{
        Action as KlineAction, ChartCommand, KlineChart, liquidity::BookMeta as LiquidityBookMeta,
    },
    ladder::Ladder,
    scanner::{Scanner, ZoneHighlight},
    timesales::TimeAndSales,
};

use crate::{
    connector::{
        client::DataSources,
        fetcher::{self, FetchSpec, RecoveryError},
        stream::ResolvedStream,
    },
    modal::{
        self, ModifierKind,
        pane::{
            Modal,
            mini_tickers_list::{MiniPanel, RowSelection},
            stack_modal,
        },
    },
    notify::Notifications,
    screen::{
        dashboard::{
            demo::{self, FeedSource},
            pane::{Action, settings},
        },
        tickers_table::TickersTable,
    },
    style::{self, Icon, icon_text},
    theme::ThemeState,
    widget::{
        self, button_with_tooltip, inspector::InspectorContent, link_group_button,
        press_button_with_tooltip, toast::Toast,
    },
    window::{self, PixelRatio, Window},
};
use data::replay::{DepthDisabledReason, DepthReconstructionStatus, ReplayPlayerSnapshot};
use data::snapshot::{
    AnalyticsStatus, DepthSyncStatus, PaneUiSnapshot, RejectionInfo, RejectionKind,
};
use data::{
    PaneSettingsSnapshot, PaneSettingsTransfer, UserTimezone,
    chart::{
        Basis,
        kline::{ChartSettings, OpenInterestSeries, footprint::ClusterKind},
    },
    layout::pane::{ContentKind, LinkGroup, PaneSetup, Settings, VisualConfig},
    stream::PersistStreamKind,
};
use exchange::{
    InstrumentId, Kline, SessionTag, StreamPairKind, TickLotUnits, TickMultiplier, TickerInfo,
    Timeframe, Trade, UnixMs, UpdateCoverage, UpdateMeta,
    adapter::{StreamKind, StreamTicksize},
    depth::Depth,
    unit::PriceStep,
};
use iced::{
    Alignment, Element, Length, Renderer, Theme, padding,
    widget::{
        button, center, column, container, pane_grid, pick_list, responsive, row, rule, text,
        tooltip,
    },
};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum Effect {
    RefreshStreams,
    RequestFetch(Vec<FetchSpec>),
    SwitchTickersInGroup(TickerInfo),
    FocusWidget(iced::widget::Id),
    /// A scanner row was selected (or its zone vanished): carry the
    /// selected zone at its current exact bounds — `None` clears —
    /// to the linked chart panes in the source pane's link group.
    ScannerZoneSelected(Option<ZoneHighlight>),
    /// A tape print was clicked: show it on linked charts.
    TapeJump {
        instrument: exchange::InstrumentId,
        time: exchange::UnixMs,
        price: exchange::unit::Price,
    },
    /// A chart bubble was clicked: scroll linked tapes to that time.
    ShowOnTape {
        instrument: exchange::InstrumentId,
        time: exchange::UnixMs,
    },
    OpenUrl(String),
    OpenNetworkSettings,
    SharedChartResources(Box<ChartResourcesMessage>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorPage {
    PaneSettings,
    Indicators,
}

#[derive(Debug, Clone)]
pub enum Message {
    PaneClicked(pane_grid::Pane),
    PaneResized(pane_grid::ResizeEvent),
    PaneDragged(pane_grid::DragEvent),
    ClosePane(pane_grid::Pane),
    SplitPane(pane_grid::Axis, pane_grid::Pane),
    MaximizePane(pane_grid::Pane),
    Restore,
    ReplacePane(pane_grid::Pane),
    Popout,
    Merge,
    SwitchLinkGroup(pane_grid::Pane, Option<LinkGroup>),
    VisualConfigChanged(pane_grid::Pane, VisualConfig, bool),
    ToggleInspector(pane_grid::Pane, InspectorPage),
    SyncKlineSettings(pane_grid::Pane),
    PaneEvent(pane_grid::Pane, Event),
}

#[derive(Debug, Clone)]
pub enum Event {
    PresetEditor(preset_editor::Message),
    ShowModal(Modal),
    HideModal,
    ContentSelected(ContentKind),
    KlineInteraction(content::kline::Message),
    HeatmapShaderInteraction(content::heatmap::Message),
    HeatmapBackground(content::heatmap::BackgroundMessage),
    LadderInteraction(content::ladder::Message),
    TimeAndSalesInteraction(content::timesales::Message),
    ScannerInteraction(content::scanner::Message),
    DeleteNotification(usize),
    Settings(settings::Message),
    StreamModifierChanged(modal::stream::Message),
    MiniTickersListInteraction(modal::pane::mini_tickers_list::Message),
}

/// Longest hole that is loaded back. Older candles of a longer hole are
/// skipped with a notice.
const MAX_REPAIR_KLINES: u64 = 50 * fetcher::RECOVERY_CHUNK_KLINES;

/// Newest candles kept per paused study stream. More than any scanner series
/// holds; auxiliary profiles request what is missing by themselves.
const MAX_PENDING_STUDY_BARS: usize = 4_096;

/// Answers with candles left out before they are taken as final: the exchange
/// may simply have none for an interval without trades.
const MAX_INCOMPLETE_REPAIRS: u32 = 3;

const REPAIR_RETRY: Duration = Duration::from_secs(15);
const MAX_REPAIR_RETRY: Duration = Duration::from_secs(15 * 60);

/// A request with no answer after this long is asked again.
const REPAIR_REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Closed candles missing from one stream. Live candles keep flowing while
/// `next..end` is loaded chunk by chunk.
struct CandleRepair {
    /// First candle still to load. Starts at the last candle seen before the
    /// hole, because its final values may be missing too.
    next: UnixMs,
    /// The live candle that ended the hole; not loaded.
    end: UnixMs,
    request: Option<(uuid::Uuid, UnixMs)>,
    attempts: u32,
    /// How many answers for this chunk had candles left out.
    incomplete: u32,
    retry_at: Instant,
}

pub struct State {
    pending_study_bars: FxHashMap<StreamKind, std::collections::BTreeMap<UnixMs, Kline>>,
    unresolved_trades: Vec<StreamKind>,
    candle_anchors: FxHashMap<StreamKind, (UnixMs, UnixMs)>,
    candle_repairs: FxHashMap<StreamKind, CandleRepair>,
    preset_editor: preset_editor::State,
    inspector: Option<InspectorPage>,
    id: uuid::Uuid,
    pub modal: Option<Modal>,
    pub content: Content,
    pub settings: Settings,
    pub notifications: Notifications,
    pub streams: ResolvedStream,
    pub link_group: Option<LinkGroup>,
    pub selected_instrument: Option<InstrumentId>,
    pub subscription_generation: u64,
    pub last_exchange_time: Option<UnixMs>,
    pub last_arrival_time: Option<UnixMs>,
    pub last_source_sequence: Option<u64>,
    last_depth_sequence: Option<u64>,
    last_trade_sequence: Option<u64>,
    last_kline_sequence: Option<u64>,
    last_trade_sequences: FxHashMap<InstrumentId, u64>,
    last_kline_sequences: FxHashMap<InstrumentId, u64>,
    pub units: Option<TickLotUnits>,
    pub session: Option<SessionTag>,
    pub coverage: Option<UpdateCoverage>,
    pub depth_sync: DepthSyncStatus,
    pub analytics_status: AnalyticsStatus,
    pub last_rejection: Option<RejectionInfo>,
    pub rejected_count: u64,
    pub feed_source: FeedSource,
    disconnected_streams: Vec<StreamKind>,
    unreconciled_klines: Vec<StreamKind>,
    pending_paint: bool,
    coalesced_paint_count: u64,
    paint_flush_count: u64,
    active_fetch_generations: FxHashMap<uuid::Uuid, u64>,
    ui_snapshot: Arc<PaneUiSnapshot>,
}

impl State {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_config(
        content: Content,
        streams: Vec<PersistStreamKind>,
        settings: Settings,
        link_group: Option<LinkGroup>,
        feed_source: FeedSource,
    ) -> Self {
        let feed_source = match (&content, feed_source) {
            (Content::Starter, _) => FeedSource::None,
            (_, FeedSource::Live { .. }) => FeedSource::Live { connected: false },
            (_, other) => other,
        };
        let mut state = Self {
            content,
            settings,
            streams: ResolvedStream::waiting(streams),
            link_group,
            feed_source,
            ..Default::default()
        };
        state.sync_content_feed_source();
        state.refresh_ui_snapshot();
        state
    }

    pub fn ui_snapshot(&self) -> Arc<PaneUiSnapshot> {
        Arc::clone(&self.ui_snapshot)
    }

    pub fn feed_source(&self) -> FeedSource {
        self.feed_source
    }

    pub fn source_badge_label(&self) -> Option<&'static str> {
        self.feed_source.pane_badge_label()
    }

    pub fn has_pending_paint(&self) -> bool {
        self.pending_paint
    }

    pub fn coalesced_paint_count(&self) -> u64 {
        self.coalesced_paint_count
    }

    pub fn paint_flush_count(&self) -> u64 {
        self.paint_flush_count
    }

    pub fn request_paint(&mut self) {
        if self.pending_paint {
            self.coalesced_paint_count = self.coalesced_paint_count.saturating_add(1);
        } else {
            self.pending_paint = true;
        }
    }

    pub fn flush_pending_paint(&mut self, now: Instant) -> Option<Action> {
        if self.pending_paint {
            self.invalidate(now)
        } else {
            None
        }
    }

    /// Drop any pending paint without flushing it: used on replay seek so
    /// no stale pre-seek frame can paint over the seek snapshot.
    pub fn cancel_pending_paint(&mut self) {
        self.pending_paint = false;
        self.coalesced_paint_count = 0;
    }

    /// Whether this pane's initialized content is driven by replay
    /// snapshots (chart, ladder, tape, heatmap). Scanner panes are not
    /// replay-driven by the drawer surface and stay untouched.
    pub fn replay_applicable(&self) -> bool {
        self.content.initialized()
            && matches!(
                self.content.kind(),
                ContentKind::CandlestickChart
                    | ContentKind::TimeAndSales
                    | ContentKind::Ladder
                    | ContentKind::ShaderHeatmap
            )
    }

    /// Stamp this pane from one replay player snapshot at a single sim
    /// clock: feed source becomes REPLAY, exchange/arrival/sequence/session
    /// stamps come from the snapshot, and a gap/damage failure (or disabled
    /// depth on depth-backed panes) is shown explicitly instead of as
    /// complete data. Returns `false` when the content is not
    /// replay-applicable (nothing is stamped then).
    pub fn apply_replay_snapshot(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
        ticker_info: TickerInfo,
        failure: Option<&str>,
        cancel_pending: bool,
    ) -> bool {
        if !self.replay_applicable() {
            return false;
        }
        if cancel_pending {
            self.cancel_pending_paint();
        }
        if self.feed_source != FeedSource::Replay {
            self.content.clear_liquidity();
        }
        self.feed_source = FeedSource::Replay;
        self.sync_content_feed_source();
        if !self.content.apply_replay_snapshot(snapshot, ticker_info) {
            self.refresh_ui_snapshot();
            return false;
        }

        self.last_exchange_time = snapshot.last_exchange_time;
        self.last_arrival_time = snapshot.last_availability_time;
        self.last_source_sequence = snapshot.last_sequence;
        self.session = snapshot
            .last_exchange_time
            .map(SessionTag::from_exchange_time);
        self.units = Some(ticker_info.tick_lot_units());
        self.selected_instrument = Some(snapshot.instrument);
        self.coverage = (snapshot.applied_event_count > 0).then_some(if failure.is_some() {
            UpdateCoverage::Gapped
        } else {
            UpdateCoverage::Complete
        });

        let depth_backed = matches!(
            self.content.kind(),
            ContentKind::Ladder | ContentKind::ShaderHeatmap
        );
        if depth_backed {
            self.depth_sync = match &snapshot.depth_reconstruction {
                DepthReconstructionStatus::Available { synced: true, .. } => {
                    DepthSyncStatus::Synced
                }
                DepthReconstructionStatus::Disabled {
                    reason: DepthDisabledReason::DepthGap { .. },
                } => DepthSyncStatus::ResyncingFromSnapshot,
                DepthReconstructionStatus::Disabled { .. } => DepthSyncStatus::Uninit,
                DepthReconstructionStatus::Available { .. } => DepthSyncStatus::Uninit,
            };
        }

        if let Some(reason) = failure {
            self.analytics_status = AnalyticsStatus::PausedOnGap {
                reason: reason.to_string(),
            };
            self.content.set_analytics_paused(true);
        } else {
            self.analytics_status = AnalyticsStatus::Active;
            if depth_backed && snapshot.depth_reconstruction.is_disabled() {
                self.content.set_analytics_paused(true);
            }
        }

        self.refresh_ui_snapshot();
        if !cancel_pending {
            self.request_paint();
        }
        true
    }

    fn sync_content_feed_source(&mut self) {
        self.content.set_demo_retention(self.feed_source.is_demo());
    }

    pub fn set_feed_source(&mut self, source: FeedSource, next_generation: u64) {
        if std::mem::discriminant(&self.feed_source) != std::mem::discriminant(&source) {
            self.content.clear_liquidity();
        }
        self.clear_for_instrument_switch(next_generation);
        self.disconnected_streams.clear();
        self.feed_source = source;
        if source == FeedSource::None {
            self.selected_instrument = None;
            self.units = None;
            self.disconnected_streams.clear();
            self.streams = ResolvedStream::Ready(Vec::new());
            self.content = Content::placeholder(self.content.kind());
            // Without an instrument there is no book to resync.
            self.depth_sync = data::snapshot::DepthSyncStatus::Uninit;
        }
        self.sync_content_feed_source();
        self.refresh_ui_snapshot();
    }

    pub fn mark_live_disconnected(&mut self, stream: Option<&StreamKind>) {
        self.content.mark_liquidity_disconnected(stream);
        // A running repair stays: it asks for closed candles, which a new
        // disconnect does not change.
        if let Some(stream) = stream
            && !self.disconnected_streams.contains(stream)
        {
            self.disconnected_streams.push(*stream);
        }
        if matches!(self.feed_source, FeedSource::Live { .. }) {
            self.feed_source = FeedSource::Live { connected: false };
            self.refresh_ui_snapshot();
        }
    }

    fn mark_live_connected_on_ingest(&mut self, stream: &StreamKind) {
        let desired = &self.streams;
        self.disconnected_streams.retain(|blocked| {
            blocked != stream
                && desired
                    .ready_iter()
                    .is_none_or(|mut streams| streams.any(|current| current == blocked))
        });
        if self.disconnected_streams.is_empty()
            && matches!(self.feed_source, FeedSource::Live { connected: false })
        {
            self.feed_source = FeedSource::Live { connected: true };
        }
    }

    pub fn satisfies_public_feed_acceptance(&self) -> bool {
        self.feed_source.satisfies_public_feed_acceptance()
            && !self.analytics_status.is_paused()
            && self.last_arrival_time.is_some()
    }

    pub fn refresh_ui_snapshot(&mut self) {
        self.ui_snapshot = Arc::new(PaneUiSnapshot {
            pane_id: self.id,
            content_kind: self.content.kind(),
            link_group: self.link_group,
            selected_instrument: self.selected_instrument,
            subscription_generation: self.subscription_generation,
            last_exchange_time: self.last_exchange_time,
            last_arrival_time: self.last_arrival_time,
            last_source_sequence: self.last_source_sequence,
            units: self.units,
            session: self.session,
            coverage: self.coverage,
            depth_sync: self.depth_sync,
            analytics_status: self.analytics_status.clone(),
            last_rejection: self.last_rejection.clone(),
            rejected_count: self.rejected_count,
            ladder: self.content.ladder_snapshot(),
            tape: self.content.tape_snapshot(),
            chart: self.content.chart_snapshot(),
            heatmap: self.content.heatmap_snapshot(),
        });
    }

    pub fn set_subscription_generation(&mut self, generation: u64) {
        self.subscription_generation = generation;
        self.refresh_ui_snapshot();
    }

    pub fn clear_for_instrument_switch(&mut self, next_generation: u64) {
        self.content.clear_stale_state();
        self.last_exchange_time = None;
        self.last_arrival_time = None;
        self.last_source_sequence = None;
        self.last_depth_sequence = None;
        self.last_trade_sequence = None;
        self.last_kline_sequence = None;
        self.last_trade_sequences.clear();
        self.last_kline_sequences.clear();
        self.unreconciled_klines.clear();
        self.pending_study_bars.clear();
        self.unresolved_trades.clear();
        self.candle_anchors.clear();
        self.candle_repairs.clear();
        self.session = None;
        self.coverage = None;
        self.last_rejection = None;
        self.analytics_status = AnalyticsStatus::Active;
        self.active_fetch_generations.clear();
        self.pending_paint = false;
        self.coalesced_paint_count = 0;
        self.paint_flush_count = 0;
        self.subscription_generation = next_generation;
        self.depth_sync = match self.content.kind() {
            ContentKind::Ladder | ContentKind::ShaderHeatmap => {
                DepthSyncStatus::ResyncingFromSnapshot
            }
            _ => DepthSyncStatus::Uninit,
        };
        self.refresh_ui_snapshot();
    }

    fn pause_analytics_on_gap(&mut self, reason: impl Into<String>, needs_depth_resync: bool) {
        let reason = reason.into();
        self.analytics_status = AnalyticsStatus::PausedOnGap { reason };
        if needs_depth_resync && self.is_depth_backed() {
            self.depth_sync = DepthSyncStatus::ResyncingFromSnapshot;
        }
        self.sync_content_pause();
    }

    fn is_depth_backed(&self) -> bool {
        matches!(
            self.content.kind(),
            ContentKind::Ladder | ContentKind::ShaderHeatmap
        )
    }

    /// Hands the open pause causes to the content. Panes with a book pause
    /// depth and trade studies separately.
    fn sync_content_pause(&mut self) {
        let paused = self.analytics_status.is_paused();
        if self.is_depth_backed() {
            self.content.set_pause(
                paused && self.depth_sync != DepthSyncStatus::Synced,
                paused && !self.unresolved_trades.is_empty(),
            );
        } else {
            self.content.set_pause(paused, paused);
        }
    }

    /// Lifts the pause once every cause is repaired; no single repair may
    /// lift it for the others. Returns whether studies run.
    fn resume_if_repaired(&mut self) -> bool {
        if !self.unresolved_trades.is_empty()
            || !self.unreconciled_klines.is_empty()
            || (self.is_depth_backed() && self.depth_sync != DepthSyncStatus::Synced)
        {
            self.sync_content_pause();
            return false;
        }
        if self.analytics_status.is_paused() {
            self.analytics_status = AnalyticsStatus::Active;
            self.sync_content_pause();
            self.flush_study_bars();
        }
        true
    }

    fn record_rejection(&mut self, kind: RejectionKind, reason: String, meta: &UpdateMeta) {
        let should_toast = self
            .last_rejection
            .as_ref()
            .is_none_or(|prev| prev.kind != kind);
        self.last_rejection = Some(RejectionInfo {
            kind,
            reason: reason.clone(),
            generation: meta.generation,
            source_sequence: meta.source_sequence,
            exchange_time: meta.exchange_time,
            arrival_time: meta.arrival_time,
        });
        self.rejected_count = self.rejected_count.saturating_add(1);
        if should_toast {
            self.notifications
                .push(Toast::warn(format!("{kind}: {reason}")));
        }
        self.refresh_ui_snapshot();
    }

    fn validate_common(
        &self,
        stream: &StreamKind,
        meta: &UpdateMeta,
        min_active_generation: u64,
    ) -> Result<(), (RejectionKind, String)> {
        if !self.matches_stream(stream) {
            return Err((
                RejectionKind::InstrumentMismatch,
                format!("unexpected stream {}", stream.ticker_info().instrument_id()),
            ));
        }

        let expected_gen = self.subscription_generation.max(min_active_generation);
        if meta.generation < expected_gen {
            return Err((
                RejectionKind::StaleGeneration,
                format!("generation {} < active {}", meta.generation, expected_gen),
            ));
        }

        if meta.coverage == UpdateCoverage::Stale {
            return Err((
                RejectionKind::StaleTimestamp,
                format!("stale update at {}", meta.exchange_time),
            ));
        }

        Ok(())
    }

    fn stamp_accepted_meta(&mut self, meta: &UpdateMeta) {
        self.last_exchange_time = Some(meta.exchange_time);
        self.last_arrival_time = Some(meta.arrival_time);
        if meta.source_sequence.is_some() {
            self.last_source_sequence = meta.source_sequence;
        }
        self.units = Some(meta.units);
        self.session = Some(meta.session);
        self.coverage = Some(meta.coverage);
    }

    pub fn ingest_live_depth(
        &mut self,
        stream: &StreamKind,
        update_t: UnixMs,
        depth: &Depth,
        meta: UpdateMeta,
        min_active_generation: u64,
    ) -> bool {
        if self.content.is_candle_chart() {
            return self.ingest_candle_depth(stream, update_t, depth, meta, min_active_generation);
        }

        if let Err((kind, reason)) = self.validate_common(stream, &meta, min_active_generation) {
            self.record_rejection(kind, reason, &meta);
            return false;
        }

        if meta.coverage == UpdateCoverage::Snapshot {
            self.content.resync_depth_snapshot(depth, update_t);
            self.depth_sync = DepthSyncStatus::Synced;
            if !self.resume_if_repaired() {
                self.analytics_status = AnalyticsStatus::PausedOnGap {
                    reason: "trades missing; waiting for the next complete batch".to_string(),
                };
            }
            self.last_depth_sequence = meta.source_sequence;
            self.mark_live_connected_on_ingest(stream);
            self.stamp_accepted_meta(&meta);
            self.request_paint();
            self.refresh_ui_snapshot();
            return true;
        }

        if meta.coverage == UpdateCoverage::Gapped {
            self.pause_analytics_on_gap(
                format!("depth coverage gap (seq {:?})", meta.source_sequence),
                true,
            );
            self.record_rejection(
                RejectionKind::CoverageGap,
                "depth coverage gap; awaiting snapshot resync".to_string(),
                &meta,
            );
            return false;
        }

        if self.depth_sync != DepthSyncStatus::Synced {
            self.pause_analytics_on_gap("depth awaiting snapshot", true);
            self.record_rejection(
                RejectionKind::AwaitingSnapshot,
                "incremental depth rejected while awaiting snapshot".to_string(),
                &meta,
            );
            return false;
        }

        if let (Some(last), Some(prev)) = (self.last_depth_sequence, meta.prev_source_sequence)
            && prev > last
        {
            self.pause_analytics_on_gap(
                format!("depth sequence gap: prev {prev} > last {last}"),
                true,
            );
            self.record_rejection(
                RejectionKind::SequenceGap,
                format!("depth sequence gap (prev {prev} > last {last}); awaiting snapshot"),
                &meta,
            );
            return false;
        }

        if meta.prev_source_sequence.is_none()
            && let (Some(last), Some(seq)) = (self.last_depth_sequence, meta.source_sequence)
            && seq > last.saturating_add(1)
        {
            self.pause_analytics_on_gap(
                format!("depth sequence gap: seq {seq} > expected {}", last + 1),
                true,
            );
            self.record_rejection(
                RejectionKind::SequenceGap,
                format!("depth sequence gap (seq {seq} after {last}); awaiting snapshot"),
                &meta,
            );
            return false;
        }

        if let (Some(last), Some(seq)) = (self.last_depth_sequence, meta.source_sequence)
            && seq <= last
        {
            self.record_rejection(
                RejectionKind::StaleTimestamp,
                format!("out-of-order depth sequence {seq} <= {last}"),
                &meta,
            );
            return false;
        }

        self.content.ingest_live_depth(stream, depth, update_t);
        if let Some(seq) = meta.source_sequence {
            self.last_depth_sequence = Some(seq);
        }
        self.mark_live_connected_on_ingest(stream);
        self.stamp_accepted_meta(&meta);
        self.request_paint();
        self.refresh_ui_snapshot();
        true
    }

    /// A candle chart uses depth only for its liquidity layer. Nothing here touches
    /// the chart's analytics, sync or rejection state, and a gap never pauses it.
    fn ingest_candle_depth(
        &mut self,
        stream: &StreamKind,
        update_t: UnixMs,
        depth: &Depth,
        meta: UpdateMeta,
        min_active_generation: u64,
    ) -> bool {
        if self
            .validate_common(stream, &meta, min_active_generation)
            .is_err()
        {
            return false;
        }

        let book = LiquidityBookMeta {
            coverage: meta.coverage,
            sequence: meta.source_sequence,
            prev_sequence: meta.prev_source_sequence,
        };
        let Some(outcome) = self.content.ingest_candle_book(depth, update_t, book) else {
            return false;
        };
        if outcome.redraw {
            self.request_paint();
        }
        if !outcome.accepted {
            return false;
        }
        self.mark_live_connected_on_ingest(stream);
        true
    }

    pub fn ingest_live_trades(
        &mut self,
        stream: &StreamKind,
        buffer: &[Trade],
        update_t: UnixMs,
        meta: UpdateMeta,
        min_active_generation: u64,
    ) -> bool {
        if let Err((kind, reason)) = self.validate_common(stream, &meta, min_active_generation) {
            self.record_rejection(kind, reason, &meta);
            return false;
        }

        let inst_id = stream.ticker_info().instrument_id();
        let last_seq = self.last_trade_sequences.get(&inst_id).copied();
        // A snapshot resynchronizes the sequence chain outright (as for
        // depth): it is accepted regardless of the previous sequence and,
        // on panes without an unsynced book, clears a gap pause.
        if meta.coverage == UpdateCoverage::Snapshot {
            self.unresolved_trades.retain(|pending| pending != stream);
            // Lag/coverage are observed before the payload is ingested.
            self.content.observe_update_meta(stream, &meta);
            self.content.ingest_live_trades(stream, buffer, update_t);
            if let Some(seq) = meta.source_sequence {
                self.last_trade_sequence = Some(seq);
                self.last_trade_sequences.insert(inst_id, seq);
            }
            self.resume_if_repaired();
            self.mark_live_connected_on_ingest(stream);
            self.stamp_accepted_meta(&meta);
            self.request_paint();
            self.refresh_ui_snapshot();
            return true;
        }

        // Duplicate/replayed deliveries must not mutate the tape or the
        // sequence tracking; the rejection stays visible in the snapshot.
        if let (Some(seq), Some(last)) = (meta.source_sequence, last_seq)
            && seq <= last
        {
            self.record_rejection(
                RejectionKind::StaleTimestamp,
                format!("out-of-order trade sequence {seq} <= {last}"),
                &meta,
            );
            return false;
        }

        // A batch that carries its predecessor must chain onto the last
        // sequence; only batches without one are judged by their own seq.
        let sequence_gap = match (meta.prev_source_sequence, meta.source_sequence, last_seq) {
            (Some(prev), _, Some(last)) => prev != last,
            (None, Some(seq), Some(last)) => seq > last.saturating_add(1),
            _ => false,
        };

        let gapped = meta.coverage == UpdateCoverage::Gapped || sequence_gap;
        let mut meta = meta;
        if gapped {
            // The batch holds real executions, so it is ingested: dropping it
            // would make volume and delta wrong. The gap stays visible as
            // paused analytics, gapped coverage, incomplete bars and a gap
            // record.
            let kind = if meta.coverage == UpdateCoverage::Gapped {
                RejectionKind::CoverageGap
            } else {
                RejectionKind::SequenceGap
            };
            meta.coverage = UpdateCoverage::Gapped;
            if !self.unresolved_trades.contains(stream) {
                self.unresolved_trades.push(*stream);
            }
            // Trade gaps leave depth alone: depth has its own sequence chain
            // and resyncs only on a depth gap.
            self.pause_analytics_on_gap(
                format!(
                    "trade gap at seq {:?} (last {last_seq:?})",
                    meta.source_sequence
                ),
                false,
            );
            self.record_rejection(
                kind,
                format!(
                    "trades missing before seq {:?} (last {last_seq:?}); dependent analytics paused",
                    meta.source_sequence
                ),
                &meta,
            );
            self.content.mark_trade_gap(stream, buffer);
        } else if self.analytics_status.is_paused()
            && match last_seq {
                Some(last) => {
                    meta.prev_source_sequence == Some(last)
                        || meta.source_sequence == Some(last.saturating_add(1))
                }
                // Venues without trade numbers report a loss only through
                // coverage, so a complete batch is all there is to wait for.
                None => meta.source_sequence.is_none(),
            }
        {
            // The first batch after the gap ends the trade pause. Ladder and
            // heatmap panes also wait for their depth to be synced.
            self.unresolved_trades.retain(|pending| pending != stream);
            self.resume_if_repaired();
        }

        // Lag/coverage are observed before the payload is ingested.
        self.content.observe_update_meta(stream, &meta);
        self.content.ingest_live_trades(stream, buffer, update_t);
        if let Some(seq) = meta.source_sequence {
            self.last_trade_sequence = Some(seq);
            self.last_trade_sequences.insert(inst_id, seq);
        }
        self.mark_live_connected_on_ingest(stream);
        self.stamp_accepted_meta(&meta);
        self.request_paint();
        self.refresh_ui_snapshot();
        true
    }

    fn flush_study_bars(&mut self) {
        for (stream, rows) in self.pending_study_bars.drain() {
            for bar in rows.into_values() {
                self.content.ingest_live_kline(&stream, &bar);
            }
        }
    }

    fn defers_candles(&self, stream: &StreamKind) -> bool {
        self.analytics_status.is_paused()
            && match (&self.content, stream) {
                (Content::Scanner(Some(_)), _) => true,
                (
                    Content::Kline {
                        chart: Some(chart), ..
                    },
                    StreamKind::Kline { timeframe, .. },
                ) => chart.basis() != Basis::Time(*timeframe),
                _ => false,
            }
    }

    fn apply_candle(&mut self, stream: &StreamKind, bar: &Kline) {
        // Main series can accept raw bars with evaluation disabled. Scanners and
        // auxiliary timeframes cannot, so coalesce their updates until resumption.
        if self.defers_candles(stream) {
            let rows = self.pending_study_bars.entry(*stream).or_default();
            rows.insert(bar.time, *bar);
            if rows.len() > MAX_PENDING_STUDY_BARS {
                rows.pop_first();
            }
        } else {
            self.content.ingest_live_kline(stream, bar);
        }
    }

    pub(crate) fn pending_candle_repair(
        &mut self,
        now: Instant,
    ) -> Option<(StreamKind, uuid::Uuid, UnixMs, UnixMs)> {
        if !self.feed_source.uses_live_transport() {
            return None;
        }
        let (stream, repair) = self
            .candle_repairs
            .iter_mut()
            .find(|(_, repair)| repair.retry_at <= now && repair.next < repair.end)?;
        let StreamKind::Kline { timeframe, .. } = stream else {
            return None;
        };
        let chunk = timeframe
            .to_milliseconds()
            .saturating_mul(fetcher::RECOVERY_CHUNK_KLINES);
        let end = repair.next.saturating_add(chunk).min(repair.end);
        let id = uuid::Uuid::new_v4();
        repair.request = Some((id, end));
        repair.retry_at = now + REPAIR_REQUEST_TIMEOUT;
        Some((*stream, id, repair.next, end))
    }

    pub(crate) fn finish_candle_repair(
        &mut self,
        stream: StreamKind,
        id: uuid::Uuid,
        result: Result<Vec<Kline>, RecoveryError>,
    ) {
        let Some(repair) = self.candle_repairs.get_mut(&stream) else {
            return;
        };
        let Some((_, chunk_end)) = repair.request.take_if(|(request, _)| *request == id) else {
            return;
        };
        if matches!(result, Err(RecoveryError::Incomplete(_))) {
            repair.incomplete += 1;
        }
        let rows = match result {
            Ok(rows) => rows,
            Err(RecoveryError::Incomplete(rows)) if repair.incomplete >= MAX_INCOMPLETE_REPAIRS => {
                self.notifications.push(Toast::warn(
                    "The exchange has no data for some missed candles; the chart keeps the hole"
                        .to_string(),
                ));
                rows
            }
            Err(error) => {
                repair.attempts = repair.attempts.saturating_add(1);
                repair.retry_at = Instant::now() + repair_backoff(repair.attempts);
                if repair.attempts == 3 {
                    let reason = match error {
                        RecoveryError::Invalid(reason) | RecoveryError::Failed(reason) => reason,
                        RecoveryError::Incomplete(_) => "candles are still missing".to_string(),
                    };
                    self.notifications.push(Toast::warn(format!(
                        "Missed candles could not be loaded yet, still trying: {reason}"
                    )));
                }
                return;
            }
        };
        repair.next = chunk_end;
        repair.attempts = 0;
        repair.incomplete = 0;
        repair.retry_at = Instant::now();
        let finished = repair.next >= repair.end;

        self.apply_repaired_candles(&stream, &rows);
        if finished {
            self.candle_repairs.remove(&stream);
            self.unreconciled_klines
                .retain(|pending| *pending != stream);
            self.resume_if_repaired();
        }
        self.request_paint();
        self.refresh_ui_snapshot();
    }

    /// Adds closed candles behind the live one. Studies are paused, so the
    /// chart rebuilds them once on resume and not once per candle.
    fn apply_repaired_candles(&mut self, stream: &StreamKind, rows: &[Kline]) {
        if self.defers_candles(stream) {
            for bar in rows {
                self.apply_candle(stream, bar);
            }
        } else if let StreamKind::Kline {
            ticker_info,
            timeframe,
        } = stream
        {
            self.content.insert_historical_klines(
                [*ticker_info],
                None,
                *timeframe,
                *ticker_info,
                rows,
                false,
                !rows.is_empty(),
            );
        }
    }

    /// Records the candles missing between the last one seen and `bar`.
    /// A second hole before the first is loaded extends it.
    fn note_candle_hole(&mut self, stream: &StreamKind, last: UnixMs, bar: UnixMs, step: u64) {
        let longest = step.saturating_mul(MAX_REPAIR_KLINES);
        let now = Instant::now();
        let repair = self
            .candle_repairs
            .entry(*stream)
            .or_insert_with(|| CandleRepair {
                next: last,
                end: bar,
                request: None,
                attempts: 0,
                incomplete: 0,
                retry_at: now,
            });
        repair.end = repair.end.max(bar);
        if repair.end.as_u64() - repair.next.as_u64() > longest {
            repair.next = repair.end.saturating_sub(longest);
            // The answer to the running request no longer fits.
            repair.request = None;
            repair.retry_at = now;
            self.notifications.push(Toast::warn(
                "Too many candles were missed to load them all; reopen the chart for the older ones"
                    .to_string(),
            ));
        }
        if !self.unreconciled_klines.contains(stream) {
            self.unreconciled_klines.push(*stream);
        }
        self.pause_analytics_on_gap("kline gap unresolved; loading the missed candles", false);
    }

    pub fn ingest_live_kline(
        &mut self,
        stream: &StreamKind,
        kline: &Kline,
        meta: UpdateMeta,
        min_active_generation: u64,
    ) -> bool {
        if let Err((kind, reason)) = self.validate_common(stream, &meta, min_active_generation) {
            self.record_rejection(kind, reason, &meta);
            return false;
        }

        let inst_id = stream.ticker_info().instrument_id();
        let last_seq = self.last_kline_sequences.get(&inst_id).copied();

        // Sequence-less candles carry their own state: a later update of the
        // same candle replaces the earlier one, so only whole candles can be
        // missing. Demo and replay feeds may jump, and have nothing to load.
        let anchor = self.candle_anchors.get(stream).copied();
        let step = match stream {
            StreamKind::Kline { timeframe, .. } => timeframe.to_milliseconds(),
            _ => 0,
        };
        let repairable = meta.source_sequence.is_none()
            && meta.coverage != UpdateCoverage::Snapshot
            && step > 0
            && self.feed_source.uses_live_transport();
        if repairable && !kline.time.as_u64().is_multiple_of(step) {
            // No chart has a place for it, and it proves nothing missing.
            return false;
        }
        let mut meta = meta;
        if repairable && let Some((last, stamp)) = anchor {
            if kline.time < last || (meta.kline_confirmed.is_some() && meta.exchange_time < stamp) {
                return false;
            }
            let hole = kline.time > last
                && (meta.coverage == UpdateCoverage::Gapped
                    || kline.time > last.saturating_add(step)
                    || self.disconnected_streams.contains(stream));
            if hole {
                self.note_candle_hole(stream, last, kline.time, step);
            }
        }
        if repairable && meta.coverage == UpdateCoverage::Gapped {
            // Either recorded above or made good by this very candle.
            meta.coverage = UpdateCoverage::Complete;
        }
        // Snapshot publishers supply a separate recovery contract.
        if meta.coverage == UpdateCoverage::Snapshot {
            self.candle_repairs.remove(stream);
            self.candle_anchors
                .insert(*stream, (kline.time, meta.exchange_time));
            self.unreconciled_klines.retain(|pending| pending != stream);
            // Lag/coverage are observed before the payload is ingested.
            self.content.observe_update_meta(stream, &meta);
            self.apply_candle(stream, kline);
            if let Some(seq) = meta.source_sequence {
                self.last_kline_sequence = Some(seq);
                self.last_kline_sequences.insert(inst_id, seq);
            }
            self.resume_if_repaired();
            self.mark_live_connected_on_ingest(stream);
            self.stamp_accepted_meta(&meta);
            self.request_paint();
            self.refresh_ui_snapshot();
            return true;
        }

        if let (Some(seq), Some(last)) = (meta.source_sequence, last_seq)
            && seq <= last
        {
            self.record_rejection(
                RejectionKind::StaleTimestamp,
                format!("out-of-order kline sequence {seq} <= {last}"),
                &meta,
            );
            return false;
        }

        let prev_gap = meta
            .prev_source_sequence
            .zip(last_seq)
            .is_some_and(|(prev, last)| prev > last);
        let jump_gap = meta
            .source_sequence
            .zip(last_seq)
            .is_some_and(|(seq, last)| seq > last.saturating_add(1));

        if meta.coverage == UpdateCoverage::Gapped || prev_gap || jump_gap {
            let kind = if meta.coverage == UpdateCoverage::Gapped {
                RejectionKind::CoverageGap
            } else {
                RejectionKind::SequenceGap
            };
            if meta.source_sequence.is_none() && !self.unreconciled_klines.contains(stream) {
                self.unreconciled_klines.push(*stream);
            }
            self.pause_analytics_on_gap(
                if meta.source_sequence.is_none() {
                    "kline gap unresolved; reload chart history or await a verified snapshot"
                        .to_string()
                } else {
                    format!(
                        "kline gap at seq {:?} (last {last_seq:?})",
                        meta.source_sequence
                    )
                },
                false,
            );
            // Re-anchor at the gapped update (see `ingest_live_trades`) so a
            // following contiguous delivery resumes instead of gapping forever.
            if let Some(seq) = meta.source_sequence {
                self.last_kline_sequence = Some(seq);
                self.last_kline_sequences.insert(inst_id, seq);
            }
            self.record_rejection(
                kind,
                format!(
                    "kline gap (seq {:?}); dependent analytics paused",
                    meta.source_sequence
                ),
                &meta,
            );
            return false;
        }

        let resumed = self.analytics_status.is_paused()
            && self.unresolved_trades.is_empty()
            && self.unreconciled_klines.is_empty()
            && last_seq.is_some_and(|last| {
                meta.prev_source_sequence == Some(last)
                    || meta.source_sequence == Some(last.saturating_add(1))
            });
        if resumed {
            self.resume_if_repaired();
        }

        // Lag/coverage are observed before the payload is ingested.
        self.content.observe_update_meta(stream, &meta);
        self.apply_candle(stream, kline);
        self.candle_anchors
            .insert(*stream, (kline.time, meta.exchange_time));
        if let Some(seq) = meta.source_sequence {
            self.last_kline_sequence = Some(seq);
            self.last_kline_sequences.insert(inst_id, seq);
        }
        self.mark_live_connected_on_ingest(stream);
        self.stamp_accepted_meta(&meta);
        self.request_paint();
        self.refresh_ui_snapshot();
        true
    }

    pub fn accepts_fetched_data(
        &mut self,
        req_id: Option<uuid::Uuid>,
        ticker_info: TickerInfo,
        is_batches_done: bool,
    ) -> bool {
        if let Some(id) = req_id {
            let Some(&fetch_gen) = self.active_fetch_generations.get(&id) else {
                let meta = UpdateMeta::new(
                    0,
                    ticker_info,
                    UnixMs::ZERO,
                    UnixMs::now(),
                    None,
                    None,
                    UpdateCoverage::Stale,
                );
                self.record_rejection(
                    RejectionKind::StaleGeneration,
                    format!(
                        "fetched batch for unknown request {id} (active gen {})",
                        self.subscription_generation
                    ),
                    &meta,
                );
                return false;
            };

            if fetch_gen < self.subscription_generation {
                self.active_fetch_generations.remove(&id);
                let meta = UpdateMeta::new(
                    fetch_gen,
                    ticker_info,
                    UnixMs::ZERO,
                    UnixMs::now(),
                    None,
                    None,
                    UpdateCoverage::Stale,
                );
                self.record_rejection(
                    RejectionKind::StaleGeneration,
                    format!(
                        "fetched batch gen {fetch_gen} < active {}",
                        self.subscription_generation
                    ),
                    &meta,
                );
                return false;
            }

            if is_batches_done {
                self.active_fetch_generations.remove(&id);
            }
        }

        let target_id = ticker_info.instrument_id();
        let instrument_allowed = self
            .streams
            .ready_iter()
            .is_some_and(|mut it| it.any(|s| s.ticker_info().instrument_id() == target_id))
            || self.selected_instrument == Some(target_id);
        if !instrument_allowed {
            let meta = UpdateMeta::new(
                self.subscription_generation,
                ticker_info,
                UnixMs::ZERO,
                UnixMs::now(),
                None,
                None,
                UpdateCoverage::Stale,
            );
            self.record_rejection(
                RejectionKind::InstrumentMismatch,
                format!(
                    "fetched data for {} while pane owns {:?}",
                    target_id, self.selected_instrument
                ),
                &meta,
            );
            return false;
        }

        true
    }

    pub fn stream_pair(&self) -> Option<TickerInfo> {
        self.streams.find_ready_map(|stream| match stream {
            StreamKind::Kline { ticker_info, .. } => Some(*ticker_info),
            StreamKind::Depth { ticker_info, .. } => Some(*ticker_info),
            StreamKind::Trades { ticker_info, .. } => Some(*ticker_info),
        })
    }

    pub(crate) fn sync_desired_streams(&mut self) -> bool {
        let Some(desired) = (match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart.desired_streams()),
            Content::Scanner(Some(panel)) => Some(panel.desired_streams()),
            _ => None,
        }) else {
            return false;
        };

        let ResolvedStream::Ready(streams) = &mut self.streams else {
            return false;
        };
        if *streams == desired {
            return false;
        }
        self.disconnected_streams
            .retain(|stream| desired.contains(stream));
        self.unreconciled_klines
            .retain(|stream| desired.contains(stream));
        self.pending_study_bars
            .retain(|stream, _| desired.contains(stream));
        self.unresolved_trades
            .retain(|stream| desired.contains(stream));
        let kline_pause = matches!(&self.analytics_status, AnalyticsStatus::PausedOnGap { reason } if reason.starts_with("kline gap unresolved"));
        self.candle_anchors
            .retain(|stream, _| desired.contains(stream));
        self.candle_repairs
            .retain(|stream, _| desired.contains(stream));
        *streams = desired;
        if kline_pause {
            self.resume_if_repaired();
        }
        if !self.analytics_status.is_paused() {
            self.flush_study_bars();
        }
        true
    }

    pub fn stream_pair_kind(&self) -> Option<StreamPairKind> {
        let ready_streams = self.streams.ready_iter()?;
        let mut unique = vec![];

        for stream in ready_streams {
            let ticker = stream.ticker_info();
            if !unique.contains(&ticker) {
                unique.push(ticker);
            }
        }

        match unique.len() {
            0 => None,
            1 => Some(StreamPairKind::SingleSource(unique[0])),
            _ => Some(StreamPairKind::MultiSource(unique)),
        }
    }

    /// Pane-local selection entry point: bumps only this pane's generation.
    /// Safe without dashboard involvement because the dashboard allocator
    /// scans pane generations (`next_subscription_generation`) and
    /// `market_subscriptions` tags each stream with its owning panes'
    /// generations, so streams created here are never tagged stale.
    pub fn set_content_and_streams(
        &mut self,
        tickers: Vec<TickerInfo>,
        kind: ContentKind,
    ) -> Vec<StreamKind> {
        let generation = if tickers
            .first()
            .is_some_and(|ticker| self.selected_instrument == Some(ticker.instrument_id()))
        {
            self.subscription_generation.max(1)
        } else {
            self.subscription_generation.saturating_add(1).max(1)
        };
        self.set_content_and_streams_with_generation(tickers, kind, generation)
    }

    pub fn set_content_and_streams_for_source(
        &mut self,
        tickers: Vec<TickerInfo>,
        kind: ContentKind,
        generation: u64,
        source: FeedSource,
    ) -> Vec<StreamKind> {
        let streams = self.set_content_and_streams_with_generation(tickers, kind, generation);
        self.feed_source = if kind == ContentKind::Starter || streams.is_empty() {
            FeedSource::None
        } else {
            source
        };
        self.sync_content_feed_source();
        self.refresh_ui_snapshot();
        streams
    }

    pub fn set_content_and_streams_with_generation(
        &mut self,
        tickers: Vec<TickerInfo>,
        kind: ContentKind,
        generation: u64,
    ) -> Vec<StreamKind> {
        // Never downgrade the generation, and always advance it on an
        // instrument change so in-flight updates for the previous
        // instrument (or a previous switch back to this one) are rejected.
        let generation = if tickers.first().is_some_and(|ticker| {
            self.selected_instrument
                .is_some_and(|selected| selected != ticker.instrument_id())
        }) {
            generation.max(self.subscription_generation.saturating_add(1))
        } else {
            generation.max(self.subscription_generation.max(1))
        };
        if self.content.kind() != kind {
            self.close_inspector();
            self.settings.selected_basis = None;
            self.settings.tick_multiply = None;
        }

        if kind == ContentKind::Starter || tickers.is_empty() {
            self.clear_for_instrument_switch(generation);
            self.feed_source = FeedSource::None;
            self.selected_instrument = None;
            self.units = None;
            self.content = Content::placeholder(kind);
            self.disconnected_streams.clear();
            self.streams = ResolvedStream::Ready(Vec::new());
            self.reconcile_inspector();
            self.refresh_ui_snapshot();
            return Vec::new();
        }

        let base_ticker = tickers[0];
        let prev_base_ticker = self.stream_pair();

        let derived_plan = PaneSetup::new(
            kind,
            base_ticker,
            prev_base_ticker,
            self.settings.selected_basis,
            self.settings.tick_multiply,
        );

        self.settings.selected_basis = derived_plan.basis;
        self.settings.tick_multiply = derived_plan.tick_multiplier;

        let mut scanner_prior_lag: Option<(UnixMs, UnixMs)> = None;
        let (content, streams) = {
            let depth_stream = |derived_plan: &PaneSetup| StreamKind::Depth {
                ticker_info: derived_plan.ticker_info,
                depth_aggr: derived_plan.depth_aggr,
                push_freq: derived_plan.push_freq,
            };
            let trades_stream = |derived_plan: &PaneSetup| StreamKind::Trades {
                ticker_info: derived_plan.ticker_info,
            };

            match kind {
                ContentKind::CandlestickChart => {
                    let tickers = if derived_plan.basis.is_some_and(|basis| !basis.is_time()) {
                        vec![tickers[0]]
                    } else {
                        tickers.to_vec()
                    };

                    let content = Content::new_kline(&self.content, &tickers, &self.settings);
                    let streams = match &content {
                        Content::Kline {
                            chart: Some(chart), ..
                        } => chart.desired_streams(),
                        _ => Vec::new(),
                    };

                    (content, streams)
                }
                ContentKind::TimeAndSales => {
                    let config = self
                        .settings
                        .visual_config
                        .clone()
                        .and_then(|cfg| cfg.time_and_sales());
                    let content =
                        Content::TimeAndSales(Some(Box::new(TimeAndSales::new(config, &tickers))));

                    let streams = tickers
                        .iter()
                        .map(|ticker_info| StreamKind::Trades {
                            ticker_info: *ticker_info,
                        })
                        .collect();

                    (content, streams)
                }
                ContentKind::Ladder => {
                    let config = self
                        .settings
                        .visual_config
                        .clone()
                        .and_then(|cfg| cfg.ladder());
                    let content = Content::Ladder(Some(Box::new(Ladder::new(
                        config,
                        derived_plan.ticker_info,
                        derived_plan.price_step,
                    ))));

                    let streams = vec![depth_stream(&derived_plan), trades_stream(&derived_plan)];

                    (content, streams)
                }
                ContentKind::ShaderHeatmap => {
                    let basis = derived_plan
                        .basis
                        .unwrap_or(Basis::default_heatmap_time(Some(derived_plan.ticker_info)));

                    let config = self
                        .settings
                        .visual_config
                        .clone()
                        .and_then(|cfg| cfg.heatmap());

                    let indicators = self
                        .content
                        .heatmap_indicator_config()
                        .cloned()
                        .unwrap_or_default();
                    let content = Content::ShaderHeatmap(HeatmapContent::Active(Box::new(
                        HeatmapShader::new(
                            basis,
                            derived_plan.price_step,
                            base_ticker,
                            config,
                            indicators,
                        ),
                    )));

                    let streams = vec![depth_stream(&derived_plan), trades_stream(&derived_plan)];

                    (content, streams)
                }
                ContentKind::Scanner => {
                    // No series exists at creation: production zones are
                    // seeded by scanning the klines this pane subscribes
                    // to on their first ingest (`Scanner::ingest_kline`,
                    // live and historical), which fills the same zones
                    // the ranked rows are computed from.
                    let panel = Scanner::new(&tickers);
                    // Capture the actual prior lag now, before the
                    // instrument switch below clears the pane
                    // timestamps (and the fresh panel). Only when
                    // this pane already accepted an update (both
                    // timestamps present) is there a measured lag to
                    // carry over; otherwise it stays explicitly
                    // unknown — no zero sample is synthesized.
                    // Coverage is never carried over here: no update
                    // has arrived for the new watchlist yet, so
                    // coverage stays missing until a real update for
                    // a watched instrument lands. The captured lag
                    // is applied to the new panel after
                    // `clear_for_instrument_switch`, before the
                    // resolved streams are returned for subscription.
                    scanner_prior_lag = match (self.last_exchange_time, self.last_arrival_time) {
                        (Some(exchange_time), Some(arrival_time)) => {
                            Some((exchange_time, arrival_time))
                        }
                        _ => None,
                    };
                    let streams = panel.desired_streams();
                    (Content::Scanner(Some(Box::new(panel))), streams)
                }
                ContentKind::Starter => (Content::Starter, Vec::new()),
            }
        };

        self.content.clear_stale_state();
        self.content = content;
        self.reconcile_inspector();
        self.disconnected_streams
            .retain(|stream| streams.contains(stream));
        self.streams = ResolvedStream::Ready(streams.clone());
        // Preserve the pane's existing feed mode across reconfiguration:
        // DEMO/REPLAY/PAPER panes stay in their mode (the demo pipeline
        // feeds whatever streams the new content declares), while `None`
        // and live panes become disconnected live until a stream delivers.
        self.feed_source = self.feed_source.resolved_content_source();
        self.sync_content_feed_source();
        self.selected_instrument = Some(base_ticker.instrument_id());
        self.units = Some(base_ticker.tick_lot_units());
        self.clear_for_instrument_switch(generation);
        // `clear_for_instrument_switch` cleared the fresh panel via
        // `clear_stale_state`; restore the captured actual prior lag
        // as the single snapshot sample (still before the caller
        // subscribes to the returned streams). Without an actual
        // prior pair nothing is applied and the lag stays unknown.
        if let Some((exchange_time, arrival_time)) = scanner_prior_lag
            && let Content::Scanner(Some(panel)) = &mut self.content
        {
            panel.record_prior_event_lag(exchange_time, arrival_time);
        }

        streams
    }

    pub fn insert_hist_open_interest(
        &mut self,
        req_id: Option<uuid::Uuid>,
        ticker_info: TickerInfo,
        series: &OpenInterestSeries,
    ) {
        if !self.accepts_fetched_data(req_id, ticker_info, true) {
            return;
        }
        self.content
            .insert_historical_open_interest(req_id, ticker_info, series);
    }

    pub fn insert_hist_klines(
        &mut self,
        req_id: Option<uuid::Uuid>,
        timeframe: Timeframe,
        ticker_info: TickerInfo,
        klines: &[Kline],
        is_batches_done: bool,
        has_data: bool,
    ) {
        if !self.accepts_fetched_data(req_id, ticker_info, is_batches_done) {
            return;
        }
        self.content.insert_historical_klines(
            self.streams
                .ready_iter()
                .into_iter()
                .flatten()
                .map(|stream| stream.ticker_info()),
            req_id,
            timeframe,
            ticker_info,
            klines,
            is_batches_done,
            has_data,
        );
    }

    pub fn apply_fetch_failure(&mut self, req_id: uuid::Uuid) -> bool {
        self.active_fetch_generations.remove(&req_id);
        self.content.apply_fetch_failure(req_id)
    }

    pub fn apply_trade_fetch_no_data(
        &mut self,
        ticker_info: TickerInfo,
        req_id: uuid::Uuid,
        is_batches_done: bool,
    ) -> bool {
        if !self.accepts_fetched_data(Some(req_id), ticker_info, is_batches_done) {
            return false;
        }
        self.content.apply_trade_fetch_no_data(ticker_info, req_id)
    }

    /// Whether this pane is a live (initialized) candlestick/footprint chart.
    pub fn has_active_kline_chart(&self) -> bool {
        matches!(self.content, Content::Kline { chart: Some(_), .. })
    }

    /// Footprint config of a candlestick pane, whether the chart is live or
    /// still parked on its persisted layout.
    fn footprint_config(&self) -> Option<data::chart::kline::FootprintConfig> {
        match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart.footprint_config()),
            Content::Kline {
                chart: None,
                layout: Some(layout),
            } => Some(layout.settings.options.footprint),
            _ => None,
        }
    }

    pub fn footprint_cluster_kind(&self) -> Option<ClusterKind> {
        self.footprint_config().map(|cfg| cfg.cluster_kind)
    }

    pub fn is_orderflow_footprint(&self) -> bool {
        self.footprint_config()
            .is_some_and(|cfg| cfg.visible && cfg.cluster_kind == ClusterKind::BidAsk)
    }

    pub fn basis(&self) -> Option<Basis> {
        match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart.basis()),
            _ => self.settings.selected_basis,
        }
    }

    pub fn tick_grouping_label(&self) -> Option<String> {
        match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(format!("{} × min tick", chart.tick_multiplier())),
            _ => self
                .settings
                .tick_multiply
                .map(|multiplier| format!("{multiplier} × min tick")),
        }
    }

    pub fn last_tick_instant(&self) -> Option<Instant> {
        self.content.last_tick()
    }

    /// Reset the footprint chart viewport to fit its data. No-op unless this
    /// pane holds a live chart.
    pub fn fit_footprint(&mut self) -> bool {
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        {
            chart.fit_footprint();
            true
        } else {
            false
        }
    }

    /// The templates of the live chart, or `None` when the pane holds no chart.
    pub fn template_status(&self) -> Option<super::TemplateStatus> {
        match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart.template_status()),
            _ => None,
        }
    }

    /// Applies a template to the live chart and runs the same follow-up as a
    /// study toggle: stream sync and any fetch it asks for.
    pub fn apply_template(&mut self, template: super::ChartTemplate) -> Option<Effect> {
        let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        else {
            return None;
        };
        let action = chart.apply_template(template);
        self.finish_kline_action(action)
    }

    /// Switch the footprint cluster kind (and make the footprint visible).
    /// No-op unless this pane holds a live chart.
    pub fn set_footprint_cluster(&mut self, kind: ClusterKind) -> bool {
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        {
            let _ = chart.apply_command(ChartCommand::SetFootprintClusterKind { kind });
            let _ = chart.apply_command(ChartCommand::SetFootprintVisible { visible: true });
            true
        } else {
            false
        }
    }

    fn has_stream(&self) -> bool {
        match &self.streams {
            ResolvedStream::Ready(streams) => !streams.is_empty(),
            ResolvedStream::Waiting { streams, .. } => !streams.is_empty(),
            ResolvedStream::Blocked { streams, .. } => !streams.is_empty(),
        }
    }

    /// Options offered by the in-pane content picker and the kind it shows
    /// selected. The picker is offered on active panes (title bar) as well
    /// as on Starter panes (centred in the body), so any pane — including
    /// the orderflow right column — can be switched to another content
    /// kind without recreating the pane. Active panes exclude `Starter`:
    /// emptying a pane is `ReplacePane`'s canonical reset, not a content switch.
    pub(crate) fn content_picker_options(&self) -> (Vec<ContentKind>, ContentKind) {
        let options = if matches!(self.content, Content::Starter) {
            ContentKind::ALL.to_vec()
        } else {
            ContentKind::ALL
                .into_iter()
                .filter(|kind| *kind != ContentKind::Starter)
                .collect()
        };
        (options, self.content.kind())
    }

    pub fn view<'a>(
        &'a self,
        id: pane_grid::Pane,
        panes: usize,
        is_focused: bool,
        maximized: bool,
        window: window::Id,
        main_window: &'a Window,
        timezone: UserTimezone,
        pixel_ratio: PixelRatio,
        tickers_table: &'a TickersTable,
        theme: &'a ThemeState,
        chart_resources: &'a SharedChartResources,
    ) -> pane_grid::Content<'a, Message, Theme, Renderer> {
        // The title-bar left side is built by `pane_title_left` inside a
        // `responsive` at assembly time (below), so picker width, ticker
        // label, notice text and modifiers shrink to the pane's measured
        // width instead of overflowing into the pane controls (notably
        // the right column of a three-pane workspace at 1366px). The
        // source badge label is resolved exactly once here and passed in;
        // the badge itself is never elided or hidden.
        let badge_label = self.source_badge_label();

        let modifier: Option<modal::stream::Modifier> = self.modal.clone().and_then(|m| {
            if let Modal::StreamModifier(modifier) = m {
                Some(modifier)
            } else {
                None
            }
        });

        let compact_controls = if self.modal == Some(Modal::Controls) {
            Some(
                container(self.view_controls(id, panes, maximized, window != main_window.id))
                    .style(style::chart_modal)
                    .into(),
            )
        } else {
            None
        };

        let uninitialized_base = |kind: ContentKind| -> Element<'a, Message> {
            match &self.streams {
                ResolvedStream::Waiting { streams, .. } if !streams.is_empty() => {
                    center(text("Waiting for metadata…").size(crate::style::text_size::TITLE))
                        .into()
                }
                ResolvedStream::Ready(streams) if !streams.is_empty() => center(
                    text("Waiting for pane initialization...").size(crate::style::text_size::TITLE),
                )
                .into(),
                ResolvedStream::Blocked {
                    streams, reason, ..
                } => {
                    let blocked_exchanges = streams
                        .iter()
                        .map(|s| s.exchange())
                        .collect::<std::collections::BTreeSet<_>>();

                    center(
                        column![
                            text(format!(
                                "Couldn't resolve streams for {}",
                                blocked_exchanges
                                    .iter()
                                    .map(|v| v.to_string())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                            .size(crate::style::text_size::SECTION),
                            text((if reason.is_empty() { "" } else { reason }).to_string())
                                .size(crate::style::text_size::BODY),
                        ]
                        .spacing(8)
                        .align_x(Alignment::Center),
                    )
                    .into()
                }
                _ => {
                    let content = column![
                        text(kind.to_string()).size(crate::style::text_size::TITLE),
                        text("No ticker selected").size(crate::style::text_size::SECTION)
                    ]
                    .spacing(8)
                    .align_x(Alignment::Center);

                    center(content).into()
                }
            }
        };

        let base = match &self.content {
            Content::Starter => {
                let (options, _) = self.content_picker_options();
                let content_picklist =
                    pick_list(options, Some(ContentKind::Starter), move |kind| {
                        Message::PaneEvent(id, Event::ContentSelected(kind))
                    });

                let base: Element<_> = widget::toast::Manager::new(
                    center(
                        column![
                            text("Choose a view to get started")
                                .size(crate::style::text_size::TITLE),
                            content_picklist
                        ]
                        .align_x(Alignment::Center)
                        .spacing(12),
                    ),
                    self.notifications.toasts(),
                    Alignment::End,
                    move |msg| Message::PaneEvent(id, Event::DeleteNotification(msg)),
                )
                .into();

                base
            }
            Content::TimeAndSales(panel) => {
                if let Some(panel) = panel {
                    panel.view(timezone).map(move |message| {
                        Message::PaneEvent(id, Event::TimeAndSalesInteraction(message))
                    })
                } else {
                    uninitialized_base(ContentKind::TimeAndSales)
                }
            }
            Content::Ladder(panel) => {
                if let Some(panel) = panel {
                    panel.view(timezone).map(move |message| {
                        Message::PaneEvent(id, Event::LadderInteraction(message))
                    })
                } else {
                    uninitialized_base(ContentKind::Ladder)
                }
            }
            Content::Scanner(panel) => {
                if let Some(panel) = panel {
                    panel.view(timezone).map(move |message| {
                        Message::PaneEvent(id, Event::ScannerInteraction(message))
                    })
                } else {
                    uninitialized_base(ContentKind::Scanner)
                }
            }
            Content::Kline { chart, .. } => {
                if let Some(chart) = chart {
                    chart
                        .view(timezone, pixel_ratio, theme, self.inspector.is_some())
                        .map(move |message| {
                            Message::PaneEvent(id, Event::KlineInteraction(message))
                        })
                } else {
                    uninitialized_base(ContentKind::CandlestickChart)
                }
            }
            Content::ShaderHeatmap(heatmap) => {
                if let HeatmapContent::Active(chart) = heatmap {
                    HeatmapShader::view(chart, timezone, pixel_ratio).map(move |message| {
                        Message::PaneEvent(id, Event::HeatmapShaderInteraction(message))
                    })
                } else {
                    uninitialized_base(ContentKind::ShaderHeatmap)
                }
            }
        };

        let body =
            self.compose_stack_view(base, id, compact_controls, tickers_table, chart_resources);

        let body = column![
            iced::widget::rule::horizontal(1.0).style(style::split_ruler),
            body,
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        let content = pane_grid::Content::new(body)
            .style(move |theme| style::pane_background(theme, is_focused));

        let top_right_buttons = {
            let compact_control = container(
                button(
                    text("...")
                        .size(crate::style::text_size::EMPHASIS)
                        .align_y(Alignment::End),
                )
                .on_press(Message::PaneEvent(id, Event::ShowModal(Modal::Controls)))
                .style(move |theme, status| {
                    style::button::transparent(theme, status, self.modal == Some(Modal::Controls))
                }),
            )
            .align_y(Alignment::Center)
            .padding(4);

            if self.modal == Some(Modal::Controls) {
                pane_grid::Controls::new(compact_control)
            } else {
                pane_grid::Controls::dynamic(
                    self.view_controls(id, panes, maximized, window != main_window.id),
                    compact_control,
                )
            }
        };

        // `responsive` measures the width the pane actually allocates to
        // the left side of the title bar; the Fill container makes the
        // title bar give the left side the space remaining after its
        // controls, so `size.width` is that remaining budget (not the
        // row's intrinsic width). The builder then picks picker width,
        // ticker-label form, notice length and modifier visibility from
        // the tier for that budget.
        let title_left = container(responsive(move |size| {
            self.pane_title_left(id, title_bar_tier(size.width), badge_label, &modifier)
                .padding(padding::left(4))
                .align_y(Alignment::Center)
                .spacing(8)
                .height(Length::Fixed(32.0))
                .into()
        }))
        .width(Length::Fill)
        .height(Length::Fixed(32.0));

        let title_bar = pane_grid::TitleBar::new(title_left)
            .controls(top_right_buttons)
            .style(style::pane_title_bar);

        content.title_bar(if self.modal.is_none() && self.inspector.is_none() {
            title_bar
        } else {
            title_bar.always_show_controls()
        })
    }

    pub fn update(
        &mut self,
        msg: Event,
        chart_settings: &mut ChartSettings,
        chart_resources: &SharedChartResources,
    ) -> Option<Effect> {
        let effect = self.update_event(msg, chart_settings, chart_resources);
        self.reconcile_inspector();
        effect
    }

    fn update_event(
        &mut self,
        msg: Event,
        chart_settings: &mut ChartSettings,
        chart_resources: &SharedChartResources,
    ) -> Option<Effect> {
        match msg {
            Event::PresetEditor(message) => {
                let Content::Kline {
                    chart: Some(chart), ..
                } = &self.content
                else {
                    return None;
                };
                let action = self
                    .preset_editor
                    .update(message, chart_resources.presets(), chart);
                return self.apply_preset_editor_action(action, chart_resources.presets());
            }
            Event::ShowModal(requested_modal) => {
                return self.show_modal_with_focus(requested_modal);
            }
            Event::HideModal => {
                self.modal = None;
            }
            Event::ContentSelected(kind) => {
                self.close_inspector();
                self.active_fetch_generations.clear();
                self.content = Content::placeholder(kind);
                self.settings.visual_config = None;

                if !matches!(kind, ContentKind::Starter) {
                    self.disconnected_streams.clear();
                    self.streams = ResolvedStream::waiting(vec![]);
                    let modal = Modal::MiniTickersList(MiniPanel::new());

                    if let Some(effect) = self.show_modal_with_focus(modal) {
                        return Some(effect);
                    }
                } else {
                    // Defensive reset if Starter is sent anyway (the active
                    // picker no longer offers it): like `ReplacePane`, drop
                    // subscriptions/instrument/feed mode, refresh the
                    // snapshot, and ask the dashboard to refresh streams.
                    self.clear_for_instrument_switch(self.subscription_generation);
                    self.modal = None;
                    self.disconnected_streams.clear();
                    self.streams = ResolvedStream::Ready(Vec::new());
                    self.selected_instrument = None;
                    self.units = None;
                    self.feed_source = FeedSource::None;
                    self.sync_content_feed_source();
                    self.refresh_ui_snapshot();
                    return Some(Effect::RefreshStreams);
                }
            }
            Event::KlineInteraction(message) => {
                if matches!(
                    message,
                    content::kline::Message::Chart(
                        widget::chart::kline::KlineWidgetEvent::EscapePressed
                    )
                ) && (self.modal.take().is_some() || self.go_back())
                {
                    return None;
                }
                let action = match &mut self.content {
                    Content::Kline { chart: Some(c), .. } => c.update(message, chart_settings),
                    _ => None,
                };
                return self.finish_kline_action(action);
            }
            Event::Settings(message) => return self.update_settings(message),
            Event::LadderInteraction(message) => {
                if let Content::Ladder(Some(panel)) = &mut self.content {
                    panel.update(message);
                }
            }
            Event::TimeAndSalesInteraction(message) => {
                if let Content::TimeAndSales(Some(panel)) = &mut self.content
                    && let Some(content::timesales::Action::Jump {
                        instrument,
                        time,
                        price,
                    }) = panel.update(message)
                {
                    return Some(Effect::TapeJump {
                        instrument,
                        time,
                        price,
                    });
                }
            }
            Event::ScannerInteraction(message) => {
                let is_row_selection = matches!(message, content::scanner::Message::RowSelected(_));
                if let Content::Scanner(Some(panel)) = &mut self.content {
                    panel.update(message);
                    if is_row_selection {
                        return Some(Effect::ScannerZoneSelected(panel.selected_highlight()));
                    }
                }
            }
            Event::DeleteNotification(idx) => {
                self.notifications.remove(idx);
            }
            Event::StreamModifierChanged(message) => {
                if let Some(Modal::StreamModifier(mut modifier)) = self.modal.take() {
                    let mut effect: Option<Effect> = None;

                    if let Some(action) = modifier.update(message) {
                        match action {
                            modal::stream::Action::TabSelected(tab) => {
                                modifier.tab = tab;
                            }
                            modal::stream::Action::TicksizeSelected(tm) => {
                                modifier.update_kind_with_multiplier(tm);
                                self.settings.tick_multiply = Some(tm);

                                if let Some(ticker) = self.stream_pair() {
                                    match &mut self.content {
                                        Content::Ladder(Some(p)) => {
                                            p.set_tick_size(tm.multiply_with_min_tick_step(ticker));
                                        }
                                        Content::ShaderHeatmap(HeatmapContent::Active(c)) => {
                                            let saved_config = c.config;
                                            **c = HeatmapShader::new(
                                                c.basis,
                                                tm.multiply_with_min_tick_step(ticker),
                                                c.ticker_info,
                                                Some(saved_config),
                                                c.indicator_config().clone(),
                                            );
                                        }
                                        Content::Kline { chart: Some(c), .. } => {
                                            let _ =
                                                c.apply_command(ChartCommand::SetTickMultiplier {
                                                    multiplier: tm,
                                                });
                                        }
                                        _ => {}
                                    }
                                }

                                let is_client = self
                                    .stream_pair()
                                    .map(|ti| ti.exchange().is_depth_client_aggr())
                                    .unwrap_or(false);

                                // A candle chart's book does not follow the chart's tick size.
                                if !self.content.is_candle_chart()
                                    && let Some(mut it) = self.streams.ready_iter_mut()
                                {
                                    for s in &mut it {
                                        if let StreamKind::Depth { depth_aggr, .. } = s {
                                            *depth_aggr = if is_client {
                                                StreamTicksize::Client
                                            } else {
                                                StreamTicksize::ServerSide(tm)
                                            };
                                        }
                                    }
                                }
                                if !is_client {
                                    effect = Some(Effect::RefreshStreams);
                                }
                            }
                            modal::stream::Action::BasisSelected(new_basis) => {
                                modifier.update_kind_with_basis(new_basis);
                                self.settings.selected_basis = Some(new_basis);

                                match &mut self.content {
                                    Content::ShaderHeatmap(HeatmapContent::Active(c)) => {
                                        let saved_config = c.config;
                                        **c = HeatmapShader::new(
                                            new_basis,
                                            c.tick_size(),
                                            c.ticker_info,
                                            Some(saved_config),
                                            c.indicator_config().clone(),
                                        );

                                        if let Some(stream_type) =
                                            self.streams.ready_iter_mut().and_then(|mut it| {
                                                it.find(|s| matches!(s, StreamKind::Depth { .. }))
                                            })
                                            && let StreamKind::Depth {
                                                push_freq,
                                                ticker_info,
                                                ..
                                            } = stream_type
                                            && ticker_info.exchange().is_custom_push_freq()
                                        {
                                            match new_basis {
                                                Basis::Time(tf) => {
                                                    *push_freq = exchange::PushFrequency::Custom(tf)
                                                }
                                                Basis::Tick(_) | Basis::Bar(_) => {
                                                    *push_freq =
                                                        exchange::PushFrequency::ServerDefault
                                                }
                                            }
                                        }

                                        effect = Some(Effect::RefreshStreams);
                                    }
                                    Content::Kline { chart: Some(c), .. } => {
                                        self.active_fetch_generations.clear();
                                        let action =
                                            c.apply_command(ChartCommand::SetBasis(new_basis));
                                        let stream_plan_changed = self.sync_desired_streams();

                                        if let Some(super::ChartAction::RequestFetch(fetch)) =
                                            action
                                        {
                                            effect = Some(Effect::RequestFetch(fetch));
                                        } else if stream_plan_changed {
                                            effect = Some(Effect::RefreshStreams);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    self.modal = Some(Modal::StreamModifier(modifier));

                    if let Some(e) = effect {
                        return Some(e);
                    }
                }
            }
            Event::HeatmapShaderInteraction(message) => {
                if let Content::ShaderHeatmap(HeatmapContent::Active(c)) = &mut self.content {
                    c.update(message);
                }
            }
            Event::HeatmapBackground(message) => {
                if let Content::ShaderHeatmap(HeatmapContent::Active(chart)) = &mut self.content {
                    chart.update_background(message);
                }
            }
            Event::MiniTickersListInteraction(message) => {
                if let Some(Modal::MiniTickersList(ref mut mini_panel)) = self.modal
                    && let Some(action) = mini_panel.update(message)
                {
                    self.modal = Some(Modal::MiniTickersList(mini_panel.clone()));

                    let crate::modal::pane::mini_tickers_list::Action::RowSelected(sel) = action;
                    match sel {
                        RowSelection::Add(ti) => {
                            if matches!(self.content, Content::TimeAndSales(Some(_))) {
                                return self.change_timesales_ticker(sel);
                            }
                            if matches!(self.content, Content::Scanner(Some(_))) {
                                return self.change_scanner_ticker(sel);
                            }
                            if let Content::Kline { chart: Some(c), .. } = &mut self.content {
                                if !c.basis().is_time() {
                                    return None;
                                }

                                let _ =
                                    c.apply_command(ChartCommand::AddTicker { ticker_info: ti });
                                if self.sync_desired_streams() {
                                    return Some(Effect::RefreshStreams);
                                }
                            }
                        }
                        RowSelection::Remove(ti) => {
                            if matches!(self.content, Content::TimeAndSales(Some(_))) {
                                return self.change_timesales_ticker(sel);
                            }
                            if matches!(self.content, Content::Scanner(Some(_))) {
                                return self.change_scanner_ticker(sel);
                            }
                            if let Content::Kline { chart: Some(c), .. } = &mut self.content {
                                let _ =
                                    c.apply_command(ChartCommand::RemoveTicker { ticker_info: ti });
                                if self.sync_desired_streams() {
                                    return Some(Effect::RefreshStreams);
                                }
                            }
                        }
                        RowSelection::Switch(ti) => {
                            return Some(Effect::SwitchTickersInGroup(ti));
                        }
                    }
                }
            }
        }
        None
    }

    fn change_timesales_ticker(&mut self, selection: RowSelection) -> Option<Effect> {
        let ResolvedStream::Ready(streams) = &mut self.streams else {
            return None;
        };
        match selection {
            RowSelection::Add(ticker_info) => {
                let target_id = ticker_info.instrument_id();
                if streams
                    .iter()
                    .any(|stream| stream.ticker_info().instrument_id() == target_id)
                {
                    return None;
                }
                streams.push(StreamKind::Trades { ticker_info });
            }
            RowSelection::Remove(ticker_info) => {
                let target_id = ticker_info.instrument_id();
                if streams
                    .first()
                    .is_some_and(|stream| stream.ticker_info().instrument_id() == target_id)
                {
                    return None;
                }
                let previous_len = streams.len();
                streams.retain(|stream| stream.ticker_info().instrument_id() != target_id);
                if streams.len() == previous_len {
                    return None;
                }
            }
            RowSelection::Switch(_) => return None,
        }

        if let Content::TimeAndSales(Some(panel)) = &mut self.content {
            let tickers: Vec<_> = streams.iter().map(|stream| stream.ticker_info()).collect();
            panel.set_sources(&tickers);
        }
        self.refresh_ui_snapshot();
        Some(Effect::RefreshStreams)
    }

    /// Scanner watchlist add/remove (tickers-table path).
    ///
    /// Add: `add_ticker_with_prior_lag` validates the add (not a
    /// duplicate, watchlist not full) *before* any mutation, then
    /// snapshots the pane's actual prior lag — its last accepted
    /// update's arrival-minus-exchange pair — before the watchlist
    /// grows, and only then is `sync_desired_streams` allowed to
    /// resolve the enlarged stream set. When the pane has accepted
    /// nothing yet (either timestamp missing) no sample is
    /// synthesized: the lag and the new ticker's coverage stay
    /// explicitly unknown until a real update arrives. A rejected
    /// add (duplicate or at capacity) records nothing.
    /// Remove: `remove_ticker` clears that instrument's zones,
    /// ranked rows, and coverage immediately, then streams are
    /// re-resolved.
    pub(crate) fn change_scanner_ticker(&mut self, selection: RowSelection) -> Option<Effect> {
        match selection {
            RowSelection::Add(ticker_info) => {
                let prior_lag = match (self.last_exchange_time, self.last_arrival_time) {
                    (Some(exchange_time), Some(arrival_time)) => {
                        Some((exchange_time, arrival_time))
                    }
                    _ => None,
                };
                let added = {
                    let Content::Scanner(Some(panel)) = &mut self.content else {
                        return None;
                    };
                    panel.add_ticker_with_prior_lag(ticker_info, prior_lag).ok()
                };
                match added {
                    Some(true) => {}
                    _ => return None,
                }
            }
            RowSelection::Remove(ticker_info) => {
                let removed = {
                    let Content::Scanner(Some(panel)) = &mut self.content else {
                        return None;
                    };
                    panel.remove_ticker(ticker_info)
                };
                if !removed {
                    return None;
                }
            }
            RowSelection::Switch(_) => return None,
        }

        if self.sync_desired_streams() {
            self.refresh_ui_snapshot();
            Some(Effect::RefreshStreams)
        } else {
            None
        }
    }

    fn update_settings(&mut self, message: settings::Message) -> Option<Effect> {
        match message {
            settings::Message::HeatmapIndicator(message) => {
                if let Content::ShaderHeatmap(HeatmapContent::Active(chart)) = &mut self.content {
                    chart.update_indicator_settings(message);
                }
            }
            settings::Message::VisualConfigChanged { .. } => {}
        }

        None
    }

    fn kline_chart(&self) -> Option<&KlineChart> {
        match &self.content {
            Content::Kline {
                chart: Some(chart), ..
            } => Some(chart),
            _ => None,
        }
    }

    fn supports_inspector(&self, page: InspectorPage) -> bool {
        match &self.content {
            Content::Kline { chart: Some(_), .. } => true,
            Content::ShaderHeatmap(HeatmapContent::Active(_))
            | Content::TimeAndSales(Some(_))
            | Content::Ladder(Some(_)) => page == InspectorPage::PaneSettings,
            _ => false,
        }
    }

    fn set_inspector(&mut self, page: Option<InspectorPage>) {
        self.inspector = page.filter(|page| self.supports_inspector(*page));
    }

    pub fn toggle_inspector(&mut self, page: InspectorPage) -> Option<iced::widget::Id> {
        self.set_inspector((self.inspector != Some(page)).then_some(page));
        (self.inspector == Some(InspectorPage::Indicators))
            .then(|| self.indicators_sidebar_focus_id())
            .flatten()
    }

    pub fn close_inspector(&mut self) -> bool {
        let was_open = self.inspector.is_some();
        if was_open {
            self.set_inspector(None);
        }
        was_open
    }

    fn reconcile_inspector(&mut self) {
        if self
            .inspector
            .is_some_and(|page| !self.supports_inspector(page))
        {
            self.close_inspector();
        }
    }

    fn inspector_view<'a>(
        &'a self,
        pane: pane_grid::Pane,
        chart_resources: &'a SharedChartResources,
    ) -> Option<Element<'a, Message>> {
        let page = self.inspector?;
        if !self.supports_inspector(page) {
            return None;
        }

        let title = match page {
            InspectorPage::PaneSettings => "Pane settings".to_owned(),
            InspectorPage::Indicators => self.kline_chart()?.indicator_browser_title().to_owned(),
        };

        let close = button(icon_text(Icon::Close, 14))
            .style(|theme, status| style::button::transparent(theme, status, false))
            .on_press(Message::ToggleInspector(pane, page));
        let header = row![
            widget::text::title(title)
                .wrapping(iced::widget::text::Wrapping::Word)
                .width(Length::Fill),
            close,
        ]
        .align_y(Alignment::Center)
        .spacing(8);

        Some(
            container(column![
                header,
                rule::horizontal(1.0).style(style::split_ruler),
                responsive(move |size| {
                    self.inspector_body_view(pane, page, size.height, chart_resources)
                        .unwrap_or_else(|| column![].into())
                }),
            ])
            .width(240)
            .height(Length::Fill)
            .padding([4, 8])
            .style(style::chart_sidebar_container)
            .into(),
        )
    }

    fn inspector_body_view<'a>(
        &'a self,
        pane: pane_grid::Pane,
        page: InspectorPage,
        available_height: f32,
        chart_resources: &'a SharedChartResources,
    ) -> Option<Element<'a, Message>> {
        match page {
            InspectorPage::PaneSettings => Some(
                self.pane_settings_content(pane, chart_resources)?
                    .into_page(available_height),
            ),
            InspectorPage::Indicators => self
                .content
                .indicators_view(pane, chart_resources.indicator_catalog()),
        }
    }

    pub fn indicators_sidebar_focus_id(&self) -> Option<iced::widget::Id> {
        Some(self.kline_chart()?.indicator_browser_focus_id())
    }

    /// Left side of the pane title bar for a measured-width tier. Item
    /// order and messages are the long-standing ones; only widths and
    /// label forms change with the tier: the picker is sized to its
    /// selected label (150px preserved when wide), the ticker label
    /// drops the market-kind segment (compact) or the venue segment
    /// (narrow) with the full label kept on a tooltip, the rejection /
    /// resync notice is elided (full text on a tooltip), and the
    /// basis/ticksize modifiers are omitted only in the narrow tier,
    /// where they previously slid under the pane controls. The source
    /// badge is emitted in full at every tier.
    fn pane_title_left<'a>(
        &'a self,
        id: pane_grid::Pane,
        tier: TitleBarTier,
        badge_label: Option<&'static str>,
        modifier: &Option<modal::stream::Modifier>,
    ) -> iced::widget::Row<'a, Message, Theme, Renderer> {
        let mut buttons = if Content::Starter == self.content {
            row![]
        } else {
            row![link_group_button(id, self.link_group, |id| {
                Message::PaneEvent(id, Event::ShowModal(Modal::LinkGroup))
            })]
        };

        if !matches!(self.content, Content::Starter) {
            let (options, selected) = self.content_picker_options();
            let picker = pick_list(options, Some(selected), move |kind| {
                Message::PaneEvent(id, Event::ContentSelected(kind))
            })
            .padding(4)
            .width(Length::Fixed(content_picker_width(selected, tier)));
            buttons = buttons.push(picker);
        }

        if let Some(kind) = self.stream_pair_kind() {
            let (base_ti, extra) = match kind {
                StreamPairKind::MultiSource(list) => (list[0], list.len().saturating_sub(1)),
                StreamPairKind::SingleSource(ti) => (ti, 0),
            };

            let exchange_icon = icon_text(style::venue_icon(base_ti.ticker.exchange.venue()), 14);
            let instrument = base_ti.instrument_id();
            let suffix = if extra > 0 {
                format!(" +{extra}")
            } else {
                String::new()
            };
            let full_label = format!("{instrument}{suffix}");
            let venue_label = format!(
                "{} {}{suffix}",
                base_ti.ticker.exchange.venue(),
                instrument.contract_label()
            );
            let symbol_label = format!("{}{suffix}", instrument.contract_label());
            let label = pane_ticker_label(&full_label, &venue_label, &symbol_label, tier);

            let content = row![
                exchange_icon.align_y(Alignment::Center).line_height(1.4),
                text(label.clone())
                    .size(crate::style::text_size::SECTION)
                    .align_y(Alignment::Center)
                    .line_height(1.4)
            ]
            .align_y(Alignment::Center)
            .spacing(4);

            let tickers_list_btn = button(content)
                .on_press(Message::PaneEvent(
                    id,
                    Event::ShowModal(Modal::MiniTickersList(MiniPanel::new())),
                ))
                .style(|theme, status| {
                    style::button::modifier(
                        theme,
                        status,
                        !matches!(self.modal, Some(Modal::MiniTickersList(_))),
                    )
                })
                .height(widget::PANE_CONTROL_BTN_HEIGHT);

            let tickers_list_btn: Element<'a, Message> = if label != full_label {
                tooltip(
                    tickers_list_btn,
                    text(full_label),
                    tooltip::Position::Bottom,
                )
                .into()
            } else {
                tickers_list_btn.into()
            };
            buttons = buttons.push(tickers_list_btn);
        }

        if let Some(badge_label) = badge_label {
            let source = self.feed_source;
            let badge = container(text(badge_label).size(crate::style::text_size::TINY).style(
                move |theme: &Theme| {
                    let palette = theme.extended_palette();
                    let color = match source {
                        FeedSource::Demo => palette.warning.base.color,
                        FeedSource::Replay | FeedSource::Paper => palette.primary.strong.color,
                        FeedSource::Live { connected: true } => palette.success.base.color,
                        FeedSource::Live { connected: false } => palette.danger.base.color,
                        FeedSource::None => palette.background.base.text,
                    };
                    iced::widget::text::Style { color: Some(color) }
                },
            ))
            .padding([2, 6])
            .style(style::chart_modal);
            buttons = buttons.push(badge);
        }

        if self.ui_snapshot.analytics_status.is_paused()
            || self.ui_snapshot.depth_sync == DepthSyncStatus::ResyncingFromSnapshot
            || self.ui_snapshot.last_rejection.is_some()
        {
            let mut parts = Vec::new();
            if self.ui_snapshot.depth_sync == DepthSyncStatus::ResyncingFromSnapshot {
                parts.push("Resyncing depth".to_string());
            }
            if let AnalyticsStatus::PausedOnGap { ref reason } = self.ui_snapshot.analytics_status {
                parts.push(format!("Paused: {reason}"));
            }
            if let Some(ref rej) = self.ui_snapshot.last_rejection {
                parts.push(format!(
                    "Rej#{}: {}",
                    self.ui_snapshot.rejected_count, rej.kind
                ));
            }
            let full_notice = parts.join(" | ");
            let shown_notice = title_bar_notice_text(&full_notice, tier);
            let badge = container(
                text(shown_notice.clone())
                    .size(crate::style::text_size::TINY)
                    .style(|theme: &Theme| {
                        let palette = theme.extended_palette();
                        iced::widget::text::Style {
                            color: Some(palette.danger.base.color),
                        }
                    }),
            )
            .padding([2, 6])
            .style(|theme: &Theme| style::chart_modal(theme));
            let badge: Element<'a, Message> = if shown_notice != full_notice {
                tooltip(badge, text(full_notice), tooltip::Position::Bottom).into()
            } else {
                badge.into()
            };
            buttons = buttons.push(badge);
        } else if !matches!(self.content, Content::Starter) && !self.has_stream() {
            let content = row![
                text("Choose a ticker")
                    .size(crate::style::text_size::EMPHASIS)
                    .align_y(Alignment::Center)
                    .line_height(1.4)
            ]
            .align_y(Alignment::Center);

            let tickers_list_btn = button(content)
                .on_press(Message::PaneEvent(
                    id,
                    Event::ShowModal(Modal::MiniTickersList(MiniPanel::new())),
                ))
                .style(|theme, status| {
                    style::button::modifier(
                        theme,
                        status,
                        !matches!(self.modal, Some(Modal::MiniTickersList(_))),
                    )
                })
                .height(widget::PANE_CONTROL_BTN_HEIGHT);

            buttons = buttons.push(tickers_list_btn);
        }

        if title_bar_shows_modifiers(tier) {
            match &self.content {
                Content::Kline {
                    chart: Some(chart), ..
                } => {
                    let selected_basis = chart.basis();
                    let tick_multiplier = chart.tick_multiplier();
                    let kind = ModifierKind::Candlestick(selected_basis, tick_multiplier);
                    let ticker_info = chart.base_ticker_info();

                    let modifiers = row![
                        basis_modifier(id, selected_basis, *modifier, kind),
                        ticksize_modifier(
                            id,
                            tick_multiplier.multiply_with_min_tick_step(ticker_info),
                            Some(ticker_info.min_ticksize),
                            tick_multiplier,
                            *modifier,
                            kind,
                            Some(ticker_info.exchange()),
                        ),
                    ]
                    .spacing(4);

                    buttons = buttons.push(modifiers);
                }
                Content::Ladder(Some(panel)) => {
                    let basis = self
                        .settings
                        .selected_basis
                        .unwrap_or(Basis::default_heatmap_time(self.stream_pair()));
                    let tick_multiply = self.settings.tick_multiply.unwrap_or(TickMultiplier(1));

                    let stream_pair = self.stream_pair();
                    let exchange = stream_pair.map(|ti| ti.ticker.exchange);
                    let min_ticksize = stream_pair.map(|ti| ti.min_ticksize);

                    let modifiers = ticksize_modifier(
                        id,
                        panel.tick_size(),
                        min_ticksize,
                        tick_multiply,
                        *modifier,
                        ModifierKind::Orderbook(basis, tick_multiply),
                        exchange,
                    );

                    buttons = buttons.push(modifiers);
                }
                Content::ShaderHeatmap(HeatmapContent::Active(chart)) => {
                    let ticker_info = self.stream_pair();
                    let exchange = ticker_info.as_ref().map(|info| info.ticker.exchange);

                    let basis = self
                        .settings
                        .selected_basis
                        .unwrap_or(Basis::default_heatmap_time(ticker_info));
                    let tick_multiply = self.settings.tick_multiply.unwrap_or(TickMultiplier(5));

                    let kind = ModifierKind::Heatmap(basis, tick_multiply);
                    let min_ticksize = ticker_info.map(|ti| ti.min_ticksize);

                    let modifiers = row![
                        basis_modifier(id, basis, *modifier, kind),
                        ticksize_modifier(
                            id,
                            chart.tick_size(),
                            min_ticksize,
                            tick_multiply,
                            *modifier,
                            kind,
                            exchange
                        ),
                    ]
                    .spacing(4);

                    buttons = buttons.push(modifiers);
                }
                _ => {}
            }
        }

        buttons
    }

    fn view_controls(
        &'_ self,
        pane: pane_grid::Pane,
        total_panes: usize,
        is_maximized: bool,
        is_popout: bool,
    ) -> Element<'_, Message> {
        let control_btn_style = |is_active: bool| {
            move |theme: &Theme, status: button::Status| {
                style::button::transparent(theme, status, is_active)
            }
        };

        let tooltip_pos = tooltip::Position::Bottom;
        let mut buttons = row![];

        if let Some(chart) = self.kline_chart() {
            buttons = buttons.push(press_button_with_tooltip(
                icon_text(Icon::Edit, 12),
                Message::PaneEvent(
                    pane,
                    Event::KlineInteraction(content::kline::Message::ToggleDrawingSidebar),
                ),
                Some("Drawing tools"),
                tooltip_pos,
                control_btn_style(chart.left_sidebar_visible()),
            ));
        }

        for (page, icon, label) in [
            (InspectorPage::Indicators, Icon::ChartOutline, "Indicators"),
            (InspectorPage::PaneSettings, Icon::Cog, "Pane settings"),
        ] {
            if self.supports_inspector(page) {
                buttons = buttons.push(press_button_with_tooltip(
                    icon_text(icon, 12),
                    Message::ToggleInspector(pane, page),
                    Some(label),
                    tooltip_pos,
                    control_btn_style(self.inspector == Some(page)),
                ));
            }
        }

        if window::MULTI_WINDOW_SUPPORTED {
            if is_popout {
                buttons = buttons.push(button_with_tooltip(
                    icon_text(Icon::Popout, 12),
                    Message::Merge,
                    Some("Merge"),
                    tooltip_pos,
                    control_btn_style(is_popout),
                ));
            } else if total_panes > 1 {
                buttons = buttons.push(button_with_tooltip(
                    icon_text(Icon::Popout, 12),
                    Message::Popout,
                    Some("Pop out"),
                    tooltip_pos,
                    control_btn_style(is_popout),
                ));
            }
        }

        if total_panes > 1 {
            let (resize_icon, message) = if is_maximized {
                (Icon::ResizeSmall, Message::Restore)
            } else {
                (Icon::ResizeFull, Message::MaximizePane(pane))
            };

            buttons = buttons.push(button_with_tooltip(
                icon_text(resize_icon, 12),
                message,
                None,
                tooltip_pos,
                control_btn_style(is_maximized),
            ));

            buttons = buttons.push(button_with_tooltip(
                icon_text(Icon::Close, 12),
                Message::ClosePane(pane),
                None,
                tooltip_pos,
                control_btn_style(false),
            ));
        }

        buttons
            .padding(padding::right(4).left(4))
            .spacing(2)
            .align_y(Alignment::Center)
            .height(Length::Fixed(32.0))
            .into()
    }

    fn compose_stack_view<'a>(
        &'a self,
        base: Element<'a, Message>,
        pane: pane_grid::Pane,
        compact_controls: Option<Element<'a, Message>>,
        tickers_table: &'a TickersTable,
        chart_resources: &'a SharedChartResources,
    ) -> Element<'a, Message> {
        let base = if let Some(inspector) = self.inspector_view(pane, chart_resources) {
            row![
                base,
                rule::vertical(1.0).style(style::split_ruler),
                inspector
            ]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        } else {
            base
        };
        let base = widget::toast::Manager::new(
            base,
            self.notifications.toasts(),
            Alignment::End,
            move |msg| Message::PaneEvent(pane, Event::DeleteNotification(msg)),
        )
        .into();

        let on_blur = Message::PaneEvent(pane, Event::HideModal);

        match &self.modal {
            Some(Modal::LinkGroup) => {
                let content = link_group_modal(pane, self.link_group);

                stack_modal(
                    base,
                    content,
                    on_blur,
                    padding::right(12).left(4),
                    Alignment::Start,
                )
            }
            Some(Modal::StreamModifier(modifier)) => stack_modal(
                base,
                modifier.view(self.stream_pair_kind()).map(move |message| {
                    Message::PaneEvent(pane, Event::StreamModifierChanged(message))
                }),
                Message::PaneEvent(pane, Event::HideModal),
                padding::right(12).left(48),
                Alignment::Start,
            ),
            Some(Modal::MiniTickersList(panel)) => {
                let mini_list = match (&self.content, &self.streams) {
                    (
                        Content::Kline {
                            chart: Some(chart), ..
                        },
                        _,
                    ) if chart.basis().is_time() => panel.view(
                        tickers_table,
                        Some(chart.series().iter().map(|series| series.ticker_info)),
                        self.stream_pair(),
                    ),
                    (Content::TimeAndSales(Some(_)), ResolvedStream::Ready(streams)) => panel.view(
                        tickers_table,
                        Some(streams.iter().map(|stream| stream.ticker_info())),
                        self.stream_pair(),
                    ),
                    _ => panel.view(
                        tickers_table,
                        None::<std::iter::Empty<TickerInfo>>,
                        self.stream_pair(),
                    ),
                }
                .map(move |msg| Message::PaneEvent(pane, Event::MiniTickersListInteraction(msg)));

                let content: Element<_> = container(mini_list)
                    .max_width(260)
                    .padding(16)
                    .style(style::chart_modal)
                    .into();

                stack_modal(
                    base,
                    content,
                    Message::PaneEvent(pane, Event::HideModal),
                    padding::left(12),
                    Alignment::Start,
                )
            }
            Some(Modal::Controls) => stack_modal(
                base,
                if let Some(controls) = compact_controls {
                    controls
                } else {
                    column![].into()
                },
                on_blur,
                padding::left(12),
                Alignment::End,
            ),
            None => base,
        }
    }

    pub fn matches_stream(&self, stream: &StreamKind) -> bool {
        self.streams.matches_stream(stream)
    }

    pub fn go_back(&mut self) -> bool {
        if self.inspector == Some(InspectorPage::PaneSettings) && self.preset_editor.cancel() {
            return true;
        }
        if self.inspector == Some(InspectorPage::Indicators)
            && let Content::Kline {
                chart: Some(chart), ..
            } = &mut self.content
            && chart.indicator_browser_go_back()
        {
            return true;
        }
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
            && chart.go_back()
        {
            return true;
        }
        if self.close_inspector() {
            return true;
        }
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        {
            return chart.handle_escape();
        }
        false
    }

    pub fn pane_settings_content<'a>(
        &'a self,
        pane: pane_grid::Pane,
        chart_resources: &'a SharedChartResources,
    ) -> Option<InspectorContent<'a, Message>> {
        let mut content = self.content.pane_settings_content(
            pane,
            self.stream_pair(),
            self.settings.selected_basis,
        )?;
        if let Content::Kline {
            chart: Some(chart), ..
        } = &self.content
        {
            let presets_section = crate::widget::inspector::InspectorSection::titled(
                "Presets",
                self.preset_editor
                    .view(chart_resources.presets(), chart)
                    .map(move |message| Message::PaneEvent(pane, Event::PresetEditor(message))),
            )
            .with_modal_container();

            content.push(presets_section);
        }
        Some(content)
    }

    fn apply_preset_editor_action(
        &mut self,
        action: Option<PresetEditorAction>,
        presets: &PresetLibrary,
    ) -> Option<Effect> {
        match action? {
            PresetEditorAction::FocusWidget(id) => Some(Effect::FocusWidget(id)),
            PresetEditorAction::Command(command) => Some(Effect::SharedChartResources(Box::new(
                ChartResourcesMessage::Presets(command),
            ))),
            PresetEditorAction::Apply(id) => self.apply_chart_preset(id, presets),
        }
    }

    fn apply_chart_preset(&mut self, id: uuid::Uuid, presets: &PresetLibrary) -> Option<Effect> {
        let Some(preset) = presets.get(Some(id)) else {
            self.notifications
                .push(Toast::error("This preset no longer exists."));
            return None;
        };

        let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        else {
            return None;
        };
        let result = chart.apply_preset(id, &preset.settings);

        match result {
            Ok(action) => {
                self.reconcile_inspector();
                self.finish_kline_action(action)
            }
            Err(error) => {
                self.notifications.push(Toast::error(error));
                None
            }
        }
    }

    pub fn preset_command_completed(&mut self, response: Result<Option<uuid::Uuid>, String>) {
        match response {
            Ok(Some(id)) => {
                if let Content::Kline {
                    chart: Some(chart), ..
                } = &mut self.content
                {
                    chart.selected_preset = Some(id);
                }
            }
            Ok(None) => {}
            Err(error) => self.notifications.push(Toast::error(error)),
        }
        self.preset_editor.command_completed();
    }

    fn finish_kline_action(&mut self, action: Option<KlineAction>) -> Option<Effect> {
        let effect = match action {
            Some(KlineAction::RequestFetch(fetch)) => Some(Effect::RequestFetch(fetch)),
            Some(KlineAction::OpenNetworkSettings) => Some(Effect::OpenNetworkSettings),
            Some(KlineAction::OpenUrl(url)) => Some(Effect::OpenUrl(url)),
            Some(KlineAction::FocusWidget(id)) => Some(Effect::FocusWidget(id)),
            Some(KlineAction::ShowOnTape { instrument, time }) => {
                Some(Effect::ShowOnTape { instrument, time })
            }
            Some(KlineAction::SharedChartResources(message)) => {
                Some(Effect::SharedChartResources(message))
            }
            Some(KlineAction::RemoveSeries(ticker_info)) => {
                if let Content::Kline {
                    chart: Some(chart), ..
                } = &mut self.content
                {
                    let _ = chart.apply_command(ChartCommand::RemoveTicker { ticker_info });
                }
                Some(Effect::RefreshStreams)
            }
            None => None,
        };
        let streams_changed = self.sync_desired_streams();
        effect.or_else(|| streams_changed.then_some(Effect::RefreshStreams))
    }

    pub fn clear_missing_preset(&mut self, presets: &PresetLibrary) {
        let missing = |selected: Option<uuid::Uuid>| {
            selected.is_some_and(|id| presets.get(Some(id)).is_none())
        };
        if let Content::Kline { chart, layout, .. } = &mut self.content {
            if let Some(chart) = chart
                && missing(chart.selected_preset)
            {
                chart.selected_preset = None;
            }
            if let Some(config) = layout
                && missing(config.selected_preset)
            {
                config.selected_preset = None;
            }
        }
    }

    fn show_modal_with_focus(&mut self, requested_modal: Modal) -> Option<Effect> {
        let should_toggle_close = match (&self.modal, &requested_modal) {
            (Some(Modal::StreamModifier(open)), Modal::StreamModifier(req)) => {
                open.view_mode == req.view_mode
            }
            (Some(open), req) => core::mem::discriminant(open) == core::mem::discriminant(req),
            _ => false,
        };

        if should_toggle_close {
            self.modal = None;
            return None;
        }

        let focus_widget_id = match &requested_modal {
            Modal::MiniTickersList(m) => Some(m.search_box_id.clone()),
            _ => None,
        };

        self.modal = Some(requested_modal);
        focus_widget_id.map(Effect::FocusWidget)
    }

    pub fn invalidate(&mut self, now: Instant) -> Option<Action> {
        if self.pending_paint {
            self.pending_paint = false;
            self.paint_flush_count = self.paint_flush_count.saturating_add(1);
        }
        let action = self.content.invalidate(now).map(Action::Chart);
        self.refresh_ui_snapshot();
        action
    }

    pub fn park_for_inactive_layout(&mut self) {
        self.content.park();
    }

    pub fn tick(
        &mut self,
        now: Instant,
        pane: pane_grid::Pane,
    ) -> (Option<Action>, iced::Task<Message>) {
        let action = self.tick_action(now);
        let task = self
            .content
            .background_task()
            .map(|task| task.map(move |event| Message::PaneEvent(pane, event)))
            .unwrap_or_else(iced::Task::none);
        (action, task)
    }

    fn tick_action(&mut self, now: Instant) -> Option<Action> {
        if let Some(streams) = self.streams.due_streams_to_resolve(now) {
            return Some(Action::ResolveStreams(streams));
        }

        if !self.content.initialized() {
            return Some(Action::ResolveContent);
        }

        self.content.tick(now).map(Action::Chart)
    }

    pub fn unique_id(&self) -> uuid::Uuid {
        self.id
    }

    pub fn prepare_demo_fetches(
        &mut self,
        requests: Vec<FetchSpec>,
        anchor_ms: u64,
    ) -> Vec<fetcher::FetchUpdate> {
        if self.feed_source != FeedSource::Demo {
            return Vec::new();
        }
        let pane_id = self.unique_id();
        let current_gen = self.subscription_generation;
        for req in &requests {
            self.active_fetch_generations
                .insert(req.req_id, current_gen);
        }
        let ready_streams = self
            .streams
            .ready_iter()
            .map(|iter| iter.copied().collect::<Vec<_>>())
            .unwrap_or_default();
        demo::fulfill_fetch_requests(pane_id, &ready_streams, &requests, anchor_ms)
    }

    pub fn request_fetch(
        &mut self,
        data_sources: &DataSources,
        requests: Vec<FetchSpec>,
    ) -> iced::Task<fetcher::FetchUpdate> {
        if self.feed_source == FeedSource::Demo {
            let anchor_ms = UnixMs::now().as_u64();
            let updates = self.prepare_demo_fetches(requests, anchor_ms);
            return iced::Task::batch(updates.into_iter().map(iced::Task::done));
        }
        if matches!(self.feed_source, FeedSource::Replay | FeedSource::Paper) {
            return iced::Task::none();
        }

        let pane_id = self.unique_id();
        let current_gen = self.subscription_generation;
        for req in &requests {
            self.active_fetch_generations
                .insert(req.req_id, current_gen);
        }
        let ready_streams = self
            .streams
            .ready_iter()
            .map(|iter| iter.copied().collect::<Vec<_>>())
            .unwrap_or_default();

        fetcher::request_fetch_many(
            data_sources,
            pane_id,
            &ready_streams,
            requests
                .into_iter()
                .map(|request| (request.req_id, request.fetch, request.stream)),
            |req_id, handle| {
                if !self.content.apply_fetch_handle(req_id, handle) {
                    self.active_fetch_generations.remove(&req_id);
                }
            },
        )
    }

    pub fn settings_snapshot(
        &self,
        transfer: PaneSettingsTransfer,
    ) -> Option<PaneSettingsSnapshot> {
        self.content.settings_snapshot(transfer)
    }

    pub fn apply_settings_snapshot(
        &mut self,
        snapshot: &PaneSettingsSnapshot,
    ) -> Option<Vec<FetchSpec>> {
        if !self.content.can_apply_settings_snapshot(snapshot) {
            return None;
        }

        if !matches!(snapshot, PaneSettingsSnapshot::Kline(_)) {
            let visual_config = snapshot.visual_config();
            self.settings.visual_config = visual_config.clone();
            if let Some(config) = visual_config {
                self.content.change_visual_config(config);
            }
        }

        let requests = self.content.apply_settings_snapshot(snapshot);
        self.reconcile_inspector();
        self.sync_desired_streams();

        requests
    }
}

impl Default for State {
    fn default() -> Self {
        let id = uuid::Uuid::new_v4();
        Self {
            preset_editor: preset_editor::State::default(),
            inspector: None,
            id,
            modal: None,
            content: Content::Starter,
            settings: Settings::default(),
            streams: ResolvedStream::waiting(vec![]),
            notifications: Notifications::new(),
            link_group: None,
            selected_instrument: None,
            subscription_generation: 0,
            last_exchange_time: None,
            last_arrival_time: None,
            last_source_sequence: None,
            last_depth_sequence: None,
            last_trade_sequence: None,
            last_kline_sequence: None,
            last_trade_sequences: FxHashMap::default(),
            last_kline_sequences: FxHashMap::default(),
            units: None,
            session: None,
            coverage: None,
            depth_sync: DepthSyncStatus::Uninit,
            analytics_status: AnalyticsStatus::Active,
            last_rejection: None,
            rejected_count: 0,
            feed_source: FeedSource::None,
            disconnected_streams: Vec::new(),
            unreconciled_klines: Vec::new(),
            pending_study_bars: FxHashMap::default(),
            unresolved_trades: Vec::new(),
            candle_anchors: FxHashMap::default(),
            candle_repairs: FxHashMap::default(),
            pending_paint: false,
            coalesced_paint_count: 0,
            paint_flush_count: 0,
            active_fetch_generations: FxHashMap::default(),
            ui_snapshot: Arc::new(PaneUiSnapshot::empty(id, ContentKind::Starter, None)),
        }
    }
}

fn link_group_modal<'a>(
    pane: pane_grid::Pane,
    selected_group: Option<LinkGroup>,
) -> Element<'a, Message> {
    let mut grid = column![].spacing(4);
    let rows = LinkGroup::ALL.chunks(3);

    for row_groups in rows {
        let mut button_row = row![].spacing(4);

        for &group in row_groups {
            let is_selected = selected_group == Some(group);
            let btn_content = text(group.to_string()).font(style::AZERET_MONO);

            let btn = if is_selected {
                button_with_tooltip(
                    btn_content.align_x(iced::Alignment::Center),
                    Message::SwitchLinkGroup(pane, None),
                    Some("Unlink"),
                    tooltip::Position::Bottom,
                    move |theme, status| style::button::menu_body(theme, status, true),
                )
            } else {
                button(btn_content.align_x(iced::Alignment::Center))
                    .on_press(Message::SwitchLinkGroup(pane, Some(group)))
                    .style(move |theme, status| style::button::menu_body(theme, status, false))
                    .into()
            };

            button_row = button_row.push(btn);
        }

        grid = grid.push(button_row);
    }

    container(grid)
        .max_width(240)
        .padding(16)
        .style(style::chart_modal)
        .into()
}

/// Measured-width tier for a pane title bar. Wide preserves the
/// long-standing full-width layout; compact shrinks the picker to its
/// selected label and shortens the ticker label / notice; narrow
/// additionally drops the basis/ticksize modifiers, which in a narrow
/// split previously slid underneath the pane controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleBarTier {
    Wide,
    Compact,
    Narrow,
}

/// Left-side title-bar budget at or above which the full layout fits.
pub(crate) const TITLE_BAR_WIDE_MIN_PX: f32 = 520.0;
/// Left-side title-bar budget at or above which compact layout fits
/// with modifiers; below it the narrow layout applies.
pub(crate) const TITLE_BAR_COMPACT_MIN_PX: f32 = 360.0;

pub(crate) fn title_bar_tier(available_width_px: f32) -> TitleBarTier {
    // Unmeasured (first layout pass reports 0) keeps the legacy wide
    // layout rather than flashing a shrunken header for one frame.
    if !available_width_px.is_finite() || available_width_px <= 0.0 {
        TitleBarTier::Wide
    } else if available_width_px < TITLE_BAR_COMPACT_MIN_PX {
        TitleBarTier::Narrow
    } else if available_width_px < TITLE_BAR_WIDE_MIN_PX {
        TitleBarTier::Compact
    } else {
        TitleBarTier::Wide
    }
}

/// Legacy fixed picker width, kept as the wide-tier width and as the
/// cap at every tier.
pub(crate) const CONTENT_PICKER_MAX_WIDTH_PX: f32 = 150.0;
/// Narrowest picker width offered at any tier.
pub(crate) const CONTENT_PICKER_MIN_WIDTH_PX: f32 = 84.0;
/// Cap applied in the narrow tier so the longest kind names
/// ("Candlestick Chart") cannot crowd out the ticker button and the
/// source badge in a narrow split.
pub(crate) const CONTENT_PICKER_NARROW_MAX_WIDTH_PX: f32 = 96.0;

/// Picker width for the selected kind. Wide keeps the legacy 150px.
/// Compact sizes to the selected label (36px for padding/chevron plus
/// ~7px per character at the picker's text size), clamped to
/// [84, 150]. Narrow additionally caps at 96px; the full kind names
/// remain available in the opened menu, whose width is independent.
pub(crate) fn content_picker_width(selected: ContentKind, tier: TitleBarTier) -> f32 {
    match tier {
        TitleBarTier::Wide => CONTENT_PICKER_MAX_WIDTH_PX,
        TitleBarTier::Compact | TitleBarTier::Narrow => {
            let chars = selected.to_string().chars().count() as f32;
            let by_label = (36.0 + chars * 7.0)
                .clamp(CONTENT_PICKER_MIN_WIDTH_PX, CONTENT_PICKER_MAX_WIDTH_PX);
            if tier == TitleBarTier::Narrow {
                by_label.min(CONTENT_PICKER_NARROW_MAX_WIDTH_PX)
            } else {
                by_label
            }
        }
    }
}

/// Char-safe end elision: returns `label` unchanged when it fits in
/// `max_chars`, otherwise the first `max_chars - 1` characters plus a
/// single-char ellipsis. The result never exceeds `max_chars`
/// characters (and is empty only when `max_chars` is 0).
pub(crate) fn elide_end(label: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if label.chars().count() <= max_chars {
        label.to_owned()
    } else {
        let mut elided: String = label.chars().take(max_chars - 1).collect();
        elided.push('…');
        elided
    }
}

/// Ticker label for the title bar at a tier: full instrument id when
/// wide, "venue symbol" when compact, symbol only when narrow. Each
/// form is end-elided to its tier cap as a safety net for long
/// symbols; the caller keeps the full label on a tooltip whenever the
/// displayed form differs from it.
pub(crate) fn pane_ticker_label(
    full: &str,
    venue_and_symbol: &str,
    symbol_only: &str,
    tier: TitleBarTier,
) -> String {
    match tier {
        TitleBarTier::Wide => full.to_owned(),
        TitleBarTier::Compact => elide_end(venue_and_symbol, 24),
        TitleBarTier::Narrow => elide_end(symbol_only, 16),
    }
}

/// Rejection/resync notice text for the title bar at a tier. The
/// caller keeps the full text on a tooltip whenever this differs.
pub(crate) fn title_bar_notice_text(full: &str, tier: TitleBarTier) -> String {
    match tier {
        TitleBarTier::Wide => full.to_owned(),
        TitleBarTier::Compact => elide_end(full, 32),
        TitleBarTier::Narrow => elide_end(full, 20),
    }
}

/// Basis/ticksize modifiers are shown except in the narrow tier,
/// where the space they need is what pushed the header controls
/// underneath the pane controls.
pub(crate) fn title_bar_shows_modifiers(tier: TitleBarTier) -> bool {
    tier != TitleBarTier::Narrow
}

fn repair_backoff(attempts: u32) -> Duration {
    REPAIR_RETRY
        .saturating_mul(1 << attempts.saturating_sub(1).min(10))
        .min(MAX_REPAIR_RETRY)
}

fn ticksize_modifier<'a>(
    id: pane_grid::Pane,
    price_step: PriceStep,
    min_ticksize: Option<exchange::unit::MinTicksize>,
    multiplier: TickMultiplier,
    modifier: Option<modal::stream::Modifier>,
    kind: ModifierKind,
    exchange: Option<exchange::adapter::Exchange>,
) -> Element<'a, Message> {
    let modifier_modal =
        Modal::StreamModifier(modal::stream::Modifier::new(kind).with_ticksize_view(
            price_step,
            min_ticksize,
            multiplier,
            exchange,
        ));

    let is_active = modifier.is_some_and(|m| {
        matches!(
            m.view_mode,
            modal::stream::ViewMode::TicksizeSelection { .. }
        )
    });

    button(text(multiplier.to_string()).align_y(Alignment::Center))
        .style(move |theme, status| style::button::modifier(theme, status, !is_active))
        .on_press(Message::PaneEvent(id, Event::ShowModal(modifier_modal)))
        .height(widget::PANE_CONTROL_BTN_HEIGHT)
        .into()
}

fn basis_modifier<'a>(
    id: pane_grid::Pane,
    selected_basis: Basis,
    modifier: Option<modal::stream::Modifier>,
    kind: ModifierKind,
) -> Element<'a, Message> {
    let modifier_modal = Modal::StreamModifier(
        modal::stream::Modifier::new(kind).with_view_mode(modal::stream::ViewMode::BasisSelection),
    );

    let is_active =
        modifier.is_some_and(|m| m.view_mode == modal::stream::ViewMode::BasisSelection);

    button(text(selected_basis.to_string()).align_y(Alignment::Center))
        .style(move |theme, status| style::button::modifier(theme, status, !is_active))
        .on_press(Message::PaneEvent(id, Event::ShowModal(modifier_modal)))
        .height(widget::PANE_CONTROL_BTN_HEIGHT)
        .into()
}

#[cfg(test)]
impl State {
    /// Turns the liquidity study on through the chart's own command path and resyncs streams.
    pub(crate) fn enable_liquidity_study_for_tests(&mut self) {
        use data::chart::kline::{HeatContrast, KlineStudy};
        if let Content::Kline {
            chart: Some(chart), ..
        } = &mut self.content
        {
            let _ = chart.apply_command(ChartCommand::Study(
                super::content::kline::StudyCommand::Toggle(KlineStudy::Liquidity {
                    visible: true,
                    opacity_percent: 55,
                    range_bps: 100,
                    contrast: HeatContrast::Auto,
                    show_walls: true,
                    show_icebergs: true,
                    wall_multiple: 5,
                }),
            ));
        }
        self.sync_desired_streams();
    }
}

#[cfg(test)]
mod tests {
    use super::content::kline::StudyCommand;
    use super::*;
    use exchange::{
        Ticker, Volume,
        adapter::{AdapterHandles, Exchange},
        unit::{Price, Qty},
    };

    #[test]
    fn repaired_candles_fill_the_chart_behind_the_live_one() {
        let ticker = bybit_btc();
        let mut state = State::new();
        let streams = state.set_content_and_streams(vec![ticker], ContentKind::CandlestickChart);
        let stream = *streams
            .iter()
            .find(|s| matches!(s, StreamKind::Kline { .. }))
            .unwrap();
        let StreamKind::Kline { timeframe, .. } = stream else {
            unreachable!()
        };
        let step = timeframe.to_milliseconds();
        let from = step * 100;
        state.feed_source = FeedSource::Live { connected: true };
        let meta = |time, coverage| {
            let mut value = UpdateMeta::new(
                state.subscription_generation,
                ticker,
                UnixMs::from_millis(time),
                UnixMs::from_millis(time),
                None,
                None,
                coverage,
            );
            value.kline_confirmed = Some(false);
            value
        };
        let anchor_meta = meta(from + 1, UpdateCoverage::Complete);
        let gap_meta = meta(from + 2 * step + 1, UpdateCoverage::Gapped);
        let live_meta = meta(from + 2 * step + 2, UpdateCoverage::Complete);
        let rows = |s: &State| match &s.content {
            Content::Kline {
                chart: Some(chart), ..
            } => chart.series()[0]
                .points()
                .map(|point| {
                    (
                        point.kline.time,
                        point.kline.open,
                        point.kline.high,
                        point.kline.low,
                        point.kline.close,
                        point.kline.volume,
                    )
                })
                .collect::<Vec<_>>(),
            _ => panic!("expected initialized candlestick chart"),
        };
        assert!(state.ingest_live_kline(&stream, &test_kline(100.0, from), anchor_meta, 0));
        let first = test_kline(990.0, from + 2 * step);
        let open = test_kline(999.0, from + 2 * step);
        assert!(state.ingest_live_kline(&stream, &first, gap_meta, 0));
        assert!(state.ingest_live_kline(&stream, &open, live_meta, 0));
        assert_eq!(
            rows(&state).last().map(|row| (row.0, row.4)),
            Some((open.time, open.close)),
            "the live candle must be drawn before the repair is done"
        );
        let (requested_stream, id, start, end) =
            state.pending_candle_repair(Instant::now()).unwrap();
        assert_eq!(requested_stream, stream);
        assert_eq!(start, UnixMs::from_millis(from));
        assert_eq!(end, UnixMs::from_millis(from + 2 * step));
        let closed = [test_kline(110.0, from), test_kline(220.0, from + step)];
        state.finish_candle_repair(stream, id, Ok(closed.to_vec()));
        let expected = closed
            .iter()
            .chain(std::iter::once(&open))
            .map(|bar| (bar.time, bar.open, bar.high, bar.low, bar.close, bar.volume))
            .collect::<Vec<_>>();
        assert_eq!(
            rows(&state),
            expected,
            "chart must replace anchor and insert every repaired closed bar plus live open"
        );
        assert!(!state.analytics_status.is_paused());
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });
    }

    #[test]
    fn scanner_retains_other_stream_updates_while_candle_and_trade_gaps_overlap() {
        let mut state = State::new();
        let ticker = bybit_btc();
        state.set_content_and_streams(vec![ticker], ContentKind::Scanner);
        let stream = StreamKind::Kline {
            ticker_info: ticker,
            timeframe: Timeframe::M1,
        };
        let trades = StreamKind::Trades {
            ticker_info: ticker,
        };
        state.streams = ResolvedStream::Ready(vec![stream, trades]);
        state.feed_source = FeedSource::Live { connected: true };
        state.unresolved_trades.push(trades);
        state.pause_analytics_on_gap("trade gap", false);
        let generation = state.subscription_generation;
        let send = |state: &mut State, time, stamp, coverage| {
            let mut meta = UpdateMeta::new(
                generation,
                ticker,
                UnixMs::new(stamp),
                UnixMs::new(stamp),
                None,
                None,
                coverage,
            );
            meta.kline_confirmed = Some(false);
            state.ingest_live_kline(&stream, &test_kline(100.0, time), meta, 0)
        };
        assert!(send(&mut state, 60_000, 60_010, UpdateCoverage::Complete));
        assert!(send(&mut state, 60_000, 60_020, UpdateCoverage::Complete));
        assert_eq!(state.pending_study_bars[&stream].len(), 1);
        assert!(send(&mut state, 180_000, 180_010, UpdateCoverage::Gapped));
        let (_, id, _, _) = state.pending_candle_repair(Instant::now()).unwrap();
        state.finish_candle_repair(
            stream,
            id,
            Ok(vec![test_kline(110.0, 60_000), test_kline(120.0, 120_000)]),
        );
        assert!(send(&mut state, 180_000, 180_020, UpdateCoverage::Complete));
        assert!(state.analytics_status.is_paused());
        assert_eq!(state.pending_study_bars[&stream].len(), 3);
        assert_eq!(
            state.pending_study_bars[&stream][&UnixMs::new(60_000)],
            test_kline(110.0, 60_000)
        );
        let meta = UpdateMeta::new(
            generation,
            ticker,
            UnixMs::new(180_030),
            UnixMs::new(180_030),
            None,
            None,
            UpdateCoverage::Snapshot,
        );
        assert!(state.ingest_live_trades(&trades, &[], UnixMs::new(180_030), meta, 0));
        assert!(!state.analytics_status.is_paused());
        assert!(state.pending_study_bars.is_empty());
    }

    #[test]
    fn bybit_network_gap_invalidates_inflight_history_across_markets() {
        for exchange in [
            Exchange::BybitLinear,
            Exchange::BybitSpot,
            Exchange::BybitInverse,
        ] {
            let ticker = TickerInfo::new(Ticker::new("BTCUSDT", exchange), 0.1, 0.001, None);
            let stream = StreamKind::Kline {
                ticker_info: ticker,
                timeframe: Timeframe::M1,
            };
            let mut state = State::new();
            state.streams = ResolvedStream::Ready(vec![stream]);
            state.feed_source = FeedSource::Live { connected: true };
            let send = |state: &mut State, time, stamp| {
                let mut meta = UpdateMeta::new(
                    1,
                    ticker,
                    UnixMs::new(stamp),
                    UnixMs::new(stamp),
                    None,
                    None,
                    UpdateCoverage::Complete,
                );
                meta.kline_confirmed = Some(false);
                state.ingest_live_kline(&stream, &test_kline(100.0, time), meta, 0)
            };
            assert!(send(&mut state, 60_000, 60_010));
            state.mark_live_disconnected(Some(&stream));
            assert!(send(&mut state, 120_000, 120_010));
            let (_, old, _, _) = state.pending_candle_repair(Instant::now()).unwrap();
            state.mark_live_disconnected(Some(&stream));
            // The next candle after a second outage extends the same hole.
            assert!(send(&mut state, 180_000, 180_010));
            state.finish_candle_repair(stream, old, Ok(vec![test_kline(100.0, 60_000)]));
            assert!(state.analytics_status.is_paused());
            let (_, new, from, end) = state.pending_candle_repair(Instant::now()).unwrap();
            assert_ne!(old, new);
            assert_eq!((from.as_u64(), end.as_u64()), (120_000, 180_000));
            state.finish_candle_repair(stream, new, Ok(vec![test_kline(100.0, 120_000)]));
            assert!(!state.analytics_status.is_paused());
        }
    }

    fn live_candle_state(ticker: TickerInfo) -> (State, StreamKind) {
        let stream = StreamKind::Kline {
            ticker_info: ticker,
            timeframe: Timeframe::M1,
        };
        let mut state = State::new();
        state.streams = ResolvedStream::Ready(vec![stream]);
        state.feed_source = FeedSource::Live { connected: true };
        (state, stream)
    }

    fn send_candle(
        state: &mut State,
        stream: &StreamKind,
        minute: u64,
        coverage: UpdateCoverage,
    ) -> bool {
        let time = UnixMs::new(minute * 60_000);
        let meta = UpdateMeta::new(1, stream.ticker_info(), time, time, None, None, coverage);
        state.ingest_live_kline(stream, &test_kline(100.0, time.as_u64()), meta, 0)
    }

    fn candles(from: UnixMs, end: UnixMs) -> Vec<Kline> {
        (from.as_u64()..end.as_u64())
            .step_by(60_000)
            .map(|time| test_kline(100.0, time))
            .collect()
    }

    #[test]
    fn live_candles_continue_on_every_venue_while_a_hole_is_loaded() {
        for ticker in [binance_btc(), bybit_btc()] {
            let (mut state, stream) = live_candle_state(ticker);
            assert!(send_candle(
                &mut state,
                &stream,
                1,
                UpdateCoverage::Complete
            ));
            assert!(send_candle(&mut state, &stream, 4, UpdateCoverage::Gapped));
            assert!(state.analytics_status.is_paused());
            assert!(send_candle(
                &mut state,
                &stream,
                4,
                UpdateCoverage::Complete
            ));
            assert!(send_candle(
                &mut state,
                &stream,
                5,
                UpdateCoverage::Complete
            ));
            assert_eq!(state.feed_source(), FeedSource::Live { connected: true });

            let now = Instant::now();
            let (_, id, from, end) = state.pending_candle_repair(now).unwrap();
            assert_eq!((from.as_u64(), end.as_u64()), (60_000, 240_000));
            assert!(state.pending_candle_repair(now).is_none());
            state.finish_candle_repair(stream, uuid::Uuid::new_v4(), Ok(candles(from, end)));
            assert!(state.analytics_status.is_paused());
            state.finish_candle_repair(stream, id, Ok(candles(from, end)));
            assert!(!state.analytics_status.is_paused());
            assert!(
                state
                    .pending_candle_repair(now + MAX_REPAIR_RETRY)
                    .is_none()
            );
            assert!(!send_candle(
                &mut state,
                &stream,
                3,
                UpdateCoverage::Complete
            ));
        }
    }

    #[test]
    fn a_gap_inside_one_candle_loses_nothing() {
        let (mut state, stream) = live_candle_state(binance_btc());
        assert!(send_candle(
            &mut state,
            &stream,
            1,
            UpdateCoverage::Complete
        ));
        state.mark_live_disconnected(Some(&stream));
        assert!(send_candle(&mut state, &stream, 1, UpdateCoverage::Gapped));
        assert!(!state.analytics_status.is_paused());
        assert!(state.pending_candle_repair(Instant::now()).is_none());
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });
    }

    #[test]
    fn long_holes_load_in_chunks_and_are_limited() {
        let chunk = fetcher::RECOVERY_CHUNK_KLINES;
        let (mut state, stream) = live_candle_state(binance_btc());
        assert!(send_candle(
            &mut state,
            &stream,
            1,
            UpdateCoverage::Complete
        ));
        let last = 1 + 2 * chunk + 500;
        assert!(send_candle(
            &mut state,
            &stream,
            last,
            UpdateCoverage::Complete
        ));
        let mut sizes = Vec::new();
        while let Some((_, id, from, end)) = state.pending_candle_repair(Instant::now()) {
            assert!(state.analytics_status.is_paused());
            let rows = candles(from, end);
            sizes.push(rows.len() as u64);
            state.finish_candle_repair(stream, id, Ok(rows));
        }
        assert_eq!(sizes, vec![chunk, chunk, 500]);
        assert!(!state.analytics_status.is_paused());

        let far = last + MAX_REPAIR_KLINES + 10;
        assert!(send_candle(
            &mut state,
            &stream,
            far,
            UpdateCoverage::Complete
        ));
        let (_, _, from, _) = state.pending_candle_repair(Instant::now()).unwrap();
        assert_eq!(from.as_u64(), (far - MAX_REPAIR_KLINES) * 60_000);
    }

    #[test]
    fn failed_repairs_back_off_and_missing_candles_are_accepted_in_the_end() {
        let (mut state, stream) = live_candle_state(binance_btc());
        assert!(send_candle(
            &mut state,
            &stream,
            1,
            UpdateCoverage::Complete
        ));
        assert!(send_candle(
            &mut state,
            &stream,
            4,
            UpdateCoverage::Complete
        ));
        let mut now = Instant::now();
        for _ in 0..5 {
            let (_, id, _, _) = state.pending_candle_repair(now).unwrap();
            let failed = Err(RecoveryError::Failed("timeout".to_string()));
            state.finish_candle_repair(stream, id, failed);
            assert!(state.pending_candle_repair(Instant::now()).is_none());
            now = Instant::now() + 2 * MAX_REPAIR_RETRY;
        }
        assert!(state.analytics_status.is_paused());
        for attempt in 1..=MAX_INCOMPLETE_REPAIRS {
            assert!(state.analytics_status.is_paused(), "answer {attempt}");
            let (_, id, from, _) = state.pending_candle_repair(now).unwrap();
            let rows = vec![test_kline(100.0, from.as_u64())];
            state.finish_candle_repair(stream, id, Err(RecoveryError::Incomplete(rows)));
            now = Instant::now() + 2 * MAX_REPAIR_RETRY;
        }
        assert!(!state.analytics_status.is_paused());
        assert_eq!(repair_backoff(1), REPAIR_RETRY);
        assert_eq!(repair_backoff(2), REPAIR_RETRY * 2);
        assert_eq!(repair_backoff(u32::MAX), MAX_REPAIR_RETRY);
    }

    #[test]
    fn an_unanswered_repair_is_asked_again() {
        let (mut state, stream) = live_candle_state(binance_btc());
        assert!(send_candle(
            &mut state,
            &stream,
            1,
            UpdateCoverage::Complete
        ));
        assert!(send_candle(
            &mut state,
            &stream,
            3,
            UpdateCoverage::Complete
        ));
        let now = Instant::now();
        let (_, lost, from, end) = state.pending_candle_repair(now).unwrap();
        let (_, id, _, _) = state
            .pending_candle_repair(now + REPAIR_REQUEST_TIMEOUT)
            .unwrap();
        state.finish_candle_repair(stream, lost, Ok(candles(from, end)));
        assert!(state.analytics_status.is_paused());
        state.finish_candle_repair(stream, id, Ok(candles(from, end)));
        assert!(!state.analytics_status.is_paused());
    }

    #[test]
    fn paused_scanner_keeps_the_newest_candles_without_a_reload_loop() {
        let ticker = binance_btc();
        let mut state = State::new();
        state.set_content_and_streams(vec![ticker], ContentKind::Scanner);
        let stream = StreamKind::Kline {
            ticker_info: ticker,
            timeframe: Timeframe::M1,
        };
        state.streams = ResolvedStream::Ready(vec![stream]);
        state.feed_source = FeedSource::Live { connected: true };
        assert!(send_candle(
            &mut state,
            &stream,
            1,
            UpdateCoverage::Complete
        ));
        assert!(send_candle(
            &mut state,
            &stream,
            3,
            UpdateCoverage::Complete
        ));
        let last = MAX_PENDING_STUDY_BARS as u64 + 100;
        for minute in 4..=last {
            assert!(send_candle(
                &mut state,
                &stream,
                minute,
                UpdateCoverage::Complete
            ));
        }
        let rows = &state.pending_study_bars[&stream];
        assert_eq!(rows.len(), MAX_PENDING_STUDY_BARS);
        assert_eq!(rows.last_key_value().unwrap().0.as_u64(), last * 60_000);
        assert_eq!(state.candle_repairs.len(), 1);
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });

        let (_, id, from, end) = state.pending_candle_repair(Instant::now()).unwrap();
        state.finish_candle_repair(stream, id, Ok(candles(from, end)));
        assert!(!state.analytics_status.is_paused());
        assert!(state.pending_study_bars.is_empty());
    }

    #[test]
    fn scoped_disconnect_tracks_current_desired_streams() {
        let ticker_info = binance_btc();
        let candle = StreamKind::Kline {
            ticker_info,
            timeframe: Timeframe::M5,
        };
        let trades = StreamKind::Trades { ticker_info };
        let mut state = State::new();
        state.feed_source = FeedSource::Live { connected: true };
        state.streams = ResolvedStream::Ready(vec![candle, trades]);
        state.mark_live_disconnected(Some(&candle));
        state.set_subscription_generation(1);
        state.streams = ResolvedStream::Ready(vec![candle, trades]);
        state.mark_live_connected_on_ingest(&trades);
        assert_eq!(state.feed_source(), FeedSource::Live { connected: false });
        state.streams = ResolvedStream::Ready(vec![trades]);
        state.mark_live_connected_on_ingest(&trades);
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });
        state.streams = ResolvedStream::Ready(vec![candle, trades]);
        state.mark_live_disconnected(Some(&candle));
        state.mark_live_connected_on_ingest(&candle);
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });
        state.mark_live_disconnected(None);
        state.mark_live_connected_on_ingest(&trades);
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });
    }

    #[test]
    fn reconfiguring_same_instrument_preserves_retained_disconnect() {
        let ticker = binance_btc();
        let mut state = State::new();
        let streams = state.set_content_and_streams_with_generation(
            vec![ticker],
            ContentKind::TimeAndSales,
            1,
        );
        let retained = streams[0];
        state.feed_source = FeedSource::Live { connected: true };
        state.mark_live_disconnected(Some(&retained));
        let updated = state.set_content_and_streams_with_generation(
            vec![ticker],
            ContentKind::TimeAndSales,
            1,
        );
        assert!(updated.contains(&retained));
        assert!(state.disconnected_streams.contains(&retained));
        state.mark_live_connected_on_ingest(&retained);
        assert_eq!(state.feed_source(), FeedSource::Live { connected: true });
    }

    fn data_sources() -> DataSources {
        let client = reqwest::Client::new();
        DataSources {
            api_http: client.clone(),
            exchange: AdapterHandles::spawn_venues(
                &client,
                std::iter::empty::<exchange::adapter::Venue>(),
                None,
            ),
            server: None,
        }
    }

    fn binance_btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn bybit_btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BybitLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn test_kline(close: f64, ts_ms: u64) -> Kline {
        Kline {
            time: UnixMs::from_millis(ts_ms),
            open: Price::from_f64(close - 1.0),
            high: Price::from_f64(close + 1.0),
            low: Price::from_f64(close - 2.0),
            close: Price::from_f64(close),
            volume: Volume::TotalOnly(Qty::from_f64(10.0)),
        }
    }

    fn trigger_initial_kline_fetch(state: &mut State, ds: &DataSources) -> (uuid::Uuid, Timeframe) {
        let reqs = match state.invalidate(Instant::now()) {
            Some(Action::Chart(super::super::ChartAction::RequestFetch(reqs))) => reqs,
            _ => panic!("expected RequestFetch from invalidate"),
        };
        let req_id = reqs[0].req_id;
        let timeframe = match reqs[0].stream {
            Some(StreamKind::Kline { timeframe, .. }) => timeframe,
            other => panic!("expected Kline stream in FetchSpec, got {other:?}"),
        };
        let _ = state.request_fetch(ds, reqs);
        (req_id, timeframe)
    }

    #[test]
    fn recovery_history_aba() {
        let ds = data_sources();
        let binance = binance_btc();
        let bybit = bybit_btc();
        let mut state = State::new();

        // Select A1 and register its historical fetch.
        state.set_content_and_streams(vec![binance], ContentKind::CandlestickChart);
        let (req_a1, timeframe) = trigger_initial_kline_fetch(&mut state, &ds);

        // Switch to B.
        state.set_content_and_streams(vec![bybit], ContentKind::CandlestickChart);
        let _ = trigger_initial_kline_fetch(&mut state, &ds);

        // Switch back to A2 and register a new historical fetch.
        state.set_content_and_streams(vec![binance], ContentKind::CandlestickChart);
        let (req_a2, timeframe_a2) = trigger_initial_kline_fetch(&mut state, &ds);
        assert_eq!(timeframe, timeframe_a2);
        assert_ne!(req_a1, req_a2);

        // Deliver old A1 through real fetched-data acceptance: must be rejected.
        let rejected_before = state.rejected_count;
        state.insert_hist_klines(
            Some(req_a1),
            timeframe,
            binance,
            &[test_kline(101.0, 1_700_000_000_000)],
            true,
            true,
        );
        assert!(
            state.rejected_count > rejected_before,
            "old A1 delivery must be visibly rejected"
        );
        assert_eq!(
            state.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleGeneration)
        );
        assert_eq!(
            state
                .content
                .chart_snapshot()
                .expect("chart snapshot")
                .bar_count,
            0
        );
        assert!(
            !state.accepts_fetched_data(Some(req_a1), binance, true),
            "old A1 request ID must be rejected by accepts_fetched_data"
        );

        // Deliver current A2 through real fetched-data acceptance: must be accepted.
        let rejected_before_a2 = state.rejected_count;
        state.insert_hist_klines(
            Some(req_a2),
            timeframe,
            binance,
            &[test_kline(202.0, 1_700_000_060_000)],
            true,
            true,
        );
        assert_eq!(state.rejected_count, rejected_before_a2);
        let snap = state.content.chart_snapshot().expect("chart snapshot");
        assert_eq!(snap.bar_count, 1);
        assert_eq!(snap.latest_price, Some(Price::from_f64(202.0)));
    }

    #[test]
    fn recovery_history_multipart_and_untagged() {
        let ds = data_sources();
        let binance = binance_btc();
        let bybit = bybit_btc();
        let mut state = State::new();

        state.set_content_and_streams(vec![binance], ContentKind::CandlestickChart);
        let (req_id, timeframe) = trigger_initial_kline_fetch(&mut state, &ds);

        // Multipart batch 1 (`is_batches_done = false`) is accepted and keeps registration.
        state.insert_hist_klines(
            Some(req_id),
            timeframe,
            binance,
            &[test_kline(110.0, 1_700_000_000_000)],
            false,
            true,
        );
        assert_eq!(state.rejected_count, 0);
        assert_eq!(
            state
                .content
                .chart_snapshot()
                .expect("chart snapshot")
                .bar_count,
            1
        );

        // Multipart batch 2 (`is_batches_done = false`) is still accepted.
        state.insert_hist_klines(
            Some(req_id),
            timeframe,
            binance,
            &[test_kline(112.0, 1_700_000_060_000)],
            false,
            true,
        );
        assert_eq!(state.rejected_count, 0);
        assert_eq!(
            state
                .content
                .chart_snapshot()
                .expect("chart snapshot")
                .bar_count,
            2
        );

        // Final completion batch (`is_batches_done = true`) is accepted and cleans up `req_id`.
        state.insert_hist_klines(Some(req_id), timeframe, binance, &[], true, true);
        assert_eq!(state.rejected_count, 0);

        // Replaying the completed `req_id` must now be rejected.
        assert!(!state.accepts_fetched_data(Some(req_id), binance, true));
        assert_eq!(state.rejected_count, 1);
        assert_eq!(
            state.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleGeneration)
        );

        // Untagged batch (`req_id = None`) for current instrument is preserved.
        let rejected_before_untagged = state.rejected_count;
        state.insert_hist_klines(
            None,
            timeframe,
            binance,
            &[test_kline(115.0, 1_700_000_120_000)],
            true,
            true,
        );
        assert_eq!(state.rejected_count, rejected_before_untagged);
        assert_eq!(
            state
                .content
                .chart_snapshot()
                .expect("chart snapshot")
                .bar_count,
            3
        );

        // Untagged batch for mismatched instrument is rejected.
        assert!(!state.accepts_fetched_data(None, bybit, true));
        assert_eq!(
            state.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::InstrumentMismatch)
        );
    }

    #[test]
    fn recovery_history_failure_and_unknown_cleanup() {
        let ds = data_sources();
        let binance = binance_btc();
        let mut state = State::new();

        state.set_content_and_streams(vec![binance], ContentKind::CandlestickChart);
        let (req_id, _) = trigger_initial_kline_fetch(&mut state, &ds);

        // Unknown request ID for active instrument is rejected.
        let unknown_id = uuid::Uuid::new_v4();
        assert!(!state.accepts_fetched_data(Some(unknown_id), binance, true));
        assert_eq!(
            state.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleGeneration)
        );

        // Failure cleans up registration so subsequent delivery with the same ID is rejected.
        assert!(state.apply_fetch_failure(req_id));
        assert!(!state.accepts_fetched_data(Some(req_id), binance, true));

        // Stale trade no-data delivery is rejected and does not pass through.
        assert!(!state.apply_trade_fetch_no_data(binance, unknown_id, true));
    }

    #[test]
    fn pane_header_renders_source_badge_once() {
        let binance = binance_btc();
        let mut state = State::new();
        state.set_content_and_streams(vec![binance], ContentKind::Ladder);
        state.feed_source = FeedSource::Demo;
        state.refresh_ui_snapshot();
        assert_eq!(state.source_badge_label(), Some("DEMO"));

        let main_id = window::Id::unique();
        let main_window = Window::new(main_id);
        let client = reqwest::Client::new();
        let handles = AdapterHandles::spawn_venues(
            &client,
            std::iter::empty::<exchange::adapter::Venue>(),
            None,
        );
        let (tickers_table, _task) =
            TickersTable::new(handles, data::MarketMetadata::default(), client);
        let theme_state = ThemeState::new(data::Theme::default());
        let chart_resources = SharedChartResources::default();

        let (grid, pane_id) = pane_grid::State::new(state);
        let _content = grid.get(pane_id).unwrap().view(
            pane_id,
            1,
            false,
            false,
            main_id,
            &main_window,
            UserTimezone::Utc,
            PixelRatio::default(),
            &tickers_table,
            &theme_state,
            &chart_resources,
        );

        // `pane_grid::Content` exposes no Debug or accessors in iced, so
        // the rendered header cannot be introspected here. Guard the
        // regression at its emission site instead: `view` must consult
        // `source_badge_label` exactly once (it previously pushed the
        // badge in two separate blocks, rendering "DEMO DEMO").
        let source = include_str!("state.rs");
        let view_start = source.find("pub fn view<'a>(").expect("view fn exists");
        let view_end = source[view_start..]
            .find("pub fn update(")
            .expect("update fn follows view")
            + view_start;
        assert_eq!(
            source[view_start..view_end]
                .matches("source_badge_label")
                .count(),
            1,
            "pane header must emit the source badge exactly once"
        );
    }

    #[test]
    fn active_pane_picker_cannot_leave_stale_starter_state() {
        let binance = binance_btc();
        let mut state = State::new();
        state.set_content_and_streams(vec![binance], ContentKind::Ladder);
        state.feed_source = FeedSource::Demo;
        state.link_group = Some(LinkGroup::A);
        state.refresh_ui_snapshot();
        assert!(state.stream_pair().is_some());

        // The active-pane picker must not offer Starter (emptying a pane
        // is ReplacePane's reset, not a content switch).
        let (options, selected) = state.content_picker_options();
        assert!(
            !options.contains(&ContentKind::Starter),
            "active picker offered Starter: {options:?}"
        );
        assert!(options.contains(&ContentKind::ShaderHeatmap));
        assert_eq!(selected, ContentKind::Ladder);

        // Even if ContentSelected(Starter) is sent directly, it must not
        // leave live subscriptions, an instrument, a feed mode, or a
        // stale snapshot behind, and it must refresh streams.
        let mut chart_settings = ChartSettings::default();
        let resources = SharedChartResources::default();
        let effect = state.update(
            Event::ContentSelected(ContentKind::Starter),
            &mut chart_settings,
            &resources,
        );
        assert!(
            matches!(effect, Some(Effect::RefreshStreams)),
            "expected RefreshStreams effect, got {effect:?}"
        );
        assert_eq!(state.content.kind(), ContentKind::Starter);
        assert_eq!(state.selected_instrument, None);
        assert_eq!(state.feed_source(), FeedSource::None);
        assert_eq!(state.source_badge_label(), None);
        assert!(state.stream_pair().is_none());
        let snapshot = state.ui_snapshot();
        assert_eq!(snapshot.content_kind, ContentKind::Starter);
        assert_eq!(snapshot.selected_instrument, None);
        assert_eq!(snapshot.link_group, Some(LinkGroup::A));
    }

    #[test]
    fn title_bar_tier_thresholds_and_unmeasured_width() {
        assert_eq!(title_bar_tier(0.0), TitleBarTier::Wide);
        assert_eq!(title_bar_tier(f32::NAN), TitleBarTier::Wide);
        assert_eq!(title_bar_tier(240.0), TitleBarTier::Narrow);
        assert_eq!(
            title_bar_tier(TITLE_BAR_COMPACT_MIN_PX - 1.0),
            TitleBarTier::Narrow
        );
        assert_eq!(
            title_bar_tier(TITLE_BAR_COMPACT_MIN_PX),
            TitleBarTier::Compact
        );
        assert_eq!(
            title_bar_tier(TITLE_BAR_WIDE_MIN_PX - 1.0),
            TitleBarTier::Compact
        );
        assert_eq!(title_bar_tier(TITLE_BAR_WIDE_MIN_PX), TitleBarTier::Wide);
        assert_eq!(title_bar_tier(1920.0), TitleBarTier::Wide);

        assert!(title_bar_shows_modifiers(TitleBarTier::Wide));
        assert!(title_bar_shows_modifiers(TitleBarTier::Compact));
        assert!(!title_bar_shows_modifiers(TitleBarTier::Narrow));
    }

    #[test]
    fn content_picker_width_shrinks_to_selected_label_in_narrow_title_bar() {
        // Wide preserves the legacy fixed 150px for every kind.
        for kind in ContentKind::ALL {
            assert_eq!(
                content_picker_width(kind, TitleBarTier::Wide),
                CONTENT_PICKER_MAX_WIDTH_PX,
                "{kind} wide picker must keep the legacy width"
            );
        }

        // Compact sizes to the selected label: the right-column kinds
        // at 1366px (Ladder, Time&Sales) must be narrower than 150px so
        // they no longer crowd the ticker button, badge and controls,
        // while the longest label still fits within the cap.
        let ladder = content_picker_width(ContentKind::Ladder, TitleBarTier::Compact);
        let tape = content_picker_width(ContentKind::TimeAndSales, TitleBarTier::Compact);
        let heatmap = content_picker_width(ContentKind::ShaderHeatmap, TitleBarTier::Compact);
        let candles = content_picker_width(ContentKind::CandlestickChart, TitleBarTier::Compact);
        assert!(ladder < CONTENT_PICKER_MAX_WIDTH_PX, "ladder {ladder}");
        assert!(tape < CONTENT_PICKER_MAX_WIDTH_PX, "tape {tape}");
        assert!(ladder >= CONTENT_PICKER_MIN_WIDTH_PX);
        assert!(tape >= CONTENT_PICKER_MIN_WIDTH_PX);
        assert!(
            ladder <= heatmap && heatmap <= candles,
            "picker width must grow with label length: {ladder} {heatmap} {candles}"
        );
        assert!(candles <= CONTENT_PICKER_MAX_WIDTH_PX);

        // Narrow caps every kind at 96px, still at or above the floor.
        for kind in ContentKind::ALL {
            let width = content_picker_width(kind, TitleBarTier::Narrow);
            assert!(
                (CONTENT_PICKER_MIN_WIDTH_PX..=CONTENT_PICKER_NARROW_MAX_WIDTH_PX).contains(&width),
                "{kind} narrow picker width {width} out of bounds"
            );
        }
        assert!(
            content_picker_width(ContentKind::CandlestickChart, TitleBarTier::Narrow)
                < content_picker_width(ContentKind::CandlestickChart, TitleBarTier::Wide)
        );
    }

    #[test]
    fn pane_ticker_label_shortens_by_tier_and_elide_end_is_char_safe() {
        let full = "BINANCE LinearPerps · BTCUSDT";
        let venue = "BINANCE BTCUSDT";
        let symbol = "BTCUSDT";

        assert_eq!(
            pane_ticker_label(full, venue, symbol, TitleBarTier::Wide),
            full
        );
        assert_eq!(
            pane_ticker_label(full, venue, symbol, TitleBarTier::Compact),
            venue
        );
        assert_eq!(
            pane_ticker_label(full, venue, symbol, TitleBarTier::Narrow),
            symbol
        );

        // Multi-source suffix survives the short forms when it fits.
        assert_eq!(
            pane_ticker_label(
                "BINANCE LinearPerps · BTCUSDT +2",
                "BINANCE BTCUSDT +2",
                "BTCUSDT +2",
                TitleBarTier::Narrow
            ),
            "BTCUSDT +2"
        );

        // Overlong forms are elided to the tier cap, char-counted.
        let long_symbol = "1000PEPEUSDT-PERPETUAL";
        let narrow = pane_ticker_label(full, venue, long_symbol, TitleBarTier::Narrow);
        assert_eq!(narrow.chars().count(), 16);
        assert!(narrow.ends_with('…'), "{narrow}");

        // elide_end: unchanged when it fits, char-safe on multibyte
        // input, and never wider than the cap.
        assert_eq!(elide_end("abc", 3), "abc");
        assert_eq!(elide_end("abc", 8), "abc");
        assert_eq!(elide_end("", 4), "");
        assert_eq!(elide_end("abcdef", 0), "");
        let elided = elide_end("αααααα", 4);
        assert_eq!(elided, "ααα…");
        assert_eq!(elided.chars().count(), 4);
    }

    #[test]
    fn title_bar_notice_elides_instead_of_overlapping_controls() {
        let full = "Resyncing depth | Paused: sequence gap | Rej#3: StaleGeneration";
        assert_eq!(title_bar_notice_text(full, TitleBarTier::Wide), full);

        let compact = title_bar_notice_text(full, TitleBarTier::Compact);
        assert_eq!(compact.chars().count(), 32);
        assert!(compact.ends_with('…'), "{compact}");

        let narrow = title_bar_notice_text(full, TitleBarTier::Narrow);
        assert_eq!(narrow.chars().count(), 20);
        assert!(narrow.ends_with('…'), "{narrow}");
        assert!(compact.starts_with("Resyncing depth"));
        assert!(narrow.starts_with("Resyncing depth"));

        // Short notices pass through at every tier.
        for tier in [
            TitleBarTier::Wide,
            TitleBarTier::Compact,
            TitleBarTier::Narrow,
        ] {
            assert_eq!(
                title_bar_notice_text("Resyncing depth", tier),
                "Resyncing depth"
            );
        }
    }

    #[test]
    fn pane_view_sizes_picker_by_tier_not_fixed_150px() {
        // Guard the emission site (iced elements expose no accessors):
        // the legacy unconditional Fixed(150.0) picker width must not
        // return, and the title bar must be built through the tiered
        // helpers.
        let source = include_str!("state.rs");
        let view_start = source.find("pub fn view<'a>(").expect("view fn exists");
        let view_end = source[view_start..]
            .find("pub fn update(")
            .expect("update fn follows view")
            + view_start;
        let view_source = &source[view_start..view_end];
        let fixed_150 = concat!("Length::Fixed(15", "0.0)");
        assert!(
            !view_source.contains(fixed_150) && !source.contains(fixed_150),
            "picker must not return to a fixed 150px width"
        );
        assert!(
            source.contains("content_picker_width(selected, tier)"),
            "picker width must come from the tiered helper"
        );
        assert!(
            source.contains("pane_title_left"),
            "title bar must be built by the tiered builder"
        );
    }

    #[test]
    fn scanner_add_ticker_records_lag_before_stream_growth_and_remove_clears() {
        let binance = binance_btc();
        let bybit = bybit_btc();
        let mut state = State::new();
        state.set_content_and_streams(vec![binance], ContentKind::Scanner);

        fn scanner_of(state: &State) -> &Scanner {
            match &state.content {
                Content::Scanner(Some(panel)) => panel,
                other => panic!("expected scanner pane, got {other}"),
            }
        }
        let scanner = scanner_of;
        let ready_count =
            |state: &State| state.streams.ready_iter().map(|it| it.count()).unwrap_or(0);

        assert_eq!(scanner(&state).event_lag_samples(), 0);
        assert_eq!(scanner(&state).event_lag_ms(), None);
        assert_eq!(scanner(&state).coverage_for(binance.instrument_id()), None);
        assert_eq!(ready_count(&state), 2);

        // Add flow with no accepted update yet on this pane: no lag
        // sample is synthesized and no coverage is fabricated, but
        // the resolved stream set still grows to include the ticker.
        let effect = state.change_scanner_ticker(RowSelection::Add(bybit));
        assert!(matches!(effect, Some(Effect::RefreshStreams)));
        assert_eq!(scanner(&state).event_lag_samples(), 0);
        assert_eq!(scanner(&state).event_lag_ms(), None);
        assert_eq!(ready_count(&state), 4);
        assert!(
            state
                .streams
                .ready_iter()
                .unwrap()
                .any(|stream| { stream.ticker_info().instrument_id() == bybit.instrument_id() })
        );
        assert_eq!(scanner(&state).coverage_for(bybit.instrument_id()), None);

        // Duplicate add: rejected before any mutation.
        let effect = state.change_scanner_ticker(RowSelection::Add(bybit));
        assert!(effect.is_none());
        assert_eq!(scanner(&state).event_lag_samples(), 0);
        assert_eq!(scanner(&state).event_lag_ms(), None);
        assert_eq!(scanner(&state).coverage_for(bybit.instrument_id()), None);
        assert_eq!(ready_count(&state), 4);
        assert_eq!(scanner(&state).watchlist().len(), 2);

        // Remove flow: streams shrink and the ticker's coverage is gone.
        let effect = state.change_scanner_ticker(RowSelection::Remove(bybit));
        assert!(matches!(effect, Some(Effect::RefreshStreams)));
        assert_eq!(ready_count(&state), 2);
        assert_eq!(scanner(&state).coverage_for(bybit.instrument_id()), None);
        assert_eq!(scanner(&state).watchlist().len(), 1);

        // Feed-source reset clears zones/coverage on the panel.
        {
            let Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected scanner pane");
            };
            panel
                .seed_zone(
                    crate::screen::dashboard::pane::content::scanner::SeededZone::new(
                        "reset-me",
                        binance,
                        Timeframe::M5,
                        exchange::unit::Price::from_f64(100.0),
                        exchange::unit::Price::from_f64(110.0),
                    ),
                )
                .unwrap();
        }
        assert_eq!(scanner(&state).zones().len(), 1);
        {
            let Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected scanner pane");
            };
            panel.record_prior_event_lag(UnixMs::new(1_000), UnixMs::new(1_400));
        }
        assert_eq!(scanner(&state).event_lag_samples(), 1);
        state.set_feed_source(
            FeedSource::Live { connected: false },
            state.subscription_generation.saturating_add(1),
        );
        assert!(scanner(&state).zones().is_empty());
        assert_eq!(scanner(&state).coverage_for(binance.instrument_id()), None);
        assert_eq!(scanner(&state).event_lag_ms(), None);
        assert_eq!(scanner(&state).event_lag_samples(), 0);
    }

    #[test]
    fn scanner_add_with_actual_prior_lag_snapshots_it_without_fabricated_coverage() {
        let binance = binance_btc();
        let bybit = bybit_btc();
        let mut state = State::new();
        state.set_content_and_streams(vec![binance], ContentKind::Scanner);

        fn scanner_of(state: &State) -> &Scanner {
            match &state.content {
                Content::Scanner(Some(panel)) => panel,
                other => panic!("expected scanner pane, got {other}"),
            }
        }

        // A genuinely accepted prior update exists on the pane.
        state.last_exchange_time = Some(UnixMs::new(1_000));
        state.last_arrival_time = Some(UnixMs::new(1_250));
        state.coverage = Some(UpdateCoverage::Partial);

        let effect = state.change_scanner_ticker(RowSelection::Add(bybit));
        assert!(matches!(effect, Some(Effect::RefreshStreams)));
        // The actual prior lag is snapshotted before growth...
        assert_eq!(scanner_of(&state).event_lag_samples(), 1);
        assert_eq!(scanner_of(&state).event_lag_ms(), Some(250));
        assert_eq!(scanner_of(&state).watchlist().len(), 2);
        // ...but the prior pane coverage is not attributed to the
        // new ticker: it stays explicitly missing.
        assert_eq!(scanner_of(&state).coverage_for(bybit.instrument_id()), None);

        // A duplicate add afterwards changes nothing.
        let effect = state.change_scanner_ticker(RowSelection::Add(bybit));
        assert!(effect.is_none());
        assert_eq!(scanner_of(&state).event_lag_samples(), 1);
        assert_eq!(scanner_of(&state).event_lag_ms(), Some(250));
    }

    #[test]
    fn scanner_add_at_capacity_rejects_without_lag_or_coverage() {
        let tickers: Vec<TickerInfo> = (0..16)
            .map(|index| {
                TickerInfo::new(
                    Ticker::new(&format!("COIN{index}"), Exchange::BinanceLinear),
                    0.1,
                    0.001,
                    None,
                )
            })
            .collect();
        let extra = TickerInfo::new(
            Ticker::new("COINEXTRA", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let mut state = State::new();
        state.set_content_and_streams(tickers, ContentKind::Scanner);
        state.last_exchange_time = Some(UnixMs::new(1_000));
        state.last_arrival_time = Some(UnixMs::new(1_999));
        state.coverage = Some(UpdateCoverage::Complete);

        fn scanner_of(state: &State) -> &Scanner {
            match &state.content {
                Content::Scanner(Some(panel)) => panel,
                other => panic!("expected scanner pane, got {other}"),
            }
        }
        let ready_count = state.streams.ready_iter().map(|it| it.count()).unwrap_or(0);
        assert_eq!(ready_count, 32);

        let effect = state.change_scanner_ticker(RowSelection::Add(extra));
        assert!(effect.is_none());
        assert_eq!(scanner_of(&state).event_lag_samples(), 0);
        assert_eq!(scanner_of(&state).event_lag_ms(), None);
        assert_eq!(scanner_of(&state).coverage_for(extra.instrument_id()), None);
        assert_eq!(scanner_of(&state).watchlist().len(), 16);
        assert_eq!(
            state.streams.ready_iter().map(|it| it.count()).unwrap_or(0),
            32
        );
    }

    #[test]
    fn scanner_panel_creation_without_prior_update_keeps_lag_and_coverage_unknown() {
        fn scanner_of(state: &State) -> &Scanner {
            match &state.content {
                Content::Scanner(Some(panel)) => panel,
                other => panic!("expected scanner pane, got {other}"),
            }
        }

        // No prior accepted update: nothing is synthesized.
        let mut fresh = State::new();
        fresh.set_content_and_streams(vec![binance_btc()], ContentKind::Scanner);
        assert_eq!(scanner_of(&fresh).event_lag_samples(), 0);
        assert_eq!(scanner_of(&fresh).event_lag_ms(), None);
        assert_eq!(
            scanner_of(&fresh).coverage_for(binance_btc().instrument_id()),
            None
        );

        // Only one timestamp present: still explicitly unknown.
        let mut partial = State::new();
        partial.last_exchange_time = Some(UnixMs::new(1_000));
        partial.coverage = Some(UpdateCoverage::Complete);
        partial.set_content_and_streams(vec![bybit_btc()], ContentKind::Scanner);
        assert_eq!(scanner_of(&partial).event_lag_samples(), 0);
        assert_eq!(scanner_of(&partial).event_lag_ms(), None);
        assert_eq!(
            scanner_of(&partial).coverage_for(bybit_btc().instrument_id()),
            None
        );

        // A complete actual prior pair: lag is snapshotted, coverage
        // is not carried over as fabricated Complete.
        let mut prior = State::new();
        prior.last_exchange_time = Some(UnixMs::new(2_000));
        prior.last_arrival_time = Some(UnixMs::new(2_400));
        prior.coverage = Some(UpdateCoverage::Complete);
        prior.set_content_and_streams(vec![bybit_btc()], ContentKind::Scanner);
        assert_eq!(scanner_of(&prior).event_lag_samples(), 1);
        assert_eq!(scanner_of(&prior).event_lag_ms(), Some(400));
        assert_eq!(
            scanner_of(&prior).coverage_for(bybit_btc().instrument_id()),
            None
        );
    }

    fn liquidity_study(visible: bool, range_bps: u16) -> data::chart::kline::KlineStudy {
        data::chart::kline::KlineStudy::Liquidity {
            visible,
            opacity_percent: 55,
            range_bps,
            contrast: data::chart::kline::HeatContrast::Auto,
            show_walls: true,
            show_icebergs: true,
            wall_multiple: 5,
        }
    }

    /// A candle chart with its M1 kline stream and, when asked, the liquidity study on.
    fn candle_state_with_liquidity(ticker: TickerInfo, visible: bool) -> State {
        let mut state = State::new();
        state.set_content_and_streams(vec![ticker], ContentKind::CandlestickChart);
        state.feed_source = FeedSource::Live { connected: true };
        if visible {
            apply_chart_command(
                &mut state,
                ChartCommand::Study(StudyCommand::Toggle(liquidity_study(true, 100))),
            );
        }
        state
    }

    fn apply_chart_command(state: &mut State, command: ChartCommand) {
        let Content::Kline {
            chart: Some(chart), ..
        } = &mut state.content
        else {
            panic!("candle chart expected");
        };
        let _ = chart.apply_command(command);
        state.sync_desired_streams();
    }

    fn depth_streams(state: &State) -> Vec<StreamKind> {
        state
            .streams
            .ready_iter()
            .into_iter()
            .flatten()
            .filter(|stream| matches!(stream, StreamKind::Depth { .. }))
            .copied()
            .collect()
    }

    fn liquidity_columns(state: &State) -> usize {
        let Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            panic!("candle chart expected");
        };
        chart.liquidity_column_count().expect("liquidity layer")
    }

    fn sized_book(bid: f64, ask: f64) -> Depth {
        Depth {
            bids: [(Price::from_f64(bid), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(ask), Qty::from_f64(3.0))]
                .into_iter()
                .collect(),
        }
    }

    fn send_book(
        state: &mut State,
        stream: &StreamKind,
        at: u64,
        sequence: Option<u64>,
        prev: Option<u64>,
        coverage: UpdateCoverage,
    ) -> bool {
        let meta = UpdateMeta::new(
            state.subscription_generation.max(1),
            stream.ticker_info(),
            UnixMs::new(at),
            UnixMs::new(at),
            sequence,
            prev,
            coverage,
        );
        let depth = sized_book(100.0, 100.1);
        state.ingest_live_depth(stream, UnixMs::new(at), &depth, meta, 0)
    }

    #[test]
    fn a_trade_gap_through_the_feed_ends_the_walls_and_leaves_the_heatmap_running() {
        use data::chart::kline::MarkFate;

        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let depth = depth_streams(&state)[0];
        let trades = StreamKind::Trades {
            ticker_info: ticker,
        };
        assert!(state.matches_stream(&trades), "walls need the trades feed");

        let level = |price: f64, qty: f64| (Price::from_f64(price), Qty::from_f64(qty));
        let book = Depth {
            bids: (1..=20)
                .map(|i| {
                    level(
                        60_000.0 - f64::from(i) * 5.0,
                        if i == 4 { 50.0 } else { 1.0 },
                    )
                })
                .collect(),
            asks: (1..=20)
                .map(|i| level(60_000.0 + f64::from(i) * 5.0, 1.0))
                .collect(),
        };
        let generation = state.subscription_generation.max(1);
        let meta = |at: u64, seq: Option<u64>, coverage| {
            let time = UnixMs::new(at);
            UpdateMeta::new(generation, ticker, time, time, seq, None, coverage)
        };
        for seq in 1..=8 {
            let at = seq * 1_000;
            let meta = meta(at, Some(seq), UpdateCoverage::Complete);
            assert!(state.ingest_live_depth(&depth, UnixMs::new(at), &book, meta, 0));
        }

        let gap = meta(8_500, None, UpdateCoverage::Gapped);
        state.ingest_live_trades(&trades, &[], UnixMs::new(8_500), gap, 0);

        let Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            panic!("candle chart expected");
        };
        let marks = chart.liquidity_marks();
        assert_eq!(marks.len(), 1, "marks {marks:?}");
        assert!(marks[0].is_bid);
        assert_eq!(marks[0].fate, MarkFate::Unknown);

        // The book feed itself is whole, so the next book still counts.
        let next = meta(9_000, Some(9), UpdateCoverage::Complete);
        assert!(state.ingest_live_depth(&depth, UnixMs::new(9_000), &book, next, 0));
    }

    #[test]
    fn a_book_gap_on_a_candle_chart_leaves_its_analytics_alone() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let depth = depth_streams(&state)[0];
        // The chart opens on M5, so the candle is a five-minute bar.
        let kline = StreamKind::Kline {
            ticker_info: ticker,
            timeframe: Timeframe::M5,
        };
        assert!(send_candle(&mut state, &kline, 5, UpdateCoverage::Complete));
        assert!(send_book(
            &mut state,
            &depth,
            60_500,
            Some(1),
            None,
            UpdateCoverage::Complete
        ));

        let before = (
            state.analytics_status.clone(),
            state.last_exchange_time,
            state.last_arrival_time,
            state.coverage,
            state.rejected_count,
            state.notifications.toasts().len(),
        );
        assert!(matches!(before.0, AnalyticsStatus::Active));

        // A gapped book pauses nothing and is not counted as a rejection.
        assert!(!send_book(
            &mut state,
            &depth,
            61_000,
            Some(5),
            Some(4),
            UpdateCoverage::Gapped
        ));
        // The next incremental book waits for the snapshot and is ignored silently.
        assert!(!send_book(
            &mut state,
            &depth,
            61_500,
            Some(6),
            Some(5),
            UpdateCoverage::Complete
        ));
        let during = (
            state.analytics_status.clone(),
            state.last_exchange_time,
            state.last_arrival_time,
            state.coverage,
            state.rejected_count,
            state.notifications.toasts().len(),
        );
        assert_eq!(during, before);
        assert!(!state.analytics_status.is_paused());

        assert!(send_book(
            &mut state,
            &depth,
            62_000,
            Some(7),
            None,
            UpdateCoverage::Snapshot
        ));
        assert_eq!(state.rejected_count, 0);
        assert_eq!(state.coverage, Some(UpdateCoverage::Complete));
        assert_eq!(state.last_exchange_time, Some(UnixMs::new(300_000)));
    }

    #[test]
    fn first_incremental_book_on_a_candle_chart_needs_no_snapshot() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let depth = depth_streams(&state)[0];
        assert!(send_book(
            &mut state,
            &depth,
            1_000,
            Some(10),
            None,
            UpdateCoverage::Complete
        ));
        assert!(send_book(
            &mut state,
            &depth,
            2_000,
            Some(11),
            Some(10),
            UpdateCoverage::Complete
        ));
        assert_eq!(state.rejected_count, 0);
        assert!(state.notifications.toasts().is_empty());
    }

    #[test]
    fn stale_sequence_on_a_candle_chart_is_refused_without_a_rejection() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let depth = depth_streams(&state)[0];
        assert!(send_book(
            &mut state,
            &depth,
            1_000,
            Some(10),
            None,
            UpdateCoverage::Complete
        ));
        assert!(!send_book(
            &mut state,
            &depth,
            1_500,
            Some(10),
            Some(9),
            UpdateCoverage::Complete
        ));
        assert!(!send_book(
            &mut state,
            &depth,
            1_600,
            Some(9),
            Some(8),
            UpdateCoverage::Complete
        ));
        assert_eq!(state.rejected_count, 0);
        assert!(!state.analytics_status.is_paused());
        assert_eq!(state.last_exchange_time, None);
    }

    #[test]
    fn sequence_jump_on_a_candle_chart_restarts_the_holding_without_pausing() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let depth = depth_streams(&state)[0];
        assert!(send_book(
            &mut state,
            &depth,
            1_000,
            Some(10),
            None,
            UpdateCoverage::Complete
        ));
        assert!(send_book(
            &mut state,
            &depth,
            2_000,
            Some(11),
            Some(10),
            UpdateCoverage::Complete
        ));
        // Books 12 to 19 were missed. The jump is accepted as a fresh start.
        assert!(send_book(
            &mut state,
            &depth,
            3_000,
            Some(20),
            Some(19),
            UpdateCoverage::Complete
        ));
        assert!(send_book(
            &mut state,
            &depth,
            4_000,
            Some(21),
            Some(20),
            UpdateCoverage::Complete
        ));
        assert_eq!(state.rejected_count, 0);
        assert!(!state.analytics_status.is_paused());
        assert!(liquidity_columns(&state) >= 1);
    }

    #[test]
    fn liquidity_depth_stream_matches_a_ladder_for_every_venue() {
        let hyperliquid = TickerInfo::new(
            Ticker::new("BTC", Exchange::HyperliquidLinear),
            0.1,
            0.001,
            None,
        );
        for ticker in [binance_btc(), hyperliquid] {
            let mut ladder = State::new();
            ladder.set_content_and_streams(vec![ticker], ContentKind::Ladder);
            let ladder_depth = depth_streams(&ladder);
            assert_eq!(ladder_depth.len(), 1, "ladder depth for {ticker:?}");

            let candle = candle_state_with_liquidity(ticker, true);
            assert_eq!(depth_streams(&candle), ladder_depth, "{ticker:?}");

            let plain = candle_state_with_liquidity(ticker, false);
            assert!(depth_streams(&plain).is_empty(), "{ticker:?}");
        }
    }

    #[test]
    fn liquidity_study_adds_hides_and_removes_the_depth_stream() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, false);
        assert!(depth_streams(&state).is_empty());

        apply_chart_command(
            &mut state,
            ChartCommand::Study(StudyCommand::Toggle(liquidity_study(true, 100))),
        );
        let added = depth_streams(&state);
        assert_eq!(added.len(), 1);

        // Hidden still collects, so the stream stays subscribed.
        apply_chart_command(
            &mut state,
            ChartCommand::Study(StudyCommand::ToggleVisibility(
                data::chart::kline::KlineStudyId::Liquidity,
            )),
        );
        assert_eq!(depth_streams(&state), added);

        apply_chart_command(
            &mut state,
            ChartCommand::Study(StudyCommand::Remove(
                data::chart::kline::KlineStudyId::Liquidity,
            )),
        );
        assert!(depth_streams(&state).is_empty());
    }

    #[test]
    fn liquidity_study_on_a_tick_chart_has_no_depth_stream() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, false);
        apply_chart_command(
            &mut state,
            ChartCommand::SetBasis(data::chart::Basis::Tick(data::aggr::TickCount(50))),
        );
        apply_chart_command(
            &mut state,
            ChartCommand::Study(StudyCommand::Toggle(liquidity_study(true, 100))),
        );
        assert!(depth_streams(&state).is_empty());
    }

    /// A recorded stream of one full book and a few deltas, or bars only.
    fn replay_recording(
        ticker: TickerInfo,
        history: data::replay::HistoryKind,
    ) -> data::replay::ReplayStream {
        use data::replay::{NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplayStream};
        let instrument = ticker.instrument_id();
        let mut recorder = ReplayRecorder::new(ReplayRecorderConfig::new(1, instrument, history))
            .expect("recorder");
        let t0 = 1_700_000_040_000u64;
        let meta = |at: u64, seq: u64, prev: Option<u64>, coverage| {
            UpdateMeta::new(
                1,
                ticker,
                UnixMs::from_millis(at),
                UnixMs::from_millis(at),
                Some(seq),
                prev,
                coverage,
            )
        };
        let book = Depth {
            bids: [(Price::from_f64(64_000.0), Qty::from_f64(3.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(64_001.0), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
        };
        if history == data::replay::HistoryKind::BarOnly {
            for i in 0..4u64 {
                let open = t0 + i * 60_000;
                let bar = exchange::Kline::new(
                    UnixMs::from_millis(open),
                    64_000.0,
                    64_002.0,
                    63_998.0,
                    64_001.0,
                    exchange::Volume::BuySell(Qty::from_f64(5.0), Qty::from_f64(3.0)),
                    ticker.min_ticksize,
                );
                recorder
                    .record(NormalizedEvent::completed_bar(
                        instrument,
                        ticker.tick_lot_units(),
                        exchange::Timeframe::M1,
                        bar,
                        UpdateCoverage::Complete,
                        Some(UnixMs::from_millis(open + 60_000)),
                    ))
                    .expect("bar");
            }
        } else {
            recorder
                .record(NormalizedEvent::depth_snapshot(
                    instrument,
                    meta(t0, 1, None, UpdateCoverage::Snapshot),
                    &book,
                    Some(UnixMs::from_millis(t0)),
                ))
                .expect("snapshot");
            for i in 1..=8u64 {
                let at = t0 + i * 1_000;
                recorder
                    .record(NormalizedEvent::depth_delta(
                        instrument,
                        meta(at, i + 1, Some(i), UpdateCoverage::Complete),
                        [(Price::from_f64(64_000.0), Qty::from_f64(3.0 + i as f64))],
                        [],
                        Some(UnixMs::from_millis(at)),
                    ))
                    .expect("delta");
            }
        }
        let jsonl = recorder.finish_segment().to_jsonl().expect("jsonl");
        ReplayStream::load_jsonl_segments([&jsonl]).expect("stream")
    }

    fn replay_player(
        ticker: TickerInfo,
        history: data::replay::HistoryKind,
    ) -> data::replay::ReplayPlayer {
        use data::replay::{ReplayPlayer, ReplayPlayerConfig};
        let config = ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1);
        ReplayPlayer::new(replay_recording(ticker, history), config).expect("player")
    }

    /// Seeks the player to `at_ms` and returns the snapshot the replay tick applies.
    fn replay_tick(
        player: &mut data::replay::ReplayPlayer,
        at_ms: u64,
    ) -> data::replay::ReplayPlayerSnapshot {
        player.seek(UnixMs::from_millis(at_ms)).expect("seek");
        player.snapshot()
    }

    #[test]
    fn replay_keeps_the_liquidity_layer_across_ticks_and_clears_on_seek_back() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let mut player = replay_player(ticker, data::replay::HistoryKind::FullDepthAndTrades);
        let t0 = 1_700_000_040_000u64;

        let first = replay_tick(&mut player, t0 + 2_000);
        assert!(state.apply_replay_snapshot(&first, ticker, None, false));
        assert_eq!(liquidity_columns(&state), 0);

        let second = replay_tick(&mut player, t0 + 5_000);
        assert!(state.apply_replay_snapshot(&second, ticker, None, false));
        // The layer survived the tick and now holds the time between the two ticks.
        assert!(liquidity_columns(&state) >= 1);

        // A seek back drops what was held and starts again from the older tick.
        assert!(state.apply_replay_snapshot(&first, ticker, None, false));
        assert_eq!(liquidity_columns(&state), 0);
    }

    #[test]
    fn replay_without_depth_holds_nothing_and_live_data_does_not_mix_in() {
        let ticker = binance_btc();
        let mut state = candle_state_with_liquidity(ticker, true);
        let depth = depth_streams(&state)[0];
        assert!(send_book(
            &mut state,
            &depth,
            1_000,
            Some(1),
            None,
            UpdateCoverage::Snapshot
        ));
        assert!(send_book(
            &mut state,
            &depth,
            3_000,
            Some(2),
            Some(1),
            UpdateCoverage::Complete
        ));
        assert!(liquidity_columns(&state) >= 1);

        // Entering replay clears the live book, so the two sources never mix.
        let mut bars = replay_player(ticker, data::replay::HistoryKind::BarOnly);
        let t0 = 1_700_000_040_000u64;
        let bar_tick = replay_tick(&mut bars, t0 + 90_000);
        assert!(state.apply_replay_snapshot(&bar_tick, ticker, None, false));
        assert_eq!(liquidity_columns(&state), 0);
        let later = replay_tick(&mut bars, t0 + 150_000);
        assert!(state.apply_replay_snapshot(&later, ticker, None, false));
        assert_eq!(
            liquidity_columns(&state),
            0,
            "bars-only replay has no depth"
        );

        // Depth returns with a full-depth replay and is held again from its own ticks.
        let mut full = replay_player(ticker, data::replay::HistoryKind::FullDepthAndTrades);
        let a = replay_tick(&mut full, t0 + 2_000);
        assert!(state.apply_replay_snapshot(&a, ticker, None, false));
        let b = replay_tick(&mut full, t0 + 6_000);
        assert!(state.apply_replay_snapshot(&b, ticker, None, false));
        assert!(liquidity_columns(&state) >= 1);
    }
}
