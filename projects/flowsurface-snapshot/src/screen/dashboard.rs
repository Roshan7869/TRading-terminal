pub mod assistant;
mod bookmarks;
pub mod demo;
pub mod orders;
pub mod pane;
mod paper_desk;
pub mod preset;
mod recording;
pub mod replay;
pub mod research;
mod research_export;
mod strategy_link;
mod tape_links;
pub mod workspace_presets;

use data::replay::{ReplaySpeed, ReplayStepMode};

use demo::{DemoPipeline, FeedSource};

mod trade_snapshots;

use super::DashboardError;
use crate::layout::{ChartResourcesMessage, SharedChartResources};
use crate::{
    connector::{
        client::DataSources,
        fetcher::{self, FetchSpec, FetchedData},
        stream::ResolvedStream,
    },
    market_intel::{self, MarketIntel},
    screen::tickers_table::TickersTable,
    style,
    theme::ThemeState,
    widget::toast::Toast,
    window::{self, PixelRatio, Window},
};
use data::{
    UserTimezone,
    chart::kline::{ChartSettings, footprint::ClusterKind, indicators::manifest},
    layout::{WindowSpec, pane::ContentKind, presets},
    stream::PersistStreamKind,
};
use exchange::{
    Kline, PushFrequency, StreamPairKind, TickerInfo, Trade, UnixMs, UpdateMeta,
    adapter::{
        AdapterHandles, MAX_KLINE_STREAMS_PER_STREAM, MAX_TRADE_TICKERS_PER_STREAM, StreamConfig,
        StreamKind, StreamTicksize, UniqueStreams,
    },
    depth::Depth,
};

use iced::{
    Alignment, Element, Length, Subscription, Task, Vector,
    widget::{
        PaneGrid, button, center, column, container,
        pane_grid::{self, Configuration},
        row, text,
    },
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
    vec,
};

/// Source label that the built-in replay demo fixture is loaded with (see replay.rs).
const DEMO_FIXTURE_LABEL: &str = "Source: Demo fixture";

#[derive(Debug, Clone)]
pub enum Message {
    /// Answer to one candle repair, for every (pane, request) that asked.
    CandleRepair(
        Vec<(uuid::Uuid, uuid::Uuid)>,
        StreamKind,
        Result<Vec<Kline>, crate::connector::fetcher::RecoveryError>,
    ),
    Pane(window::Id, pane::Message),
    SavePopoutSpecs(HashMap<window::Id, WindowSpec>),
    ErrorOccurred(Option<uuid::Uuid>, DashboardError),
    Notification(Toast),
    DistributeFetchedData {
        pane_id: uuid::Uuid,
        stream: StreamKind,
        data: FetchedData,
    },
    ResolveStreams(uuid::Uuid, Vec<PersistStreamKind>),
    RequestPalette,
    FitFootprint,
    SetFootprintCluster(ClusterKind),
    ApplyTemplate(pane::ChartTemplate),
    OpenDemo,
    ToggleDrawer(DrawerKind),
    ReplayPlay,
    ReplayPause,
    ReplayStep,
    ReplaySetSpeed(ReplaySpeed),
    ReplaySetStepMode(ReplayStepMode),
    ReplaySeek(UnixMs),
    ReplaySeekInputChanged(String),
    ReplaySeekSubmit,
    ReplayTick(u64),
    ReplayLoadDemoFixture,
    ReplayImportPathChanged(String),
    ReplayImportSubmit,
    ReplayImportCompleted {
        request_id: u64,
        result: Result<replay::ReplayImportBundle, String>,
    },
    ReplayExit,
    ReplayBookmarkLabelChanged(String),
    ReplayBookmarkAdd,
    ReplayBookmarkDelete(usize),
    ReplayBookmarkGoTo(usize),
    /// Outcome of each save batch; a finished batch may start the next one.
    ReplayBookmarksSaved(Vec<bookmarks::SaveOutcome>),
    /// Cancel any outstanding bounded-worker replay scan without blocking
    /// the UI thread (generation bump; stale results are discarded on pump).
    ReplayCancelScan,
    /// Start the deterministic synthetic fixture research run from the
    /// Research drawer.
    ResearchStartFixture,
    /// Cancel the in-flight bounded research run without blocking the UI
    /// thread (cooperative cancel flag; stale results are discarded).
    ResearchCancel,
    /// Messages of the Research drawer's candle-file lab.
    Research(research::Message),
    /// Messages of the Assistant drawer.
    Assistant(assistant::Message),
    /// Start the simulated paper session (ledger-only; no broker).
    PaperStartSession,
    PaperQtyChanged(String),
    PaperPriceChanged(String),
    PaperSideChanged(data::paper::PaperOrderSide),
    PaperKindChanged(orders::TicketOrderKind),
    /// Submit, with the symbol the ticket row displayed (`None` when none).
    PaperSubmitTicket(Option<exchange::InstrumentId>),
    /// Pin the ticket to its shown symbol, or unpin it back to the focused chart.
    PaperToggleTicketPin,
    PaperCancelOrder(u64),
    /// A journal fill was clicked in the paper drawer: highlight its
    /// originating scanner zone and replay position on the linked chart.
    PaperJournalFillSelected(orders::FillSelection),
    /// Generate the CSV journal/positions export from the paper ledger.
    PaperExportJournal,
    /// Recording controls in the Replay drawer; handled by the app.
    Recording(crate::recording::Message),
    /// Import a recording from the list into the replay import path.
    RecordingLoad(Vec<PathBuf>),
    /// Input from a market intelligence drawer, handled by the app.
    Intel(market_intel::Message),
    /// Published funding for a paper position, asked for at the given time.
    PaperFunding(
        exchange::InstrumentId,
        UnixMs,
        Result<Vec<exchange::funding::FundingSettlement>, String>,
    ),
    /// Paper risk desk, bracket/size inputs and trade journal actions.
    PaperDesk(paper_desk::Message),
    StrategyLink(strategy_link::Message),
}

/// Bottom-drawer surfaces of the workspace. Each entry is wired to the
/// drawer toggle and states its availability honestly: the Replay surface
/// drives a loaded [`data::replay::ReplayPlayer`] when a recording is
/// loaded (and reports unavailable until one is), the Research surface
/// drives the bounded [`ResearchSession`] offline fixture runner, and
/// unwired surfaces report themselves unavailable instead of pretending to work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerKind {
    Alerts,
    MarketScan,
    Options,
    Replay,
    PaperOrders,
    Positions,
    Journal,
    Research,
    Assistant,
}

impl DrawerKind {
    pub const ALL: [Self; 9] = [
        Self::Alerts,
        Self::MarketScan,
        Self::Options,
        Self::Replay,
        Self::PaperOrders,
        Self::Positions,
        Self::Journal,
        Self::Research,
        Self::Assistant,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawerSurface {
    pub kind: DrawerKind,
    pub title: &'static str,
    pub availability: &'static str,
    pub detail: &'static str,
}

/// Maximum observed event lag (ms) allowed on a scanner watchlist before
/// adding new watchlist subscriptions.
pub const MAX_WATCHLIST_LAG_MS: u64 = 5_000;

/// Failure returned when validating lag and capacity bounds on a scanner's
/// bounded watchlist prior to adding subscriptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchlistLagError {
    NotScannerPane,
    MissingLag,
    InvertedLag {
        exchange_time: UnixMs,
        arrival_time: UnixMs,
    },
    ExcessiveLag {
        lag_ms: u64,
        max_lag_ms: u64,
    },
    WatchlistFull {
        len: usize,
        max: usize,
    },
    WatchlistOverBound {
        len: usize,
        max: usize,
    },
}

/// Bounded-worker research session: runs the data-layer research search on
/// a single persistent background worker thread (`sync_channel(1)`
/// single-flight) with generation stamping checked between bars/trials
/// (`run_research_interruptible`). Cancellation or starting a superseding run
/// only bumps the generation and clears/overwrites in-flight/pending state —
/// it never joins or waits on the worker, so chart navigation stays
/// responsive; late results from superseded runs are discarded as stale on pump.
pub struct ResearchSession {
    generation: u64,
    active_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    in_flight_generation: Option<u64>,
    pending_job: Option<ResearchWorkerJob>,
    cancelled_jobs_count: u64,
    stale_results_discarded_count: u64,
    report: Option<data::research::ResearchReport>,
    ledger: Option<data::research::ResearchLedger>,
    last_error: Option<String>,
    hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    job_tx: Option<SyncSender<ResearchWorkerJob>>,
    result_rx: Option<Receiver<ResearchWorkerResult>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Default for ResearchSession {
    fn default() -> Self {
        Self {
            generation: 0,
            active_generation: Arc::new(AtomicU64::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
            in_flight_generation: None,
            pending_job: None,
            cancelled_jobs_count: 0,
            stale_results_discarded_count: 0,
            report: None,
            ledger: None,
            last_error: None,
            hook: None,
            job_tx: None,
            result_rx: None,
            worker: None,
        }
    }
}

struct ResearchWorkerJob {
    generation: u64,
    dataset: data::research::ResearchDataset,
    config: data::research::ResearchRunConfig,
    hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

struct ResearchWorkerResult {
    generation: u64,
    cancelled: bool,
    output: Result<data::research::ResearchRunOutput, data::research::ResearchError>,
}

type ResearchWorkerHandles = (
    SyncSender<ResearchWorkerJob>,
    Receiver<ResearchWorkerResult>,
    std::thread::JoinHandle<()>,
);

fn spawn_research_worker(
    active_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
) -> Result<ResearchWorkerHandles, String> {
    let (job_tx, job_rx) = sync_channel::<ResearchWorkerJob>(1);
    let (result_tx, result_rx) = sync_channel::<ResearchWorkerResult>(1);
    let handle = std::thread::Builder::new()
        .name("research-worker".to_string())
        .spawn(move || {
            while let Ok(job) = job_rx.recv() {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Some(hook) = &job.hook {
                    hook(job.generation);
                }
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let output =
                    data::research::run_research_interruptible(&job.dataset, &job.config, || {
                        shutdown.load(Ordering::Acquire)
                            || active_generation.load(Ordering::Acquire) != job.generation
                    });
                let cancelled = shutdown.load(Ordering::Acquire)
                    || active_generation.load(Ordering::Acquire) != job.generation
                    || matches!(output, Err(data::research::ResearchError::Cancelled));
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if result_tx
                    .send(ResearchWorkerResult {
                        generation: job.generation,
                        cancelled,
                        output,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .map_err(|err| format!("failed to spawn research worker: {err}"))?;
    Ok((job_tx, result_rx, handle))
}

impl Drop for ResearchSession {
    fn drop(&mut self) {
        // Never block drop (or the UI) on the worker: signal shutdown,
        // invalidate the generation, close both channels so recv/send unblock,
        // join only if already finished, and otherwise detach.
        self.shutdown.store(true, Ordering::Release);
        self.active_generation.store(u64::MAX, Ordering::Release);
        self.pending_job = None;
        drop(self.job_tx.take());
        drop(self.result_rx.take());
        if let Some(handle) = self.worker.take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }
    }
}

impl ResearchSession {
    fn active_run_generation(&self) -> Option<u64> {
        if let Some(pending) = &self.pending_job {
            Some(pending.generation)
        } else if self.in_flight_generation == Some(self.generation) && self.generation != 0 {
            Some(self.generation)
        } else {
            None
        }
    }

    pub fn is_running(&self) -> bool {
        self.active_run_generation().is_some()
    }

    pub fn in_flight_generation(&self) -> Option<u64> {
        self.active_run_generation()
    }

    pub fn worker_count(&self) -> usize {
        usize::from(self.worker.is_some())
    }

    pub fn cancelled_jobs_count(&self) -> u64 {
        self.cancelled_jobs_count
    }

    pub fn stale_results_discarded_count(&self) -> u64 {
        self.stale_results_discarded_count
    }

    pub fn report(&self) -> Option<&data::research::ResearchReport> {
        self.report.as_ref()
    }

    pub fn ledger(&self) -> Option<&data::research::ResearchLedger> {
        self.ledger.as_ref()
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Cancel the in-flight run immediately without blocking on the worker.
    pub fn cancel(&mut self) -> bool {
        if self.active_run_generation().is_none() {
            return false;
        }
        let next_gen = self.generation.wrapping_add(1);
        self.generation = if next_gen == 0 { 1 } else { next_gen };
        self.active_generation
            .store(self.generation, Ordering::Release);
        self.pending_job = None;
        self.cancelled_jobs_count = self.cancelled_jobs_count.saturating_add(1);
        self.drain_results();
        true
    }

    fn worker_busy(&self) -> bool {
        self.pending_job.is_some() || self.in_flight_generation.is_some()
    }

    fn ensure_worker(&mut self) -> Result<(), String> {
        if self.worker.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
            self.job_tx = None;
            self.result_rx = None;
            self.in_flight_generation = None;
        }
        if self.worker.is_none() || self.job_tx.is_none() || self.result_rx.is_none() {
            self.shutdown.store(false, Ordering::Release);
            let (job_tx, result_rx, worker) = spawn_research_worker(
                Arc::clone(&self.active_generation),
                Arc::clone(&self.shutdown),
            )?;
            self.job_tx = Some(job_tx);
            self.result_rx = Some(result_rx);
            self.worker = Some(worker);
        }
        Ok(())
    }

    fn drain_results(&mut self) {
        let mut results = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.result_rx {
            loop {
                match rx.try_recv() {
                    Ok(result) => results.push(result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.in_flight_generation = None;
        }
        for result in results {
            if self.in_flight_generation == Some(result.generation) {
                self.in_flight_generation = None;
            }
            let live = result.generation == self.generation && !result.cancelled;
            if live {
                match result.output {
                    Ok(output) => {
                        self.report = Some(output.report);
                        self.ledger = Some(output.ledger);
                        self.last_error = None;
                    }
                    Err(err) => {
                        self.report = None;
                        self.ledger = None;
                        self.last_error = Some(err.to_string());
                    }
                }
            } else {
                self.stale_results_discarded_count =
                    self.stale_results_discarded_count.saturating_add(1);
            }
        }
    }

    /// Drain finished results without blocking, discard and count any stale
    /// results, and dispatch at most one pending superseding job if the
    /// persistent worker is now idle.
    pub fn pump_once(&mut self) {
        self.drain_results();

        if self.worker.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
            self.job_tx = None;
            self.result_rx = None;
            self.in_flight_generation = None;
        }

        if self.in_flight_generation.is_none()
            && let Some(job) = self.pending_job.take()
        {
            if self.ensure_worker().is_ok()
                && let Some(tx) = &self.job_tx
            {
                let job_gen = job.generation;
                match tx.try_send(job) {
                    Ok(()) => {
                        self.in_flight_generation = Some(job_gen);
                    }
                    Err(TrySendError::Full(job)) => {
                        self.pending_job = Some(job);
                    }
                    Err(TrySendError::Disconnected(job)) => {
                        self.job_tx = None;
                        self.result_rx = None;
                        if let Some(handle) = self.worker.take()
                            && handle.is_finished()
                        {
                            let _ = handle.join();
                        }
                        self.pending_job = Some(job);
                    }
                }
            } else {
                self.pending_job = Some(job);
            }
        }
    }

    /// Bounded pump until no worker is busy (at most 2000 x 1ms of polling,
    /// mirroring `ReplayPlayer::pump_until_idle`). Test/drain helper only —
    /// the cancel path never calls this.
    pub fn pump_until_idle(&mut self) {
        for _ in 0..2000 {
            self.pump_once();
            if !self.worker_busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.pump_once();
    }

    fn start(
        &mut self,
        dataset: data::research::ResearchDataset,
        config: data::research::ResearchRunConfig,
    ) -> Result<u64, String> {
        self.ensure_worker()?;
        if self.active_run_generation().is_some() {
            self.cancelled_jobs_count = self.cancelled_jobs_count.saturating_add(1);
        }

        let next_gen = self.generation.wrapping_add(1);
        let generation = if next_gen == 0 { 1 } else { next_gen };
        self.generation = generation;
        self.active_generation.store(generation, Ordering::Release);
        self.report = None;
        self.ledger = None;
        self.last_error = None;

        // Drain any already-finished result (now stale against `generation`).
        self.drain_results();

        let job = ResearchWorkerJob {
            generation,
            dataset,
            config,
            hook: self.hook.clone(),
        };
        if self.in_flight_generation.is_none()
            && let Some(tx) = &self.job_tx
        {
            match tx.try_send(job) {
                Ok(()) => {
                    self.in_flight_generation = Some(generation);
                    self.pending_job = None;
                }
                Err(TrySendError::Full(job)) => {
                    self.pending_job = Some(job);
                }
                Err(TrySendError::Disconnected(job)) => {
                    self.job_tx = None;
                    self.result_rx = None;
                    self.pending_job = Some(job);
                    self.pump_once();
                }
            }
        } else {
            // Supersede the active job without spawning a second thread or
            // blocking the UI; `pump_once` dispatches this latest job once the
            // persistent worker finishes aborting the superseded run.
            self.pending_job = Some(job);
        }
        Ok(generation)
    }
}

/// A chunk keeps its identity only while it remains continuously subscribed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MarketSession {
    pub generation: u64,
    id: uuid::Uuid,
}

#[derive(Default)]
pub struct MarketSessions {
    layout: Option<uuid::Uuid>,
    active: HashMap<Vec<StreamKind>, MarketSession>,
}

impl MarketSessions {
    fn session(
        &self,
        layout: Option<uuid::Uuid>,
        streams: &[StreamKind],
        generation: u64,
    ) -> MarketSession {
        if self.layout == layout
            && let Some(old) = self.active.get(streams)
            && old.generation == generation
        {
            return *old;
        }
        MarketSession {
            generation,
            id: uuid::Uuid::new_v4(),
        }
    }

    pub fn accepts(&self, layout: Option<uuid::Uuid>, session: MarketSession) -> bool {
        layout.is_some() && self.layout == layout && self.active.values().any(|s| *s == session)
    }
}

#[test]
fn retired_market_session_does_not_revive_after_aba() {
    let layout = Some(uuid::Uuid::new_v4());
    let mut sessions = MarketSessions {
        layout,
        ..Default::default()
    };
    let first = sessions.session(layout, &[], 5);
    sessions.active.insert(vec![], first);
    assert!(sessions.accepts(layout, first));
    assert_eq!(sessions.session(layout, &[], 5), first);
    assert!(!sessions.accepts(Some(uuid::Uuid::new_v4()), first));
    let next = sessions.session(layout, &[], 6);
    sessions.active.insert(vec![], next);
    assert!(!sessions.accepts(layout, first));
    sessions.active.clear();
    let current = sessions.session(layout, &[], 5);
    sessions.active.insert(vec![], current);
    assert!(!sessions.accepts(layout, first));
    assert!(!sessions.accepts(layout, next));
    assert!(sessions.accepts(layout, current));
}

pub struct Dashboard {
    pub panes: pane_grid::State<pane::State>,
    pub focus: Option<(window::Id, pane_grid::Pane)>,
    pub popout: HashMap<window::Id, (pane_grid::State<pane::State>, WindowSpec)>,
    pub streams: UniqueStreams,
    pub chart_settings: ChartSettings,
    /// Monotonic generation allocator. A single-pane selection allocates a
    /// fresh generation, and one link-group switch allocates ONE fresh
    /// generation shared by every pane in the group; panes reject live
    /// updates older than their own stamp. The counter is only an
    /// allocator/fallback: it is never used as a validation floor for panes
    /// that did not switch, so switching one pane/group cannot reject
    /// updates on unrelated panes.
    pub subscription_generation: u64,
    pub demo: DemoPipeline,
    active_dispatch_source: Option<FeedSource>,
    drawer_open: Option<DrawerKind>,
    replay: replay::ReplaySession,
    research: ResearchSession,
    research_lab: research::ResearchLab,
    assistant: assistant::AssistantPanel,
    paper: orders::PaperSession,
    paper_accounts: orders::PaperAccounts,
    /// Live trade and depth streams that are broken now. Their instrument gets
    /// no paper fills until the stream sends data again.
    paper_feed_down: rustc_hash::FxHashSet<StreamKind>,
    /// Last focused pane that had a ticker; its symbol is looked up when needed,
    /// so a chart that changed symbol after losing focus is still right.
    last_focused_chart: Option<(window::Id, pane_grid::Pane)>,
    /// Main window id, learned in `refresh_streams`. Lets a closed popout's
    /// id resolve to no pane instead of a main-window pane with the same id.
    main_window: Option<window::Id>,
}

impl Default for Dashboard {
    /// Retained Blank preset (rollback target). First boot uses
    /// [`Dashboard::first_boot`] instead; restored layouts never use this.
    fn default() -> Self {
        Self::blank()
    }
}

impl Dashboard {
    pub fn blank() -> Self {
        Self::from_config(
            preset::WorkspacePreset::Blank.configuration(),
            Vec::new(),
            ChartSettings::default(),
        )
    }

    pub fn orderflow() -> Self {
        Self::from_config(
            preset::WorkspacePreset::Orderflow.configuration(),
            Vec::new(),
            ChartSettings::default(),
        )
    }

    /// Offline deterministic DEMO workspace with populated footprint, ladder,
    /// and tape panes, clearly labelled DEMO and never opening live streams.
    pub fn demo() -> Self {
        let mut dash = Self::demo_with_anchor(UnixMs::now().as_u64());
        dash.step_demo(window::Id::unique(), Instant::now());
        dash
    }

    pub fn demo_with_anchor(anchor_ms: u64) -> Self {
        let mut dash = Self::from_config_raw(
            preset::WorkspacePreset::Demo.configuration(),
            Vec::new(),
            ChartSettings::default(),
        );
        dash.demo = DemoPipeline::new_with_anchor(anchor_ms);
        let generation = dash.next_subscription_generation(0);
        let ticker = demo::demo_ticker();
        for (_, state) in dash.panes.iter_mut() {
            let kind = state.content.kind();
            state.set_content_and_streams_for_source(
                vec![ticker],
                kind,
                generation,
                FeedSource::Demo,
            );
        }
        dash
    }

    /// Dashboard for a brand-new installation: the Orderflow preset while
    /// it is enabled, otherwise Blank.
    pub fn first_boot() -> Self {
        preset::WorkspacePreset::first_boot().dashboard()
    }

    pub fn is_orderflow_preset(&self) -> bool {
        if !self.popout.is_empty() || self.panes.len() != 3 {
            return false;
        }
        let mut has_footprint = false;
        let mut has_ladder = false;
        let mut has_tape = false;
        let mut has_demo = false;
        for (_, state) in self.panes.iter() {
            match state.content.kind() {
                ContentKind::CandlestickChart => {
                    has_footprint = has_footprint || state.is_orderflow_footprint();
                }
                ContentKind::Ladder => has_ladder = true,
                ContentKind::TimeAndSales => has_tape = true,
                _ => {}
            }
            has_demo |= state.feed_source().is_demo();
        }
        has_footprint && has_ladder && has_tape && !has_demo
    }

    /// The bottom-drawer surfaces and what each one honestly reports in
    /// this build. Replay reports available only while a recording is
    /// loaded; the unwired surfaces report unavailable rather than dead
    /// placeholders that pretend to work.
    pub fn drawer_surfaces(&self) -> Vec<DrawerSurface> {
        DrawerKind::ALL
            .into_iter()
            .map(|kind| match kind {
                DrawerKind::Alerts => DrawerSurface {
                    kind,
                    title: "Alerts",
                    availability: "Status is shown in the drawer",
                    detail: "Metric alert rules and their history.",
                },
                DrawerKind::MarketScan => DrawerSurface {
                    kind,
                    title: "Market scan",
                    availability: "Status is shown in the drawer",
                    detail: "Perpetual contracts ranked across venues.",
                },
                DrawerKind::Options => DrawerSurface {
                    kind,
                    title: "Options gamma",
                    availability: "Status is shown in the drawer",
                    detail: "BTC and ETH options exposure from Deribit.",
                },
                DrawerKind::Replay if self.replay_is_active() => DrawerSurface {
                    kind,
                    title: "Replay",
                    availability: "Available — replay transport loaded",
                    detail: "Transport drives the linked chart, ladder and tape from \
                             one simulation clock; see the drawer controls below.",
                },
                DrawerKind::Replay => DrawerSurface {
                    kind,
                    title: "Replay",
                    availability: "Unavailable — no replay loaded; record live data or load a recording below",
                    detail: "Record live market data, or import a recorded JSONL file, \
                             to enable the replay transport.",
                },
                DrawerKind::PaperOrders if self.paper.is_initialized() => DrawerSurface {
                    kind,
                    title: "Paper orders",
                    availability: "Available — PAPER simulated orders (no broker)",
                    detail: "Ticket and working orders below are derived from the \
                             simulated paper ledger; nothing is sent to a broker.",
                },
                DrawerKind::PaperOrders => DrawerSurface {
                    kind,
                    title: "Paper orders",
                    availability: "Unavailable — no paper session started in this build",
                    detail: "Start a simulated paper session to enter paper orders; \
                             nothing is sent to a broker.",
                },
                DrawerKind::Positions if self.paper.is_initialized() => DrawerSurface {
                    kind,
                    title: "Positions",
                    availability: "Available — PAPER positions from the simulated ledger",
                    detail: "Positions below are folded from the paper ledger fills.",
                },
                DrawerKind::Positions => DrawerSurface {
                    kind,
                    title: "Positions",
                    availability: "Unavailable — no paper session started in this build",
                    detail: "There are no positions to show; no account is connected.",
                },
                DrawerKind::Journal if self.paper.is_initialized() => DrawerSurface {
                    kind,
                    title: "Journal",
                    availability: "Available — PAPER journal with ledger-linked fills",
                    detail: "Click a fill to highlight its scanner zone and replay \
                             position on the linked chart; export carries the same \
                             ledger identifiers.",
                },
                DrawerKind::Journal => DrawerSurface {
                    kind,
                    title: "Journal",
                    availability: "Unavailable — no paper session started in this build",
                    detail: "Nothing is being recorded to a journal here.",
                },
                DrawerKind::Research if self.research.is_running() => DrawerSurface {
                    kind,
                    title: "Research",
                    availability: "Available — demo run active",
                    detail: "A demo run on generated data is in progress; use Cancel demo \
                             run below to stop it without blocking charts.",
                },
                DrawerKind::Research if self.research.ledger().is_some() => DrawerSurface {
                    kind,
                    title: "Research",
                    availability: "Available — demo run finished",
                    detail: "The demo run on generated data finished. Results on your own \
                             candle files are shown above.",
                },
                DrawerKind::Research => DrawerSurface {
                    kind,
                    title: "Research",
                    availability: "Available — choose a folder of candle files; \
                                   live/broker feeds unavailable",
                    detail: "Find your candle files, then run research on them. No live \
                             data or broker connection is wired.",
                },
                DrawerKind::Assistant => DrawerSurface {
                    kind,
                    title: "Assistant",
                    availability: "Available — searches your reports, journal and chart; \
                                   Claude answers only after a second press",
                    detail: "Find sources works offline. Ask Claude sends the question and \
                             the listed sources to Anthropic. The assistant cannot place orders.",
                },
            })
            .collect()
    }

    pub fn drawer_open_kind(&self) -> Option<DrawerKind> {
        self.drawer_open
    }

    pub fn toggle_drawer(&mut self, kind: DrawerKind) {
        let next = if self.drawer_open == Some(kind) {
            None
        } else {
            Some(kind)
        };
        // Closing the Replay drawer exits the replay session, restoring the
        // linked panes' pre-replay sources. Switching to another drawer keeps
        // it, so practice orders and the journal can be used during a replay.
        if self.drawer_open == Some(DrawerKind::Replay) && next.is_none() {
            self.exit_replay_session();
        }
        if self.drawer_open == Some(DrawerKind::Research) && next != Some(DrawerKind::Research) {
            self.research_lab.stop_export();
        }
        if next == Some(DrawerKind::Research) {
            self.research_lab.restore_folders();
        }
        self.drawer_open = next;
    }

    pub fn research_session(&self) -> &ResearchSession {
        &self.research
    }

    /// Start a bounded research run on the background worker and return its
    /// generation. Any still-running previous run is cancelled (non-blocking)
    /// and its late result will be discarded as stale.
    pub fn start_research_run(
        &mut self,
        dataset: data::research::ResearchDataset,
        config: data::research::ResearchRunConfig,
    ) -> Result<u64, String> {
        self.research.start(dataset, config)
    }

    pub fn start_fixture_research_run(&mut self) -> Result<u64, String> {
        let (dataset, config) = build_demo_research_fixture()?;
        self.start_research_run(dataset, config)
    }

    /// Bounded drain of the research worker (see
    /// [`ResearchSession::pump_until_idle`]). Not used on the cancel path.
    pub fn pump_research_until_idle(&mut self) {
        self.research.pump_until_idle();
    }

    pub fn set_research_worker_hook(&mut self, hook: Option<Arc<dyn Fn(u64) + Send + Sync>>) {
        self.research.hook = hook;
    }

    /// Install (or clear) the replay bounded-worker's job hook.
    pub fn set_replay_worker_hook(&mut self, hook: Option<data::replay::ReplayWorkerHook>) {
        if let Some(player) = self.replay.player_mut() {
            player.set_worker_hook(hook);
        }
    }

    /// Cancel any outstanding bounded replay scan immediately: generation
    /// bump only, no join/recv wait on the UI thread (mirrors
    /// `ReplayPlayer::cancel_pending_scan`, the M4.2 seek-cancellation path).
    pub fn replay_cancel_scan(&mut self) -> bool {
        let cancelled = match self.replay.player_mut() {
            Some(player) => player.cancel_pending_scan(),
            None => false,
        };
        self.clear_replay_worker_scan();
        cancelled
    }

    /// Bounded drain of the replay worker: try-recv polling with a bounded
    /// iteration/time budget (`ReplayPlayer::pump_until_idle`, at most
    /// 2000 x 1ms), discarding stale generations. Not used on cancel.
    pub fn pump_replay_worker_until_idle(&mut self) {
        if let Some(player) = self.replay.player_mut() {
            player.pump_until_idle();
        }
    }

    fn target_pane_mut(&mut self, main_window: window::Id) -> Option<&mut pane::State> {
        let pane = self.target_pane_id(main_window)?;
        self.panes.get_mut(pane)
    }

    /// The pane that footprint and template actions act on: the focused pane,
    /// or the first pane.
    fn target_pane_id(&self, main_window: window::Id) -> Option<pane_grid::Pane> {
        let focused_pane = self
            .focus
            .filter(|(window, _)| *window == main_window)
            .map(|(_, pane)| pane);
        if let Some(pane) = focused_pane
            && self.panes.get(pane).is_some()
        {
            return Some(pane);
        }
        self.panes.iter().next().map(|(pane, _)| *pane)
    }
}

pub struct WorkspaceSummary {
    pub venue_instrument: String,
    pub interval: String,
    pub tick_grouping: String,
    pub cluster_kind: Option<ClusterKind>,
    pub can_edit_footprint: bool,
    pub session: String,
    pub source: String,
    pub feed_source: FeedSource,
    pub age: String,
}

fn format_age_since(last_tick: Option<Instant>) -> String {
    let Some(last_tick) = last_tick else {
        return "—".to_string();
    };
    let age = Instant::now().saturating_duration_since(last_tick);
    if age.as_millis() < 1_000 {
        format!("{}ms", age.as_millis())
    } else if age.as_secs() < 60 {
        format!("{:.1}s", age.as_secs_f64())
    } else {
        format!("{}m", age.as_secs() / 60)
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    OpenUrlRequested(String),
    OpenNetworkSettings,
    Notification(Toast),
    ResolveStreams {
        pane_id: uuid::Uuid,
        streams: Vec<PersistStreamKind>,
    },
    RequestPalette,
    PresetCommand {
        window: window::Id,
        pane: pane_grid::Pane,
        command: presets::Command,
    },
    IndicatorCatalog(manifest::Message),
    OpenDemoWorkspace,
    Recording(crate::recording::Message),
    Intel(market_intel::Message),
}

impl Dashboard {
    fn from_config_raw(
        panes: Configuration<pane::State>,
        popout_windows: Vec<(Configuration<pane::State>, WindowSpec)>,
        chart_settings: ChartSettings,
    ) -> Self {
        let panes = pane_grid::State::with_configuration(panes);

        let mut popout = HashMap::new();

        if window::MULTI_WINDOW_SUPPORTED {
            for (pane, specs) in popout_windows {
                popout.insert(
                    window::Id::unique(),
                    (pane_grid::State::with_configuration(pane), specs),
                );
            }
        }

        Self {
            panes,
            focus: None,
            streams: UniqueStreams::default(),
            popout,
            chart_settings,
            subscription_generation: 1,
            demo: DemoPipeline::new(),
            active_dispatch_source: None,
            drawer_open: None,
            replay: replay::ReplaySession::default(),
            research: ResearchSession::default(),
            research_lab: research::ResearchLab::default(),
            assistant: assistant::AssistantPanel::default(),
            paper: orders::PaperSession::default(),
            paper_accounts: orders::PaperAccounts::default(),
            paper_feed_down: rustc_hash::FxHashSet::default(),
            last_focused_chart: None,
            main_window: None,
        }
    }

    pub fn from_config(
        panes: Configuration<pane::State>,
        popout_windows: Vec<(Configuration<pane::State>, WindowSpec)>,
        chart_settings: ChartSettings,
    ) -> Self {
        let mut dash = Self::from_config_raw(panes, popout_windows, chart_settings);
        dash.rehydrate_demo_panes();
        dash
    }

    fn resolve_offline_demo_ticker(ticker: &exchange::Ticker) -> Option<TickerInfo> {
        let demo = demo::demo_ticker();
        if demo.ticker == *ticker {
            return Some(demo);
        }
        exchange::supported_public_instruments()
            .into_iter()
            .find(|info| info.ticker == *ticker)
    }

    fn resolve_demo_tickers_for_pane(
        state: &pane::State,
    ) -> (Vec<TickerInfo>, Option<exchange::Timeframe>) {
        let mut tickers = Vec::new();
        let mut kline_timeframe = None;
        if let Some(waiting) = state.streams.waiting_streams() {
            for persist in waiting {
                let ticker = match persist {
                    PersistStreamKind::Kline { ticker, timeframe } => {
                        if kline_timeframe.is_none() {
                            kline_timeframe = Some(*timeframe);
                        }
                        ticker
                    }
                    PersistStreamKind::Trades { ticker } => ticker,
                    PersistStreamKind::Depth(d) | PersistStreamKind::DepthAndTrades(d) => &d.ticker,
                };
                if let Some(info) = Self::resolve_offline_demo_ticker(ticker)
                    && !tickers.contains(&info)
                {
                    tickers.push(info);
                }
            }
        }
        if let Some(ready) = state.streams.ready_iter() {
            for stream in ready {
                let info = stream.ticker_info();
                if !tickers.contains(&info) {
                    tickers.push(info);
                }
            }
        }
        if tickers.is_empty() {
            tickers.push(demo::demo_ticker());
        }
        (tickers, kline_timeframe)
    }

    fn rehydrate_demo_panes(&mut self) {
        if !self.is_demo_active() {
            return;
        }
        let anchor_ms = UnixMs::now().as_u64();
        self.demo = DemoPipeline::new_with_anchor(anchor_ms);
        let generation = self.next_subscription_generation(0);
        let main_window = window::Id::unique();

        for (_, _, state) in self.iter_all_panes_mut(main_window) {
            if !state.feed_source().is_demo() {
                continue;
            }
            let kind = state.content.kind();
            if kind == ContentKind::Starter {
                state.set_feed_source(FeedSource::None, generation);
                continue;
            }
            let (tickers, kline_timeframe) = Self::resolve_demo_tickers_for_pane(state);
            if state.settings.selected_basis.is_none()
                && kind == ContentKind::CandlestickChart
                && let Some(tf) = kline_timeframe
            {
                state.settings.selected_basis = Some(data::chart::Basis::Time(tf));
            }
            state.set_content_and_streams_for_source(tickers, kind, generation, FeedSource::Demo);
        }

        self.step_demo(main_window, Instant::now());
        let _ = self.refresh_streams(main_window);
    }

    /// Advance the dashboard subscription generation past the current
    /// counter, `at_least` (a pane's existing generation), and every pane's
    /// generation, returning the new generation to tag the next instrument
    /// selection with. Scanning the panes means a pane-local bump (e.g.
    /// `State::set_content_and_streams` called without the dashboard) can
    /// never be handed back out by the allocator afterwards.
    fn next_subscription_generation(&mut self, at_least: u64) -> u64 {
        self.subscription_generation = self
            .subscription_generation
            .max(at_least)
            .max(self.max_pane_generation())
            .saturating_add(1);
        self.subscription_generation
    }

    fn max_pane_generation(&self) -> u64 {
        self.iter_all_pane_states()
            .map(|state| state.subscription_generation)
            .max()
            .unwrap_or(0)
    }

    /// Supported public instruments that can be selected for a pane or
    /// link group, with canonical venue/market-kind/contract identity.
    pub fn supported_public_instruments() -> Vec<TickerInfo> {
        exchange::supported_public_instruments()
    }

    pub fn load_layout(&mut self, main_window: window::Id) -> Task<Message> {
        debug_assert!(window::MULTI_WINDOW_SUPPORTED || self.popout.is_empty());

        let mut open_popouts_tasks: Vec<Task<Message>> = vec![];
        let mut new_popout = Vec::new();
        let mut keys_to_remove = Vec::new();

        for (old_window_id, (_, specs)) in &self.popout {
            keys_to_remove.push((*old_window_id, *specs));
        }

        // remove keys and open new windows
        for (old_window_id, window_spec) in keys_to_remove {
            let (window, task) = window::open(window::Settings {
                position: window::Position::Specific(window_spec.position()),
                size: window_spec.size(),
                exit_on_close_request: false,
                ..window::settings()
            });

            open_popouts_tasks.push(task.then(|_| Task::none()));

            if let Some((removed_pane, specs)) = self.popout.remove(&old_window_id) {
                new_popout.push((window, (removed_pane, specs)));
            }
        }

        // assign new windows to old panes
        for (window, (pane, specs)) in new_popout {
            self.popout.insert(window, (pane, specs));
        }

        Task::batch(open_popouts_tasks).chain(self.refresh_streams(main_window))
    }

    pub fn update(
        &mut self,
        message: Message,
        main_window: &Window,
        data_sources: &DataSources,
        chart_resources: &SharedChartResources,
    ) -> (Task<Message>, Option<Event>) {
        let result = self.apply_update(message, main_window, data_sources, chart_resources);
        self.sync_research_trade_marks();
        result
    }

    fn apply_update(
        &mut self,
        message: Message,
        main_window: &Window,
        data_sources: &DataSources,
        chart_resources: &SharedChartResources,
    ) -> (Task<Message>, Option<Event>) {
        match message {
            Message::CandleRepair(waiting, stream, result) => {
                for (pane, request) in waiting {
                    if let Some(state) = self.get_mut_pane_state_by_uuid(main_window.id, pane) {
                        state.finish_candle_repair(stream, request, result.clone());
                    }
                }
                return (Task::none(), None);
            }
            Message::SavePopoutSpecs(specs) => {
                for (window_id, new_spec) in specs {
                    if let Some((_, spec)) = self.popout.get_mut(&window_id) {
                        *spec = new_spec;
                    }
                }
            }
            Message::ErrorOccurred(pane_id, err) => match pane_id {
                Some(id) => {
                    if let Some(state) = self.get_mut_pane_state_by_uuid(main_window.id, id) {
                        if let DashboardError::Fetch(msg, Some(req_id)) = &err {
                            if !state.apply_fetch_failure(*req_id) {
                                return (Task::none(), None);
                            }
                            log::error!("Fetch error: {msg}");
                        }
                        state.notifications.push(Toast::error(err.to_string()));
                    }
                }
                _ => {
                    return (
                        Task::none(),
                        Some(Event::Notification(Toast::error(err.to_string()))),
                    );
                }
            },
            Message::Pane(window, message) => match message {
                pane::Message::PaneClicked(pane) => {
                    self.set_focus(window, pane);
                }
                pane::Message::PaneResized(pane_grid::ResizeEvent { split, ratio }) => {
                    self.panes.resize(split, ratio);
                }
                pane::Message::PaneDragged(event) => {
                    if let pane_grid::DragEvent::Dropped { pane, target } = event {
                        self.panes.drop(pane, target);
                    }
                }
                pane::Message::SplitPane(axis, pane) => {
                    let focus_pane = if let Some((new_pane, _)) =
                        self.panes.split(axis, pane, pane::State::new())
                    {
                        Some(new_pane)
                    } else {
                        None
                    };

                    if let Some(focus_pane) = focus_pane {
                        self.set_focus(window, focus_pane);
                    }
                }
                pane::Message::ClosePane(pane) => {
                    // Capture the removed pane's link group before
                    // closing: a removed scanner must not orphan its
                    // highlight on linked charts (the sync only
                    // republishes live scanners).
                    let removed_scanner_group = self.panes.get(pane).and_then(|state| {
                        matches!(state.content, pane::Content::Scanner(Some(_)))
                            .then_some(state.link_group)
                            .flatten()
                    });
                    if let Some((_, sibling)) = self.panes.close(pane) {
                        self.set_focus(window, sibling);
                    }
                    if let Some(group) = removed_scanner_group {
                        self.clear_scanner_highlights_on_unlink(
                            main_window.id,
                            window,
                            pane,
                            Some(group),
                            true,
                        );
                    }
                }
                pane::Message::MaximizePane(pane) => {
                    self.panes.maximize(pane);
                }
                pane::Message::Restore => {
                    self.panes.restore();
                }
                pane::Message::ReplacePane(pane) => {
                    // Capture before reset: replacing a scanner pane
                    // orphans its linked charts' highlights unless
                    // they are cleared here.
                    let replaced_scanner_group = self.panes.get(pane).and_then(|state| {
                        matches!(state.content, pane::Content::Scanner(Some(_)))
                            .then_some(state.link_group)
                            .flatten()
                    });
                    if let Some(state) = self.panes.get_mut(pane) {
                        // Resetting the pane's content must not silently
                        // unlink it: the fresh Starter pane rejoins its
                        // previous link group on the next selection.
                        let link_group = state.link_group;
                        *state = pane::State::new();
                        state.link_group = link_group;
                        state.refresh_ui_snapshot();
                    }
                    if let Some(group) = replaced_scanner_group {
                        self.clear_scanner_highlights_on_unlink(
                            main_window.id,
                            window,
                            pane,
                            Some(group),
                            true,
                        );
                    }

                    return (self.refresh_streams(main_window.id), None);
                }
                pane::Message::VisualConfigChanged(pane, cfg, to_sync) => {
                    if to_sync {
                        let snapshot =
                            self.get_pane(main_window.id, window, pane)
                                .and_then(|state| {
                                    state.settings_snapshot(data::PaneSettingsTransfer::Visual(
                                        Some(cfg.clone()),
                                    ))
                                });
                        if let Some(snapshot) = snapshot {
                            self.iter_all_panes_mut(main_window.id)
                                .for_each(|(_, _, state)| {
                                    let _ = state.apply_settings_snapshot(&snapshot);
                                    if let pane::Content::Ladder(Some(panel)) = &mut state.content {
                                        panel.set_config(panel.config);
                                        state.settings.visual_config = Some(
                                            data::layout::pane::VisualConfig::Ladder(panel.config),
                                        );
                                        state.refresh_ui_snapshot();
                                    }
                                });
                        }
                    } else if let Some(state) = self.get_mut_pane(main_window.id, window, pane) {
                        state.settings.visual_config = Some(cfg.clone());
                        state.content.change_visual_config(cfg);
                        if let pane::Content::Ladder(Some(panel)) = &mut state.content {
                            panel.set_config(panel.config);
                            state.settings.visual_config =
                                Some(data::layout::pane::VisualConfig::Ladder(panel.config));
                            state.refresh_ui_snapshot();
                        }
                    }
                }
                pane::Message::SwitchLinkGroup(pane, group) => {
                    let old_group = self
                        .get_pane(main_window.id, window, pane)
                        .and_then(|state| state.link_group);
                    let pane_is_scanner = matches!(
                        self.get_pane(main_window.id, window, pane)
                            .map(|state| &state.content),
                        Some(pane::Content::Scanner(_))
                    );
                    if group.is_none() {
                        // Unlinking must not leave a stale scanner
                        // highlight behind: a scanner pane takes its
                        // previously linked charts' highlights with
                        // it, a chart pane drops only its own.
                        self.clear_scanner_highlights_on_unlink(
                            main_window.id,
                            window,
                            pane,
                            old_group,
                            pane_is_scanner,
                        );
                        if let Some(state) = self.get_mut_pane(main_window.id, window, pane) {
                            state.link_group = None;
                        }
                        return (Task::none(), None);
                    }

                    if old_group.is_some() && old_group != group {
                        self.clear_scanner_highlights_on_unlink(
                            main_window.id,
                            window,
                            pane,
                            old_group,
                            pane_is_scanner,
                        );
                    }

                    let maybe_ticker_info = self
                        .iter_all_panes(main_window.id)
                        .filter(|(w, p, _)| !(*w == window && *p == pane))
                        .find_map(|(_, _, other_state)| {
                            if other_state.link_group == group {
                                other_state.stream_pair()
                            } else {
                                None
                            }
                        });

                    let linked_content =
                        self.get_mut_pane(main_window.id, window, pane)
                            .and_then(|state| {
                                state.link_group = group;
                                state.modal = None;

                                if let Some(ticker_info) = maybe_ticker_info
                                    && state.stream_pair() != Some(ticker_info)
                                {
                                    Some((ticker_info, state.content.kind()))
                                } else {
                                    None
                                }
                            });

                    if let Some((ticker_info, content_kind)) = linked_content {
                        let task = self.init_pane(
                            data_sources,
                            main_window.id,
                            window,
                            pane,
                            ticker_info,
                            content_kind,
                        );
                        return (task, None);
                    }
                }
                pane::Message::Popout => {
                    return (self.popout_pane(main_window), None);
                }
                pane::Message::Merge => {
                    return (self.merge_pane(main_window), None);
                }
                pane::Message::ToggleInspector(pane, page) => {
                    self.set_focus(window, pane);
                    let task = self
                        .get_mut_pane(main_window.id, window, pane)
                        .and_then(|state| state.toggle_inspector(page))
                        .map(iced::widget::operation::focus)
                        .unwrap_or_else(Task::none);
                    return (task, None);
                }
                pane::Message::SyncKlineSettings(pane) => {
                    return (
                        self.sync_kline_settings(main_window.id, window, pane, data_sources),
                        None,
                    );
                }
                pane::Message::PaneEvent(pane, event) => {
                    let before_watchlist =
                        self.get_pane(main_window.id, window, pane)
                            .and_then(|state| match &state.content {
                                pane::Content::Scanner(Some(panel)) => {
                                    Some(panel.watchlist().to_vec())
                                }
                                _ => None,
                            });
                    let mut chart_settings = self.chart_settings;
                    let effect = self
                        .get_mut_pane(main_window.id, window, pane)
                        .map(|state| state.update(event, &mut chart_settings, chart_resources));
                    self.chart_settings = chart_settings;
                    if let Some(before) = before_watchlist
                        && let Some(state) = self.get_pane(main_window.id, window, pane)
                        && let pane::Content::Scanner(Some(panel)) = &state.content
                        && panel.watchlist().len() > before.len()
                        && let Err(err) = self.validate_scanner_watchlist_lag(state, true)
                    {
                        let added_tickers: Vec<TickerInfo> = panel
                            .watchlist()
                            .iter()
                            .filter(|t| !before.contains(t))
                            .copied()
                            .collect();
                        if let Some(state) = self.get_mut_pane(main_window.id, window, pane) {
                            for added in added_tickers {
                                let _ = state.change_scanner_ticker(
                                    crate::modal::pane::mini_tickers_list::RowSelection::Remove(
                                        added,
                                    ),
                                );
                            }
                            state.notifications.push(Toast::warn(format!(
                                "Watchlist lag validation failed before adding subscriptions: {err:?}"
                            )));
                        }
                        return (Task::none(), None);
                    }
                    return self.dispatch_pane_effect(
                        effect.flatten(),
                        main_window.id,
                        window,
                        pane,
                        data_sources,
                    );
                }
            },
            Message::FitFootprint => {
                if let Some(state) = self.target_pane_mut(main_window.id) {
                    state.fit_footprint();
                }
            }
            Message::SetFootprintCluster(kind) => {
                if let Some(state) = self.target_pane_mut(main_window.id) {
                    state.set_footprint_cluster(kind);
                }
            }
            Message::ApplyTemplate(template) => {
                let Some(pane) = self.target_pane_id(main_window.id) else {
                    return (Task::none(), None);
                };
                let effect = self
                    .panes
                    .get_mut(pane)
                    .and_then(|state| state.apply_template(template));
                return self.dispatch_pane_effect(
                    effect,
                    main_window.id,
                    main_window.id,
                    pane,
                    data_sources,
                );
            }
            Message::OpenDemo => {
                return (Task::none(), Some(Event::OpenDemoWorkspace));
            }
            Message::Intel(message) => {
                if matches!(message, market_intel::Message::AlertFromRow(_))
                    && self.drawer_open != Some(DrawerKind::Alerts)
                {
                    self.toggle_drawer(DrawerKind::Alerts);
                }
                return (Task::none(), Some(Event::Intel(message)));
            }
            Message::ToggleDrawer(kind) => {
                self.toggle_drawer(kind);
                if kind == DrawerKind::Replay {
                    let _ = self.refresh_streams(main_window.id);
                    if self.drawer_open_kind() == Some(DrawerKind::Replay) {
                        return (
                            Task::none(),
                            Some(Event::Recording(crate::recording::Message::Refresh)),
                        );
                    }
                }
                if kind == DrawerKind::Assistant && self.drawer_open == Some(DrawerKind::Assistant)
                {
                    return (self.assistant.open().map(Message::Assistant), None);
                }
            }
            Message::Recording(message) => {
                return (Task::none(), Some(Event::Recording(message)));
            }
            Message::RecordingLoad(paths) => {
                return (self.start_recording_import(paths), None);
            }
            Message::ReplayPlay => {
                self.replay_play();
            }
            Message::ReplayPause => {
                self.replay_pause();
            }
            Message::ReplayStep => {
                self.replay_step();
            }
            Message::ReplaySetSpeed(speed) => {
                self.replay_set_speed(speed);
            }
            Message::ReplaySetStepMode(mode) => {
                self.replay_set_step_mode(mode);
            }
            Message::ReplaySeek(target) => {
                self.replay_seek(target);
            }
            Message::ReplaySeekInputChanged(input) => {
                self.replay.seek_input = input;
            }
            Message::ReplaySeekSubmit => {
                self.replay_seek_submit();
            }
            Message::ReplayTick(wall_ms) => {
                self.replay_tick_wall(wall_ms);
            }
            Message::ReplayLoadDemoFixture => {
                if let Err(error) = self.load_demo_replay_fixture(main_window.id) {
                    self.replay.error = Some(error);
                }
            }
            Message::ReplayImportPathChanged(input) => {
                self.replay.import_path_input = input;
            }
            Message::ReplayImportSubmit => {
                return (self.start_replay_jsonl_import(), None);
            }
            Message::ReplayImportCompleted { request_id, result } => {
                self.complete_replay_jsonl_import(main_window.id, request_id, result);
            }
            Message::ReplayExit => {
                self.exit_replay_session();
                let _ = self.refresh_streams(main_window.id);
            }
            Message::ReplayBookmarkLabelChanged(label) => {
                self.replay.bookmarks.label_input = label;
            }
            Message::ReplayBookmarkAdd => {
                let job = self.replay_bookmark_add();
                return (bookmarks::write_task(job), None);
            }
            Message::ReplayBookmarkDelete(index) => {
                let job = self.replay.bookmarks.delete_bookmark(index);
                return (bookmarks::write_task(job), None);
            }
            Message::ReplayBookmarkGoTo(index) => {
                self.replay_bookmark_go_to(index);
            }
            Message::ReplayBookmarksSaved(outcomes) => {
                let job = self.replay.bookmarks.finish_save(outcomes);
                return (bookmarks::write_task(job), None);
            }
            Message::ReplayCancelScan => {
                // Non-blocking by construction: flag/generation only.
                self.replay_cancel_scan();
            }
            Message::ResearchStartFixture => {
                if let Err(err) = self.start_fixture_research_run() {
                    self.research.last_error = Some(err);
                }
            }
            Message::ResearchCancel => {
                // Non-blocking by construction: flag/generation only.
                self.research.cancel();
            }
            Message::Research(research::Message::ManualPicked(choice)) => {
                let trades = self.manual_trades();
                self.research_lab.compare_manual(choice, trades);
            }
            Message::Research(message) => {
                return (
                    self.research_lab.update(message).map(Message::Research),
                    None,
                );
            }
            Message::Assistant(message) => {
                let live = if message.needs_context() {
                    self.assistant_context(main_window.id)
                } else {
                    assistant::Live::default()
                };
                return (
                    self.assistant.update(message, live).map(Message::Assistant),
                    None,
                );
            }
            Message::PaperStartSession => {
                if let Err(err) = self.start_paper_session() {
                    self.paper.set_error(err);
                }
            }
            Message::PaperQtyChanged(value) => {
                self.sync_ticket_symbol();
                self.paper.set_qty_input(value);
            }
            Message::PaperPriceChanged(value) => {
                self.sync_ticket_symbol();
                self.paper.set_price_input(value);
            }
            Message::PaperSideChanged(side) => {
                self.sync_ticket_symbol();
                self.paper.set_side(side);
            }
            Message::PaperKindChanged(kind) => {
                self.sync_ticket_symbol();
                self.paper.set_kind(kind);
            }
            Message::PaperSubmitTicket(shown) => {
                if let Err(err) = self.submit_paper_ticket_shown(shown) {
                    self.paper.set_error(err);
                }
            }
            Message::PaperToggleTicketPin => {
                self.toggle_ticket_pin();
            }
            Message::PaperCancelOrder(order_id) => {
                if let Err(err) = self.cancel_paper_order(order_id) {
                    self.paper.set_error(err);
                }
            }
            Message::PaperJournalFillSelected(selection) => {
                if let Err(err) = self.select_paper_journal_fill(main_window.id, selection) {
                    self.paper.set_error(err);
                }
            }
            Message::PaperExportJournal => {
                if let Err(err) = self.export_paper_journal() {
                    self.paper.set_error(err);
                }
            }
            Message::PaperFunding(instrument, asked_at, result) => {
                self.on_paper_funding(instrument, asked_at, result);
            }
            Message::PaperDesk(message) => {
                if matches!(
                    message,
                    paper_desk::Message::StopChanged(_) | paper_desk::Message::TargetChanged(_)
                ) {
                    self.sync_ticket_symbol();
                }
                self.paper_desk_update(message);
            }
            Message::StrategyLink(message) => {
                self.strategy_link_update(message);
            }
            Message::RequestPalette => {
                return (Task::none(), Some(Event::RequestPalette));
            }
            Message::DistributeFetchedData {
                pane_id,
                data,
                stream,
            } => {
                return (
                    self.distribute_fetched_data(main_window.id, pane_id, data, stream),
                    None,
                );
            }
            Message::ResolveStreams(pane_id, streams) => {
                return (
                    Task::none(),
                    Some(Event::ResolveStreams { pane_id, streams }),
                );
            }
            Message::Notification(toast) => {
                return (Task::none(), Some(Event::Notification(toast)));
            }
        }

        (Task::none(), None)
    }

    fn new_pane(
        &mut self,
        axis: pane_grid::Axis,
        main_window: &Window,
        pane_state: Option<pane::State>,
    ) -> Task<Message> {
        if self
            .focus
            .filter(|(window, _)| *window == main_window.id)
            .is_some()
        {
            // If there is any focused pane on main window, split it
            return self.split_pane(axis, main_window);
        } else {
            // If there is no focused pane, split the last pane or create a new empty grid
            let pane = self.panes.iter().last().map(|(pane, _)| pane).copied();

            if let Some(pane) = pane {
                let result = self.panes.split(axis, pane, pane_state.unwrap_or_default());

                if let Some((pane, _)) = result {
                    return self.focus_pane(main_window.id, pane);
                }
            } else {
                let (state, pane) = pane_grid::State::new(pane_state.unwrap_or_default());
                self.panes = state;

                return self.focus_pane(main_window.id, pane);
            }
        }

        Task::none()
    }

    pub fn focused_pane(&self, main_window: window::Id) -> Option<&pane::State> {
        let (window, pane) = self.focus?;
        self.get_pane(main_window, window, pane)
    }

    fn set_focus(&mut self, window: window::Id, pane: pane_grid::Pane) {
        self.focus = Some((window, pane));
        let has_ticker = self
            .pane_state_at(window, pane)
            .is_some_and(|state| state.stream_pair().is_some());
        if has_ticker {
            self.last_focused_chart = Some((window, pane));
        }
        self.sync_ticket_symbol();
    }

    /// Pane at `window`/`pane`. A popout id that is no longer open finds nothing.
    fn pane_state_at(&self, window: window::Id, pane: pane_grid::Pane) -> Option<&pane::State> {
        match self.popout.get(&window) {
            Some((panes, _)) => panes.get(pane),
            None if self.main_window.is_none_or(|main| main == window) => self.panes.get(pane),
            None => None,
        }
    }

    /// Ticker of the focused pane, when it has one.
    fn focused_ticker(&self) -> Option<TickerInfo> {
        let (window, pane) = self.focus?;
        self.pane_state_at(window, pane)?.stream_pair()
    }

    /// Ticker of the last focused pane that had one, while that pane is open.
    fn last_focused_ticker(&self) -> Option<TickerInfo> {
        let (window, pane) = self.last_focused_chart?;
        self.pane_state_at(window, pane)?.stream_pair()
    }

    pub fn clear_focus(&mut self) {
        self.focus = None;
    }

    fn focus_pane(&mut self, window: window::Id, pane: pane_grid::Pane) -> Task<Message> {
        if self.focus != Some((window, pane)) {
            self.set_focus(window, pane);
        }

        Task::none()
    }

    fn split_pane(&mut self, axis: pane_grid::Axis, main_window: &Window) -> Task<Message> {
        if let Some((window, pane)) = self.focus
            && window == main_window.id
        {
            let result = self.panes.split(axis, pane, pane::State::new());

            if let Some((pane, _)) = result {
                return self.focus_pane(main_window.id, pane);
            }
        }

        Task::none()
    }

    fn popout_pane(&mut self, main_window: &Window) -> Task<Message> {
        if window::MULTI_WINDOW_SUPPORTED
            && let Some((_, id)) = self.focus.take()
            && let Some((pane, _)) = self.panes.close(id)
        {
            let (window, task) = window::open(window::Settings {
                position: main_window
                    .position
                    .map(|point| window::Position::Specific(point + Vector::new(20.0, 20.0)))
                    .unwrap_or_default(),
                exit_on_close_request: false,
                min_size: Some(iced::Size::new(400.0, 300.0)),
                ..window::settings()
            });

            let (state, id) = pane_grid::State::new(pane);
            self.popout.insert(window, (state, WindowSpec::default()));

            return task.then(move |window| {
                Task::done(Message::Pane(window, pane::Message::PaneClicked(id)))
            });
        }

        Task::none()
    }

    fn merge_pane(&mut self, main_window: &Window) -> Task<Message> {
        if let Some((window, pane)) = self.focus.take()
            && let Some(pane_state) = self
                .popout
                .remove(&window)
                .and_then(|(mut panes, _)| panes.panes.remove(&pane))
        {
            let task = self.new_pane(pane_grid::Axis::Horizontal, main_window, Some(pane_state));

            return Task::batch(vec![window::close(window), task]);
        }

        Task::none()
    }

    pub fn get_pane(
        &self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
    ) -> Option<&pane::State> {
        if main_window == window {
            self.panes.get(pane)
        } else {
            self.popout
                .get(&window)
                .and_then(|(panes, _)| panes.get(pane))
        }
    }

    fn get_mut_pane(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
    ) -> Option<&mut pane::State> {
        if main_window == window {
            self.panes.get_mut(pane)
        } else {
            self.popout
                .get_mut(&window)
                .and_then(|(panes, _)| panes.get_mut(pane))
        }
    }

    fn get_mut_pane_state_by_uuid(
        &mut self,
        main_window: window::Id,
        uuid: uuid::Uuid,
    ) -> Option<&mut pane::State> {
        self.iter_all_panes_mut(main_window)
            .find(|(_, _, state)| state.unique_id() == uuid)
            .map(|(_, _, state)| state)
    }

    fn iter_all_panes(
        &self,
        main_window: window::Id,
    ) -> impl Iterator<Item = (window::Id, pane_grid::Pane, &pane::State)> {
        self.panes
            .iter()
            .map(move |(pane, state)| (main_window, *pane, state))
            .chain(self.popout.iter().flat_map(|(window_id, (panes, _))| {
                panes.iter().map(|(pane, state)| (*window_id, *pane, state))
            }))
    }

    fn iter_all_pane_states(&self) -> impl Iterator<Item = &pane::State> {
        self.panes.iter().map(|(_, state)| state).chain(
            self.popout
                .values()
                .flat_map(|(panes, _)| panes.iter().map(|(_, state)| state)),
        )
    }

    fn iter_all_panes_mut(
        &mut self,
        main_window: window::Id,
    ) -> impl Iterator<Item = (window::Id, pane_grid::Pane, &mut pane::State)> {
        self.panes
            .iter_mut()
            .map(move |(pane, state)| (main_window, *pane, state))
            .chain(self.popout.iter_mut().flat_map(|(window_id, (panes, _))| {
                panes
                    .iter_mut()
                    .map(|(pane, state)| (*window_id, *pane, state))
            }))
    }

    /// Real values for the workspace top row, taken from the focused pane
    /// (or the first pane). Nothing is fabricated: a pane without a ticker
    /// or live chart reports "No ticker selected" / "No stream" / "—".
    /// Outside replay the session stays "—" (no pane/session anchor is
    /// exposed, and the market type must never be mislabeled as a session).
    /// While replay drives the focused pane, the source is REPLAY, the
    /// session is the sim event's UTC session anchor, and the age is the
    /// sim-clock distance behind the stream end — never wall-clock live age.
    fn workspace_summary(&self, main_window: window::Id) -> WorkspaceSummary {
        let focused = self
            .focus
            .filter(|(window, _)| *window == main_window)
            .and_then(|(_, pane)| self.panes.get(pane));
        let state = focused.or_else(|| self.panes.iter().next().map(|(_, state)| state));

        let Some(state) = state else {
            return WorkspaceSummary {
                venue_instrument: "No ticker selected".to_string(),
                interval: "—".to_string(),
                tick_grouping: "—".to_string(),
                cluster_kind: None,
                can_edit_footprint: false,
                session: "—".to_string(),
                source: FeedSource::None.status_label().to_string(),
                feed_source: FeedSource::None,
                age: "—".to_string(),
            };
        };

        let ticker = state.stream_pair();
        let feed_source = state.feed_source();
        let source = match feed_source {
            FeedSource::None => FeedSource::None.status_label().to_string(),
            FeedSource::Demo => FeedSource::Demo.status_label().to_string(),
            FeedSource::Replay => FeedSource::Replay.status_label().to_string(),
            FeedSource::Paper => FeedSource::Paper.status_label().to_string(),
            FeedSource::Live { connected: true } => ticker.map_or_else(
                || {
                    FeedSource::Live { connected: true }
                        .status_label()
                        .to_string()
                },
                |info| format!("LIVE · {}", info.ticker.exchange.venue()),
            ),
            FeedSource::Live { connected: false } => ticker.map_or_else(
                || {
                    FeedSource::Live { connected: false }
                        .status_label()
                        .to_string()
                },
                |info| format!("LIVE (DISCONNECTED) · {}", info.ticker.exchange.venue()),
            ),
        };
        WorkspaceSummary {
            venue_instrument: ticker.map_or_else(
                || "No ticker selected".to_string(),
                |info| {
                    let (sym, kind) = info.ticker.display_symbol_and_type();
                    if feed_source.is_demo() {
                        format!("DEMO / {sym} {kind}")
                    } else {
                        format!("{} / {sym} {kind}", info.ticker.exchange.venue())
                    }
                },
            ),
            interval: state
                .basis()
                .map_or_else(|| "—".to_string(), |b| b.to_string()),
            tick_grouping: state
                .tick_grouping_label()
                .unwrap_or_else(|| "—".to_string()),
            cluster_kind: state.footprint_cluster_kind(),
            can_edit_footprint: state.has_active_kline_chart(),
            session: if self.replay_is_active_for_pane(state) {
                state
                    .session
                    .map(|session| session.to_string())
                    .unwrap_or_else(|| "—".to_string())
            } else {
                // Not the market type: no session anchor is exposed by a pane.
                "—".to_string()
            },
            source,
            feed_source,
            age: if self.replay_is_active_for_pane(state) {
                replay::format_sim_age_ms(self.replay.sim_age_ms())
            } else {
                format_age_since(state.last_tick_instant())
            },
        }
    }

    pub fn status_row_summary(&self, main_window: window::Id) -> WorkspaceSummary {
        self.workspace_summary(main_window)
    }

    fn workspace_top_row<'a>(
        &'a self,
        main_window: &'a Window,
        workspace: &'a str,
    ) -> Element<'a, Message> {
        let summary = self.workspace_summary(main_window.id);
        let can_edit = summary.can_edit_footprint;
        let cluster_button = |kind: ClusterKind, label: &'static str| {
            let is_selected = summary.cluster_kind == Some(kind);
            button(text(label).size(crate::style::text_size::SMALL))
                .style(move |theme, status| style::button::menu_body(theme, status, is_selected))
                .on_press_maybe(can_edit.then_some(Message::SetFootprintCluster(kind)))
        };

        // One line: what is on screen, then the footprint actions. It wraps on
        // a narrow window. Facts with nothing to say are left out.
        let mut details = row![text(summary.venue_instrument).size(crate::style::text_size::BODY)]
            .align_y(Alignment::Center)
            .spacing(12);
        for (label, value) in [
            ("", summary.interval),
            ("Row", summary.tick_grouping),
            ("Session", summary.session),
            ("", summary.source),
            ("Age", summary.age),
        ] {
            if value != "—" {
                details = details.push(
                    text(format!("{label} {value}").trim().to_string())
                        .size(crate::style::text_size::SMALL),
                );
            }
        }
        let details = details.push(
            text(workspace.to_string())
                .size(crate::style::text_size::SMALL)
                .style(|theme: &iced::Theme| iced::widget::text::Style {
                    color: Some(theme.extended_palette().secondary.strong.color),
                }),
        );

        let actions = row![
            cluster_button(ClusterKind::BidAsk, "Bid x Ask"),
            cluster_button(ClusterKind::DeltaProfile, "Delta"),
            cluster_button(ClusterKind::VolumeProfile, "Volume"),
            button(text("Fit footprint").size(crate::style::text_size::SMALL))
                .style(|theme, status| style::button::menu_body(theme, status, false))
                .on_press_maybe(can_edit.then_some(Message::FitFootprint)),
            button(text("Open DEMO").size(crate::style::text_size::SMALL))
                .style(move |theme, status| {
                    style::button::menu_body(theme, status, summary.feed_source.is_demo())
                })
                .on_press(Message::OpenDemo),
        ]
        .align_y(Alignment::Center)
        .spacing(6);

        let toolbar = row![details, actions]
            .align_y(Alignment::Center)
            .spacing(24)
            .padding(4)
            .wrap();

        container(toolbar).style(style::pane_title_bar).into()
    }

    pub fn view<'a>(
        &'a self,
        main_window: &'a Window,
        tickers_table: &'a TickersTable,
        timezone: UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        chart_resources: &'a SharedChartResources,
        workspace_name: &'a str,
        recording: &'a crate::recording::RecordingView,
        intel: &'a MarketIntel,
    ) -> Element<'a, Message> {
        let pane_grid: Element<_> = PaneGrid::new(&self.panes, |id, pane, maximized| {
            let is_focused = self.focus == Some((main_window.id, id));
            pane.view(
                id,
                self.panes.len(),
                is_focused,
                maximized,
                main_window.id,
                main_window,
                timezone,
                pixel_ratio,
                tickers_table,
                theme,
                chart_resources,
            )
        })
        .min_size(240)
        .on_click(pane::Message::PaneClicked)
        .on_drag(pane::Message::PaneDragged)
        .on_resize(8, pane::Message::PaneResized)
        .spacing(6)
        .style(style::pane_grid)
        .into();

        let pane_grid = pane_grid.map(move |message| Message::Pane(main_window.id, message));

        let mut stack = column![
            self.workspace_top_row(main_window, workspace_name),
            pane_grid
        ];
        if let Some(templates) = self.template_strip(main_window.id) {
            stack = stack.push(templates);
        }
        stack
            .push(self.workspace_drawer(main_window.id, intel, recording))
            .spacing(6)
            .into()
    }

    /// One row of chart templates for the target pane. `None` when that pane
    /// holds no kline chart.
    fn template_strip(&self, main_window: window::Id) -> Option<Element<'_, Message>> {
        let pane = self.target_pane_id(main_window)?;
        let status = self.panes.get(pane)?.template_status()?;
        let mut strip = row![text("Templates").size(crate::style::text_size::SMALL)]
            .spacing(12)
            .align_y(Alignment::Center);
        for template in pane::ChartTemplate::ALL {
            if status.is_available(template) {
                strip = strip.push(
                    iced::widget::radio(
                        template.label(),
                        template,
                        status.active,
                        Message::ApplyTemplate,
                    )
                    .size(12)
                    .text_size(crate::style::text_size::SMALL),
                );
            } else {
                strip = strip.push(
                    text(template.label())
                        .size(crate::style::text_size::SMALL)
                        .style(|theme: &iced::Theme| iced::widget::text::Style {
                            color: Some(theme.extended_palette().background.strong.text),
                        }),
                );
            }
        }
        Some(strip.wrap().into())
    }

    /// Series of an open live time chart of `ticker` on `timeframe`.
    pub fn live_kline_series(
        &self,
        ticker: exchange::Ticker,
        timeframe: exchange::Timeframe,
    ) -> Option<&data::chart::kline::series::KlineSeries> {
        self.iter_all_pane_states()
            .filter(|state| state.feed_source().is_live_mode())
            .find_map(|state| match &state.content {
                pane::Content::Kline {
                    chart: Some(chart), ..
                } if chart.base_ticker_info().ticker == ticker
                    && chart.basis() == data::chart::Basis::Time(timeframe) =>
                {
                    chart.series().first()
                }
                _ => None,
            })
    }

    fn workspace_drawer<'a>(
        &'a self,
        main_window: window::Id,
        intel: &'a MarketIntel,
        recording: &'a crate::recording::RecordingView,
    ) -> Element<'a, Message> {
        let open = self.drawer_open;
        let mut tabs = row![].align_y(Alignment::Center).spacing(6);
        for surface in self.drawer_surfaces() {
            let kind = surface.kind;
            let selected = open == Some(kind);
            tabs = tabs.push(
                button(text(surface.title).size(crate::style::text_size::SMALL))
                    .style(move |theme, status| style::button::menu_body(theme, status, selected))
                    .on_press(Message::ToggleDrawer(kind)),
            );
        }

        let mut drawer = column![tabs].spacing(4).padding(4);
        if let Some(kind) = open {
            if kind == DrawerKind::Replay {
                drawer = drawer.push(recording::recording_panel(
                    recording,
                    self.replay_is_active(),
                ));
                drawer = drawer.push(self.replay_drawer_content());
            } else if kind == DrawerKind::Research {
                drawer = drawer.push(self.research_drawer_content());
            } else if kind == DrawerKind::Assistant {
                drawer = drawer.push(self.assistant.view().map(Message::Assistant));
            } else if matches!(
                kind,
                DrawerKind::PaperOrders | DrawerKind::Positions | DrawerKind::Journal
            ) {
                drawer = drawer.push(self.orders_drawer_content(kind));
            } else {
                let focused = self
                    .focus
                    .and_then(|(window, pane)| self.get_pane(main_window, window, pane))
                    .and_then(pane::State::stream_pair)
                    .map(|info| info.ticker);
                drawer =
                    drawer.push(market_intel::drawer(intel, kind, focused).map(Message::Intel));
            }
        }

        container(drawer).style(style::pane_title_bar).into()
    }

    pub(super) fn research_drawer_content<'a>(&'a self) -> Element<'a, Message> {
        let running = self.research.is_running();
        let start_btn = button(
            text(if running {
                "Restart demo run"
            } else {
                "Demo run on generated data"
            })
            .size(style::text_size::SMALL),
        )
        .on_press(Message::ResearchStartFixture);

        let cancel_btn = button(text("Cancel demo run").size(style::text_size::SMALL))
            .on_press_maybe(running.then_some(Message::ResearchCancel));

        let mut demo = column![row![start_btn, cancel_btn].spacing(8)].spacing(4);
        if running && let Some(gen_id) = self.research.in_flight_generation() {
            demo =
                demo.push(text(format!("Demo run {gen_id} working")).size(style::text_size::SMALL));
        } else if let (Some(report), Some(ledger)) =
            (self.research.report(), self.research.ledger())
        {
            demo = demo.push(
                text(format!(
                    "Demo finished: {} candidates checked, {} trade records",
                    report.candidates.len(),
                    ledger.entries.len(),
                ))
                .size(style::text_size::SMALL),
            );
        }
        if self.research.cancelled_jobs_count() > 0 {
            demo = demo.push(
                text(format!(
                    "Cancelled demo runs: {}",
                    self.research.cancelled_jobs_count()
                ))
                .size(style::text_size::SMALL),
            );
        }
        if let Some(err) = self.research.last_error() {
            demo = demo.push(text(err).size(style::text_size::SMALL));
        }

        column![self.research_lab.view().map(Message::Research), demo]
            .spacing(8)
            .into()
    }

    /// What the assistant may read from the app: the focused chart (or the
    /// first chart), the paper journal and the latest research run. Only
    /// collected when the user searches or asks.
    fn assistant_context(&self, main_window: window::Id) -> assistant::Live {
        let mut live = assistant::Live {
            collected_at: Some(UnixMs::now()),
            ..Default::default()
        };

        let chart_pane = self
            .focused_pane(main_window)
            .filter(|state| is_kline_chart(state))
            .or_else(|| {
                self.panes
                    .iter()
                    .map(|(_, state)| state)
                    .find(|state| is_kline_chart(state))
            });
        if let Some(state) = chart_pane
            && let pane::Content::Kline {
                chart: Some(kline), ..
            } = &state.content
        {
            let source = match state.feed_source() {
                FeedSource::Demo => "DEMO data (generated, not real prices)",
                FeedSource::Replay if self.replay.source_label() == Some(DEMO_FIXTURE_LABEL) => {
                    "REPLAY data (built-in demo fixture, generated, not real prices)"
                }
                FeedSource::Replay => "REPLAY data",
                FeedSource::Paper => "PAPER data",
                FeedSource::Live { connected: true } => "live data",
                FeedSource::Live { connected: false } => "live data, feed disconnected",
                FeedSource::None => "data of unknown source",
            };
            let ticker = kline.base_ticker_info();
            let info = assistant::ChartInfo {
                ticker: ticker.ticker.to_string(),
                timeframe: kline.basis().to_string(),
                source,
            };
            let bars: Vec<assistant::ChartBar> = kline
                .series()
                .first()
                .map(|series| {
                    series
                        .committed_points()
                        .map(|point| assistant::ChartBar {
                            time: point.kline.time,
                            open: point.kline.open.to_f64(),
                            high: point.kline.high.to_f64(),
                            low: point.kline.low.to_f64(),
                            close: point.kline.close.to_f64(),
                            volume: point.kline.volume.total().to_f64(),
                            native: assistant::native_buy_sell(point.kline.volume),
                        })
                        .collect()
                })
                .unwrap_or_default();
            live.items.extend(assistant::chart_context(&info, &bars));
            if let data::chart::Basis::Time(timeframe) = kline.basis() {
                let label = format!("{} {timeframe}", info.ticker);
                match assistant::similar_input(
                    label,
                    info.source,
                    ticker.instrument_id(),
                    timeframe,
                    &bars,
                ) {
                    Ok(input) => live.similar = input,
                    Err(error) => live
                        .notes
                        .push(format!("Similar setups were not checked: {error}.")),
                }
            }
        }

        if let Some(engine) = self.paper.engine() {
            let ledger = engine.ledger();
            let episodes = data::live_signals::episodes_with_strategy(engine);
            let equity = data::journal::equity_curve(ledger, engine.config().initial_cash_cents);
            let drawdown = data::journal::max_drawdown_cents(&equity);
            let companion = engine.companion();
            live.items.extend(assistant::journal_context(
                episodes,
                &companion.annotations,
                &companion.excursions,
                drawdown,
            ));
        }

        // The run is turned into text on the search thread, not here.
        live.research = self.research_lab.latest_run();
        live
    }

    pub fn view_window<'a>(
        &'a self,
        window: window::Id,
        main_window: &'a Window,
        tickers_table: &'a TickersTable,
        timezone: UserTimezone,
        pixel_ratio: PixelRatio,
        theme: &'a ThemeState,
        chart_resources: &'a SharedChartResources,
    ) -> Element<'a, Message> {
        if let Some((state, _)) = self.popout.get(&window) {
            let content = container(
                PaneGrid::new(state, |id, pane, _maximized| {
                    let is_focused = self.focus == Some((window, id));
                    pane.view(
                        id,
                        state.len(),
                        is_focused,
                        false,
                        window,
                        main_window,
                        timezone,
                        pixel_ratio,
                        tickers_table,
                        theme,
                        chart_resources,
                    )
                })
                .on_click(pane::Message::PaneClicked),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(8);

            Element::new(content).map(move |message| Message::Pane(window, message))
        } else {
            Element::new(center("No pane found for window"))
                .map(move |message| Message::Pane(window, message))
        }
    }

    pub fn go_back(&mut self, main_window: window::Id) -> bool {
        let Some((window, pane)) = self.focus else {
            return false;
        };

        let Some(state) = self.get_mut_pane(main_window, window, pane) else {
            return false;
        };

        if state.modal.is_some() {
            state.modal = None;
            return true;
        }

        state.go_back()
    }

    fn handle_error(
        &mut self,
        pane_id: Option<uuid::Uuid>,
        err: &DashboardError,
        main_window: window::Id,
    ) -> Task<Message> {
        match pane_id {
            Some(id) => {
                if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, id) {
                    state.notifications.push(Toast::error(err.to_string()));
                }
                Task::none()
            }
            _ => Task::done(Message::Notification(Toast::error(err.to_string()))),
        }
    }

    /// Borrow visual settings from an existing pane of the same content kind.
    ///
    /// `exclude` is the pane that is being initialized, it is skipped so that
    /// a freshly-set placeholder (from `ContentSelected`) doesn't shadow an
    /// already-configured pane of the same kind.
    fn borrow_synced_settings(
        &self,
        main_window: window::Id,
        content_kind: ContentKind,
        exclude: Option<(window::Id, pane_grid::Pane)>,
    ) -> Option<data::PaneSettingsSnapshot> {
        self.iter_all_panes(main_window)
            .find_map(|(win, pane, state)| {
                if state.content.kind() == content_kind && (exclude != Some((win, pane))) {
                    state.settings_snapshot(data::PaneSettingsTransfer::Visual(
                        state.settings.visual_config.clone(),
                    ))
                } else {
                    None
                }
            })
    }

    fn init_pane(
        &mut self,
        data_sources: &DataSources,
        main_window: window::Id,
        window: window::Id,
        selected_pane: pane_grid::Pane,
        ticker_info: TickerInfo,
        content_kind: ContentKind,
    ) -> Task<Message> {
        let current_generation = self
            .get_pane(main_window, window, selected_pane)
            .map_or(0, |state| state.subscription_generation);
        let generation = self.next_subscription_generation(current_generation);
        self.init_pane_with_generation(
            data_sources,
            main_window,
            window,
            selected_pane,
            ticker_info,
            content_kind,
            generation,
        )
    }

    /// `init_pane` with a caller-allocated generation. A link-group switch
    /// allocates one generation for the whole switch and stamps it on every
    /// pane in the group, so the group's shared streams carry one logical
    /// switch generation instead of successive per-pane generations.
    #[allow(clippy::too_many_arguments)]
    fn init_pane_with_generation(
        &mut self,
        data_sources: &DataSources,
        main_window: window::Id,
        window: window::Id,
        selected_pane: pane_grid::Pane,
        ticker_info: TickerInfo,
        content_kind: ContentKind,
        generation: u64,
    ) -> Task<Message> {
        let synced =
            self.borrow_synced_settings(main_window, content_kind, Some((window, selected_pane)));

        if let Some(pane_uuid) = self
            .get_pane(main_window, window, selected_pane)
            .map(|state| state.unique_id())
        {
            self.demo.clear_pane(pane_uuid);
        }

        let (streams, task) = {
            let Some(state) = self.get_mut_pane(main_window, window, selected_pane) else {
                return Task::none();
            };

            if let Some(cfg) = synced
                .as_ref()
                .and_then(data::PaneSettingsSnapshot::visual_config)
                && (state.settings.visual_config.is_none() || state.content.kind() != content_kind)
            {
                state.settings.visual_config = Some(cfg);
            } else if state.content.kind() != content_kind {
                state.settings.visual_config = None;
            }

            let streams = state.set_content_and_streams_with_generation(
                vec![ticker_info],
                content_kind,
                generation,
            );

            if let Some(snapshot) = &synced {
                let _ = state.content.apply_settings_snapshot(snapshot);
            }

            let task = match state.invalidate(Instant::now()) {
                Some(pane::Action::Chart(pane::ChartAction::RequestFetch(requests))) => state
                    .request_fetch(data_sources, requests)
                    .map(Message::from),
                _ => Task::none(),
            };

            (streams, task)
        };

        // Rebuild (not extend) the dashboard stream set from all panes so
        // streams belonging only to the previous instrument are dropped
        // immediately instead of lingering until an unmatched event arrives.
        let _ = streams;
        let _ = self.refresh_streams(main_window);
        task
    }

    pub fn init_focused_pane(
        &mut self,
        data_sources: &DataSources,
        main_window: window::Id,
        ticker_info: TickerInfo,
        content_kind: ContentKind,
    ) -> Task<Message> {
        let initial_pane = if self.focus.is_none() && self.panes.len() == 1 {
            self.panes.iter().next().map(|(pane_id, _)| *pane_id)
        } else {
            None
        };
        if let Some(pane_id) = initial_pane {
            self.set_focus(main_window, pane_id);
        }

        let Some((window, selected_pane)) = self.focus else {
            return Task::done(Message::Notification(Toast::warn(
                "No focused pane found".to_string(),
            )));
        };

        if let Some(state) = self.get_mut_pane(main_window, window, selected_pane) {
            let previous_ticker = state.stream_pair();
            if previous_ticker.is_some() && previous_ticker != Some(ticker_info) {
                state.link_group = None;
            }
        } else {
            return Task::done(Message::Notification(Toast::warn(
                "No focused pane found".to_string(),
            )));
        }

        self.init_pane(
            data_sources,
            main_window,
            window,
            selected_pane,
            ticker_info,
            content_kind,
        )
    }

    pub fn switch_tickers_in_group(
        &mut self,
        data_sources: &DataSources,
        main_window: window::Id,
        ticker_info: TickerInfo,
    ) -> Task<Message> {
        let initial_pane = if self.focus.is_none() && self.panes.len() == 1 {
            self.panes.iter().next().map(|(pane_id, _)| *pane_id)
        } else {
            None
        };
        if let Some(pane_id) = initial_pane {
            self.set_focus(main_window, pane_id);
        }

        let link_group = self.focus.and_then(|(window, pane)| {
            self.get_pane(main_window, window, pane)
                .and_then(|state| state.link_group)
        });

        if let Some(group) = link_group {
            let pane_infos: Vec<(window::Id, pane_grid::Pane, ContentKind)> = self
                .iter_all_panes_mut(main_window)
                .filter_map(|(window, pane, state)| {
                    if state.link_group == Some(group) {
                        Some((window, pane, state.content.kind()))
                    } else {
                        None
                    }
                })
                .collect();

            // One logical switch, one generation: allocate a single
            // generation above every prior generation in the group and
            // stamp it on every pane in the group, instead of allocating a
            // fresh generation per pane init. Panes outside the group keep
            // their own generations, so independent valid delivery on a
            // stream shared with the group is preserved.
            let group_generation = pane_infos
                .iter()
                .map(|(window, pane, _)| {
                    self.get_pane(main_window, *window, *pane)
                        .map_or(0, |state| state.subscription_generation)
                })
                .max()
                .unwrap_or(0);
            let generation = self.next_subscription_generation(group_generation);

            let tasks: Vec<Task<Message>> = pane_infos
                .iter()
                .map(|(window, pane, content_kind)| {
                    self.init_pane_with_generation(
                        data_sources,
                        main_window,
                        *window,
                        *pane,
                        ticker_info,
                        *content_kind,
                        generation,
                    )
                })
                .collect();

            Task::batch(tasks)
        } else if let Some((window, pane)) = self.focus {
            if let Some(state) = self.get_mut_pane(main_window, window, pane) {
                let content_kind = state.content.kind();
                self.init_focused_pane(data_sources, main_window, ticker_info, content_kind)
            } else {
                Task::done(Message::Notification(Toast::warn(
                    "Couldn't get focused pane's content".to_string(),
                )))
            }
        } else {
            Task::done(Message::Notification(Toast::warn(
                "No link group or focused pane found".to_string(),
            )))
        }
    }

    pub fn distribute_fetched_data(
        &mut self,
        main_window: window::Id,
        pane_id: uuid::Uuid,
        data: FetchedData,
        stream_type: StreamKind,
    ) -> Task<Message> {
        match data {
            FetchedData::Trades {
                batch,
                req_id,
                until_time,
                is_batches_done,
                has_data,
            } => {
                if batch.is_empty() {
                    if is_batches_done && has_data {
                        if let Err(reason) = self.insert_fetched_trades(
                            main_window,
                            pane_id,
                            stream_type.ticker_info(),
                            &batch,
                            true,
                            req_id,
                        ) {
                            return self.handle_error(Some(pane_id), &reason, main_window);
                        }
                    } else if let Some(pane_state) =
                        self.get_mut_pane_state_by_uuid(main_window, pane_id)
                        && let Some(req_id) = req_id
                    {
                        pane_state.apply_trade_fetch_no_data(
                            stream_type.ticker_info(),
                            req_id,
                            is_batches_done,
                        );
                    }
                } else {
                    let filtered_batch = batch
                        .into_iter()
                        .filter(|trade| trade.time <= until_time)
                        .collect::<Vec<_>>();

                    if let Err(reason) = self.insert_fetched_trades(
                        main_window,
                        pane_id,
                        stream_type.ticker_info(),
                        &filtered_batch,
                        is_batches_done,
                        req_id,
                    ) {
                        return self.handle_error(Some(pane_id), &reason, main_window);
                    }
                }
            }
            FetchedData::Klines {
                data,
                req_id,
                is_batches_done,
                has_data,
            } => {
                if let Some(pane_state) = self.get_mut_pane_state_by_uuid(main_window, pane_id)
                    && let StreamKind::Kline {
                        timeframe,
                        ticker_info,
                    } = stream_type
                {
                    pane_state.insert_hist_klines(
                        req_id,
                        timeframe,
                        ticker_info,
                        &data,
                        is_batches_done,
                        has_data,
                    );
                }
            }
            FetchedData::OpenInterest { series, req_id } => {
                if let Some(pane_state) = self.get_mut_pane_state_by_uuid(main_window, pane_id)
                    && let StreamKind::Kline { ticker_info, .. } = stream_type
                {
                    pane_state.insert_hist_open_interest(req_id, ticker_info, &series);
                }
            }
        }

        Task::none()
    }

    fn insert_fetched_trades(
        &mut self,
        main_window: window::Id,
        pane_id: uuid::Uuid,
        ticker_info: TickerInfo,
        trades: &[Trade],
        is_batches_done: bool,
        req_id: Option<uuid::Uuid>,
    ) -> Result<(), DashboardError> {
        let Some(pane_state) = self.get_mut_pane_state_by_uuid(main_window, pane_id) else {
            return if req_id.is_some() {
                Ok(())
            } else {
                Err(DashboardError::Unknown(
                    "No matching pane state found for fetched trades".to_string(),
                ))
            };
        };

        if !pane_state.accepts_fetched_data(req_id, ticker_info, is_batches_done) {
            return Ok(());
        }

        pane_state
            .content
            .insert_historical_trades(ticker_info, trades, is_batches_done, req_id)
            .map_err(|reason| DashboardError::Unknown(reason.to_string()))
    }

    fn accepts_dispatch(state: &pane::State, dispatch_source: Option<FeedSource>) -> bool {
        match dispatch_source {
            Some(FeedSource::Demo) => state.feed_source().is_demo(),
            Some(FeedSource::Replay) => state.feed_source().is_replay(),
            Some(FeedSource::Paper) => state.feed_source().is_paper(),
            Some(FeedSource::Live { .. }) | None => state.feed_source().is_live_mode(),
            Some(FeedSource::None) => false,
        }
    }

    pub fn ingest_live_kline(
        &mut self,
        stream: &StreamKind,
        kline: &Kline,
        meta: UpdateMeta,
        main_window: window::Id,
    ) -> Task<Message> {
        self.ingest_live_kline_with_status(stream, kline, meta, main_window)
            .1
    }

    pub fn ingest_live_kline_with_status(
        &mut self,
        stream: &StreamKind,
        kline: &Kline,
        meta: UpdateMeta,
        main_window: window::Id,
    ) -> (bool, Task<Message>) {
        let mut found_match = false;
        let mut accepted = false;
        let dispatch_source = self.active_dispatch_source;
        let mut painted_demo_panes = Vec::new();

        // A zero floor: each pane validates against its own subscription
        // generation only. Using the dashboard allocator counter here would
        // reject updates on panes that never switched whenever any other
        // pane/group switches.
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, pane_state)| {
                if Self::accepts_dispatch(pane_state, dispatch_source)
                    && pane_state.matches_stream(stream)
                {
                    if pane_state.ingest_live_kline(stream, kline, meta, 0) {
                        accepted = true;
                        #[cfg(feature = "parity-capture")]
                        if let pane::Content::Kline {
                            chart: Some(chart), ..
                        } = &pane_state.content
                            && !matches!(
                                dispatch_source,
                                Some(FeedSource::Demo | FeedSource::Replay | FeedSource::Paper)
                            )
                        {
                            let captured_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis();
                            crate::parity_capture::offer_snapshot(
                                chart.series(),
                                chart.basis(),
                                captured_ms,
                            );
                        }
                        if dispatch_source == Some(FeedSource::Demo) {
                            painted_demo_panes.push(pane_state.unique_id());
                        }
                    }
                    found_match = true;
                }
            });

        for pane_uuid in painted_demo_panes {
            self.demo.request_paint(pane_uuid);
        }

        if accepted
            && dispatch_source != Some(FeedSource::Replay)
            && let StreamKind::Kline {
                ticker_info,
                timeframe,
            } = stream
        {
            self.on_paper_live_kline(*ticker_info, *timeframe, *kline, meta.arrival_time);
        }

        let task = if found_match || dispatch_source.is_some() {
            Task::none()
        } else {
            log::debug!("{stream:?} stream had no matching panes - dropping");
            self.refresh_streams(main_window)
        };
        (accepted, task)
    }

    pub fn ingest_live_depth(
        &mut self,
        stream: &StreamKind,
        update_t: UnixMs,
        depth: std::sync::Arc<Depth>,
        meta: UpdateMeta,
        main_window: window::Id,
    ) -> Task<Message> {
        let mut found_match = false;
        let mut accepted = false;
        let dispatch_source = self.active_dispatch_source;
        let mut painted_demo_panes = Vec::new();

        // Zero floor, as in `ingest_live_kline`: the pane's own generation
        // governs validation, regardless of other panes' selections.
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, pane_state)| {
                if Self::accepts_dispatch(pane_state, dispatch_source)
                    && pane_state.matches_stream(stream)
                {
                    if pane_state.ingest_live_depth(stream, update_t, &depth, meta, 0) {
                        accepted = true;
                        if dispatch_source == Some(FeedSource::Demo) {
                            painted_demo_panes.push(pane_state.unique_id());
                        }
                    }
                    found_match = true;
                }
            });

        let gates_paper = found_match
            && matches!(dispatch_source, None | Some(FeedSource::Live { .. }))
            && matches!(stream, StreamKind::Depth { .. });
        if gates_paper && meta.coverage == exchange::UpdateCoverage::Gapped {
            self.paper_feed_down.insert(*stream);
            self.sync_paper_feed();
        } else if gates_paper && accepted && meta.coverage == exchange::UpdateCoverage::Snapshot {
            self.paper_feed_down.remove(stream);
            self.sync_paper_feed();
        }

        // Only a book some pane accepted as in sync may price paper fills.
        if accepted
            && dispatch_source != Some(FeedSource::Replay)
            && let StreamKind::Depth {
                ticker_info,
                depth_aggr,
                ..
            } = stream
        {
            let grouped = matches!(depth_aggr, StreamTicksize::ServerSide(m) if m.0 > 1);
            self.on_paper_live_depth(*ticker_info, update_t, grouped, &depth, meta.arrival_time);
        }

        for pane_uuid in painted_demo_panes {
            self.demo.request_paint(pane_uuid);
        }

        if found_match || dispatch_source.is_some() {
            Task::none()
        } else {
            self.refresh_streams(main_window)
        }
    }

    pub fn ingest_live_trades(
        &mut self,
        stream: &StreamKind,
        buffer: &[Trade],
        update_t: UnixMs,
        meta: UpdateMeta,
        main_window: window::Id,
    ) -> Task<Message> {
        self.ingest_live_trades_with_status(stream, buffer, update_t, meta, main_window)
            .1
    }

    /// Also reports whether a pane accepted the batch, so the trade sound
    /// plays only for batches on screen.
    pub fn ingest_live_trades_with_status(
        &mut self,
        stream: &StreamKind,
        buffer: &[Trade],
        update_t: UnixMs,
        meta: UpdateMeta,
        main_window: window::Id,
    ) -> (bool, Task<Message>) {
        let mut found_match = false;
        let mut accepted = false;
        let dispatch_source = self.active_dispatch_source;
        let mut painted_demo_panes = Vec::new();

        // Zero floor, as in `ingest_live_kline`: the pane's own generation
        // governs validation, regardless of other panes' selections.
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, pane_state)| {
                if Self::accepts_dispatch(pane_state, dispatch_source)
                    && pane_state.matches_stream(stream)
                {
                    if pane_state.ingest_live_trades(stream, buffer, update_t, meta, 0) {
                        accepted = true;
                        if dispatch_source == Some(FeedSource::Demo) {
                            painted_demo_panes.push(pane_state.unique_id());
                        }
                    }
                    found_match = true;
                }
            });

        let gates_paper = found_match
            && matches!(dispatch_source, None | Some(FeedSource::Live { .. }))
            && matches!(stream, StreamKind::Trades { .. });
        if gates_paper && meta.coverage == exchange::UpdateCoverage::Gapped {
            // The gap lies before this batch: freeze, then resume on the
            // current prices before the batch is applied.
            self.paper_feed_down.insert(*stream);
            self.sync_paper_feed();
            if !buffer.is_empty() {
                self.paper_feed_down.remove(stream);
                self.sync_paper_feed();
            }
        } else if gates_paper && accepted {
            self.paper_feed_down.remove(stream);
            self.sync_paper_feed();
        }

        if accepted
            && dispatch_source != Some(FeedSource::Replay)
            && let StreamKind::Trades { ticker_info } = stream
        {
            self.on_paper_live_trades(*ticker_info, buffer, meta.arrival_time);
        }

        for pane_uuid in painted_demo_panes {
            self.demo.request_paint(pane_uuid);
        }

        if found_match || dispatch_source.is_some() {
            (accepted, Task::none())
        } else {
            (accepted, self.refresh_streams(main_window))
        }
    }

    pub fn is_demo_active(&self) -> bool {
        self.iter_all_pane_states()
            .any(|state| state.feed_source().is_demo())
    }

    /// What the run was fed with, read from all panes. Panes with no feed
    /// source of their own are left out, so they do not make a run "mixed".
    pub fn observe_run_context(&self, feed_events_delivered: u64) -> data::perf::RunContext {
        let states: Vec<&pane::State> = self.iter_all_pane_states().collect();
        let pane_feed_sources: Vec<String> = states
            .iter()
            .filter_map(|state| match state.feed_source() {
                FeedSource::None => None,
                FeedSource::Demo => Some("demo"),
                FeedSource::Replay => Some("replay"),
                FeedSource::Paper => Some("paper"),
                FeedSource::Live { .. } => Some("live-public"),
            })
            .map(str::to_string)
            .collect();
        let sources: Vec<&str> = pane_feed_sources.iter().map(String::as_str).collect();
        let feed_source = data::perf::feed_source_of(&sources).to_string();
        data::perf::RunContext {
            feed_source,
            pane_feed_sources,
            pane_count: states.len(),
            scanner_open: states
                .iter()
                .any(|state| state.content.kind() == ContentKind::Scanner),
            feed_events_delivered,
        }
    }

    pub fn demo_queue_stats(&self) -> demo::DemoQueueStats {
        self.demo.stats()
    }

    pub fn set_pane_source(
        &mut self,
        main_window: window::Id,
        pane: pane_grid::Pane,
        source: FeedSource,
        ticker: Option<TickerInfo>,
    ) {
        let current_generation = self
            .panes
            .get(pane)
            .map_or(0, |state| state.subscription_generation);
        let generation = self.next_subscription_generation(current_generation);

        if let Some(state) = self.panes.get_mut(pane) {
            let pane_uuid = state.unique_id();
            self.demo.clear_pane(pane_uuid);
            if let Some(ticker_info) = ticker
                && state.content.kind() != ContentKind::Starter
            {
                let kind = state.content.kind();
                state.set_content_and_streams_for_source(
                    vec![ticker_info],
                    kind,
                    generation,
                    source,
                );
            } else {
                state.set_feed_source(source, generation);
            }
        }

        if !self.is_demo_active() {
            self.demo.clear_all();
        }
        let _ = self.refresh_streams(main_window);
    }

    pub fn mark_live_disconnected(
        &mut self,
        main_window: window::Id,
        scope: Option<&[StreamKind]>,
        generation: u64,
    ) {
        let current_generation = scope.and_then(|streams| {
            let target = streams.first()?;
            let mut chunk = Vec::new();
            for (_, specs) in self.streams.combined_used() {
                for (ticker, aggr, push_freq) in &specs.depth {
                    let candidate = StreamKind::Depth {
                        ticker_info: *ticker,
                        depth_aggr: *aggr,
                        push_freq: *push_freq,
                    };
                    if &candidate == target {
                        chunk = vec![candidate];
                    }
                }
                for group in specs.trade.chunks(MAX_TRADE_TICKERS_PER_STREAM) {
                    let candidates: Vec<_> = group
                        .iter()
                        .map(|ticker| StreamKind::Trades {
                            ticker_info: *ticker,
                        })
                        .collect();
                    if candidates.contains(target) {
                        chunk = candidates;
                    }
                }
                for group in specs.kline.chunks(MAX_KLINE_STREAMS_PER_STREAM) {
                    let candidates: Vec<_> = group
                        .iter()
                        .map(|(ticker_info, timeframe)| StreamKind::Kline {
                            ticker_info: *ticker_info,
                            timeframe: *timeframe,
                        })
                        .collect();
                    if candidates.contains(target) {
                        chunk = candidates;
                    }
                }
            }
            if chunk.len() != streams.len() || !chunk.iter().all(|item| streams.contains(item)) {
                return None;
            }
            Some(
                self.iter_all_pane_states()
                    .filter(|state| {
                        state.feed_source().uses_live_transport()
                            && state
                                .streams
                                .ready_iter()
                                .is_some_and(|mut streams| streams.any(|item| chunk.contains(item)))
                    })
                    .map(|state| state.subscription_generation.max(1))
                    .max()
                    .unwrap_or(self.subscription_generation.max(1)),
            )
        });
        if scope.is_some() && current_generation != Some(generation) {
            return;
        }
        let mut down = Vec::new();
        for state in self
            .iter_all_pane_states()
            .filter(|state| state.feed_source().is_live_mode())
        {
            match scope {
                Some(streams) => down.extend(streams.iter().filter(|s| state.matches_stream(s))),
                None => {
                    if let Some(ready) = state.streams.ready_iter() {
                        down.extend(ready);
                    }
                }
            }
        }
        let mut changed = false;
        for stream in down {
            if matches!(stream, StreamKind::Trades { .. } | StreamKind::Depth { .. }) {
                changed |= self.paper_feed_down.insert(stream);
            }
        }
        if changed {
            self.sync_paper_feed();
        }
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, state)| {
                if !state.feed_source().is_live_mode() {
                    return;
                }
                if let Some(streams) = scope {
                    for stream in streams {
                        if state.matches_stream(stream) {
                            state.mark_live_disconnected(Some(stream));
                        }
                    }
                } else {
                    state.mark_live_disconnected(None);
                }
            });
    }

    pub fn satisfies_public_feed_acceptance(&self, _main_window: window::Id) -> bool {
        let mut has_active_pane = false;
        for state in self.iter_all_pane_states() {
            if state.content == pane::Content::Starter && state.feed_source() == FeedSource::None {
                continue;
            }
            if !state.satisfies_public_feed_acceptance() {
                return false;
            }
            has_active_pane = true;
        }
        has_active_pane
    }

    pub fn step_demo(&mut self, main_window: window::Id, now: Instant) {
        let mut max_demo_gen = 0u64;
        let mut demo_ticker = None;
        // Every kline timeframe any demo pane shows gets live bars, not only
        // the last one seen, so multi-timeframe workspaces keep moving.
        let mut demo_timeframes = std::collections::BTreeSet::new();
        let mut demo_depth_aggr = StreamTicksize::Client;
        let mut demo_push_freq = PushFrequency::ServerDefault;
        let mut fetch_requests = Vec::new();
        let mut zone_seed_candidates: Vec<(uuid::Uuid, TickerInfo, exchange::Timeframe)> =
            Vec::new();
        let anchor_ms = self.demo.anchor_ms();

        for (_, _, state) in self.iter_all_panes_mut(main_window) {
            if !state.feed_source().is_demo() {
                continue;
            }
            let mut largest_kline_timeframe: Option<exchange::Timeframe> = None;
            max_demo_gen = max_demo_gen.max(state.subscription_generation.max(1));
            if demo_ticker.is_none() {
                demo_ticker = state.stream_pair();
            }
            if let Some(streams) = state.streams.ready_iter() {
                for stream in streams {
                    match stream {
                        StreamKind::Kline {
                            ticker_info,
                            timeframe,
                        } => {
                            demo_ticker = Some(*ticker_info);
                            demo_timeframes.insert(*timeframe);
                            if largest_kline_timeframe.is_none_or(|current| {
                                timeframe.to_milliseconds() > current.to_milliseconds()
                            }) {
                                largest_kline_timeframe = Some(*timeframe);
                            }
                        }
                        StreamKind::Depth {
                            ticker_info,
                            depth_aggr,
                            push_freq,
                        } => {
                            demo_ticker = Some(*ticker_info);
                            demo_depth_aggr = *depth_aggr;
                            demo_push_freq = *push_freq;
                        }
                        StreamKind::Trades { ticker_info } => {
                            if demo_ticker.is_none() {
                                demo_ticker = Some(*ticker_info);
                            }
                        }
                    }
                }
            }

            // A chart's own basis wins over a helper stream on another timeframe.
            let pane_timeframe = match state.basis() {
                Some(data::chart::Basis::Time(timeframe)) => timeframe,
                _ => largest_kline_timeframe.unwrap_or(exchange::Timeframe::M5),
            };
            if matches!(
                state.content.kind(),
                ContentKind::CandlestickChart | ContentKind::Scanner
            ) {
                zone_seed_candidates.push((
                    state.unique_id(),
                    state.stream_pair().unwrap_or_else(demo::demo_ticker),
                    pane_timeframe,
                ));
            }

            if let Some(pane::Action::Chart(pane::ChartAction::RequestFetch(reqs))) =
                state.invalidate(now)
            {
                fetch_requests.extend(state.prepare_demo_fetches(reqs, anchor_ms));
            }
        }

        if max_demo_gen == 0 {
            self.demo.clear_all();
            return;
        }

        for update in fetch_requests {
            let _ = self.demo.enqueue_fetch(update);
        }

        // One-time startup trade seed per footprint pane, queued after the
        // startup kline fetches so the bars exist when its trades land in the
        // same drain.
        for (pane_id, ticker_info, timeframe) in &zone_seed_candidates {
            if let Some(update) = self
                .demo
                .take_startup_trades(*pane_id, *ticker_info, *timeframe)
            {
                let _ = self.demo.enqueue_fetch(update);
            }
        }

        let ticker = demo_ticker.unwrap_or_else(demo::demo_ticker);
        let timeframes: Vec<exchange::Timeframe> = if demo_timeframes.is_empty() {
            vec![exchange::Timeframe::M5]
        } else {
            demo_timeframes.into_iter().collect()
        };
        self.demo.generate_step(
            ticker,
            max_demo_gen,
            &timeframes,
            demo_depth_aggr,
            demo_push_freq,
            now,
        );
        self.drain_demo_queues(main_window, now);
    }

    pub fn drain_demo_queues(&mut self, main_window: window::Id, now: Instant) {
        while let Some(update) = self.demo.pop_fetch() {
            if let fetcher::FetchUpdate::Data {
                pane_id,
                stream,
                data,
            } = update
                && self
                    .get_mut_pane_state_by_uuid(main_window, pane_id)
                    .is_some_and(|state| state.feed_source().is_demo())
            {
                let _ = self.distribute_fetched_data(main_window, pane_id, data, stream);
                self.demo.request_paint(pane_id);
            }
        }

        self.active_dispatch_source = Some(FeedSource::Demo);
        while let Some(item) = self.demo.pop_kline() {
            let _ = self.ingest_live_kline(&item.stream, &item.kline, item.meta, main_window);
        }
        while let Some(item) = self.demo.pop_depth() {
            let _ = self.ingest_live_depth(
                &item.stream,
                item.update_t,
                item.depth,
                item.meta,
                main_window,
            );
        }
        while let Some(item) = self.demo.pop_trades() {
            let _ = self.ingest_live_trades(
                &item.stream,
                &item.trades,
                item.update_t,
                item.meta,
                main_window,
            );
        }
        self.active_dispatch_source = None;

        // DEMO first seeding: the historical klines/trades above reached
        // Scanner panes through their normal ingest paths
        // (`insert_historical_klines` / `ingest_live_kline` /
        // `ingest_trades`). Run the scanner's bounded worker to
        // completion here only while it has never landed a result, so
        // the first DEMO frame shows seeded zones and ranked rows
        // instead of "No seeded zones yet"; steady-state demo steps
        // stay non-blocking (later results land via pane ticks, as on
        // the live path).
        let scanner_panes: Vec<uuid::Uuid> = self
            .iter_all_panes_mut(main_window)
            .filter_map(|(_, _, state)| {
                (state.feed_source().is_demo()
                    && matches!(state.content, pane::Content::Scanner(Some(_))))
                .then(|| state.unique_id())
            })
            .collect();
        for pane_uuid in scanner_panes {
            if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, pane_uuid)
                && let pane::Content::Scanner(Some(panel)) = &mut state.content
                && panel.cached_ranked_rows().is_empty()
            {
                panel.pump_until_idle();
            }
        }

        for pane_uuid in self.demo.take_pending_paints() {
            if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, pane_uuid)
                && state.feed_source().is_demo()
            {
                let _ = state.flush_pending_paint(now);
            }
        }
        for (_, _, state) in self.iter_all_panes_mut(main_window) {
            if state.feed_source().is_demo() && state.has_pending_paint() {
                let _ = state.flush_pending_paint(now);
            }
        }
    }

    pub fn invalidate_all_panes(&mut self, main_window: window::Id) {
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, state)| {
                let _ = state.invalidate(Instant::now());
            });
    }

    pub fn park_for_inactive_layout(&mut self, main_window: window::Id) {
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, state)| state.park_for_inactive_layout());
    }

    pub fn tick(
        &mut self,
        now: Instant,
        data_sources: &DataSources,
        main_window: window::Id,
    ) -> Task<Message> {
        let mut tasks = vec![];
        let mut repairs = rustc_hash::FxHashMap::<_, Vec<_>>::default();
        let mut demo_fetches = vec![];
        let demo_anchor_ms = self.demo.anchor_ms();
        let dashboard_generation = self.subscription_generation;
        let mut seen_generation = dashboard_generation;
        let mut resolved_content = false;

        let mut tick_state = |window: window::Id,
                              pane_id: pane_grid::Pane,
                              state: &mut pane::State| {
            if let Some((stream, request, from, end)) = state.pending_candle_repair(now) {
                // Panes that share a stream lose the same candles; ask once.
                repairs
                    .entry((stream, from, end))
                    .or_default()
                    .push((state.unique_id(), request));
            }
            let (action, indicator_task) = state.tick(now, pane_id);
            match action {
                Some(pane::Action::Chart(action)) => match action {
                    pane::ChartAction::RequestFetch(reqs) => {
                        if state.feed_source().is_demo() {
                            demo_fetches.extend(state.prepare_demo_fetches(reqs, demo_anchor_ms));
                        } else if state.feed_source().is_replay() {
                            // Replay panes are fed only by the player
                            // snapshot; never fetch live/historical data
                            // over them.
                        } else {
                            tasks.push(state.request_fetch(data_sources, reqs).map(Message::from));
                        }
                    }
                    pane::ChartAction::RequestPalette => {
                        tasks.push(Task::done(Message::RequestPalette));
                    }
                },
                Some(pane::Action::ResolveStreams(streams)) => {
                    tasks.push(Task::done(Message::ResolveStreams(
                        state.unique_id(),
                        streams,
                    )));
                }
                Some(pane::Action::ResolveContent) => match state.stream_pair_kind() {
                    Some(StreamPairKind::MultiSource(tickers)) => {
                        let generation =
                            dashboard_generation.max(state.subscription_generation.max(1));
                        seen_generation = seen_generation.max(generation);
                        resolved_content = true;
                        let source = state.feed_source().resolved_content_source();
                        state.set_content_and_streams_for_source(
                            tickers,
                            state.content.kind(),
                            generation,
                            source,
                        );
                    }
                    Some(StreamPairKind::SingleSource(ticker)) => {
                        let generation =
                            dashboard_generation.max(state.subscription_generation.max(1));
                        seen_generation = seen_generation.max(generation);
                        resolved_content = true;
                        let source = state.feed_source().resolved_content_source();
                        state.set_content_and_streams_for_source(
                            vec![ticker],
                            state.content.kind(),
                            generation,
                            source,
                        );
                    }
                    None => {}
                },
                None => {}
            }

            tasks.push(indicator_task.map(move |message| Message::Pane(window, message)));
        };

        // tick only the maximized pane if there is any, otherwise tick all panes
        let maximized_pane = self.panes.maximized();
        for (pane_id, state) in self.panes.iter_mut() {
            if maximized_pane.is_some_and(|maximized| *pane_id != maximized) {
                continue;
            }

            tick_state(main_window, *pane_id, state);
        }

        for (window, (popout_state, _)) in self.popout.iter_mut() {
            for (pane_id, state) in popout_state.iter_mut() {
                tick_state(*window, *pane_id, state);
            }
        }

        self.sync_scanner_zone_highlights(main_window);
        self.subscription_generation = self.subscription_generation.max(seen_generation);
        if resolved_content {
            // Pane streams were (re)built above; rebuild the dashboard stream
            // set so subscriptions and per-stream generation tags reflect the
            // panes' current streams/generations right away.
            let _ = self.refresh_streams(main_window);
        }
        if !demo_fetches.is_empty() {
            for update in demo_fetches {
                let _ = self.demo.enqueue_fetch(update);
            }
            self.drain_demo_queues(main_window, now);
        }
        if self.is_demo_active() && self.demo.is_step_due(now) {
            self.step_demo(main_window, now);
        }
        for ((stream, from, end), waiting) in repairs {
            tasks.push(Task::perform(
                crate::connector::fetcher::recover_closed_klines(
                    data_sources.exchange.clone(),
                    stream,
                    from,
                    end,
                ),
                move |result| Message::CandleRepair(waiting.clone(), stream, result),
            ));
        }
        self.tick_replay_wall_clock(now);
        self.autosave_paper_journal(now);
        tasks.extend(self.poll_paper_funding(now, &data_sources.api_http));
        let snapshot_dir = self.trade_snapshot_dir();
        self.update_trade_snapshots(now, snapshot_dir.as_deref());
        self.research.pump_once();
        Task::batch(tasks)
    }

    pub fn resolve_streams(
        &mut self,
        main_window: window::Id,
        pane_id: uuid::Uuid,
        streams: Vec<StreamKind>,
    ) -> Task<Message> {
        if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, pane_id) {
            state.streams = ResolvedStream::Ready(streams.clone());
            if matches!(&state.content, pane::Content::Kline { .. }) {
                state.streams.canonicalize_kline_trade_streams();
            }
        }
        self.refresh_streams(main_window)
    }

    pub fn block_streams(&mut self, main_window: window::Id, pane_id: uuid::Uuid, reason: String) {
        if let Some(state) = self.get_mut_pane_state_by_uuid(main_window, pane_id) {
            match &mut state.streams {
                ResolvedStream::Waiting { streams, .. } => {
                    state.streams = ResolvedStream::Blocked {
                        streams: streams.clone(),
                        reason,
                        last_attempt: None,
                    };
                }
                ResolvedStream::Blocked {
                    reason: old_reason, ..
                } => {
                    *old_reason = reason;
                }
                _ => {}
            }
        }
    }

    pub fn market_subscriptions(
        &self,
        handles: &AdapterHandles,
        layout: Option<uuid::Uuid>,
        sessions: &mut MarketSessions,
    ) -> Subscription<(MarketSession, exchange::Event)> {
        let mut active = HashMap::new();
        let mut register = |chunk: &[StreamKind], generation| {
            let session = sessions.session(layout, chunk, generation);
            active.insert(chunk.to_vec(), session);
            session
        };
        // Tag each stream with the highest subscription generation among the
        // panes that own it (panes in one link group share the single
        // generation allocated for their switch, but an independent pane
        // outside the group may own the same stream at its own generation;
        // the shared stream must carry the maximum over all owners or the
        // owner at that maximum would reject its events as stale).
        // Streams no pane owns fall back to the dashboard allocator counter.
        // Because `StreamConfig` (including its generation) is hashed by
        // `Subscription::run_with`, a generation change restarts exactly the
        // affected streams.
        let fallback_generation = self.subscription_generation.max(1);
        let mut owner_generation: HashMap<StreamKind, u64> = HashMap::new();
        for state in self.iter_all_pane_states() {
            if !state.feed_source().uses_live_transport() {
                continue;
            }
            let pane_generation = state.subscription_generation.max(1);
            if let Some(streams) = state.streams.ready_iter() {
                for stream in streams {
                    let entry = owner_generation.entry(*stream).or_insert(pane_generation);
                    *entry = (*entry).max(pane_generation);
                }
            }
        }
        let generation_for = |streams: &[StreamKind]| -> u64 {
            streams
                .iter()
                .filter_map(|stream| owner_generation.get(stream))
                .copied()
                .max()
                .unwrap_or(fallback_generation)
        };
        let unique_streams = self
            .streams
            .combined_used()
            .flat_map(|(exchange, specs)| {
                let mut subs = vec![];

                if !specs.depth.is_empty() {
                    let depth_subs = specs
                        .depth
                        .iter()
                        .map(|(ticker, aggr, push_freq)| {
                            let tick_mltp = match aggr {
                                StreamTicksize::Client => None,
                                StreamTicksize::ServerSide(tick_mltp) => Some(*tick_mltp),
                            };

                            let depth_stream = StreamKind::Depth {
                                ticker_info: *ticker,
                                depth_aggr: *aggr,
                                push_freq: *push_freq,
                            };
                            let config = StreamConfig::new(
                                *ticker,
                                ticker.exchange(),
                                tick_mltp,
                                *push_freq,
                            )
                            .with_generation(generation_for(&[depth_stream]));

                            let session = register(&[depth_stream], config.generation);
                            let data = (handles.clone(), config);
                            Subscription::run_with(data, |data| data.0.depth_stream(&data.1))
                                .with(session)
                        })
                        .collect::<Vec<_>>();

                    if !depth_subs.is_empty() {
                        subs.push(Subscription::batch(depth_subs));
                    }
                }

                if !specs.trade.is_empty() {
                    let trade_subs = specs
                        .trade
                        .chunks(MAX_TRADE_TICKERS_PER_STREAM)
                        .map(|tickers| {
                            let chunk_streams: Vec<StreamKind> = tickers
                                .iter()
                                .map(|ticker| StreamKind::Trades {
                                    ticker_info: *ticker,
                                })
                                .collect();
                            let config = StreamConfig::new(
                                tickers.to_vec(),
                                exchange,
                                None,
                                PushFrequency::ServerDefault,
                            )
                            .with_generation(generation_for(&chunk_streams));

                            let session = register(&chunk_streams, config.generation);
                            let data = (handles.clone(), config);
                            Subscription::run_with(data, |data| data.0.trade_stream(&data.1))
                                .with(session)
                        })
                        .collect::<Vec<_>>();

                    if !trade_subs.is_empty() {
                        subs.push(Subscription::batch(trade_subs));
                    }
                }

                if !specs.kline.is_empty() {
                    let kline_subs = specs
                        .kline
                        .chunks(MAX_KLINE_STREAMS_PER_STREAM)
                        .map(|streams| {
                            let chunk_streams: Vec<StreamKind> = streams
                                .iter()
                                .map(|(ticker_info, timeframe)| StreamKind::Kline {
                                    ticker_info: *ticker_info,
                                    timeframe: *timeframe,
                                })
                                .collect();
                            let config = StreamConfig::new(
                                streams.to_vec(),
                                exchange,
                                None,
                                PushFrequency::ServerDefault,
                            )
                            .with_generation(generation_for(&chunk_streams));

                            let session = register(&chunk_streams, config.generation);
                            let data = (handles.clone(), config);
                            Subscription::run_with(data, |data| data.0.kline_stream(&data.1))
                                .with(session)
                        })
                        .collect::<Vec<_>>();

                    if !kline_subs.is_empty() {
                        subs.push(Subscription::batch(kline_subs));
                    }
                }

                subs
            })
            .collect::<Vec<Subscription<(MarketSession, exchange::Event)>>>();
        *sessions = MarketSessions { layout, active };

        Subscription::batch(unique_streams)
    }

    pub fn theme_updated(&mut self, main_window: window::Id, theme: &iced_core::Theme) {
        self.iter_all_panes_mut(main_window)
            .for_each(|(_, _, state)| {
                state.content.update_theme(theme);
            });
    }

    fn apply_settings_snapshot_to_pane(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        snapshot: &data::PaneSettingsSnapshot,
        data_sources: &DataSources,
    ) -> Task<Message> {
        let Some(state) = self.get_mut_pane(main_window, window, pane) else {
            return Task::none();
        };

        match state.apply_settings_snapshot(snapshot) {
            Some(requests) => self.request_fetch(main_window, window, pane, requests, data_sources),
            None => self.refresh_streams(main_window),
        }
    }

    fn request_fetch(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        requests: Vec<FetchSpec>,
        data_sources: &DataSources,
    ) -> Task<Message> {
        let Some(state) = self.get_mut_pane(main_window, window, pane) else {
            return Task::none();
        };

        state
            .request_fetch(data_sources, requests)
            .map(Message::from)
            .chain(self.refresh_streams(main_window))
    }

    pub fn reconcile_selected_presets(
        &mut self,
        main_window: window::Id,
        presets: &presets::Library,
    ) {
        for (_, _, state) in self.iter_all_panes_mut(main_window) {
            state.clear_missing_preset(presets);
        }
    }

    pub fn preset_command_completed(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        response: Result<Option<uuid::Uuid>, String>,
    ) {
        if let Some(state) = self.get_mut_pane(main_window, window, pane) {
            state.preset_command_completed(response);
        }
    }

    /// Apply a scanner selection to the chart panes linked to the
    /// scanner (same link group). Panes outside the group are never
    /// touched, and an unlinked scanner (no group) highlights
    /// nothing. Returns `true` when a linked chart accepted the
    /// highlight (or a clear), in which case that chart is focused.
    fn apply_scanner_zone_highlight(
        &mut self,
        main_window: window::Id,
        source_window: window::Id,
        source_pane: pane_grid::Pane,
        highlight: Option<pane::ZoneHighlight>,
    ) -> bool {
        let Some(group) = self
            .get_pane(main_window, source_window, source_pane)
            .and_then(|state| state.link_group)
        else {
            return false;
        };
        let targets: Vec<(window::Id, pane_grid::Pane)> = self
            .iter_all_panes(main_window)
            .filter(|(_, _, state)| state.link_group == Some(group))
            .map(|(window, pane, _)| (window, pane))
            .collect();

        let mut focus_target = None;
        for (window, pane) in targets {
            let Some(state) = self.get_mut_pane(main_window, window, pane) else {
                continue;
            };
            let pane::Content::Kline {
                chart: Some(chart), ..
            } = &mut state.content
            else {
                continue;
            };
            let accepted = match &highlight {
                None => true,
                Some(highlight) => chart.accepts_scanner_zone_highlight(highlight),
            };
            if accepted {
                chart.set_scanner_zone_highlight(highlight.clone());
                if focus_target.is_none() {
                    focus_target = Some((window, pane));
                }
            } else {
                // Foreign/inverted selection: clear any previous
                // chart highlight instead of leaving it stale.
                chart.set_scanner_zone_highlight(None);
            }
        }

        if let Some((window, pane)) = focus_target {
            self.set_focus(window, pane);
            true
        } else {
            false
        }
    }

    /// Clear scanner-zone highlights severed by a link-group
    /// switch. When the switching pane is a scanner, every chart
    /// in its previous group loses the highlight that scanner fed;
    /// when it is a chart, only that chart's own highlight drops
    /// (the scanner still feeds the remaining group members).
    fn clear_scanner_highlights_on_unlink(
        &mut self,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        old_group: Option<data::layout::pane::LinkGroup>,
        pane_is_scanner: bool,
    ) {
        let targets: Vec<(window::Id, pane_grid::Pane)> = self
            .iter_all_panes(main_window)
            .filter(|(pane_window, pane_id, state)| {
                if pane_is_scanner {
                    old_group.is_some() && state.link_group == old_group
                } else {
                    *pane_window == window && *pane_id == pane
                }
            })
            .map(|(pane_window, pane_id, _)| (pane_window, pane_id))
            .collect();
        for (target_window, target_pane) in targets {
            if let Some(state) = self.get_mut_pane(main_window, target_window, target_pane)
                && let pane::Content::Kline {
                    chart: Some(chart), ..
                } = &mut state.content
            {
                chart.set_scanner_zone_highlight(None);
            }
        }
    }

    /// Re-publish every scanner selection to its linked charts from
    /// the scanner's current zones. Runs after pane ticks so a
    /// rescan keeps the linked chart at the selected zone's exact
    /// current bounds (and clears it if the zone retired) instead
    /// of holding a stale snapshot from click time.
    fn sync_scanner_zone_highlights(&mut self, main_window: window::Id) {
        // One entry per link group that contains a scanner pane.
        // A scanner with no selection (cleared by retirement,
        // `remove_ticker`, `clear_state`, or `clear_selection`)
        // contributes `None`, which clears highlights on that
        // group's charts instead of leaving a stale highlight
        // behind. When several scanners share a group the last
        // selected highlight wins, as before; a group whose
        // scanners hold no selection resolves to `None`.
        let mut group_highlights: Vec<(
            data::layout::pane::LinkGroup,
            Option<pane::ZoneHighlight>,
        )> = Vec::new();
        for (_, _, state) in self.iter_all_panes(main_window) {
            let pane::Content::Scanner(Some(panel)) = &state.content else {
                continue;
            };
            let Some(group) = state.link_group else {
                continue;
            };
            let highlight = panel.selected_highlight();
            match group_highlights
                .iter_mut()
                .find(|(existing_group, _)| *existing_group == group)
            {
                Some((_, group_highlight)) => {
                    if highlight.is_some() {
                        *group_highlight = highlight;
                    }
                }
                None => group_highlights.push((group, highlight)),
            }
        }

        for (group, highlight) in group_highlights {
            for (_, _, state) in self.iter_all_panes_mut(main_window) {
                if state.link_group != Some(group) {
                    continue;
                }
                if let pane::Content::Kline {
                    chart: Some(chart), ..
                } = &mut state.content
                {
                    chart.set_scanner_zone_highlight(highlight.clone());
                }
            }
        }
    }

    fn dispatch_pane_effect(
        &mut self,
        effect: Option<pane::Effect>,
        main_window: window::Id,
        window: window::Id,
        pane: pane_grid::Pane,
        data_sources: &DataSources,
    ) -> (Task<Message>, Option<Event>) {
        match effect {
            Some(pane::Effect::RefreshStreams) => (self.refresh_streams(main_window), None),
            Some(pane::Effect::RequestFetch(requests)) => (
                self.request_fetch(main_window, window, pane, requests, data_sources),
                None,
            ),
            Some(pane::Effect::SwitchTickersInGroup(ticker_info)) => (
                self.switch_tickers_in_group(data_sources, main_window, ticker_info),
                None,
            ),
            Some(pane::Effect::ScannerZoneSelected(highlight)) => {
                self.apply_scanner_zone_highlight(main_window, window, pane, highlight);
                (Task::none(), None)
            }
            Some(pane::Effect::TapeJump {
                instrument,
                time,
                price,
            }) => (
                self.jump_linked_charts(main_window, window, pane, instrument, time, price),
                None,
            ),
            Some(pane::Effect::ShowOnTape { instrument, time }) => (
                self.scroll_linked_tapes(main_window, window, pane, instrument, time),
                None,
            ),
            Some(pane::Effect::FocusWidget(id)) => (iced::widget::operation::focus(id), None),
            Some(pane::Effect::OpenNetworkSettings) => {
                (Task::none(), Some(Event::OpenNetworkSettings))
            }
            Some(pane::Effect::OpenUrl(url)) => (Task::none(), Some(Event::OpenUrlRequested(url))),
            Some(pane::Effect::SharedChartResources(message)) => match *message {
                ChartResourcesMessage::Presets(command) => (
                    Task::none(),
                    Some(Event::PresetCommand {
                        window,
                        pane,
                        command,
                    }),
                ),
                ChartResourcesMessage::IndicatorCatalog(message) => {
                    (Task::none(), Some(Event::IndicatorCatalog(message)))
                }
            },
            None => (Task::none(), None),
        }
    }

    fn sync_kline_settings(
        &mut self,
        main_window: window::Id,
        source_window: window::Id,
        source_pane: pane_grid::Pane,
        data_sources: &DataSources,
    ) -> Task<Message> {
        let Some(source) = self.get_pane(main_window, source_window, source_pane) else {
            return Task::none();
        };
        let Some(snapshot) = source.settings_snapshot(data::PaneSettingsTransfer::Kline) else {
            return Task::none();
        };

        let targets = self
            .iter_all_panes(main_window)
            .filter(|(_, _, state)| {
                matches!(state.content, pane::Content::Kline { chart: Some(_), .. })
            })
            .map(|(window, pane, _)| (window, pane))
            .collect::<Vec<_>>();

        Task::batch(targets.into_iter().map(|(window, pane)| {
            self.apply_settings_snapshot_to_pane(main_window, window, pane, &snapshot, data_sources)
        }))
    }

    fn stream_is_subscribed(streams: &UniqueStreams, target: &StreamKind) -> bool {
        let exchange = target.ticker_info().exchange();
        let Some(specs) = streams.combined()[exchange].as_ref() else {
            return false;
        };
        match target {
            StreamKind::Depth {
                ticker_info,
                depth_aggr,
                push_freq,
            } => specs
                .depth
                .contains(&(*ticker_info, *depth_aggr, *push_freq)),
            StreamKind::Trades { ticker_info } => specs.trade.contains(ticker_info),
            StreamKind::Kline {
                timeframe,
                ticker_info,
            } => specs.kline.contains(&(*ticker_info, *timeframe)),
        }
    }

    /// Validates lag and bounded watchlist capacity on a scanner pane before
    /// adding subscriptions.
    pub fn validate_scanner_watchlist_lag(
        &self,
        pane_state: &pane::State,
        require_measured_for_expansion: bool,
    ) -> Result<Option<u64>, WatchlistLagError> {
        let pane::Content::Scanner(Some(panel)) = &pane_state.content else {
            return Err(WatchlistLagError::NotScannerPane);
        };
        let watchlist_len = panel.watchlist().len();
        if watchlist_len > pane::MAX_WATCHLIST_TICKERS {
            return Err(WatchlistLagError::WatchlistOverBound {
                len: watchlist_len,
                max: pane::MAX_WATCHLIST_TICKERS,
            });
        }
        if let (Some(exchange_time), Some(arrival_time)) =
            (pane_state.last_exchange_time, pane_state.last_arrival_time)
            && arrival_time < exchange_time
        {
            return Err(WatchlistLagError::InvertedLag {
                exchange_time,
                arrival_time,
            });
        }
        if let Some(lag_ms) = panel.event_lag_ms() {
            if lag_ms > MAX_WATCHLIST_LAG_MS {
                return Err(WatchlistLagError::ExcessiveLag {
                    lag_ms,
                    max_lag_ms: MAX_WATCHLIST_LAG_MS,
                });
            }
            return Ok(Some(lag_ms));
        }
        if require_measured_for_expansion || watchlist_len > 1 {
            return Err(WatchlistLagError::MissingLag);
        }
        Ok(None)
    }

    /// Validates lag on the bounded watchlist before admitting a new ticker
    /// and adding its subscriptions to `self.streams`.
    pub fn add_scanner_watchlist_ticker(
        &mut self,
        main_window: window::Id,
        pane: pane_grid::Pane,
        ticker_info: TickerInfo,
    ) -> Result<bool, WatchlistLagError> {
        let (already_watched, watchlist_len) = {
            let Some(state) = self.get_pane(main_window, main_window, pane) else {
                return Err(WatchlistLagError::NotScannerPane);
            };
            self.validate_scanner_watchlist_lag(state, true)?;
            let pane::Content::Scanner(Some(panel)) = &state.content else {
                return Err(WatchlistLagError::NotScannerPane);
            };
            let target_id = ticker_info.instrument_id();
            let already = panel
                .watchlist()
                .iter()
                .any(|existing| existing.instrument_id() == target_id);
            (already, panel.watchlist().len())
        };
        if already_watched {
            return Ok(false);
        }
        if watchlist_len >= pane::MAX_WATCHLIST_TICKERS {
            return Err(WatchlistLagError::WatchlistFull {
                len: watchlist_len,
                max: pane::MAX_WATCHLIST_TICKERS,
            });
        }
        let effect = self
            .get_mut_pane(main_window, main_window, pane)
            .and_then(|state| {
                state.change_scanner_ticker(
                    crate::modal::pane::mini_tickers_list::RowSelection::Add(ticker_info),
                )
            });
        if matches!(effect, Some(pane::Effect::RefreshStreams)) {
            let _ = self.refresh_streams(main_window);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn refresh_streams(&mut self, main_window: window::Id) -> Task<Message> {
        self.main_window = Some(main_window);
        let mut collected_streams: Vec<StreamKind> = Vec::new();
        for (_, _, pane_state) in self.iter_all_panes(main_window) {
            if !pane_state.feed_source().uses_live_transport() {
                continue;
            }
            if let pane::Content::Scanner(Some(panel)) = &pane_state.content {
                let desired = panel.desired_streams();
                let valid = self
                    .validate_scanner_watchlist_lag(pane_state, false)
                    .is_ok();
                if let Some(ready) = pane_state.streams.ready_iter() {
                    for stream in ready {
                        if !desired.contains(stream) {
                            continue;
                        }
                        if valid || Self::stream_is_subscribed(&self.streams, stream) {
                            collected_streams.push(*stream);
                        }
                    }
                }
            } else if let Some(ready) = pane_state.streams.ready_iter() {
                collected_streams.extend(ready.copied());
            }
        }
        self.streams = UniqueStreams::from(collected_streams.iter());

        // A broken stream that no live pane shows any more must not freeze its
        // instrument for ever.
        let shown = self.paper_feed_down.len();
        self.paper_feed_down
            .retain(|stream| collected_streams.contains(stream));
        if self.paper_feed_down.len() != shown {
            self.sync_paper_feed();
        }

        // A pane that changed its symbol clears the ticket form at once.
        self.sync_ticket_symbol();
        Task::none()
    }
}

impl From<fetcher::FetchUpdate> for Message {
    fn from(update: fetcher::FetchUpdate) -> Self {
        match update {
            fetcher::FetchUpdate::Data {
                pane_id,
                stream,
                data,
            } => Message::DistributeFetchedData {
                pane_id,
                stream,
                data,
            },
            fetcher::FetchUpdate::Error {
                pane_id,
                error,
                req_id,
            } => Message::ErrorOccurred(Some(pane_id), DashboardError::Fetch(error, req_id)),
        }
    }
}

fn is_kline_chart(state: &pane::State) -> bool {
    matches!(&state.content, pane::Content::Kline { chart: Some(_), .. })
}

fn build_research_fixture_with(
    run_id: &str,
    ticker: TickerInfo,
    bar_count: usize,
    seed: u64,
    baseline_trials: usize,
) -> Result<
    (
        data::research::ResearchDataset,
        data::research::ResearchRunConfig,
    ),
    String,
> {
    use data::research::{
        CodeRevision, CostModel, HoldoutSpec, MultipleTestCorrectionMethod, ResearchBar,
        ResearchDataset, ResearchRunConfig, StrategyParams, TradingCalendar,
    };

    let instrument = ticker.instrument_id();
    let start_ms = 1_704_067_200_000_u64;
    let mut bars = Vec::with_capacity(bar_count);
    let mut price = 100.0_f64;
    for i in 0..bar_count {
        let drift = if (i % 24) < 12 { 0.45 } else { -0.40 };
        let open = price;
        let close = (open + drift).max(10.0);
        let high = open.max(close) + 0.35;
        let low = (open.min(close) - 0.35).max(1.0);
        bars.push(ResearchBar::new(
            UnixMs::from_millis(start_ms + (i as u64) * 60_000),
            open,
            high,
            low,
            close,
            10.0 + (i % 7) as f64,
        ));
        price = close;
    }
    let dataset = ResearchDataset::new(instrument, exchange::Timeframe::M1, bars)
        .map_err(|err| err.to_string())?;
    let cfg = ResearchRunConfig {
        run_id: run_id.to_owned(),
        instrument,
        timeframe: exchange::Timeframe::M1,
        initial_capital: 10_000.0,
        position_notional: 1_000.0,
        costs: CostModel::new(4.0, 2.0, 1.0, 0.25).map_err(|err| err.to_string())?,
        calendar: TradingCalendar::crypto_24x7_utc(),
        holdout: HoldoutSpec {
            train_fraction: 0.6,
            purge_bars: 2,
            min_holdout_bars: 20,
        },
        seed: Some(seed),
        code_revision: CodeRevision::new("deadbeef", "0.9.0", Some(false))
            .map_err(|err| err.to_string())?,
        random_baseline_trials: baseline_trials,
        correction_method: MultipleTestCorrectionMethod::HolmBonferroni,
        alpha: 0.05,
        candidate_grid: vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 4,
            },
            StrategyParams::MomentumBreakout {
                lookback: 4,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
        ],
    };
    Ok((dataset, cfg))
}

fn build_demo_research_fixture() -> Result<
    (
        data::research::ResearchDataset,
        data::research::ResearchRunConfig,
    ),
    String,
> {
    build_research_fixture_with("demo-fixture-research", demo::demo_ticker(), 120, 42, 20)
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::layout::pane::LinkGroup;
    use data::snapshot::{DepthSyncStatus, RejectionKind};
    use exchange::adapter::Exchange;
    use exchange::unit::{Price, Qty};
    use exchange::{Ticker, UpdateCoverage, Volume};
    use std::sync::Arc;

    fn binance_btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn bybit_btc() -> TickerInfo {
        // Same ticker symbol as `binance_btc`, different venue: identity must
        // be distinguished by the full instrument id, not the ticker alone.
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BybitLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn pane_ids(dash: &Dashboard) -> Vec<pane_grid::Pane> {
        dash.panes.iter().map(|(pane, _)| *pane).collect()
    }

    /// DataSources with no venue handles spawned: fetch tasks built from it
    /// are inert closures that these tests never execute, and no network is
    /// touched. Selection/dispatch logic under test runs for real.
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

    /// Real single-pane selection dispatch (the sidebar path used with an
    /// explicit content kind): focus the pane, then `init_focused_pane`.
    fn select_pane(
        dash: &mut Dashboard,
        ds: &DataSources,
        main: window::Id,
        pane: pane_grid::Pane,
        ticker: TickerInfo,
        kind: ContentKind,
    ) {
        dash.set_focus(main, pane);
        let _ = dash.init_focused_pane(ds, main, ticker, kind);
    }

    /// Real link-group dispatch (the mini tickers list path:
    /// `Effect::SwitchTickersInGroup` -> `switch_tickers_in_group`): focus an
    /// anchor pane in the group and let the dashboard init every pane that
    /// shares its link group.
    fn select_group(
        dash: &mut Dashboard,
        ds: &DataSources,
        main: window::Id,
        anchor: pane_grid::Pane,
        ticker: TickerInfo,
    ) {
        dash.set_focus(main, anchor);
        let _ = dash.switch_tickers_in_group(ds, main, ticker);
    }

    fn pane_stream(
        dash: &Dashboard,
        main: window::Id,
        pane: pane_grid::Pane,
        pred: impl Fn(&StreamKind) -> bool,
    ) -> StreamKind {
        dash.get_pane(main, main, pane)
            .expect("pane exists")
            .streams
            .ready_iter()
            .expect("ready streams")
            .find(|stream| pred(stream))
            .copied()
            .expect("matching stream")
    }

    fn meta(
        generation: u64,
        ticker: TickerInfo,
        sequence: Option<u64>,
        prev: Option<u64>,
        coverage: UpdateCoverage,
    ) -> UpdateMeta {
        UpdateMeta::new(
            generation,
            ticker,
            UnixMs::now(),
            UnixMs::now(),
            sequence,
            prev,
            coverage,
        )
    }

    fn feed_trades(
        dash: &mut Dashboard,
        main: window::Id,
        pane: pane_grid::Pane,
        ticker: TickerInfo,
        trades: &[Trade],
        meta: UpdateMeta,
    ) {
        let stream = pane_stream(
            dash,
            main,
            pane,
            |s| matches!(s, StreamKind::Trades { ticker_info } if *ticker_info == ticker),
        );
        let _ = dash.ingest_live_trades(&stream, trades, UnixMs::now(), meta, main);
    }

    fn ui(
        dash: &Dashboard,
        main: window::Id,
        pane: pane_grid::Pane,
    ) -> Arc<data::snapshot::PaneUiSnapshot> {
        dash.get_pane(main, main, pane)
            .expect("pane exists")
            .ui_snapshot()
    }

    /// The pane's own current subscription generation: the generation its
    /// live streams are tagged with (`market_subscriptions` uses the max
    /// across owning panes, so group feeds use the dashboard counter, which
    /// equals the one common group generation after a group switch).
    fn pane_generation(dash: &Dashboard, main: window::Id, pane: pane_grid::Pane) -> u64 {
        ui(dash, main, pane).subscription_generation
    }

    fn tape_prices(dash: &Dashboard, main: window::Id, pane: pane_grid::Pane) -> Vec<Price> {
        ui(dash, main, pane)
            .tape
            .clone()
            .expect("tape snapshot")
            .rows
            .iter()
            .map(|row| row.price)
            .collect()
    }

    fn native_trade(price: f64, sell: bool) -> Trade {
        Trade::native(
            UnixMs::now(),
            sell,
            Price::from_f64(price),
            Qty::from_f64(1.0),
        )
    }

    #[test]
    fn switch_clears_tape_rejects_stale_and_gapped_and_rapid_switch_back() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (linked_a, linked_b, unlinked) = (panes[0], panes[1], panes[2]);
        for pane in [linked_a, linked_b] {
            dash.panes.get_mut(pane).unwrap().link_group = Some(LinkGroup::A);
        }

        let binance = binance_btc();
        let bybit = bybit_btc();
        // Same symbol, different venue: full instrument identity differs.
        assert_eq!(
            binance.ticker.display_symbol_and_type().0,
            bybit.ticker.display_symbol_and_type().0
        );
        assert_ne!(binance.instrument_id(), bybit.instrument_id());

        // Initial selection through the real single-pane dispatch.
        for pane in [linked_a, linked_b] {
            select_pane(
                &mut dash,
                &ds,
                main,
                pane,
                binance,
                ContentKind::TimeAndSales,
            );
        }
        let gen_a = dash.subscription_generation;
        assert!(gen_a > 1);

        // Real update path (main -> dashboard -> pane), one feed reaches
        // both linked panes. Sides are preserved separately.
        let t = UnixMs::now();
        let trades = [
            Trade::native(t, false, Price::from_f64(100.0), Qty::from_f64(1.0)),
            Trade::inferred(t, true, Price::from_f64(101.0), Qty::from_f64(2.0)),
            Trade::unknown(t, Price::from_f64(102.0), Qty::from_f64(3.0)),
        ];
        feed_trades(
            &mut dash,
            main,
            linked_a,
            binance,
            &trades,
            meta(gen_a, binance, Some(3), Some(2), UpdateCoverage::Complete),
        );
        for pane in [linked_a, linked_b] {
            let snap = ui(&dash, main, pane);
            assert_eq!(snap.selected_instrument, Some(binance.instrument_id()));
            let tape = snap.tape.clone().expect("tape snapshot");
            assert_eq!(
                tape.rows.iter().map(|r| r.price).collect::<Vec<_>>(),
                vec![
                    Price::from_f64(100.0),
                    Price::from_f64(101.0),
                    Price::from_f64(102.0)
                ]
            );
            assert_eq!(tape.sources, vec![binance.instrument_id()]);
            assert_eq!(tape.native_buy_qty, Qty::from_f64(1.0));
            assert_eq!(tape.native_sell_qty, Qty::ZERO);
            assert_eq!(tape.inferred_sell_qty, Qty::from_f64(2.0));
            assert_eq!(tape.unknown_qty, Qty::from_f64(3.0));
            assert_eq!(snap.last_source_sequence, Some(3));
            assert_eq!(snap.units, Some(binance.tick_lot_units()));
        }

        // Seed the unlinked pane on binance (real dispatch) before the group
        // switch, so the switch's generation bump can be proven not to
        // reject this pane's later, correctly-tagged updates.
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked,
            binance,
            ContentKind::TimeAndSales,
        );
        let gen_u0 = pane_generation(&dash, main, unlinked);
        feed_trades(
            &mut dash,
            main,
            unlinked,
            binance,
            &[native_trade(500.0, false)],
            meta(gen_u0, binance, Some(1), None, UpdateCoverage::Complete),
        );
        assert_eq!(
            tape_prices(&dash, main, unlinked),
            vec![Price::from_f64(500.0)]
        );

        // Switch the whole link group to the same symbol on another venue
        // through the real group dispatch (`switch_tickers_in_group`).
        select_group(&mut dash, &ds, main, linked_a, bybit);
        let gen_b = dash.subscription_generation;
        assert!(gen_b > gen_a);
        for pane in [linked_a, linked_b] {
            let snap = ui(&dash, main, pane);
            assert_eq!(snap.selected_instrument, Some(bybit.instrument_id()));
            assert!(snap.tape.clone().expect("tape").rows.is_empty());
            assert_eq!(snap.tape.clone().expect("tape").native_buy_qty, Qty::ZERO);
        }

        // The unlinked pane was not part of the switch: its generation did
        // not move, and an update tagged with its own generation is still
        // accepted even though the dashboard counter advanced past it.
        assert_eq!(pane_generation(&dash, main, unlinked), gen_u0);
        let unlinked_rejections = ui(&dash, main, unlinked).rejected_count;
        feed_trades(
            &mut dash,
            main,
            unlinked,
            binance,
            &[native_trade(501.0, false)],
            meta(gen_u0, binance, Some(2), Some(1), UpdateCoverage::Complete),
        );
        assert_eq!(
            tape_prices(&dash, main, unlinked),
            vec![Price::from_f64(500.0), Price::from_f64(501.0)]
        );
        assert_eq!(
            ui(&dash, main, unlinked).rejected_count,
            unlinked_rejections
        );

        // Old-generation update for the new instrument is visibly rejected
        // and does not mutate the tape.
        feed_trades(
            &mut dash,
            main,
            linked_a,
            bybit,
            &[native_trade(999.0, true)],
            meta(gen_a, bybit, Some(1), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, linked_a);
        assert!(snap.tape.clone().expect("tape").rows.is_empty());
        assert!(snap.rejected_count >= 1);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleGeneration)
        );

        // Current-generation update is accepted.
        feed_trades(
            &mut dash,
            main,
            linked_a,
            bybit,
            &[native_trade(200.0, false)],
            meta(gen_b, bybit, Some(1), None, UpdateCoverage::Complete),
        );
        assert_eq!(
            tape_prices(&dash, main, linked_a),
            vec![Price::from_f64(200.0)]
        );
        assert_eq!(
            tape_prices(&dash, main, linked_b),
            vec![Price::from_f64(200.0)]
        );

        // A sequence gap pauses dependent analytics; the trades themselves
        // are real executions and are still ingested.
        feed_trades(
            &mut dash,
            main,
            linked_a,
            bybit,
            &[native_trade(201.0, false)],
            meta(gen_b, bybit, Some(10), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, linked_a);
        assert!(snap.analytics_status.is_paused());
        assert!(snap.tape.clone().expect("tape").analytics_paused);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::SequenceGap)
        );
        assert_eq!(snap.coverage, Some(UpdateCoverage::Gapped));
        assert_eq!(
            tape_prices(&dash, main, linked_a),
            vec![Price::from_f64(200.0), Price::from_f64(201.0)]
        );

        // An out-of-order (duplicate/replayed) sequence is rejected visibly
        // and does not mutate the tape.
        let rejected_before = ui(&dash, main, linked_a).rejected_count;
        feed_trades(
            &mut dash,
            main,
            linked_a,
            bybit,
            &[native_trade(202.0, false)],
            meta(gen_b, bybit, Some(1), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, linked_a);
        assert!(snap.rejected_count > rejected_before);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleTimestamp)
        );
        assert_eq!(
            tape_prices(&dash, main, linked_a),
            vec![Price::from_f64(200.0), Price::from_f64(201.0)]
        );

        // The delivery chaining onto the re-anchored gapped sequence is the
        // resumption point: it is ingested and lifts the analytics pause
        // (on this non-depth pane) instead of gapping forever.
        feed_trades(
            &mut dash,
            main,
            linked_a,
            bybit,
            &[native_trade(203.0, false)],
            meta(gen_b, bybit, Some(11), Some(10), UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, linked_a);
        assert!(!snap.analytics_status.is_paused());
        assert!(!snap.tape.clone().expect("tape").analytics_paused);
        assert_eq!(
            tape_prices(&dash, main, linked_a),
            vec![
                Price::from_f64(200.0),
                Price::from_f64(201.0),
                Price::from_f64(203.0)
            ]
        );

        // Rapid switch back to binance: stale binance updates from the first
        // selection must not resurrect the old tape.
        select_group(&mut dash, &ds, main, linked_a, binance);
        let gen_a2 = dash.subscription_generation;
        assert!(gen_a2 > gen_b);
        feed_trades(
            &mut dash,
            main,
            linked_a,
            binance,
            &[native_trade(100.0, false)],
            meta(gen_a, binance, Some(4), Some(3), UpdateCoverage::Complete),
        );
        assert!(tape_prices(&dash, main, linked_a).is_empty());
        feed_trades(
            &mut dash,
            main,
            linked_a,
            binance,
            &[native_trade(300.0, false)],
            meta(gen_a2, binance, Some(1), None, UpdateCoverage::Complete),
        );
        assert_eq!(
            tape_prices(&dash, main, linked_a),
            vec![Price::from_f64(300.0)]
        );
        assert_eq!(
            tape_prices(&dash, main, linked_b),
            vec![Price::from_f64(300.0)]
        );

        // An unlinked pane switched directly (real dispatch) also drops all
        // prior state, and does not disturb the linked group's tape.
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked,
            bybit,
            ContentKind::TimeAndSales,
        );
        let gen_u = pane_generation(&dash, main, unlinked);
        feed_trades(
            &mut dash,
            main,
            unlinked,
            bybit,
            &[native_trade(400.0, false)],
            meta(gen_u, bybit, Some(1), None, UpdateCoverage::Complete),
        );
        assert_eq!(
            tape_prices(&dash, main, unlinked),
            vec![Price::from_f64(400.0)]
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked,
            binance,
            ContentKind::TimeAndSales,
        );
        let snap = ui(&dash, main, unlinked);
        assert_eq!(snap.selected_instrument, Some(binance.instrument_id()));
        assert!(snap.tape.clone().expect("tape").rows.is_empty());
        assert_eq!(
            tape_prices(&dash, main, linked_a),
            vec![Price::from_f64(300.0)]
        );
        feed_trades(
            &mut dash,
            main,
            unlinked,
            binance,
            &[native_trade(400.0, false)],
            meta(gen_u, binance, Some(2), Some(1), UpdateCoverage::Complete),
        );
        assert!(tape_prices(&dash, main, unlinked).is_empty());
        assert_eq!(
            ui(&dash, main, unlinked)
                .last_rejection
                .as_ref()
                .map(|r| r.kind),
            Some(RejectionKind::StaleGeneration)
        );
    }

    #[test]
    fn recovery_linked_switch_uses_one_common_generation() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (chart, ladder, tape, unlinked) = (panes[0], panes[1], panes[2], panes[3]);
        for pane in [chart, ladder, tape] {
            dash.panes.get_mut(pane).unwrap().link_group = Some(LinkGroup::A);
        }
        let binance = binance_btc();
        let bybit = bybit_btc();

        // Linked chart/ladder/tape start on binance through separate
        // single-pane selections, so their prior generations differ.
        select_pane(
            &mut dash,
            &ds,
            main,
            chart,
            binance,
            ContentKind::CandlestickChart,
        );
        select_pane(&mut dash, &ds, main, ladder, binance, ContentKind::Ladder);
        select_pane(
            &mut dash,
            &ds,
            main,
            tape,
            binance,
            ContentKind::TimeAndSales,
        );
        let prior_generations =
            [chart, ladder, tape].map(|pane| pane_generation(&dash, main, pane));
        assert_ne!(prior_generations[0], prior_generations[1]);
        assert_ne!(prior_generations[1], prior_generations[2]);
        assert_ne!(prior_generations[0], prior_generations[2]);

        // The independent unlinked pane is already on bybit, the group's
        // post-switch instrument, at its own earlier generation. Its trades
        // stream is therefore shared with the linked group after the switch.
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked,
            bybit,
            ContentKind::TimeAndSales,
        );
        let gen_u0 = pane_generation(&dash, main, unlinked);
        feed_trades(
            &mut dash,
            main,
            unlinked,
            bybit,
            &[native_trade(500.0, false)],
            meta(gen_u0, bybit, Some(1), None, UpdateCoverage::Complete),
        );
        assert_eq!(
            tape_prices(&dash, main, unlinked),
            vec![Price::from_f64(500.0)]
        );

        // One production link-group switch (`SwitchTickersInGroup` ->
        // `switch_tickers_in_group`) is one logical switch: every pane in
        // the group must carry the same generation, above every prior
        // generation and above the unlinked pane's unchanged generation.
        select_group(&mut dash, &ds, main, chart, bybit);
        let common = dash.subscription_generation;
        let linked_generations =
            [chart, ladder, tape].map(|pane| pane_generation(&dash, main, pane));
        assert_eq!(linked_generations, [common, common, common]);
        assert!(
            linked_generations
                .iter()
                .all(|g| *g > gen_u0 && prior_generations.iter().all(|prior| g > prior))
        );
        assert_eq!(pane_generation(&dash, main, unlinked), gen_u0);

        // The post-switch trades stream is shared between the linked tape
        // and the independent unlinked pane.
        let shared_stream = |pane| {
            pane_stream(
                &dash,
                main,
                pane,
                |s| matches!(s, StreamKind::Trades { ticker_info } if *ticker_info == bybit),
            )
        };
        assert_eq!(shared_stream(tape), shared_stream(unlinked));

        // The switch cleared each content kind's prior state.
        assert!(tape_prices(&dash, main, tape).is_empty());
        let ladder_snap = ui(&dash, main, ladder).ladder.clone().expect("ladder");
        assert_eq!(ladder_snap.instrument, bybit.instrument_id());
        assert!(ladder_snap.bids.is_empty() && ladder_snap.asks.is_empty());
        assert_eq!(
            ui(&dash, main, ladder).depth_sync,
            DepthSyncStatus::ResyncingFromSnapshot
        );
        let chart_snap = ui(&dash, main, chart)
            .chart
            .clone()
            .expect("chart snapshot");
        assert_eq!(chart_snap.base_instrument, bybit.instrument_id());
        assert_eq!(chart_snap.latest_price, None);
        assert_eq!(chart_snap.bar_count, 0);

        // Every differing prior generation is stale for the switched group
        // (and, being below the unlinked pane's generation too, for it):
        // none of those deliveries mutate any pane.
        for (idx, prior) in prior_generations.iter().enumerate() {
            feed_trades(
                &mut dash,
                main,
                tape,
                bybit,
                &[native_trade(900.0 + idx as f64, true)],
                meta(*prior, bybit, Some(1), None, UpdateCoverage::Complete),
            );
            for pane in [chart, ladder, tape] {
                assert_eq!(
                    ui(&dash, main, pane)
                        .last_rejection
                        .as_ref()
                        .map(|r| r.kind),
                    Some(RejectionKind::StaleGeneration)
                );
            }
            assert!(tape_prices(&dash, main, tape).is_empty());
            assert_eq!(
                tape_prices(&dash, main, unlinked),
                vec![Price::from_f64(500.0)]
            );
        }

        // Valid delivery on the shared stream carries the common generation
        // (the maximum generation among its owners, as tagged by
        // `market_subscriptions`): linked panes take it as their first
        // post-switch trade, the unlinked pane takes it as the contiguous
        // next trade on its own chain. No pane rejects it.
        let rejected_before =
            [chart, ladder, tape, unlinked].map(|pane| ui(&dash, main, pane).rejected_count);
        feed_trades(
            &mut dash,
            main,
            tape,
            bybit,
            &[native_trade(200.0, false)],
            meta(common, bybit, Some(2), Some(1), UpdateCoverage::Complete),
        );
        assert_eq!(tape_prices(&dash, main, tape), vec![Price::from_f64(200.0)]);
        assert_eq!(
            tape_prices(&dash, main, unlinked),
            vec![Price::from_f64(500.0), Price::from_f64(200.0)]
        );
        for (idx, pane) in [chart, ladder, tape, unlinked].into_iter().enumerate() {
            assert_eq!(ui(&dash, main, pane).rejected_count, rejected_before[idx]);
        }
        let ladder_snap = ui(&dash, main, ladder).ladder.clone().expect("ladder");
        assert_eq!(
            ladder_snap
                .trade_bins
                .get(&Price::from_f64(200.0))
                .map(|bin| bin.native_buy),
            Some(Qty::from_f64(1.0))
        );

        // A sequence gap on the shared trade stream pauses the linked tape
        // (and the depth-backed ladder) while the trade itself is kept.
        feed_trades(
            &mut dash,
            main,
            tape,
            bybit,
            &[native_trade(201.0, false)],
            meta(common, bybit, Some(10), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, tape);
        assert!(snap.analytics_status.is_paused());
        assert!(snap.tape.clone().expect("tape").analytics_paused);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::SequenceGap)
        );
        assert_eq!(
            tape_prices(&dash, main, tape),
            vec![Price::from_f64(200.0), Price::from_f64(201.0)]
        );
        assert!(ui(&dash, main, ladder).analytics_status.is_paused());

        // The delivery chaining onto the re-anchored gapped sequence is the
        // resumption point for the tape panes (linked and unlinked alike);
        // the depth-backed ladder stays paused until its depth resyncs.
        feed_trades(
            &mut dash,
            main,
            tape,
            bybit,
            &[native_trade(203.0, false)],
            meta(common, bybit, Some(11), Some(10), UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, tape);
        assert!(!snap.analytics_status.is_paused());
        assert!(!snap.tape.clone().expect("tape").analytics_paused);
        assert_eq!(
            tape_prices(&dash, main, tape),
            vec![
                Price::from_f64(200.0),
                Price::from_f64(201.0),
                Price::from_f64(203.0)
            ]
        );
        assert_eq!(
            tape_prices(&dash, main, unlinked),
            vec![
                Price::from_f64(500.0),
                Price::from_f64(200.0),
                Price::from_f64(201.0),
                Price::from_f64(203.0)
            ]
        );
        assert!(!ui(&dash, main, unlinked).analytics_status.is_paused());
        assert!(ui(&dash, main, ladder).analytics_status.is_paused());

        // Incremental depth is still rejected while the ladder awaits a
        // snapshot; the snapshot then resyncs the book and lifts the pause.
        feed_depth(
            &mut dash,
            main,
            ladder,
            bybit,
            &depth(77.0, 79.0),
            meta(common, bybit, Some(12), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, ladder);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::AwaitingSnapshot)
        );
        assert!(snap.ladder.clone().expect("ladder").bids.is_empty());
        assert!(snap.analytics_status.is_paused());

        feed_depth(
            &mut dash,
            main,
            ladder,
            bybit,
            &depth(190.0, 192.0),
            meta(common, bybit, Some(13), None, UpdateCoverage::Snapshot),
        );
        let snap = ui(&dash, main, ladder);
        assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
        assert!(!snap.analytics_status.is_paused());
        let ladder_snap = snap.ladder.clone().expect("ladder");
        assert!(ladder_snap.bids.contains_key(&Price::from_f64(190.0)));
        assert!(ladder_snap.asks.contains_key(&Price::from_f64(192.0)));

        // Chart recovery on its own kline chain at the common generation:
        // accept, gap-pause without moving the price, then resume on the
        // delivery chaining onto the re-anchored gapped sequence.
        let kline_stream = pane_stream(&dash, main, chart, |s| {
            matches!(s, StreamKind::Kline { .. })
        });
        let kline = Kline {
            time: UnixMs::now(),
            open: Price::from_f64(209.0),
            high: Price::from_f64(211.0),
            low: Price::from_f64(208.0),
            close: Price::from_f64(210.0),
            volume: Volume::TotalOnly(Qty::from_f64(10.0)),
        };
        let _ = dash.ingest_live_kline(
            &kline_stream,
            &kline,
            meta(common, bybit, Some(1), None, UpdateCoverage::Complete),
            main,
        );
        dash.panes
            .get_mut(chart)
            .unwrap()
            .invalidate(Instant::now());
        let snap = ui(&dash, main, chart);
        assert!(!snap.analytics_status.is_paused());
        assert_eq!(
            snap.chart.clone().expect("chart snapshot").latest_price,
            Some(Price::from_f64(210.0))
        );

        let gapped = Kline {
            close: Price::from_f64(211.5),
            ..kline
        };
        let _ = dash.ingest_live_kline(
            &kline_stream,
            &gapped,
            meta(common, bybit, Some(5), None, UpdateCoverage::Complete),
            main,
        );
        dash.panes
            .get_mut(chart)
            .unwrap()
            .invalidate(Instant::now());
        let snap = ui(&dash, main, chart);
        assert!(snap.analytics_status.is_paused());
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::SequenceGap)
        );
        assert_eq!(
            snap.chart.clone().expect("chart snapshot").latest_price,
            Some(Price::from_f64(210.0))
        );

        let resumed = Kline {
            close: Price::from_f64(212.0),
            ..kline
        };
        let _ = dash.ingest_live_kline(
            &kline_stream,
            &resumed,
            meta(common, bybit, Some(6), Some(5), UpdateCoverage::Complete),
            main,
        );
        dash.panes
            .get_mut(chart)
            .unwrap()
            .invalidate(Instant::now());
        let snap = ui(&dash, main, chart);
        assert!(!snap.analytics_status.is_paused());
        assert_eq!(
            snap.chart.clone().expect("chart snapshot").latest_price,
            Some(Price::from_f64(212.0))
        );

        // Independent delivery stayed independent throughout: the unlinked
        // pane kept its own generation and its own accepted tape.
        assert_eq!(pane_generation(&dash, main, unlinked), gen_u0);
        assert_eq!(
            [chart, ladder, tape].map(|pane| pane_generation(&dash, main, pane)),
            [common, common, common]
        );
    }

    fn depth(bid: f64, ask: f64) -> Depth {
        Depth {
            bids: [(Price::from_f64(bid), Qty::from_f64(1.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(ask), Qty::from_f64(1.0))]
                .into_iter()
                .collect(),
        }
    }

    fn feed_depth(
        dash: &mut Dashboard,
        main: window::Id,
        pane: pane_grid::Pane,
        ticker: TickerInfo,
        depth: &Depth,
        meta: UpdateMeta,
    ) {
        let stream = pane_stream(
            dash,
            main,
            pane,
            |s| matches!(s, StreamKind::Depth { ticker_info, .. } if *ticker_info == ticker),
        );
        let _ = dash.ingest_live_depth(&stream, UnixMs::now(), Arc::new(depth.clone()), meta, main);
    }

    #[test]
    fn ladder_switch_clears_depth_and_requires_snapshot_resync() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();
        let bybit = bybit_btc();

        select_pane(&mut dash, &ds, main, pane, binance, ContentKind::Ladder);
        let gen0 = pane_generation(&dash, main, pane);

        // Incremental depth before any snapshot is rejected.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth(99.0, 101.0),
            meta(gen0, binance, Some(1), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::ResyncingFromSnapshot);
        assert!(snap.ladder.clone().expect("ladder").bids.is_empty());

        // Snapshot resyncs depth.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth(99.0, 101.0),
            meta(gen0, binance, Some(10), None, UpdateCoverage::Snapshot),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
        let ladder = snap.ladder.clone().expect("ladder");
        assert_eq!(ladder.instrument, binance.instrument_id());
        assert!(ladder.bids.contains_key(&Price::from_f64(99.0)));

        // Switching instrument clears the book and requires a new snapshot.
        select_pane(&mut dash, &ds, main, pane, bybit, ContentKind::Ladder);
        let gen2 = pane_generation(&dash, main, pane);
        let snap = ui(&dash, main, pane);
        let ladder = snap.ladder.clone().expect("ladder");
        assert_eq!(ladder.instrument, bybit.instrument_id());
        assert!(ladder.bids.is_empty() && ladder.asks.is_empty());
        assert_eq!(snap.depth_sync, DepthSyncStatus::ResyncingFromSnapshot);

        feed_depth(
            &mut dash,
            main,
            pane,
            bybit,
            &depth(88.0, 90.0),
            meta(gen2, bybit, Some(11), Some(10), UpdateCoverage::Complete),
        );
        assert!(
            ui(&dash, main, pane)
                .ladder
                .clone()
                .expect("ladder")
                .bids
                .is_empty()
        );

        feed_depth(
            &mut dash,
            main,
            pane,
            bybit,
            &depth(77.0, 79.0),
            meta(gen2, bybit, Some(12), None, UpdateCoverage::Snapshot),
        );
        let ladder = ui(&dash, main, pane).ladder.clone().expect("ladder");
        assert!(ladder.bids.contains_key(&Price::from_f64(77.0)));
        assert!(!ladder.bids.contains_key(&Price::from_f64(99.0)));
    }

    #[test]
    fn ladder_book_changes_suspend_on_sequence_loss_and_resync_from_snapshot() {
        use data::panel::ladder::{BookChangeStatus, InferredBookChange};

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();

        select_pane(&mut dash, &ds, main, pane, binance, ContentKind::Ladder);
        let gen0 = pane_generation(&dash, main, pane);

        let depth_levels = |bids: &[(f64, f64)], asks: &[(f64, f64)]| Depth {
            bids: bids
                .iter()
                .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
                .collect(),
            asks: asks
                .iter()
                .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
                .collect(),
        };

        // 1. Initial snapshot establishes synced baseline with no cross-gap diff.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth_levels(&[(100.0, 5.0)], &[(101.0, 4.0)]),
            meta(gen0, binance, Some(10), None, UpdateCoverage::Snapshot),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
        let ladder = snap.ladder.clone().expect("ladder");
        assert_eq!(ladder.book_change_status, BookChangeStatus::Active);
        assert!(ladder.bid_book_changes.is_empty());
        assert!(ladder.ask_book_changes.is_empty());

        // 2. Recorded contiguous depth sequence produces inferred level changes.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth_levels(&[(100.0, 8.0), (99.0, 2.0)], &[(101.0, 2.5)]),
            meta(gen0, binance, Some(11), Some(10), UpdateCoverage::Complete),
        );
        let ladder = ui(&dash, main, pane).ladder.clone().expect("ladder");
        assert_eq!(ladder.book_change_status, BookChangeStatus::Active);
        assert_eq!(
            ladder.bid_book_changes.get(&Price::from_f64(100.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(5.0),
                new_qty: Qty::from_f64(8.0),
                delta_units: Qty::from_f64(3.0).units,
            })
        );
        assert_eq!(
            ladder.bid_book_changes.get(&Price::from_f64(99.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::ZERO,
                new_qty: Qty::from_f64(2.0),
                delta_units: Qty::from_f64(2.0).units,
            })
        );
        assert_eq!(
            ladder.ask_book_changes.get(&Price::from_f64(101.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(4.0),
                new_qty: Qty::from_f64(2.5),
                delta_units: -Qty::from_f64(1.5).units,
            })
        );

        // 3. Dropped sequence (seq 12 missing, seq 13 with prev 12 arrives) visibly
        // suspends inferred book-change derivation and clears derived changes.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth_levels(&[(100.0, 11.0)], &[(101.0, 6.0)]),
            meta(gen0, binance, Some(13), Some(12), UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::ResyncingFromSnapshot);
        assert!(snap.analytics_status.is_paused());
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::SequenceGap)
        );
        let ladder = snap.ladder.clone().expect("ladder");
        assert_eq!(ladder.book_change_status, BookChangeStatus::Suspended);
        assert!(ladder.analytics_paused);
        assert!(!ladder.depth_synced);
        assert!(ladder.bid_book_changes.is_empty());
        assert!(ladder.ask_book_changes.is_empty());
        let notice = match &dash.get_pane(main, main, pane).unwrap().content {
            pane::Content::Ladder(Some(panel)) => panel.book_change_notice(),
            _ => None,
        };
        assert!(notice.is_some_and(|n| n.to_ascii_lowercase().contains("suspended")));

        // 4. Subsequent incremental depth across the gap must NOT resume derivation.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth_levels(&[(100.0, 14.0)], &[(101.0, 7.0)]),
            meta(gen0, binance, Some(14), Some(13), UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::AwaitingSnapshot)
        );
        let ladder = snap.ladder.clone().expect("ladder");
        assert_eq!(ladder.book_change_status, BookChangeStatus::Suspended);
        assert!(ladder.bid_book_changes.is_empty());
        assert!(ladder.ask_book_changes.is_empty());

        // 5. Fresh snapshot resyncs the book without diffing across the gap.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth_levels(&[(100.0, 20.0)], &[(101.0, 9.0)]),
            meta(gen0, binance, Some(20), None, UpdateCoverage::Snapshot),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
        assert!(!snap.analytics_status.is_paused());
        let ladder = snap.ladder.clone().expect("ladder");
        assert_eq!(ladder.book_change_status, BookChangeStatus::Active);
        assert!(ladder.depth_synced);
        assert!(ladder.bid_book_changes.is_empty());
        assert!(ladder.ask_book_changes.is_empty());

        // 6. Contiguous update after snapshot resync derives changes relative to snapshot.
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth_levels(&[(100.0, 17.0)], &[(101.0, 11.5)]),
            meta(gen0, binance, Some(21), Some(20), UpdateCoverage::Complete),
        );
        let ladder = ui(&dash, main, pane).ladder.clone().expect("ladder");
        assert_eq!(ladder.book_change_status, BookChangeStatus::Active);
        assert_eq!(
            ladder.bid_book_changes.get(&Price::from_f64(100.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(20.0),
                new_qty: Qty::from_f64(17.0),
                delta_units: -Qty::from_f64(3.0).units,
            })
        );
        assert_eq!(
            ladder.ask_book_changes.get(&Price::from_f64(101.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(9.0),
                new_qty: Qty::from_f64(11.5),
                delta_units: Qty::from_f64(2.5).units,
            })
        );
    }

    #[test]
    fn ladder_visual_config_min_trade_qty_filters_snapshot_end_to_end() {
        use data::layout::pane::VisualConfig;
        use data::panel::ladder::Config as LadderConfig;
        use std::collections::BTreeMap;

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let pane = panes[0];
        let other_ladder = panes[1];
        let binance = binance_btc();

        select_pane(&mut dash, &ds, main, pane, binance, ContentKind::Ladder);
        select_pane(
            &mut dash,
            &ds,
            main,
            other_ladder,
            binance,
            ContentKind::Ladder,
        );
        let gen0 = pane_generation(&dash, main, pane);
        let gen_other = pane_generation(&dash, main, other_ladder);

        let snap_depth = Depth {
            bids: BTreeMap::from([(Price::from_f64(100.0), Qty::from_f64(5.0))]),
            asks: BTreeMap::from([(Price::from_f64(101.0), Qty::from_f64(4.0))]),
        };
        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &snap_depth,
            meta(gen0, binance, Some(10), None, UpdateCoverage::Snapshot),
        );
        feed_depth(
            &mut dash,
            main,
            other_ladder,
            binance,
            &snap_depth,
            meta(gen_other, binance, Some(10), None, UpdateCoverage::Snapshot),
        );

        let trades = [
            Trade::native(
                UnixMs::from_millis(100),
                false,
                Price::from_f64(100.0),
                Qty::from_f64(2.0),
            ),
            Trade::native(
                UnixMs::from_millis(101),
                false,
                Price::from_f64(100.0),
                Qty::from_f64(10.0),
            ),
            Trade::native(
                UnixMs::from_millis(102),
                true,
                Price::from_f64(101.0),
                Qty::from_f64(3.0),
            ),
        ];
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &trades,
            meta(gen0, binance, Some(1), None, UpdateCoverage::Complete),
        );
        feed_trades(
            &mut dash,
            main,
            other_ladder,
            binance,
            &trades,
            meta(gen_other, binance, Some(1), None, UpdateCoverage::Complete),
        );

        let p100 = Price::from_f64(100.0);
        let p101 = Price::from_f64(101.0);
        let before = ui(&dash, main, pane).ladder.clone().expect("ladder");
        assert_eq!(before.trade_bins[&p100].total_buy(), Qty::from_f64(12.0));
        assert_eq!(before.trade_bins[&p101].total_sell(), Qty::from_f64(3.0));

        // Emit VisualConfigChanged (the exact message emitted by ladder_cfg_view).
        let cfg = LadderConfig {
            min_trade_qty: Qty::from_f64(10.0),
            ..LadderConfig::default()
        };
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::VisualConfigChanged(pane, VisualConfig::Ladder(cfg), false),
            ),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );

        let after = ui(&dash, main, pane).ladder.clone().expect("ladder");
        assert_eq!(after.trade_bins[&p100].total_buy(), Qty::from_f64(10.0));
        assert!(
            !after.trade_bins.contains_key(&p101),
            "sub-threshold print at 101 must be excluded from snapshot trade_bins"
        );
        assert_eq!(
            dash.panes
                .get(pane)
                .and_then(|s| s.settings.visual_config.as_ref())
                .and_then(VisualConfig::ladder),
            Some(cfg)
        );
        // Unsynced change leaves other ladder pane unfiltered.
        let other_before = ui(&dash, main, other_ladder).ladder.clone().expect("other");
        assert_eq!(
            other_before.trade_bins[&p100].total_buy(),
            Qty::from_f64(12.0)
        );

        // Sync-all updates all ladder panes and refreshes their snapshots.
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::VisualConfigChanged(pane, VisualConfig::Ladder(cfg), true),
            ),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        let other_after = ui(&dash, main, other_ladder).ladder.clone().expect("other");
        assert_eq!(
            other_after.trade_bins[&p100].total_buy(),
            Qty::from_f64(10.0)
        );
        assert!(!other_after.trade_bins.contains_key(&p101));
    }

    #[test]
    fn trade_batches_report_whether_a_pane_accepted_them() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();
        let bybit = bybit_btc();
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );

        select_pane(
            &mut dash,
            &ds,
            main,
            pane,
            binance,
            ContentKind::TimeAndSales,
        );
        let gen0 = pane_generation(&dash, main, pane);
        select_pane(&mut dash, &ds, main, pane, bybit, ContentKind::TimeAndSales);
        let gen1 = pane_generation(&dash, main, pane);
        assert!(gen1 > gen0);
        let stream = pane_stream(
            &dash,
            main,
            pane,
            |s| matches!(s, StreamKind::Trades { ticker_info } if *ticker_info == bybit),
        );
        let trades = [native_trade(100.0, false)];

        // A batch from the previous generation is rejected and reports so.
        let (accepted, _) = dash.ingest_live_trades_with_status(
            &stream,
            &trades,
            UnixMs::now(),
            meta(gen0, bybit, Some(1), None, UpdateCoverage::Complete),
            main,
        );
        assert!(!accepted);

        // The current generation is accepted.
        let (accepted, _) = dash.ingest_live_trades_with_status(
            &stream,
            &trades,
            UnixMs::now(),
            meta(gen1, bybit, Some(1), None, UpdateCoverage::Complete),
            main,
        );
        assert!(accepted);

        // An empty batch does not panic. The pane still takes it in order, so
        // `accepted` is not asserted here.
        let _ = dash.ingest_live_trades_with_status(
            &stream,
            &[],
            UnixMs::now(),
            meta(gen1, bybit, Some(2), Some(1), UpdateCoverage::Complete),
            main,
        );

        // A stream no pane shows is not accepted.
        let unshown = StreamKind::Trades { ticker_info: eth };
        let (accepted, _) = dash.ingest_live_trades_with_status(
            &unshown,
            &trades,
            UnixMs::now(),
            meta(gen1, eth, Some(1), None, UpdateCoverage::Complete),
            main,
        );
        assert!(!accepted);
    }

    #[test]
    fn kline_switch_clears_chart_and_rejects_old_generation() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();
        let bybit = bybit_btc();

        select_pane(
            &mut dash,
            &ds,
            main,
            pane,
            binance,
            ContentKind::CandlestickChart,
        );
        let gen0 = pane_generation(&dash, main, pane);
        let stream = pane_stream(&dash, main, pane, |s| matches!(s, StreamKind::Kline { .. }));
        let kline = Kline {
            time: UnixMs::now(),
            open: Price::from_f64(100.0),
            high: Price::from_f64(101.0),
            low: Price::from_f64(99.0),
            close: Price::from_f64(100.5),
            volume: Volume::TotalOnly(Qty::from_f64(10.0)),
        };
        let _ = dash.ingest_live_kline(
            &stream,
            &kline,
            meta(gen0, binance, Some(1), None, UpdateCoverage::Complete),
            main,
        );
        dash.panes.get_mut(pane).unwrap().invalidate(Instant::now());
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.last_source_sequence, Some(1));
        let chart = snap.chart.clone().expect("chart snapshot");
        assert_eq!(chart.base_instrument, binance.instrument_id());
        assert_eq!(chart.latest_price, Some(Price::from_f64(100.5)));

        // A jump gap (seq 1 -> 5 with no prev chaining) is rejected and
        // pauses analytics; the chart price does not move.
        let gapped = Kline {
            close: Price::from_f64(101.5),
            ..kline
        };
        let _ = dash.ingest_live_kline(
            &stream,
            &gapped,
            meta(gen0, binance, Some(5), None, UpdateCoverage::Complete),
            main,
        );
        dash.panes.get_mut(pane).unwrap().invalidate(Instant::now());
        let snap = ui(&dash, main, pane);
        assert!(snap.analytics_status.is_paused());
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::SequenceGap)
        );
        assert_eq!(
            snap.chart.clone().expect("chart snapshot").latest_price,
            Some(Price::from_f64(100.5))
        );

        // Out-of-order replay against the re-anchored sequence is rejected.
        let replay = Kline {
            close: Price::from_f64(102.0),
            ..kline
        };
        let _ = dash.ingest_live_kline(
            &stream,
            &replay,
            meta(gen0, binance, Some(2), Some(1), UpdateCoverage::Complete),
            main,
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleTimestamp)
        );

        // The delivery chaining onto the gapped sequence resumes ingestion
        // and lifts the pause.
        let resumed = Kline {
            close: Price::from_f64(103.0),
            ..kline
        };
        let _ = dash.ingest_live_kline(
            &stream,
            &resumed,
            meta(gen0, binance, Some(6), Some(5), UpdateCoverage::Complete),
            main,
        );
        dash.panes.get_mut(pane).unwrap().invalidate(Instant::now());
        let snap = ui(&dash, main, pane);
        assert!(!snap.analytics_status.is_paused());
        assert_eq!(
            snap.chart.clone().expect("chart snapshot").latest_price,
            Some(Price::from_f64(103.0))
        );

        select_pane(
            &mut dash,
            &ds,
            main,
            pane,
            bybit,
            ContentKind::CandlestickChart,
        );
        let snap = ui(&dash, main, pane);
        let chart = snap.chart.clone().expect("chart snapshot");
        assert_eq!(chart.base_instrument, bybit.instrument_id());
        assert_eq!(chart.latest_price, None);
        assert_eq!(chart.bar_count, 0);

        // Old-generation kline for the new instrument does not mutate it.
        let stream = pane_stream(&dash, main, pane, |s| matches!(s, StreamKind::Kline { .. }));
        let rejected_before = ui(&dash, main, pane).rejected_count;
        let _ = dash.ingest_live_kline(
            &stream,
            &kline,
            meta(gen0, bybit, Some(2), Some(1), UpdateCoverage::Complete),
            main,
        );
        let snap = ui(&dash, main, pane);
        assert!(snap.rejected_count > rejected_before);
        assert_eq!(
            snap.last_rejection.as_ref().map(|r| r.kind),
            Some(RejectionKind::StaleGeneration)
        );
        let chart = snap.chart.clone().expect("chart snapshot");
        assert_eq!(chart.latest_price, None);
        assert_eq!(chart.bar_count, 0);
    }

    #[test]
    fn supported_instruments_distinguish_venue_market_and_contract() {
        let catalog = Dashboard::supported_public_instruments();
        assert!(!catalog.is_empty());
        let binance_btc = catalog
            .iter()
            .find(|i| i.instrument_id() == binance_btc().instrument_id())
            .expect("binance BTCUSDT supported");
        let bybit_btc = catalog
            .iter()
            .find(|i| i.instrument_id() == bybit_btc().instrument_id())
            .expect("bybit BTCUSDT supported");
        assert_ne!(binance_btc.instrument_id(), bybit_btc.instrument_id());
        assert_ne!(
            binance_btc.instrument_id().venue,
            bybit_btc.instrument_id().venue
        );

        let publics = exchange::supported_public_instrument_catalog();
        assert!(publics.iter().all(|p| p.id == p.info.instrument_id()));
        assert!(publics.iter().any(|p| p.info.contract_size.is_some()));
    }

    #[test]
    fn demo_feeds_production_update_path_and_is_labelled_demo() {
        let anchor_ms = UnixMs::now().floor_to(exchange::Timeframe::M5).as_u64();
        let mut dash = Dashboard::demo_with_anchor(anchor_ms);
        let main = window::Id::unique();
        assert!(!dash.is_orderflow_preset());
        assert!(dash.is_demo_active());
        assert!(dash.streams.combined_used().next().is_none());

        let summary = dash.status_row_summary(main);
        assert_eq!(summary.feed_source, demo::FeedSource::Demo);
        assert!(summary.source.contains("DEMO"));
        assert!(!summary.source.to_ascii_uppercase().contains("LIVE"));

        // Distinct labels exist for DEMO, replay, paper, and live in both
        // status row and panes.
        let status_labels = [
            demo::FeedSource::Demo.status_label(),
            demo::FeedSource::Replay.status_label(),
            demo::FeedSource::Paper.status_label(),
            demo::FeedSource::Live { connected: true }.status_label(),
            demo::FeedSource::Live { connected: false }.status_label(),
        ];
        assert_eq!(
            status_labels
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            5
        );
        let pane_labels = [
            demo::FeedSource::Demo.pane_badge_label(),
            demo::FeedSource::Replay.pane_badge_label(),
            demo::FeedSource::Paper.pane_badge_label(),
            demo::FeedSource::Live { connected: true }.pane_badge_label(),
            demo::FeedSource::Live { connected: false }.pane_badge_label(),
        ];
        assert_eq!(
            pane_labels
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            5
        );

        // Step the offline DEMO through the production update path (fetch
        // dispatch + ingest_live_kline / ingest_live_depth / ingest_live_trades).
        dash.step_demo(main, Instant::now());
        dash.step_demo(main, Instant::now());

        let mut saw_footprint = false;
        let mut saw_ladder = false;
        let mut saw_tape = false;
        let mut saw_scanner = false;

        for (pane, state) in dash.panes.iter() {
            assert_eq!(state.feed_source(), demo::FeedSource::Demo);
            assert_eq!(state.source_badge_label(), Some("DEMO"));
            assert!(!state.feed_source().is_live_mode());

            let snap = ui(&dash, main, *pane);
            match snap.content_kind {
                ContentKind::CandlestickChart => {
                    let chart = snap.chart.as_ref().expect("footprint chart snapshot");
                    assert!(chart.bar_count > 0, "footprint bars must be populated");
                    assert!(
                        chart.raw_trade_count > 0,
                        "footprint trades must be populated"
                    );
                    assert!(
                        chart.native_buy_qty + chart.native_sell_qty > Qty::ZERO,
                        "footprint bid/ask clusters must be populated"
                    );
                    assert!(chart.latest_price.is_some());
                    saw_footprint = true;
                }
                ContentKind::Ladder => {
                    assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
                    let ladder = snap.ladder.as_ref().expect("ladder snapshot");
                    assert!(!ladder.bids.is_empty(), "ladder bids must be populated");
                    assert!(!ladder.asks.is_empty(), "ladder asks must be populated");
                    assert!(
                        !ladder.trade_bins.is_empty(),
                        "ladder trade bins must be populated"
                    );
                    saw_ladder = true;
                }
                ContentKind::TimeAndSales => {
                    let tape = snap.tape.as_ref().expect("tape snapshot");
                    assert!(!tape.rows.is_empty(), "tape rows must be populated");
                    assert!(tape.native_buy_qty + tape.native_sell_qty > Qty::ZERO);
                    saw_tape = true;
                }
                ContentKind::Scanner => {
                    assert!(
                        matches!(state.content, pane::Content::Scanner(Some(_))),
                        "DEMO scanner pane must be initialized"
                    );
                    saw_scanner = true;
                }
                other => panic!("unexpected pane kind in DEMO preset: {other:?}"),
            }
        }

        assert!(saw_footprint && saw_ladder && saw_tape && saw_scanner);
        assert!(dash.streams.combined_used().next().is_none());
        assert!(!dash.satisfies_public_feed_acceptance(main));

        // Deterministic output check: a second DEMO dashboard with the same
        // anchor produces identical prices and trade rows.
        let mut dash2 = Dashboard::demo_with_anchor(anchor_ms);
        dash2.step_demo(main, Instant::now());
        dash2.step_demo(main, Instant::now());
        let tape1 = dash
            .panes
            .iter()
            .find_map(|(id, s)| {
                (s.content.kind() == ContentKind::TimeAndSales)
                    .then(|| tape_prices(&dash, main, *id))
            })
            .expect("tape 1");
        let tape2 = dash2
            .panes
            .iter()
            .find_map(|(id, s)| {
                (s.content.kind() == ContentKind::TimeAndSales)
                    .then(|| tape_prices(&dash2, main, *id))
            })
            .expect("tape 2");
        assert_eq!(tape1, tape2);
    }

    #[test]
    fn demo_scanner_pane_seeds_ranked_zone_through_dashboard_demo() {
        // Through the real `Dashboard::demo()` entry (preset ->
        // `demo_with_anchor` -> one `step_demo`): the Demo workspace
        // must contain a Scanner pane, the demo klines must reach it
        // through its normal ingest, and its rendered view must show a
        // ranked row whose distance/freshness/flow contributions are
        // visible numbers summing to the total.
        // A fixed time: demo prices follow the clock, and not every time
        // of day has an order block.
        const ANCHOR_MS: u64 = 1_767_225_600_000 + 12 * 3_600_000;
        let mut dash = Dashboard::demo_with_anchor(ANCHOR_MS);
        dash.step_demo(window::Id::unique(), Instant::now());
        let (_, state) = dash
            .panes
            .iter()
            .find(|(_, state)| state.content.kind() == ContentKind::Scanner)
            .expect("DEMO workspace must contain a Scanner pane");
        assert_eq!(state.feed_source(), demo::FeedSource::Demo);
        let pane::Content::Scanner(Some(panel)) = &state.content else {
            panic!("DEMO scanner pane must be initialized");
        };

        // Klines were fed: the historical seeding batch completed for
        // the demo ticker at the scanner timeframe, and it is watched.
        assert!(
            panel.is_seeded(demo::demo_ticker(), exchange::Timeframe::M5),
            "demo klines must have been ingested by the DEMO scanner pane"
        );
        assert!(panel.watchlist().contains(&demo::demo_ticker()));

        // Zones seeded by the production scan over those klines.
        assert!(
            !panel.zones().is_empty(),
            "demo scanner must seed >=1 zone, got {:?}",
            panel.zones()
        );
        let rows = panel.cached_ranked_rows();
        assert!(!rows.is_empty(), "demo scanner must land ranked rows");
        let row = &rows[0];
        assert_eq!(
            row.distance_contribution.map(|points| {
                points
                    + row.freshness_contribution.expect("freshness contribution")
                    + row.flow_contribution.expect("flow contribution")
            }),
            Some(row.total),
            "contributions must sum visibly to the total: {row:?}"
        );
        assert!(!row.total_is_partial, "demo row must be complete: {row:?}");
        assert_eq!(row.coverage, Some(UpdateCoverage::Complete));
        assert!(
            row.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("order-block")),
            "demo row reason must name the detected block: {row:?}"
        );

        let lines = panel.render_lines(UnixMs::now().as_u64());
        let rendered = lines.join("\n");
        assert!(!rendered.contains("No seeded zones yet"), "{rendered}");
        assert!(rendered.contains("#1 "), "{rendered}");
        // Every contribution number is visible in the rendered line.
        for points in [
            row.distance_contribution.expect("distance points"),
            row.freshness_contribution.expect("freshness points"),
            row.flow_contribution.expect("flow points"),
        ] {
            assert!(
                rendered.contains(&format!("({points:+})")),
                "contribution {points:+} must be visible: {rendered}"
            );
        }
        assert!(
            rendered.contains(&format!("= total {}", row.total)),
            "{rendered}"
        );
        assert!(rendered.contains("dist "), "{rendered}");
        assert!(rendered.contains("fresh "), "{rendered}");
        assert!(rendered.contains("flow "), "{rendered}");
        // Coverage/reason are real values, never blank-as-zero.
        assert!(rendered.contains("coverage Complete"), "{rendered}");
        assert!(rendered.contains("reason order-block"), "{rendered}");
        assert!(!rendered.contains("coverage 0"), "{rendered}");
        assert!(!rendered.contains("reason 0"), "{rendered}");
        assert!(!rendered.contains("coverage — missing"), "{rendered}");
        assert!(!rendered.contains("reason — missing"), "{rendered}");

        // Ranked row renders above the seeded-zones section.
        let ranked_at = lines.iter().position(|line| line.contains("#1 ")).unwrap();
        let seeded_header_at = lines
            .iter()
            .position(|line| line == "Seeded zones")
            .unwrap();
        let zone_at = lines
            .iter()
            .position(|line| line.starts_with(&panel.zones()[0].id))
            .unwrap();
        assert!(
            ranked_at < seeded_header_at && seeded_header_at < zone_at,
            "{lines:?}"
        );
    }

    #[test]
    fn demo_scanner_without_klines_shows_explicit_empty_state() {
        // Negative: a Demo workspace whose scanner received no klines
        // (constructed, never stepped) must show its explicit empty
        // state, not fabricated ranked rows.
        let dash = Dashboard::demo_with_anchor(1_700_000_000_000);
        let (_, state) = dash
            .panes
            .iter()
            .find(|(_, state)| state.content.kind() == ContentKind::Scanner)
            .expect("DEMO workspace must contain a Scanner pane");
        let pane::Content::Scanner(Some(panel)) = &state.content else {
            panic!("DEMO scanner pane must be initialized");
        };
        assert!(panel.zones().is_empty());
        assert!(panel.cached_ranked_rows().is_empty());
        assert!(!panel.is_seeded(demo::demo_ticker(), exchange::Timeframe::M5));

        let lines = panel.render_lines(UnixMs::now().as_u64());
        let rendered = lines.join("\n");
        assert!(rendered.contains("No seeded zones yet"), "{rendered}");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("= total") || line.contains("partial total")),
            "no klines must not fabricate a ranked total: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.starts_with('#')),
            "no klines must not fabricate ranked rows: {lines:?}"
        );
    }

    #[test]
    fn demo_never_substitutes_for_disconnected_live() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (demo_pane, live_ladder, live_tape) = (panes[0], panes[1], panes[2]);
        let btc = demo::demo_ticker();

        // Pane 0 is DEMO on BTCUSDT; Panes 1 & 2 are disconnected LIVE on the SAME ticker.
        dash.set_pane_source(main, demo_pane, demo::FeedSource::Demo, Some(btc));
        if let Some(state) = dash.panes.get_mut(demo_pane) {
            let generation = state.subscription_generation.max(1);
            state.set_content_and_streams_for_source(
                vec![btc],
                ContentKind::TimeAndSales,
                generation,
                demo::FeedSource::Demo,
            );
        }
        select_pane(&mut dash, &ds, main, live_ladder, btc, ContentKind::Ladder);
        select_pane(
            &mut dash,
            &ds,
            main,
            live_tape,
            btc,
            ContentKind::TimeAndSales,
        );

        assert_eq!(
            dash.get_pane(main, main, live_ladder)
                .unwrap()
                .feed_source(),
            demo::FeedSource::Live { connected: false }
        );
        assert_eq!(
            dash.get_pane(main, main, live_tape)
                .unwrap()
                .source_badge_label(),
            Some("DISCONNECTED")
        );

        // Focus disconnected live pane and check status row.
        dash.set_focus(main, live_tape);
        let summary = dash.status_row_summary(main);
        assert!(summary.source.contains("DISCONNECTED"));
        assert!(!summary.source.contains("DEMO"));

        // Stepping demo and ticking must NEVER populate disconnected live panes.
        // A 250 ms slot can hold no trades, so the DEMO takes a few steps to print some.
        for _ in 0..8 {
            dash.step_demo(main, Instant::now());
        }
        let _ = dash.tick(Instant::now(), &ds, main);

        assert!(!tape_prices(&dash, main, demo_pane).is_empty());
        assert!(tape_prices(&dash, main, live_tape).is_empty());
        let ladder_snap = ui(&dash, main, live_ladder).ladder.clone().expect("ladder");
        assert!(ladder_snap.bids.is_empty() && ladder_snap.asks.is_empty());
        assert_eq!(
            ui(&dash, main, live_ladder).depth_sync,
            DepthSyncStatus::ResyncingFromSnapshot
        );
        assert_eq!(
            dash.get_pane(main, main, live_tape).unwrap().feed_source(),
            demo::FeedSource::Live { connected: false }
        );
        assert!(!dash.satisfies_public_feed_acceptance(main));

        // Even a standalone live workspace must fail acceptance when disconnected,
        // pass only once real live data arrives, and fail again if disconnected.
        let mut live_only = Dashboard::blank();
        let lp = pane_ids(&live_only)[0];
        select_pane(
            &mut live_only,
            &ds,
            main,
            lp,
            btc,
            ContentKind::TimeAndSales,
        );
        assert!(!live_only.satisfies_public_feed_acceptance(main));

        let generation = pane_generation(&live_only, main, lp);
        feed_trades(
            &mut live_only,
            main,
            lp,
            btc,
            &[native_trade(64000.0, false)],
            meta(generation, btc, Some(1), None, UpdateCoverage::Complete),
        );
        assert_eq!(
            live_only.get_pane(main, main, lp).unwrap().feed_source(),
            demo::FeedSource::Live { connected: true }
        );
        assert!(live_only.satisfies_public_feed_acceptance(main));

        let trades = StreamKind::Trades { ticker_info: btc };
        let retired = StreamKind::Trades {
            ticker_info: TickerInfo::new(
                Ticker::new("ETHUSDT", Exchange::BinanceLinear),
                0.01,
                0.001,
                None,
            ),
        };
        assert_ne!(trades, retired);
        live_only.mark_live_disconnected(main, Some(&[trades, retired]), generation);
        live_only.mark_live_disconnected(main, Some(&[trades]), generation.saturating_sub(1));
        assert!(live_only.satisfies_public_feed_acceptance(main));
        live_only.mark_live_disconnected(main, Some(&[trades]), generation);

        assert_eq!(
            live_only.get_pane(main, main, lp).unwrap().feed_source(),
            demo::FeedSource::Live { connected: false }
        );
        assert!(!live_only.satisfies_public_feed_acceptance(main));
    }

    /// Dashboard with one BTC time-and-sales pane on a live account, a
    /// resting-capable quote at 104/105 and a working limit buy at 100.
    fn live_paper_tape() -> (Dashboard, window::Id, pane_grid::Pane, TickerInfo) {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let btc = binance_btc();
        select_pane(&mut dash, &ds, main, pane, btc, ContentKind::TimeAndSales);
        dash.init_paper_session(
            data::paper::PaperConfig::new(100_000_000, 5).expect("config"),
            UnixMs::new(1_000),
        )
        .expect("init");
        dash.use_live_account_for_tests();
        dash.paper
            .on_market_quote(paper_quote(btc, 1_000, 104.0, 105.0), None, None)
            .expect("quote");
        dash.paper.set_ticket_ticker(Some(btc));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_price_input("100".to_string());
        dash.paper.set_side(data::paper::PaperOrderSide::Buy);
        dash.paper.set_kind(orders::TicketOrderKind::Limit);
        dash.submit_paper_ticket().expect("resting limit");
        (dash, main, pane, btc)
    }

    fn paper_quote(
        ticker: TickerInfo,
        at: u64,
        bid: f64,
        ask: f64,
    ) -> data::paper::PaperMarketQuote {
        data::paper::PaperMarketQuote::mid_or_mark(
            ticker.instrument_id(),
            UnixMs::new(at),
            Price::from_f64(bid),
            Price::from_f64(ask),
        )
    }

    fn timed_meta(
        generation: u64,
        ticker: TickerInfo,
        at: u64,
        coverage: UpdateCoverage,
    ) -> UpdateMeta {
        UpdateMeta::new(
            generation,
            ticker,
            UnixMs::new(at),
            UnixMs::new(at),
            None,
            None,
            coverage,
        )
    }

    fn timed_trade(price: f64, at: u64) -> Trade {
        Trade::native(
            UnixMs::new(at),
            false,
            Price::from_f64(price),
            Qty::from_f64(1.0),
        )
    }

    #[test]
    fn live_trade_gap_blocks_fills_until_the_trades_return() {
        let (mut dash, main, pane, btc) = live_paper_tape();
        let instrument = btc.instrument_id();
        let t = dash.paper.engine().expect("engine").clock().as_u64();
        let stream = pane_stream(&dash, main, pane, |s| {
            matches!(s, StreamKind::Trades { .. })
        });
        let generation = pane_generation(&dash, main, pane);
        let frozen = |dash: &Dashboard| {
            dash.paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&instrument)
        };

        let _ = dash.ingest_live_trades(
            &stream,
            &[timed_trade(105.0, t + 100)],
            UnixMs::new(t + 100),
            timed_meta(generation, btc, t + 100, UpdateCoverage::Complete),
            main,
        );
        assert!(!frozen(&dash));

        dash.mark_live_disconnected(main, Some(&[stream]), generation);
        assert!(frozen(&dash));
        assert!(dash.paper_feed_is_down(instrument));
        // The quote falls through the limit during the outage: no fill.
        assert_eq!(
            dash.paper
                .on_market_quote(paper_quote(btc, t + 500, 99.0, 99.5), None, None),
            Ok(0)
        );

        let _ = dash.ingest_live_trades(
            &stream,
            &[timed_trade(105.0, t + 1_000)],
            UnixMs::new(t + 1_000),
            timed_meta(generation, btc, t + 1_000, UpdateCoverage::Complete),
            main,
        );
        assert!(!frozen(&dash));
        assert_eq!(
            dash.paper
                .on_market_quote(paper_quote(btc, t + 1_100, 99.0, 99.5), None, None),
            Ok(1)
        );
    }

    #[test]
    fn feed_gap_refuses_market_tickets_and_keeps_limits() {
        let (mut dash, main, pane, btc) = live_paper_tape();
        let generation = pane_generation(&dash, main, pane);
        let stream = pane_stream(&dash, main, pane, |s| {
            matches!(s, StreamKind::Trades { .. })
        });
        dash.mark_live_disconnected(main, Some(&[stream]), generation);

        dash.paper.set_kind(orders::TicketOrderKind::Market);
        assert_eq!(
            dash.submit_paper_ticket(),
            Err("price feed is down; try again when it is back".to_string())
        );
        dash.paper.set_kind(orders::TicketOrderKind::Limit);
        assert!(dash.submit_paper_ticket().is_ok());
        assert!(dash.paper_feed_is_down(btc.instrument_id()));
    }

    #[test]
    fn depth_gap_freezes_the_instrument_until_a_snapshot() {
        let (mut dash, main, _pane, btc) = live_paper_tape();
        let ladder = pane_ids(&dash)[1];
        select_pane(
            &mut dash,
            &data_sources(),
            main,
            ladder,
            btc,
            ContentKind::Ladder,
        );
        let generation = pane_generation(&dash, main, ladder);
        let t = dash.paper.engine().expect("engine").clock().as_u64();
        let frozen = |dash: &Dashboard| {
            dash.paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        };
        let send = |dash: &mut Dashboard, at: u64, coverage| {
            let depth = depth(104.0, 105.0);
            let meta = timed_meta(generation, btc, t + at, coverage);
            feed_depth(dash, main, ladder, btc, &depth, meta);
        };

        send(&mut dash, 100, UpdateCoverage::Snapshot);
        assert!(!frozen(&dash));
        send(&mut dash, 200, UpdateCoverage::Gapped);
        assert!(frozen(&dash));
        // Trades that still arrive don't repair the book.
        let trades = StreamKind::Trades { ticker_info: btc };
        let _ = dash.ingest_live_trades(
            &trades,
            &[timed_trade(104.0, t + 250)],
            UnixMs::new(t + 250),
            timed_meta(generation, btc, t + 250, UpdateCoverage::Complete),
            main,
        );
        assert!(frozen(&dash));
        send(&mut dash, 300, UpdateCoverage::Snapshot);
        assert!(!frozen(&dash));
    }

    #[test]
    fn candle_book_gap_stops_and_lifts_the_paper_feed_like_a_ladder() {
        let (mut dash, main, _pane, btc) = live_paper_tape();
        let chart = pane_ids(&dash)[1];
        select_pane(
            &mut dash,
            &data_sources(),
            main,
            chart,
            btc,
            ContentKind::CandlestickChart,
        );
        dash.get_mut_pane(main, main, chart)
            .expect("chart pane")
            .enable_liquidity_study_for_tests();
        let generation = pane_generation(&dash, main, chart);
        let t = dash.paper.engine().expect("engine").clock().as_u64();
        let frozen = |dash: &Dashboard| {
            dash.paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        };
        let send = |dash: &mut Dashboard, at: u64, coverage| {
            let depth = depth(104.0, 105.0);
            let meta = timed_meta(generation, btc, t + at, coverage);
            feed_depth(dash, main, chart, btc, &depth, meta);
        };

        send(&mut dash, 100, UpdateCoverage::Snapshot);
        assert!(!frozen(&dash));
        send(&mut dash, 200, UpdateCoverage::Gapped);
        assert!(frozen(&dash));
        // Incremental books wait for a snapshot; the snapshot lifts the stop.
        send(&mut dash, 250, UpdateCoverage::Complete);
        assert!(frozen(&dash));
        send(&mut dash, 300, UpdateCoverage::Snapshot);
        assert!(!frozen(&dash));
    }

    #[test]
    fn demo_candle_chart_with_only_the_liquidity_study_records_columns() {
        let mut dash = Dashboard::blank();
        dash.demo = demo::DemoPipeline::new_with_anchor(1_700_000_040_000);
        let main = window::Id::unique();
        let chart = pane_ids(&dash)[0];
        let generation = dash.next_subscription_generation(0);
        dash.get_mut_pane(main, main, chart)
            .expect("chart pane")
            .set_content_and_streams_for_source(
                vec![demo::demo_ticker()],
                ContentKind::CandlestickChart,
                generation,
                demo::FeedSource::Demo,
            );
        dash.get_mut_pane(main, main, chart)
            .expect("chart pane")
            .enable_liquidity_study_for_tests();

        for _ in 0..6 {
            dash.step_demo(main, Instant::now());
        }

        let state = dash.get_pane(main, main, chart).expect("chart pane");
        assert!(state.feed_source().is_demo());
        let columns = state
            .content
            .liquidity_column_count()
            .expect("candle chart with a liquidity layer");
        assert!(columns >= 1, "columns {columns}");
    }

    #[test]
    fn gap_on_every_live_stream_freezes_every_instrument() {
        let (mut dash, main, _pane, btc) = live_paper_tape();
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let eth_pane = pane_ids(&dash)[1];
        select_pane(
            &mut dash,
            &data_sources(),
            main,
            eth_pane,
            eth,
            ContentKind::TimeAndSales,
        );
        let generation = pane_generation(&dash, main, eth_pane);

        dash.mark_live_disconnected(main, None, generation);
        let engine = dash.paper.engine().expect("engine");
        assert!(engine.is_fills_frozen(&btc.instrument_id()));
        assert!(engine.is_fills_frozen(&eth.instrument_id()));
    }

    #[test]
    fn stale_disconnect_and_practice_account_stay_unfrozen() {
        let (mut dash, main, pane, _btc) = live_paper_tape();
        let generation = pane_generation(&dash, main, pane);
        let stream = pane_stream(&dash, main, pane, |s| {
            matches!(s, StreamKind::Trades { .. })
        });
        dash.mark_live_disconnected(main, Some(&[stream]), generation.saturating_sub(1));
        assert!(dash.paper_feed_down.is_empty());

        // A practice account (replay or demo) never takes the live feed's gaps.
        let (mut practice, main, pane, btc) = live_paper_tape();
        practice.paper = orders::PaperSession::default();
        practice
            .init_paper_session(
                data::paper::PaperConfig::new(100_000_000, 5).expect("config"),
                UnixMs::new(1_000),
            )
            .expect("init");
        let generation = pane_generation(&practice, main, pane);
        practice.mark_live_disconnected(main, None, generation);
        assert!(
            !practice
                .paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        );
    }

    #[test]
    fn switching_the_broken_pane_unfreezes_its_instrument() {
        let (mut dash, main, pane, btc) = live_paper_tape();
        let generation = pane_generation(&dash, main, pane);
        let stream = pane_stream(&dash, main, pane, |s| {
            matches!(s, StreamKind::Trades { .. })
        });
        dash.mark_live_disconnected(main, Some(&[stream]), generation);
        assert!(
            dash.paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        );

        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        select_pane(
            &mut dash,
            &data_sources(),
            main,
            pane,
            eth,
            ContentKind::TimeAndSales,
        );
        assert!(dash.paper_feed_down.is_empty());
        assert!(
            !dash
                .paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        );
    }

    #[test]
    fn gapped_trade_batch_with_trades_does_not_leave_the_account_frozen() {
        let (mut dash, main, pane, btc) = live_paper_tape();
        let t = dash.paper.engine().expect("engine").clock().as_u64();
        let stream = pane_stream(&dash, main, pane, |s| {
            matches!(s, StreamKind::Trades { .. })
        });
        let generation = pane_generation(&dash, main, pane);
        let _ = dash.ingest_live_trades(
            &stream,
            &[timed_trade(104.0, t + 200)],
            UnixMs::new(t + 200),
            timed_meta(generation, btc, t + 200, UpdateCoverage::Gapped),
            main,
        );
        assert!(dash.paper_feed_down.is_empty());
        assert!(
            !dash
                .paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        );

        // An empty gapped batch keeps the instrument frozen until data returns.
        let _ = dash.ingest_live_trades(
            &stream,
            &[],
            UnixMs::new(t + 300),
            timed_meta(generation, btc, t + 300, UpdateCoverage::Gapped),
            main,
        );
        assert!(
            dash.paper
                .engine()
                .expect("engine")
                .is_fills_frozen(&btc.instrument_id())
        );
    }

    fn scanner_highlight_of(
        dash: &Dashboard,
        main: window::Id,
        pane: pane_grid::Pane,
    ) -> Option<crate::screen::dashboard::pane::ZoneHighlight> {
        let state = dash.get_pane(main, main, pane)?;
        let pane::Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            return None;
        };
        chart.scanner_zone_highlight().cloned()
    }

    /// Blank dashboard with a scanner linked (group A) to a BTC
    /// chart, an unlinked (group B) BTC chart, one seeded BTC zone
    /// ("mid", 120..130) and one seeded ETH zone ("eth-zone") in
    /// the scanner. Returns selections for both zones and the mid
    /// highlight; nothing is selected yet.
    fn setup_scanner_with_btc_and_eth_zones(
        dash: &mut Dashboard,
        ds: &DataSources,
        main: window::Id,
    ) -> (
        pane_grid::Pane,
        pane_grid::Pane,
        pane_grid::Pane,
        crate::screen::dashboard::pane::ZoneSelection,
        crate::screen::dashboard::pane::ZoneSelection,
        crate::screen::dashboard::pane::ZoneHighlight,
    ) {
        use crate::screen::dashboard::pane::{SeededZone, ZoneSelection};

        let panes = pane_ids(dash);
        let (scanner_pane, linked_chart, other_chart) = (panes[0], panes[1], panes[2]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(other_chart).unwrap().link_group = Some(LinkGroup::B);

        let btc = binance_btc();
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        select_pane(dash, ds, main, scanner_pane, btc, ContentKind::Scanner);
        select_pane(
            dash,
            ds,
            main,
            linked_chart,
            btc,
            ContentKind::CandlestickChart,
        );
        select_pane(
            dash,
            ds,
            main,
            other_chart,
            btc,
            ContentKind::CandlestickChart,
        );

        let scored = |id: &str, info: TickerInfo, lower: f64, upper: f64, price: f64| {
            let mut zone = SeededZone::new(
                id,
                info,
                exchange::Timeframe::M5,
                Price::from_f64(lower),
                Price::from_f64(upper),
            );
            zone.last_price = Some(Price::from_f64(price));
            zone.last_seen_ms = Some(UnixMs::new(9_000));
            zone.observed_flow_units = Some(100_000);
            zone
        };
        let (mid_selection, eth_selection) = {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.add_ticker(eth).unwrap();
            panel
                .seed_zone(scored("mid", btc, 120.0, 130.0, 131.0))
                .unwrap();
            panel
                .seed_zone(scored("eth-zone", eth, 100.0, 110.0, 105.0))
                .unwrap();
            panel.pump_until_idle();
            let mid = panel
                .cached_ranked_rows()
                .iter()
                .find(|row| row.zone_id == "mid")
                .map(ZoneSelection::from_row)
                .expect("mid zone ranked");
            let eth_zone = panel
                .cached_ranked_rows()
                .iter()
                .find(|row| row.zone_id == "eth-zone")
                .map(ZoneSelection::from_row)
                .expect("eth zone ranked");
            (mid, eth_zone)
        };
        let expected = crate::screen::dashboard::pane::ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: btc.instrument_id(),
            timeframe: exchange::Timeframe::M5,
            lower: Price::from_f64(120.0),
            upper: Price::from_f64(130.0),
        };
        (
            scanner_pane,
            linked_chart,
            other_chart,
            mid_selection,
            eth_selection,
            expected,
        )
    }

    fn dispatch_scanner_row_selection(
        dash: &mut Dashboard,
        ds: &DataSources,
        main: window::Id,
        scanner_pane: pane_grid::Pane,
        selection: crate::screen::dashboard::pane::ZoneSelection,
    ) {
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::PaneEvent(
                    scanner_pane,
                    pane::Event::ScannerInteraction(
                        crate::screen::dashboard::pane::ScannerMessage::RowSelected(selection),
                    ),
                ),
            ),
            &Window::new(main),
            ds,
            &SharedChartResources::default(),
        );
    }

    fn paper_fill_highlight_of(
        dash: &Dashboard,
        main: window::Id,
        pane: pane_grid::Pane,
    ) -> Option<crate::screen::dashboard::pane::PaperFillHighlight> {
        let state = dash.get_pane(main, main, pane)?;
        let pane::Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            return None;
        };
        chart.paper_fill_highlight().cloned()
    }

    fn dispatch_paper_fill_selection(
        dash: &mut Dashboard,
        ds: &DataSources,
        main: window::Id,
        selection: orders::FillSelection,
    ) {
        let _ = dash.update(
            Message::PaperJournalFillSelected(selection),
            &Window::new(main),
            ds,
            &SharedChartResources::default(),
        );
    }

    fn clear_chart_highlights(dash: &mut Dashboard, main: window::Id, pane_id: pane_grid::Pane) {
        let state = dash.get_pane(main, main, pane_id).expect("pane exists");
        assert!(matches!(
            state.content,
            pane::Content::Kline { chart: Some(_), .. }
        ));
        let state = dash.get_mut_pane(main, main, pane_id).expect("pane exists");
        if let pane::Content::Kline {
            chart: Some(chart), ..
        } = &mut state.content
        {
            chart.set_scanner_zone_highlight(None);
            chart.set_paper_fill_highlight(None);
        }
    }

    #[test]
    fn m53_journal_click_highlights_linked_chart_zone_and_paper_fill() {
        use data::paper::{PaperConfig, PaperMarketQuote, PaperOrderSide};
        use exchange::unit::Price as PaperPrice;

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let btc = binance_btc();
        let (scanner_pane, linked_chart, other_chart, mid_selection, _eth, expected) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);
        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, mid_selection);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );

        // Clear the chart highlight so only the journal click can restore it.
        clear_chart_highlights(&mut dash, main, linked_chart);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);

        let t1 = UnixMs::new(1_700_000_060_000);
        dash.init_paper_session(
            PaperConfig::new(100_000_000, 5).expect("config"),
            UnixMs::new(1_700_000_000_000),
        )
        .expect("init paper");
        dash.paper
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    btc.instrument_id(),
                    t1,
                    PaperPrice::from_f64(121.0),
                    PaperPrice::from_f64(123.0),
                ),
                None,
                None,
            )
            .expect("quote");
        dash.paper.set_ticket_ticker(Some(btc));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(orders::TicketOrderKind::Market);
        let order_id = dash.submit_paper_ticket().expect("submit ticket");

        let rows = dash.paper.journal_rows().expect("journal");
        assert_eq!(rows.len(), 1);
        let selection = rows[0].selection;
        assert_eq!(selection.order_id, order_id);
        // Ledger markers (OrderSubmitted + FillEntry) reached the linked chart.
        let linked_state = dash.get_pane(main, main, linked_chart).expect("linked");
        if let pane::Content::Kline {
            chart: Some(chart), ..
        } = &linked_state.content
        {
            let markers = chart.paper_chart_markers();
            assert_eq!(markers.len(), 2);
            assert_eq!(
                markers[0].kind,
                data::paper::PaperMarkerKind::OrderSubmitted
            );
            assert_eq!(markers[0].order_id, selection.order_id);
            assert_eq!(markers[1].kind, data::paper::PaperMarkerKind::FillEntry);
            assert_eq!(markers[1].ledger_event_index, selection.ledger_event_index);
            assert_eq!(markers[1].fill_id, Some(selection.fill_id));
        } else {
            panic!("linked chart expected");
        }

        dispatch_paper_fill_selection(&mut dash, &ds, main, selection);

        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone()),
            "journal click must highlight the originating scanner zone on the linked chart"
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, other_chart),
            None,
            "the unlinked chart must never gain the fill's zone highlight"
        );
        assert_eq!(
            paper_fill_highlight_of(&dash, main, other_chart),
            None,
            "the unlinked chart must never gain the fill highlight"
        );
        let fill_highlight =
            paper_fill_highlight_of(&dash, main, linked_chart).expect("fill highlighted");
        assert_eq!(
            fill_highlight.ledger_event_index,
            selection.ledger_event_index
        );
        assert_eq!(fill_highlight.fill_id, selection.fill_id);
        assert_eq!(fill_highlight.order_id, selection.order_id);
        assert_eq!(fill_highlight.ledger_time, t1);
        assert_eq!(fill_highlight.fill_price, PaperPrice::from_f64(123.0));
        assert_eq!(dash.paper.selected_fill(), Some(selection));

        // Wrong fill identity: nothing is highlighted or reselected.
        clear_chart_highlights(&mut dash, main, linked_chart);
        let mut wrong = selection;
        wrong.fill_id += 999;
        dispatch_paper_fill_selection(&mut dash, &ds, main, wrong);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);
        assert_eq!(paper_fill_highlight_of(&dash, main, linked_chart), None);
        assert_eq!(dash.paper.selected_fill(), Some(selection));
        assert!(dash.paper.error().is_some());
    }

    #[test]
    fn m53_journal_click_seeks_replay_to_fill_timestamp_and_highlights_zone() {
        use crate::screen::dashboard::pane::{SeededZone, ZoneSelection};
        use data::paper::{PaperConfig, PaperOrderSide};
        use exchange::unit::Price as PaperPrice;

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let ticker = demo::demo_ticker();
        let panes = pane_ids(&dash);
        let (scanner_pane, linked_chart, other_chart) = (panes[0], panes[1], panes[2]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(other_chart).unwrap().link_group = Some(LinkGroup::B);
        select_pane(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            ticker,
            ContentKind::Scanner,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            linked_chart,
            ticker,
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            other_chart,
            ticker,
            ContentKind::CandlestickChart,
        );

        let selection = {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            let mut zone = SeededZone::new(
                "replay-zone",
                ticker,
                exchange::Timeframe::M5,
                PaperPrice::from_f64(64_000.0),
                PaperPrice::from_f64(64_010.0),
            );
            zone.last_price = Some(PaperPrice::from_f64(64_002.0));
            zone.last_seen_ms = Some(UnixMs::new(9_000));
            zone.observed_flow_units = Some(100_000);
            panel.seed_zone(zone).unwrap();
            panel.pump_until_idle();
            ZoneSelection::from_row(
                panel
                    .cached_ranked_rows()
                    .iter()
                    .find(|row| row.zone_id == "replay-zone")
                    .expect("zone ranked"),
            )
        };
        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, selection.clone());

        dash.set_focus(main, linked_chart);
        dash.load_demo_replay_fixture(main).expect("load replay");
        assert!(dash.replay_is_active());
        let fill_time = dash.replay_session().clock().expect("replay clock");
        assert_eq!(fill_time, UnixMs::new(1_700_000_100_000));

        dash.init_paper_session(PaperConfig::new(100_000_000, 5).expect("config"), fill_time)
            .expect("init paper at replay clock");
        let snapshot = dash
            .replay_session()
            .snapshot()
            .expect("replay snapshot")
            .clone();
        dash.sync_paper_from_replay_snapshot(&snapshot);

        dash.paper.set_ticket_ticker(Some(ticker));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(orders::TicketOrderKind::Market);
        dash.submit_paper_ticket()
            .expect("market buy at replay clock");

        let rows = dash.paper.journal_rows().expect("journal");
        assert_eq!(
            rows.len(),
            1,
            "replay-synced market order must fill: {:?}",
            dash.paper.error()
        );
        let selection = rows[0].selection;
        assert_eq!(rows[0].timestamp, fill_time);
        let link = dash.paper.fill_link(selection).expect("fill link");
        assert_eq!(link.replay_time, Some(fill_time));
        assert_eq!(
            link.scanner
                .as_ref()
                .expect("scanner link")
                .selection()
                .zone_id,
            "replay-zone"
        );

        // Advance replay well past the fill, then clear chart highlights
        // so only the journal click can restore them at the fill time.
        let later = UnixMs::new(1_700_000_220_000);
        dash.replay_seek(later);
        assert_eq!(dash.replay_session().clock(), Some(later));
        clear_chart_highlights(&mut dash, main, linked_chart);

        dispatch_paper_fill_selection(&mut dash, &ds, main, selection);

        assert_eq!(
            dash.replay_session().clock(),
            Some(fill_time),
            "journal click must seek replay to the fill's exact timestamp, not the later clock"
        );
        let highlight = scanner_highlight_of(&dash, main, linked_chart).expect("zone highlighted");
        assert_eq!(highlight.zone_id, "replay-zone");
        assert_eq!(highlight.lower, PaperPrice::from_f64(64_000.0));
        assert_eq!(highlight.upper, PaperPrice::from_f64(64_010.0));
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        let fill_highlight =
            paper_fill_highlight_of(&dash, main, linked_chart).expect("fill highlighted");
        assert_eq!(fill_highlight.replay_target(), fill_time);
        assert_eq!(fill_highlight.ledger_time, fill_time);
        assert_eq!(paper_fill_highlight_of(&dash, main, other_chart), None);

        // The rewound replay sync must not have rewritten the ledger:
        // the fill (and its position) is still exactly as journalled.
        let rows_after = dash.paper.journal_rows().expect("journal after seek-back");
        assert_eq!(rows_after, rows);
        let positions = dash.paper.positions().expect("positions");
        assert_eq!(positions.len(), 1);
        assert!(positions[0].signed_qty_units > 0);
    }

    #[test]
    fn m53_unlinked_scanner_never_captures_provenance_or_highlights_charts() {
        use data::paper::{PaperConfig, PaperMarketQuote, PaperOrderSide};
        use exchange::unit::Price as PaperPrice;

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let btc = binance_btc();
        let (scanner_pane, linked_chart, other_chart, mid_selection, _eth, expected) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);
        // Unlink the scanner: its selections have no link group.
        dash.panes.get_mut(scanner_pane).unwrap().link_group = None;
        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, mid_selection);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        assert_eq!(
            dash.paper_scanner_snapshot(btc.instrument_id()),
            None,
            "unlinked scanner must not produce a paper scanner snapshot"
        );

        let t0 = 1_700_000_000_000;
        let t1 = t0 + 60_000;
        dash.init_paper_session(
            PaperConfig::new(100_000_000, 5).expect("config"),
            UnixMs::new(t0),
        )
        .expect("init paper");
        dash.paper
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    btc.instrument_id(),
                    UnixMs::new(t1),
                    PaperPrice::from_f64(121.0),
                    PaperPrice::from_f64(123.0),
                ),
                None,
                None,
            )
            .expect("quote");
        dash.paper.set_ticket_ticker(Some(btc));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(orders::TicketOrderKind::Market);
        dash.submit_paper_ticket().expect("submit ticket");

        let rows = dash.paper.journal_rows().expect("journal");
        assert_eq!(rows.len(), 1);
        let selection = rows[0].selection;
        let link = dash.paper.fill_link(selection).expect("fill link");
        assert_eq!(
            link.scanner, None,
            "fill must not capture provenance from an unlinked scanner"
        );

        dispatch_paper_fill_selection(&mut dash, &ds, main, selection);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "unlinked scanner zone must never highlight LinkGroup::A chart"
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, other_chart),
            None,
            "unlinked scanner zone must never highlight LinkGroup::B chart"
        );

        // Even if a FillLink directly carried an unlinked scanner snapshot
        // (`link_group == None`), clicking that fill must never treat
        // LinkGroup::A/B charts as in scope for zone or fill highlights.
        clear_chart_highlights(&mut dash, main, linked_chart);
        clear_chart_highlights(&mut dash, main, other_chart);
        dash.paper.set_fill_link_scanner_for_test(
            selection,
            Some(orders::ScannerSnapshot::from_highlight(expected)),
        );
        dispatch_paper_fill_selection(&mut dash, &ds, main, selection);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        assert_eq!(paper_fill_highlight_of(&dash, main, linked_chart), None);
        assert_eq!(paper_fill_highlight_of(&dash, main, other_chart), None);
    }

    #[test]
    fn m53_working_order_fill_during_quote_seeding_preserves_scanner_provenance() {
        use crate::screen::dashboard::pane::{SeededZone, ZoneSelection};
        use data::paper::{PaperConfig, PaperMarketQuote, PaperOrderSide};
        use exchange::unit::Price as PaperPrice;

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let btc = binance_btc();
        let (scanner_pane, linked_chart, other_chart, mid_selection, _eth, _expected) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);
        let fill_zone_selection = {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            let mut zone = SeededZone::new(
                "at-fill",
                btc,
                exchange::Timeframe::M5,
                PaperPrice::from_f64(122.0),
                PaperPrice::from_f64(126.0),
            );
            zone.last_price = Some(PaperPrice::from_f64(124.0));
            zone.last_seen_ms = Some(UnixMs::new(9_500));
            zone.observed_flow_units = Some(150_000);
            panel.seed_zone(zone).unwrap();
            panel.pump_until_idle();
            ZoneSelection::from_row(
                panel
                    .cached_ranked_rows()
                    .iter()
                    .find(|row| row.zone_id == "at-fill")
                    .expect("at-fill zone ranked"),
            )
        };
        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, mid_selection);

        let t0 = 1_700_000_000_000;
        let step = exchange::Timeframe::M5.to_milliseconds();
        let t1 = t0 + step;
        let t2 = t0 + 2 * step;
        let t3 = t0 + 3 * step;
        dash.init_paper_session(
            PaperConfig::new(100_000_000, 5).expect("config"),
            UnixMs::new(t0),
        )
        .expect("init paper");
        dash.paper
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    btc.instrument_id(),
                    UnixMs::new(t1),
                    PaperPrice::from_f64(134.0),
                    PaperPrice::from_f64(135.0),
                ),
                None,
                None,
            )
            .expect("initial quote");

        // Submit a resting limit buy at 125.0 (below current 134/135 market).
        dash.paper.set_ticket_ticker(Some(btc));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_price_input("125.0".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(orders::TicketOrderKind::Limit);
        let working_order_id = dash.submit_paper_ticket().expect("limit rests");
        assert_eq!(dash.paper.working_orders().expect("working").len(), 1);
        assert!(dash.paper.journal_rows().expect("journal").is_empty());

        // Select the fill-time scanner zone and push a chart bar at t2
        // whose close (124.0) crosses the resting 125.0 limit buy.
        dispatch_scanner_row_selection(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            fill_zone_selection.clone(),
        );
        let stream = pane_stream(
            &dash,
            main,
            linked_chart,
            |s| matches!(s, StreamKind::Kline { ticker_info, .. } if *ticker_info == btc),
        );
        let generation = pane_generation(&dash, main, linked_chart);
        let bar_t2 = Kline::new(
            UnixMs::new(t2),
            133.0,
            133.5,
            123.5,
            124.0,
            // Live volume is quote value by default: about 10 coins.
            Volume::TotalOnly(Qty::from_f64(1_200.0)),
            btc.min_ticksize,
        );
        let _ = dash.ingest_live_kline(
            &stream,
            &bar_t2,
            meta(generation, btc, Some(1), None, UpdateCoverage::Complete)
                .with_arrival_time(UnixMs::new(t2)),
            main,
        );

        // Submitting a new market ticket outside replay seeds the quote
        // from `linked_chart`, which fills the resting limit order. That
        // fill must retain the fill-time scanner provenance (`at-fill`),
        // not `None`.
        clear_chart_highlights(&mut dash, main, linked_chart);
        dash.paper.set_qty_input("0.25".to_string());
        dash.paper.set_kind(orders::TicketOrderKind::Market);
        let market_order_id = dash.submit_paper_ticket().expect("market buy fills");
        assert!(dash.paper.working_orders().expect("working").is_empty());

        let rows = dash
            .paper
            .journal_rows()
            .expect("journal after quote seeding");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].selection.order_id, working_order_id);
        assert_eq!(rows[0].timestamp, UnixMs::new(t2));
        assert_eq!(rows[1].selection.order_id, market_order_id);

        let working_link = dash
            .paper
            .fill_link(rows[0].selection)
            .expect("working order fill linked");
        let scanner = working_link
            .scanner
            .as_ref()
            .expect("working-order fill during quote seeding must record scanner provenance");
        assert_eq!(scanner.selection().zone_id, "at-fill");
        assert_eq!(scanner.highlight.lower, PaperPrice::from_f64(122.0));
        assert_eq!(scanner.highlight.upper, PaperPrice::from_f64(126.0));
        assert_eq!(scanner.link_group, Some(LinkGroup::A));
        assert_eq!(working_link.replay_time, None);
        assert_eq!(working_link.replay_target(), UnixMs::new(t2));

        dispatch_paper_fill_selection(&mut dash, &ds, main, rows[0].selection);
        let highlighted_zone =
            scanner_highlight_of(&dash, main, linked_chart).expect("zone highlighted");
        assert_eq!(highlighted_zone.zone_id, "at-fill");
        assert_eq!(
            paper_fill_highlight_of(&dash, main, linked_chart).map(|h| h.order_id),
            Some(working_order_id)
        );
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        assert_eq!(paper_fill_highlight_of(&dash, main, other_chart), None);

        // Even if the subsequent ticket submission fails validation, a
        // resting working order filled by quote seeding keeps its scanner
        // provenance and pushes its chart marker.
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_price_input("120.0".to_string());
        dash.paper.set_kind(orders::TicketOrderKind::Limit);
        let second_limit_id = dash.submit_paper_ticket().expect("second limit rests");
        let bar_t3 = Kline::new(
            UnixMs::new(t3),
            124.0,
            124.0,
            118.5,
            119.0,
            Volume::TotalOnly(Qty::from_f64(1_200.0)),
            btc.min_ticksize,
        );
        let _ = dash.ingest_live_kline(
            &stream,
            &bar_t3,
            meta(generation, btc, Some(2), None, UpdateCoverage::Complete)
                .with_arrival_time(UnixMs::new(t3)),
            main,
        );
        dash.paper.set_qty_input("0".to_string());
        dash.paper.set_kind(orders::TicketOrderKind::Market);
        assert!(dash.submit_paper_ticket().is_err());

        let rows_after = dash
            .paper
            .journal_rows()
            .expect("journal after rejected ticket");
        assert_eq!(rows_after.len(), 3);
        assert_eq!(rows_after[2].selection.order_id, second_limit_id);
        let second_link = dash
            .paper
            .fill_link(rows_after[2].selection)
            .expect("second working order fill linked");
        assert_eq!(
            second_link
                .scanner
                .as_ref()
                .expect("scanner provenance preserved on rejected follow-up ticket")
                .selection()
                .zone_id,
            "at-fill"
        );
        let linked_state = dash.get_pane(main, main, linked_chart).expect("linked");
        if let pane::Content::Kline {
            chart: Some(chart), ..
        } = &linked_state.content
        {
            assert!(
                chart
                    .paper_chart_markers()
                    .iter()
                    .any(|m| m.order_id == second_limit_id
                        && m.fill_id == Some(rows_after[2].selection.fill_id)
                        && m.kind == data::paper::PaperMarkerKind::FillIncrease),
                "chart markers must reflect working-order fill even when follow-up ticket fails"
            );
        } else {
            panic!("linked chart expected");
        }
    }

    #[test]
    fn scanner_row_selection_highlights_only_linked_chart_and_survives_resort_and_new_bars() {
        use crate::screen::dashboard::pane::{
            ScannerMessage, SeededZone, ZoneHighlight, ZoneSelection,
        };

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        assert!(panes.len() >= 3, "blank preset must offer three panes");
        let (scanner_pane, linked_chart, unlinked_chart) = (panes[0], panes[1], panes[2]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(unlinked_chart).unwrap().link_group = Some(LinkGroup::B);

        let btc = binance_btc();
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            btc,
            ContentKind::Scanner,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            linked_chart,
            btc,
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked_chart,
            btc,
            ContentKind::CandlestickChart,
        );

        let scored = |id: &str, info: TickerInfo, lower: f64, upper: f64, price: f64| {
            let mut zone = SeededZone::new(
                id,
                info,
                exchange::Timeframe::M5,
                Price::from_f64(lower),
                Price::from_f64(upper),
            );
            zone.last_price = Some(Price::from_f64(price));
            zone.last_seen_ms = Some(UnixMs::new(9_000));
            zone.observed_flow_units = Some(100_000);
            zone
        };
        let selection = {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.add_ticker(eth).unwrap();
            panel
                .seed_zone(scored("top", btc, 100.0, 110.0, 105.0))
                .unwrap();
            panel
                .seed_zone(scored("mid", btc, 120.0, 130.0, 131.0))
                .unwrap();
            panel
                .seed_zone(scored("eth-zone", eth, 100.0, 110.0, 220.0))
                .unwrap();
            panel.pump_until_idle();
            let ids: Vec<_> = panel
                .cached_ranked_rows()
                .iter()
                .map(|row| row.zone_id.clone())
                .collect();
            assert_eq!(ids, vec!["top", "mid", "eth-zone"], "{ids:?}");
            ZoneSelection::from_row(&panel.cached_ranked_rows()[1])
        };

        // Real dispatch: scanner pane event -> pane effect -> dashboard.
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::PaneEvent(
                    scanner_pane,
                    pane::Event::ScannerInteraction(ScannerMessage::RowSelected(selection)),
                ),
            ),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );

        let expected = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: btc.instrument_id(),
            timeframe: exchange::Timeframe::M5,
            lower: Price::from_f64(120.0),
            upper: Price::from_f64(130.0),
        };
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, unlinked_chart),
            None,
            "an unlinked chart must never gain the scanner highlight"
        );
        assert_eq!(
            dash.focus,
            Some((main, linked_chart)),
            "selecting a scanner row must focus the linked chart"
        );

        // Resort the scanner (ETH jumps above the selected zone) and
        // feed a new bar to both the scanner and the linked chart.
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.ingest_trades(
                eth,
                &[Trade::native(
                    UnixMs::new(9_600),
                    false,
                    Price::from_f64(105.0),
                    Qty::from_f64(0.001),
                )],
            );
            panel.pump_until_idle();
            let row = panel
                .selected_ranked_row()
                .expect("selection survives resort");
            assert_eq!(row.zone_id, "mid");
            assert_eq!(row.rank, 3);
            assert_eq!(panel.selected_highlight(), Some(expected.clone()));
        }

        let base_ms = 1_700_000_000_000;
        let step = exchange::Timeframe::M5.to_milliseconds();
        for (seq, pane) in [(1u64, scanner_pane), (1u64, linked_chart)] {
            let stream = pane_stream(
                &dash,
                main,
                pane,
                |s| matches!(s, StreamKind::Kline { ticker_info, .. } if *ticker_info == btc),
            );
            let generation = pane_generation(&dash, main, pane);
            let bar = Kline::new(
                UnixMs::new(base_ms + seq * step),
                130.0,
                132.0,
                129.0,
                131.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                btc.min_ticksize,
            );
            let _ = dash.ingest_live_kline(
                &stream,
                &bar,
                meta(generation, btc, Some(seq), None, UpdateCoverage::Complete),
                main,
            );
        }
        let _ = dash.tick(Instant::now(), &ds, main);
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.pump_until_idle();
        }
        let _ = dash.tick(Instant::now(), &ds, main);

        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone()),
            "linked chart keeps the exact zone bounds after resort and new bars"
        );
        assert_eq!(scanner_highlight_of(&dash, main, unlinked_chart), None);
        let state = dash.panes.get(scanner_pane).unwrap();
        let pane::Content::Scanner(Some(panel)) = &state.content else {
            panic!("expected a live scanner pane");
        };
        assert_eq!(panel.selected_highlight(), Some(expected));
    }

    #[test]
    fn scanner_retirement_via_real_ingest_clears_selection_and_linked_highlight() {
        use crate::screen::dashboard::pane::{ScannerMessage, ZoneHighlight, ZoneSelection};

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (scanner_pane, linked_chart, unlinked_chart) = (panes[0], panes[1], panes[2]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(unlinked_chart).unwrap().link_group = Some(LinkGroup::B);

        let btc = binance_btc();
        select_pane(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            btc,
            ContentKind::Scanner,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            linked_chart,
            btc,
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked_chart,
            btc,
            ContentKind::CandlestickChart,
        );

        // Real ingest only: the displacement sequence below is fed
        // through the dashboard into the scanner pane, and the
        // production worker detects the zone — no seeded zones.
        let base_ms = 1_700_000_000_000;
        let step = exchange::Timeframe::M5.to_milliseconds();
        let ohlc = [
            (101.0, 104.0, 100.5, 103.0),
            (103.0, 103.5, 101.0, 102.0),
            (102.0, 102.5, 100.5, 101.0),
            (101.5, 102.0, 100.0, 100.5),
            (100.5, 103.5, 100.5, 103.0),
            (103.0, 109.0, 103.0, 108.0),
            (108.0, 109.0, 107.5, 108.5),
        ];
        let ingest_scanner_bar = |dash: &mut Dashboard, bar: &Kline, seq: u64| {
            let stream = pane_stream(
                dash,
                main,
                scanner_pane,
                |s| matches!(s, StreamKind::Kline { ticker_info, .. } if *ticker_info == btc),
            );
            let generation = pane_generation(dash, main, scanner_pane);
            let _ = dash.ingest_live_kline(
                &stream,
                bar,
                meta(generation, btc, Some(seq), None, UpdateCoverage::Complete),
                main,
            );
        };
        for (index, &(open, high, low, close)) in ohlc.iter().enumerate() {
            let bar = Kline::new(
                UnixMs::new(base_ms + (index as u64) * step),
                open,
                high,
                low,
                close,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                btc.min_ticksize,
            );
            ingest_scanner_bar(&mut dash, &bar, (index + 1) as u64);
        }
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.pump_until_idle();
        }
        let _ = dash.tick(Instant::now(), &ds, main);

        let selection = {
            let state = dash.panes.get(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &state.content else {
                panic!("expected a live scanner pane");
            };
            assert_eq!(panel.zones().len(), 1, "{:?}", panel.zones());
            assert_eq!(panel.zones()[0].lower, Price::from_f64(100.0));
            assert_eq!(panel.zones()[0].upper, Price::from_f64(102.0));
            ZoneSelection::from_zone(&panel.zones()[0].clone())
        };

        let selected_zone_id = selection.zone_id.clone();
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::PaneEvent(
                    scanner_pane,
                    pane::Event::ScannerInteraction(ScannerMessage::RowSelected(selection.clone())),
                ),
            ),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        let expected = ZoneHighlight {
            zone_id: selected_zone_id,
            instrument: btc.instrument_id(),
            timeframe: exchange::Timeframe::M5,
            lower: Price::from_f64(100.0),
            upper: Price::from_f64(102.0),
        };
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );
        assert_eq!(scanner_highlight_of(&dash, main, unlinked_chart), None);

        assert_eq!(scanner_highlight_of(&dash, main, unlinked_chart), None);

        // Retirement: a bar closing below the zone, completed by
        // a successor, invalidates the block; the rescan retires
        // the zone, clearing both the selection and the chart
        // highlight.
        let invalidating = Kline::new(
            UnixMs::new(base_ms + 7 * step),
            108.5,
            109.0,
            98.5,
            99.0,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            btc.min_ticksize,
        );
        ingest_scanner_bar(&mut dash, &invalidating, 8);
        let successor = Kline::new(
            UnixMs::new(base_ms + 8 * step),
            99.0,
            100.0,
            98.0,
            99.5,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            btc.min_ticksize,
        );
        ingest_scanner_bar(&mut dash, &successor, 9);
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.pump_until_idle();
            assert!(
                panel
                    .zones()
                    .iter()
                    .all(|zone| zone.id != selection.zone_id),
                "retired zone must leave the scanner: {:?}",
                panel.zones()
            );
            assert_eq!(
                panel.selected_zone_key(),
                None,
                "retirement must explicitly clear the selection"
            );
            assert_eq!(panel.selected_highlight(), None);
        }
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "retired selection must clear the linked chart highlight"
        );
        assert_eq!(scanner_highlight_of(&dash, main, unlinked_chart), None);
    }

    #[test]
    fn scanner_no_link_and_unlink_paths_never_leave_stale_chart_highlight() {
        use crate::screen::dashboard::pane::{
            ScannerMessage, SeededZone, ZoneHighlight, ZoneSelection,
        };

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (scanner_pane, linked_chart, other_chart) = (panes[0], panes[1], panes[2]);
        // The scanner starts unlinked; charts sit in groups A and B.
        dash.panes.get_mut(scanner_pane).unwrap().link_group = None;
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(other_chart).unwrap().link_group = Some(LinkGroup::B);

        let btc = binance_btc();
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            btc,
            ContentKind::Scanner,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            linked_chart,
            btc,
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            other_chart,
            btc,
            ContentKind::CandlestickChart,
        );

        let (selection, expected) = {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.add_ticker(eth).unwrap();
            let mut zone = SeededZone::new(
                "mid",
                btc,
                exchange::Timeframe::M5,
                Price::from_f64(120.0),
                Price::from_f64(130.0),
            );
            zone.last_price = Some(Price::from_f64(131.0));
            zone.last_seen_ms = Some(UnixMs::new(9_000));
            zone.observed_flow_units = Some(100_000);
            panel.seed_zone(zone).unwrap();
            panel.pump_until_idle();
            let selection = ZoneSelection::from_row(&panel.cached_ranked_rows()[0]);
            let expected = ZoneHighlight {
                zone_id: "mid".to_string(),
                instrument: btc.instrument_id(),
                timeframe: exchange::Timeframe::M5,
                lower: Price::from_f64(120.0),
                upper: Price::from_f64(130.0),
            };
            (selection, expected)
        };

        let select_mid = |dash: &mut Dashboard, selection: ZoneSelection| {
            let _ = dash.update(
                Message::Pane(
                    main,
                    pane::Message::PaneEvent(
                        scanner_pane,
                        pane::Event::ScannerInteraction(ScannerMessage::RowSelected(selection)),
                    ),
                ),
                &Window::new(main),
                &ds,
                &SharedChartResources::default(),
            );
        };

        // Link-group None scanner: selecting a row must not move
        // any chart, linked-looking or not.
        select_mid(&mut dash, selection.clone());
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "unlinked scanner must not highlight a chart"
        );
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);

        // Link the scanner into group A and select: only the
        // group-A chart is highlighted/focused.
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        select_mid(&mut dash, selection.clone());
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, other_chart),
            None,
            "other-group chart must stay untouched"
        );

        // Real ingest rescan: a trade inside the selected zone
        // drives the worker rescan; after a tick sync the linked
        // chart must still carry the zone's exact bounds. (The
        // corrected-bounds-change case is covered end-to-end by
        // `scanner_bounds_propagation_via_real_ingest_correction_updates_linked_chart`.)
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.ingest_trades(
                btc,
                &[Trade::native(
                    UnixMs::new(9_800),
                    false,
                    Price::from_f64(125.0),
                    Qty::from_f64(0.001),
                )],
            );
            panel.pump_until_idle();
            assert_eq!(panel.selected_highlight(), Some(expected.clone()));
        }
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone()),
            "chart highlight must equal the exact bounds after a real rescan"
        );

        // Clearing the scanner selection (any reason) clears the
        // linked chart on the next sync tick.
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.clear_selection();
            assert_eq!(panel.selected_zone_key(), None);
        }
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "cleared selection must clear the linked chart highlight"
        );

        // Re-select, then remove the selected zone's ticker: the
        // selection clears in the scanner and, after sync, in the
        // chart too.
        select_mid(&mut dash, selection.clone());
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            assert!(panel.remove_ticker(btc));
            assert_eq!(panel.selected_zone_key(), None);
        }
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "remove_ticker clearing the selection must clear the chart"
        );

        // Restore the zone/ticker, re-select via a fresh seed of
        // the same identity, then unlink the scanner with
        // SwitchLinkGroup(None): the previously linked chart's
        // highlight is cleared immediately.
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.add_ticker(btc).unwrap();
            let mut zone = SeededZone::new(
                "mid",
                btc,
                exchange::Timeframe::M5,
                Price::from_f64(120.0),
                Price::from_f64(130.0),
            );
            zone.last_price = Some(Price::from_f64(131.0));
            zone.last_seen_ms = Some(UnixMs::new(9_000));
            zone.observed_flow_units = Some(100_000);
            panel.seed_zone(zone).unwrap();
            panel.pump_until_idle();
        }
        select_mid(&mut dash, selection.clone());
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );
        let _ = dash.update(
            Message::Pane(main, pane::Message::SwitchLinkGroup(scanner_pane, None)),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "SwitchLinkGroup(scanner, None) must clear previously linked charts"
        );
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);

        // Finally: relink and re-select, then unlink the chart
        // itself — only its own highlight drops, the scanner
        // selection survives.
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        select_mid(&mut dash, selection.clone());
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected.clone())
        );
        let _ = dash.update(
            Message::Pane(main, pane::Message::SwitchLinkGroup(linked_chart, None)),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "SwitchLinkGroup(chart, None) must clear the chart's own highlight"
        );
        {
            let state = dash.panes.get(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &state.content else {
                panic!("expected a live scanner pane");
            };
            assert_eq!(panel.selected_highlight(), Some(expected));
        }
    }

    #[test]
    fn scanner_foreign_zone_selection_clears_linked_chart_highlight() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let (scanner_pane, linked_chart, other_chart, mid, eth_zone, expected) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);

        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, mid);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected)
        );

        // Select a zone for ETH, which the linked BTC chart does
        // not carry: the previous BTC highlight must clear, not
        // stay stale, and a sync tick must not resurrect it.
        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, eth_zone);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "foreign zone selection must clear the linked chart highlight"
        );
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "sync must not resurrect the stale highlight"
        );
    }

    #[test]
    fn scanner_close_pane_clears_linked_chart_highlight() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let (scanner_pane, linked_chart, other_chart, mid, _eth, expected) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);

        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, mid);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected)
        );

        let _ = dash.update(
            Message::Pane(main, pane::Message::ClosePane(scanner_pane)),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "closing the scanner pane must clear the linked chart highlight"
        );
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);
    }

    #[test]
    fn scanner_replace_pane_clears_linked_chart_highlight() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let (scanner_pane, linked_chart, other_chart, mid, _eth, expected) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);

        dispatch_scanner_row_selection(&mut dash, &ds, main, scanner_pane, mid);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(expected)
        );

        let _ = dash.update(
            Message::Pane(main, pane::Message::ReplacePane(scanner_pane)),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            None,
            "replacing the scanner pane must clear the linked chart highlight"
        );
        assert_eq!(scanner_highlight_of(&dash, main, other_chart), None);
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(scanner_highlight_of(&dash, main, linked_chart), None);
    }

    #[test]
    fn scanner_bounds_propagation_via_real_ingest_correction_updates_linked_chart() {
        use crate::screen::dashboard::pane::{ScannerMessage, ZoneHighlight, ZoneSelection};

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (scanner_pane, linked_chart, unlinked_chart) = (panes[0], panes[1], panes[2]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(unlinked_chart).unwrap().link_group = Some(LinkGroup::B);

        let btc = binance_btc();
        select_pane(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            btc,
            ContentKind::Scanner,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            linked_chart,
            btc,
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            unlinked_chart,
            btc,
            ContentKind::CandlestickChart,
        );

        // Real ingest only: displacement bars through the dashboard
        // into the scanner; the production worker detects the zone.
        let base_ms = 1_700_000_000_000;
        let step = exchange::Timeframe::M5.to_milliseconds();
        let ohlc = [
            (101.0, 104.0, 100.5, 103.0),
            (103.0, 103.5, 101.0, 102.0),
            (102.0, 102.5, 100.5, 101.0),
            (101.5, 102.0, 100.0, 100.5),
            (100.5, 103.5, 100.5, 103.0),
            (103.0, 109.0, 103.0, 108.0),
            (108.0, 109.0, 107.5, 108.5),
        ];
        let ingest_scanner_bar = |dash: &mut Dashboard, bar: &Kline, seq: u64| {
            let stream = pane_stream(
                dash,
                main,
                scanner_pane,
                |s| matches!(s, StreamKind::Kline { ticker_info, .. } if *ticker_info == btc),
            );
            let generation = pane_generation(dash, main, scanner_pane);
            let _ = dash.ingest_live_kline(
                &stream,
                bar,
                meta(generation, btc, Some(seq), None, UpdateCoverage::Complete),
                main,
            );
        };
        for (index, &(open, high, low, close)) in ohlc.iter().enumerate() {
            let bar = Kline::new(
                UnixMs::new(base_ms + (index as u64) * step),
                open,
                high,
                low,
                close,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                btc.min_ticksize,
            );
            ingest_scanner_bar(&mut dash, &bar, (index + 1) as u64);
        }
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.pump_until_idle();
        }
        let _ = dash.tick(Instant::now(), &ds, main);

        let selection = {
            let state = dash.panes.get(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &state.content else {
                panic!("expected a live scanner pane");
            };
            assert_eq!(panel.zones().len(), 1, "{:?}", panel.zones());
            assert_eq!(panel.zones()[0].lower, Price::from_f64(100.0));
            assert_eq!(panel.zones()[0].upper, Price::from_f64(102.0));
            ZoneSelection::from_zone(&panel.zones()[0].clone())
        };
        let zone_id = selection.zone_id.clone();
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::PaneEvent(
                    scanner_pane,
                    pane::Event::ScannerInteraction(ScannerMessage::RowSelected(selection)),
                ),
            ),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(ZoneHighlight {
                zone_id: zone_id.clone(),
                instrument: btc.instrument_id(),
                timeframe: exchange::Timeframe::M5,
                lower: Price::from_f64(100.0),
                upper: Price::from_f64(102.0),
            })
        );

        // Real ingest correction: the origin bar (index 3) is
        // re-delivered with its low widened 100.0 -> 99.0, plus a
        // successor bar. The rescan rebuilds the same zone identity
        // at the corrected bounds and the chart must follow.
        let corrected_origin = Kline::new(
            UnixMs::new(base_ms + 3 * step),
            101.5,
            102.0,
            99.0,
            100.5,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            btc.min_ticksize,
        );
        ingest_scanner_bar(&mut dash, &corrected_origin, 8);
        let successor = Kline::new(
            UnixMs::new(base_ms + 7 * step),
            108.5,
            109.0,
            108.0,
            108.8,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            btc.min_ticksize,
        );
        ingest_scanner_bar(&mut dash, &successor, 9);
        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected a live scanner pane");
            };
            panel.pump_until_idle();
            assert_eq!(
                panel.selected_highlight().map(|h| (h.lower, h.upper)),
                Some((Price::from_f64(99.0), Price::from_f64(102.0))),
                "rescan must rebuild the selected zone at corrected bounds"
            );
        }
        let _ = dash.tick(Instant::now(), &ds, main);
        assert_eq!(
            scanner_highlight_of(&dash, main, linked_chart),
            Some(ZoneHighlight {
                zone_id,
                instrument: btc.instrument_id(),
                timeframe: exchange::Timeframe::M5,
                lower: Price::from_f64(99.0),
                upper: Price::from_f64(102.0),
            }),
            "chart highlight must equal the new exact bounds after correction rescan"
        );
        assert_eq!(scanner_highlight_of(&dash, main, unlinked_chart), None);
    }

    #[test]
    fn active_pane_content_picker_switches_and_preserves_link_and_source() {
        let mut dash = Dashboard::demo_with_anchor(1_700_000_000_000);
        let ds = data_sources();
        let main = window::Id::unique();
        let find_pane = |dash: &Dashboard, kind: ContentKind| {
            pane_ids(dash)
                .into_iter()
                .find(|pane| dash.panes.get(*pane).unwrap().content.kind() == kind)
                .expect("demo pane of kind")
        };
        let ladder = find_pane(&dash, ContentKind::Ladder);
        let chart = find_pane(&dash, ContentKind::CandlestickChart);
        for pane in [ladder, chart] {
            dash.panes.get_mut(pane).unwrap().link_group = Some(LinkGroup::A);
        }
        let ticker = demo::demo_ticker();
        assert_eq!(
            dash.panes.get(ladder).unwrap().feed_source(),
            demo::FeedSource::Demo
        );

        // The in-pane picker is offered on this active pane, includes the
        // heatmap, and shows the current kind selected.
        let (options, selected) = dash.panes.get(ladder).unwrap().content_picker_options();
        assert!(options.contains(&ContentKind::ShaderHeatmap));
        assert_eq!(selected, ContentKind::Ladder);

        // Picking a kind sends `ContentSelected`: the pane becomes a
        // placeholder of the new kind (ticker list opens) without losing
        // its link group.
        let mut chart_settings = ChartSettings::default();
        let resources = SharedChartResources::default();
        let _ = dash.panes.get_mut(ladder).unwrap().update(
            pane::Event::ContentSelected(ContentKind::ShaderHeatmap),
            &mut chart_settings,
            &resources,
        );
        assert_eq!(
            dash.panes.get(ladder).unwrap().content.kind(),
            ContentKind::ShaderHeatmap
        );
        assert_eq!(
            dash.panes.get(ladder).unwrap().link_group,
            Some(LinkGroup::A)
        );

        // Confirming the same ticker in the mini list is the link-group
        // switch dispatch: the pane switches kind without leaving its
        // link group or its DEMO source, and the rest of the group keeps
        // its kind, link, and source.
        select_group(&mut dash, &ds, main, ladder, ticker);
        let ladder_state = dash.panes.get(ladder).unwrap();
        assert_eq!(ladder_state.content.kind(), ContentKind::ShaderHeatmap);
        assert_eq!(ladder_state.link_group, Some(LinkGroup::A));
        assert_eq!(
            ladder_state.feed_source(),
            demo::FeedSource::Demo,
            "reconfiguring a DEMO pane must not force disconnected LIVE"
        );
        let chart_state = dash.panes.get(chart).unwrap();
        assert_eq!(chart_state.content.kind(), ContentKind::CandlestickChart);
        assert_eq!(chart_state.link_group, Some(LinkGroup::A));
        assert_eq!(chart_state.feed_source(), demo::FeedSource::Demo);

        // Resetting a pane (ReplacePane) likewise keeps its link group.
        let _ = dash.update(
            Message::Pane(main, pane::Message::ReplacePane(ladder)),
            &Window::new(main),
            &ds,
            &SharedChartResources::default(),
        );
        let ladder_state = dash.panes.get(ladder).unwrap();
        assert_eq!(ladder_state.content.kind(), ContentKind::Starter);
        assert_eq!(ladder_state.link_group, Some(LinkGroup::A));
    }

    #[test]
    fn demo_bounded_queues_and_source_switch_clear() {
        let mut dash =
            Dashboard::demo_with_anchor(UnixMs::now().floor_to(exchange::Timeframe::M5).as_u64());
        let ds = data_sources();
        let main = window::Id::unique();

        let (tape_pane, tape_uuid) = dash
            .panes
            .iter()
            .find_map(|(id, s)| {
                (s.content.kind() == ContentKind::TimeAndSales).then(|| (*id, s.unique_id()))
            })
            .expect("tape pane");
        let ladder_pane = dash
            .panes
            .iter()
            .find_map(|(id, s)| (s.content.kind() == ContentKind::Ladder).then_some(*id))
            .expect("ladder pane");
        let btc = demo::demo_ticker();
        let tape_gen = pane_generation(&dash, main, tape_pane);
        let trade_stream = pane_stream(&dash, main, tape_pane, |s| {
            matches!(s, StreamKind::Trades { .. })
        });
        let depth_stream = pane_stream(&dash, main, ladder_pane, |s| {
            matches!(s, StreamKind::Depth { .. })
        });

        // Bounded trade queue & never coalescing trades; bounded depth queue & coalesced paints.
        let overflow_trades = demo::MAX_DEMO_TRADE_QUEUE + 25;
        for idx in 0..overflow_trades {
            let seq = (idx + 1) as u64;
            let trade = Trade::native(
                UnixMs::now(),
                idx % 2 == 0,
                Price::from_f64(64_000.0 + (idx as f64) * 0.1),
                Qty::from_f64(0.5 + (idx as f64) * 0.01),
            );
            let _ = dash.demo.enqueue_trades(demo::DemoTradeBatch {
                pane_id: Some(tape_uuid),
                stream: trade_stream,
                trades: vec![trade],
                update_t: UnixMs::now(),
                meta: meta(
                    tape_gen,
                    btc,
                    Some(seq),
                    seq.checked_sub(1).filter(|p| *p > 0),
                    UpdateCoverage::Complete,
                ),
            });
            dash.demo.request_paint(tape_uuid);
        }

        for idx in 0..(demo::MAX_DEMO_DEPTH_QUEUE + 10) {
            let seq = (idx + 1) as u64;
            let coverage = if idx == 0 {
                UpdateCoverage::Snapshot
            } else {
                UpdateCoverage::Complete
            };
            let _ = dash.demo.enqueue_depth(demo::DemoDepthUpdate {
                pane_id: None,
                stream: depth_stream,
                depth: Arc::new(depth(63_990.0, 64_010.0)),
                update_t: UnixMs::now(),
                meta: meta(tape_gen, btc, Some(seq), None, coverage),
            });
        }

        let stats = dash.demo_queue_stats();
        assert_eq!(stats.trade_queue_len, demo::MAX_DEMO_TRADE_QUEUE);
        assert_eq!(stats.dropped_trade_batches, 25);
        assert_eq!(stats.depth_queue_len, demo::MAX_DEMO_DEPTH_QUEUE);
        assert_eq!(stats.dropped_depth_updates, 10);
        assert_eq!(stats.pending_paint_panes, 1);
        assert_eq!(stats.coalesced_paint_count, (overflow_trades - 1) as u64);

        // Drain all queued trades: none of the queued trades are coalesced;
        // every one of MAX_DEMO_TRADE_QUEUE trades lands in the tape, while
        // pane-level paint requests coalesce into 1 flush.
        dash.drain_demo_queues(main, Instant::now());
        let tape_snap = ui(&dash, main, tape_pane).tape.clone().expect("tape");
        assert_eq!(tape_snap.rows.len(), demo::MAX_DEMO_TRADE_QUEUE);
        assert!(
            dash.get_pane(main, main, tape_pane)
                .unwrap()
                .coalesced_paint_count()
                > 0
        );
        assert_eq!(
            dash.get_pane(main, main, tape_pane)
                .unwrap()
                .paint_flush_count(),
            1
        );

        // Source switches: Demo -> Replay -> Paper -> Live (disconnected) must
        // clear prior data, queues, sequences, and bump generation.
        let gen_demo = pane_generation(&dash, main, tape_pane);
        dash.set_pane_source(main, tape_pane, demo::FeedSource::Replay, None);
        let state = dash.get_pane(main, main, tape_pane).unwrap();
        assert_eq!(state.feed_source(), demo::FeedSource::Replay);
        assert_eq!(state.source_badge_label(), Some("REPLAY"));
        assert!(state.subscription_generation > gen_demo);
        assert!(tape_prices(&dash, main, tape_pane).is_empty());
        assert_eq!(ui(&dash, main, tape_pane).last_source_sequence, None);

        dash.set_focus(main, tape_pane);
        assert_eq!(dash.status_row_summary(main).source, "REPLAY");

        let gen_replay = pane_generation(&dash, main, tape_pane);
        dash.set_pane_source(main, tape_pane, demo::FeedSource::Paper, None);
        assert_eq!(dash.status_row_summary(main).source, "PAPER");
        assert_eq!(
            dash.get_pane(main, main, tape_pane)
                .unwrap()
                .source_badge_label(),
            Some("PAPER")
        );
        assert!(pane_generation(&dash, main, tape_pane) > gen_replay);

        // A content-kind change must not silently convert a PAPER pane to
        // live: it keeps Paper, the PAPER badge, cleared data, and a fresh
        // generation. (The old M1.3 expectation of Live/disconnected here
        // encoded exactly that silent-conversion defect.)
        let gen_paper = pane_generation(&dash, main, tape_pane);
        select_pane(&mut dash, &ds, main, tape_pane, btc, ContentKind::Ladder);
        let state = dash.get_pane(main, main, tape_pane).unwrap();
        assert_eq!(state.content.kind(), ContentKind::Ladder);
        assert_eq!(state.feed_source(), demo::FeedSource::Paper);
        assert_eq!(state.source_badge_label(), Some("PAPER"));
        assert!(pane_generation(&dash, main, tape_pane) > gen_paper);
        assert_eq!(ui(&dash, main, tape_pane).last_source_sequence, None);

        select_pane(
            &mut dash,
            &ds,
            main,
            tape_pane,
            btc,
            ContentKind::TimeAndSales,
        );
        let state = dash.get_pane(main, main, tape_pane).unwrap();
        assert_eq!(state.feed_source(), demo::FeedSource::Paper);
        assert_eq!(state.source_badge_label(), Some("PAPER"));
        assert!(pane_generation(&dash, main, tape_pane) > gen_paper);
        assert!(tape_prices(&dash, main, tape_pane).is_empty());
        assert_eq!(ui(&dash, main, tape_pane).last_source_sequence, None);
    }

    #[test]
    fn content_change_on_live_pane_stays_live_disconnected() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let btc = binance_btc();

        // A pane selected on a blank dashboard is live (disconnected until
        // a stream delivers).
        select_pane(&mut dash, &ds, main, pane, btc, ContentKind::TimeAndSales);
        let state = dash.get_pane(main, main, pane).unwrap();
        assert_eq!(
            state.feed_source(),
            demo::FeedSource::Live { connected: false }
        );
        assert_eq!(state.source_badge_label(), Some("DISCONNECTED"));

        // A content-kind change keeps that live-disconnected source and
        // badge, with a fresh generation.
        let gen_live = pane_generation(&dash, main, pane);
        select_pane(&mut dash, &ds, main, pane, btc, ContentKind::Ladder);
        let state = dash.get_pane(main, main, pane).unwrap();
        assert_eq!(state.content.kind(), ContentKind::Ladder);
        assert_eq!(
            state.feed_source(),
            demo::FeedSource::Live { connected: false }
        );
        assert_eq!(state.source_badge_label(), Some("DISCONNECTED"));
        assert!(pane_generation(&dash, main, pane) > gen_live);
    }

    #[test]
    fn first_boot_with_enabled_branches() {
        assert_eq!(
            preset::WorkspacePreset::first_boot_with_enabled(true),
            preset::WorkspacePreset::Orderflow
        );
        assert_eq!(
            preset::WorkspacePreset::first_boot_with_enabled(false),
            preset::WorkspacePreset::Blank
        );
        assert_eq!(
            preset::WorkspacePreset::first_boot(),
            if preset::orderflow_preset_enabled() {
                preset::WorkspacePreset::Orderflow
            } else {
                preset::WorkspacePreset::Blank
            }
        );
    }

    #[test]
    fn first_boot_opens_orderflow_and_demo_preset_opens_populated_labelled_demo_workspace() {
        let first_boot = Dashboard::first_boot();
        assert!(first_boot.is_orderflow_preset());
        assert!(!first_boot.is_demo_active());
        assert_eq!(first_boot.panes.len(), 3);

        let dash = preset::WorkspacePreset::Demo.dashboard();
        let main = window::Id::unique();
        let demo_ticker = demo::demo_ticker();

        assert!(!dash.is_orderflow_preset());
        assert!(dash.is_demo_active());
        assert!(dash.streams.combined_used().next().is_none());
        assert!(!dash.satisfies_public_feed_acceptance(main));
        // Demo preset: footprint + ladder + tape + scanner (the scanner
        // pane is Demo-gated; the Orderflow preset above stays at 3).
        assert_eq!(dash.panes.len(), 4);

        let mut kinds = Vec::new();
        for (pane, state) in dash.panes.iter() {
            assert_eq!(state.stream_pair(), Some(demo_ticker));
            assert_eq!(state.feed_source(), demo::FeedSource::Demo);
            assert_eq!(state.source_badge_label(), Some("DEMO"));
            assert!(!state.feed_source().is_live_mode());

            let snap = ui(&dash, main, *pane);
            assert_eq!(snap.selected_instrument, Some(demo_ticker.instrument_id()));
            kinds.push(snap.content_kind);
        }

        assert!(kinds.contains(&ContentKind::CandlestickChart));
        assert!(kinds.contains(&ContentKind::Ladder));
        assert!(kinds.contains(&ContentKind::TimeAndSales));
        assert!(kinds.contains(&ContentKind::Scanner));

        let summary = dash.status_row_summary(main);
        assert_eq!(summary.feed_source, demo::FeedSource::Demo);
        assert!(!summary.feed_source.is_live_mode());
        assert!(summary.source.contains("DEMO"));
        assert!(!summary.source.to_ascii_uppercase().contains("LIVE"));
    }

    #[test]
    fn demo_tape_survives_retention_window() {
        // Anchor 10 minutes in the past — well past both the 120s (+10% slack)
        // tape retention window and the 8-minute ladder retention window.
        let old_anchor_ms = UnixMs::now().as_u64().saturating_sub(10 * 60_000);
        let mut dash = Dashboard::demo_with_anchor(old_anchor_ms);
        let ds = data_sources();
        let main = window::Id::unique();

        dash.step_demo(main, Instant::now());
        dash.step_demo(main, Instant::now());
        dash.invalidate_all_panes(main);
        let _ = dash.tick(Instant::now(), &ds, main);

        let mut saw_tape = false;
        let mut saw_ladder = false;
        let mut saw_chart = false;
        let mut saw_scanner = false;

        for (pane, state) in dash.panes.iter() {
            assert_eq!(state.feed_source(), demo::FeedSource::Demo);
            assert_eq!(state.source_badge_label(), Some("DEMO"));

            let snap = ui(&dash, main, *pane);
            match snap.content_kind {
                ContentKind::CandlestickChart => {
                    let chart = snap.chart.as_ref().expect("footprint chart snapshot");
                    assert!(chart.bar_count > 0, "footprint bars must be populated");
                    assert!(
                        chart.raw_trade_count > 0,
                        "footprint trades must be populated"
                    );
                    saw_chart = true;
                }
                ContentKind::Ladder => {
                    let ladder = snap.ladder.as_ref().expect("ladder snapshot");
                    assert!(
                        !ladder.trade_bins.is_empty(),
                        "ladder trade bins must survive old anchor"
                    );
                    saw_ladder = true;
                }
                ContentKind::TimeAndSales => {
                    let tape = snap.tape.as_ref().expect("tape snapshot");
                    assert!(
                        !tape.rows.is_empty(),
                        "tape rows must survive retention window"
                    );
                    assert!(tape.native_buy_qty + tape.native_sell_qty > Qty::ZERO);
                    saw_tape = true;
                }
                ContentKind::Scanner => {
                    assert!(
                        matches!(state.content, pane::Content::Scanner(Some(_))),
                        "DEMO scanner pane must survive retention window"
                    );
                    saw_scanner = true;
                }
                other => panic!("unexpected pane kind in DEMO preset: {other:?}"),
            }
        }

        assert!(saw_chart && saw_ladder && saw_tape && saw_scanner);
    }

    #[test]
    fn demo_reachable_from_orderflow_control() {
        let mut manager = crate::modal::layout_manager::LayoutManager::new();
        let ds = data_sources();
        let main = window::Id::unique();

        // First boot stays Orderflow.
        assert_eq!(manager.layouts.len(), 1);
        assert_eq!(manager.layouts[0].id.name, "Orderflow");
        {
            let first = manager.active_dashboard().expect("first boot dashboard");
            assert!(first.is_orderflow_preset());
            assert!(!first.is_demo_active());
            assert!(first.streams.combined_used().next().is_none());
        }

        // Top-row "Open DEMO" action on Orderflow emits OpenDemoWorkspace without
        // opening any live stream.
        let (_, event) = manager
            .update_dashboard(
                Message::OpenDemo,
                &Window::new(main),
                &manager.layouts[0].id.unique.clone(),
                &ds,
            )
            .expect("orderflow dashboard handles OpenDemo");
        assert!(matches!(event, Some(Event::OpenDemoWorkspace)));
        assert!(
            manager.layouts[0]
                .dashboard
                .streams
                .combined_used()
                .next()
                .is_none()
        );

        // Selecting DEMO from the workspace action opens the populated offline
        // DEMO workspace while keeping Orderflow intact.
        let action = manager.update(crate::modal::layout_manager::Message::OpenDemoWorkspace);
        let Some(crate::modal::layout_manager::Action::Select(demo_id)) = action else {
            panic!("expected OpenDemoWorkspace to select DEMO layout, got {action:?}");
        };
        manager
            .set_active_layout(demo_id)
            .expect("demo layout exists");

        assert_eq!(manager.layouts.len(), 2);
        assert!(manager.layouts[0].dashboard.is_orderflow_preset());

        // A 250 ms slot can hold no trades, so the DEMO takes a few steps before
        // its ladder and tape print some.
        let demo_index = manager
            .layouts
            .iter()
            .position(|layout| layout.id.unique == demo_id)
            .expect("demo layout is in the manager");
        for _ in 0..8 {
            manager.layouts[demo_index]
                .dashboard
                .step_demo(main, Instant::now());
        }

        let demo_dash = manager.active_dashboard().expect("active demo dashboard");
        assert!(!demo_dash.is_orderflow_preset());
        assert!(demo_dash.is_demo_active());
        assert!(demo_dash.streams.combined_used().next().is_none());
        assert!(!demo_dash.satisfies_public_feed_acceptance(main));

        let mut saw_footprint = false;
        let mut saw_ladder = false;
        let mut saw_tape = false;
        let mut saw_scanner = false;
        for (pane, state) in demo_dash.panes.iter() {
            assert_eq!(state.feed_source(), demo::FeedSource::Demo);
            assert_eq!(state.source_badge_label(), Some("DEMO"));
            assert!(!state.feed_source().is_live_mode());

            let snap = ui(demo_dash, main, *pane);
            match snap.content_kind {
                ContentKind::CandlestickChart => {
                    let chart = snap.chart.as_ref().expect("footprint chart");
                    assert!(chart.bar_count > 0);
                    assert!(chart.raw_trade_count > 0);
                    saw_footprint = true;
                }
                ContentKind::Ladder => {
                    let ladder = snap.ladder.as_ref().expect("ladder");
                    assert!(!ladder.bids.is_empty() && !ladder.asks.is_empty());
                    assert!(!ladder.trade_bins.is_empty());
                    saw_ladder = true;
                }
                ContentKind::TimeAndSales => {
                    let tape = snap.tape.as_ref().expect("tape");
                    assert!(!tape.rows.is_empty());
                    saw_tape = true;
                }
                ContentKind::Scanner => {
                    assert!(
                        matches!(state.content, pane::Content::Scanner(Some(_))),
                        "DEMO scanner pane must be initialized"
                    );
                    saw_scanner = true;
                }
                other => panic!("unexpected pane kind in DEMO preset: {other:?}"),
            }
        }
        assert!(saw_footprint && saw_ladder && saw_tape && saw_scanner);

        let summary = demo_dash.status_row_summary(main);
        assert_eq!(summary.feed_source, demo::FeedSource::Demo);
        assert!(!summary.feed_source.is_live_mode());
        assert!(summary.source.contains("DEMO"));
        assert!(!summary.source.to_ascii_uppercase().contains("LIVE"));
    }

    #[test]
    fn scanner_watchlist_validates_lag_before_adding_subscriptions() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let scanner_pane = pane_ids(&dash)[0];
        let btc = binance_btc();
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );

        select_pane(
            &mut dash,
            &ds,
            main,
            scanner_pane,
            btc,
            ContentKind::Scanner,
        );
        assert_eq!(dash.streams.trade_streams(None), vec![btc]);

        // Before any lag sample exists, expanding the bounded watchlist must be rejected
        // and must NOT add unvalidated subscriptions to `dash.streams`.
        let missing_res = dash.add_scanner_watchlist_ticker(main, scanner_pane, eth);
        assert_eq!(missing_res, Err(WatchlistLagError::MissingLag));
        assert_eq!(dash.streams.trade_streams(None), vec![btc]);

        // Deliver an update with excessive lag (> MAX_WATCHLIST_LAG_MS).
        let stream = pane_stream(
            &dash,
            main,
            scanner_pane,
            |s| matches!(s, StreamKind::Trades { ticker_info } if *ticker_info == btc),
        );
        let generation = pane_generation(&dash, main, scanner_pane);
        let t0 = UnixMs::new(1_700_000_000_000);
        let excessive_meta = UpdateMeta::new(
            generation,
            btc,
            t0,
            UnixMs::new(t0.as_u64() + MAX_WATCHLIST_LAG_MS + 500),
            Some(1),
            None,
            UpdateCoverage::Complete,
        );
        let _ = dash.ingest_live_trades(
            &stream,
            &[native_trade(50_000.0, false)],
            t0,
            excessive_meta,
            main,
        );

        let excessive_res = dash.add_scanner_watchlist_ticker(main, scanner_pane, eth);
        assert_eq!(
            excessive_res,
            Err(WatchlistLagError::ExcessiveLag {
                lag_ms: MAX_WATCHLIST_LAG_MS + 500,
                max_lag_ms: MAX_WATCHLIST_LAG_MS,
            })
        );
        assert_eq!(dash.streams.trade_streams(None), vec![btc]);

        // Deliver a healthy low-lag update -> lag validates, watchlist & subscriptions grow.
        let healthy_meta = UpdateMeta::new(
            generation,
            btc,
            UnixMs::new(t0.as_u64() + 1_000),
            UnixMs::new(t0.as_u64() + 1_250),
            Some(2),
            Some(1),
            UpdateCoverage::Complete,
        );
        let _ = dash.ingest_live_trades(
            &stream,
            &[native_trade(50_010.0, false)],
            UnixMs::new(t0.as_u64() + 1_000),
            healthy_meta,
            main,
        );
        assert_eq!(
            dash.add_scanner_watchlist_ticker(main, scanner_pane, eth),
            Ok(true)
        );
        assert_eq!(dash.streams.trade_streams(None).len(), 2);

        // Bounded watchlist: adding past MAX_WATCHLIST_TICKERS is rejected before adding streams.
        for idx in 0..pane::MAX_WATCHLIST_TICKERS {
            let extra = TickerInfo::new(
                Ticker::new(&format!("COIN{idx}USDT"), Exchange::BinanceLinear),
                0.1,
                0.001,
                None,
            );
            let _ = dash.add_scanner_watchlist_ticker(main, scanner_pane, extra);
        }
        let overflow = TickerInfo::new(
            Ticker::new("OVERFLOWUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        assert_eq!(
            dash.add_scanner_watchlist_ticker(main, scanner_pane, overflow),
            Err(WatchlistLagError::WatchlistFull {
                len: pane::MAX_WATCHLIST_TICKERS,
                max: pane::MAX_WATCHLIST_TICKERS,
            })
        );
        assert_eq!(
            dash.streams.trade_streams(None).len(),
            pane::MAX_WATCHLIST_TICKERS
        );
    }

    fn build_large_research_fixture(
        bar_count: usize,
        seed: u64,
        baseline_trials: usize,
    ) -> (
        data::research::ResearchDataset,
        data::research::ResearchRunConfig,
    ) {
        build_research_fixture_with(
            "m45-dashboard-research",
            binance_btc(),
            bar_count,
            seed,
            baseline_trials,
        )
        .expect("valid research fixture")
    }

    fn chart_horizontal_world(
        dash: &Dashboard,
        main: window::Id,
        chart_pane: pane_grid::Pane,
    ) -> data::chart::kline::viewport::HorizontalWorld {
        let state = dash.get_pane(main, main, chart_pane).expect("chart pane");
        let pane::Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            panic!("expected initialized KlineChart");
        };
        chart.horizontal_world()
    }

    #[test]
    fn m45_dashboard_large_research_run_cancels_promptly_without_freezing_chart_navigation() {
        use data::chart::kline::viewport::HorizontalWorld;
        use std::sync::Barrier;

        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let ds = data_sources();
        let main = window::Id::unique();
        let win = Window::new(main);
        let resources = SharedChartResources::default();
        let chart_pane = pane_ids(&dash)
            .into_iter()
            .find(|id| dash.panes.get(*id).unwrap().content.kind() == ContentKind::CandlestickChart)
            .expect("chart pane");
        dash.set_focus(main, chart_pane);

        let (dataset, cfg) = build_large_research_fixture(2_000, 42, 2_000);

        let entered_barrier = Arc::new(Barrier::new(2));
        let release_barrier = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered_barrier);
        let release_clone = Arc::clone(&release_barrier);
        dash.set_research_worker_hook(Some(Arc::new(move |_gen| {
            entered_clone.wait();
            release_clone.wait();
        })));

        let job_gen = dash
            .start_research_run(dataset, cfg)
            .expect("start bounded research worker");
        assert!(dash.research_session().is_running());
        assert_eq!(
            dash.research_session().in_flight_generation(),
            Some(job_gen)
        );

        entered_barrier.wait();

        // Cancel via dashboard message while the bounded worker is in-flight.
        let cancel_started = Instant::now();
        let _ = dash.update(Message::ResearchCancel, &win, &ds, &resources);
        assert!(
            cancel_started.elapsed() < std::time::Duration::from_millis(50),
            "cancel must return immediately without freezing UI: {:?}",
            cancel_started.elapsed()
        );
        assert!(!dash.research_session().is_running());
        assert_eq!(dash.research_session().cancelled_jobs_count(), 1);
        assert!(dash.research_session().report().is_none());

        // Immediately send chart navigation input (horizontal pan/zoom) and verify it takes effect.
        let target_world = HorizontalWorld::new(14.0, -42.0);
        let nav_started = Instant::now();
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::PaneEvent(
                    chart_pane,
                    pane::Event::KlineInteraction(pane::KlineChartMessage::Chart(
                        crate::widget::chart::kline::KlineWidgetEvent::HorizontalWorldChanged(
                            target_world,
                        ),
                    )),
                ),
            ),
            &win,
            &ds,
            &resources,
        );
        assert!(
            nav_started.elapsed() < std::time::Duration::from_millis(50),
            "chart navigation must not freeze after cancellation"
        );
        assert_eq!(
            chart_horizontal_world(&dash, main, chart_pane),
            target_world
        );

        // Release the worker and pump: cancelled/stale result must be discarded.
        release_barrier.wait();
        dash.pump_research_until_idle();
        assert!(dash.research_session().report().is_none());
        assert!(dash.research_session().ledger().is_none());
        assert!(dash.research_session().stale_results_discarded_count() >= 1);
    }

    #[test]
    fn m45_dashboard_repeated_seeded_research_runs_produce_byte_identical_ledgers() {
        let mut dash = Dashboard::orderflow();
        let (dataset, cfg) = build_large_research_fixture(180, 31415, 100);

        dash.start_research_run(dataset.clone(), cfg.clone())
            .expect("run 1");
        dash.pump_research_until_idle();
        let ledger_1 = dash
            .research_session()
            .ledger()
            .expect("ledger 1")
            .to_canonical_bytes()
            .expect("bytes 1");

        dash.start_research_run(dataset, cfg).expect("run 2");
        dash.pump_research_until_idle();
        let ledger_2 = dash
            .research_session()
            .ledger()
            .expect("ledger 2")
            .to_canonical_bytes()
            .expect("bytes 2");

        assert_eq!(ledger_1, ledger_2);
    }

    #[test]
    fn m45_dashboard_large_replay_cancel_and_chart_navigation_remain_responsive() {
        use data::chart::kline::viewport::HorizontalWorld;
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayPlayerConfig, ReplayRecorder, ReplayRecorderConfig,
            ReplayStream,
        };
        use std::sync::Barrier;

        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let ds = data_sources();
        let main = window::Id::unique();
        let win = Window::new(main);
        let resources = SharedChartResources::default();
        let chart_pane = pane_ids(&dash)
            .into_iter()
            .find(|id| dash.panes.get(*id).unwrap().content.kind() == ContentKind::CandlestickChart)
            .expect("chart pane");
        dash.set_focus(main, chart_pane);

        let ticker = binance_btc();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("rec");
        let bar_count = 600usize;
        let mut price = 64_000.0_f64;
        for i in 0..bar_count {
            let open_ms = (i as u64) * 60_000;
            let close = price + if i % 2 == 0 { 5.0 } else { -3.0 };
            let bar = Kline::new(
                UnixMs::from_millis(open_ms),
                price,
                price.max(close) + 2.0,
                price.min(close) - 2.0,
                close,
                Volume::BuySell(Qty::from_f64(5.0), Qty::from_f64(3.0)),
                ticker.min_ticksize,
            );
            rec.record(NormalizedEvent::completed_bar(
                instrument,
                units,
                exchange::Timeframe::M1,
                bar,
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(open_ms + 60_000)),
            ))
            .expect("bar");
            price = close;
        }
        let jsonl = rec.finish_segment().to_jsonl().expect("jsonl");
        let stream = ReplayStream::load_jsonl_segments([&jsonl]).expect("stream");
        let config = ReplayPlayerConfig::new(ticker).with_timeframe(exchange::Timeframe::M1);

        dash.load_replay_stream(main, stream, config)
            .expect("load replay stream");

        let entered_barrier = Arc::new(Barrier::new(2));
        let release_barrier = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered_barrier);
        let release_clone = Arc::clone(&release_barrier);
        let target_gen = dash
            .replay_session()
            .player()
            .expect("player")
            .worker_generation()
            + 1;
        dash.set_replay_worker_hook(Some(Arc::new(move |gen_id, _as_of| {
            if gen_id == target_gen {
                entered_clone.wait();
                release_clone.wait();
            }
        })));

        let _ = dash.update(
            Message::ReplaySeek(UnixMs::from_millis((bar_count as u64) * 60_000)),
            &win,
            &ds,
            &resources,
        );
        entered_barrier.wait();

        let cancel_started = Instant::now();
        let _ = dash.update(Message::ReplayCancelScan, &win, &ds, &resources);
        assert!(
            cancel_started.elapsed() < std::time::Duration::from_millis(50),
            "replay scan cancel must return promptly"
        );
        assert!(
            dash.replay_session()
                .player()
                .expect("player")
                .cancelled_jobs_count()
                >= 1
        );

        let target_world = HorizontalWorld::new(16.0, -25.0);
        let _ = dash.update(
            Message::Pane(
                main,
                pane::Message::PaneEvent(
                    chart_pane,
                    pane::Event::KlineInteraction(pane::KlineChartMessage::Chart(
                        crate::widget::chart::kline::KlineWidgetEvent::HorizontalWorldChanged(
                            target_world,
                        ),
                    )),
                ),
            ),
            &win,
            &ds,
            &resources,
        );
        assert_eq!(
            chart_horizontal_world(&dash, main, chart_pane),
            target_world
        );

        release_barrier.wait();
        dash.pump_replay_worker_until_idle();
        assert!(
            dash.replay_session()
                .player()
                .expect("player")
                .stale_results_discarded_count()
                >= 1
        );

        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
    }

    fn build_replay_bar_stream(ticker: TickerInfo, bar_count: usize) -> data::replay::ReplayStream {
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplayStream,
        };

        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("rec");
        let mut price = 64_000.0_f64;
        for i in 0..bar_count {
            let open_ms = (i as u64) * 60_000;
            let close = price + if i % 2 == 0 { 12.0 } else { -6.0 };
            let bar = Kline::new(
                UnixMs::from_millis(open_ms),
                price,
                price.max(close) + 3.0,
                price.min(close) - 3.0,
                close,
                Volume::BuySell(Qty::from_f64(5.0), Qty::from_f64(3.0)),
                ticker.min_ticksize,
            );
            rec.record(NormalizedEvent::completed_bar(
                instrument,
                units,
                exchange::Timeframe::M1,
                bar,
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(open_ms + 60_000)),
            ))
            .expect("bar");
            price = close;
        }
        let jsonl = rec.finish_segment().to_jsonl().expect("jsonl");
        ReplayStream::load_jsonl_segments([&jsonl]).expect("stream")
    }

    #[test]
    fn m45_dashboard_production_tick_delivers_research_ledger_and_paused_seek_worker_scan() {
        use data::replay::{PlaybackState, ReplayPlayerConfig};
        use std::sync::Barrier;

        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let ds = data_sources();
        let main = window::Id::unique();
        let win = Window::new(main);
        let resources = SharedChartResources::default();
        let chart_pane = pane_ids(&dash)
            .into_iter()
            .find(|id| dash.panes.get(*id).unwrap().content.kind() == ContentKind::CandlestickChart)
            .expect("chart pane");
        dash.set_focus(main, chart_pane);

        // Part A: drive research completion strictly via production `Dashboard::tick` (not `pump_until_idle`).
        let (dataset, cfg) = build_large_research_fixture(120, 777, 25);
        dash.start_research_run(dataset, cfg)
            .expect("start research");
        assert!(dash.research_session().is_running());

        for _ in 0..500 {
            let _ = dash.tick(Instant::now(), &ds, main);
            if !dash.research_session().is_running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!dash.research_session().is_running());
        assert!(dash.research_session().report().is_some());
        let ledger = dash
            .research_session()
            .ledger()
            .expect("Dashboard::tick must deliver research ledger");
        assert!(!ledger.entries.is_empty());

        // Part B: replay seek-while-paused lands `painted_worker_scan` via `Dashboard::tick` -> `sync_replay_panes`.
        let ticker = binance_btc();
        let bar_count = 40usize;
        let stream = build_replay_bar_stream(ticker, bar_count);
        let config = ReplayPlayerConfig::new(ticker).with_timeframe(exchange::Timeframe::M1);
        dash.load_replay_stream(main, stream, config)
            .expect("load replay stream");
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered);
        let release_clone = Arc::clone(&release);
        let target_gen = dash
            .replay_session()
            .player()
            .expect("player")
            .worker_generation()
            + 1;
        dash.set_replay_worker_hook(Some(Arc::new(move |gen_id, _as_of| {
            if gen_id == target_gen {
                entered_clone.wait();
                release_clone.wait();
            }
        })));

        let seek_target = UnixMs::from_millis((bar_count as u64) * 60_000);
        let _ = dash.update(Message::ReplaySeek(seek_target), &win, &ds, &resources);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));
        entered.wait();
        assert!(dash.replay_session().painted_worker_scan().is_none());
        release.wait();

        for _ in 0..500 {
            let _ = dash.tick(Instant::now(), &ds, main);
            if dash.replay_session().painted_worker_scan().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));
        let session_scan = dash
            .replay_session()
            .painted_worker_scan()
            .expect("paused seek must land worker scan via Dashboard::tick");
        assert_eq!(session_scan.generation, target_gen);
        assert_eq!(session_scan.as_of, seek_target);

        let pane_state = dash.panes.get(chart_pane).expect("chart pane");
        let pane::Content::Kline {
            chart: Some(chart), ..
        } = &pane_state.content
        else {
            panic!("expected initialized KlineChart");
        };
        let chart_scan = chart
            .replay_worker_scan()
            .expect("sync_replay_panes must push painted_worker_scan to KlineChart");
        assert_eq!(chart_scan, session_scan);
    }

    #[test]
    fn m45_dashboard_research_bounded_worker_supersedes_and_keeps_worker_count_one() {
        use std::sync::Barrier;

        let mut dash = Dashboard::orderflow();
        let ds = data_sources();
        let main = window::Id::unique();

        let (dataset_1, mut cfg_1) = build_large_research_fixture(1_500, 11, 1_500);
        cfg_1.run_id = "run-1-superseded".to_owned();
        let (dataset_2, mut cfg_2) = build_large_research_fixture(120, 22, 20);
        cfg_2.run_id = "run-2-winner".to_owned();

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered);
        let release_clone = Arc::clone(&release);
        dash.set_research_worker_hook(Some(Arc::new(move |gen_id| {
            if gen_id == 1 {
                entered_clone.wait();
                release_clone.wait();
            }
        })));

        let gen_1 = dash
            .start_research_run(dataset_1, cfg_1)
            .expect("start run 1");
        assert_eq!(dash.research_session().worker_count(), 1);
        entered.wait();

        // Start run 2 while run 1 is active: must supersede without spawning a 2nd thread.
        let gen_2 = dash
            .start_research_run(dataset_2, cfg_2)
            .expect("start run 2");
        assert!(gen_2 > gen_1);
        assert_eq!(dash.research_session().worker_count(), 1);
        assert_eq!(dash.research_session().cancelled_jobs_count(), 1);
        assert_eq!(dash.research_session().in_flight_generation(), Some(gen_2));

        release.wait();

        for _ in 0..500 {
            let _ = dash.tick(Instant::now(), &ds, main);
            if !dash.research_session().is_running() && dash.research_session().ledger().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(dash.research_session().worker_count(), 1);
        assert!(dash.research_session().stale_results_discarded_count() >= 1);
        assert_eq!(
            dash.research_session()
                .report()
                .expect("run 2 report")
                .run_config
                .run_id,
            "run-2-winner"
        );
        assert!(dash.research_session().ledger().is_some());
    }

    #[test]
    fn m45_dashboard_research_and_replay_cancel_reachable_from_drawer_messages() {
        use std::sync::Barrier;

        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let ds = data_sources();
        let main = window::Id::unique();
        let win = Window::new(main);
        let resources = SharedChartResources::default();

        // Open Research drawer via production message and verify honest idle surface.
        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Research),
            &win,
            &ds,
            &resources,
        );
        assert_eq!(dash.drawer_open_kind(), Some(DrawerKind::Research));
        let idle_surface = dash
            .drawer_surfaces()
            .into_iter()
            .find(|s| s.kind == DrawerKind::Research)
            .expect("research surface");
        assert!(!idle_surface.availability.contains("no research workspace"));
        let _ = dash.research_drawer_content();

        // Start fixture run from drawer message while blocked at barrier, then cancel via update().
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered);
        let release_clone = Arc::clone(&release);
        dash.set_research_worker_hook(Some(Arc::new(move |gen_id| {
            if gen_id == 1 {
                entered_clone.wait();
                release_clone.wait();
            }
        })));

        let _ = dash.update(Message::ResearchStartFixture, &win, &ds, &resources);
        assert!(dash.research_session().is_running());
        let active_surface = dash
            .drawer_surfaces()
            .into_iter()
            .find(|s| s.kind == DrawerKind::Research)
            .expect("active research surface");
        assert!(active_surface.availability.contains("active"));
        let _ = dash.research_drawer_content();
        entered.wait();

        let _ = dash.update(Message::ResearchCancel, &win, &ds, &resources);
        assert!(!dash.research_session().is_running());
        assert_eq!(dash.research_session().cancelled_jobs_count(), 1);
        release.wait();

        for _ in 0..200 {
            let _ = dash.tick(Instant::now(), &ds, main);
            if dash.research_session().stale_results_discarded_count() >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(dash.research_session().stale_results_discarded_count() >= 1);
        assert!(dash.research_session().ledger().is_none());

        // Switch to Replay drawer via production message, load demo fixture, seek with hook, and cancel via update().
        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        assert_eq!(dash.drawer_open_kind(), Some(DrawerKind::Replay));
        let _ = dash.update(Message::ReplayLoadDemoFixture, &win, &ds, &resources);
        assert!(dash.replay_is_active());

        // Loading starts a scan of its own. While that one is in flight the seek below would
        // only queue its scan for a later tick, and the hook barrier would never be reached.
        let scan_pending = |dash: &Dashboard| {
            let player = dash.replay_session().player().expect("player");
            player.scan_pending()
        };
        for _ in 0..1_000 {
            if !scan_pending(&dash) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
            let _ = dash.tick(Instant::now(), &ds, main);
        }
        assert!(!scan_pending(&dash));

        let r_entered = Arc::new(Barrier::new(2));
        let r_release = Arc::new(Barrier::new(2));
        let r_entered_clone = Arc::clone(&r_entered);
        let r_release_clone = Arc::clone(&r_release);
        let target_gen = dash
            .replay_session()
            .player()
            .expect("player")
            .worker_generation()
            + 1;
        dash.set_replay_worker_hook(Some(Arc::new(move |gen_id, _as_of| {
            if gen_id == target_gen {
                r_entered_clone.wait();
                r_release_clone.wait();
            }
        })));

        let seek_at = dash
            .replay_session()
            .player()
            .expect("player")
            .clock()
            .saturating_add(60_000);
        let _ = dash.update(Message::ReplaySeek(seek_at), &win, &ds, &resources);
        r_entered.wait();
        let _ = dash.replay_drawer_content();

        let _ = dash.update(Message::ReplayCancelScan, &win, &ds, &resources);
        assert!(
            dash.replay_session()
                .player()
                .expect("player")
                .cancelled_jobs_count()
                >= 1
        );
        r_release.wait();

        for _ in 0..200 {
            let _ = dash.tick(Instant::now(), &ds, main);
            if dash
                .replay_session()
                .player()
                .expect("player")
                .stale_results_discarded_count()
                >= 1
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            dash.replay_session()
                .player()
                .expect("player")
                .stale_results_discarded_count()
                >= 1
        );
        assert!(dash.replay_session().painted_worker_scan().is_none());
    }

    #[test]
    fn trade_batch_with_prev_matching_last_is_not_a_sequence_gap() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();
        select_pane(
            &mut dash,
            &ds,
            main,
            pane,
            binance,
            ContentKind::TimeAndSales,
        );
        let gen0 = pane_generation(&dash, main, pane);

        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(100.0, false)],
            meta(gen0, binance, Some(100), None, UpdateCoverage::Complete),
        );
        // A normal Binance batch of three trades: seq 103 with prev 100 == last.
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[
                native_trade(101.0, false),
                native_trade(102.0, false),
                native_trade(103.0, false),
            ],
            meta(
                gen0,
                binance,
                Some(103),
                Some(100),
                UpdateCoverage::Complete,
            ),
        );

        let snap = ui(&dash, main, pane);
        assert_eq!(
            snap.analytics_status,
            data::snapshot::AnalyticsStatus::Active
        );
        assert_eq!(snap.rejected_count, 0);
        assert_eq!(snap.coverage, Some(UpdateCoverage::Complete));
    }

    #[test]
    fn trade_gap_still_pauses_when_prev_differs_or_jumps_without_prev() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();
        select_pane(
            &mut dash,
            &ds,
            main,
            pane,
            binance,
            ContentKind::TimeAndSales,
        );
        let gen0 = pane_generation(&dash, main, pane);

        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(100.0, false)],
            meta(gen0, binance, Some(100), None, UpdateCoverage::Complete),
        );
        // prev 101 does not equal last 100: a real gap.
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(101.0, false)],
            meta(
                gen0,
                binance,
                Some(103),
                Some(101),
                UpdateCoverage::Complete,
            ),
        );
        let snap = ui(&dash, main, pane);
        assert!(matches!(
            snap.analytics_status,
            data::snapshot::AnalyticsStatus::PausedOnGap { .. }
        ));
        assert_eq!(snap.rejected_count, 1);

        // No prev: seq 106 jumps past last 103 + 1, so it is a gap.
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(102.0, false)],
            meta(gen0, binance, Some(106), None, UpdateCoverage::Complete),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.rejected_count, 2);
        assert_eq!(snap.coverage, Some(UpdateCoverage::Gapped));
    }

    #[test]
    fn studies_resume_on_the_first_contiguous_batch_after_a_lost_trade() {
        for kind in [ContentKind::TimeAndSales, ContentKind::CandlestickChart] {
            let mut dash = Dashboard::blank();
            let ds = data_sources();
            let main = window::Id::unique();
            let pane = pane_ids(&dash)[0];
            let binance = binance_btc();
            select_pane(&mut dash, &ds, main, pane, binance, kind);
            let gen0 = pane_generation(&dash, main, pane);
            let mut feed = |price: f64, seq: u64, prev: Option<u64>, coverage| {
                feed_trades(
                    &mut dash,
                    main,
                    pane,
                    binance,
                    &[native_trade(price, false)],
                    meta(gen0, binance, Some(seq), prev, coverage),
                );
                ui(&dash, main, pane)
            };

            feed(100.0, 100, None, UpdateCoverage::Complete);
            // Trade 101 is lost, so the batch with 102 reports the gap.
            let snap = feed(101.0, 102, Some(100), UpdateCoverage::Gapped);
            assert!(
                matches!(
                    snap.analytics_status,
                    data::snapshot::AnalyticsStatus::PausedOnGap { .. }
                ),
                "{kind:?}"
            );

            // Trade 101 never arrives; the feed goes on without a new gap.
            let snap = feed(102.0, 103, Some(102), UpdateCoverage::Complete);
            assert_eq!(
                snap.analytics_status,
                data::snapshot::AnalyticsStatus::Active,
                "{kind:?}"
            );
            assert_eq!(snap.rejected_count, 1, "{kind:?}");
        }
    }

    #[test]
    fn studies_resume_without_trade_numbers_on_the_next_complete_batch() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let bybit = bybit_btc();
        select_pane(&mut dash, &ds, main, pane, bybit, ContentKind::TimeAndSales);
        let gen0 = pane_generation(&dash, main, pane);
        let mut feed = |coverage| {
            feed_trades(
                &mut dash,
                main,
                pane,
                bybit,
                &[native_trade(100.0, false)],
                meta(gen0, bybit, None, None, coverage),
            );
            ui(&dash, main, pane).analytics_status.is_paused()
        };
        assert!(!feed(UpdateCoverage::Complete));
        assert!(feed(UpdateCoverage::Gapped));
        assert!(!feed(UpdateCoverage::Complete));
    }

    #[test]
    fn a_book_snapshot_does_not_hide_missing_trades() {
        for kind in [ContentKind::Ladder, ContentKind::ShaderHeatmap] {
            let mut dash = Dashboard::blank();
            let ds = data_sources();
            let main = window::Id::unique();
            let pane = pane_ids(&dash)[0];
            let binance = binance_btc();
            select_pane(&mut dash, &ds, main, pane, binance, kind);
            let gen0 = pane_generation(&dash, main, pane);
            let snapshot = |dash: &mut Dashboard, seq| {
                feed_depth(
                    dash,
                    main,
                    pane,
                    binance,
                    &depth(99.0, 101.0),
                    meta(gen0, binance, Some(seq), None, UpdateCoverage::Snapshot),
                );
            };
            let trade = |dash: &mut Dashboard, seq, prev, coverage| {
                feed_trades(
                    dash,
                    main,
                    pane,
                    binance,
                    &[native_trade(100.0, false)],
                    meta(gen0, binance, Some(seq), prev, coverage),
                );
            };
            snapshot(&mut dash, 10);
            trade(&mut dash, 100, None, UpdateCoverage::Complete);
            assert!(!ui(&dash, main, pane).analytics_status.is_paused());
            trade(&mut dash, 102, Some(100), UpdateCoverage::Gapped);
            snapshot(&mut dash, 20);
            let snap = ui(&dash, main, pane);
            assert!(snap.analytics_status.is_paused(), "{kind:?}");
            trade(&mut dash, 103, Some(102), UpdateCoverage::Complete);
            let snap = ui(&dash, main, pane);
            assert!(!snap.analytics_status.is_paused(), "{kind:?}");
        }
    }

    #[test]
    fn ladder_trade_gap_does_not_force_depth_resync() {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let pane = pane_ids(&dash)[0];
        let binance = binance_btc();
        select_pane(&mut dash, &ds, main, pane, binance, ContentKind::Ladder);
        let gen0 = pane_generation(&dash, main, pane);

        feed_depth(
            &mut dash,
            main,
            pane,
            binance,
            &depth(99.0, 101.0),
            meta(gen0, binance, Some(10), None, UpdateCoverage::Snapshot),
        );
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(100.0, false)],
            meta(gen0, binance, Some(100), None, UpdateCoverage::Complete),
        );
        // Trade gap (prev 101 != last 100): depth is not affected, so it stays synced.
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(101.0, false)],
            meta(
                gen0,
                binance,
                Some(103),
                Some(101),
                UpdateCoverage::Complete,
            ),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
        assert!(matches!(
            snap.analytics_status,
            data::snapshot::AnalyticsStatus::PausedOnGap { .. }
        ));

        // Contiguous trades resume analytics without a depth snapshot.
        feed_trades(
            &mut dash,
            main,
            pane,
            binance,
            &[native_trade(102.0, false)],
            meta(
                gen0,
                binance,
                Some(104),
                Some(103),
                UpdateCoverage::Complete,
            ),
        );
        let snap = ui(&dash, main, pane);
        assert_eq!(snap.depth_sync, DepthSyncStatus::Synced);
        assert_eq!(
            snap.analytics_status,
            data::snapshot::AnalyticsStatus::Active
        );
    }

    fn research_marks_requested(
        dash: &Dashboard,
        main: window::Id,
        pane_id: pane_grid::Pane,
    ) -> bool {
        let state = dash.get_pane(main, main, pane_id).expect("pane exists");
        matches!(
            &state.content,
            pane::Content::Kline { chart: Some(chart), .. } if chart.research_trade_marks().is_some()
        )
    }

    #[test]
    fn research_trade_marks_reach_only_live_charts() {
        use data::chart::Basis;
        use data::research::TradeDirection;
        use data::research::trade_marks::{TradeMark, TradeMarks};
        use exchange::adapter::{MarketKind, Venue};

        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let (_scanner, live_chart, demo_chart, _, _, _) =
            setup_scanner_with_btc_and_eth_zones(&mut dash, &ds, main);
        select_pane(
            &mut dash,
            &ds,
            main,
            demo_chart,
            binance_btc(),
            ContentKind::CandlestickChart,
        );
        let basis = match &dash.get_pane(main, main, live_chart).expect("pane").content {
            pane::Content::Kline {
                chart: Some(chart), ..
            } => chart.basis(),
            _ => panic!("kline chart expected"),
        };
        let Basis::Time(timeframe) = basis else {
            panic!("time chart expected");
        };
        let mark = TradeMark {
            entry_time: UnixMs::new(3_600_000),
            entry_price: 100.0,
            exit_time: UnixMs::new(7_200_000),
            exit_price: 101.0,
            exit_at_open: false,
            direction: TradeDirection::Long,
            net_bps: 4.0,
        };
        let marks = TradeMarks::new(
            "Test".to_owned(),
            "BTCUSDT",
            MarketKind::LinearPerps,
            Venue::Binance,
            timeframe,
            false,
            vec![mark],
        );
        dash.research_lab
            .set_trade_marks_for_test(Some(Arc::new(marks)));

        let set_feed = |dash: &mut Dashboard, pane_id, source: FeedSource| {
            let state = dash.get_mut_pane(main, main, pane_id).expect("pane exists");
            state.set_feed_source(source, 1);
        };
        set_feed(&mut dash, live_chart, FeedSource::Live { connected: true });
        set_feed(&mut dash, demo_chart, FeedSource::Demo);
        dash.sync_research_trade_marks();
        assert!(research_marks_requested(&dash, main, live_chart));
        assert!(!research_marks_requested(&dash, main, demo_chart));

        set_feed(&mut dash, demo_chart, FeedSource::Replay);
        dash.sync_research_trade_marks();
        assert!(!research_marks_requested(&dash, main, demo_chart));

        set_feed(&mut dash, demo_chart, FeedSource::Live { connected: true });
        dash.sync_research_trade_marks();
        assert!(research_marks_requested(&dash, main, demo_chart));

        dash.research_lab.set_trade_marks_for_test(None);
        dash.sync_research_trade_marks();
        assert!(!research_marks_requested(&dash, main, live_chart));
        assert!(!research_marks_requested(&dash, main, demo_chart));
    }

    fn binance_eth() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn send(dash: &mut Dashboard, ds: &DataSources, main: window::Id, message: Message) {
        let _ = dash.update(
            message,
            &Window::new(main),
            ds,
            &SharedChartResources::default(),
        );
    }

    /// Dashboard with a live paper account and two candlestick charts:
    /// the first pane shows BTC, the second ETH. Focus is on the BTC pane.
    fn ticket_fixture() -> (
        Dashboard,
        DataSources,
        window::Id,
        pane_grid::Pane,
        pane_grid::Pane,
    ) {
        let mut dash = Dashboard::blank();
        let ds = data_sources();
        let main = window::Id::unique();
        let panes = pane_ids(&dash);
        let (btc_pane, eth_pane) = (panes[0], panes[1]);
        select_pane(
            &mut dash,
            &ds,
            main,
            btc_pane,
            binance_btc(),
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            btc_pane,
            binance_btc(),
            ContentKind::CandlestickChart,
        );
        dash.init_paper_session(
            data::paper::PaperConfig::new(100_000_000, 5).expect("config"),
            UnixMs::new(1_000),
        )
        .expect("init");
        dash.use_live_account_for_tests();
        for ticker in [binance_btc(), binance_eth()] {
            dash.paper
                .on_market_quote(paper_quote(ticker, 1_000, 104.0, 105.0), None, None)
                .expect("quote");
        }
        (dash, ds, main, btc_pane, eth_pane)
    }

    #[test]
    fn ticket_follows_focused_chart_and_clears_typed_form() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperQtyChanged("2".to_string()),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperPriceChanged("100".to_string()),
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_btc()));

        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_eth()));
        assert_eq!(dash.paper.qty_input(), "");
        assert_eq!(dash.paper.price_input(), "");
    }

    #[test]
    fn submit_refused_when_ticket_symbol_changed() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperKindChanged(orders::TicketOrderKind::Limit),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperQtyChanged("1".to_string()),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperPriceChanged("100".to_string()),
        );
        let orders_before = dash.paper.ledger_entries().len();

        // The row was drawn for BTC; the focus has since moved to ETH.
        let err = dash
            .submit_paper_ticket_shown(Some(binance_btc().instrument_id()))
            .expect_err("symbol changed");
        assert!(err.contains("now shows"), "{err}");
        assert_eq!(dash.paper.ledger_entries().len(), orders_before);
    }

    #[test]
    fn pin_keeps_symbol_after_focus_moves() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        send(&mut dash, &ds, main, Message::PaperToggleTicketPin);
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_btc()));
    }

    #[test]
    fn unpin_goes_back_to_focused_chart() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        send(&mut dash, &ds, main, Message::PaperToggleTicketPin);
        send(&mut dash, &ds, main, Message::PaperToggleTicketPin);
        assert_eq!(dash.paper.ticket_target(), orders::TicketTarget::Follow);
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_eth()));
    }

    #[test]
    fn stop_and_target_cleared_on_symbol_change() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperDesk(paper_desk::Message::StopChanged("95".to_string())),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperDesk(paper_desk::Message::TargetChanged("150".to_string())),
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper.desk.bracket_levels(), Ok((None, None)));
    }

    #[test]
    fn side_and_kind_kept_on_symbol_change() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperSideChanged(data::paper::PaperOrderSide::Sell),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperKindChanged(orders::TicketOrderKind::Limit),
        );
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper.side(), data::paper::PaperOrderSide::Sell);
        assert_eq!(dash.paper.kind(), orders::TicketOrderKind::Limit);
    }

    #[test]
    fn set_ticket_ticker_pins_past_focus_change() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        dash.paper.set_ticket_ticker(Some(binance_btc()));
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_btc()));
    }

    #[test]
    fn chart_changing_symbol_clears_form_at_once() {
        let (mut dash, ds, main, btc_pane, _) = ticket_fixture();
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperQtyChanged("2".to_string()),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperPriceChanged("100".to_string()),
        );
        // The focused BTC pane switches its symbol to ETH.
        select_pane(
            &mut dash,
            &ds,
            main,
            btc_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_eth()));
        assert_eq!(dash.paper.qty_input(), "");
        assert_eq!(dash.paper.price_input(), "");
    }

    #[test]
    fn price_typed_after_symbol_change_is_kept() {
        let (mut dash, ds, main, btc_pane, _) = ticket_fixture();
        select_pane(
            &mut dash,
            &ds,
            main,
            btc_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperPriceChanged("101".to_string()),
        );
        assert_eq!(dash.paper.price_input(), "101");
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_eth()));
    }

    #[test]
    fn submitting_twice_does_not_pin_ticket() {
        let (mut dash, ds, main, _, eth_pane) = ticket_fixture();
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperKindChanged(orders::TicketOrderKind::Limit),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperQtyChanged("0.5".to_string()),
        );
        send(
            &mut dash,
            &ds,
            main,
            Message::PaperPriceChanged("100".to_string()),
        );
        for _ in 0..2 {
            send(
                &mut dash,
                &ds,
                main,
                Message::PaperSubmitTicket(Some(binance_btc().instrument_id())),
            );
            assert_eq!(dash.paper.error(), None);
        }
        assert_eq!(dash.paper.ticket_target(), orders::TicketTarget::Follow);
        select_pane(
            &mut dash,
            &ds,
            main,
            eth_pane,
            binance_eth(),
            ContentKind::CandlestickChart,
        );
        assert_eq!(dash.paper_ticket_instrument(), Some(binance_eth()));
    }
}
