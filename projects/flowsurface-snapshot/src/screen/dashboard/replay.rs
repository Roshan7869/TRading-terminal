use super::{Dashboard, Message, demo::FeedSource, pane};
use crate::{style, window};
use data::{
    chart::Basis,
    layout::pane::{ContentKind, LinkGroup},
    replay::{
        GapMarker, NormalizedEvent, NormalizedEventPayload, PlaybackState, ReplayCompleteness,
        ReplayError, ReplayPlayer, ReplayPlayerConfig, ReplayPlayerSnapshot, ReplayRecorder,
        ReplayRecorderConfig, ReplaySegment, ReplaySpeed, ReplayStepMode, ReplayStream,
        ReplayWorkerScan, StreamLoadError,
    },
};
use exchange::{
    InstrumentId, Kline, StreamPairKind, TickLotUnits, TickMultiplier, TickerInfo, Timeframe,
    Trade, UnixMs, UpdateCoverage, UpdateMeta, Volume,
    depth::Depth,
    unit::{Price, Qty},
};
use iced::{
    Alignment, Element, Length, Task,
    widget::{button, column, container, row, text, text_input},
};
use std::{io::Read, path::PathBuf, time::Instant};

/// Format simulation-clock age behind the end of the replay stream.
pub fn format_sim_age_ms(age_ms: Option<u64>) -> String {
    let Some(ms) = age_ms else {
        return "—".to_string();
    };
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format!("{}m", ms / 60_000)
    }
}

const fn is_replay_content_kind(kind: ContentKind) -> bool {
    matches!(
        kind,
        ContentKind::CandlestickChart
            | ContentKind::TimeAndSales
            | ContentKind::Ladder
            | ContentKind::ShaderHeatmap
    )
}

#[derive(Clone)]
struct SavedPaneSource {
    pane_uuid: uuid::Uuid,
    feed_source: FeedSource,
    was_initialized: bool,
    content_kind: ContentKind,
    tickers: Vec<TickerInfo>,
    selected_basis: Option<Basis>,
    tick_multiply: Option<TickMultiplier>,
    kline_layout: Option<Box<data::chart::kline::Config>>,
}

/// Longest time one tick may play. A workspace left in the background gets no
/// ticks, and its replay must not jump over the time it was away.
const MAX_WALL_TICK_MS: u64 = 2_000;
/// Maximum number of local JSONL segment files accepted per import.
pub const MAX_REPLAY_IMPORT_FILES: usize = 32;
/// Maximum byte size accepted for a single imported JSONL segment file (64 MiB).
pub const MAX_REPLAY_IMPORT_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum total byte size accepted across all files in one import (128 MiB).
pub const MAX_REPLAY_IMPORT_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ReplayImportBundle {
    pub load_result: Result<ReplayStream, StreamLoadError>,
    pub ticker_info: TickerInfo,
    pub default_timeframe: Timeframe,
    pub file_count: usize,
    pub source_label: String,
    pub bookmarks: super::bookmarks::BookmarkImport,
}

#[derive(Default)]
pub struct ReplaySession {
    pub seek_input: String,
    pub import_path_input: String,
    pub error: Option<String>,
    player: Option<ReplayPlayer>,
    ticker_info: Option<TickerInfo>,
    default_timeframe: Option<Timeframe>,
    link_group: Option<LinkGroup>,
    target_pane_uuid: Option<uuid::Uuid>,
    stream_start: Option<UnixMs>,
    stream_end: Option<UnixMs>,
    last_wall_tick: Option<Instant>,
    saved_panes: Vec<SavedPaneSource>,
    last_snapshot: Option<ReplayPlayerSnapshot>,
    last_worker_scan: Option<ReplayWorkerScan>,
    active_failure: Option<String>,
    import_generation: u64,
    pending_import_id: Option<u64>,
    source_label: Option<String>,
    pub(super) bookmarks: super::bookmarks::BookmarkState,
}

impl ReplaySession {
    pub fn is_active(&self) -> bool {
        self.player.is_some()
    }

    pub fn is_importing(&self) -> bool {
        self.pending_import_id.is_some()
    }

    pub fn pending_import_id(&self) -> Option<u64> {
        self.pending_import_id
    }

    pub fn source_label(&self) -> Option<&str> {
        self.source_label.as_deref()
    }

    #[cfg(test)]
    pub(super) fn set_source_label(&mut self, label: String) {
        self.source_label = Some(label);
    }

    fn begin_import_request(&mut self) -> u64 {
        self.import_generation = self.import_generation.wrapping_add(1).max(1);
        let request_id = self.import_generation;
        self.pending_import_id = Some(request_id);
        self.error = None;
        request_id
    }

    pub fn sim_age_ms(&self) -> Option<u64> {
        let player = self.player.as_ref()?;
        let end = self.stream_end?;
        let effective_clock = match self.stream_start {
            Some(start) if player.clock() < start => start,
            _ => player.clock(),
        };
        Some(end.as_u64().saturating_sub(effective_clock.as_u64()))
    }

    pub fn clock(&self) -> Option<UnixMs> {
        self.player.as_ref().map(ReplayPlayer::clock)
    }

    pub fn state(&self) -> Option<PlaybackState> {
        self.player.as_ref().map(ReplayPlayer::state)
    }

    pub fn speed(&self) -> Option<ReplaySpeed> {
        self.player.as_ref().map(ReplayPlayer::speed)
    }

    pub fn step_mode(&self) -> Option<ReplayStepMode> {
        self.player.as_ref().map(ReplayPlayer::step_mode)
    }

    pub fn completeness(&self) -> ReplayCompleteness {
        let Some(player) = &self.player else {
            return ReplayCompleteness::NotStarted;
        };
        if player.has_stream_damage() {
            ReplayCompleteness::Damaged
        } else {
            player.completeness()
        }
    }

    pub fn active_failure(&self) -> Option<&str> {
        self.active_failure.as_deref()
    }

    pub fn snapshot(&self) -> Option<&ReplayPlayerSnapshot> {
        self.last_snapshot.as_ref()
    }

    pub fn painted_worker_scan(&self) -> Option<&ReplayWorkerScan> {
        self.last_worker_scan.as_ref()
    }

    pub fn player(&self) -> Option<&ReplayPlayer> {
        self.player.as_ref()
    }

    pub fn player_mut(&mut self) -> Option<&mut ReplayPlayer> {
        self.player.as_mut()
    }

    pub fn link_group(&self) -> Option<LinkGroup> {
        self.link_group
    }

    pub fn ticker_info(&self) -> Option<TickerInfo> {
        self.ticker_info
    }

    pub fn drives_pane(&self, state: &pane::State) -> bool {
        if !self.is_active() || !is_replay_content_kind(state.content.kind()) {
            return false;
        }
        match self.link_group {
            Some(group) => state.link_group == Some(group),
            None => self.target_pane_uuid == Some(state.unique_id()),
        }
    }

    fn default_timeframe(&self) -> Timeframe {
        self.default_timeframe.unwrap_or(Timeframe::M1)
    }

    fn reset(&mut self) {
        self.seek_input.clear();
        self.error = None;
        self.player = None;
        self.ticker_info = None;
        self.default_timeframe = None;
        self.link_group = None;
        self.target_pane_uuid = None;
        self.stream_start = None;
        self.stream_end = None;
        self.last_wall_tick = None;
        self.saved_panes.clear();
        self.last_snapshot = None;
        self.last_worker_scan = None;
        self.active_failure = None;
        self.pending_import_id = None;
        self.source_label = None;
        self.bookmarks = self.bookmarks.carry_over();
    }
}

fn parse_import_paths(raw: &str) -> Result<Vec<PathBuf>, String> {
    let mut entries = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => current.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
            }
            None if matches!(ch, ',' | ';' | '\n' | '\r') => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    entries.push(PathBuf::from(trimmed));
                }
                current.clear();
            }
            None => current.push(ch),
        }
    }
    if quote.is_some() {
        return Err("Unterminated quote in replay file path input".to_string());
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        entries.push(PathBuf::from(trimmed));
    }

    check_import_paths(entries)
}

/// Paths that may be imported, given as they are: no text parsing.
pub(super) fn check_import_paths(entries: Vec<PathBuf>) -> Result<Vec<PathBuf>, String> {
    if entries.is_empty() {
        return Err("Enter one or more local .jsonl replay segment file paths".to_string());
    }
    if entries.len() > MAX_REPLAY_IMPORT_FILES {
        return Err(format!(
            "Too many replay segment files ({}): maximum is {MAX_REPLAY_IMPORT_FILES}",
            entries.len()
        ));
    }
    Ok(entries)
}

fn resolve_import_metadata(
    load_result: &Result<ReplayStream, StreamLoadError>,
) -> Result<(TickerInfo, Timeframe), String> {
    let mut instruments: Vec<InstrumentId> = Vec::new();
    let mut first_units: Option<TickLotUnits> = None;
    let mut first_timeframe: Option<Timeframe> = None;

    let mut observe_instrument = |inst: InstrumentId| {
        if !instruments.contains(&inst) {
            instruments.push(inst);
        }
    };
    let mut observe_event = |ev: &NormalizedEvent| {
        if first_units.is_none() {
            first_units = Some(ev.units);
        }
        if first_timeframe.is_none()
            && let NormalizedEventPayload::Bar { timeframe, .. } = ev.payload
        {
            first_timeframe = Some(timeframe);
        }
    };

    match load_result {
        Ok(stream) => {
            for seg in stream.segments() {
                observe_instrument(seg.header.instrument);
                for ev in &seg.events {
                    observe_event(&ev.event);
                }
            }
        }
        Err(err) => {
            for seg in &err.intact_segments {
                observe_instrument(seg.header.instrument);
                for ev in &seg.events {
                    observe_event(&ev.event);
                }
            }
            for seg_err in &err.damaged_segments {
                if let Some(inst) = seg_err.instrument {
                    observe_instrument(inst);
                }
                for ev in &seg_err.valid_prefix {
                    observe_event(&ev.event);
                }
            }
        }
    }

    if instruments.is_empty() {
        return Err(match load_result {
            Err(err) => format!("Replay import failed: {err}"),
            Ok(_) => "Replay import failed: no replay segments found".to_string(),
        });
    }

    if instruments.len() > 1 {
        let joined = instruments
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Replay import failed: segments contain multiple instruments ({joined}); import one instrument per session"
        ));
    }

    let instrument = instruments[0];
    let ticker_info = if let Some(units) = first_units {
        TickerInfo {
            ticker: instrument.ticker,
            min_ticksize: units.tick_size,
            min_qty: units.lot_size,
            contract_size: instrument.contract_size.or(units.contract_size),
            tick_multiple: units.tick_multiple,
        }
    } else if let Some(catalog_info) = exchange::supported_public_instruments()
        .into_iter()
        .find(|info| info.instrument_id() == instrument)
    {
        catalog_info
    } else {
        return Err(match load_result {
            Err(err) => format!(
                "Replay import failed for {instrument}: no valid events to resolve tick/lot units ({err})"
            ),
            Ok(_) => format!(
                "Replay import failed for {instrument}: segment has no events and instrument is not in the supported catalog"
            ),
        });
    };

    Ok((ticker_info, first_timeframe.unwrap_or(Timeframe::M1)))
}

fn import_jsonl_files_blocking_with_limits(
    paths: &[PathBuf],
    max_files: usize,
    max_file_bytes: u64,
    max_total_bytes: u64,
) -> Result<ReplayImportBundle, String> {
    if paths.is_empty() {
        return Err("Enter one or more local .jsonl replay segment file paths".to_string());
    }
    if paths.len() > max_files {
        return Err(format!(
            "Too many replay segment files ({}): maximum is {max_files}",
            paths.len()
        ));
    }

    let mut raw_segments = Vec::with_capacity(paths.len());
    let mut total_bytes: u64 = 0;

    for path in paths {
        let file = std::fs::File::open(path)
            .map_err(|err| format!("Failed to open replay file '{}': {err}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|err| format!("Failed to inspect replay file '{}': {err}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "Replay path '{}' is not a regular file",
                path.display()
            ));
        }
        if meta.len() > max_file_bytes {
            return Err(format!(
                "Replay file '{}' ({} bytes) exceeds maximum {} bytes",
                path.display(),
                meta.len(),
                max_file_bytes
            ));
        }

        let remaining_total = max_total_bytes.saturating_sub(total_bytes);
        if meta.len() > remaining_total {
            return Err(format!(
                "Total imported replay size exceeds maximum {} bytes at '{}'",
                max_total_bytes,
                path.display()
            ));
        }

        let per_file_cap = max_file_bytes.min(remaining_total);
        let mut bytes =
            Vec::with_capacity(usize::try_from(meta.len().min(per_file_cap)).unwrap_or(0));
        file.take(per_file_cap.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| format!("Failed to read replay file '{}': {err}", path.display()))?;

        if bytes.len() as u64 > max_file_bytes {
            return Err(format!(
                "Replay file '{}' exceeds maximum {} bytes",
                path.display(),
                max_file_bytes
            ));
        }
        if bytes.len() as u64 > remaining_total {
            return Err(format!(
                "Total imported replay size exceeds maximum {} bytes at '{}'",
                max_total_bytes,
                path.display()
            ));
        }
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);

        let text = String::from_utf8(bytes)
            .map_err(|err| format!("Replay file '{}' is not valid UTF-8: {err}", path.display()))?;
        raw_segments.push(text);
    }

    let bookmarks = super::bookmarks::import_recording_bookmarks(paths, &raw_segments);
    let load_result = ReplayStream::load_jsonl_segments(&raw_segments);
    let (ticker_info, default_timeframe) = resolve_import_metadata(&load_result)?;
    let source_label = if paths.len() == 1 {
        let name = paths[0]
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("segment.jsonl");
        format!("Source: {name}")
    } else {
        format!("Source: {} JSONL files", paths.len())
    };

    Ok(ReplayImportBundle {
        load_result,
        ticker_info,
        default_timeframe,
        file_count: paths.len(),
        source_label,
        bookmarks,
    })
}

pub(super) fn import_jsonl_files_blocking(paths: &[PathBuf]) -> Result<ReplayImportBundle, String> {
    import_jsonl_files_blocking_with_limits(
        paths,
        MAX_REPLAY_IMPORT_FILES,
        MAX_REPLAY_IMPORT_FILE_BYTES,
        MAX_REPLAY_IMPORT_TOTAL_BYTES,
    )
}

async fn import_jsonl_files_async(paths: Vec<PathBuf>) -> Result<ReplayImportBundle, String> {
    tokio::task::spawn_blocking(move || import_jsonl_files_blocking(&paths))
        .await
        .map_err(|err| format!("Replay import worker failed: {err}"))?
}

fn stream_pair_tickers(stream_pair: Option<StreamPairKind>) -> Vec<TickerInfo> {
    match stream_pair {
        Some(StreamPairKind::SingleSource(ticker)) => vec![ticker],
        Some(StreamPairKind::MultiSource(tickers)) => tickers,
        None => Vec::new(),
    }
}

fn compute_stream_bounds(
    intact_segments: &[ReplaySegment],
    damaged_segments: &[data::replay::SegmentLoadError],
    instrument: exchange::InstrumentId,
) -> (Option<UnixMs>, Option<UnixMs>) {
    let mut min_t: Option<UnixMs> = None;
    let mut max_t: Option<UnixMs> = None;
    let mut observe = |t: UnixMs| {
        min_t = Some(min_t.map_or(t, |cur| cur.min(t)));
        max_t = Some(max_t.map_or(t, |cur| cur.max(t)));
    };

    for seg in intact_segments {
        if seg.header.instrument != instrument {
            continue;
        }
        for ev in &seg.events {
            observe(ev.event.availability_time);
        }
    }

    for seg_err in damaged_segments {
        if seg_err.instrument.is_some_and(|inst| inst != instrument) {
            continue;
        }
        for ev in &seg_err.valid_prefix {
            observe(ev.event.availability_time);
        }
        for gap in &seg_err.gaps {
            if let Some(t) = gap.from_availability_time {
                observe(t);
            }
            if let Some(t) = gap.to_availability_time {
                observe(t);
            }
        }
    }

    (min_t, max_t)
}

fn compute_failure_reason(
    player: &ReplayPlayer,
    snapshot: &ReplayPlayerSnapshot,
) -> Option<String> {
    if let Some(first_gap) = snapshot.gap_markers.first() {
        return Some(format_gap_summary(first_gap, snapshot.gap_markers.len()));
    }
    if snapshot.completeness.has_gap_or_damage() {
        return Some(format!(
            "Replay data {:?} — analytics paused",
            snapshot.completeness
        ));
    }
    if player.has_stream_damage() {
        if let Some(first_gap) = player.stream_damage_gaps().first() {
            return Some(format!(
                "Damaged replay stream: {}",
                format_gap_summary(first_gap, player.stream_damage_gaps().len())
            ));
        }
        return Some("Damaged replay stream — analytics paused".to_string());
    }
    None
}

fn format_gap_summary(first: &GapMarker, total: usize) -> String {
    if total <= 1 {
        format!("Gap/damage detected: {first}")
    } else {
        format!("Gap/damage detected ({total} markers): {first}")
    }
}

fn parse_seek_input(raw: &str, stream_start: Option<UnixMs>) -> Result<UnixMs, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a seek timestamp in ms (e.g. 65000) or +offset (e.g. +10s)".to_string());
    }

    if let Some(offset_raw) = trimmed.strip_prefix('+') {
        let base = stream_start.unwrap_or(UnixMs::ZERO).as_u64();
        let offset_ms = parse_duration_ms(offset_raw.trim())?;
        return Ok(UnixMs::from_millis(base.saturating_add(offset_ms)));
    }

    let ms = parse_duration_ms(trimmed)?;
    Ok(UnixMs::from_millis(ms))
}

fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    let lower = raw.to_ascii_lowercase();
    if let Some(ms_str) = lower.strip_suffix("ms") {
        ms_str
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("Invalid seek timestamp: '{raw}'"))
    } else if let Some(sec_str) = lower.strip_suffix('s') {
        let secs = sec_str
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("Invalid seek timestamp: '{raw}'"))?;
        if !secs.is_finite() || secs < 0.0 {
            return Err(format!("Invalid seek timestamp: '{raw}'"));
        }
        Ok((secs * 1_000.0).round() as u64)
    } else {
        raw.parse::<u64>()
            .map_err(|_| format!("Invalid seek timestamp: '{raw}'"))
    }
}

fn build_demo_replay_fixture() -> Result<(ReplayPlayerConfig, ReplayStream, UnixMs), String> {
    let ticker = super::demo::demo_ticker();
    let instrument = ticker.instrument_id();
    let units = ticker.tick_lot_units();
    // Exact UTC M1 boundary: 2023-11-14T22:14:00Z
    let t0_ms: u64 = 1_700_000_040_000;
    let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
        1,
        instrument,
        data::replay::HistoryKind::FullDepthAndTrades,
    ))
    .map_err(|err| err.to_string())?;

    let meta = |t_ms: u64, seq: u64, prev: Option<u64>, coverage: UpdateCoverage| {
        UpdateMeta::new(
            1,
            ticker,
            UnixMs::from_millis(t_ms),
            UnixMs::from_millis(t_ms),
            Some(seq),
            prev,
            coverage,
        )
    };
    let bar = |open_ms: u64, o: f64, h: f64, l: f64, c: f64, buy: f64, sell: f64| {
        Kline::new(
            UnixMs::from_millis(open_ms),
            o,
            h,
            l,
            c,
            Volume::BuySell(Qty::from_f64(buy), Qty::from_f64(sell)),
            ticker.min_ticksize,
        )
    };

    // 1. Initial completed M1 bar #0 (open=t0, close_avail=t0+60s).
    rec.record(NormalizedEvent::completed_bar(
        instrument,
        units,
        Timeframe::M1,
        bar(t0_ms, 64_000.0, 64_004.0, 63_998.0, 64_002.0, 4.0, 2.0),
        UpdateCoverage::Complete,
        Some(UnixMs::from_millis(t0_ms + 60_000)),
    ))
    .map_err(|err| err.to_string())?;

    // 2. Initial depth snapshot at t0 + 60s.
    let depth0 = Depth {
        bids: [
            (Price::from_f64(64_001.0), Qty::from_f64(2.5)),
            (Price::from_f64(64_000.0), Qty::from_f64(4.0)),
            (Price::from_f64(63_999.0), Qty::from_f64(3.2)),
        ]
        .into_iter()
        .collect(),
        asks: [
            (Price::from_f64(64_002.5), Qty::from_f64(1.8)),
            (Price::from_f64(64_003.0), Qty::from_f64(3.5)),
            (Price::from_f64(64_004.0), Qty::from_f64(5.0)),
        ]
        .into_iter()
        .collect(),
    };
    rec.record(NormalizedEvent::depth_snapshot(
        instrument,
        meta(t0_ms + 60_000, 1, None, UpdateCoverage::Snapshot),
        &depth0,
        Some(UnixMs::from_millis(t0_ms + 60_000)),
    ))
    .map_err(|err| err.to_string())?;

    // 3. Initial trade at t0 + 60s so load snapshot populates chart, ladder, and tape.
    rec.record(NormalizedEvent::trade(
        instrument,
        meta(t0_ms + 60_000, 2, Some(1), UpdateCoverage::Complete),
        Trade::native(
            UnixMs::from_millis(t0_ms + 60_000),
            false,
            Price::from_f64(64_002.5),
            Qty::from_f64(0.6),
        ),
        Some(UnixMs::from_millis(t0_ms + 60_000)),
    ))
    .map_err(|err| err.to_string())?;

    // 4. Subsequent trades, depth delta, and completed M1 bars over the next 2 minutes.
    rec.record(NormalizedEvent::trade(
        instrument,
        meta(t0_ms + 65_000, 3, Some(2), UpdateCoverage::Complete),
        Trade::native(
            UnixMs::from_millis(t0_ms + 65_000),
            true,
            Price::from_f64(64_001.0),
            Qty::from_f64(1.1),
        ),
        Some(UnixMs::from_millis(t0_ms + 65_000)),
    ))
    .map_err(|err| err.to_string())?;

    rec.record(NormalizedEvent::depth_delta(
        instrument,
        meta(t0_ms + 75_000, 4, Some(3), UpdateCoverage::Complete),
        [(Price::from_f64(64_001.5), Qty::from_f64(2.2))],
        [(Price::from_f64(64_003.5), Qty::from_f64(4.4))],
        Some(UnixMs::from_millis(t0_ms + 75_000)),
    ))
    .map_err(|err| err.to_string())?;

    rec.record(NormalizedEvent::trade(
        instrument,
        meta(t0_ms + 90_000, 5, Some(4), UpdateCoverage::Complete),
        Trade::native(
            UnixMs::from_millis(t0_ms + 90_000),
            false,
            Price::from_f64(64_003.0),
            Qty::from_f64(1.4),
        ),
        Some(UnixMs::from_millis(t0_ms + 90_000)),
    ))
    .map_err(|err| err.to_string())?;

    rec.record(NormalizedEvent::completed_bar(
        instrument,
        units,
        Timeframe::M1,
        bar(
            t0_ms + 60_000,
            64_002.0,
            64_005.0,
            64_000.0,
            64_004.0,
            6.5,
            2.5,
        ),
        UpdateCoverage::Complete,
        Some(UnixMs::from_millis(t0_ms + 120_000)),
    ))
    .map_err(|err| err.to_string())?;

    rec.record(NormalizedEvent::trade(
        instrument,
        meta(t0_ms + 135_000, 6, Some(5), UpdateCoverage::Complete),
        Trade::native(
            UnixMs::from_millis(t0_ms + 135_000),
            false,
            Price::from_f64(64_004.5),
            Qty::from_f64(2.0),
        ),
        Some(UnixMs::from_millis(t0_ms + 135_000)),
    ))
    .map_err(|err| err.to_string())?;

    rec.record(NormalizedEvent::completed_bar(
        instrument,
        units,
        Timeframe::M1,
        bar(
            t0_ms + 120_000,
            64_004.0,
            64_008.0,
            64_003.0,
            64_007.0,
            8.0,
            1.5,
        ),
        UpdateCoverage::Complete,
        Some(UnixMs::from_millis(t0_ms + 180_000)),
    ))
    .map_err(|err| err.to_string())?;

    let segment = rec.finish_segment();
    let stream = ReplayStream::from_segments(vec![segment]).map_err(|err| err.to_string())?;
    let config = ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1);
    Ok((config, stream, UnixMs::from_millis(t0_ms + 60_000)))
}

impl Dashboard {
    pub fn replay_is_active(&self) -> bool {
        self.replay.is_active()
    }

    pub fn replay_is_active_for_pane(&self, state: &pane::State) -> bool {
        self.replay.drives_pane(state)
            && state.feed_source().is_replay()
            && state.replay_applicable()
    }

    pub fn replay_session(&self) -> &ReplaySession {
        &self.replay
    }

    fn has_active_replay_targets(&self) -> bool {
        self.iter_all_pane_states()
            .any(|state| self.replay.drives_pane(state))
    }

    fn resolve_replay_target_scope(
        &self,
        main_window: window::Id,
    ) -> Result<(Option<LinkGroup>, Option<uuid::Uuid>), String> {
        let target_pane = self
            .focused_pane(main_window)
            .or_else(|| self.panes.iter().next().map(|(_, state)| state));
        let Some(target_pane) = target_pane else {
            return Err(
                "Replay cannot start: no chart, ladder, tape, or heatmap panes are available"
                    .to_string(),
            );
        };
        let target_link_group = target_pane.link_group;
        let target_pane_uuid = Some(target_pane.unique_id());

        let has_eligible_pane = self.iter_all_panes(main_window).any(|(_, _, state)| {
            if !is_replay_content_kind(state.content.kind()) {
                return false;
            }
            match target_link_group {
                Some(group) => state.link_group == Some(group),
                None => target_pane_uuid == Some(state.unique_id()),
            }
        });

        if !has_eligible_pane {
            return Err(match target_link_group {
                Some(group) => format!(
                    "Replay cannot start: link group {group} has no eligible chart, ladder, tape, or heatmap panes"
                ),
                None => format!(
                    "Replay cannot start: focused {} pane is not replay-applicable and is not linked to an eligible group",
                    target_pane.content.kind()
                ),
            });
        }

        Ok((target_link_group, target_pane_uuid))
    }

    pub fn replay_play(&mut self) {
        if self.replay.player.is_some() && !self.has_active_replay_targets() {
            self.replay.last_wall_tick = None;
            if let Some(player) = self.replay.player.as_mut() {
                player.pause();
            }
            self.replay.error = Some(
                "Replay cannot play: no eligible chart, ladder, tape, or heatmap panes in scope"
                    .to_string(),
            );
            return;
        }
        // Gaps pause the tick when entered, so only damaged streams refuse play.
        let has_damage = self
            .replay
            .player
            .as_ref()
            .is_some_and(|p| p.has_stream_damage());
        let active_failure = self.replay.active_failure.clone();
        let Some(player) = self.replay.player.as_mut() else {
            return;
        };
        if has_damage {
            player.pause();
            self.replay.error = active_failure
                .or_else(|| Some("Playback stopped at replay gap/damage".to_string()));
            return;
        }
        self.replay.error = None;
        self.replay.last_wall_tick = None;
        player.play();
    }

    pub fn replay_pause(&mut self) {
        self.replay.last_wall_tick = None;
        if let Some(player) = self.replay.player.as_mut() {
            player.pause();
        }
    }

    pub fn replay_step(&mut self) {
        self.replay.last_wall_tick = None;
        if self.replay.player.is_some() && !self.has_active_replay_targets() {
            if let Some(player) = self.replay.player.as_mut() {
                player.pause();
            }
            self.replay.error = Some(
                "Replay cannot step: no eligible chart, ladder, tape, or heatmap panes in scope"
                    .to_string(),
            );
            return;
        }
        if self.paper.is_initialized() {
            self.sync_paper_account();
            let scanner = self
                .replay
                .ticker_info
                .and_then(|ticker| self.paper_scanner_snapshot(ticker.instrument_id()));
            let units = self.replay_units();
            let Some(player) = self.replay.player.as_mut() else {
                return;
            };
            let prev_gaps = player.gap_event_count();
            let prev_clock = player.clock();
            let prev_events = player.snapshot().applied_event_count;
            let res = self.paper.step_replay(player, units, scanner.as_ref());
            let player_advanced = player.clock() != prev_clock
                || player.snapshot().applied_event_count != prev_events;
            if res.is_ok() && player.gap_event_count() > prev_gaps {
                player.pause();
            }
            match res {
                Ok(_) => {
                    self.replay.error = None;
                    self.sync_replay_panes_only(false);
                    self.push_paper_markers_to_charts();
                }
                Err(err) => {
                    if player_advanced && self.paper.error().is_some_and(|e| e == err) {
                        self.replay.error = None;
                        self.sync_replay_panes_only(false);
                        self.push_paper_markers_to_charts();
                    } else {
                        self.replay.error = Some(err);
                    }
                }
            }
            return;
        }
        let result = {
            let Some(player) = self.replay.player.as_mut() else {
                return;
            };
            let prev_gaps = player.gap_event_count();
            let res = player.step();
            if res.is_ok() && player.gap_event_count() > prev_gaps {
                player.pause();
            }
            res
        };
        match result {
            Ok(_) => {
                self.replay.error = None;
                self.sync_replay_panes(false);
            }
            Err(err) => {
                self.replay.error = Some(err.to_string());
            }
        }
    }

    pub fn replay_set_speed(&mut self, speed: ReplaySpeed) {
        if let Some(player) = self.replay.player.as_mut() {
            player.set_speed(speed);
        }
    }

    pub fn replay_set_step_mode(&mut self, mode: ReplayStepMode) {
        if let Some(player) = self.replay.player.as_mut() {
            player.set_step_mode(mode);
        }
    }

    pub fn replay_seek(&mut self, target: UnixMs) {
        self.replay_seek_with(|player| player.seek(target));
    }

    /// Jumps to the recorded event `(segment_id, sequence)`. Bookmarks go
    /// through here, so they share the seek path above.
    pub(super) fn replay_seek_to_event(&mut self, segment_id: u64, sequence: u64) {
        self.replay_seek_with(|player| player.seek_to_event(segment_id, sequence));
    }

    fn replay_seek_with<T>(
        &mut self,
        seek: impl FnOnce(&mut ReplayPlayer) -> Result<T, ReplayError>,
    ) {
        self.replay.last_wall_tick = None;
        if self.replay.player.is_some() && !self.has_active_replay_targets() {
            if let Some(player) = self.replay.player.as_mut() {
                player.pause();
            }
            self.replay.error = Some(
                "Replay cannot seek: no eligible chart, ladder, tape, or heatmap panes in scope"
                    .to_string(),
            );
            return;
        }
        let result = {
            let Some(player) = self.replay.player.as_mut() else {
                return;
            };
            let prev_gaps = player.gap_event_count();
            let res = seek(player);
            if res.is_ok() && (player.gap_event_count() > prev_gaps || player.has_stream_damage()) {
                player.pause();
            }
            res
        };
        match result {
            Ok(_) => {
                self.replay.error = None;
                self.sync_replay_panes(true);
            }
            Err(err) => {
                self.replay.error = Some(err.to_string());
            }
        }
    }

    pub fn replay_seek_submit(&mut self) {
        if !self.replay_is_active() {
            self.replay.error = Some("No replay recording loaded".to_string());
            return;
        }
        match parse_seek_input(&self.replay.seek_input, self.replay.stream_start) {
            Ok(target) => {
                self.replay.error = None;
                self.replay_seek(target);
            }
            Err(err) => {
                self.replay.error = Some(err);
            }
        }
    }

    pub fn replay_tick_wall(&mut self, wall_elapsed_ms: u64) {
        if self.replay.player.is_some() && !self.has_active_replay_targets() {
            self.replay.last_wall_tick = None;
            if let Some(player) = self.replay.player.as_mut()
                && player.state() == PlaybackState::Playing
            {
                player.pause();
                self.replay.error = Some(
                    "Replay playback stopped: no eligible chart, ladder, tape, or heatmap panes in scope"
                        .to_string(),
                );
            }
            return;
        }
        // The practice account in use must be the one this playback feeds.
        self.sync_paper_account();
        let units = self.replay_units();
        let scanner = self
            .replay
            .ticker_info
            .and_then(|ticker| self.paper_scanner_snapshot(ticker.instrument_id()));
        let paper_ready = self.paper.is_initialized();

        let mut first_error = None;
        let (ticked, prev_state, new_state, entered_gap) = {
            let Some(player) = self.replay.player.as_mut() else {
                return;
            };
            if player.state() != PlaybackState::Playing {
                return;
            }
            let prev_state = player.state();
            let prev_gaps = player.gap_event_count();
            let ticked = if paper_ready {
                let paper = &mut self.paper;
                player.tick_with(wall_elapsed_ms, |tick| {
                    paper.feed_replay_tick(tick, units, &mut first_error)
                })
            } else {
                player.tick(wall_elapsed_ms)
            };
            let entered_gap = player.gap_event_count() > prev_gaps;
            if entered_gap || ticked.is_err() {
                // Never continue silently past a gap: halt transport and surface failure.
                player.pause();
            }
            (ticked, prev_state, player.state(), entered_gap)
        };
        let applied = *ticked.as_ref().unwrap_or(&0);
        let mut error = ticked.err().map(|err| err.to_string());

        if applied > 0 || prev_state != new_state || entered_gap || first_error.is_some() {
            let snapshot = self.sync_replay_panes_only(false);
            if paper_ready && let Some(snapshot) = snapshot {
                if let Err(err) = self
                    .paper
                    .finish_batch(&snapshot, scanner.as_ref(), first_error)
                {
                    if let Some(player) = self.replay.player.as_mut() {
                        player.pause();
                    }
                    error.get_or_insert(format!("paper: {err}"));
                }
                self.push_paper_markers_to_charts();
            }
        }
        self.replay.error = error;
    }

    /// Poll the bounded replay worker once without blocking. When a
    /// current-generation scan lands (even while paused after a seek), sync
    /// it into the linked replay panes immediately.
    pub fn pump_replay_worker_once(&mut self) -> bool {
        let prev_scan_id = self
            .replay
            .player
            .as_ref()
            .and_then(|p| p.painted_worker_scan().map(|s| (s.generation, s.as_of)));
        let Some(player) = self.replay.player.as_mut() else {
            return false;
        };
        player.pump_worker();
        let next_scan_id = player
            .painted_worker_scan()
            .map(|s| (s.generation, s.as_of));
        let landed = next_scan_id.is_some() && next_scan_id != prev_scan_id;
        if landed {
            self.sync_replay_panes(false);
        }
        landed
    }

    pub fn tick_replay_wall_clock(&mut self, now: Instant) {
        self.pump_replay_worker_once();
        let Some(player) = self.replay.player.as_ref() else {
            self.replay.last_wall_tick = None;
            return;
        };
        if player.state() != PlaybackState::Playing {
            self.replay.last_wall_tick = None;
            return;
        }
        let prev = self.replay.last_wall_tick.replace(now);
        if let Some(prev_instant) = prev {
            let elapsed_ms = u64::try_from(now.saturating_duration_since(prev_instant).as_millis())
                .unwrap_or(u64::MAX)
                .min(MAX_WALL_TICK_MS);
            if elapsed_ms > 0 {
                self.replay_tick_wall(elapsed_ms);
            }
        }
    }

    pub fn load_demo_replay_fixture(&mut self, main_window: window::Id) -> Result<(), String> {
        let (config, stream, initial_seek) = build_demo_replay_fixture()?;
        self.load_replay_from_result_with_label(
            main_window,
            Ok(stream),
            config,
            Some(initial_seek),
            Some("Source: Demo fixture".to_string()),
        )
    }

    pub(super) fn start_replay_jsonl_import(&mut self) -> Task<Message> {
        self.start_import(parse_import_paths(&self.replay.import_path_input))
    }

    /// Imports recordings the Recording list named, without going through text.
    pub(super) fn start_recording_import(&mut self, paths: Vec<PathBuf>) -> Task<Message> {
        self.start_import(check_import_paths(paths))
    }

    fn start_import(&mut self, paths: Result<Vec<PathBuf>, String>) -> Task<Message> {
        let paths = match paths {
            Ok(paths) => paths,
            Err(err) => {
                self.replay.pending_import_id = None;
                self.replay.error = Some(err);
                return Task::none();
            }
        };
        let request_id = self.replay.begin_import_request();
        Task::perform(import_jsonl_files_async(paths), move |result| {
            Message::ReplayImportCompleted { request_id, result }
        })
    }

    pub(super) fn complete_replay_jsonl_import(
        &mut self,
        main_window: window::Id,
        request_id: u64,
        result: Result<ReplayImportBundle, String>,
    ) {
        if self.replay.pending_import_id != Some(request_id) {
            return;
        }
        self.replay.pending_import_id = None;
        match result {
            Ok(bundle) => {
                if let Err(err) = self.load_imported_replay_bundle(main_window, bundle) {
                    self.replay.error = Some(err);
                }
            }
            Err(err) => {
                self.replay.error = Some(err);
            }
        }
    }

    pub fn load_imported_replay_bundle(
        &mut self,
        main_window: window::Id,
        bundle: ReplayImportBundle,
    ) -> Result<(), String> {
        let config =
            ReplayPlayerConfig::new(bundle.ticker_info).with_timeframe(bundle.default_timeframe);
        self.load_replay_from_result_with_label(
            main_window,
            bundle.load_result,
            config,
            None,
            Some(bundle.source_label),
        )?;
        self.replay.bookmarks.attach(bundle.bookmarks);
        Ok(())
    }

    pub fn load_replay_stream(
        &mut self,
        main_window: window::Id,
        stream: ReplayStream,
        config: ReplayPlayerConfig,
    ) -> Result<(), String> {
        self.load_replay_stream_with_initial_seek(main_window, stream, config, None)
    }

    pub fn load_replay_jsonl_segments<I, S>(
        &mut self,
        main_window: window::Id,
        inputs: I,
        config: ReplayPlayerConfig,
    ) -> Result<(), String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let load_result = ReplayStream::load_jsonl_segments(inputs);
        self.load_replay_from_result(main_window, load_result, config, None)
    }

    fn load_replay_stream_with_initial_seek(
        &mut self,
        main_window: window::Id,
        stream: ReplayStream,
        config: ReplayPlayerConfig,
        initial_seek: Option<UnixMs>,
    ) -> Result<(), String> {
        self.load_replay_from_result(main_window, Ok(stream), config, initial_seek)
    }

    fn load_replay_from_result(
        &mut self,
        main_window: window::Id,
        load_result: Result<ReplayStream, StreamLoadError>,
        config: ReplayPlayerConfig,
        initial_seek: Option<UnixMs>,
    ) -> Result<(), String> {
        self.load_replay_from_result_with_label(
            main_window,
            load_result,
            config,
            initial_seek,
            None,
        )
    }

    fn load_replay_from_result_with_label(
        &mut self,
        main_window: window::Id,
        load_result: Result<ReplayStream, StreamLoadError>,
        config: ReplayPlayerConfig,
        initial_seek: Option<UnixMs>,
        source_label: Option<String>,
    ) -> Result<(), String> {
        let (target_link_group, target_pane_uuid) =
            self.resolve_replay_target_scope(main_window)?;

        let (stream_start, stream_end) = match &load_result {
            Ok(stream) => compute_stream_bounds(stream.segments(), &[], config.instrument),
            Err(err) => compute_stream_bounds(
                &err.intact_segments,
                &err.damaged_segments,
                config.instrument,
            ),
        };
        let ticker_info = config.ticker_info;
        let default_timeframe = config.default_timeframe;
        let mut player =
            ReplayPlayer::from_load_result(load_result, config).map_err(|err| err.to_string())?;

        if let Some(seek_to) = initial_seek {
            player.seek(seek_to).map_err(|err| err.to_string())?;
        } else if let Some(start) = stream_start
            && start.as_u64() > 86_400_000
        {
            player
                .seek(UnixMs::from_millis(start.as_u64().saturating_sub(1)))
                .map_err(|err| err.to_string())?;
        }

        if self.replay_is_active() {
            self.exit_replay_session();
        }

        let generation = self.next_subscription_generation(0);
        let mut saved_panes = Vec::new();

        for (_, _, state) in self.iter_all_panes_mut(main_window) {
            let kind = state.content.kind();
            if !is_replay_content_kind(kind) {
                continue;
            }
            let in_scope = match target_link_group {
                Some(group) => state.link_group == Some(group),
                None => target_pane_uuid == Some(state.unique_id()),
            };
            if !in_scope {
                continue;
            }

            let pane_uuid = state.unique_id();
            saved_panes.push(SavedPaneSource {
                pane_uuid,
                feed_source: state.feed_source(),
                was_initialized: state.replay_applicable(),
                content_kind: kind,
                tickers: stream_pair_tickers(state.stream_pair_kind()),
                selected_basis: state.settings.selected_basis,
                tick_multiply: state.settings.tick_multiply,
                kline_layout: match &state.content {
                    pane::Content::Kline {
                        chart: None,
                        layout: Some(cfg),
                    } => Some(cfg.clone()),
                    _ => None,
                },
            });

            if kind == ContentKind::CandlestickChart {
                state.settings.selected_basis = Some(Basis::Time(default_timeframe));
            }
            state.set_content_and_streams_for_source(
                vec![ticker_info],
                kind,
                generation,
                FeedSource::Replay,
            );
        }

        for saved in &saved_panes {
            self.demo.clear_pane(saved.pane_uuid);
        }

        let import_generation = self.replay.import_generation;
        let import_path_input = self.replay.import_path_input.clone();

        self.replay = ReplaySession {
            seek_input: initial_seek
                .or(stream_start)
                .map(|t| t.as_u64().to_string())
                .unwrap_or_default(),
            import_path_input,
            error: None,
            player: Some(player),
            ticker_info: Some(ticker_info),
            default_timeframe: Some(default_timeframe),
            link_group: target_link_group,
            target_pane_uuid,
            stream_start,
            stream_end,
            last_wall_tick: None,
            saved_panes,
            last_snapshot: None,
            last_worker_scan: None,
            active_failure: None,
            import_generation,
            pending_import_id: None,
            source_label,
            bookmarks: self.replay.bookmarks.carry_over(),
        };

        self.sync_replay_panes(true);
        let _ = self.refresh_streams(main_window);
        Ok(())
    }

    pub(super) fn clear_replay_worker_scan(&mut self) {
        self.replay.last_worker_scan = None;
        for (_, state) in self.panes.iter_mut().chain(
            self.popout
                .values_mut()
                .flat_map(|(panes, _)| panes.iter_mut()),
        ) {
            if self.replay.drives_pane(state)
                && let pane::Content::Kline {
                    chart: Some(chart), ..
                } = &mut state.content
            {
                chart.set_replay_worker_scan(None);
            }
        }
    }

    pub fn exit_replay_session(&mut self) {
        let saved_panes = std::mem::take(&mut self.replay.saved_panes);
        if self.replay.player.is_none() && saved_panes.is_empty() {
            self.replay.reset();
            return;
        }
        // `reset()` drops `ReplayPlayer`, which signals shutdown via flag +
        // generation invalidation + channel close without blocking on an active
        // worker step, so `exit_replay_session` returns immediately.
        self.replay.reset();

        let generation = self.next_subscription_generation(0);
        for saved in saved_panes {
            let Some(state) = self
                .panes
                .iter_mut()
                .map(|(_, s)| s)
                .chain(
                    self.popout
                        .values_mut()
                        .flat_map(|(panes, _)| panes.iter_mut().map(|(_, s)| s)),
                )
                .find(|s| s.unique_id() == saved.pane_uuid)
            else {
                continue;
            };

            state.settings.selected_basis = saved.selected_basis;
            state.settings.tick_multiply = saved.tick_multiply;

            let restore_source = match saved.feed_source {
                FeedSource::Live { .. } => FeedSource::Live { connected: false },
                other => other,
            };

            if !saved.was_initialized {
                state.set_feed_source(FeedSource::None, generation);
                if let Some(layout) = saved.kline_layout
                    && state.content.kind() == ContentKind::CandlestickChart
                {
                    state.content = pane::Content::Kline {
                        chart: None,
                        layout: Some(layout),
                    };
                    state.refresh_ui_snapshot();
                }
            } else if !saved.tickers.is_empty() {
                state.set_content_and_streams_for_source(
                    saved.tickers,
                    saved.content_kind,
                    generation,
                    restore_source,
                );
            } else {
                state.set_feed_source(restore_source, generation);
                // Without a ticker there is no book to resync.
                state.depth_sync = data::snapshot::DepthSyncStatus::Uninit;
                state.refresh_ui_snapshot();
            }
        }

        self.demo.resend_depth_snapshot();
        let _ = self.refresh_streams(window::Id::unique());
    }

    fn sync_replay_panes(&mut self, cancel_pending: bool) {
        if let Some(snapshot) = self.sync_replay_panes_only(cancel_pending) {
            // Drive the simulated paper ledger from the same replay clock
            // (no-op without a paper session; skipped on rewind past the
            // paper clock so inspecting an older fill never rewrites it).
            self.sync_paper_from_replay_snapshot(&snapshot);
        }
    }

    /// Updates the linked panes from the player without touching the paper
    /// account. Returns the snapshot it showed, if any.
    fn sync_replay_panes_only(&mut self, cancel_pending: bool) -> Option<ReplayPlayerSnapshot> {
        let player = self.replay.player.as_ref()?;
        let ticker_info = self.replay.ticker_info?;
        let snapshot = player.snapshot();
        let worker_scan = player.painted_worker_scan().cloned();
        let failure = compute_failure_reason(player, &snapshot);

        let link_group = self.replay.link_group;
        let target_pane_uuid = self.replay.target_pane_uuid;

        for (_, state) in self.panes.iter_mut().chain(
            self.popout
                .values_mut()
                .flat_map(|(panes, _)| panes.iter_mut()),
        ) {
            if !is_replay_content_kind(state.content.kind()) {
                continue;
            }
            let in_scope = match link_group {
                Some(group) => state.link_group == Some(group),
                None => target_pane_uuid == Some(state.unique_id()),
            };
            if !in_scope {
                continue;
            }
            if failure.is_none() {
                state.content.set_analytics_paused(false);
            }
            state.apply_replay_snapshot(&snapshot, ticker_info, failure.as_deref(), cancel_pending);
            if let pane::Content::Kline {
                chart: Some(chart), ..
            } = &mut state.content
            {
                chart.set_replay_worker_scan(worker_scan.as_ref());
            }
        }

        self.replay.active_failure = failure;
        self.replay.last_snapshot = Some(snapshot.clone());
        self.replay.last_worker_scan = worker_scan;
        Some(snapshot)
    }

    fn replay_import_row<'a>(&'a self) -> Element<'a, Message> {
        let is_importing = self.replay.is_importing();
        let path_input = text_input(
            "Local .jsonl segment path(s) (comma/semicolon/newline)...",
            &self.replay.import_path_input,
        )
        .on_input(Message::ReplayImportPathChanged)
        .on_submit(Message::ReplayImportSubmit)
        .style(|theme, status| style::validated_text_input(theme, status, true))
        .size(style::text_size::SMALL)
        .width(Length::Fixed(320.0));

        let import_btn = button(
            text(if is_importing {
                "Importing..."
            } else {
                "Import JSONL"
            })
            .size(style::text_size::SMALL),
        )
        .on_press_maybe((!is_importing).then_some(Message::ReplayImportSubmit));

        let mut import_row = row![path_input, import_btn]
            .align_y(Alignment::Center)
            .spacing(6);
        if is_importing && !self.replay_is_active() {
            import_row = import_row.push(
                button(text("Cancel").size(style::text_size::SMALL)).on_press(Message::ReplayExit),
            );
        }
        import_row.into()
    }

    pub(super) fn replay_drawer_content<'a>(&'a self) -> Element<'a, Message> {
        let import_row = self.replay_import_row();
        let Some(player) = self.replay.player.as_ref() else {
            let mut body = column![
                row![
                    text("Unavailable — no replay loaded. Load a recording from the list above or import a JSONL path.")
                        .size(style::text_size::SMALL),
                    button(text("Load demo fixture").size(style::text_size::SMALL))
                        .on_press(Message::ReplayLoadDemoFixture),
                ]
                .align_y(Alignment::Center)
                .spacing(8),
                import_row,
            ]
            .spacing(4);
            if let Some(err) = &self.replay.error {
                body = body.push(text(err.as_str()).size(style::text_size::SMALL));
            }
            return body.into();
        };

        let playback_state = player.state();
        let play_pause_btn = if playback_state == PlaybackState::Playing {
            button(text("Pause").size(style::text_size::SMALL)).on_press(Message::ReplayPause)
        } else {
            button(text("Play").size(style::text_size::SMALL)).on_press(Message::ReplayPlay)
        };

        let step_mode = player.step_mode();
        let default_tf = self.replay.default_timeframe();
        let event_mode_selected = matches!(step_mode, ReplayStepMode::Event);
        let bar_mode_selected = matches!(step_mode, ReplayStepMode::BarBoundary(_));

        let mut transport_row = row![
            play_pause_btn,
            button(text("Step").size(style::text_size::SMALL)).on_press(Message::ReplayStep),
            button(text("Event").size(style::text_size::SMALL))
                .style(move |theme, status| {
                    style::button::menu_body(theme, status, event_mode_selected)
                })
                .on_press(Message::ReplaySetStepMode(ReplayStepMode::Event)),
            button(text(format!("{default_tf} bar")).size(style::text_size::SMALL))
                .style(move |theme, status| {
                    style::button::menu_body(theme, status, bar_mode_selected)
                })
                .on_press(Message::ReplaySetStepMode(ReplayStepMode::BarBoundary(
                    default_tf
                ))),
        ]
        .align_y(Alignment::Center)
        .spacing(4);

        let current_speed = player.speed();
        for speed in ReplaySpeed::ALL {
            let selected = current_speed == speed;
            transport_row = transport_row.push(
                button(text(speed.label()).size(style::text_size::SMALL))
                    .style(move |theme, status| style::button::menu_body(theme, status, selected))
                    .on_press(Message::ReplaySetSpeed(speed)),
            );
        }

        let seek_input = text_input("Seek ms (or +10s)...", &self.replay.seek_input)
            .on_input(Message::ReplaySeekInputChanged)
            .on_submit(Message::ReplaySeekSubmit)
            .style(|theme, status| style::validated_text_input(theme, status, true))
            .size(style::text_size::SMALL)
            .width(Length::Fixed(140.0));

        transport_row = transport_row
            .push(seek_input)
            .push(
                button(text("Seek").size(style::text_size::SMALL))
                    .on_press(Message::ReplaySeekSubmit),
            )
            .push(
                button(text("Cancel scan").size(style::text_size::SMALL))
                    .on_press_maybe(player.scan_pending().then_some(Message::ReplayCancelScan)),
            )
            .push(
                button(text("Load demo").size(style::text_size::SMALL))
                    .on_press(Message::ReplayLoadDemoFixture),
            )
            .push(
                button(text("Exit replay").size(style::text_size::SMALL))
                    .on_press(Message::ReplayExit),
            );

        let state_label = match playback_state {
            PlaybackState::Paused => "Paused",
            PlaybackState::Playing => "Playing",
            PlaybackState::Completed => "Completed",
        };
        let completeness_label = match self.replay.completeness() {
            ReplayCompleteness::NotStarted => "Not started",
            ReplayCompleteness::Complete => "Complete",
            ReplayCompleteness::Gapped => "Gapped",
            ReplayCompleteness::Damaged => "Damaged",
        };
        let depth_label = self.replay.last_snapshot.as_ref().map_or_else(
            || player.depth_status().status_label(),
            |snap| snap.depth_reconstruction.status_label(),
        );
        let age_label = format_sim_age_ms(self.replay.sim_age_ms());

        let mut status_row = row![
            text(format!("State: {state_label}")).size(style::text_size::SMALL),
            text(format!("Clock: {}ms", player.clock().as_u64())).size(style::text_size::SMALL),
            text(format!("Age: {age_label}")).size(style::text_size::SMALL),
            text(format!(
                "Events: {}/{}",
                player.cursor(),
                player.total_events()
            ))
            .size(style::text_size::SMALL),
            text(format!("Integrity: {completeness_label}")).size(style::text_size::SMALL),
            text(format!("Depth: {depth_label}")).size(style::text_size::SMALL),
        ]
        .align_y(Alignment::Center)
        .spacing(10);
        if let Some(source_label) = &self.replay.source_label {
            status_row = status_row.push(text(source_label.as_str()).size(style::text_size::SMALL));
        }

        let mut content = column![transport_row.wrap(), import_row, status_row.wrap()].spacing(4);
        content = content.push(super::bookmarks::bookmark_panel(
            &self.replay.bookmarks,
            player.position().is_some(),
        ));
        if let Some(failure) = &self.replay.active_failure {
            content = content.push(container(
                text(failure.as_str()).size(style::text_size::SMALL),
            ));
        }
        if let Some(err) = &self.replay.error {
            content = content.push(text(err.as_str()).size(style::text_size::SMALL));
        }
        content.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::dashboard::DrawerKind;
    use data::replay::{DepthDisabledReason, DepthReconstructionStatus, HistoryKind};
    use data::snapshot::{AnalyticsStatus, DepthSyncStatus};
    use exchange::{Ticker, adapter::Exchange};

    fn test_ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn meta(
        ticker: TickerInfo,
        t_ms: u64,
        seq: u64,
        prev: Option<u64>,
        coverage: UpdateCoverage,
    ) -> UpdateMeta {
        UpdateMeta::new(
            1,
            ticker,
            UnixMs::from_millis(t_ms),
            UnixMs::from_millis(t_ms),
            Some(seq),
            prev,
            coverage,
        )
    }

    fn make_bar(ticker: TickerInfo, open_ms: u64, o: f64, h: f64, l: f64, c: f64) -> Kline {
        Kline::new(
            UnixMs::from_millis(open_ms),
            o,
            h,
            l,
            c,
            Volume::BuySell(Qty::from_f64(5.0), Qty::from_f64(3.0)),
            ticker.min_ticksize,
        )
    }

    fn build_full_depth_jsonl_segments(ticker: TickerInfo) -> (String, String) {
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let t0 = 1_700_000_040_000u64;

        let mut rec1 = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("rec1");
        let depth0 = Depth {
            bids: [(Price::from_f64(64_000.0), Qty::from_f64(3.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(64_001.0), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
        };
        rec1.record(NormalizedEvent::depth_snapshot(
            instrument,
            meta(ticker, t0 + 1_000, 1, None, UpdateCoverage::Snapshot),
            &depth0,
            Some(UnixMs::from_millis(t0 + 1_000)),
        ))
        .expect("depth0");
        rec1.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            make_bar(ticker, t0, 64_000.0, 64_003.0, 63_999.0, 64_002.0),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(t0 + 60_000)),
        ))
        .expect("bar0");
        rec1.record(NormalizedEvent::trade(
            instrument,
            meta(ticker, t0 + 65_000, 2, Some(1), UpdateCoverage::Complete),
            Trade::native(
                UnixMs::from_millis(t0 + 65_000),
                false,
                Price::from_f64(64_001.0),
                Qty::from_f64(1.25),
            ),
            Some(UnixMs::from_millis(t0 + 65_000)),
        ))
        .expect("trade1");
        let seg1 = rec1.finish_segment();
        let seg1_jsonl = seg1.to_jsonl().expect("seg1 jsonl");

        let mut rec2 = ReplayRecorder::new(
            ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
                .with_first_sequence(seg1.footer.last_sequence.unwrap() + 1),
        )
        .expect("rec2");
        rec2.record(NormalizedEvent::depth_delta(
            instrument,
            meta(ticker, t0 + 80_000, 3, Some(2), UpdateCoverage::Complete),
            [(Price::from_f64(64_000.5), Qty::from_f64(4.5))],
            [(Price::from_f64(64_002.0), Qty::from_f64(3.0))],
            Some(UnixMs::from_millis(t0 + 80_000)),
        ))
        .expect("delta");
        rec2.record(NormalizedEvent::trade(
            instrument,
            meta(ticker, t0 + 95_000, 4, Some(3), UpdateCoverage::Complete),
            Trade::native(
                UnixMs::from_millis(t0 + 95_000),
                true,
                Price::from_f64(64_000.5),
                Qty::from_f64(0.75),
            ),
            Some(UnixMs::from_millis(t0 + 95_000)),
        ))
        .expect("trade2");
        rec2.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            make_bar(ticker, t0 + 60_000, 64_002.0, 64_005.0, 64_000.0, 64_004.0),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(t0 + 120_000)),
        ))
        .expect("bar1");
        let seg2 = rec2.finish_segment();
        let seg2_jsonl = seg2.to_jsonl().expect("seg2 jsonl");

        (seg1_jsonl, seg2_jsonl)
    }

    fn panes_by_kind(
        dash: &Dashboard,
    ) -> (
        iced::widget::pane_grid::Pane,
        iced::widget::pane_grid::Pane,
        iced::widget::pane_grid::Pane,
    ) {
        let mut chart = None;
        let mut ladder = None;
        let mut tape = None;
        for (id, state) in dash.panes.iter() {
            match state.content.kind() {
                ContentKind::CandlestickChart => chart = Some(*id),
                ContentKind::Ladder => ladder = Some(*id),
                ContentKind::TimeAndSales => tape = Some(*id),
                _ => {}
            }
        }
        (
            chart.expect("chart pane"),
            ladder.expect("ladder pane"),
            tape.expect("tape pane"),
        )
    }

    #[test]
    fn replay_play_pause_step_speed_seek_advance_linked_panes_to_one_sim_clock() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        let (seg1, seg2) = build_full_depth_jsonl_segments(ticker);
        let t0 = 1_700_000_040_000u64;

        // Pre-initialize panes with Demo source to verify exit_replay_session restores them,
        // and unlink tape? No, keep all 3 in LinkGroup::A for synchronized clock test.
        let next_gen = dash.subscription_generation + 1;
        for (id, state) in dash.panes.iter_mut() {
            let kind = state.content.kind();
            state.settings.selected_basis = Some(Basis::Time(Timeframe::M1));
            state.set_content_and_streams_for_source(
                vec![ticker],
                kind,
                next_gen,
                FeedSource::Demo,
            );
            if *id == chart_id {
                dash.focus = Some((main, *id));
            }
        }

        dash.toggle_drawer(DrawerKind::Replay);
        assert_eq!(dash.drawer_open_kind(), Some(DrawerKind::Replay));

        dash.load_replay_jsonl_segments(
            main,
            [seg1.as_str(), seg2.as_str()],
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("load intact replay stream");

        assert!(dash.replay_is_active());
        assert!(dash.streams.combined_used().next().is_none());

        // Paused initially: wall clock tick must freeze clock and apply nothing.
        dash.replay_tick_wall(50_000);
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 999))
        );
        assert_eq!(
            dash.replay_session()
                .snapshot()
                .unwrap()
                .applied_event_count,
            0
        );

        // Step once (Event mode): advances depth snapshot at t0 + 1_000ms.
        dash.replay_step();
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 1_000))
        );
        assert!(
            dash.panes
                .get(ladder_id)
                .unwrap()
                .ui_snapshot()
                .ladder
                .as_ref()
                .unwrap()
                .depth_synced
        );

        // Play at 4x speed: 16_000ms wall * 4 = 64_000ms sim -> t0 + 65_000ms (bar0 + trade1!).
        dash.replay_set_speed(ReplaySpeed::X4);
        dash.replay_play();
        dash.replay_tick_wall(16_000);
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 65_000))
        );

        let expected_time = UnixMs::from_millis(t0 + 65_000);
        for pane_id in [chart_id, ladder_id, tape_id] {
            let state = dash.panes.get(pane_id).unwrap();
            assert_eq!(state.feed_source(), FeedSource::Replay);
            assert!(dash.replay_is_active_for_pane(state));
            let snap = state.ui_snapshot();
            assert_eq!(snap.last_exchange_time, Some(expected_time));
            assert_eq!(snap.coverage, Some(UpdateCoverage::Complete));
            assert_eq!(snap.analytics_status, AnalyticsStatus::Active);
        }
        assert_eq!(
            dash.panes
                .get(chart_id)
                .unwrap()
                .ui_snapshot()
                .chart
                .as_ref()
                .unwrap()
                .bar_count,
            1
        );
        assert_eq!(
            dash.panes
                .get(tape_id)
                .unwrap()
                .ui_snapshot()
                .tape
                .as_ref()
                .unwrap()
                .rows
                .len(),
            1
        );
        assert!(
            !dash
                .panes
                .get(ladder_id)
                .unwrap()
                .ui_snapshot()
                .ladder
                .as_ref()
                .unwrap()
                .bids
                .is_empty()
        );

        let summary = dash.status_row_summary(main);
        assert_eq!(summary.source, "REPLAY");
        assert_ne!(summary.session, "—");
        assert_eq!(summary.age, "55.0s");

        // Pause freezes clock again.
        dash.replay_pause();
        dash.replay_tick_wall(30_000);
        assert_eq!(dash.replay_session().clock(), Some(expected_time));

        // Seek via input + submit to t0 + 95_000ms -> advances chart/ladder/tape together.
        dash.replay.seek_input = (t0 + 95_000).to_string();
        dash.replay_seek_submit();
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 95_000))
        );
        assert_eq!(
            dash.panes
                .get(tape_id)
                .unwrap()
                .ui_snapshot()
                .tape
                .as_ref()
                .unwrap()
                .rows
                .len(),
            2
        );
        assert_eq!(
            dash.panes
                .get(chart_id)
                .unwrap()
                .ui_snapshot()
                .chart
                .as_ref()
                .unwrap()
                .raw_trade_count,
            2
        );

        // Bar-boundary step advances to t0 + 120_000ms (bar1).
        dash.replay_set_step_mode(ReplayStepMode::BarBoundary(Timeframe::M1));
        dash.replay_step();
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 120_000))
        );
        assert_eq!(
            dash.panes
                .get(chart_id)
                .unwrap()
                .ui_snapshot()
                .chart
                .as_ref()
                .unwrap()
                .bar_count,
            2
        );
        assert_eq!(dash.status_row_summary(main).age, "0ms");

        // Closing the Replay drawer exits replay and restores pre-replay Demo source.
        dash.toggle_drawer(DrawerKind::Replay);
        assert!(!dash.replay_is_active());
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }
    }

    #[test]
    fn replay_stays_active_while_another_drawer_is_open() {
        let mut dash = Dashboard::orderflow();
        dash.toggle_drawer(DrawerKind::Replay);
        dash.load_demo_replay_fixture(window::Id::unique())
            .expect("demo fixture");

        dash.toggle_drawer(DrawerKind::PaperOrders);
        assert!(dash.replay_is_active(), "practice orders need the replay");
        dash.toggle_drawer(DrawerKind::Replay);
        assert!(dash.replay_is_active());
        dash.toggle_drawer(DrawerKind::Replay);
        assert!(!dash.replay_is_active());
    }

    #[test]
    fn replay_does_not_jump_over_time_spent_in_the_background() {
        let mut dash = Dashboard::orderflow();
        dash.load_demo_replay_fixture(window::Id::unique())
            .expect("demo fixture");
        let start = dash.replay_session().clock().unwrap();
        dash.replay_play();
        let t0 = Instant::now();
        dash.tick_replay_wall_clock(t0);
        dash.tick_replay_wall_clock(t0 + std::time::Duration::from_secs(3_600));
        let played = dash.replay_session().clock().unwrap().as_u64() - start.as_u64();
        assert!(played <= MAX_WALL_TICK_MS, "played {played} ms");
    }

    #[test]
    fn demo_book_returns_after_replay() {
        let mut dash = Dashboard::demo();
        let main = window::Id::unique();
        let ladder = |dash: &Dashboard| {
            dash.panes
                .iter()
                .find(|(_, state)| state.content.kind() == ContentKind::Ladder)
                .map(|(_, state)| state.depth_sync)
                .expect("ladder")
        };
        let mut now = Instant::now();
        let mut run = |dash: &mut Dashboard| {
            for _ in 0..8 {
                now += std::time::Duration::from_millis(300);
                dash.step_demo(main, now);
            }
        };
        run(&mut dash);
        assert_eq!(ladder(&dash), data::snapshot::DepthSyncStatus::Synced);
        dash.load_demo_replay_fixture(main).expect("demo fixture");
        run(&mut dash);
        dash.exit_replay_session();
        run(&mut dash);
        assert_eq!(ladder(&dash), data::snapshot::DepthSyncStatus::Synced);
    }

    #[test]
    fn replay_seek_then_step_equals_sequential_across_all_linked_panes() {
        let ticker = test_ticker();
        let (seg1, seg2) = build_full_depth_jsonl_segments(ticker);
        let t0 = 1_700_000_040_000u64;

        // Sequential dashboard: step through all 6 events one by one.
        let mut seq_dash = Dashboard::orderflow();
        let main_seq = window::Id::unique();
        seq_dash
            .load_replay_jsonl_segments(
                main_seq,
                [seg1.as_str(), seg2.as_str()],
                ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
            )
            .expect("seq load");
        for _ in 0..5 {
            seq_dash.replay_step();
        }
        // 6th event at t0 + 120_000
        seq_dash.replay_step();

        // Seek-then-step dashboard: seek to t0 + 80_000 (after 4 events), then step twice.
        let mut seek_dash = Dashboard::orderflow();
        let main_seek = window::Id::unique();
        seek_dash
            .load_replay_jsonl_segments(
                main_seek,
                [seg1.as_str(), seg2.as_str()],
                ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
            )
            .expect("seek load");
        seek_dash.replay_seek(UnixMs::from_millis(t0 + 80_000));
        seek_dash.replay_step();
        seek_dash.replay_step();

        assert_eq!(
            seq_dash
                .replay_session()
                .snapshot()
                .unwrap()
                .snapshot_checksum,
            seek_dash
                .replay_session()
                .snapshot()
                .unwrap()
                .snapshot_checksum
        );

        let (seq_chart, seq_ladder, seq_tape) = panes_by_kind(&seq_dash);
        let (seek_chart, seek_ladder, seek_tape) = panes_by_kind(&seek_dash);

        assert_eq!(
            seq_dash.panes.get(seq_chart).unwrap().ui_snapshot().chart,
            seek_dash.panes.get(seek_chart).unwrap().ui_snapshot().chart
        );
        assert_eq!(
            seq_dash.panes.get(seq_ladder).unwrap().ui_snapshot().ladder,
            seek_dash
                .panes
                .get(seek_ladder)
                .unwrap()
                .ui_snapshot()
                .ladder
        );
        assert_eq!(
            seq_dash.panes.get(seq_tape).unwrap().ui_snapshot().tape,
            seek_dash.panes.get(seek_tape).unwrap().ui_snapshot().tape
        );
    }

    /// Trades with two gaps between them, at t0+1100 and t0+3100.
    fn two_gap_stream(ticker: TickerInfo, t0: u64) -> ReplayStream {
        use data::replay::{GapMarker, GapReason};
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");
        let trade = |rec: &mut ReplayRecorder, t: u64, seq: u64| {
            rec.record(NormalizedEvent::trade(
                instrument,
                meta(ticker, t0 + t, seq, None, UpdateCoverage::Complete),
                Trade::native(
                    UnixMs::from_millis(t0 + t),
                    false,
                    Price::from_f64(64_000.0),
                    Qty::from_f64(1.0),
                ),
                Some(UnixMs::from_millis(t0 + t)),
            ))
            .expect("trade");
        };
        let gap = |rec: &mut ReplayRecorder, t: u64| {
            let marker = GapMarker {
                segment_id: 1,
                instrument,
                from_sequence: None,
                to_sequence: None,
                from_availability_time: Some(UnixMs::from_millis(t0 + t)),
                to_availability_time: Some(UnixMs::from_millis(t0 + t)),
                reason: GapReason::UpstreamCoverageGap,
            };
            rec.record(NormalizedEvent::gap(
                marker,
                units,
                UnixMs::from_millis(t0 + t),
                UnixMs::from_millis(t0 + t),
            ))
            .expect("gap");
        };
        trade(&mut rec, 1_000, 1);
        gap(&mut rec, 1_100);
        trade(&mut rec, 1_500, 2);
        trade(&mut rec, 2_000, 3);
        gap(&mut rec, 3_100);
        trade(&mut rec, 3_500, 4);
        ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream")
    }

    #[test]
    fn replay_pauses_once_per_gap_across_two_gaps() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let t0 = 1_700_000_040_000u64;
        dash.load_replay_stream(
            main,
            two_gap_stream(ticker, t0),
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("load");

        dash.replay_play();
        dash.replay_tick_wall(500);
        assert_eq!(dash.replay.player.as_ref().unwrap().gap_event_count(), 1);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));

        dash.replay_play();
        dash.replay_tick_wall(3_000);
        assert_eq!(dash.replay.player.as_ref().unwrap().gap_event_count(), 2);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));
    }

    /// Plays trades that dip through a stop and recover, with a gap later on,
    /// in ticks of `tick_ms`. Returns the ledger length and checksum.
    fn play_paper_run(tick_ms: u64) -> (usize, u64) {
        use data::paper::{PaperConfig, PaperOrderRequest, PaperOrderSide};
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let t0 = 1_700_000_040_000u64;
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");
        let prices = [
            64_000.0, 64_010.0, 63_890.0, 64_020.0, 63_700.0, 64_050.0, 64_000.0,
        ];
        for (i, price) in prices.into_iter().enumerate() {
            let at = t0 + 1_000 + 300 * i as u64;
            if i == 5 {
                let gap_at = UnixMs::from_millis(at - 100);
                rec.record(NormalizedEvent::gap(
                    data::replay::GapMarker {
                        segment_id: 1,
                        instrument,
                        from_sequence: None,
                        to_sequence: None,
                        from_availability_time: Some(gap_at),
                        to_availability_time: Some(gap_at),
                        reason: data::replay::GapReason::UpstreamCoverageGap,
                    },
                    ticker.tick_lot_units(),
                    gap_at,
                    gap_at,
                ))
                .expect("gap");
            }
            rec.record(NormalizedEvent::trade(
                instrument,
                meta(ticker, at, i as u64 + 1, None, UpdateCoverage::Complete),
                Trade::native(
                    UnixMs::from_millis(at),
                    false,
                    Price::from_f64(price),
                    Qty::from_f64(1.0),
                ),
                Some(UnixMs::from_millis(at)),
            ))
            .expect("trade");
        }
        dash.load_replay_stream(
            main,
            ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream"),
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("load");
        let start = UnixMs::from_millis(t0 + 1_000);
        dash.replay_seek(start);
        dash.sync_paper_account();
        dash.init_paper_session(PaperConfig::new(1_000_000_000, 5).expect("config"), start)
            .expect("init");
        for request in [
            PaperOrderRequest::stop_market(
                instrument,
                PaperOrderSide::Sell,
                Qty::from_f64(1.0),
                Price::from_f64(63_900.0),
            ),
            PaperOrderRequest::limit(
                instrument,
                PaperOrderSide::Buy,
                Qty::from_f64(1.0),
                Price::from_f64(63_800.0),
            ),
            PaperOrderRequest::limit(
                instrument,
                PaperOrderSide::Sell,
                Qty::from_f64(1.0),
                Price::from_f64(64_040.0),
            ),
        ] {
            dash.paper
                .submit_order(request, start, None, None)
                .expect("order");
        }
        for _ in 0..200 {
            if dash.replay_session().state() == Some(PlaybackState::Completed) {
                break;
            }
            dash.replay_play();
            dash.replay_tick_wall(tick_ms);
        }
        let engine = dash.paper.engine().expect("engine");
        assert!(engine.working_orders().expect("orders").is_empty());
        let ledger = engine.ledger();
        (ledger.entries.len(), ledger.ledger_checksum)
    }

    #[test]
    fn paper_ledger_is_the_same_for_every_tick_size() {
        let slow = play_paper_run(50);
        for tick_ms in [300, 777, 60_000] {
            assert_eq!(play_paper_run(tick_ms), slow, "tick of {tick_ms} ms");
        }
    }

    #[test]
    fn replay_tick_without_gap_never_pauses() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let t0 = 1_700_000_040_000u64;
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            ticker.instrument_id(),
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");
        for (seq, t) in [(1u64, 1_000u64), (2, 1_500), (3, 2_000), (4, 9_000)] {
            rec.record(NormalizedEvent::trade(
                ticker.instrument_id(),
                meta(ticker, t0 + t, seq, None, UpdateCoverage::Complete),
                Trade::native(
                    UnixMs::from_millis(t0 + t),
                    false,
                    Price::from_f64(64_000.0),
                    Qty::from_f64(1.0),
                ),
                Some(UnixMs::from_millis(t0 + t)),
            ))
            .expect("trade");
        }
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");
        dash.load_replay_stream(
            main,
            stream,
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("load");

        dash.replay_play();
        dash.replay_tick_wall(2_000);
        assert_eq!(dash.replay.player.as_ref().unwrap().gap_event_count(), 0);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Playing));
    }

    #[test]
    fn replay_truncated_fixture_shows_gap_state_and_never_presents_complete() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let (seg1, seg2) = build_full_depth_jsonl_segments(ticker);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);

        // Truncate segment 2 by dropping its footer line.
        let mut lines: Vec<&str> = seg2.lines().collect();
        lines.pop();
        let mut seg2_truncated = lines.join("\n");
        seg2_truncated.push('\n');

        dash.load_replay_jsonl_segments(
            main,
            [seg1.as_str(), seg2_truncated.as_str()],
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("truncated stream loads with gap surface");

        // Never presents complete even before advancing across the gap.
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Damaged
        );
        assert!(dash.replay_session().active_failure().is_some());

        // Play across the stream: transport pauses on gap and does not silently continue.
        dash.replay_step();
        for pane_id in [chart_id, ladder_id, tape_id] {
            let snap = dash.panes.get(pane_id).unwrap().ui_snapshot();
            assert_ne!(snap.coverage, Some(UpdateCoverage::Complete));
            assert!(snap.analytics_status.is_paused());
        }

        // Playing is blocked / paused once stream has damage; stepping to the gap marker
        // lands in Damaged state with Gapped coverage and DepthSyncStatus::ResyncingFromSnapshot.
        dash.replay_play();
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));

        for _ in 0..8 {
            dash.replay_step();
        }
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Damaged
        );
        assert!(
            dash.replay_session()
                .active_failure()
                .is_some_and(|msg| msg.contains("Gap/damage") || msg.contains("Damaged"))
        );
        for pane_id in [chart_id, ladder_id, tape_id] {
            let snap = dash.panes.get(pane_id).unwrap().ui_snapshot();
            assert_eq!(snap.coverage, Some(UpdateCoverage::Gapped));
            assert!(snap.analytics_status.is_paused());
        }
        assert_eq!(
            dash.panes.get(ladder_id).unwrap().ui_snapshot().depth_sync,
            DepthSyncStatus::ResyncingFromSnapshot
        );
    }

    #[test]
    fn replay_bar_only_fixture_keeps_ladder_depth_unavailable() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let t0 = 1_700_000_040_000u64;

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("bar-only recorder");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            make_bar(ticker, t0, 64_000.0, 64_020.0, 63_990.0, 64_010.0),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(t0 + 60_000)),
        ))
        .expect("bar");
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");

        dash.load_replay_stream(
            main,
            stream,
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("load bar-only");
        dash.replay_step();

        let (chart_id, ladder_id, _) = panes_by_kind(&dash);
        let chart_snap = dash.panes.get(chart_id).unwrap().ui_snapshot();
        assert_eq!(chart_snap.chart.as_ref().unwrap().bar_count, 1);

        let ladder_state = dash.panes.get(ladder_id).unwrap();
        let ladder_snap = ladder_state.ui_snapshot();
        assert_eq!(ladder_snap.depth_sync, DepthSyncStatus::Uninit);
        let ladder = ladder_snap.ladder.as_ref().unwrap();
        assert!(ladder.bids.is_empty());
        assert!(ladder.asks.is_empty());
        assert!(!ladder.depth_synced);
        assert!(ladder.analytics_paused);
        assert_eq!(
            dash.replay_session()
                .snapshot()
                .unwrap()
                .depth_reconstruction,
            DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::BarOnlyHistory,
            }
        );
    }

    #[test]
    fn replay_leaves_unlinked_pane_untouched_and_restores_pre_replay_sources() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let other_ticker = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);

        // Put tape pane in a separate link group (LinkGroup::B) on Paper source.
        dash.panes.get_mut(tape_id).unwrap().link_group = Some(LinkGroup::B);
        let next_gen = dash.subscription_generation + 1;
        dash.panes
            .get_mut(tape_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![other_ticker],
                ContentKind::TimeAndSales,
                next_gen,
                FeedSource::Paper,
            );
        dash.panes
            .get_mut(chart_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![other_ticker],
                ContentKind::CandlestickChart,
                next_gen,
                FeedSource::Live { connected: false },
            );
        dash.focus = Some((main, chart_id));

        dash.load_demo_replay_fixture(main)
            .expect("load demo fixture");

        // Linked chart + ladder are driven by REPLAY; unlinked tape stays PAPER on ETHUSDT!
        assert!(dash.replay_is_active_for_pane(dash.panes.get(chart_id).unwrap()));
        assert!(dash.replay_is_active_for_pane(dash.panes.get(ladder_id).unwrap()));
        let unlinked_tape = dash.panes.get(tape_id).unwrap();
        assert!(!dash.replay_is_active_for_pane(unlinked_tape));
        assert_eq!(unlinked_tape.feed_source(), FeedSource::Paper);
        assert_eq!(unlinked_tape.stream_pair(), Some(other_ticker));
        assert!(
            unlinked_tape
                .ui_snapshot()
                .tape
                .as_ref()
                .unwrap()
                .rows
                .is_empty()
        );

        // Switching focus to unlinked tape reports PAPER and "—" session, not REPLAY.
        dash.focus = Some((main, tape_id));
        let unlinked_summary = dash.status_row_summary(main);
        assert_eq!(unlinked_summary.source, "PAPER");
        assert_eq!(unlinked_summary.session, "—");

        // Exiting replay restores chart's pre-replay Live source & ETHUSDT ticker.
        dash.exit_replay_session();
        assert!(!dash.replay_is_active());
        let restored_chart = dash.panes.get(chart_id).unwrap();
        assert_eq!(
            restored_chart.feed_source(),
            FeedSource::Live { connected: false }
        );
        assert_eq!(restored_chart.stream_pair(), Some(other_ticker));
        assert_eq!(
            dash.panes.get(tape_id).unwrap().feed_source(),
            FeedSource::Paper
        );
    }

    #[test]
    fn replay_demo_fixture_drawer_wall_clock_and_orderflow_restore() {
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        assert!(dash.is_orderflow_preset());

        let before_surface = dash
            .drawer_surfaces()
            .into_iter()
            .find(|s| s.kind == DrawerKind::Replay)
            .expect("replay surface");
        assert!(before_surface.availability.contains("Unavailable"));
        let _ = dash.replay_drawer_content();

        dash.toggle_drawer(DrawerKind::Replay);
        dash.load_demo_replay_fixture(main)
            .expect("load demo fixture");
        assert!(dash.replay_is_active());

        let active_surface = dash
            .drawer_surfaces()
            .into_iter()
            .find(|s| s.kind == DrawerKind::Replay)
            .expect("replay surface");
        assert!(active_surface.availability.contains("Available"));
        let _ = dash.replay_drawer_content();

        // Invalid seek input surfaces error without disturbing clock.
        let initial_clock = dash.replay_session().clock().unwrap();
        dash.replay.seek_input = "not-a-timestamp".to_string();
        dash.replay_seek_submit();
        assert!(dash.replay.error.is_some());
        assert_eq!(dash.replay_session().clock(), Some(initial_clock));

        // Relative seek +5s advances clock cleanly and clears error.
        dash.replay.seek_input = "+65s".to_string();
        dash.replay_seek_submit();
        assert!(dash.replay.error.is_none());

        // Wall-clock ticking while Playing advances the simulation clock.
        dash.replay_play();
        let t0 = Instant::now();
        dash.tick_replay_wall_clock(t0);
        dash.tick_replay_wall_clock(t0 + std::time::Duration::from_millis(2_000));
        assert!(dash.replay_session().clock().unwrap() > initial_clock);

        // Exiting replay restores uninitialized Orderflow preset.
        dash.toggle_drawer(DrawerKind::Replay);
        assert!(!dash.replay_is_active());
        assert!(dash.is_orderflow_preset());
    }

    #[test]
    fn replay_midstream_gap_halts_playback_and_seek_before_gap_recovers() {
        use data::replay::GapReason;

        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let t0 = 1_700_000_040_000u64;

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder");
        let depth0 = Depth {
            bids: [(Price::from_f64(64_000.0), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(64_001.0), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
        };
        rec.record(NormalizedEvent::depth_snapshot(
            instrument,
            meta(ticker, t0 + 1_000, 1, None, UpdateCoverage::Snapshot),
            &depth0,
            Some(UnixMs::from_millis(t0 + 1_000)),
        ))
        .expect("depth0");
        rec.record(NormalizedEvent::trade(
            instrument,
            meta(ticker, t0 + 5_000, 2, Some(1), UpdateCoverage::Complete),
            Trade::native(
                UnixMs::from_millis(t0 + 5_000),
                false,
                Price::from_f64(64_001.0),
                Qty::from_f64(1.0),
            ),
            Some(UnixMs::from_millis(t0 + 5_000)),
        ))
        .expect("trade1");
        rec.record(NormalizedEvent::gap(
            GapMarker {
                segment_id: 1,
                instrument,
                from_sequence: Some(3),
                to_sequence: Some(5),
                from_availability_time: Some(UnixMs::from_millis(t0 + 5_000)),
                to_availability_time: Some(UnixMs::from_millis(t0 + 10_000)),
                reason: GapReason::SequenceGap {
                    expected: 3,
                    found: 5,
                },
            },
            units,
            UnixMs::from_millis(t0 + 10_000),
            UnixMs::from_millis(t0 + 10_000),
        ))
        .expect("gap");
        rec.record(NormalizedEvent::trade(
            instrument,
            meta(ticker, t0 + 20_000, 5, Some(2), UpdateCoverage::Complete),
            Trade::native(
                UnixMs::from_millis(t0 + 20_000),
                true,
                Price::from_f64(64_000.0),
                Qty::from_f64(1.5),
            ),
            Some(UnixMs::from_millis(t0 + 20_000)),
        ))
        .expect("trade2");

        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");
        dash.load_replay_stream(
            main,
            stream,
            ReplayPlayerConfig::new(ticker).with_timeframe(Timeframe::M1),
        )
        .expect("load stream");

        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);

        // Play up to t0 + 5_000 (before gap): Complete & Active.
        dash.replay_play();
        dash.replay_tick_wall(5_001);
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Complete
        );
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Playing));

        // Play across gap at t0 + 10_000: pauses on gap and surfaces Gapped + PausedOnGap.
        dash.replay_tick_wall(5_000);
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Gapped
        );
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));
        assert!(dash.replay_session().active_failure().is_some());
        for pane_id in [chart_id, ladder_id, tape_id] {
            let snap = dash.panes.get(pane_id).unwrap().ui_snapshot();
            assert_eq!(snap.coverage, Some(UpdateCoverage::Gapped));
            assert!(snap.analytics_status.is_paused());
        }

        // Play resumes past the gap; it already paused once and has no second gap here.
        dash.replay_play();
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Playing));
        dash.replay_tick_wall(20_000);
        assert_eq!(
            dash.replay_session().state(),
            Some(PlaybackState::Completed)
        );

        // Seeking before the gap restores Complete and unpauses analytics.
        dash.replay_seek(UnixMs::from_millis(t0 + 5_000));
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Complete
        );
        assert!(dash.replay_session().active_failure().is_none());
        for pane_id in [chart_id, ladder_id, tape_id] {
            let snap = dash.panes.get(pane_id).unwrap().ui_snapshot();
            assert_eq!(snap.coverage, Some(UpdateCoverage::Complete));
            assert_eq!(snap.analytics_status, AnalyticsStatus::Active);
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("flowsurface_{prefix}_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn write_file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let p = self.path.join(name);
            std::fs::write(&p, bytes).expect("write temp test file");
            p
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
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

    fn run_async_import(paths: Vec<PathBuf>) -> Result<ReplayImportBundle, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(import_jsonl_files_async(paths))
    }

    fn run_drawer_import(
        dash: &mut Dashboard,
        main: window::Id,
        ds: &crate::connector::client::DataSources,
        resources: &crate::layout::SharedChartResources,
        input: String,
    ) {
        let win = crate::window::Window::new(main);
        let _ = dash.update(Message::ReplayImportPathChanged(input), &win, ds, resources);
        let _ = dash.update(Message::ReplayImportSubmit, &win, ds, resources);
        let request_id = dash
            .replay_session()
            .pending_import_id()
            .expect("pending import request id");
        let parsed = parse_import_paths(&dash.replay_session().import_path_input)
            .expect("parsed import paths");
        let result = run_async_import(parsed);
        let _ = dash.update(
            Message::ReplayImportCompleted { request_id, result },
            &win,
            ds,
            resources,
        );
    }

    #[test]
    fn replay_drawer_local_jsonl_import_end_to_end_and_restore_without_overwriting_unrelated_panes()
    {
        let dir = TempDirGuard::new("import_e2e");
        let ticker = test_ticker();
        let (seg1, seg2) = build_full_depth_jsonl_segments(ticker);
        let seg1_path = dir.write_file("seg1.jsonl", seg1.as_bytes());
        let seg2_path = dir.write_file("seg2.jsonl", seg2.as_bytes());
        let t0 = 1_700_000_040_000u64;

        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let other_ticker = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);

        // Link chart + ladder on Demo (ETHUSDT); isolate tape in LinkGroup::B on Paper (ETHUSDT).
        let gen_init = dash.subscription_generation + 1;
        dash.panes
            .get_mut(chart_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![other_ticker],
                ContentKind::CandlestickChart,
                gen_init,
                FeedSource::Demo,
            );
        dash.panes
            .get_mut(ladder_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![other_ticker],
                ContentKind::Ladder,
                gen_init,
                FeedSource::Demo,
            );
        dash.panes.get_mut(tape_id).unwrap().link_group = Some(LinkGroup::B);
        dash.panes
            .get_mut(tape_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![other_ticker],
                ContentKind::TimeAndSales,
                gen_init,
                FeedSource::Paper,
            );
        dash.focus = Some((main, chart_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        assert_eq!(dash.drawer_open_kind(), Some(DrawerKind::Replay));
        let _ = dash.replay_drawer_content();

        // Submitting import starts bounded nonblocking work without immediately overwriting panes.
        let path_spec = format!("{}, {}", seg1_path.display(), seg2_path.display());
        let _ = dash.update(
            Message::ReplayImportPathChanged(path_spec),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        assert!(dash.replay_session().is_importing());
        assert!(!dash.replay_is_active());
        assert_eq!(
            dash.panes.get(chart_id).unwrap().feed_source(),
            FeedSource::Demo
        );
        assert_eq!(
            dash.panes.get(tape_id).unwrap().feed_source(),
            FeedSource::Paper
        );

        let request_id = dash
            .replay_session()
            .pending_import_id()
            .expect("pending import");
        let paths = parse_import_paths(&dash.replay_session().import_path_input).unwrap();
        let result = run_async_import(paths);
        let _ = dash.update(
            Message::ReplayImportCompleted { request_id, result },
            &win,
            &ds,
            &resources,
        );

        assert!(!dash.replay_session().is_importing());
        assert!(dash.replay_is_active());
        assert!(dash.replay_session().error.is_none());
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::NotStarted
        );

        // Linked panes switched to Replay with ticker resolved from the imported JSONL files.
        for pane_id in [chart_id, ladder_id] {
            let st = dash.panes.get(pane_id).unwrap();
            assert_eq!(st.feed_source(), FeedSource::Replay);
            assert_eq!(st.stream_pair(), Some(ticker));
        }
        // Unrelated LinkGroup::B tape pane remained untouched.
        let tape_state = dash.panes.get(tape_id).unwrap();
        assert_eq!(tape_state.feed_source(), FeedSource::Paper);
        assert_eq!(tape_state.stream_pair(), Some(other_ticker));
        assert!(
            tape_state
                .ui_snapshot()
                .tape
                .as_ref()
                .unwrap()
                .rows
                .is_empty()
        );

        // Advance simulation clock via Play + Tick -> chart and ladder update together.
        let _ = dash.update(Message::ReplayPlay, &win, &ds, &resources);
        let _ = dash.update(Message::ReplayTick(64_001), &win, &ds, &resources);
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 65_000))
        );
        assert_eq!(
            dash.panes
                .get(chart_id)
                .unwrap()
                .ui_snapshot()
                .chart
                .as_ref()
                .unwrap()
                .bar_count,
            1
        );
        assert!(
            dash.panes
                .get(ladder_id)
                .unwrap()
                .ui_snapshot()
                .ladder
                .as_ref()
                .unwrap()
                .depth_synced
        );
        // Unrelated tape still untouched.
        assert_eq!(
            dash.panes.get(tape_id).unwrap().feed_source(),
            FeedSource::Paper
        );
        assert!(
            dash.panes
                .get(tape_id)
                .unwrap()
                .ui_snapshot()
                .tape
                .as_ref()
                .unwrap()
                .rows
                .is_empty()
        );

        // Exit replay restores linked panes' pre-replay Demo source & ETHUSDT ticker.
        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        for pane_id in [chart_id, ladder_id] {
            let st = dash.panes.get(pane_id).unwrap();
            assert_eq!(st.feed_source(), FeedSource::Demo);
            assert_eq!(st.stream_pair(), Some(other_ticker));
        }
        assert_eq!(
            dash.panes.get(tape_id).unwrap().feed_source(),
            FeedSource::Paper
        );
    }

    #[test]
    fn exiting_replay_leaves_no_resync_notice_on_a_pane_without_a_ticker() {
        let mut dash = Dashboard::orderflow();
        dash.load_demo_replay_fixture(window::Id::unique())
            .expect("demo fixture");
        dash.exit_replay_session();
        assert!(
            dash.panes
                .iter()
                .all(|(_, state)| state.depth_sync != DepthSyncStatus::ResyncingFromSnapshot)
        );
    }

    #[test]
    fn replay_imported_truncated_jsonl_file_visibly_stops_and_restores_on_exit() {
        let dir = TempDirGuard::new("import_truncated");
        let ticker = test_ticker();
        let (seg1, _seg2) = build_full_depth_jsonl_segments(ticker);
        // Truncate single segment file mid-JSON after valid depth & bar prefix and drop footer.
        let mut lines: Vec<&str> = seg1.lines().collect();
        lines.pop(); // drop footer
        lines.push("{\"record\":\"event\",\"data\":{\"truncated\":");
        let truncated_jsonl = format!("{}\n", lines.join("\n"));
        let trunc_path = dir.write_file("truncated_seg.jsonl", truncated_jsonl.as_bytes());

        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        dash.focus = Some((main, chart_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            trunc_path.display().to_string(),
        );

        assert!(dash.replay_is_active());
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Damaged
        );
        assert!(
            dash.replay_session()
                .active_failure()
                .is_some_and(|msg| msg.contains("Gap/damage") || msg.contains("Damaged"))
        );

        // Attempting Play visibly stops with an explicit error and frozen clock.
        let clock_before_play = dash.replay_session().clock();
        let _ = dash.update(Message::ReplayPlay, &win, &ds, &resources);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));
        assert!(dash.replay_session().error.is_some());
        let _ = dash.update(Message::ReplayTick(30_000), &win, &ds, &resources);
        assert_eq!(dash.replay_session().clock(), clock_before_play);

        // Stepping across the valid prefix into the truncation gap surfaces Gapped + PausedOnGap.
        for _ in 0..6 {
            let _ = dash.update(Message::ReplayStep, &win, &ds, &resources);
        }
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Damaged
        );
        for pane_id in [chart_id, ladder_id, tape_id] {
            let snap = dash.panes.get(pane_id).unwrap().ui_snapshot();
            assert_eq!(snap.coverage, Some(UpdateCoverage::Gapped));
            assert!(snap.analytics_status.is_paused());
        }
        assert_eq!(
            dash.panes.get(ladder_id).unwrap().ui_snapshot().depth_sync,
            DepthSyncStatus::ResyncingFromSnapshot
        );

        // Exiting replay restores previous Demo source.
        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }
    }

    #[test]
    fn replay_imported_midstream_gap_jsonl_file_visibly_stops_playback_at_gap() {
        use data::replay::GapReason;

        let dir = TempDirGuard::new("import_midstream_gap");
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let t0 = 1_700_000_040_000u64;

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder");
        let depth0 = Depth {
            bids: [(Price::from_f64(64_000.0), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
            asks: [(Price::from_f64(64_001.0), Qty::from_f64(2.0))]
                .into_iter()
                .collect(),
        };
        rec.record(NormalizedEvent::depth_snapshot(
            instrument,
            meta(ticker, t0 + 1_000, 1, None, UpdateCoverage::Snapshot),
            &depth0,
            Some(UnixMs::from_millis(t0 + 1_000)),
        ))
        .expect("depth0");
        rec.record(NormalizedEvent::trade(
            instrument,
            meta(ticker, t0 + 5_000, 2, Some(1), UpdateCoverage::Complete),
            Trade::native(
                UnixMs::from_millis(t0 + 5_000),
                false,
                Price::from_f64(64_001.0),
                Qty::from_f64(1.0),
            ),
            Some(UnixMs::from_millis(t0 + 5_000)),
        ))
        .expect("trade1");
        rec.record(NormalizedEvent::gap(
            GapMarker {
                segment_id: 1,
                instrument,
                from_sequence: Some(3),
                to_sequence: Some(5),
                from_availability_time: Some(UnixMs::from_millis(t0 + 5_000)),
                to_availability_time: Some(UnixMs::from_millis(t0 + 10_000)),
                reason: GapReason::SequenceGap {
                    expected: 3,
                    found: 5,
                },
            },
            units,
            UnixMs::from_millis(t0 + 10_000),
            UnixMs::from_millis(t0 + 10_000),
        ))
        .expect("gap");
        rec.record(NormalizedEvent::trade(
            instrument,
            meta(ticker, t0 + 20_000, 5, Some(2), UpdateCoverage::Complete),
            Trade::native(
                UnixMs::from_millis(t0 + 20_000),
                true,
                Price::from_f64(64_000.0),
                Qty::from_f64(1.5),
            ),
            Some(UnixMs::from_millis(t0 + 20_000)),
        ))
        .expect("trade2");
        let gap_jsonl = rec.finish_segment().to_jsonl().expect("gap jsonl");
        let gap_path = dir.write_file("midstream_gap.jsonl", gap_jsonl.as_bytes());

        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        let next_gen = dash.subscription_generation + 1;
        for pane_id in [chart_id, ladder_id, tape_id] {
            let kind = dash.panes.get(pane_id).unwrap().content.kind();
            dash.panes
                .get_mut(pane_id)
                .unwrap()
                .set_content_and_streams_for_source(
                    vec![ticker],
                    kind,
                    next_gen,
                    FeedSource::Paper,
                );
        }
        dash.focus = Some((main, chart_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            gap_path.display().to_string(),
        );

        // Plays cleanly through pre-gap events.
        let _ = dash.update(Message::ReplayPlay, &win, &ds, &resources);
        let _ = dash.update(Message::ReplayTick(5_001), &win, &ds, &resources);
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Complete
        );
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Playing));

        // Crossing gap visibly stops playback and pauses analytics.
        let _ = dash.update(Message::ReplayTick(5_000), &win, &ds, &resources);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Paused));
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::Gapped
        );
        assert!(dash.replay_session().active_failure().is_some());
        for pane_id in [chart_id, ladder_id, tape_id] {
            let snap = dash.panes.get(pane_id).unwrap().ui_snapshot();
            assert_eq!(snap.coverage, Some(UpdateCoverage::Gapped));
            assert!(snap.analytics_status.is_paused());
        }

        // Play resumes past the gap; it already paused once and has no second gap here.
        let _ = dash.update(Message::ReplayPlay, &win, &ds, &resources);
        assert_eq!(dash.replay_session().state(), Some(PlaybackState::Playing));
        let _ = dash.update(Message::ReplayTick(20_000), &win, &ds, &resources);
        assert_eq!(
            dash.replay_session().state(),
            Some(PlaybackState::Completed)
        );

        // Exiting restores Paper source.
        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Paper
            );
        }
    }

    #[test]
    fn replay_imported_bar_only_jsonl_file_keeps_depth_unavailable_and_restores_on_exit() {
        let dir = TempDirGuard::new("import_bar_only");
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let instrument = eth.instrument_id();
        let units = eth.tick_lot_units();
        let t0 = 1_700_000_100_000u64;

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("bar-only recorder");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M5,
            make_bar(eth, t0, 2_000.0, 2_010.0, 1_995.0, 2_005.0),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(t0 + 300_000)),
        ))
        .expect("bar1");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M5,
            make_bar(eth, t0 + 300_000, 2_005.0, 2_020.0, 2_002.0, 2_015.0),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(t0 + 600_000)),
        ))
        .expect("bar2");
        let bar_jsonl = rec.finish_segment().to_jsonl().expect("bar-only jsonl");
        let bar_path = dir.write_file("eth_m5_bar_only.jsonl", bar_jsonl.as_bytes());

        // Start from Demo (where ladder depth was previously synced) to ensure replay
        // clears depth and keeps it unavailable for BarOnly history.
        let mut dash = Dashboard::demo_with_anchor(t0);
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        dash.focus = Some((main, chart_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            bar_path.display().to_string(),
        );

        assert!(dash.replay_is_active());
        assert_eq!(
            dash.replay_session().completeness(),
            ReplayCompleteness::NotStarted
        );

        let _ = dash.update(Message::ReplayStep, &win, &ds, &resources);
        let _ = dash.update(Message::ReplayStep, &win, &ds, &resources);

        let chart_state = dash.panes.get(chart_id).unwrap();
        assert_eq!(chart_state.stream_pair(), Some(eth));
        assert_eq!(chart_state.basis(), Some(Basis::Time(Timeframe::M5)));
        let chart_snap = chart_state.ui_snapshot();
        assert_eq!(chart_snap.chart.as_ref().unwrap().bar_count, 2);
        assert_eq!(chart_snap.analytics_status, AnalyticsStatus::Active);

        let ladder_snap = dash.panes.get(ladder_id).unwrap().ui_snapshot();
        assert_eq!(ladder_snap.depth_sync, DepthSyncStatus::Uninit);
        let ladder = ladder_snap.ladder.as_ref().unwrap();
        assert!(ladder.bids.is_empty());
        assert!(ladder.asks.is_empty());
        assert!(!ladder.depth_synced);
        assert!(ladder.analytics_paused);
        assert_eq!(
            dash.replay_session()
                .snapshot()
                .unwrap()
                .depth_reconstruction,
            DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::BarOnlyHistory,
            }
        );

        let _ = dash.replay_drawer_content();

        // Exiting replay restores Demo source and demo ticker.
        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        for pane_id in [chart_id, ladder_id, tape_id] {
            let st = dash.panes.get(pane_id).unwrap();
            assert_eq!(st.feed_source(), FeedSource::Demo);
            assert_eq!(st.stream_pair(), Some(super::super::demo::demo_ticker()));
        }
    }

    #[test]
    fn replay_import_rejects_stale_completion_after_exit_and_drawer_close() {
        let dir = TempDirGuard::new("import_stale");
        let ticker = test_ticker();
        let (seg1, _) = build_full_depth_jsonl_segments(ticker);
        let seg1_path = dir.write_file("seg1.jsonl", seg1.as_bytes());

        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        dash.focus = Some((main, chart_id));

        // 1. Exit replay while import is in flight -> stale completion must be rejected.
        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(
            Message::ReplayImportPathChanged(seg1_path.display().to_string()),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        let req1 = dash
            .replay_session()
            .pending_import_id()
            .expect("req1 pending");

        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_session().is_importing());

        let result1 = run_async_import(vec![seg1_path.clone()]);
        let _ = dash.update(
            Message::ReplayImportCompleted {
                request_id: req1,
                result: result1,
            },
            &win,
            &ds,
            &resources,
        );
        assert!(!dash.replay_is_active());
        assert!(dash.replay_session().error.is_none());
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }

        // 2. Closing Replay drawer while import is in flight -> stale completion rejected.
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        let req2 = dash
            .replay_session()
            .pending_import_id()
            .expect("req2 pending");
        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        assert_eq!(dash.drawer_open_kind(), None);

        let result2 = run_async_import(vec![seg1_path.clone()]);
        let _ = dash.update(
            Message::ReplayImportCompleted {
                request_id: req2,
                result: result2,
            },
            &win,
            &ds,
            &resources,
        );
        assert!(!dash.replay_is_active());
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }

        // 3. Superseded import request -> older request_id rejected, newer applied.
        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        let old_req = dash
            .replay_session()
            .pending_import_id()
            .expect("old_req pending");
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        let new_req = dash
            .replay_session()
            .pending_import_id()
            .expect("new_req pending");
        assert_ne!(old_req, new_req);

        let result_old = run_async_import(vec![seg1_path.clone()]);
        let _ = dash.update(
            Message::ReplayImportCompleted {
                request_id: old_req,
                result: result_old,
            },
            &win,
            &ds,
            &resources,
        );
        assert!(!dash.replay_is_active());
        assert_eq!(dash.replay_session().pending_import_id(), Some(new_req));

        let result_new = run_async_import(vec![seg1_path]);
        let _ = dash.update(
            Message::ReplayImportCompleted {
                request_id: new_req,
                result: result_new,
            },
            &win,
            &ds,
            &resources,
        );
        assert!(dash.replay_is_active());
    }

    #[test]
    fn replay_import_negative_cases_surface_explicit_errors_without_overwriting_panes() {
        let dir = TempDirGuard::new("import_negatives");
        let mut dash = Dashboard::orderflow();
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        let gen_init = dash.subscription_generation + 1;
        dash.panes
            .get_mut(chart_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![eth],
                ContentKind::CandlestickChart,
                gen_init,
                FeedSource::Paper,
            );
        dash.panes
            .get_mut(tape_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![eth],
                ContentKind::TimeAndSales,
                gen_init,
                FeedSource::Live { connected: false },
            );
        dash.focus = Some((main, chart_id));

        let assert_panes_untouched = |dash: &Dashboard| {
            assert!(!dash.replay_is_active());
            assert_eq!(
                dash.panes.get(chart_id).unwrap().feed_source(),
                FeedSource::Paper
            );
            assert_eq!(dash.panes.get(chart_id).unwrap().stream_pair(), Some(eth));
            assert_eq!(
                dash.panes.get(ladder_id).unwrap().feed_source(),
                FeedSource::None
            );
            assert_eq!(
                dash.panes.get(tape_id).unwrap().feed_source(),
                FeedSource::Live { connected: false }
            );
        };

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );

        // 1. Empty / whitespace path.
        let _ = dash.update(
            Message::ReplayImportPathChanged("   ".to_string()),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        assert!(dash.replay_session().pending_import_id().is_none());
        assert!(dash.replay_session().error.is_some());
        assert_panes_untouched(&dash);

        // 2. Unterminated quote.
        let _ = dash.update(
            Message::ReplayImportPathChanged("\"/tmp/unclosed.jsonl".to_string()),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("quote"))
        );
        assert_panes_untouched(&dash);

        // 3. Missing file.
        let missing = dir.path.join("does_not_exist.jsonl");
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            missing.display().to_string(),
        );
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Failed to open replay file"))
        );
        assert_panes_untouched(&dash);

        // 4. Directory path instead of regular file.
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            dir.path.display().to_string(),
        );
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("not a regular file"))
        );
        assert_panes_untouched(&dash);

        // 5. Corrupt / headerless / non-UTF-8 files (never fabricate fallback instrument).
        let garbage = dir.write_file("garbage.jsonl", b"not json at all\n");
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            garbage.display().to_string(),
        );
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Replay import failed"))
        );
        assert_panes_untouched(&dash);

        let non_utf8 = dir.write_file("bad_utf8.jsonl", &[0xff, 0xfe, 0xfd]);
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            non_utf8.display().to_string(),
        );
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("UTF-8"))
        );
        assert_panes_untouched(&dash);

        // 6. Too many files bound.
        let too_many = (0..=MAX_REPLAY_IMPORT_FILES)
            .map(|i| format!("/tmp/seg_{i}.jsonl"))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = dash.update(
            Message::ReplayImportPathChanged(too_many),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayImportSubmit, &win, &ds, &resources);
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Too many replay segment files"))
        );
        assert_panes_untouched(&dash);

        // 7. Bounded byte limit enforcement.
        let btc = test_ticker();
        let (btc_seg1, _) = build_full_depth_jsonl_segments(btc);
        let btc_path = dir.write_file("btc_seg1.jsonl", btc_seg1.as_bytes());
        let byte_limit_err = import_jsonl_files_blocking_with_limits(
            std::slice::from_ref(&btc_path),
            MAX_REPLAY_IMPORT_FILES,
            64,
            128,
        )
        .expect_err("byte cap must reject oversized file");
        assert!(byte_limit_err.contains("exceeds maximum"));

        // 8. Mixed instruments across imported files.
        let mut eth_rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            eth.instrument_id(),
            HistoryKind::BarOnly,
        ))
        .expect("eth rec");
        eth_rec
            .record(NormalizedEvent::completed_bar(
                eth.instrument_id(),
                eth.tick_lot_units(),
                Timeframe::M1,
                make_bar(eth, 1_700_000_040_000, 2_000.0, 2_002.0, 1_999.0, 2_001.0),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(1_700_000_100_000)),
            ))
            .expect("eth bar");
        let eth_path = dir.write_file(
            "eth_seg1.jsonl",
            eth_rec.finish_segment().to_jsonl().unwrap().as_bytes(),
        );
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            format!("{}, {}", btc_path.display(), eth_path.display()),
        );
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("multiple instruments"))
        );
        assert_panes_untouched(&dash);

        // 9. Failed import while an active replay session is running keeps active session intact.
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            btc_path.display().to_string(),
        );
        assert!(dash.replay_is_active());
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            missing.display().to_string(),
        );
        assert!(dash.replay_is_active());
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Failed to open replay file"))
        );
        assert_eq!(
            dash.panes.get(chart_id).unwrap().feed_source(),
            FeedSource::Replay
        );
        assert_eq!(dash.panes.get(chart_id).unwrap().stream_pair(), Some(btc));
    }

    #[test]
    fn replay_rejects_scanner_alone_and_empty_groups_without_redirect_or_mutation() {
        let dir = TempDirGuard::new("scope_scanner_alone");
        let btc = test_ticker();
        let (seg1, _) = build_full_depth_jsonl_segments(btc);
        let seg1_path = dir.write_file("btc_seg1.jsonl", seg1.as_bytes());
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();

        // 1. Dashboard with only an unlinked scanner pane cannot start replay or playback.
        let mut scanner_only_dash = Dashboard::from_config(
            iced::widget::pane_grid::Configuration::Pane(pane::State::from_config(
                pane::Content::Scanner(None),
                Vec::new(),
                data::layout::pane::Settings::default(),
                None,
                FeedSource::Demo,
            )),
            Vec::new(),
            data::chart::kline::ChartSettings::default(),
        );
        let main_only = window::Id::unique();
        let win_only = crate::window::Window::new(main_only);
        let only_scanner_id = *scanner_only_dash.panes.iter().next().unwrap().0;
        let gen_only = scanner_only_dash.subscription_generation + 1;
        scanner_only_dash
            .panes
            .get_mut(only_scanner_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![eth],
                ContentKind::Scanner,
                gen_only,
                FeedSource::Demo,
            );
        scanner_only_dash.focus = Some((main_only, only_scanner_id));

        let _ = scanner_only_dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win_only,
            &ds,
            &resources,
        );
        let _ =
            scanner_only_dash.update(Message::ReplayLoadDemoFixture, &win_only, &ds, &resources);
        assert!(!scanner_only_dash.replay_is_active());
        assert!(
            scanner_only_dash
                .replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Scanner") && e.contains("not replay-applicable"))
        );
        let scanner_state = scanner_only_dash.panes.get(only_scanner_id).unwrap();
        assert_eq!(scanner_state.feed_source(), FeedSource::Demo);
        assert_eq!(scanner_state.stream_pair(), Some(eth));

        // Direct API and drawer JSONL import also reject without starting playback.
        assert!(
            scanner_only_dash
                .load_demo_replay_fixture(main_only)
                .is_err()
        );
        run_drawer_import(
            &mut scanner_only_dash,
            main_only,
            &ds,
            &resources,
            seg1_path.display().to_string(),
        );
        assert!(!scanner_only_dash.replay_is_active());
        assert!(scanner_only_dash.replay_session().error.is_some());
        let _ = scanner_only_dash.update(Message::ReplayPlay, &win_only, &ds, &resources);
        let _ = scanner_only_dash.update(Message::ReplayStep, &win_only, &ds, &resources);
        let _ = scanner_only_dash.update(Message::ReplayTick(5_000), &win_only, &ds, &resources);
        assert!(!scanner_only_dash.replay_is_active());
        assert_eq!(
            scanner_only_dash
                .panes
                .get(only_scanner_id)
                .unwrap()
                .feed_source(),
            FeedSource::Demo
        );

        // 2. Unlinked scanner OR empty link group never redirects to an unrelated eligible group,
        // and preserves both pane sources and any already-active replay session.
        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let main = window::Id::unique();
        let win = crate::window::Window::new(main);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        let scanner_id = dash
            .panes
            .iter()
            .find(|(_, state)| state.content.kind() == ContentKind::Scanner)
            .map(|(id, _)| *id)
            .expect("demo preset scanner pane");

        // Unlink scanner (`link_group = None`) on Paper/ETHUSDT while LinkGroup::A holds Demo panes.
        let gen_init = dash.subscription_generation + 1;
        dash.panes.get_mut(scanner_id).unwrap().link_group = None;
        dash.panes
            .get_mut(scanner_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![eth],
                ContentKind::Scanner,
                gen_init,
                FeedSource::Paper,
            );
        dash.focus = Some((main, scanner_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayLoadDemoFixture, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Scanner"))
        );
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }
        assert_eq!(
            dash.panes.get(scanner_id).unwrap().feed_source(),
            FeedSource::Paper
        );
        assert_eq!(dash.panes.get(scanner_id).unwrap().stream_pair(), Some(eth));

        // Put scanner into LinkGroup::B (group with no eligible panes) -> still rejects without
        // redirecting to LinkGroup::A.
        dash.panes.get_mut(scanner_id).unwrap().link_group = Some(LinkGroup::B);
        run_drawer_import(
            &mut dash,
            main,
            &ds,
            &resources,
            seg1_path.display().to_string(),
        );
        assert!(!dash.replay_is_active());
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("link group 2") && e.contains("no eligible"))
        );
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }
        assert_eq!(
            dash.panes.get(scanner_id).unwrap().feed_source(),
            FeedSource::Paper
        );

        // Start a valid replay session on LinkGroup::A, step once, then attempt load while focused
        // on LinkGroup::B scanner -> error is surfaced and active LinkGroup::A session stays intact.
        dash.focus = Some((main, chart_id));
        let _ = dash.update(Message::ReplayLoadDemoFixture, &win, &ds, &resources);
        assert!(dash.replay_is_active());
        let _ = dash.update(Message::ReplayStep, &win, &ds, &resources);
        let active_clock = dash.replay_session().clock();

        dash.focus = Some((main, scanner_id));
        let _ = dash.update(Message::ReplayLoadDemoFixture, &win, &ds, &resources);
        assert!(dash.replay_is_active());
        assert_eq!(dash.replay_session().clock(), active_clock);
        assert_eq!(dash.replay_session().link_group(), Some(LinkGroup::A));
        assert!(
            dash.replay_session()
                .error
                .as_deref()
                .is_some_and(|e| e.contains("link group 2"))
        );
        for pane_id in [chart_id, ladder_id, tape_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Replay
            );
        }
        assert_eq!(
            dash.panes.get(scanner_id).unwrap().feed_source(),
            FeedSource::Paper
        );
    }

    #[test]
    fn replay_focused_linked_scanner_drives_eligible_group_and_retains_scanner() {
        let dir = TempDirGuard::new("scope_linked_scanner");
        let btc = test_ticker();
        let (seg1, seg2) = build_full_depth_jsonl_segments(btc);
        let seg_paths = format!(
            "{}, {}",
            dir.write_file("seg1.jsonl", seg1.as_bytes()).display(),
            dir.write_file("seg2.jsonl", seg2.as_bytes()).display()
        );
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let t0 = 1_700_000_040_000u64;

        let mut dash = Dashboard::demo_with_anchor(t0);
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        let scanner_id = dash
            .panes
            .iter()
            .find(|(_, state)| state.content.kind() == ContentKind::Scanner)
            .map(|(id, _)| *id)
            .expect("demo preset scanner pane");

        // Isolate tape into LinkGroup::B on Paper/ETHUSDT; keep chart, ladder, and scanner in LinkGroup::A.
        let gen_init = dash.subscription_generation + 1;
        dash.panes.get_mut(tape_id).unwrap().link_group = Some(LinkGroup::B);
        dash.panes
            .get_mut(tape_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![eth],
                ContentKind::TimeAndSales,
                gen_init,
                FeedSource::Paper,
            );

        // Focus the linked scanner pane itself!
        assert_eq!(
            dash.panes.get(scanner_id).unwrap().link_group,
            Some(LinkGroup::A)
        );
        dash.focus = Some((main, scanner_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        run_drawer_import(&mut dash, main, &ds, &resources, seg_paths);

        assert!(dash.replay_is_active());
        assert!(dash.replay_session().error.is_none());
        assert_eq!(dash.replay_session().link_group(), Some(LinkGroup::A));

        // Linked eligible panes (chart + ladder) are driven by Replay; scanner stays Demo;
        // unrelated LinkGroup::B tape stays Paper.
        for pane_id in [chart_id, ladder_id] {
            let st = dash.panes.get(pane_id).unwrap();
            assert_eq!(st.feed_source(), FeedSource::Replay);
            assert!(dash.replay_is_active_for_pane(st));
            assert_eq!(st.stream_pair(), Some(btc));
        }
        let scanner_state = dash.panes.get(scanner_id).unwrap();
        assert!(!dash.replay_is_active_for_pane(scanner_state));
        assert_eq!(scanner_state.feed_source(), FeedSource::Demo);
        assert_eq!(
            scanner_state.stream_pair(),
            Some(super::super::demo::demo_ticker())
        );
        assert_eq!(
            dash.status_row_summary(main).source,
            FeedSource::Demo.status_label()
        );

        let unrelated_tape = dash.panes.get(tape_id).unwrap();
        assert!(!dash.replay_is_active_for_pane(unrelated_tape));
        assert_eq!(unrelated_tape.feed_source(), FeedSource::Paper);
        assert_eq!(unrelated_tape.stream_pair(), Some(eth));

        // Playback advances linked chart & ladder while leaving scanner & LinkGroup::B untouched.
        let _ = dash.update(Message::ReplayPlay, &win, &ds, &resources);
        let _ = dash.update(Message::ReplayTick(64_001), &win, &ds, &resources);
        assert_eq!(
            dash.replay_session().clock(),
            Some(UnixMs::from_millis(t0 + 65_000))
        );
        assert_eq!(
            dash.panes
                .get(chart_id)
                .unwrap()
                .ui_snapshot()
                .chart
                .as_ref()
                .unwrap()
                .bar_count,
            1
        );
        assert!(
            dash.panes
                .get(ladder_id)
                .unwrap()
                .ui_snapshot()
                .ladder
                .as_ref()
                .unwrap()
                .depth_synced
        );
        assert_eq!(
            dash.panes.get(scanner_id).unwrap().feed_source(),
            FeedSource::Demo
        );
        assert_eq!(
            dash.panes.get(tape_id).unwrap().feed_source(),
            FeedSource::Paper
        );

        // Exiting replay restores LinkGroup::A eligible panes to Demo and leaves scanner/tape intact.
        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        for pane_id in [chart_id, ladder_id, scanner_id] {
            let st = dash.panes.get(pane_id).unwrap();
            assert_eq!(st.feed_source(), FeedSource::Demo);
            assert_eq!(st.stream_pair(), Some(super::super::demo::demo_ticker()));
        }
        assert_eq!(
            dash.panes.get(tape_id).unwrap().feed_source(),
            FeedSource::Paper
        );
    }

    #[test]
    fn replay_ordinary_unlinked_and_linked_targets_through_dashboard() {
        let mut dash = Dashboard::demo_with_anchor(1_700_000_040_000);
        let main = window::Id::unique();
        let ds = test_data_sources();
        let resources = crate::layout::SharedChartResources::default();
        let win = crate::window::Window::new(main);
        let eth = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        );
        let (chart_id, ladder_id, tape_id) = panes_by_kind(&dash);
        let scanner_id = dash
            .panes
            .iter()
            .find(|(_, state)| state.content.kind() == ContentKind::Scanner)
            .map(|(id, _)| *id)
            .expect("demo preset scanner pane");

        // 1. Ordinary unlinked target: unlinked chart on Paper/ETHUSDT; ladder & tape stay in
        // LinkGroup::A on Demo; scanner in LinkGroup::B on Demo.
        let gen_init = dash.subscription_generation + 1;
        dash.panes.get_mut(chart_id).unwrap().link_group = None;
        dash.panes
            .get_mut(chart_id)
            .unwrap()
            .set_content_and_streams_for_source(
                vec![eth],
                ContentKind::CandlestickChart,
                gen_init,
                FeedSource::Paper,
            );
        dash.panes.get_mut(scanner_id).unwrap().link_group = Some(LinkGroup::B);
        dash.focus = Some((main, chart_id));

        let _ = dash.update(
            Message::ToggleDrawer(DrawerKind::Replay),
            &win,
            &ds,
            &resources,
        );
        let _ = dash.update(Message::ReplayLoadDemoFixture, &win, &ds, &resources);
        assert!(dash.replay_is_active());
        assert_eq!(dash.replay_session().link_group(), None);
        assert!(dash.replay_is_active_for_pane(dash.panes.get(chart_id).unwrap()));
        assert_eq!(dash.status_row_summary(main).source, "REPLAY");

        for other_id in [ladder_id, tape_id, scanner_id] {
            let st = dash.panes.get(other_id).unwrap();
            assert!(!dash.replay_is_active_for_pane(st));
            assert_eq!(st.feed_source(), FeedSource::Demo);
        }

        let _ = dash.update(Message::ReplayPlay, &win, &ds, &resources);
        let _ = dash.update(Message::ReplayTick(5_000), &win, &ds, &resources);
        assert_eq!(
            dash.panes
                .get(chart_id)
                .unwrap()
                .ui_snapshot()
                .chart
                .as_ref()
                .unwrap()
                .bar_count,
            1
        );
        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        assert_eq!(
            dash.panes.get(chart_id).unwrap().feed_source(),
            FeedSource::Paper
        );
        assert_eq!(dash.panes.get(chart_id).unwrap().stream_pair(), Some(eth));

        // 2. Ordinary linked target: focus LinkGroup::A ladder -> drives ladder + tape, leaves
        // unlinked chart (Paper) and LinkGroup::B scanner (Demo) untouched.
        dash.focus = Some((main, ladder_id));
        let _ = dash.update(Message::ReplayLoadDemoFixture, &win, &ds, &resources);
        assert!(dash.replay_is_active());
        assert_eq!(dash.replay_session().link_group(), Some(LinkGroup::A));
        for pane_id in [ladder_id, tape_id] {
            assert!(dash.replay_is_active_for_pane(dash.panes.get(pane_id).unwrap()));
        }
        assert!(!dash.replay_is_active_for_pane(dash.panes.get(chart_id).unwrap()));
        assert_eq!(
            dash.panes.get(chart_id).unwrap().feed_source(),
            FeedSource::Paper
        );
        assert!(!dash.replay_is_active_for_pane(dash.panes.get(scanner_id).unwrap()));
        assert_eq!(
            dash.panes.get(scanner_id).unwrap().feed_source(),
            FeedSource::Demo
        );

        let _ = dash.update(Message::ReplayExit, &win, &ds, &resources);
        assert!(!dash.replay_is_active());
        for pane_id in [ladder_id, tape_id, scanner_id] {
            assert_eq!(
                dash.panes.get(pane_id).unwrap().feed_source(),
                FeedSource::Demo
            );
        }
        assert_eq!(
            dash.panes.get(chart_id).unwrap().feed_source(),
            FeedSource::Paper
        );
    }
}
