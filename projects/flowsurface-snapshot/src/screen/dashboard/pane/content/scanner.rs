use crate::connector::fetcher::{FetchRange, FetchSpec};
use crate::screen::dashboard::pane::ChartAction;
use data::config::timezone::TimeLabelKind;
use data::scanner::{
    AlertAvailability, AlertEngine, AlertHistoryEntry, AlertRule, AlertRuleError, AlertRuleKey,
    AlertUnavailableReason, MAX_ALERT_HISTORY, MAX_ALERT_RULES, ObservedZoneTransition,
    OrderBlockConfig, OrderBlockState, ScannerBar, check_alert_availability, distance_contribution,
    distance_ticks, flow_contribution, format_optional_session, freshness_contribution, scan_bars,
};
use exchange::{
    InstrumentId, Kline, SessionTag, TickerInfo, Timeframe, Trade, UnixMs, UpdateCoverage,
    UpdateMeta, adapter::StreamKind, unit::Price,
};

use iced::{
    Element, Length,
    widget::{button, column, container, row, rule, scrollable, text},
};
use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::Instant;

/// Hard bound on the scanner watchlist. `desired_streams` can therefore
/// never grow past one trade stream per entry here.
pub const MAX_WATCHLIST_TICKERS: usize = 16;
/// Hard bound on seeded zones held by one scanner pane.
pub const MAX_SEEDED_ZONES: usize = 64;
/// Timeframe of the kline series the scanner subscribes to and scans for
/// order blocks (the same default the candlestick panes use).
pub const SCANNER_TIMEFRAME: Timeframe = Timeframe::M5;
/// Hard bound on buffered bars per (ticker, timeframe) series. Older bars
/// are dropped from the front; scanning never touches more than this.
pub const MAX_SERIES_BARS: usize = 256;
/// Prefix of zone ids produced by the production scan of ingested
/// klines, as opposed to zones seeded directly via [`Scanner::seed_zone`].
const PROD_ZONE_PREFIX: &str = "prod:";

/// Explicit label for a value the scanner genuinely does not have. Missing
/// coverage/reason/age/flow are shown with this marker, never as a blank
/// string and never as a fabricated `0`.
pub const MISSING_LABEL: &str = "— missing";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    ToggleCollapsed,
    RowSelected(ZoneSelection),
    SelectAlertTransition(OrderBlockState),
    AddRuleForSelectedZone,
    ToggleRuleEnabled(u64),
    ToggleRuleMuted(u64),
    DeleteRule(u64),
}

/// Stable identity of a ranked scanner row. Selection is keyed by
/// zone identity — never by rank or list index — so a re-sort,
/// refresh, or rescan cannot move the selection to a different zone
/// that merely inherits the selected row's old position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneSelection {
    pub zone_id: String,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
}

impl ZoneSelection {
    pub fn from_row(row: &RankedRow) -> Self {
        Self {
            zone_id: row.zone_id.clone(),
            instrument: row.instrument,
            timeframe: row.timeframe,
        }
    }

    pub fn from_zone(zone: &SeededZone) -> Self {
        Self {
            zone_id: zone.id.clone(),
            instrument: zone.instrument(),
            timeframe: zone.timeframe,
        }
    }
}

/// A selected zone resolved to its current exact price bounds. The
/// bounds are derived from the zone currently held by the scanner,
/// so a rescan that rebuilds the same zone re-publishes its exact
/// bounds rather than a stale snapshot from selection time.
#[derive(Debug, Clone, PartialEq)]
pub struct ZoneHighlight {
    pub zone_id: String,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub lower: Price,
    pub upper: Price,
}

impl ZoneHighlight {
    pub fn from_zone(zone: &SeededZone) -> Self {
        Self {
            zone_id: zone.id.clone(),
            instrument: zone.instrument(),
            timeframe: zone.timeframe,
            lower: zone.lower,
            upper: zone.upper,
        }
    }

    pub fn selection(&self) -> ZoneSelection {
        ZoneSelection {
            zone_id: self.zone_id.clone(),
            instrument: self.instrument,
            timeframe: self.timeframe,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.lower.units <= self.upper.units
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScannerError {
    TooManyTickers,
    TooManyZones,
    InvalidBounds,
    DuplicateZone,
}

/// A zone seeded into the scanner (e.g. from a prior scan / watchlist).
#[derive(Debug, Clone, PartialEq)]
pub struct SeededZone {
    pub id: String,
    pub ticker_info: TickerInfo,
    pub timeframe: Timeframe,
    pub lower: Price,
    pub upper: Price,
    pub generation: Option<u64>,
    pub session: Option<SessionTag>,
    pub coverage: Option<UpdateCoverage>,
    pub stale: bool,
    pub reason: Option<String>,
    /// Observed net flow in qty atomic units (buys minus sells). `None`
    /// means no flow was observed for this zone yet.
    pub observed_flow_units: Option<i64>,
    pub last_price: Option<Price>,
    pub last_seen_ms: Option<UnixMs>,
}

impl SeededZone {
    pub fn new(
        id: impl Into<String>,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        lower: Price,
        upper: Price,
    ) -> Self {
        Self {
            id: id.into(),
            ticker_info,
            timeframe,
            lower,
            upper,
            generation: None,
            session: None,
            coverage: None,
            stale: false,
            reason: None,
            observed_flow_units: None,
            last_price: None,
            last_seen_ms: None,
        }
    }

    pub fn instrument(&self) -> InstrumentId {
        self.ticker_info.instrument_id()
    }

    pub fn is_valid(&self) -> bool {
        self.lower.units <= self.upper.units
    }

    fn age_ms(&self, now_ms: u64) -> Option<u64> {
        self.last_seen_ms
            .map(|seen| now_ms.saturating_sub(seen.as_u64()))
    }

    fn distance_ticks(&self) -> Option<u64> {
        let price = self.last_price?;
        Some(distance_ticks(
            price,
            self.lower,
            self.upper,
            self.ticker_info.min_ticksize,
        ))
    }

    pub fn seeded_line(&self, now_ms: u64) -> String {
        let gen_label = self.generation.map_or_else(
            || data::scanner::UNAVAILABLE_LABEL.to_string(),
            |g| g.to_string(),
        );
        format!(
            "{} {} {} [{}..{}] age {} | coverage {} | reason {} | flow {} | gen {} | session {}",
            self.id,
            self.instrument(),
            self.timeframe,
            self.lower.to_string(self.ticker_info.min_ticksize),
            self.upper.to_string(self.ticker_info.min_ticksize),
            age_label(self.age_ms(now_ms)),
            coverage_label(self.coverage),
            reason_label(self.reason.as_deref()),
            self.observed_flow_units
                .map_or_else(|| MISSING_LABEL.to_string(), |units| units.to_string()),
            gen_label,
            format_optional_session(self.session),
        )
    }
}

pub fn coverage_label(coverage: Option<UpdateCoverage>) -> String {
    coverage.map_or_else(|| MISSING_LABEL.to_string(), |c| c.to_string())
}

pub fn reason_label(reason: Option<&str>) -> String {
    match reason {
        Some(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => MISSING_LABEL.to_string(),
    }
}

pub fn age_label(age_ms: Option<u64>) -> String {
    age_ms.map_or_else(|| MISSING_LABEL.to_string(), |age| format!("{age}ms"))
}

/// One zone after scoring. Every contribution is exposed separately; a
/// `None` contribution was not observed and is excluded from `total`
/// (flagged by `total_is_partial`), never silently counted as zero.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedRow {
    pub rank: usize,
    pub zone_id: String,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub lower: Price,
    pub upper: Price,
    pub min_ticksize: exchange::unit::MinTicksize,
    pub generation: Option<u64>,
    pub session: Option<SessionTag>,
    pub stale: bool,
    pub distance_ticks: Option<u64>,
    pub age_ms: Option<u64>,
    pub coverage: Option<UpdateCoverage>,
    pub reason: Option<String>,
    pub observed_flow_units: Option<i64>,
    pub distance_contribution: Option<i64>,
    pub freshness_contribution: Option<i64>,
    pub flow_contribution: Option<i64>,
    /// Sum of the contributions that were actually observed.
    pub total: i64,
    pub total_is_partial: bool,
}

impl RankedRow {
    /// The row as a trader reads it; `summary_line` holds the arithmetic.
    pub fn headline(&self) -> String {
        // "order-block Bullish Fresh origin@... confirmed@..." without its times.
        let what = self.reason.as_deref().map_or_else(
            || "zone".to_string(),
            |reason| {
                reason
                    .split_whitespace()
                    .take_while(|word| !word.contains('@'))
                    .collect::<Vec<_>>()
                    .join(" ")
            },
        );
        let distance = self.distance_ticks.map_or_else(
            || "distance unknown".to_string(),
            |ticks| {
                let away = ticks as f64 * self.min_ticksize.as_f64();
                format!("{} away", data::util::abbr_large_numbers(away))
            },
        );
        let stale = if self.stale { " · STALE" } else { "" };
        format!(
            "#{} {} {}  {} to {}\n{what} · {distance}{stale}",
            self.rank,
            self.instrument,
            self.timeframe,
            self.lower.to_string(self.min_ticksize),
            self.upper.to_string(self.min_ticksize),
        )
    }

    /// The visible arithmetic: each observed contribution, plus the total
    /// they sum to. Missing pieces are marked excluded, not shown as 0.
    pub fn summary_line(&self) -> String {
        let distance = match (self.distance_ticks, self.distance_contribution) {
            (Some(ticks), Some(points)) => format!("dist {ticks}t ({points:+})"),
            _ => "dist — missing (excluded)".to_string(),
        };
        let freshness = match self.freshness_contribution {
            Some(points) => format!("fresh {} ({points:+})", age_label(self.age_ms)),
            None => "fresh — missing (excluded)".to_string(),
        };
        let flow = match (self.observed_flow_units, self.flow_contribution) {
            (Some(units), Some(points)) => format!("flow {units} ({points:+})"),
            _ => "flow — missing (excluded)".to_string(),
        };
        let total = if self.total_is_partial {
            format!("partial total {}", self.total)
        } else {
            format!("total {}", self.total)
        };
        let gen_label = self.generation.map_or_else(
            || data::scanner::UNAVAILABLE_LABEL.to_string(),
            |g| g.to_string(),
        );
        let stale_tag = if self.stale { " | STALE" } else { "" };
        format!(
            "#{} {} {} [{}..{}] {distance} + {freshness} + {flow} = {total} | coverage {} | reason {} | gen {gen_label}{} | session {}",
            self.rank,
            self.instrument,
            self.timeframe,
            self.lower.to_string(self.min_ticksize),
            self.upper.to_string(self.min_ticksize),
            coverage_label(self.coverage),
            reason_label(self.reason.as_deref()),
            stale_tag,
            format_optional_session(self.session),
        )
    }
}

/// One buffered kline series for a watchlist ticker at
/// [`SCANNER_TIMEFRAME`]. Bars are contiguous (a time gap resets the
/// buffer) so detection never splices across missing bars.
#[derive(Debug, Clone)]
struct ScannerSeries {
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    bars: Vec<Kline>,
}

type SeedKey = (InstrumentId, Timeframe);

struct ScanJob {
    generation: u64,
    series: Vec<ScannerSeries>,
    zones: Vec<SeededZone>,
    subscription_gen_by_instrument: Vec<(InstrumentId, u64)>,
    coverage_by_instrument: Vec<(InstrumentId, UpdateCoverage)>,
    flow_by_instrument: Vec<(InstrumentId, i64)>,
    now_ms: u64,
}

struct ScanResult {
    generation: u64,
    snapshot_time: Option<UnixMs>,
    zones: Vec<SeededZone>,
    ranked: Vec<RankedRow>,
    transitions: Vec<ObservedZoneTransition>,
}

pub struct Scanner {
    collapsed: bool,
    watchlist: Vec<TickerInfo>,
    zones: Vec<SeededZone>,
    series: Vec<ScannerSeries>,
    subscription_gen_by_instrument: Vec<(InstrumentId, u64)>,
    session_by_instrument: Vec<(InstrumentId, SessionTag)>,
    /// Last coverage observed per instrument (bounded by the watchlist,
    /// since only desired streams are ever observed). Used to tag
    /// production-seeded zones created by the same update.
    coverage_by_instrument: Vec<(InstrumentId, UpdateCoverage)>,
    /// Net observed flow per instrument, kept even before a zone for
    /// that instrument exists (e.g. historical/demo trades landing
    /// ahead of the scan that creates the zone).
    flow_by_instrument: Vec<(InstrumentId, i64)>,
    event_lag_ms: Option<u64>,
    event_lag_samples: u64,
    analytics_paused: bool,
    last_tick: Instant,
    // Historical-seeding fetch state (see `take_seed_fetch_specs`).
    seeded_keys: Vec<SeedKey>,
    pending_seed_requests: Vec<(uuid::Uuid, SeedKey)>,
    failed_seed_keys: Vec<(SeedKey, Instant)>,
    // Bounded single-flight scan worker: one owned thread behind a
    // capacity-1 sync channel. `BackgroundJob` in pane.rs launches via
    // `tokio::task::spawn_blocking` inside an iced `Task`, which cannot
    // be driven from the pane-state tick/test path, so the panel owns
    // this thread instead (the documented fallback). Ingest only
    // buffers + marks dirty; `pump_worker` (called from tick /
    // background_task / invalidate) polls results and launches at most
    // one job while none is in flight.
    /// Selected ranked row, by zone identity (see [`ZoneSelection`]).
    selected_zone: Option<ZoneSelection>,
    generation: u64,
    dirty: bool,
    in_flight: Option<u64>,
    coalesced_count: u64,
    discarded_count: u64,
    cached_ranked: Vec<RankedRow>,
    ranking_snapshots: BTreeMap<UnixMs, Vec<RankedRow>>,
    latest_ranked_time: Option<UnixMs>,
    alert_engine: AlertEngine,
    pending_alert_transition: OrderBlockState,
    last_observed_transitions: Vec<ObservedZoneTransition>,
    job_tx: Option<SyncSender<ScanJob>>,
    result_rx: Option<Receiver<ScanResult>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Scanner {
    fn drop(&mut self) {
        // Close both channels first so a worker blocked on recv/send
        // wakes and exits, then join.
        if let Some(tx) = self.job_tx.take() {
            drop(tx);
        }
        if let Some(rx) = self.result_rx.take() {
            drop(rx);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

type ScanWorkerHandles = (
    Option<SyncSender<ScanJob>>,
    Option<Receiver<ScanResult>>,
    Option<std::thread::JoinHandle<()>>,
);

fn spawn_scan_worker() -> ScanWorkerHandles {
    let (job_tx, job_rx) = sync_channel::<ScanJob>(1);
    let (result_tx, result_rx) = sync_channel::<ScanResult>(1);
    match std::thread::Builder::new()
        .name("scanner-scan".to_string())
        .spawn(move || {
            while let Ok(job) = job_rx.recv() {
                let result = Scanner::run_scan(job);
                if result_tx.send(result).is_err() {
                    break;
                }
            }
        }) {
        Ok(handle) => (Some(job_tx), Some(result_rx), Some(handle)),
        Err(error) => {
            log::error!("scanner worker thread failed to spawn: {error}");
            (None, None, None)
        }
    }
}

impl Scanner {
    pub fn new(tickers: &[TickerInfo]) -> Self {
        let mut watchlist: Vec<TickerInfo> = Vec::new();
        for ticker in tickers.iter().take(MAX_WATCHLIST_TICKERS) {
            if !watchlist
                .iter()
                .any(|existing: &TickerInfo| existing.instrument_id() == ticker.instrument_id())
            {
                watchlist.push(*ticker);
            }
        }
        let (job_tx, result_rx, worker) = spawn_scan_worker();
        Self {
            collapsed: false,
            watchlist,
            zones: Vec::new(),
            series: Vec::new(),
            subscription_gen_by_instrument: Vec::new(),
            session_by_instrument: Vec::new(),
            coverage_by_instrument: Vec::new(),
            flow_by_instrument: Vec::new(),
            event_lag_ms: None,
            event_lag_samples: 0,
            analytics_paused: false,
            last_tick: Instant::now(),
            seeded_keys: Vec::new(),
            pending_seed_requests: Vec::new(),
            failed_seed_keys: Vec::new(),
            selected_zone: None,
            generation: 0,
            dirty: false,
            in_flight: None,
            coalesced_count: 0,
            discarded_count: 0,
            cached_ranked: Vec::new(),
            ranking_snapshots: BTreeMap::new(),
            latest_ranked_time: None,
            alert_engine: AlertEngine::new(),
            pending_alert_transition: OrderBlockState::Touched,
            last_observed_transitions: Vec::new(),
            job_tx,
            result_rx,
            worker,
        }
    }

    pub fn is_collapsed(&self) -> bool {
        self.collapsed
    }

    pub fn watchlist(&self) -> &[TickerInfo] {
        &self.watchlist
    }

    pub fn zones(&self) -> &[SeededZone] {
        &self.zones
    }

    pub fn event_lag_ms(&self) -> Option<u64> {
        self.event_lag_ms
    }

    pub fn event_lag_samples(&self) -> u64 {
        self.event_lag_samples
    }

    /// Dirty marks folded into an already-pending or in-flight scan
    /// job instead of launching new work.
    pub fn coalesced_count(&self) -> u64 {
        self.coalesced_count
    }

    /// Alias matching the dropped/coalesced wording: scans folded
    /// away while a job was pending or in flight.
    pub fn dropped_count(&self) -> u64 {
        self.coalesced_count
    }

    /// Completed scan results discarded because a newer generation
    /// superseded them before they landed.
    pub fn discarded_count(&self) -> u64 {
        self.discarded_count
    }

    pub fn scan_pending(&self) -> bool {
        self.dirty || self.in_flight.is_some()
    }

    pub fn coverage_for(&self, instrument: InstrumentId) -> Option<UpdateCoverage> {
        self.coverage_by_instrument
            .iter()
            .find(|(existing, _)| *existing == instrument)
            .map(|(_, coverage)| *coverage)
    }

    pub fn session_for(&self, instrument: InstrumentId) -> Option<SessionTag> {
        self.session_by_instrument
            .iter()
            .find(|(existing, _)| *existing == instrument)
            .map(|(_, session)| *session)
    }

    fn subscription_gen_for(&self, instrument: InstrumentId) -> Option<u64> {
        self.subscription_gen_by_instrument
            .iter()
            .find(|(existing, _)| *existing == instrument)
            .map(|(_, generation)| *generation)
    }

    fn current_subscription_generation(&self) -> Option<u64> {
        self.subscription_gen_by_instrument
            .iter()
            .map(|(_, generation)| *generation)
            .max()
    }

    fn latest_bar_time_for(&self, instrument: InstrumentId) -> Option<UnixMs> {
        self.series
            .iter()
            .filter(|entry| entry.ticker_info.instrument_id() == instrument)
            .filter_map(|entry| entry.bars.last().map(|bar| bar.time))
            .max()
    }

    fn set_instrument_session(&mut self, instrument: InstrumentId, derived_session: SessionTag) {
        match self
            .session_by_instrument
            .iter_mut()
            .find(|(existing, _)| *existing == instrument)
        {
            Some((_, session)) => *session = derived_session,
            None => {
                if self.session_by_instrument.len() < MAX_WATCHLIST_TICKERS {
                    self.session_by_instrument
                        .push((instrument, derived_session));
                }
            }
        }
        for zone in &mut self.zones {
            if zone.instrument() == instrument {
                zone.session = Some(derived_session);
            }
        }
    }

    pub fn is_seeded(&self, ticker_info: TickerInfo, timeframe: Timeframe) -> bool {
        let key = (ticker_info.instrument_id(), timeframe);
        self.seeded_keys.contains(&key)
    }

    fn mark_dirty(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.dirty || self.in_flight.is_some() {
            self.coalesced_count = self.coalesced_count.saturating_add(1);
        }
        self.dirty = true;
    }

    /// Poll the worker for a completed result and, if dirty with no
    /// job in flight, launch at most one new scan job. Called from
    /// the pane tick / background_task path (and invalidate); never
    /// blocks and never scans synchronously.
    pub fn pump_worker(&mut self) {
        if let Some(rx) = &self.result_rx {
            loop {
                match rx.try_recv() {
                    Ok(result) => {
                        let generation = result.generation;
                        if generation == self.generation {
                            self.zones = result.zones;
                            self.cached_ranked = result.ranked.clone();
                            self.last_observed_transitions = result.transitions;
                            if let Some(snap_time) = result.snapshot_time
                                && self.latest_ranked_time.is_none_or(|t| snap_time >= t)
                            {
                                // Preserve earlier timestamps unchanged; only update
                                // the current or strictly newer frontier timestamp.
                                if self.latest_ranked_time.is_none_or(|t| snap_time > t) {
                                    self.latest_ranked_time = Some(snap_time);
                                    self.ranking_snapshots.insert(snap_time, result.ranked);
                                } else {
                                    self.ranking_snapshots
                                        .entry(snap_time)
                                        .or_insert(result.ranked);
                                }
                            }
                            // Retirement clearing: a scan that no
                            // longer contains the selected zone
                            // retires the selection explicitly. The
                            // key must not survive to silently rebind
                            // to a later zone that reuses the same
                            // (zone_id, instrument, timeframe).
                            if let Some(selected) = &self.selected_zone {
                                let still_held = self.zones.iter().any(|zone| {
                                    zone.id == selected.zone_id
                                        && zone.instrument() == selected.instrument
                                        && zone.timeframe == selected.timeframe
                                });
                                if !still_held {
                                    self.selected_zone = None;
                                }
                            }
                            let current_sub_gen = self.current_subscription_generation();
                            let coverage_snapshot = self.coverage_by_instrument.clone();
                            let scan_gen = current_sub_gen.unwrap_or(generation);
                            let current_gen = current_sub_gen.unwrap_or(self.generation);
                            self.alert_engine.evaluate_scan_transitions(
                                scan_gen,
                                current_gen,
                                UnixMs::now(),
                                self.analytics_paused,
                                self.event_lag_ms,
                                |instrument| {
                                    coverage_snapshot
                                        .iter()
                                        .find(|(existing, _)| *existing == instrument)
                                        .map(|(_, coverage)| *coverage)
                                },
                                &self.last_observed_transitions,
                            );
                        } else {
                            self.discarded_count = self.discarded_count.saturating_add(1);
                            self.alert_engine.note_stale_generation();
                        }
                        if self.in_flight == Some(generation) {
                            self.in_flight = None;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        self.in_flight = None;
                        break;
                    }
                }
            }
        }
        if self.dirty && self.in_flight.is_none() {
            let job = ScanJob {
                generation: self.generation,
                series: self.series.clone(),
                zones: self.zones.clone(),
                subscription_gen_by_instrument: self.subscription_gen_by_instrument.clone(),
                coverage_by_instrument: self.coverage_by_instrument.clone(),
                flow_by_instrument: self.flow_by_instrument.clone(),
                now_ms: UnixMs::now().as_u64(),
            };
            if let Some(tx) = &self.job_tx {
                match tx.try_send(job) {
                    Ok(()) => {
                        self.in_flight = Some(self.generation);
                        self.dirty = false;
                    }
                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                        self.coalesced_count = self.coalesced_count.saturating_add(1);
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                        self.job_tx = None;
                    }
                }
            }
        }
    }

    /// Bounded blocking pump: poll/launch repeatedly (with a 1ms yield
    /// between polls) until no scan is pending, at most 500 polls.
    /// Used only by the offline DEMO seeding drain so the first DEMO
    /// frame already shows the seeded zones instead of waiting for
    /// subsequent pane ticks to land the worker result; the live path
    /// keeps using the non-blocking [`Self::pump_worker`] from ticks.
    /// Stops immediately when no worker is available.
    pub fn pump_until_idle(&mut self) {
        for _ in 0..500 {
            self.pump_worker();
            if !self.scan_pending() || self.job_tx.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        self.pump_worker();
    }

    fn run_scan(job: ScanJob) -> ScanResult {
        let generation = job.generation;
        let now_ms = job.now_ms;
        // Manually seeded zones survive; production zones are rebuilt
        // from the snapshot series (retiring inactive blocks).
        let mut merged: Vec<SeededZone> = job
            .zones
            .iter()
            .filter(|zone| !zone.id.starts_with(PROD_ZONE_PREFIX))
            .cloned()
            .collect();
        let mut transitions = Vec::new();
        let mut snapshot_time: Option<UnixMs> = None;
        for entry in &job.series {
            if entry.bars.len() < 2 {
                continue;
            }
            let last = entry.bars.len() - 1;
            let scan_bars_input: Vec<ScannerBar> = entry
                .bars
                .iter()
                .enumerate()
                .map(|(index, bar)| {
                    if index == last {
                        ScannerBar::forming(index, *bar)
                    } else {
                        ScannerBar::completed(index, *bar)
                    }
                })
                .collect();
            let blocks = match scan_bars(
                &scan_bars_input,
                entry.ticker_info.tick_step(),
                OrderBlockConfig::default(),
            ) {
                Ok(blocks) => blocks,
                Err(_) => continue,
            };
            let latest = entry.bars[last];
            snapshot_time = Some(snapshot_time.map_or(latest.time, |t| t.max(latest.time)));
            let derived_session = SessionTag::from_exchange_time(latest.time);
            let instrument = entry.ticker_info.instrument_id();
            let inst_gen = job
                .subscription_gen_by_instrument
                .iter()
                .find(|(existing, _)| *existing == instrument)
                .map(|(_, g)| *g);
            let inst_coverage = job
                .coverage_by_instrument
                .iter()
                .find(|(existing, _)| *existing == instrument)
                .map(|(_, c)| *c);
            let inst_stale = inst_coverage == Some(UpdateCoverage::Stale);
            let prefix = format!(
                "{PROD_ZONE_PREFIX}{instrument}:{}:",
                entry.timeframe.to_milliseconds()
            );
            for block in &blocks {
                let id = format!(
                    "{prefix}{:?}:{}",
                    block.direction,
                    block.origin_time.as_u64()
                );
                for &transition in &block.transitions {
                    transitions.push(ObservedZoneTransition {
                        venue: instrument.venue,
                        instrument,
                        timeframe: entry.timeframe,
                        zone_id: id.clone(),
                        direction: block.direction,
                        low_price: block.low_price,
                        high_price: block.high_price,
                        min_ticksize: entry.ticker_info.min_ticksize,
                        transition,
                        generation: inst_gen,
                        session: Some(derived_session),
                        coverage: inst_coverage,
                        stale: inst_stale,
                    });
                }
                if !block.state.is_active() || merged.len() >= MAX_SEEDED_ZONES {
                    continue;
                }
                if merged
                    .iter()
                    .any(|existing| existing.id == id && existing.instrument() == instrument)
                {
                    continue;
                }
                let existing = job
                    .zones
                    .iter()
                    .find(|existing| existing.id == id && existing.instrument() == instrument);
                let mut zone = SeededZone::new(
                    id.clone(),
                    entry.ticker_info,
                    entry.timeframe,
                    block.low_price,
                    block.high_price,
                );
                zone.reason = Some(format!(
                    "order-block {:?} {:?} origin@{} confirmed@{} transitions={}",
                    block.direction,
                    block.state,
                    block.origin_time.as_u64(),
                    block.confirmation_time.as_u64(),
                    block.transitions.len(),
                ));
                // Preserve a newer price/seen already observed (e.g.
                // via `ingest_trades`) on the same production zone:
                // the rebuilt zone must not regress distance or
                // freshness back to the latest bar when the trade
                // stream has since moved past it.
                match (
                    existing.and_then(|existing| existing.last_price),
                    existing.and_then(|existing| existing.last_seen_ms),
                ) {
                    (Some(prior_price), Some(prior_seen))
                        if prior_seen.as_u64() >= latest.time.as_u64() =>
                    {
                        zone.last_price = Some(prior_price);
                        zone.last_seen_ms = Some(prior_seen);
                    }
                    _ => {
                        zone.last_price = Some(latest.close);
                        zone.last_seen_ms = Some(latest.time);
                    }
                }
                zone.generation =
                    match (existing.and_then(|existing| existing.generation), inst_gen) {
                        (Some(existing_gen), Some(current_inst_gen)) => {
                            Some(existing_gen.max(current_inst_gen))
                        }
                        (Some(existing_gen), None) => Some(existing_gen),
                        (None, current_inst_gen) => current_inst_gen,
                    };
                zone.session = Some(derived_session);
                zone.coverage =
                    inst_coverage.or_else(|| existing.and_then(|existing| existing.coverage));
                zone.stale = zone.coverage == Some(UpdateCoverage::Stale);
                zone.observed_flow_units = existing
                    .and_then(|existing| existing.observed_flow_units)
                    .or_else(|| {
                        job.flow_by_instrument
                            .iter()
                            .find(|(existing, _)| *existing == zone.instrument())
                            .map(|(_, flow)| *flow)
                    });
                merged.push(zone);
            }
        }
        let ranked = Self::rank_zones(&merged, now_ms);
        ScanResult {
            generation,
            snapshot_time,
            zones: merged,
            ranked,
            transitions,
        }
    }

    /// Historical-seeding fetch specs for watchlist kline streams
    /// that have neither seeded bars nor a pending request. Same
    /// shape as candlestick panes emit (Kline range + explicit
    /// stream). Issuing marks the key pending, so repeated
    /// invalidate calls cannot loop; completion
    /// (`note_historical_batch` with batches done) moves it to
    /// seeded and clears the pending entry.
    pub fn take_seed_fetch_specs(&mut self) -> Vec<FetchSpec> {
        let now = UnixMs::now();
        let dt = SCANNER_TIMEFRAME.to_milliseconds().max(1);
        let from = UnixMs::new(
            now.as_u64()
                .saturating_sub((MAX_SERIES_BARS as u64).saturating_mul(dt)),
        );
        let watchlist = self.watchlist.clone();
        let mut specs = Vec::new();
        for ticker_info in watchlist {
            let key = (ticker_info.instrument_id(), SCANNER_TIMEFRAME);
            if self.seeded_keys.contains(&key) {
                continue;
            }
            if self
                .pending_seed_requests
                .iter()
                .any(|(_, pending)| *pending == key)
            {
                continue;
            }
            let failed_recently = self.failed_seed_keys.iter().any(|(failed_key, at)| {
                *failed_key == key && at.elapsed() < std::time::Duration::from_secs(30)
            });
            if failed_recently {
                continue;
            }
            let req_id = uuid::Uuid::new_v4();
            self.pending_seed_requests.push((req_id, key));
            specs.push(FetchSpec::from((
                req_id,
                FetchRange::Kline(from, now),
                Some(StreamKind::Kline {
                    timeframe: SCANNER_TIMEFRAME,
                    ticker_info,
                }),
            )));
        }
        specs
    }

    pub fn note_historical_batch(
        &mut self,
        ticker_info: TickerInfo,
        timeframe: Timeframe,
        req_id: Option<uuid::Uuid>,
        is_batches_done: bool,
    ) {
        if !is_batches_done {
            return;
        }
        let key = (ticker_info.instrument_id(), timeframe);
        match req_id {
            Some(id) => self
                .pending_seed_requests
                .retain(|(pending, _)| *pending != id),
            None => self
                .pending_seed_requests
                .retain(|(_, pending)| *pending != key),
        }
        if !self.seeded_keys.contains(&key) {
            self.seeded_keys.push(key);
        }
        self.failed_seed_keys.retain(|(failed, _)| *failed != key);
    }

    pub fn note_fetch_failed(&mut self, req_id: uuid::Uuid) -> bool {
        if let Some(position) = self
            .pending_seed_requests
            .iter()
            .position(|(pending, _)| *pending == req_id)
        {
            let (_, key) = self.pending_seed_requests.remove(position);
            self.failed_seed_keys.push((key, Instant::now()));
            true
        } else {
            false
        }
    }

    pub fn accepts_fetch_handle(&self, req_id: uuid::Uuid) -> bool {
        self.pending_seed_requests
            .iter()
            .any(|(pending, _)| *pending == req_id)
    }

    /// Whether `ticker_info` could be admitted right now: not already
    /// watched and the bounded watchlist is not full. Pure check — it
    /// mutates nothing (no lag sample, coverage, or dirty mark).
    pub fn can_add_ticker(&self, ticker_info: TickerInfo) -> bool {
        let instrument = ticker_info.instrument_id();
        !self
            .watchlist
            .iter()
            .any(|existing| existing.instrument_id() == instrument)
            && self.watchlist.len() < MAX_WATCHLIST_TICKERS
    }

    /// Add a ticker to the bounded watchlist, optionally snapshotting
    /// an actual prior lag sample first.
    ///
    /// Validation happens *before* any mutation: a duplicate
    /// (`Ok(false)`) or a full watchlist (`Err(TooManyTickers)`)
    /// records no lag sample, inserts no coverage, and does not mark
    /// dirty. When `prior_lag` is `Some`, it must be a genuinely
    /// observed `(exchange_time, arrival_time)` pair from an accepted
    /// update; it is recorded before the watchlist (and therefore
    /// `desired_streams`) grows. When it is `None` the lag stays
    /// explicitly unknown — no sample is synthesized. Coverage for
    /// the new ticker is never fabricated here: it stays missing
    /// until a real update for that instrument is observed.
    pub fn add_ticker_with_prior_lag(
        &mut self,
        ticker_info: TickerInfo,
        prior_lag: Option<(UnixMs, UnixMs)>,
    ) -> Result<bool, ScannerError> {
        let instrument = ticker_info.instrument_id();
        if self
            .watchlist
            .iter()
            .any(|existing| existing.instrument_id() == instrument)
        {
            return Ok(false);
        }
        if self.watchlist.len() >= MAX_WATCHLIST_TICKERS {
            return Err(ScannerError::TooManyTickers);
        }
        if let Some((exchange_time, arrival_time)) = prior_lag {
            self.record_prior_event_lag(exchange_time, arrival_time);
        }
        self.watchlist.push(ticker_info);
        self.mark_dirty();
        Ok(true)
    }

    /// Add a ticker, retaining an explicitly unknown lag (no prior
    /// sample is synthesized).
    pub fn add_ticker(&mut self, ticker_info: TickerInfo) -> Result<bool, ScannerError> {
        self.add_ticker_with_prior_lag(ticker_info, None)
    }

    /// Remove a ticker: its zones, coverage, series, flow and seed
    /// state are cleared immediately. The last watchlist entry
    /// cannot be removed (mirrors the timesales guard).
    pub fn remove_ticker(&mut self, ticker_info: TickerInfo) -> bool {
        let instrument = ticker_info.instrument_id();
        if self.watchlist.len() <= 1
            && self
                .watchlist
                .iter()
                .any(|existing| existing.instrument_id() == instrument)
        {
            return false;
        }
        let before = self.watchlist.len();
        self.watchlist
            .retain(|existing| existing.instrument_id() != instrument);
        let watched = self.watchlist.len() != before;
        let had_zones = self.zones.len();
        let had_ranked = self.cached_ranked.len();
        self.zones.retain(|zone| zone.instrument() != instrument);
        // Drop the removed instrument's ranked rows immediately so
        // `render_lines` (which reads `cached_ranked`) cannot show
        // stale rows until the next scan lands, and keep the ranks
        // of the survivors contiguous in their existing order.
        self.cached_ranked
            .retain(|row| row.instrument != instrument);
        for (index, row) in self.cached_ranked.iter_mut().enumerate() {
            row.rank = index + 1;
        }
        if self
            .selected_zone
            .as_ref()
            .is_some_and(|selected| selected.instrument == instrument)
        {
            self.selected_zone = None;
        }
        self.subscription_gen_by_instrument
            .retain(|(existing, _)| *existing != instrument);
        self.session_by_instrument
            .retain(|(existing, _)| *existing != instrument);
        self.coverage_by_instrument
            .retain(|(existing, _)| *existing != instrument);
        self.flow_by_instrument
            .retain(|(existing, _)| *existing != instrument);
        self.series
            .retain(|entry| entry.ticker_info.instrument_id() != instrument);
        self.seeded_keys
            .retain(|(existing, _)| *existing != instrument);
        self.pending_seed_requests
            .retain(|(_, (existing, _))| *existing != instrument);
        self.failed_seed_keys
            .retain(|((existing, _), _)| *existing != instrument);
        if watched || self.zones.len() != had_zones || self.cached_ranked.len() != had_ranked {
            self.mark_dirty();
        }
        watched
    }

    /// Record the event lag (arrival minus exchange time) from an
    /// observed update. Pane state calls this (via `observe_update`)
    /// *before* ingesting the update's payload, so the lag sample is on
    /// record before the data it describes is applied.
    pub fn record_event_lag(&mut self, meta: &UpdateMeta) {
        self.record_prior_event_lag(meta.exchange_time, meta.arrival_time);
    }

    /// Snapshot an actual prior `(exchange_time, arrival_time)` pair
    /// as one event-lag sample, without touching coverage. Used when
    /// carrying the pane's last accepted lag into a new panel or
    /// across a watchlist expansion, before `desired_streams` grows.
    /// Callers must only pass a pair from a genuinely accepted
    /// update; when no such pair exists they must not call this at
    /// all, leaving the lag explicitly unknown instead of
    /// synthesizing a zero sample.
    pub fn record_prior_event_lag(&mut self, exchange_time: UnixMs, arrival_time: UnixMs) {
        self.event_lag_ms = Some(arrival_time.saturating_diff(exchange_time));
        self.event_lag_samples = self.event_lag_samples.saturating_add(1);
    }

    /// Observe an accepted update: record its event lag first, then tag
    /// matching zones with its coverage.
    ///
    /// Watchlist expansion does not go through this for the new
    /// ticker: pane state validates the add first and snapshots any
    /// actual prior lag via `add_ticker_with_prior_lag`, so no lag
    /// sample or coverage is fabricated for a ticker that has not
    /// delivered an update yet.
    pub fn observe_update(&mut self, stream: &StreamKind, meta: &UpdateMeta) {
        self.record_event_lag(meta);
        let instrument = stream.ticker_info().instrument_id();
        match self
            .subscription_gen_by_instrument
            .iter_mut()
            .find(|(existing, _)| *existing == instrument)
        {
            Some((_, existing_gen)) => *existing_gen = (*existing_gen).max(meta.generation),
            None => {
                if self.subscription_gen_by_instrument.len() < MAX_WATCHLIST_TICKERS {
                    self.subscription_gen_by_instrument
                        .push((instrument, meta.generation));
                }
            }
        }
        let derived_session = self
            .latest_bar_time_for(instrument)
            .map(SessionTag::from_exchange_time)
            .unwrap_or_else(|| SessionTag::from_exchange_time(meta.exchange_time));
        match self
            .coverage_by_instrument
            .iter_mut()
            .find(|(existing, _)| *existing == instrument)
        {
            Some((_, coverage)) => *coverage = meta.coverage,
            None => {
                if self.coverage_by_instrument.len() < MAX_WATCHLIST_TICKERS {
                    self.coverage_by_instrument
                        .push((instrument, meta.coverage));
                }
            }
        }
        let is_stale = meta.coverage == UpdateCoverage::Stale;
        for zone in &mut self.zones {
            if zone.instrument() == instrument {
                zone.generation = Some(
                    zone.generation
                        .map_or(meta.generation, |existing| existing.max(meta.generation)),
                );
                zone.coverage = Some(meta.coverage);
                zone.stale = is_stale;
            }
        }
        self.set_instrument_session(instrument, derived_session);
        self.mark_dirty();
    }

    /// Bounded subscription set: one trade stream and one kline stream
    /// (at [`SCANNER_TIMEFRAME`], for production order-block scanning)
    /// per watchlist entry, and the watchlist itself admits at most
    /// [`MAX_WATCHLIST_TICKERS`] entries.
    pub fn desired_streams(&self) -> Vec<StreamKind> {
        let mut streams = Vec::with_capacity(self.watchlist.len() * 2);
        for ticker_info in self.watchlist.iter().take(MAX_WATCHLIST_TICKERS) {
            streams.push(StreamKind::Trades {
                ticker_info: *ticker_info,
            });
            streams.push(StreamKind::Kline {
                timeframe: SCANNER_TIMEFRAME,
                ticker_info: *ticker_info,
            });
        }
        streams
    }

    pub fn seed_zone(&mut self, zone: SeededZone) -> Result<(), ScannerError> {
        if !zone.is_valid() {
            return Err(ScannerError::InvalidBounds);
        }
        if self.zones.len() >= MAX_SEEDED_ZONES {
            return Err(ScannerError::TooManyZones);
        }
        if self
            .zones
            .iter()
            .any(|existing| existing.id == zone.id && existing.instrument() == zone.instrument())
        {
            return Err(ScannerError::DuplicateZone);
        }
        self.zones.push(zone);
        self.mark_dirty();
        Ok(())
    }

    pub fn ingest_trades(&mut self, ticker_info: TickerInfo, trades: &[Trade]) {
        // Trades are real executions: flow keeps counting them while alerts
        // are paused on a feed gap.
        if trades.is_empty() {
            return;
        }
        let instrument = ticker_info.instrument_id();
        // Bounded by the watchlist (itself capped at
        // `MAX_WATCHLIST_TICKERS`): trades for instruments that are
        // not watched never create flow entries, mirroring the
        // series gate in `ingest_kline`.
        if !self
            .watchlist
            .iter()
            .any(|watched| watched.instrument_id() == instrument)
        {
            return;
        }
        for trade in trades {
            // Per-instrument flow is kept even if no zone exists yet,
            // so historical/demo trades landing before the scan that
            // creates a zone are not lost.
            let entry = match self
                .flow_by_instrument
                .iter_mut()
                .find(|(existing, _)| *existing == instrument)
            {
                Some((_, flow)) => flow,
                None => {
                    self.flow_by_instrument.push((instrument, 0));
                    &mut self.flow_by_instrument.last_mut().expect("just pushed").1
                }
            };
            if trade.is_sell {
                *entry = entry.saturating_sub(trade.qty.units);
            } else {
                *entry = entry.saturating_add(trade.qty.units);
            }
            let instrument_flow = *entry;
            for zone in &mut self.zones {
                if zone.instrument() != instrument {
                    continue;
                }
                // An out-of-order (older) trade still counts toward
                // flow, but must not regress the newer price/seen
                // already observed on the zone.
                let is_newer_or_equal = zone
                    .last_seen_ms
                    .is_none_or(|seen| trade.time.as_u64() >= seen.as_u64());
                if is_newer_or_equal {
                    zone.last_price = Some(trade.price);
                    zone.last_seen_ms = Some(trade.time);
                }
                zone.observed_flow_units = Some(instrument_flow);
            }
        }
        self.last_tick = Instant::now();
        self.mark_dirty();
    }

    /// Ingest one kline from a live or historical feed. For watchlist
    /// tickers the bar joins the buffered series for its timeframe and
    /// the panel is marked dirty; the order-block scan itself runs on
    /// the bounded worker (see `pump_worker`), never synchronously on
    /// ingest. Zones already present track the latest close.
    pub fn ingest_kline(&mut self, stream: &StreamKind, kline: &Kline) {
        if self.analytics_paused {
            return;
        }
        let ticker_info = stream.ticker_info();
        let instrument = ticker_info.instrument_id();
        if let StreamKind::Kline { timeframe, .. } = stream
            && let Some(entry) = self.series.iter().find(|entry| {
                entry.ticker_info.instrument_id() == instrument && entry.timeframe == *timeframe
            })
            && let Some(last) = entry.bars.last()
            && kline.time.as_u64() < last.time.as_u64()
            && !entry.bars.iter().any(|bar| bar.time == kline.time)
        {
            // Out-of-order bar older than the buffered tail: ignore without mutating
            // existing zones or triggering a rescan.
            return;
        }
        for zone in &mut self.zones {
            if zone.instrument() == instrument
                && zone
                    .last_seen_ms
                    .is_none_or(|seen| kline.time.as_u64() >= seen.as_u64())
            {
                zone.last_price = Some(kline.close);
                zone.last_seen_ms = Some(kline.time);
                zone.session = Some(SessionTag::from_exchange_time(kline.time));
            }
        }
        if let StreamKind::Kline { timeframe, .. } = stream
            && self
                .watchlist
                .iter()
                .any(|watched| watched.instrument_id() == instrument)
        {
            self.ingest_series_bar(ticker_info, *timeframe, kline);
            let session_time = self.latest_bar_time_for(instrument).unwrap_or(kline.time);
            self.set_instrument_session(instrument, SessionTag::from_exchange_time(session_time));
        }
        self.last_tick = Instant::now();
        self.mark_dirty();
    }

    /// Buffer one bar into the (ticker, timeframe) series. No scan
    /// runs here: the worker rescans from a snapshot on tick.
    /// Repeated updates of the forming bar replace it in place, and
    /// a same-time update for any buffered bar is a correction that
    /// replaces that bar (so a rescan can rebuild a zone at its
    /// corrected exact bounds); a new bar older than the buffered
    /// tail is stale and ignored; a time gap resets the buffer so
    /// detection never splices across missing bars.
    fn ingest_series_bar(&mut self, ticker_info: TickerInfo, timeframe: Timeframe, kline: &Kline) {
        let Some(entry) = self.series.iter_mut().find(|entry| {
            entry.ticker_info.instrument_id() == ticker_info.instrument_id()
                && entry.timeframe == timeframe
        }) else {
            self.series.push(ScannerSeries {
                ticker_info,
                timeframe,
                bars: vec![*kline],
            });
            return;
        };
        if let Some(buffered) = entry.bars.iter_mut().find(|bar| bar.time == kline.time) {
            *buffered = *kline;
            return;
        }
        let step_ms = timeframe.to_milliseconds();
        match entry.bars.last_mut() {
            None => entry.bars.push(*kline),
            Some(last) if kline.time == last.time => *last = *kline,
            Some(last) if kline.time.as_u64() < last.time.as_u64() => {}
            Some(last) if kline.time.as_u64() - last.time.as_u64() == step_ms => {
                entry.bars.push(*kline);
            }
            Some(_) => {
                entry.bars.clear();
                entry.bars.push(*kline);
            }
        }
        if entry.bars.len() > MAX_SERIES_BARS {
            let excess = entry.bars.len() - MAX_SERIES_BARS;
            entry.bars.drain(..excess);
        }
    }

    pub fn set_analytics_paused(&mut self, paused: bool) {
        self.analytics_paused = paused;
    }

    pub fn clear_state(&mut self) {
        self.analytics_paused = false;
        // Lag metrics belong to the previous feed source: a reset
        // (e.g. `set_feed_source`) must not carry them over.
        self.event_lag_ms = None;
        self.event_lag_samples = 0;
        self.series.clear();
        self.zones.clear();
        self.selected_zone = None;
        self.subscription_gen_by_instrument.clear();
        self.session_by_instrument.clear();
        self.coverage_by_instrument.clear();
        self.flow_by_instrument.clear();
        self.seeded_keys.clear();
        self.pending_seed_requests.clear();
        self.failed_seed_keys.clear();
        self.cached_ranked.clear();
        self.ranking_snapshots.clear();
        self.latest_ranked_time = None;
        self.last_observed_transitions.clear();
        self.dirty = false;
        // Bump the generation so any in-flight worker result (whose
        // snapshot still carries the old zones) is discarded on
        // arrival instead of resurrecting cleared state.
        // Note: `alert_engine` (rules, retained history, and bounded
        // dedupe seen-set) persists across reconnect resets so
        // identical replayed transitions do not re-alert.
        self.generation = self.generation.wrapping_add(1);
        self.last_tick = Instant::now();
    }

    pub fn last_update(&self) -> Instant {
        self.last_tick
    }

    /// Stamp the tick, poll/launch the bounded scan job, and request
    /// historical seeding fetches for watchlist kline streams that do
    /// not have seeded bars yet. Returns `Some(RequestFetch)` only
    /// while such streams remain unseeded and unrequested; after a
    /// seeding batch completes (`note_historical_batch`) the pending
    /// entry is cleared and this returns `None`, so there is no
    /// infinite fetch loop.
    pub fn invalidate(&mut self, now: Option<Instant>) -> Option<ChartAction> {
        if let Some(now) = now {
            self.last_tick = now;
        }
        self.pump_worker();
        let specs = self.take_seed_fetch_specs();
        if specs.is_empty() {
            None
        } else {
            Some(ChartAction::RequestFetch(specs))
        }
    }

    pub fn update(&mut self, message: Message) {
        match message {
            Message::ToggleCollapsed => self.collapsed = !self.collapsed,
            Message::RowSelected(selection) => {
                self.select_zone(selection);
            }
            Message::SelectAlertTransition(transition) => {
                self.pending_alert_transition = transition;
            }
            Message::AddRuleForSelectedZone => {
                if let Some(zone) = self.selected_zone().cloned() {
                    let key = AlertRuleKey::new(
                        zone.instrument(),
                        zone.timeframe,
                        zone.id,
                        self.pending_alert_transition,
                    );
                    let _ = self.add_alert_rule(key);
                }
            }
            Message::ToggleRuleEnabled(rule_id) => {
                if let Some(current) = self
                    .alert_engine
                    .rules()
                    .iter()
                    .find(|rule| rule.id == rule_id)
                    .map(|rule| rule.enabled)
                {
                    self.set_alert_rule_enabled(rule_id, !current);
                }
            }
            Message::ToggleRuleMuted(rule_id) => {
                if let Some(current) = self
                    .alert_engine
                    .rules()
                    .iter()
                    .find(|rule| rule.id == rule_id)
                    .map(|rule| rule.muted)
                {
                    self.set_alert_rule_muted(rule_id, !current);
                }
            }
            Message::DeleteRule(rule_id) => {
                self.delete_alert_rule(rule_id);
            }
        }
    }

    pub fn add_alert_rule(&mut self, key: AlertRuleKey) -> Result<u64, AlertRuleError> {
        self.alert_engine
            .add_rule_with_baseline(key, &self.last_observed_transitions)
    }

    pub fn set_alert_rule_enabled(&mut self, rule_id: u64, enabled: bool) -> bool {
        self.alert_engine.set_rule_enabled_with_baseline(
            rule_id,
            enabled,
            &self.last_observed_transitions,
        )
    }

    pub fn set_alert_rule_muted(&mut self, rule_id: u64, muted: bool) -> bool {
        self.alert_engine.set_rule_muted_with_baseline(
            rule_id,
            muted,
            &self.last_observed_transitions,
        )
    }

    pub fn delete_alert_rule(&mut self, rule_id: u64) -> bool {
        self.alert_engine.delete_rule(rule_id)
    }

    pub fn alert_rules(&self) -> &[AlertRule] {
        self.alert_engine.rules()
    }

    pub fn alert_history(&self) -> &VecDeque<AlertHistoryEntry> {
        self.alert_engine.history()
    }

    pub fn alert_engine(&self) -> &AlertEngine {
        &self.alert_engine
    }

    pub fn pending_alert_transition(&self) -> OrderBlockState {
        self.pending_alert_transition
    }

    pub fn alerts_availability_for(&self, instrument: InstrumentId) -> AlertAvailability {
        let current_sub_gen = self.current_subscription_generation();
        let inst_sub_gen = self.subscription_gen_for(instrument);
        let (scan_gen, current_gen) = match (inst_sub_gen, current_sub_gen) {
            (Some(inst), Some(curr)) => (inst, curr),
            _ => (self.generation, self.generation),
        };
        check_alert_availability(
            self.analytics_paused,
            self.event_lag_ms,
            self.coverage_for(instrument),
            scan_gen,
            current_gen,
        )
    }

    pub fn pane_alerts_availability(&self) -> AlertAvailability {
        if self.analytics_paused {
            return AlertAvailability::Unavailable(AlertUnavailableReason::AnalyticsPaused);
        }
        if self.event_lag_ms.is_none() {
            return AlertAvailability::Unavailable(AlertUnavailableReason::MissingLag);
        }
        if self.watchlist.is_empty() {
            return AlertAvailability::Unavailable(AlertUnavailableReason::MissingCoverage);
        }
        let mut first_unavailable = None;
        for ticker in &self.watchlist {
            if let AlertAvailability::Unavailable(reason) =
                self.alerts_availability_for(ticker.instrument_id())
            {
                first_unavailable.get_or_insert(reason);
            }
        }
        if let Some(selected) = &self.selected_zone {
            let selected_avail = self.alerts_availability_for(selected.instrument);
            if !selected_avail.is_available() {
                return selected_avail;
            }
        }
        match first_unavailable {
            Some(reason) => AlertAvailability::Unavailable(reason),
            None => AlertAvailability::Available,
        }
    }

    fn alerts_status_line(&self) -> String {
        match self.pane_alerts_availability() {
            AlertAvailability::Available => format!(
                "Alerts: armed · rules {}/{} · history {}/{} · deduped {} · evicted d:{}/h:{}",
                self.alert_engine.rules().len(),
                MAX_ALERT_RULES,
                self.alert_engine.history().len(),
                MAX_ALERT_HISTORY,
                self.alert_engine.deduped_count(),
                self.alert_engine.dedupe_evicted_count(),
                self.alert_engine.history_evicted_count(),
            ),
            AlertAvailability::Unavailable(reason) => format!(
                "Alerts: unavailable ({reason}) · rules {}/{} · history {}/{}",
                self.alert_engine.rules().len(),
                MAX_ALERT_RULES,
                self.alert_engine.history().len(),
                MAX_ALERT_HISTORY,
            ),
        }
    }

    fn format_alert_time(time: UnixMs, timezone: data::UserTimezone) -> String {
        let ts_i64 = i64::try_from(time.as_u64()).unwrap_or(i64::MAX);
        timezone
            .format_with_kind(ts_i64, TimeLabelKind::Custom("%H:%M:%S"))
            .unwrap_or_else(|| format!("@{}ms", time.as_u64()))
    }

    fn history_line(entry: &AlertHistoryEntry, timezone: data::UserTimezone) -> String {
        let time_label = format!(
            "bar {} / wall {}",
            Self::format_alert_time(entry.bar_time, timezone),
            Self::format_alert_time(entry.recorded_at_ms, timezone),
        );
        entry.summary_line(&time_label)
    }

    fn score_zone(zone: &SeededZone, now_ms: u64) -> RankedRow {
        let distance_ticks = zone.distance_ticks();
        let distance_contribution = distance_ticks.map(distance_contribution);
        let age_ms = zone.age_ms(now_ms);
        let freshness_contribution = age_ms.map(freshness_contribution);
        let flow_contribution = zone.observed_flow_units.map(flow_contribution);
        let total = distance_contribution.unwrap_or(0)
            + freshness_contribution.unwrap_or(0)
            + flow_contribution.unwrap_or(0);
        RankedRow {
            rank: 0,
            zone_id: zone.id.clone(),
            instrument: zone.instrument(),
            timeframe: zone.timeframe,
            lower: zone.lower,
            upper: zone.upper,
            min_ticksize: zone.ticker_info.min_ticksize,
            generation: zone.generation,
            session: zone.session,
            stale: zone.stale || zone.coverage == Some(UpdateCoverage::Stale),
            distance_ticks,
            age_ms,
            coverage: zone.coverage,
            reason: zone.reason.clone(),
            observed_flow_units: zone.observed_flow_units,
            distance_contribution,
            freshness_contribution,
            flow_contribution,
            total,
            total_is_partial: distance_contribution.is_none()
                || freshness_contribution.is_none()
                || flow_contribution.is_none(),
        }
    }

    fn rank_zones(zones: &[SeededZone], now_ms: u64) -> Vec<RankedRow> {
        let mut rows: Vec<RankedRow> = zones.iter().map(|z| Self::score_zone(z, now_ms)).collect();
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
        for (index, row) in rows.iter_mut().enumerate() {
            row.rank = index + 1;
        }
        rows
    }

    /// Pure ranking of the zones currently held, highest total first.
    /// Ties break deterministically on (instrument, zone id, lower,
    /// upper, timeframe). The view path uses the worker-computed
    /// `cached_ranked` instead; this helper remains for direct
    /// snapshot/test use over already-applied zones.
    pub fn ranked_rows(&self, now_ms: u64) -> Vec<RankedRow> {
        Self::rank_zones(&self.zones, now_ms)
    }

    /// Rows computed by the last completed scan job on the worker.
    pub fn cached_ranked_rows(&self) -> &[RankedRow] {
        &self.cached_ranked
    }

    /// Immutable ranking snapshot captured when `time` was scanned.
    /// Later bars never rewrite earlier snapshots.
    pub fn rankings_at(&self, time: UnixMs) -> Option<&[RankedRow]> {
        self.ranking_snapshots.get(&time).map(Vec::as_slice)
    }

    /// The selected zone identity, if a row has been selected. The
    /// key survives re-sorts and rescans while its zone is held; a
    /// completed scan that retires the zone clears the key
    /// explicitly (see `pump_worker`), so it can never rebind to a
    /// later zone reusing the same identity, nor to whichever row
    /// inherits the old rank.
    pub fn selected_zone_key(&self) -> Option<&ZoneSelection> {
        self.selected_zone.as_ref()
    }

    /// Select a zone by identity. Returns `false` (and keeps any
    /// current selection) when the scanner does not hold that zone;
    /// selecting the already-selected zone is a no-op `false`.
    pub fn select_zone(&mut self, selection: ZoneSelection) -> bool {
        let held = self.zones.iter().any(|zone| {
            zone.id == selection.zone_id
                && zone.instrument() == selection.instrument
                && zone.timeframe == selection.timeframe
        });
        if !held || self.selected_zone.as_ref() == Some(&selection) {
            return false;
        }
        self.selected_zone = Some(selection);
        true
    }

    pub fn clear_selection(&mut self) {
        self.selected_zone = None;
    }

    pub fn is_zone_selected(&self, selection: &ZoneSelection) -> bool {
        self.selected_zone.as_ref() == Some(selection)
    }

    /// The currently held zone matching the selection identity.
    pub fn selected_zone(&self) -> Option<&SeededZone> {
        let key = self.selected_zone.as_ref()?;
        self.zones.iter().find(|zone| {
            zone.id == key.zone_id
                && zone.instrument() == key.instrument
                && zone.timeframe == key.timeframe
        })
    }

    /// The selected zone's row in the latest ranked snapshot, at its
    /// current rank (which moves as the ranking changes).
    pub fn selected_ranked_row(&self) -> Option<&RankedRow> {
        let key = self.selected_zone.as_ref()?;
        self.cached_ranked.iter().find(|row| {
            row.zone_id == key.zone_id
                && row.instrument == key.instrument
                && row.timeframe == key.timeframe
        })
    }

    /// The selected zone at its current exact bounds, for
    /// highlighting in a linked chart. `None` when nothing is
    /// selected or the selected zone no longer exists — never a
    /// substitute zone.
    pub fn selected_highlight(&self) -> Option<ZoneHighlight> {
        self.selected_zone().map(ZoneHighlight::from_zone)
    }

    fn ranked_line(row: &RankedRow, is_selected: bool) -> String {
        let line = row.summary_line();
        if is_selected {
            format!("{line} ▶ selected")
        } else {
            line
        }
    }

    /// Lines rendered by the view: header first, then ranked rows, then
    /// the seeded zones underneath them. When collapsed, only the
    /// header line is produced.
    pub fn render_lines(&self, now_ms: u64) -> Vec<String> {
        let arrow = if self.collapsed { "▸" } else { "▾" };
        let header = format!(
            "Scanner / Watchlist {arrow} · {} ranked · watchlist {}/{}",
            self.cached_ranked.len(),
            self.watchlist.len(),
            MAX_WATCHLIST_TICKERS,
        );
        if self.collapsed {
            return vec![header];
        }
        let lag = self
            .event_lag_ms
            .map_or_else(|| MISSING_LABEL.to_string(), |lag| format!("{lag}ms"));
        let mut lines = vec![
            header,
            format!(
                "Event lag: {lag} (samples {}) · zones {}/{} · coalesced/dropped {} · stale discarded {}",
                self.event_lag_samples,
                self.zones.len(),
                MAX_SEEDED_ZONES,
                self.coalesced_count,
                self.discarded_count,
            ),
            "Ranked".to_string(),
        ];
        // View uses the worker-computed cache; it never rescans or
        // re-ranks synchronously on render.
        let rows = &self.cached_ranked;
        if rows.is_empty() {
            lines.push("No seeded zones yet".to_string());
        }
        for row in rows.iter() {
            let is_selected = self.is_zone_selected(&ZoneSelection::from_row(row));
            lines.push(Self::ranked_line(row, is_selected));
        }
        lines.push("Seeded zones".to_string());
        for zone in &self.zones {
            lines.push(zone.seeded_line(now_ms));
        }
        lines.push("Alert rules".to_string());
        lines.push(self.alerts_status_line());
        if self.alert_engine.rules().is_empty() {
            lines.push("No alert rules configured".to_string());
        } else {
            for alert_rule in self.alert_engine.rules() {
                let avail = self.alerts_availability_for(alert_rule.key.instrument);
                lines.push(alert_rule.summary_line(avail));
            }
        }
        lines.push("Alert history".to_string());
        if self.alert_engine.history().is_empty() {
            lines.push("No alerts triggered yet".to_string());
        } else {
            for entry in self.alert_engine.history().iter().rev() {
                lines.push(Self::history_line(entry, data::UserTimezone::Utc));
            }
        }
        lines
    }

    pub fn view<'a>(&'a self, timezone: data::UserTimezone) -> Element<'a, Message> {
        let now_ms = UnixMs::now().as_u64();
        let lines = self.render_lines(now_ms);
        let mut items = column![].spacing(4).padding(8);
        // Header (index 0) toggles collapse, as before.
        if let Some(header) = lines.first() {
            let label = header.clone();
            items = items.push(
                button(text(label).size(crate::style::text_size::SECTION))
                    .on_press(Message::ToggleCollapsed)
                    .style(|theme, status| {
                        crate::style::button::transparent(theme, status, self.collapsed)
                    }),
            );
        }
        if !self.collapsed {
            // Lag line and "Ranked" heading, then one button per
            // ranked row. Rows are selected by zone identity, so the
            // click message stays bound to the same zone after any
            // later re-sort of `cached_ranked`.
            let row_count = self.cached_ranked.len();
            if row_count == 0 {
                items = items.push(text("No zones yet").size(crate::style::text_size::SMALL));
            }
            for row_item in self.cached_ranked.iter() {
                let selection = ZoneSelection::from_row(row_item);
                let is_selected = self.is_zone_selected(&selection);
                items = items.push(iced::widget::tooltip(
                    button(text(row_item.headline()).size(crate::style::text_size::SMALL))
                        .on_press(Message::RowSelected(selection))
                        .style(move |theme, status| {
                            crate::style::button::transparent(theme, status, is_selected)
                        }),
                    iced::widget::container(
                        text(Self::ranked_line(row_item, is_selected))
                            .size(crate::style::text_size::SMALL),
                    )
                    .max_width(420)
                    .style(crate::style::tooltip)
                    .padding(8),
                    iced::widget::tooltip::Position::Bottom,
                ));
            }
            items = items.push(rule::horizontal(1.0));
            items = items.push(text("Alert rules").size(crate::style::text_size::SMALL));
            items =
                items.push(text(self.alerts_status_line()).size(crate::style::text_size::SMALL));

            let mut transition_picker = row![].spacing(4);
            for transition in OrderBlockState::ALL {
                let is_active = self.pending_alert_transition == transition;
                transition_picker = transition_picker.push(
                    button(text(transition.as_str()).size(crate::style::text_size::TINY))
                        .on_press(Message::SelectAlertTransition(transition))
                        .style(move |theme, status| {
                            crate::style::button::transparent(theme, status, is_active)
                        }),
                );
            }
            let add_btn = if let Some(selected) = self.selected_zone() {
                let label = format!(
                    "+ Rule ({} {})",
                    selected.instrument(),
                    self.pending_alert_transition
                );
                let can_add = self.alert_engine.rules().len() < MAX_ALERT_RULES
                    && !self.alert_engine.rules().iter().any(|existing| {
                        existing.key
                            == AlertRuleKey::new(
                                selected.instrument(),
                                selected.timeframe,
                                selected.id.clone(),
                                self.pending_alert_transition,
                            )
                    });
                let btn = button(text(label).size(crate::style::text_size::TINY));
                if can_add {
                    btn.on_press(Message::AddRuleForSelectedZone)
                } else {
                    btn
                }
            } else {
                button(text("Select a zone to add alert rule").size(crate::style::text_size::TINY))
            };
            items = items.push(row![transition_picker, add_btn].spacing(8));

            if self.alert_engine.rules().is_empty() {
                items = items
                    .push(text("No alert rules configured").size(crate::style::text_size::SMALL));
            } else {
                for alert_rule in self.alert_engine.rules() {
                    let rule_id = alert_rule.id;
                    let avail = self.alerts_availability_for(alert_rule.key.instrument);
                    let summary = alert_rule.summary_line(avail);
                    let enable_label = if alert_rule.enabled {
                        "Disable"
                    } else {
                        "Enable"
                    };
                    let mute_label = if alert_rule.muted { "Unmute" } else { "Mute" };
                    let enabled = alert_rule.enabled;
                    let muted = alert_rule.muted;
                    items = items.push(
                        row![
                            text(summary)
                                .size(crate::style::text_size::SMALL)
                                .width(Length::Fill),
                            button(text(enable_label).size(crate::style::text_size::TINY))
                                .on_press(Message::ToggleRuleEnabled(rule_id))
                                .style(move |theme, status| {
                                    crate::style::button::transparent(theme, status, enabled)
                                }),
                            button(text(mute_label).size(crate::style::text_size::TINY))
                                .on_press(Message::ToggleRuleMuted(rule_id))
                                .style(move |theme, status| {
                                    crate::style::button::transparent(theme, status, muted)
                                }),
                            button(text("Delete").size(crate::style::text_size::TINY))
                                .on_press(Message::DeleteRule(rule_id)),
                        ]
                        .spacing(4),
                    );
                }
            }

            items = items.push(rule::horizontal(1.0));
            items = items.push(
                text(format!(
                    "Alert history ({}/{} · evicted {})",
                    self.alert_engine.history().len(),
                    MAX_ALERT_HISTORY,
                    self.alert_engine.history_evicted_count(),
                ))
                .size(crate::style::text_size::SMALL),
            );
            if self.alert_engine.history().is_empty() {
                items = items
                    .push(text("No alerts triggered yet").size(crate::style::text_size::SMALL));
            } else {
                let mut history_col = column![].spacing(2);
                for entry in self.alert_engine.history().iter().rev() {
                    history_col = history_col.push(
                        text(Self::history_line(entry, timezone))
                            .size(crate::style::text_size::SMALL),
                    );
                }
                items = items.push(
                    container(scrollable(history_col).height(Length::Shrink))
                        .max_height(180.0)
                        .width(Length::Fill),
                );
            }
        }
        container(scrollable(items).height(Length::Fill))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{
        Ticker,
        adapter::{Exchange, StreamKind as AdapterStreamKind},
        unit::{Price, Qty},
    };

    fn ticker_info(symbol: &str) -> TickerInfo {
        TickerInfo::new(
            Ticker::new(symbol, Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    /// Drive the bounded worker to completion (poll + launch) the
    /// way repeated pane ticks would, waiting briefly for the
    /// worker thread. Production code never blocks like this.
    fn pump_scanner(scanner: &mut Scanner) {
        for _ in 0..2_000 {
            scanner.pump_worker();
            if !scanner.scan_pending() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        scanner.pump_worker();
    }

    fn pump_state_scanner(state: &mut crate::screen::dashboard::pane::State) {
        match &mut state.content {
            super::super::Content::Scanner(Some(panel)) => pump_scanner(panel),
            other => panic!("expected a live scanner pane, got {other}"),
        }
    }

    fn test_data_sources() -> crate::connector::client::DataSources {
        let client = reqwest::Client::new();
        crate::connector::client::DataSources {
            api_http: client.clone(),
            exchange: exchange::adapter::AdapterHandles::spawn_venues(
                &client,
                std::iter::empty::<exchange::adapter::Venue>(),
                None,
            ),
            server: None,
        }
    }

    fn zone(id: &str, symbol: &str, lower: f64, upper: f64) -> SeededZone {
        SeededZone::new(
            id,
            ticker_info(symbol),
            Timeframe::M5,
            Price::from_f64(lower),
            Price::from_f64(upper),
        )
    }

    fn meta(
        ticker_info: TickerInfo,
        exchange_ms: u64,
        arrival_ms: u64,
        coverage: UpdateCoverage,
    ) -> UpdateMeta {
        UpdateMeta::new(
            1,
            ticker_info,
            UnixMs::new(exchange_ms),
            UnixMs::new(arrival_ms),
            Some(7),
            Some(6),
            coverage,
        )
    }

    #[test]
    fn ranked_row_headline_has_no_origin_time() {
        let now_ms = 100_000;
        let mut near = zone("near", "BTCUSDT", 100.0, 110.0);
        near.last_price = Some(Price::from_f64(111.2));
        near.last_seen_ms = Some(UnixMs::new(now_ms - 2_000));
        near.coverage = Some(UpdateCoverage::Complete);
        near.reason = Some(
            "order-block Bullish Fresh origin@1700000000000 confirmed@1700000060000 transitions=2"
                .to_string(),
        );

        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT")]);
        scanner.seed_zone(near).unwrap();
        let rows = scanner.ranked_rows(now_ms);
        assert_eq!(rows.len(), 1);

        let headline = rows[0].headline();
        assert!(!headline.contains("origin@"), "{headline}");
        assert!(!headline.contains("confirmed@"), "{headline}");
        assert!(
            headline.contains("order-block Bullish Fresh"),
            "headline must keep the zone's kind and state: {headline}"
        );
        // The arithmetic stays in the tooltip line.
        assert!(rows[0].summary_line().contains("total"));
    }

    #[test]
    fn scanner_ranking_contributions_sum_visibly_to_the_order() {
        let now_ms = 100_000;
        let mut near = zone("near", "BTCUSDT", 100.0, 110.0);
        near.last_price = Some(Price::from_f64(111.2)); // 12 ticks above upper
        near.last_seen_ms = Some(UnixMs::new(now_ms - 2_000)); // age 2000ms
        near.observed_flow_units = Some(300_000); // +3 flow points
        near.coverage = Some(UpdateCoverage::Complete);
        near.reason = Some("support retest".to_string());

        let mut far = zone("far", "ETHUSDT", 100.0, 110.0);
        far.last_price = Some(Price::from_f64(200.0)); // 900 ticks above upper
        far.last_seen_ms = Some(UnixMs::new(now_ms - 40_000));
        far.observed_flow_units = Some(-100_000);
        far.coverage = Some(UpdateCoverage::Complete);
        far.reason = Some("far zone".to_string());

        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT"), ticker_info("ETHUSDT")]);
        scanner.seed_zone(far).unwrap();
        scanner.seed_zone(near).unwrap();

        let rows = scanner.ranked_rows(now_ms);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].zone_id, "near");
        assert_eq!(rows[1].zone_id, "far");
        for row in rows.iter() {
            let summed = row.distance_contribution.unwrap()
                + row.freshness_contribution.unwrap()
                + row.flow_contribution.unwrap();
            assert_eq!(row.total, summed, "{row:?}");
            assert!(!row.total_is_partial);
            let line = row.summary_line();
            assert!(line.contains(&format!("= total {}", row.total)), "{line}");
            assert!(line.contains("dist"), "{line}");
            assert!(line.contains("fresh"), "{line}");
            assert!(line.contains("flow"), "{line}");
        }
        assert_eq!(rows[0].distance_ticks, Some(12));
        assert_eq!(rows[0].distance_contribution, Some(10_000 - 12 * 5));
        assert_eq!(rows[0].freshness_contribution, Some(5_000 - 200));
        assert_eq!(rows[0].flow_contribution, Some(3));
    }

    #[test]
    fn scanner_stable_tie_break_is_insertion_order_independent() {
        let now_ms = 50_000;
        let make = |id: &str, symbol: &str| {
            let mut z = zone(id, symbol, 100.0, 110.0);
            z.last_price = Some(Price::from_f64(105.0));
            z.last_seen_ms = Some(UnixMs::new(now_ms - 1_000));
            z.observed_flow_units = Some(100_000);
            z
        };
        let mut forward = Scanner::new(&[ticker_info("BTCUSDT"), ticker_info("ETHUSDT")]);
        forward.seed_zone(make("zeta", "ETHUSDT")).unwrap();
        forward.seed_zone(make("alpha", "BTCUSDT")).unwrap();
        forward.seed_zone(make("beta", "BTCUSDT")).unwrap();

        let mut reversed = Scanner::new(&[ticker_info("BTCUSDT"), ticker_info("ETHUSDT")]);
        reversed.seed_zone(make("beta", "BTCUSDT")).unwrap();
        reversed.seed_zone(make("alpha", "BTCUSDT")).unwrap();
        reversed.seed_zone(make("zeta", "ETHUSDT")).unwrap();

        let forward_ids: Vec<_> = forward
            .ranked_rows(now_ms)
            .iter()
            .map(|r| r.zone_id.clone())
            .collect();
        let reversed_ids: Vec<_> = reversed
            .ranked_rows(now_ms)
            .iter()
            .map(|r| r.zone_id.clone())
            .collect();
        assert_eq!(forward_ids, reversed_ids);
        // Equal totals: instrument first, then zone id.
        assert_eq!(forward_ids, vec!["alpha", "beta", "zeta"]);
    }

    #[test]
    fn scanner_missing_coverage_and_reason_are_explicit_not_blank_as_zero() {
        let now_ms = 10_000;
        let mut z = zone("bare", "BTCUSDT", 100.0, 110.0);
        z.last_price = Some(Price::from_f64(120.0));
        z.last_seen_ms = Some(UnixMs::new(now_ms));
        z.reason = Some("   ".to_string());

        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT")]);
        scanner.seed_zone(z).unwrap();

        let row = &scanner.ranked_rows(now_ms)[0];
        assert_eq!(coverage_label(row.coverage), MISSING_LABEL);
        assert_eq!(reason_label(row.reason.as_deref()), MISSING_LABEL);
        let line = row.summary_line();
        assert!(line.contains("coverage — missing"), "{line}");
        assert!(line.contains("reason — missing"), "{line}");
        assert!(!line.contains("coverage 0"), "{line}");
        assert!(!line.contains("reason 0"), "{line}");

        let seeded = scanner.zones()[0].seeded_line(now_ms);
        assert!(seeded.contains("coverage — missing"), "{seeded}");
        assert!(seeded.contains("reason — missing"), "{seeded}");
    }

    #[test]
    fn scanner_missing_flow_is_excluded_and_flagged_partial_not_zero() {
        let now_ms = 10_000;
        let mut z = zone("noflow", "BTCUSDT", 100.0, 110.0);
        z.last_price = Some(Price::from_f64(110.0));
        z.last_seen_ms = Some(UnixMs::new(now_ms - 500));

        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT")]);
        scanner.seed_zone(z).unwrap();

        let row = &scanner.ranked_rows(now_ms)[0];
        assert_eq!(row.flow_contribution, None);
        assert!(row.total_is_partial);
        assert_eq!(
            row.total,
            row.distance_contribution.unwrap() + row.freshness_contribution.unwrap()
        );
        let line = row.summary_line();
        assert!(line.contains("flow — missing (excluded)"), "{line}");
        assert!(line.contains("partial total"), "{line}");
        assert!(!line.contains("flow 0"), "{line}");
    }

    #[test]
    fn scanner_event_lag_recorded_before_ingest_and_watchlist_bounded() {
        let first = ticker_info("BTCUSDT");
        let second = ticker_info("ETHUSDT");
        let mut scanner = Scanner::new(&[first, second]);
        assert_eq!(scanner.event_lag_samples(), 0);
        assert_eq!(scanner.event_lag_ms(), None);

        // Observing an accepted update records its lag sample (pane
        // state calls this before ingesting the payload).
        let stream = AdapterStreamKind::Trades {
            ticker_info: second,
        };
        scanner.observe_update(
            &stream,
            &meta(second, 1_000, 1_250, UpdateCoverage::Complete),
        );
        assert_eq!(scanner.event_lag_ms(), Some(250));
        assert_eq!(scanner.event_lag_samples(), 1);
        assert_eq!(scanner.watchlist().len(), 2);
        // One trade + one kline stream per watchlist entry.
        assert_eq!(scanner.desired_streams().len(), 4);

        // The watchlist bound is enforced at creation: extra distinct
        // tickers never enter the watchlist or the subscription set.
        let mut many: Vec<TickerInfo> = (0..MAX_WATCHLIST_TICKERS + 2)
            .map(|index| ticker_info(&format!("COIN{index}")))
            .collect();
        many.push(first);
        let bounded = Scanner::new(&many);
        assert_eq!(bounded.watchlist().len(), MAX_WATCHLIST_TICKERS);
        assert_eq!(bounded.desired_streams().len(), MAX_WATCHLIST_TICKERS * 2);
        assert!(
            !bounded
                .watchlist()
                .iter()
                .any(|info| *info == ticker_info(&format!("COIN{}", MAX_WATCHLIST_TICKERS)))
        );
    }

    #[test]
    fn scanner_coalesced_dirty_ranking_and_seeded_zones_bounded() {
        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT")]);
        let mut z = zone("only", "BTCUSDT", 100.0, 110.0);
        z.last_price = Some(Price::from_f64(105.0));
        z.last_seen_ms = Some(UnixMs::new(9_000));
        scanner.seed_zone(z).unwrap();

        // Seeding marks dirty; the scan+rank runs on the bounded
        // worker via tick/invalidate pumping, not synchronously on
        // ingest or view. Invalidate also issues the historical
        // seeding fetch exactly once (pending until completion).
        let before = scanner.ranked_rows(10_000);
        let action = scanner.invalidate(Some(Instant::now()));
        assert!(
            matches!(action, Some(ChartAction::RequestFetch(_))),
            "unseeded scanner must request its seeding fetch"
        );
        assert_eq!(scanner.ranked_rows(10_000), before);
        pump_scanner(&mut scanner);
        let lines = scanner.render_lines(10_000);
        assert!(
            lines.iter().all(|line| !line.contains("worker")),
            "UI copy must not claim workers by name: {lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("coalesced/dropped")),
            "coalesced/dropped count must be exposed: {lines:?}"
        );

        for index in 0..MAX_SEEDED_ZONES - 1 {
            scanner
                .seed_zone(zone(&format!("z{index}"), "BTCUSDT", 100.0, 110.0))
                .unwrap();
        }
        assert_eq!(
            scanner.seed_zone(zone("overflow", "BTCUSDT", 100.0, 110.0)),
            Err(ScannerError::TooManyZones)
        );
        assert_eq!(scanner.zones().len(), MAX_SEEDED_ZONES);
    }

    #[test]
    fn scanner_seeded_zones_display_under_ranked_rows_with_required_fields() {
        let now_ms = 100_000;
        let mut z = zone("seed-a", "BTCUSDT", 100.0, 110.0);
        z.last_price = Some(Price::from_f64(105.0));
        z.last_seen_ms = Some(UnixMs::new(now_ms - 3_000));
        z.coverage = Some(UpdateCoverage::Partial);
        z.reason = Some("demand shelf".to_string());

        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT")]);
        scanner.seed_zone(z).unwrap();
        pump_scanner(&mut scanner);

        let lines = scanner.render_lines(now_ms);
        let ranked_at = lines.iter().position(|l| l.contains("total")).unwrap();
        let seeded_header_at = lines.iter().position(|l| l == "Seeded zones").unwrap();
        let seeded_at = lines.iter().position(|l| l.starts_with("seed-a")).unwrap();
        assert!(
            ranked_at < seeded_header_at && seeded_header_at < seeded_at,
            "{lines:?}"
        );

        let seeded = &lines[seeded_at];
        assert!(seeded.contains("5m"), "{seeded}"); // timeframe (Timeframe::M5 displays "5m")
        assert!(seeded.contains("[100.0..110.0]"), "{seeded}"); // bounds
        assert!(seeded.contains("age 3000ms"), "{seeded}"); // age
        assert!(seeded.contains("coverage Partial"), "{seeded}");
        assert!(seeded.contains("reason demand shelf"), "{seeded}");
    }

    #[test]
    fn scanner_collapses_and_trade_ingest_updates_price_flow_and_coverage() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let mut z = zone("seed-a", "BTCUSDT", 100.0, 110.0);
        z.coverage = Some(UpdateCoverage::Stale);
        scanner.seed_zone(z).unwrap();

        let stream = AdapterStreamKind::Trades { ticker_info: info };
        scanner.observe_update(&stream, &meta(info, 9_000, 9_400, UpdateCoverage::Complete));
        assert_eq!(scanner.event_lag_ms(), Some(400));
        assert_eq!(scanner.zones()[0].coverage, Some(UpdateCoverage::Complete));

        let buy = Trade::native(
            UnixMs::new(9_500),
            false,
            Price::from_f64(112.0),
            Qty::from_f64(2.0),
        );
        let sell = Trade::native(
            UnixMs::new(9_600),
            true,
            Price::from_f64(111.0),
            Qty::from_f64(0.5),
        );
        scanner.ingest_trades(info, &[buy, sell]);
        let zone = &scanner.zones()[0];
        assert_eq!(zone.last_price, Some(Price::from_f64(111.0)));
        assert_eq!(zone.last_seen_ms, Some(UnixMs::new(9_600)));
        assert_eq!(zone.observed_flow_units, Some(Qty::from_f64(1.5).units));

        scanner.update(Message::ToggleCollapsed);
        assert!(scanner.is_collapsed());
        assert_eq!(scanner.render_lines(10_000).len(), 1);
        scanner.update(Message::ToggleCollapsed);
        assert!(!scanner.is_collapsed());
        assert!(scanner.render_lines(10_000).len() > 1);
    }

    #[test]
    fn scanner_distance_ticks_inside_and_outside_bounds() {
        let info = ticker_info("BTCUSDT");
        assert_eq!(
            distance_ticks(
                Price::from_f64(105.0),
                Price::from_f64(100.0),
                Price::from_f64(110.0),
                info.min_ticksize
            ),
            0
        );
        assert_eq!(
            distance_ticks(
                Price::from_f64(99.5),
                Price::from_f64(100.0),
                Price::from_f64(110.0),
                info.min_ticksize
            ),
            5
        );
        assert_eq!(
            distance_ticks(
                Price::from_f64(111.2),
                Price::from_f64(100.0),
                Price::from_f64(110.0),
                info.min_ticksize
            ),
            12
        );
    }

    #[test]
    fn scanner_pane_registration_kind_and_streams_are_bounded() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        assert!(ContentKind::ALL.contains(&ContentKind::Scanner));
        assert_eq!(ContentKind::Scanner.to_string(), "Scanner");

        let mut state = PaneState::default();
        let streams =
            state.set_content_and_streams(vec![ticker_info("BTCUSDT")], ContentKind::Scanner);
        assert_eq!(state.content.kind(), ContentKind::Scanner);
        assert_eq!(streams.len(), 2);
        assert!(
            streams
                .iter()
                .any(|stream| matches!(stream, StreamKind::Trades { .. }))
        );
        assert!(streams.iter().any(|stream| matches!(
            stream,
            StreamKind::Kline {
                timeframe: SCANNER_TIMEFRAME,
                ..
            }
        )));

        // Persisted variant round-trips through the data layout.
        let persisted = data::Pane::Scanner {
            stream_type: Vec::new(),
            settings: Default::default(),
            link_group: None,
            feed_source: Default::default(),
        };
        let json = serde_json::to_string(&persisted).unwrap();
        assert!(json.contains("\"Scanner\""), "{json}");
        let restored: data::Pane = serde_json::from_str(&json).unwrap();
        assert!(matches!(restored, data::Pane::Scanner { .. }));
    }

    fn displacement_bars(info: TickerInfo, base_ms: u64) -> Vec<Kline> {
        use exchange::Volume;
        // Bars 0..=4 consolidate in [100.0, 104.0] (bar 3 is the last
        // opposing bearish bar); bar 5 displaces bullishly to 108.0;
        // bar 6 is the successor that closes bar 5.
        let ohlc = [
            (101.0, 104.0, 100.5, 103.0),
            (103.0, 103.5, 101.0, 102.0),
            (102.0, 102.5, 100.5, 101.0),
            (101.5, 102.0, 100.0, 100.5),
            (100.5, 103.5, 100.5, 103.0),
            (103.0, 109.0, 103.0, 108.0),
            (108.0, 109.0, 107.5, 108.5),
        ];
        ohlc.iter()
            .enumerate()
            .map(|(index, &(open, high, low, close))| {
                Kline::new(
                    UnixMs::new(base_ms + (index as u64) * SCANNER_TIMEFRAME.to_milliseconds()),
                    open,
                    high,
                    low,
                    close,
                    Volume::TotalOnly(Qty::from_f64(10.0)),
                    info.min_ticksize,
                )
            })
            .collect()
    }

    fn pane_scanner(state: &crate::screen::dashboard::pane::State) -> &Scanner {
        match &state.content {
            super::super::Content::Scanner(Some(panel)) => panel,
            other => panic!("expected a live scanner pane, got {other}"),
        }
    }

    fn ingest_bar(
        state: &mut crate::screen::dashboard::pane::State,
        info: TickerInfo,
        bar: &Kline,
        seq: u64,
    ) -> bool {
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        let meta = UpdateMeta::new(
            state.subscription_generation,
            info,
            bar.time,
            UnixMs::new(bar.time.as_u64() + 250),
            Some(seq),
            (seq > 1).then_some(seq - 1),
            UpdateCoverage::Complete,
        );
        state.ingest_live_kline(&stream, bar, meta, 0)
    }

    #[test]
    fn scanner_pane_seeds_and_ranks_detected_block_in_production_through_state() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        let streams = state.set_content_and_streams(vec![info], ContentKind::Scanner);
        // The newly watched ticker is in the desired (subscribed) set
        // before any update arrives, with no lag sample yet.
        assert!(
            streams
                .iter()
                .any(|stream| { stream.ticker_info().instrument_id() == info.instrument_id() })
        );
        assert_eq!(pane_scanner(&state).event_lag_samples(), 0);

        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        for (index, bar) in bars.iter().enumerate() {
            assert!(
                ingest_bar(&mut state, info, bar, (index + 1) as u64),
                "bar {index} must be accepted"
            );
            if index == 0 {
                // Lag is recorded on the accepted update (before its
                // payload is ingested by state ordering).
                assert_eq!(pane_scanner(&state).event_lag_ms(), Some(250));
                assert_eq!(pane_scanner(&state).event_lag_samples(), 1);
            }
            if index == 5 {
                // The confirming bar is still the trailing (forming)
                // bar: no zone may be fabricated from it yet.
                assert!(pane_scanner(&state).zones().is_empty());
            }
        }

        // Production seeding: the detected block appears without any
        // direct seed_zone call in this test, once the bounded
        // worker job launched by tick/invalidate pumping completes.
        pump_state_scanner(&mut state);
        let scanner = pane_scanner(&state);
        assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
        let zone = &scanner.zones()[0];
        assert_eq!(zone.instrument(), info.instrument_id());
        assert_eq!(zone.timeframe, SCANNER_TIMEFRAME);
        assert_eq!(zone.lower, Price::from_f64(100.0));
        assert_eq!(zone.upper, Price::from_f64(102.0));
        assert_eq!(zone.coverage, Some(UpdateCoverage::Complete));
        let reason = zone.reason.as_deref().expect("detected zone reason");
        assert!(reason.contains("Bullish"), "{reason}");
        assert!(reason.contains("Fresh"), "{reason}");

        let now_ms = bars[6].time.as_u64() + SCANNER_TIMEFRAME.to_milliseconds();
        let rows = scanner.ranked_rows(now_ms);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.distance_ticks, Some(65));
        assert_eq!(row.distance_contribution, Some(10_000 - 65 * 5));
        assert_eq!(row.freshness_contribution, Some(0));
        assert_eq!(row.flow_contribution, None);
        assert!(row.total_is_partial);
        assert_eq!(row.total, 10_000 - 65 * 5);
        let line = row.summary_line();
        assert!(line.contains("= partial total 9675"), "{line}");
        assert!(line.contains("coverage Complete"), "{line}");
        assert!(line.contains("reason order-block"), "{line}");
    }

    #[test]
    fn scanner_gap_and_stale_inputs_do_not_fabricate_rows_through_state() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        let base_ms = 1_700_000_000_000;
        let mut bars = displacement_bars(info, base_ms);
        // Remove bar 4's slot: the confirming bar arrives one timeframe
        // late. Splicing across the gap would detect a block; the
        // scanner must reset its series instead and seed nothing.
        bars.remove(4);
        for (index, bar) in bars.iter().enumerate() {
            assert!(ingest_bar(&mut state, info, bar, (index + 1) as u64));
        }
        pump_state_scanner(&mut state);
        assert!(
            pane_scanner(&state).zones().is_empty(),
            "gap must not fabricate zones: {:?}",
            pane_scanner(&state).zones()
        );
        assert!(
            pane_scanner(&state)
                .ranked_rows(base_ms + 10 * SCANNER_TIMEFRAME.to_milliseconds())
                .is_empty()
        );

        // A stale-sequence delivery (sequence 6 already seen) is
        // rejected by state and changes nothing.
        let stale = bars[5];
        assert!(!ingest_bar(&mut state, info, &stale, 6));
        assert!(pane_scanner(&state).zones().is_empty());
    }

    #[test]
    fn scanner_historical_path_seeds_zones_without_live_ingest_and_clears_fetch() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        // Invalidate must request the historical kline seeding fetch
        // (same shape candlestick panes emit) until seeded bars exist.
        let reqs = match state.invalidate(Instant::now()) {
            Some(crate::screen::dashboard::pane::Action::Chart(ChartAction::RequestFetch(
                reqs,
            ))) => reqs,
            _ => panic!("expected RequestFetch from scanner invalidate"),
        };
        assert_eq!(reqs.len(), 1);
        let req_id = reqs[0].req_id;
        assert!(matches!(
            reqs[0].stream,
            Some(StreamKind::Kline {
                timeframe: SCANNER_TIMEFRAME,
                ..
            })
        ));
        assert!(matches!(reqs[0].fetch, FetchRange::Kline(..)));
        // A second invalidate while the fetch is pending must not
        // duplicate it (no fetch loop).
        assert!(state.invalidate(Instant::now()).is_none());

        let ds = test_data_sources();
        let _ = state.request_fetch(&ds, reqs);

        // Historical bars only — no live ingest, no lag samples.
        let bars = displacement_bars(info, 1_700_000_000_000);
        state.insert_hist_klines(Some(req_id), SCANNER_TIMEFRAME, info, &bars, true, true);
        assert_eq!(pane_scanner(&state).event_lag_samples(), 0);
        pump_state_scanner(&mut state);

        {
            let scanner = pane_scanner(&state);
            assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
            assert!(scanner.is_seeded(info, SCANNER_TIMEFRAME));
        }

        // Completion cleared the request: invalidate no longer asks.
        assert!(state.invalidate(Instant::now()).is_none());
    }

    #[test]
    fn scanner_seed_fetch_specs_pending_then_seeded_no_loop() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let specs = scanner.take_seed_fetch_specs();
        assert_eq!(specs.len(), 1);
        let req_id = specs[0].req_id;
        assert!(scanner.take_seed_fetch_specs().is_empty());
        scanner.note_historical_batch(info, SCANNER_TIMEFRAME, Some(req_id), false);
        assert!(scanner.take_seed_fetch_specs().is_empty());
        scanner.note_historical_batch(info, SCANNER_TIMEFRAME, Some(req_id), true);
        assert!(scanner.is_seeded(info, SCANNER_TIMEFRAME));
        assert!(scanner.take_seed_fetch_specs().is_empty());
        assert!(scanner.invalidate(Some(Instant::now())).is_none());
    }

    #[test]
    fn scanner_lag_recorded_before_watchlist_growth() {
        let first = ticker_info("BTCUSDT");
        let second = ticker_info("ETHUSDT");
        let mut scanner = Scanner::new(&[first]);
        assert_eq!(scanner.event_lag_samples(), 0);
        assert!(
            !scanner
                .desired_streams()
                .iter()
                .any(|stream| { stream.ticker_info().instrument_id() == second.instrument_id() })
        );

        // The add flow validates first, then snapshots the actual
        // prior lag before the watchlist (and its streams) grows.
        // No coverage is fabricated for the new ticker: it stays
        // missing until a real update arrives for it.
        let added = scanner
            .add_ticker_with_prior_lag(second, Some((UnixMs::new(5_000), UnixMs::new(5_300))))
            .unwrap();
        assert!(added);
        assert_eq!(scanner.event_lag_samples(), 1);
        assert_eq!(scanner.event_lag_ms(), Some(300));
        assert_eq!(scanner.coverage_for(second.instrument_id()), None);
        assert!(
            scanner
                .desired_streams()
                .iter()
                .any(|stream| { stream.ticker_info().instrument_id() == second.instrument_id() })
        );
        assert_eq!(scanner.desired_streams().len(), 4);

        // With no actual prior lag the add still succeeds but the
        // lag stays explicitly unknown: no synthesized sample.
        let third = ticker_info("SOLUSDT");
        assert!(scanner.add_ticker_with_prior_lag(third, None).unwrap());
        assert_eq!(scanner.event_lag_samples(), 1);
        assert_eq!(scanner.event_lag_ms(), Some(300));
        assert_eq!(scanner.coverage_for(third.instrument_id()), None);
        assert!(
            scanner
                .desired_streams()
                .iter()
                .any(|stream| { stream.ticker_info().instrument_id() == third.instrument_id() })
        );
    }

    #[test]
    fn scanner_rejected_add_records_no_lag_coverage_or_dirty() {
        let first = ticker_info("BTCUSDT");
        let second = ticker_info("ETHUSDT");
        let mut scanner = Scanner::new(&[first, second]);
        // Baseline from a real accepted update.
        scanner.observe_update(
            &AdapterStreamKind::Trades { ticker_info: first },
            &meta(first, 1_000, 1_400, UpdateCoverage::Partial),
        );
        assert_eq!(scanner.event_lag_samples(), 1);
        let generation_before = scanner.generation;
        let streams_before = scanner.desired_streams();

        // Duplicate add: rejected before any mutation.
        let duplicate = scanner
            .add_ticker_with_prior_lag(first, Some((UnixMs::new(2_000), UnixMs::new(9_999))))
            .unwrap();
        assert!(!duplicate);
        assert_eq!(scanner.event_lag_samples(), 1);
        assert_eq!(scanner.event_lag_ms(), Some(400));
        assert_eq!(
            scanner.coverage_for(first.instrument_id()),
            Some(UpdateCoverage::Partial)
        );
        assert_eq!(scanner.generation, generation_before);
        assert_eq!(scanner.desired_streams(), streams_before);
        assert_eq!(scanner.watchlist().len(), 2);

        // At capacity: rejected before any mutation.
        let many: Vec<TickerInfo> = (0..MAX_WATCHLIST_TICKERS)
            .map(|index| ticker_info(&format!("COIN{index}")))
            .collect();
        let mut full = Scanner::new(&many);
        let extra = ticker_info("COINEXTRA");
        let generation_before = full.generation;
        assert_eq!(
            full.add_ticker_with_prior_lag(extra, Some((UnixMs::new(1_000), UnixMs::new(1_999)))),
            Err(ScannerError::TooManyTickers)
        );
        assert_eq!(full.event_lag_samples(), 0);
        assert_eq!(full.event_lag_ms(), None);
        assert_eq!(full.coverage_for(extra.instrument_id()), None);
        assert_eq!(full.generation, generation_before);
        assert_eq!(full.watchlist().len(), MAX_WATCHLIST_TICKERS);
        assert_eq!(full.desired_streams().len(), MAX_WATCHLIST_TICKERS * 2);
        assert!(!full.can_add_ticker(extra));
        assert!(scanner.can_add_ticker(ticker_info("SOLUSDT")));
        assert!(!scanner.can_add_ticker(first));
    }

    #[test]
    fn scanner_remove_ticker_and_clear_state_clear_zones_and_coverage() {
        let info = ticker_info("BTCUSDT");
        let other = ticker_info("ETHUSDT");
        let mut scanner = Scanner::new(&[info, other]);
        scanner
            .seed_zone(zone("btc-zone", "BTCUSDT", 100.0, 110.0))
            .unwrap();
        scanner
            .seed_zone(zone("eth-zone", "ETHUSDT", 100.0, 110.0))
            .unwrap();
        let stream = AdapterStreamKind::Trades { ticker_info: other };
        scanner.observe_update(&stream, &meta(other, 9_000, 9_100, UpdateCoverage::Partial));
        assert_eq!(
            scanner.coverage_for(other.instrument_id()),
            Some(UpdateCoverage::Partial)
        );

        assert!(scanner.remove_ticker(other));
        assert_eq!(scanner.coverage_for(other.instrument_id()), None);
        assert!(
            scanner
                .zones()
                .iter()
                .all(|zone| zone.instrument() != other.instrument_id())
        );
        assert_eq!(scanner.zones().len(), 1);

        scanner.clear_state();
        assert!(scanner.zones().is_empty());
        assert_eq!(scanner.coverage_for(info.instrument_id()), None);
        assert_eq!(scanner.event_lag_ms(), None);
        assert_eq!(scanner.event_lag_samples(), 0);
        pump_scanner(&mut scanner);
        assert!(scanner.zones().is_empty());
        assert!(scanner.cached_ranked_rows().is_empty());
    }

    #[test]
    fn scanner_ingest_marks_dirty_coalesced_without_synchronous_scan() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let bars = displacement_bars(info, 1_700_000_000_000);
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        for bar in &bars {
            scanner.ingest_kline(&stream, bar);
        }
        // Ingest buffered and marked dirty only: no scan ran yet.
        assert!(scanner.zones().is_empty());
        assert!(
            scanner.dropped_count() > 0,
            "coalesced marks must be counted"
        );
        assert!(scanner.render_lines(1_800_000_000_000).iter().any(|line| {
            line.contains(&format!("coalesced/dropped {}", scanner.dropped_count()))
        }));

        pump_scanner(&mut scanner);
        assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
        assert_eq!(scanner.cached_ranked_rows().len(), 1);
    }

    #[test]
    fn scanner_superseded_scan_result_is_discarded_before_newer_scan_applies() {
        use exchange::Volume;

        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        for bar in &bars {
            scanner.ingest_kline(&stream, bar);
        }
        assert!(scanner.zones().is_empty());

        // Launch exactly one bounded job, then supersede it with a
        // newer ingest before polling any result. The in-flight
        // result belongs to the older generation, so it must be
        // discarded on arrival rather than applied.
        scanner.pump_worker();
        assert!(scanner.scan_pending());
        let extra = Kline::new(
            UnixMs::new(base_ms + 7 * SCANNER_TIMEFRAME.to_milliseconds()),
            108.5,
            109.0,
            108.0,
            108.8,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        scanner.ingest_kline(&stream, &extra);

        pump_scanner(&mut scanner);
        assert_eq!(scanner.discarded_count(), 1);
        // Only the newer scan (over all eight bars) was applied.
        assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
        assert_eq!(scanner.cached_ranked_rows().len(), 1);
    }

    #[test]
    fn scanner_remove_ticker_clears_cached_ranked_immediately_and_reranks() {
        let btc = ticker_info("BTCUSDT");
        let eth = ticker_info("ETHUSDT");
        let mut scanner = Scanner::new(&[btc, eth]);
        let mut btc_zone = zone("btc-zone", "BTCUSDT", 100.0, 110.0);
        btc_zone.last_price = Some(Price::from_f64(105.0));
        btc_zone.last_seen_ms = Some(UnixMs::new(9_000));
        let mut eth_zone = zone("eth-zone", "ETHUSDT", 100.0, 110.0);
        eth_zone.last_price = Some(Price::from_f64(105.0));
        eth_zone.last_seen_ms = Some(UnixMs::new(9_000));
        scanner.seed_zone(btc_zone).unwrap();
        scanner.seed_zone(eth_zone).unwrap();
        pump_scanner(&mut scanner);
        assert_eq!(scanner.cached_ranked_rows().len(), 2);

        assert!(scanner.remove_ticker(eth));

        // The ranked cache is purged synchronously: no stale ETH row
        // can render while the next scan is still pending, and the
        // survivor keeps a contiguous rank.
        assert_eq!(scanner.cached_ranked_rows().len(), 1);
        assert_eq!(scanner.cached_ranked_rows()[0].zone_id, "btc-zone");
        assert_eq!(scanner.cached_ranked_rows()[0].rank, 1);
        let lines = scanner.render_lines(10_000);
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("eth-zone") && !line.contains("ETHUSDT")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("btc-zone")),
            "{lines:?}"
        );
        assert_eq!(scanner.zones().len(), 1);
    }

    #[test]
    fn scanner_clear_state_resets_lag_and_discards_stale_generation_result() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        scanner.observe_update(
            &AdapterStreamKind::Trades { ticker_info: info },
            &meta(info, 9_000, 9_400, UpdateCoverage::Complete),
        );
        assert_eq!(scanner.event_lag_ms(), Some(400));
        assert_eq!(scanner.event_lag_samples(), 1);

        // Launch one in-flight scan, then reset (feed-source change)
        // before its result lands.
        let bars = displacement_bars(info, 1_700_000_000_000);
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        for bar in &bars {
            scanner.ingest_kline(&stream, bar);
        }
        scanner.pump_worker();
        assert!(scanner.scan_pending());

        scanner.clear_state();
        assert_eq!(scanner.event_lag_ms(), None);
        assert_eq!(scanner.event_lag_samples(), 0);
        assert!(scanner.zones().is_empty());
        assert!(scanner.cached_ranked_rows().is_empty());
        assert_eq!(scanner.coverage_for(info.instrument_id()), None);

        // The stale-generation result must be discarded, not applied:
        // nothing resurrects and the lag stays unknown.
        pump_scanner(&mut scanner);
        assert_eq!(scanner.discarded_count(), 1);
        assert!(scanner.zones().is_empty());
        assert!(scanner.cached_ranked_rows().is_empty());
        assert_eq!(scanner.event_lag_ms(), None);
        assert_eq!(scanner.event_lag_samples(), 0);
    }

    #[test]
    fn scanner_out_of_order_trades_and_rescan_preserve_newer_price() {
        use exchange::Volume;

        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        scanner
            .seed_zone(zone("seed-a", "BTCUSDT", 100.0, 110.0))
            .unwrap();

        // Newer trade first, then an older one: the older trade
        // counts toward flow but must not regress price/seen.
        let newer = Trade::native(
            UnixMs::new(9_600),
            false,
            Price::from_f64(112.0),
            Qty::from_f64(2.0),
        );
        let older = Trade::native(
            UnixMs::new(9_500),
            false,
            Price::from_f64(999.0),
            Qty::from_f64(1.0),
        );
        scanner.ingest_trades(info, &[newer, older]);
        {
            let zone = &scanner.zones()[0];
            assert_eq!(zone.last_price, Some(Price::from_f64(112.0)));
            assert_eq!(zone.last_seen_ms, Some(UnixMs::new(9_600)));
            assert_eq!(zone.observed_flow_units, Some(Qty::from_f64(3.0).units));
        }

        // Rescan: a trade newer than every bar must survive the
        // rebuild, instead of the zone regressing to the latest
        // bar close/time.
        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        let mut prod_scanner = Scanner::new(&[info]);
        for bar in &bars {
            prod_scanner.ingest_kline(&stream, bar);
        }
        pump_scanner(&mut prod_scanner);
        assert_eq!(prod_scanner.zones().len(), 1, "{:?}", prod_scanner.zones());

        let step = SCANNER_TIMEFRAME.to_milliseconds();
        let trade_time = UnixMs::new(base_ms + 10 * step);
        prod_scanner.ingest_trades(
            info,
            &[Trade::native(
                trade_time,
                false,
                Price::from_f64(115.0),
                Qty::from_f64(1.0),
            )],
        );
        assert_eq!(
            prod_scanner.zones()[0].last_price,
            Some(Price::from_f64(115.0))
        );

        // One more (older-than-trade) bar triggers a rescan whose
        // latest bar is still behind the trade.
        let extra = Kline::new(
            UnixMs::new(base_ms + 7 * step),
            108.5,
            109.0,
            108.0,
            108.8,
            Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        prod_scanner.ingest_kline(&stream, &extra);
        pump_scanner(&mut prod_scanner);

        assert_eq!(prod_scanner.zones().len(), 1, "{:?}", prod_scanner.zones());
        let rebuilt = &prod_scanner.zones()[0];
        assert_eq!(rebuilt.last_price, Some(Price::from_f64(115.0)));
        assert_eq!(rebuilt.last_seen_ms, Some(trade_time));
        assert_eq!(rebuilt.observed_flow_units, Some(Qty::from_f64(1.0).units));
    }

    #[test]
    fn scanner_ingest_trades_unwatched_instrument_never_grows_flow() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);

        // Trades for unwatched instruments (distinct symbols far
        // beyond the watchlist bound) create no flow entries.
        for index in 0..32 {
            let other = ticker_info(&format!("COIN{index}"));
            scanner.ingest_trades(
                other,
                &[Trade::native(
                    UnixMs::new(9_000 + index),
                    false,
                    Price::from_f64(100.0),
                    Qty::from_f64(1.0),
                )],
            );
        }
        assert!(scanner.flow_by_instrument.is_empty());
        assert_eq!(scanner.coverage_for(info.instrument_id()), None);

        // Watched trades still accumulate, bounded by the watchlist.
        scanner.ingest_trades(
            info,
            &[Trade::native(
                UnixMs::new(9_500),
                true,
                Price::from_f64(100.0),
                Qty::from_f64(0.5),
            )],
        );
        assert_eq!(scanner.flow_by_instrument.len(), 1);
        assert_eq!(
            scanner.flow_by_instrument[0],
            (info.instrument_id(), -Qty::from_f64(0.5).units)
        );
    }

    #[test]
    fn scanner_without_klines_shows_explicit_empty_state_not_fabricated_rows() {
        // No klines (or trades) ingested: the pane must show its
        // explicit empty state, never a fabricated ranked row.
        let mut scanner = Scanner::new(&[ticker_info("BTCUSDT")]);
        assert!(scanner.zones().is_empty());
        assert!(scanner.cached_ranked_rows().is_empty());
        assert!(scanner.ranked_rows(100_000).is_empty());

        let lines = scanner.render_lines(100_000);
        let joined = lines.join("\n");
        assert!(joined.contains("No seeded zones yet"), "{joined}");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("= total") || line.contains("partial total")),
            "empty scanner must not fabricate a ranked total: {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.starts_with('#')),
            "empty scanner must not fabricate ranked rows: {lines:?}"
        );

        // Draining the (idle) worker changes nothing without input.
        pump_scanner(&mut scanner);
        assert!(scanner.zones().is_empty());
        assert!(
            scanner
                .render_lines(100_000)
                .iter()
                .any(|line| line.contains("No seeded zones yet"))
        );
    }

    #[test]
    fn scanner_mid_list_selection_survives_resort_and_new_bars_by_zone_identity() {
        let btc = ticker_info("BTCUSDT");
        let eth = ticker_info("ETHUSDT");
        let scored = |id: &str, symbol: &str, lower: f64, upper: f64, price: f64| {
            let mut z = zone(id, symbol, lower, upper);
            z.last_price = Some(Price::from_f64(price));
            z.last_seen_ms = Some(UnixMs::new(9_000));
            z.observed_flow_units = Some(100_000);
            z
        };
        let mut scanner = Scanner::new(&[btc, eth]);
        scanner
            .seed_zone(scored("top", "BTCUSDT", 100.0, 110.0, 105.0))
            .unwrap();
        scanner
            .seed_zone(scored("mid", "BTCUSDT", 120.0, 130.0, 131.0))
            .unwrap();
        scanner
            .seed_zone(scored("eth-zone", "ETHUSDT", 100.0, 110.0, 220.0))
            .unwrap();
        pump_scanner(&mut scanner);

        let ids: Vec<_> = scanner
            .cached_ranked_rows()
            .iter()
            .map(|row| row.zone_id.clone())
            .collect();
        assert_eq!(ids, vec!["top", "mid", "eth-zone"], "{ids:?}");

        // Select the mid-list row through the pane message path.
        let mid_selection = ZoneSelection::from_row(&scanner.cached_ranked_rows()[1]);
        scanner.update(Message::RowSelected(mid_selection));
        let row = scanner.selected_ranked_row().expect("mid row selected");
        assert_eq!(row.zone_id, "mid");
        assert_eq!(row.rank, 2);
        let expected = ZoneHighlight {
            zone_id: "mid".to_string(),
            instrument: btc.instrument_id(),
            timeframe: Timeframe::M5,
            lower: Price::from_f64(120.0),
            upper: Price::from_f64(130.0),
        };
        assert_eq!(scanner.selected_highlight(), Some(expected.clone()));

        // An unknown zone can never displace the selection.
        assert!(!scanner.select_zone(ZoneSelection {
            zone_id: "nope".to_string(),
            instrument: btc.instrument_id(),
            timeframe: Timeframe::M5,
        }));
        assert_eq!(scanner.selected_highlight(), Some(expected.clone()));

        // Resort by identity, not index: an in-zone ETH trade lifts
        // the bottom row above the selected BTC zone.
        scanner.ingest_trades(
            eth,
            &[Trade::native(
                UnixMs::new(9_600),
                false,
                Price::from_f64(105.0),
                Qty::from_f64(0.001),
            )],
        );
        pump_scanner(&mut scanner);
        let ids: Vec<_> = scanner
            .cached_ranked_rows()
            .iter()
            .map(|row| row.zone_id.clone())
            .collect();
        assert_eq!(ids, vec!["top", "eth-zone", "mid"], "{ids:?}");
        let row = scanner
            .selected_ranked_row()
            .expect("selection survives resort");
        assert_eq!(row.zone_id, "mid");
        assert_eq!(row.rank, 3, "selection follows the zone, not its old index");
        assert_eq!(scanner.selected_highlight(), Some(expected.clone()));

        // New bars rescan the panel; the same zone stays selected at
        // its exact bounds and is marked in the rendered rows.
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: btc,
        };
        let bar = Kline::new(
            UnixMs::new(1_700_000_000_000),
            130.0,
            132.0,
            129.0,
            131.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            btc.min_ticksize,
        );
        scanner.ingest_kline(&stream, &bar);
        pump_scanner(&mut scanner);
        assert_eq!(scanner.selected_highlight(), Some(expected));
        let lines = scanner.render_lines(1_700_000_300_000);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("[120.0..130.0]") && line.contains("selected")),
            "selected row must be marked at its exact bounds: {lines:?}"
        );
    }

    #[test]
    fn scanner_retired_zone_selection_is_cleared_by_real_rescan_and_never_rebinds() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let base_ms = 1_700_000_000_000;
        let step = SCANNER_TIMEFRAME.to_milliseconds();
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        for bar in displacement_bars(info, base_ms) {
            scanner.ingest_kline(&stream, &bar);
        }
        pump_scanner(&mut scanner);
        assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
        let retired_identity = ZoneSelection::from_zone(&scanner.zones()[0].clone());
        assert!(scanner.select_zone(retired_identity.clone()));
        assert!(scanner.selected_highlight().is_some());

        // A bar closing below the zone invalidates the block; the
        // next real worker rescan retires the production zone.
        let invalidating = Kline::new(
            UnixMs::new(base_ms + 7 * step),
            108.5,
            109.0,
            98.5,
            99.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        scanner.ingest_kline(&stream, &invalidating);
        // The invalidating bar completes only once a successor
        // exists (the snapshot treats the last bar as forming).
        let successor = Kline::new(
            UnixMs::new(base_ms + 8 * step),
            99.0,
            100.0,
            98.0,
            99.5,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        scanner.ingest_kline(&stream, &successor);
        pump_scanner(&mut scanner);

        assert!(
            scanner.zones().is_empty(),
            "invalidated production zone must retire: {:?}",
            scanner.zones()
        );
        assert_eq!(
            scanner.selected_zone_key(),
            None,
            "retirement must explicitly clear the selection key"
        );
        assert_eq!(scanner.selected_highlight(), None);
        assert_eq!(scanner.selected_ranked_row(), None);

        // A later zone reusing the exact retired identity (same
        // zone_id, instrument and timeframe) at different bounds
        // must not silently rebind the cleared selection.
        let mut reuse = SeededZone::new(
            retired_identity.zone_id.clone(),
            info,
            SCANNER_TIMEFRAME,
            Price::from_f64(90.0),
            Price::from_f64(95.0),
        );
        reuse.last_price = Some(Price::from_f64(92.0));
        reuse.last_seen_ms = Some(UnixMs::new(base_ms + 8 * step));
        scanner.seed_zone(reuse).unwrap();
        assert_eq!(
            scanner.selected_zone_key(),
            None,
            "same-identity later zone must not rebind a retired selection"
        );
        assert_eq!(scanner.selected_highlight(), None);
        pump_scanner(&mut scanner);
        assert_eq!(scanner.selected_zone_key(), None);
        assert_eq!(scanner.selected_highlight(), None);
    }

    #[test]
    fn scanner_rescan_with_corrected_origin_bar_moves_highlight_to_new_exact_bounds() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let base_ms = 1_700_000_000_000;
        let step = SCANNER_TIMEFRAME.to_milliseconds();
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        for bar in displacement_bars(info, base_ms) {
            scanner.ingest_kline(&stream, &bar);
        }
        pump_scanner(&mut scanner);
        assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
        assert_eq!(scanner.zones()[0].lower, Price::from_f64(100.0));
        assert_eq!(scanner.zones()[0].upper, Price::from_f64(102.0));
        let selection = ZoneSelection::from_zone(&scanner.zones()[0].clone());
        assert!(scanner.select_zone(selection));
        assert_eq!(
            scanner.selected_highlight().map(|h| (h.lower, h.upper)),
            Some((Price::from_f64(100.0), Price::from_f64(102.0)))
        );

        // Correct the origin bar (index 3, the last opposing bar)
        // through a real ingest: its low widens 100.0 -> 99.0. The
        // next real worker rescan rebuilds the same zone identity
        // at the corrected bounds, and the highlight must follow.
        let corrected_origin = Kline::new(
            UnixMs::new(base_ms + 3 * step),
            101.5,
            102.0,
            99.0,
            100.5,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        scanner.ingest_kline(&stream, &corrected_origin);
        let extra = Kline::new(
            UnixMs::new(base_ms + 7 * step),
            108.5,
            109.0,
            108.0,
            108.8,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        scanner.ingest_kline(&stream, &extra);
        pump_scanner(&mut scanner);

        assert_eq!(scanner.zones().len(), 1, "{:?}", scanner.zones());
        assert_eq!(
            scanner.selected_zone_key(),
            Some(&ZoneSelection::from_zone(&scanner.zones()[0].clone())),
            "same zone identity stays selected across the bounds correction"
        );
        assert_eq!(
            scanner.selected_highlight().map(|h| (h.lower, h.upper)),
            Some((Price::from_f64(99.0), Price::from_f64(102.0))),
            "highlight must move to the rescan's exact new bounds"
        );
    }

    fn make_kline(
        info: TickerInfo,
        base_ms: u64,
        index: u64,
        open: f64,
        high: f64,
        low: f64,
        close: f64,
    ) -> Kline {
        Kline::new(
            UnixMs::new(base_ms + index * SCANNER_TIMEFRAME.to_milliseconds()),
            open,
            high,
            low,
            close,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        )
    }

    fn dispatch_scanner_msg(state: &mut crate::screen::dashboard::pane::State, message: Message) {
        let mut chart_settings = data::chart::kline::ChartSettings::default();
        let resources = crate::layout::SharedChartResources::default();
        let _ = state.update(
            crate::screen::dashboard::pane::Event::ScannerInteraction(message),
            &mut chart_settings,
            &resources,
        );
    }

    #[test]
    fn scanner_alert_transition_dedupes_duplicate_delivery_and_reconnect_replay() {
        use crate::screen::dashboard::demo::FeedSource;
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        for (index, bar) in bars.iter().enumerate() {
            assert!(ingest_bar(&mut state, info, bar, (index + 1) as u64));
        }
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).zones().len(), 1);
        let selection = ZoneSelection::from_zone(&pane_scanner(&state).zones()[0]);

        // Add rule for selected zone + Touched transition through production UI message path.
        dispatch_scanner_msg(&mut state, Message::RowSelected(selection.clone()));
        dispatch_scanner_msg(
            &mut state,
            Message::SelectAlertTransition(OrderBlockState::Touched),
        );
        dispatch_scanner_msg(&mut state, Message::AddRuleForSelectedZone);
        assert_eq!(pane_scanner(&state).alert_rules().len(), 1);
        let rule_id = pane_scanner(&state).alert_rules()[0].id;
        assert!(pane_scanner(&state).alert_history().is_empty());

        // Bar 7 dips into proximal half [100.0..102.0] (101.5 > 101.0 mid) -> Touched;
        // Bar 8 closes bar 7.
        let touch_bar = make_kline(info, base_ms, 7, 108.5, 108.5, 101.5, 104.0);
        let close_touch_bar = make_kline(info, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        assert!(ingest_bar(&mut state, info, &touch_bar, 8));
        assert!(ingest_bar(&mut state, info, &close_touch_bar, 9));
        pump_state_scanner(&mut state);

        {
            let scanner = pane_scanner(&state);
            assert_eq!(scanner.alert_history().len(), 1);
            let entry = &scanner.alert_history()[0];
            assert_eq!(entry.rule_id, rule_id);
            assert_eq!(entry.rule_key.instrument, info.instrument_id());
            assert_eq!(entry.rule_key.venue, info.instrument_id().venue);
            assert_eq!(entry.rule_key.timeframe, SCANNER_TIMEFRAME);
            assert_eq!(entry.transition, OrderBlockState::Touched);
            assert_eq!(entry.bar_time, touch_bar.time);
            assert_eq!(entry.lower, Price::from_f64(100.0));
            assert_eq!(entry.upper, Price::from_f64(102.0));
        }

        // Duplicate delivery of the same bars (via pane rejection + snapshot re-delivery) -> still 1.
        assert!(!ingest_bar(&mut state, info, &touch_bar, 8));
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        let dup_snapshot_meta = UpdateMeta::new(
            state.subscription_generation,
            info,
            close_touch_bar.time,
            UnixMs::new(close_touch_bar.time.as_u64() + 250),
            Some(9),
            Some(8),
            UpdateCoverage::Snapshot,
        );
        assert!(state.ingest_live_kline(&stream, &touch_bar, dup_snapshot_meta, 0));
        assert!(state.ingest_live_kline(&stream, &close_touch_bar, dup_snapshot_meta, 0));
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).alert_history().len(), 1);

        // Simulate reconnect replay: reset feed source (`clear_state`) + bump generation,
        // then re-ingest all the exact same bars with the same timestamps.
        let next_gen = state.subscription_generation.saturating_add(1);
        state.set_feed_source(FeedSource::Live { connected: false }, next_gen);
        assert!(pane_scanner(&state).zones().is_empty());
        assert_eq!(pane_scanner(&state).alert_rules().len(), 1);
        assert_eq!(pane_scanner(&state).alert_history().len(), 1);

        for (index, bar) in bars.iter().enumerate() {
            assert!(ingest_bar(&mut state, info, bar, (index + 1) as u64));
        }
        assert!(ingest_bar(&mut state, info, &touch_bar, 8));
        assert!(ingest_bar(&mut state, info, &close_touch_bar, 9));
        pump_state_scanner(&mut state);

        let scanner = pane_scanner(&state);
        assert_eq!(scanner.zones().len(), 1);
        assert_eq!(
            scanner.alert_history().len(),
            1,
            "reconnect replay must not re-alert"
        );
        assert!(scanner.alert_engine().deduped_count() >= 1);
    }

    #[test]
    fn scanner_alert_mute_suppresses_and_unmute_resumes_only_future_transitions() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        // Expected prod zone id from bar 3 (Bullish).
        let expected_zone_id = format!(
            "{PROD_ZONE_PREFIX}{}:{}:Bullish:{}",
            info.instrument_id(),
            SCANNER_TIMEFRAME.to_milliseconds(),
            bars[3].time.as_u64()
        );
        // Pre-register Fresh rule before bar 6 closes bar 5 so Fresh produces initial history.
        let fresh_rule_id = match &mut state.content {
            super::super::Content::Scanner(Some(panel)) => panel
                .add_alert_rule(AlertRuleKey::new(
                    info.instrument_id(),
                    SCANNER_TIMEFRAME,
                    expected_zone_id.clone(),
                    OrderBlockState::Fresh,
                ))
                .unwrap(),
            _ => unreachable!(),
        };
        assert_eq!(fresh_rule_id, 1);

        for (index, bar) in bars.iter().enumerate() {
            assert!(ingest_bar(&mut state, info, bar, (index + 1) as u64));
        }
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).alert_history().len(), 1);
        assert_eq!(
            pane_scanner(&state).alert_history()[0].transition,
            OrderBlockState::Fresh
        );

        // Select the zone and add Touched + Mitigated rules via UI messages, then mute both.
        let selection = ZoneSelection::from_zone(&pane_scanner(&state).zones()[0]);
        dispatch_scanner_msg(&mut state, Message::RowSelected(selection));
        dispatch_scanner_msg(
            &mut state,
            Message::SelectAlertTransition(OrderBlockState::Touched),
        );
        dispatch_scanner_msg(&mut state, Message::AddRuleForSelectedZone);
        dispatch_scanner_msg(
            &mut state,
            Message::SelectAlertTransition(OrderBlockState::Mitigated),
        );
        dispatch_scanner_msg(&mut state, Message::AddRuleForSelectedZone);
        assert_eq!(pane_scanner(&state).alert_rules().len(), 3);
        let touched_rule_id = pane_scanner(&state).alert_rules()[1].id;
        let mitigated_rule_id = pane_scanner(&state).alert_rules()[2].id;

        dispatch_scanner_msg(&mut state, Message::ToggleRuleMuted(touched_rule_id));
        dispatch_scanner_msg(&mut state, Message::ToggleRuleMuted(mitigated_rule_id));
        assert!(pane_scanner(&state).alert_rules()[1].muted);
        assert!(pane_scanner(&state).alert_rules()[2].muted);

        // Drive Touched transition while muted -> 0 new alerts, Fresh history intact.
        let touch_bar = make_kline(info, base_ms, 7, 108.5, 108.5, 101.5, 104.0);
        let close_touch_bar = make_kline(info, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        assert!(ingest_bar(&mut state, info, &touch_bar, 8));
        assert!(ingest_bar(&mut state, info, &close_touch_bar, 9));
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).alert_history().len(), 1);
        assert_eq!(
            pane_scanner(&state).alert_history()[0].transition,
            OrderBlockState::Fresh
        );
        assert_eq!(
            pane_scanner(&state).alert_engine().suppressed_muted_count(),
            1
        );

        // Unmute both rules + drive an idle bar -> muted Touched must NOT backfill.
        dispatch_scanner_msg(&mut state, Message::ToggleRuleMuted(touched_rule_id));
        dispatch_scanner_msg(&mut state, Message::ToggleRuleMuted(mitigated_rule_id));
        assert!(!pane_scanner(&state).alert_rules()[1].muted);
        assert!(!pane_scanner(&state).alert_rules()[2].muted);

        let idle_bar = make_kline(info, base_ms, 9, 104.5, 106.0, 103.5, 105.0);
        assert!(ingest_bar(&mut state, info, &idle_bar, 10));
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).alert_history().len(), 1);

        // Drive Mitigated transition after unmute -> alerts only on Mitigated; Touched never appears.
        let mitigate_bar = make_kline(info, base_ms, 10, 105.0, 105.5, 101.0, 102.5);
        let close_mitigate_bar = make_kline(info, base_ms, 11, 102.5, 103.5, 102.0, 103.0);
        assert!(ingest_bar(&mut state, info, &mitigate_bar, 11));
        assert!(ingest_bar(&mut state, info, &close_mitigate_bar, 12));
        pump_state_scanner(&mut state);

        let history = pane_scanner(&state).alert_history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].transition, OrderBlockState::Fresh);
        assert_eq!(history[1].transition, OrderBlockState::Mitigated);
        assert!(
            history
                .iter()
                .all(|entry| entry.transition != OrderBlockState::Touched),
            "muted-period transition must never appear after unmute"
        );
    }

    #[test]
    fn scanner_alert_stale_generation_superseded_scan_never_alerts() {
        let info = ticker_info("BTCUSDT");
        let mut scanner = Scanner::new(&[info]);
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        scanner.observe_update(
            &stream,
            &meta(info, base_ms, base_ms + 250, UpdateCoverage::Complete),
        );
        for bar in &bars {
            scanner.ingest_kline(&stream, bar);
        }
        pump_scanner(&mut scanner);
        assert_eq!(scanner.zones().len(), 1);

        let selection = ZoneSelection::from_zone(&scanner.zones()[0]);
        assert!(scanner.select_zone(selection));
        scanner.update(Message::SelectAlertTransition(OrderBlockState::Touched));
        scanner.update(Message::AddRuleForSelectedZone);
        assert_eq!(scanner.alert_rules().len(), 1);

        // Ingest touching bar 7 + bar 8, then launch exactly one scan job at generation G.
        let touch_bar = make_kline(info, base_ms, 7, 108.5, 108.5, 101.5, 104.0);
        let close_touch_bar = make_kline(info, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        scanner.ingest_kline(&stream, &touch_bar);
        scanner.ingest_kline(&stream, &close_touch_bar);
        scanner.pump_worker();
        assert!(scanner.scan_pending());

        // Before the in-flight job G completes, supersede it with a same-time bar correction
        // on bar 7 that stays well above the zone (no touch).
        let corrected_no_touch = make_kline(info, base_ms, 7, 108.5, 109.0, 105.0, 106.0);
        scanner.ingest_kline(&stream, &corrected_no_touch);
        pump_scanner(&mut scanner);

        assert_eq!(scanner.discarded_count(), 1);
        assert_eq!(scanner.alert_engine().stale_generation_rejected_count(), 1);
        assert!(
            scanner.alert_history().is_empty(),
            "superseded generation result must never alert"
        );

        // Also test clear_state() superseding an in-flight Touched scan.
        scanner.ingest_kline(&stream, &touch_bar);
        scanner.pump_worker();
        assert!(scanner.scan_pending());
        scanner.clear_state();
        pump_scanner(&mut scanner);
        assert!(scanner.alert_history().is_empty());
    }

    #[test]
    fn scanner_alert_missing_coverage_or_lag_emits_no_alert_and_shows_unavailable() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        // Historical-only seeding leaves coverage == None and event_lag_ms == None.
        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        state.insert_hist_klines(None, SCANNER_TIMEFRAME, info, &bars, true, true);
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).zones().len(), 1);

        let selection = ZoneSelection::from_zone(&pane_scanner(&state).zones()[0]);
        dispatch_scanner_msg(&mut state, Message::RowSelected(selection));
        dispatch_scanner_msg(
            &mut state,
            Message::SelectAlertTransition(OrderBlockState::Touched),
        );
        dispatch_scanner_msg(&mut state, Message::AddRuleForSelectedZone);

        {
            let scanner = pane_scanner(&state);
            assert_eq!(
                scanner.pane_alerts_availability(),
                AlertAvailability::Unavailable(AlertUnavailableReason::MissingLag)
            );
            let rendered = scanner.render_lines(base_ms + 100_000).join("\n");
            assert!(rendered.contains("Alerts: unavailable"), "{rendered}");
        }

        // Now supply lag only, keeping coverage missing (None).
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        let touch_bar = make_kline(info, base_ms, 7, 108.5, 108.5, 101.5, 104.0);
        let close_touch_bar = make_kline(info, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        match &mut state.content {
            super::super::Content::Scanner(Some(panel)) => {
                panel.record_prior_event_lag(UnixMs::new(base_ms), UnixMs::new(base_ms + 100));
                assert_eq!(
                    panel.pane_alerts_availability(),
                    AlertAvailability::Unavailable(AlertUnavailableReason::MissingCoverage)
                );
                panel.ingest_kline(&stream, &touch_bar);
                panel.ingest_kline(&stream, &close_touch_bar);
            }
            _ => unreachable!(),
        }
        pump_state_scanner(&mut state);

        let scanner = pane_scanner(&state);
        assert!(
            scanner.alert_history().is_empty(),
            "missing coverage must emit NO alerts"
        );
        let rendered = scanner.render_lines(base_ms + 100_000).join("\n");
        assert!(
            rendered.contains("unavailable (missing coverage)"),
            "{rendered}"
        );
        assert!(rendered.contains("No alerts triggered yet"), "{rendered}");
    }

    #[test]
    fn scanner_two_rules_same_zone_different_transitions_emit_independently() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        for (index, bar) in bars.iter().enumerate() {
            assert!(ingest_bar(&mut state, info, bar, (index + 1) as u64));
        }
        pump_state_scanner(&mut state);
        assert_eq!(pane_scanner(&state).zones().len(), 1);
        let selection = ZoneSelection::from_zone(&pane_scanner(&state).zones()[0]);

        // Two rules on the same zone for Touched and Mitigated.
        dispatch_scanner_msg(&mut state, Message::RowSelected(selection));
        dispatch_scanner_msg(
            &mut state,
            Message::SelectAlertTransition(OrderBlockState::Touched),
        );
        dispatch_scanner_msg(&mut state, Message::AddRuleForSelectedZone);
        dispatch_scanner_msg(
            &mut state,
            Message::SelectAlertTransition(OrderBlockState::Mitigated),
        );
        dispatch_scanner_msg(&mut state, Message::AddRuleForSelectedZone);

        let (rule_touched, rule_mitigated) = {
            let rules = pane_scanner(&state).alert_rules();
            assert_eq!(rules.len(), 2);
            (rules[0].id, rules[1].id)
        };

        // First transition: Touched.
        let touch_bar = make_kline(info, base_ms, 7, 108.5, 108.5, 101.5, 104.0);
        let close_touch_bar = make_kline(info, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        assert!(ingest_bar(&mut state, info, &touch_bar, 8));
        assert!(ingest_bar(&mut state, info, &close_touch_bar, 9));
        pump_state_scanner(&mut state);

        {
            let history = pane_scanner(&state).alert_history();
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].rule_id, rule_touched);
            assert_eq!(history[0].transition, OrderBlockState::Touched);
        }

        // Second transition: Mitigated (to midpoint 101.0).
        let mitigate_bar = make_kline(info, base_ms, 9, 104.5, 104.5, 101.0, 102.5);
        let close_mitigate_bar = make_kline(info, base_ms, 10, 102.5, 103.5, 102.0, 103.0);
        assert!(ingest_bar(&mut state, info, &mitigate_bar, 10));
        assert!(ingest_bar(&mut state, info, &close_mitigate_bar, 11));
        pump_state_scanner(&mut state);

        {
            let scanner = pane_scanner(&state);
            let history = scanner.alert_history();
            assert_eq!(history.len(), 2);
            assert_eq!(history[0].rule_id, rule_touched);
            assert_eq!(history[0].transition, OrderBlockState::Touched);
            assert_eq!(history[1].rule_id, rule_mitigated);
            assert_eq!(history[1].transition, OrderBlockState::Mitigated);
            assert_eq!(history[1].bar_time, mitigate_bar.time);

            let rendered = scanner.render_lines(base_ms + 200_000).join("\n");
            assert!(rendered.contains("Alerts: armed"), "{rendered}");
            assert!(rendered.contains("[100.0..102.0]"), "{rendered}");
            assert!(rendered.contains("Touched"), "{rendered}");
            assert!(rendered.contains("Mitigated"), "{rendered}");
        }

        // Enable/disable and delete through production message path retain history.
        dispatch_scanner_msg(&mut state, Message::ToggleRuleEnabled(rule_touched));
        assert!(!pane_scanner(&state).alert_rules()[0].enabled);
        dispatch_scanner_msg(&mut state, Message::DeleteRule(rule_touched));
        assert_eq!(pane_scanner(&state).alert_rules().len(), 1);
        assert_eq!(pane_scanner(&state).alert_history().len(), 2);
    }

    #[test]
    fn scanner_stamps_generation_session_coverage_and_preserves_earlier_rankings() {
        use crate::screen::dashboard::pane::State as PaneState;
        use data::layout::pane::ContentKind;

        let info = ticker_info("BTCUSDT");
        let mut state = PaneState::default();
        state.set_content_and_streams(vec![info], ContentKind::Scanner);

        let base_ms = 1_700_000_000_000;
        let bars = displacement_bars(info, base_ms);
        for (index, bar) in bars.iter().enumerate() {
            assert!(ingest_bar(&mut state, info, bar, (index + 1) as u64));
        }
        pump_state_scanner(&mut state);

        let t_earlier = bars[6].time;
        let earlier_snapshot = {
            let scanner = pane_scanner(&state);
            let rows = scanner
                .rankings_at(t_earlier)
                .expect("ranking snapshot recorded for earlier timestamp");
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(row.generation, Some(state.subscription_generation));
            assert_eq!(
                row.session,
                Some(exchange::SessionTag::from_exchange_time(t_earlier))
            );
            assert_eq!(row.coverage, Some(UpdateCoverage::Complete));
            assert!(!row.stale);
            let summary = row.summary_line();
            assert!(
                summary.contains(&format!("gen {}", state.subscription_generation)),
                "{summary}"
            );
            assert!(summary.contains("session UTC"), "{summary}");
            rows.to_vec()
        };

        // Later bar arrives -> updates latest ranking, must NOT rewrite earlier snapshot.
        let later_bar = make_kline(info, base_ms, 7, 108.5, 109.0, 101.5, 104.0);
        assert!(ingest_bar(&mut state, info, &later_bar, 8));
        let close_later = make_kline(info, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        assert!(ingest_bar(&mut state, info, &close_later, 9));
        pump_state_scanner(&mut state);

        // Out-of-order older/absent bar -> rejected by watermark guard and ignored by scanner.
        let dt = SCANNER_TIMEFRAME.to_milliseconds();
        let ooo_bar = Kline::new(
            UnixMs::new(base_ms - dt),
            102.0,
            102.5,
            95.0,
            96.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            info.min_ticksize,
        );
        match &mut state.content {
            super::super::Content::Scanner(Some(panel)) => {
                let stream = StreamKind::Kline {
                    timeframe: SCANNER_TIMEFRAME,
                    ticker_info: info,
                };
                panel.ingest_kline(&stream, &ooo_bar);
                assert!(
                    !panel.scan_pending(),
                    "older absent OOO bar must be rejected before marking dirty"
                );
            }
            _ => unreachable!(),
        }
        pump_state_scanner(&mut state);

        let scanner = pane_scanner(&state);
        assert_eq!(
            scanner
                .rankings_at(t_earlier)
                .expect("earlier snapshot preserved"),
            earlier_snapshot.as_slice(),
            "later and out-of-order bars must not rewrite earlier rankings"
        );

        // Missing generation & session on a manual zone read unavailable.
        let mut bare_zone = zone("bare-gen", "BTCUSDT", 100.0, 110.0);
        bare_zone.last_price = Some(Price::from_f64(105.0));
        bare_zone.last_seen_ms = Some(UnixMs::new(base_ms));
        let mut bare_scanner = Scanner::new(&[info]);
        bare_scanner.seed_zone(bare_zone).unwrap();
        let bare_rows = bare_scanner.ranked_rows(base_ms + 1_000);
        assert_eq!(bare_rows[0].generation, None);
        assert_eq!(bare_rows[0].session, None);
        let bare_line = bare_rows[0].summary_line();
        assert!(bare_line.contains("gen unavailable"), "{bare_line}");
        assert!(bare_line.contains("session unavailable"), "{bare_line}");

        // A superseded-generation row (even with Complete coverage and higher
        // score) never ranks above a current-generation row: the gen-1 row
        // sits inside its zone (max distance points) while the gen-9 row is
        // far away (fewer points).
        let now_ms = base_ms + 60_000;
        let mut superseded_zone = zone("stale-gen", "BTCUSDT", 100.0, 110.0);
        superseded_zone.last_price = Some(Price::from_f64(105.0));
        superseded_zone.last_seen_ms = Some(UnixMs::new(now_ms - 1_000));
        superseded_zone.coverage = Some(UpdateCoverage::Complete);
        superseded_zone.generation = Some(1);
        superseded_zone.session = Some(exchange::SessionTag::from_exchange_time(UnixMs::new(
            now_ms,
        )));
        let mut current_zone = zone("current-gen", "BTCUSDT", 100.0, 110.0);
        current_zone.last_price = Some(Price::from_f64(200.0));
        current_zone.last_seen_ms = Some(UnixMs::new(now_ms - 1_000));
        current_zone.coverage = Some(UpdateCoverage::Complete);
        current_zone.generation = Some(9);
        current_zone.session = Some(exchange::SessionTag::from_exchange_time(UnixMs::new(
            now_ms,
        )));
        let mut ranked_scanner = Scanner::new(&[info]);
        ranked_scanner.seed_zone(superseded_zone).unwrap();
        ranked_scanner.seed_zone(current_zone.clone()).unwrap();
        let ordered = ranked_scanner.ranked_rows(now_ms);
        assert_eq!(ordered.len(), 2);
        assert!(
            ordered[1].total > ordered[0].total,
            "test setup requires the superseded-gen row to outscore the current row: {ordered:?}"
        );
        assert_eq!(ordered[0].zone_id, "current-gen");
        assert_eq!(ordered[0].generation, Some(9));
        assert!(!ordered[0].stale);
        assert_eq!(ordered[1].zone_id, "stale-gen");
        assert_eq!(ordered[1].generation, Some(1));
        assert!(!ordered[1].stale);

        // Separately, a Stale-coverage row of the current generation still
        // ranks below Complete and displays STALE.
        let mut stale_cov_zone = zone("stale-cov", "BTCUSDT", 100.0, 110.0);
        stale_cov_zone.last_price = Some(Price::from_f64(105.0));
        stale_cov_zone.last_seen_ms = Some(UnixMs::new(now_ms - 1_000));
        stale_cov_zone.coverage = Some(UpdateCoverage::Stale);
        stale_cov_zone.generation = Some(9);
        stale_cov_zone.session = Some(exchange::SessionTag::from_exchange_time(UnixMs::new(
            now_ms,
        )));
        let mut stale_cov_scanner = Scanner::new(&[info]);
        stale_cov_scanner.seed_zone(stale_cov_zone).unwrap();
        stale_cov_scanner.seed_zone(current_zone).unwrap();
        let stale_ordered = stale_cov_scanner.ranked_rows(now_ms);
        assert_eq!(stale_ordered[0].zone_id, "current-gen");
        assert_eq!(stale_ordered[1].zone_id, "stale-cov");
        assert!(stale_ordered[1].stale);
        assert!(
            stale_ordered[1].summary_line().contains("STALE"),
            "{}",
            stale_ordered[1].summary_line()
        );
    }

    #[test]
    fn scanner_prior_day_meta_session_never_sticks_and_kline_only_derives_session() {
        let info = ticker_info("BTCUSDT");
        let stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: info,
        };
        let base_ms = 1_700_000_000_000;
        let prior_day_ms = base_ms - 86_400_000;
        let prior_day_session = exchange::SessionTag::from_exchange_time(UnixMs::new(prior_day_ms));
        let bars = displacement_bars(info, base_ms);
        let expected_session = exchange::SessionTag::from_exchange_time(bars.last().unwrap().time);
        assert_ne!(prior_day_session, expected_session);

        // 1) Kline-only ingest (no observe_update) must derive session from bar time, never unavailable.
        let mut kline_only = Scanner::new(&[info]);
        for bar in &bars {
            kline_only.ingest_kline(&stream, bar);
        }
        pump_scanner(&mut kline_only);
        assert_eq!(kline_only.zones().len(), 1);
        assert_eq!(kline_only.zones()[0].session, Some(expected_session));
        assert_eq!(
            kline_only.cached_ranked_rows()[0].session,
            Some(expected_session)
        );
        let kline_summary = kline_only.cached_ranked_rows()[0].summary_line();
        assert!(
            !kline_summary.contains("session unavailable"),
            "kline-only ingest must derive session: {kline_summary}"
        );

        // 2) Guessed/prior-day UpdateMeta.session before AND after kline ingest must never stick.
        let mut scanner = Scanner::new(&[info]);
        let mut forged_prior_meta = UpdateMeta::new(
            9,
            info,
            UnixMs::new(prior_day_ms),
            UnixMs::new(base_ms + 100),
            Some(1),
            None,
            UpdateCoverage::Complete,
        );
        forged_prior_meta.session = prior_day_session;
        scanner.observe_update(&stream, &forged_prior_meta);
        for bar in &bars {
            scanner.ingest_kline(&stream, bar);
        }
        pump_scanner(&mut scanner);
        assert_eq!(scanner.zones()[0].session, Some(expected_session));
        assert_eq!(
            scanner.cached_ranked_rows()[0].session,
            Some(expected_session)
        );

        // Subsequent observe_update with forged prior-day meta.session AND lower generation:
        // session stays derived from latest bar time, and generation never lowers below 9.
        let mut forged_current_meta = UpdateMeta::new(
            2,
            info,
            UnixMs::new(base_ms),
            UnixMs::new(base_ms + 200),
            Some(8),
            Some(7),
            UpdateCoverage::Complete,
        );
        forged_current_meta.session = prior_day_session;
        scanner.observe_update(&stream, &forged_current_meta);
        assert_eq!(scanner.zones()[0].session, Some(expected_session));
        assert_eq!(scanner.zones()[0].generation, Some(9));
        pump_scanner(&mut scanner);
        assert_eq!(
            scanner.cached_ranked_rows()[0].session,
            Some(expected_session)
        );
        assert_eq!(scanner.cached_ranked_rows()[0].generation, Some(9));
        assert_ne!(
            scanner.cached_ranked_rows()[0].session,
            Some(prior_day_session)
        );
    }

    #[test]
    fn scanner_superseded_generation_complete_row_ranks_below_current_and_never_alerts() {
        let btc = ticker_info("BTCUSDT");
        let eth = ticker_info("ETHUSDT");
        let btc_stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: btc,
        };
        let eth_stream = StreamKind::Kline {
            timeframe: SCANNER_TIMEFRAME,
            ticker_info: eth,
        };
        let mut scanner = Scanner::new(&[btc, eth]);

        let base_ms = 1_700_000_000_000;
        let eth_bars = displacement_bars(eth, base_ms);
        scanner.observe_update(
            &eth_stream,
            &UpdateMeta::new(
                1,
                eth,
                eth_bars[0].time,
                UnixMs::new(eth_bars[0].time.as_u64() + 100),
                Some(1),
                None,
                UpdateCoverage::Complete,
            ),
        );
        for bar in &eth_bars {
            scanner.ingest_kline(&eth_stream, bar);
        }

        // BTC arrives on current generation 9, with trailing close far above its [100..102] zone
        // so ETH (touching its zone) would outscore BTC if generation ordering were missing.
        let mut btc_bars = displacement_bars(btc, base_ms);
        btc_bars[6] = make_kline(btc, base_ms, 6, 108.0, 200.0, 107.5, 200.0);
        scanner.observe_update(
            &btc_stream,
            &UpdateMeta::new(
                9,
                btc,
                btc_bars[0].time,
                UnixMs::new(btc_bars[0].time.as_u64() + 100),
                Some(1),
                None,
                UpdateCoverage::Complete,
            ),
        );
        for bar in &btc_bars {
            scanner.ingest_kline(&btc_stream, bar);
        }
        pump_scanner(&mut scanner);

        // Arm Touched alert rule on ETH (generation 1, Complete).
        let eth_zone = scanner
            .zones()
            .iter()
            .find(|z| z.instrument() == eth.instrument_id())
            .expect("eth zone")
            .clone();
        assert!(scanner.select_zone(ZoneSelection::from_zone(&eth_zone)));
        scanner.update(Message::SelectAlertTransition(OrderBlockState::Touched));
        scanner.update(Message::AddRuleForSelectedZone);
        assert_eq!(scanner.alert_rules().len(), 1);
        assert_eq!(
            scanner.alerts_availability_for(eth.instrument_id()),
            AlertAvailability::Unavailable(AlertUnavailableReason::StaleGeneration)
        );
        assert_eq!(
            scanner.alerts_availability_for(btc.instrument_id()),
            AlertAvailability::Available
        );

        // ETH receives a Touched bar + closing bar at superseded gen 1 (Complete), staying closer
        // to its zone than BTC (so ETH outscores BTC).
        let eth_touch = make_kline(eth, base_ms, 7, 108.5, 108.5, 101.5, 102.5);
        let eth_close = make_kline(eth, base_ms, 8, 102.5, 103.5, 102.0, 103.0);
        scanner.ingest_kline(&eth_stream, &eth_touch);
        scanner.ingest_kline(&eth_stream, &eth_close);
        pump_scanner(&mut scanner);

        let ranked = scanner.cached_ranked_rows();
        assert_eq!(ranked.len(), 2);
        assert!(
            ranked[1].total > ranked[0].total,
            "test setup requires superseded-gen ETH row to outscore current-gen BTC row: {ranked:?}"
        );
        assert_eq!(ranked[0].instrument, btc.instrument_id());
        assert_eq!(ranked[0].generation, Some(9));
        assert_eq!(ranked[1].instrument, eth.instrument_id());
        assert_eq!(ranked[1].generation, Some(1));
        assert_eq!(ranked[1].coverage, Some(UpdateCoverage::Complete));
        assert!(
            scanner.alert_history().is_empty(),
            "superseded-generation Complete row must never alert: {:?}",
            scanner.alert_history()
        );
        assert!(
            scanner.alert_engine().stale_generation_rejected_count() >= 1,
            "superseded-generation transition must increment stale_generation_rejected_count"
        );

        // Current-generation BTC Touched transition must still alert (proving run_scan stamped
        // inst_gen, not internal scan generation).
        let btc_zone = scanner
            .zones()
            .iter()
            .find(|z| z.instrument() == btc.instrument_id())
            .expect("btc zone")
            .clone();
        assert!(scanner.select_zone(ZoneSelection::from_zone(&btc_zone)));
        scanner.update(Message::AddRuleForSelectedZone);
        let btc_touch = make_kline(btc, base_ms, 7, 200.0, 200.0, 101.5, 104.0);
        let btc_close = make_kline(btc, base_ms, 8, 104.0, 105.0, 103.5, 104.5);
        scanner.ingest_kline(&btc_stream, &btc_touch);
        scanner.ingest_kline(&btc_stream, &btc_close);
        pump_scanner(&mut scanner);

        assert_eq!(scanner.alert_history().len(), 1);
        assert_eq!(
            scanner.alert_history()[0].rule_key.instrument,
            btc.instrument_id()
        );
    }
}
