//! Live market recorder producing schema-v1 replay segments.
//!
//! [`Recorder`] is the handle held by the UI; [`RecorderCore`] is the
//! synchronous part owned by the writer thread. Nothing in here may affect the
//! application: `submit` never blocks, and every failure ends up in
//! [`RecorderStats`].
//!
//! Each instrument gets its own stream of segment files. A segment is named
//! `*.jsonl.partial` while open and renamed to `*.jsonl` once its footer is
//! written and synced.

use crate::replay::{
    GapMarker, GapReason, HistoryKind, NormalizedEvent, NormalizedEventPayload,
    REPLAY_SCHEMA_VERSION, RecordedEvent, ReplayDepthLevel, ReplaySegment, SegmentFooter,
    SegmentHeader,
};
use exchange::{
    InstrumentId, Kline, PushFrequency, TickLotUnits, Timeframe, UnixMs, UpdateCoverage,
    UpdateMeta,
    adapter::{Event, MarketKind, StreamKind, StreamTicksize},
    depth::Depth,
    unit::{Price, Qty, qty::volume_size_unit},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const FILE_PREFIX: &str = "rec-";
const SEALED_SUFFIX: &str = ".jsonl";
const PARTIAL_SUFFIX: &str = ".jsonl.partial";
const CORRUPT_SUFFIX: &str = ".jsonl.corrupt";
/// Scratch file while a leftover partial is sealed.
const TEMP_SUFFIX: &str = ".jsonl.tmp";
/// Sidecar written beside a recording (see `replay::bookmark_path`).
const BOOKMARK_SUFFIX: &str = ".jsonl.bookmarks.json";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const RETENTION_INTERVAL_MS: u64 = 10 * 60 * 1000;
const MAX_RECOVERY_ATTEMPTS: u32 = 3;

/// Distinguishes files and segments opened by this process.
static FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Limits on what the recorder keeps on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionLimits {
    pub max_total_bytes: u64,
    pub max_age_ms: u64,
}

impl Default for RetentionLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: 20 * 1024 * 1024 * 1024,
            max_age_ms: 30 * DAY_MS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecorderConfig {
    pub dir: PathBuf,
    pub retention: RetentionLimits,
    pub max_segment_bytes: u64,
    pub max_segment_age_ms: u64,
    pub max_segment_events: usize,
    /// A full book is written at least this often.
    pub checkpoint_interval_ms: u64,
    pub flush_interval_ms: u64,
    pub queue_capacity: usize,
    /// A pinned depth stream silent for this long may be replaced by another.
    pub quiet_release_ms: u64,
    /// A pinned depth stream silent for this long is treated as lost data.
    pub silence_gap_ms: u64,
    /// How long after its close a bar with no successor is taken as final.
    pub bar_grace_ms: u64,
    pub backoff_ms: u64,
}

impl RecorderConfig {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            retention: RetentionLimits::default(),
            max_segment_bytes: 32 * 1024 * 1024,
            max_segment_age_ms: 60 * 60 * 1000,
            max_segment_events: 200_000,
            checkpoint_interval_ms: 60_000,
            flush_interval_ms: 1_000,
            queue_capacity: 4_096,
            quiet_release_ms: 5_000,
            silence_gap_ms: 30_000,
            bar_grace_ms: 10_000,
            backoff_ms: 5_000,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RecorderState {
    /// Running, nothing open yet.
    #[default]
    Idle,
    Recording,
    /// An I/O error occurred; waiting before retrying.
    BackingOff,
    Stopped,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecorderStats {
    pub state: RecorderState,
    pub events_written: u64,
    pub bytes_written: u64,
    /// Events lost because the queue was full.
    pub dropped: u64,
    /// Events that could not be written (invalid, or during an I/O backoff).
    pub rejected: u64,
    /// Depth updates from a second stream of an already recorded instrument.
    pub skipped_streams: u64,
    pub gaps: u64,
    pub io_errors: u64,
    pub last_error: Option<String>,
    pub open_instruments: usize,
    pub segments_sealed: u64,
}

struct OpenSegment {
    file: BufWriter<File>,
    path: PathBuf,
    header: SegmentHeader,
    /// One per event; all that is needed to compute the footer.
    checksums: Vec<u64>,
    min_availability: Option<UnixMs>,
    max_availability: Option<UnixMs>,
    bytes: u64,
    opened_at: UnixMs,
}

struct DepthPin {
    stream: StreamKind,
    rank: (u64, u64),
    last_seen: UnixMs,
    /// Set once the silence has been recorded as a gap, so it is recorded once.
    silence_reported: bool,
}

struct LastBook {
    /// A private copy, so the adapter's `Arc` is never kept alive (which would
    /// force it to deep-copy the book on its next update).
    depth: Depth,
    generation: u64,
    snapshot_at: UnixMs,
    /// `prev_source_sequence` of the first skipped empty update, if any.
    skipped_prev: Option<Option<u64>>,
}

struct PendingBar {
    kline: Kline,
    meta: UpdateMeta,
    updated_at: UnixMs,
    completed: bool,
}

struct FailedSegment {
    path: PathBuf,
    first_sequence: u64,
    last_sequence: u64,
    attempts: u32,
}

struct Instrument {
    units: TickLotUnits,
    segment: Option<OpenSegment>,
    failed: Option<FailedSegment>,
    next_sequence: u64,
    last_availability: UnixMs,
    last_exchange: UnixMs,
    /// Largest exchange times at `last_availability`: of all events, and of the
    /// order-sensitive ones. See [`Instrument::availability_for`].
    tie_all: UnixMs,
    tie_sensitive: UnixMs,
    pin: Option<DepthPin>,
    book: Option<LastBook>,
    /// Coverage of the latest depth update received, before any conversion.
    last_depth_coverage: Option<UpdateCoverage>,
    /// Generation of the latest non-empty trade batch.
    trade_generation: Option<u64>,
    bars: BTreeMap<Timeframe, PendingBar>,
    pending_gap: Option<GapReason>,
    last_was_gap: bool,
    backoff_until: UnixMs,
}

impl Instrument {
    fn new(units: TickLotUnits) -> Self {
        Self {
            units,
            segment: None,
            failed: None,
            next_sequence: 1,
            last_availability: UnixMs::ZERO,
            last_exchange: UnixMs::ZERO,
            tie_all: UnixMs::ZERO,
            tie_sensitive: UnixMs::ZERO,
            pin: None,
            book: None,
            last_depth_coverage: None,
            trade_generation: None,
            bars: BTreeMap::new(),
            pending_gap: None,
            last_was_gap: false,
            backoff_until: UnixMs::ZERO,
        }
    }

    fn has_history(&self) -> bool {
        self.next_sequence > 1 || self.failed.is_some()
    }

    /// Monotonic availability time, never before `exchange`.
    ///
    /// Replay orders events by `(availability_time, exchange_time, sequence)`.
    /// Depth updates and gaps must keep their written order relative to
    /// everything else, so when a tie on availability would sort them the other
    /// way round the later event is moved on by one millisecond.
    fn availability_for(&self, desired: UnixMs, exchange: UnixMs, sensitive: bool) -> UnixMs {
        let time = desired.max(exchange).max(self.last_availability);
        let floor = if sensitive {
            self.tie_all
        } else {
            self.tie_sensitive
        };
        if time == self.last_availability && exchange < floor {
            time.saturating_add(1)
        } else {
            time
        }
    }

    fn note_written(&mut self, availability: UnixMs, exchange: UnixMs, sensitive: bool) {
        if availability != self.last_availability {
            self.tie_all = UnixMs::ZERO;
            self.tie_sensitive = UnixMs::ZERO;
        }
        self.last_availability = availability;
        self.last_exchange = exchange;
        self.tie_all = self.tie_all.max(exchange);
        if sensitive {
            self.tie_sensitive = self.tie_sensitive.max(exchange);
        }
    }
}

/// Lower is finer.
fn depth_rank(stream: &StreamKind) -> (u64, u64) {
    let Some((_, aggregation, push)) = stream.as_depth_stream() else {
        return (u64::MAX, u64::MAX);
    };
    let aggregation = match aggregation {
        StreamTicksize::Client => 0,
        StreamTicksize::ServerSide(multiplier) => u64::from(multiplier.0),
    };
    let push = match push {
        PushFrequency::ServerDefault => 0,
        PushFrequency::Custom(timeframe) => timeframe.to_milliseconds(),
    };
    (aggregation, push)
}

/// Levels that turn `old` into `new`; removed levels have zero quantity.
fn diff_levels(old: &BTreeMap<Price, Qty>, new: &BTreeMap<Price, Qty>) -> Vec<ReplayDepthLevel> {
    let mut changes = Vec::new();
    let mut old_levels = old.iter().peekable();
    for (&price, &qty) in new {
        while let Some(&(&old_price, _)) = old_levels.peek()
            && old_price < price
        {
            changes.push(ReplayDepthLevel::new(old_price, Qty::ZERO));
            old_levels.next();
        }
        let previous = old_levels.next_if(|&(&p, _)| p == price).map(|(_, &q)| q);
        // A zero quantity is how a delta says "removed".
        if previous != Some(qty) && !(previous.is_none() && qty.is_zero()) {
            changes.push(ReplayDepthLevel::new(price, qty));
        }
    }
    changes.extend(old_levels.map(|(&p, _)| ReplayDepthLevel::new(p, Qty::ZERO)));
    changes
}

fn apply_levels(book: &mut BTreeMap<Price, Qty>, changes: &[ReplayDepthLevel]) {
    for level in changes {
        if level.qty.is_zero() {
            book.remove(&level.price);
        } else {
            book.insert(level.price, level.qty);
        }
    }
}

fn levels(book: &BTreeMap<Price, Qty>) -> Vec<ReplayDepthLevel> {
    book.iter()
        .filter(|(_, qty)| !qty.is_zero())
        .map(|(&price, &qty)| ReplayDepthLevel::new(price, qty))
        .collect()
}

fn file_stem(instrument: InstrumentId, now: UnixMs, counter: u64) -> String {
    let name: String = instrument
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(80)
        .collect();
    format!(
        "{FILE_PREFIX}{:015}-{}-{counter:05}-{name}",
        now.as_u64(),
        std::process::id()
    )
}

/// Start time encoded in a recorder file name, or `None` for foreign files.
fn parse_start(name: &str, suffix: &str) -> Option<u64> {
    let stem = name.strip_prefix(FILE_PREFIX)?.strip_suffix(suffix)?;
    let mut parts = stem.splitn(4, '-');
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let start = parts.next().filter(|s| s.len() >= 15 && digits(s))?;
    parts.next().filter(|s| digits(s))?;
    parts.next().filter(|s| digits(s))?;
    parts.next()?;
    start.parse().ok()
}

fn with_suffix(partial: &Path, suffix: &str) -> PathBuf {
    let name = partial
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let stem = name.strip_suffix(PARTIAL_SUFFIX).unwrap_or(name);
    partial.with_file_name(format!("{stem}{suffix}"))
}

enum Recovery {
    Sealed(SegmentFooter),
    /// Nothing usable; the file was kept under a `.corrupt` name.
    Corrupt,
    /// Owned by a running recorder, or not yet initialised.
    Busy,
}

/// Turn a leftover partial file into a sealed segment with an explicit gap.
fn recover_partial(path: &Path, now: UnixMs) -> io::Result<Recovery> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(Recovery::Busy),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        // Another instance may have just created it and not locked it yet.
        let age = file.metadata()?.modified()?.elapsed().unwrap_or_default();
        if age < Duration::from_secs(60) && now != UnixMs::ZERO {
            return Ok(Recovery::Busy);
        }
    }

    let text = String::from_utf8_lossy(&bytes);
    let segment =
        ReplaySegment::recover_unsealed(&text).map_err(|e| io::Error::other(e.to_string()))?;
    let Some(segment) = segment else {
        fs::rename(path, with_suffix(path, CORRUPT_SUFFIX))?;
        return Ok(Recovery::Corrupt);
    };

    let temporary = with_suffix(path, TEMP_SUFFIX);
    if let Err(error) = write_sealed(&segment, &temporary, &with_suffix(path, SEALED_SUFFIX)) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    fs::remove_file(path)?;
    Ok(Recovery::Sealed(segment.footer))
}

fn write_sealed(segment: &ReplaySegment, temporary: &Path, sealed: &Path) -> io::Result<()> {
    let mut output = BufWriter::new(File::create(temporary)?);
    segment
        .write_jsonl(&mut output)
        .map_err(|e| io::Error::other(e.to_string()))?;
    output.flush()?;
    output.get_ref().sync_all()?;
    drop(output);
    fs::rename(temporary, sealed)
}

/// The synchronous recorder. Time is passed in, so behaviour is reproducible.
pub struct RecorderCore {
    config: RecorderConfig,
    instruments: BTreeMap<InstrumentId, Instrument>,
    stats: RecorderStats,
    retention_checked_at: UnixMs,
}

impl RecorderCore {
    /// Create the directory, recover leftover partial files and apply
    /// retention. Failures are recorded in the stats, not returned.
    pub fn new(config: RecorderConfig, now: UnixMs) -> Self {
        let mut core = Self {
            config,
            instruments: BTreeMap::new(),
            stats: RecorderStats::default(),
            retention_checked_at: now,
        };
        if let Err(error) = fs::create_dir_all(&core.config.dir) {
            core.io_error(format!("cannot create recording folder: {error}"));
        } else {
            core.recover_leftovers(now);
            core.apply_retention(now);
        }
        core
    }

    pub fn stats(&self) -> RecorderStats {
        let mut stats = self.stats.clone();
        let mut open = 0;
        let mut backing_off = false;
        for instrument in self.instruments.values() {
            open += usize::from(instrument.segment.is_some());
            backing_off |= instrument.backoff_until != UnixMs::ZERO;
        }
        stats.open_instruments = open;
        stats.state = if backing_off {
            RecorderState::BackingOff
        } else if open > 0 {
            RecorderState::Recording
        } else {
            RecorderState::Idle
        };
        stats
    }

    pub fn handle_event(&mut self, event: &Event, now: UnixMs) {
        match event {
            Event::Connected(_) => {}
            Event::Disconnected(streams, _) => self.disconnected(streams, now),
            Event::DepthReceived(stream, _, depth, meta) => {
                self.depth(*stream, depth, *meta, now);
            }
            Event::TradesReceived(stream, _, trades, meta) => {
                let id = self.instrument(*stream, meta.units);
                let mut gap = meta.coverage == UpdateCoverage::Gapped;
                if !trades.is_empty()
                    && let Some(instrument) = self.instruments.get_mut(&id)
                {
                    gap |= instrument
                        .trade_generation
                        .replace(meta.generation)
                        .is_some_and(|previous| previous != meta.generation);
                }
                if gap {
                    self.mark_gap(id, GapReason::UpstreamCoverageGap, now);
                }
                for trade in trades {
                    if !self.prepare(id, now) {
                        self.stats.rejected += 1;
                        continue;
                    }
                    let mut event = NormalizedEvent::trade(id, *meta, *trade, None);
                    self.write(id, &mut event, false, now);
                }
            }
            Event::KlineReceived(stream, kline, meta) => {
                if let Some((_, timeframe)) = stream.as_kline_stream() {
                    let id = self.instrument(*stream, meta.units);
                    self.kline(id, timeframe, *kline, *meta, now);
                }
            }
        }
    }

    /// Events were lost before reaching the core; every recording gets a gap.
    pub fn record_drop(&mut self, count: u64, now: UnixMs) {
        if count == 0 {
            return;
        }
        let ids: Vec<InstrumentId> = self.instruments.keys().copied().collect();
        for id in ids {
            if let Some(instrument) = self.instruments.get_mut(&id) {
                // A dropped update may have been a bar's last one.
                instrument.bars.clear();
            }
            let reason = GapReason::OrderingViolation {
                detail: format!("recorder queue full: {count} events dropped"),
            };
            self.mark_gap(id, reason, now);
        }
    }

    /// Periodic work: complete idle bars, rotate by age, flush, retention.
    pub fn tick(&mut self, now: UnixMs) {
        let ids: Vec<InstrumentId> = self.instruments.keys().copied().collect();
        for id in ids {
            self.silent_depth(id, now);
            self.complete_idle_bars(id, now);
            let Some(instrument) = self.instruments.get_mut(&id) else {
                continue;
            };
            if instrument.segment.as_ref().is_some_and(|segment| {
                now.saturating_diff(segment.opened_at) >= self.config.max_segment_age_ms
            }) {
                self.seal(id, now);
            } else if let Some(segment) = &mut instrument.segment
                && let Err(error) = segment.file.flush()
            {
                self.fail_segment(id, &error, now);
            }
        }
        if now.saturating_diff(self.retention_checked_at) >= RETENTION_INTERVAL_MS {
            self.apply_retention(now);
        }
    }

    /// A pinned depth stream that has gone quiet has lost its updates. Record
    /// that once; the book is then dropped, so the next depth is a snapshot.
    fn silent_depth(&mut self, id: InstrumentId, now: UnixMs) {
        let silence = self.config.silence_gap_ms;
        let Some(pin) = self.instruments.get_mut(&id).and_then(|i| i.pin.as_mut()) else {
            return;
        };
        if pin.silence_reported || now.saturating_diff(pin.last_seen) < silence {
            return;
        }
        pin.silence_reported = true;
        self.mark_gap(id, GapReason::UpstreamCoverageGap, now);
    }

    /// Seal every open segment (recording stopped or app exit).
    pub fn seal_all(&mut self, now: UnixMs) {
        let ids: Vec<InstrumentId> = self.instruments.keys().copied().collect();
        for id in ids {
            self.seal(id, now);
        }
    }

    fn instrument(&mut self, stream: StreamKind, units: TickLotUnits) -> InstrumentId {
        let id = stream.ticker_info().instrument_id();
        self.instruments
            .entry(id)
            .or_insert_with(|| Instrument::new(units))
            .units = units;
        id
    }

    fn disconnected(&mut self, streams: &[StreamKind], now: UnixMs) {
        let mut ids = Vec::new();
        for stream in streams {
            let id = stream.ticker_info().instrument_id();
            if let Some(instrument) = self.instruments.get_mut(&id) {
                if instrument
                    .pin
                    .as_ref()
                    .is_some_and(|pin| pin.stream == *stream)
                {
                    instrument.pin = None;
                }
                if let Some((_, timeframe)) = stream.as_kline_stream() {
                    instrument.bars.remove(&timeframe);
                }
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            self.mark_gap(id, GapReason::UpstreamCoverageGap, now);
        }
    }

    fn depth(&mut self, stream: StreamKind, depth: &Depth, meta: UpdateMeta, now: UnixMs) {
        let id = self.instrument(stream, meta.units);
        let rank = depth_rank(&stream);
        let (quiet_after, gap_after) = (self.config.quiet_release_ms, self.config.silence_gap_ms);
        let Some(instrument) = self.instruments.get_mut(&id) else {
            return;
        };

        let silent;
        match &mut instrument.pin {
            Some(pin) if pin.stream == stream => {
                silent = !pin.silence_reported && now.saturating_diff(pin.last_seen) >= gap_after;
                pin.last_seen = now;
                pin.silence_reported = false;
            }
            Some(pin) if rank >= pin.rank && now.saturating_diff(pin.last_seen) < quiet_after => {
                self.stats.skipped_streams += 1;
                return;
            }
            previous => {
                silent = previous.as_ref().is_some_and(|pin| {
                    !pin.silence_reported && now.saturating_diff(pin.last_seen) >= gap_after
                });
                *previous = Some(DepthPin {
                    stream,
                    rank,
                    last_seen: now,
                    silence_reported: false,
                });
                // Another stream means another book: start from a snapshot.
                instrument.book = None;
            }
        }

        // A snapshot after complete updates means the stream resynced, so
        // whatever was lost in between is a gap. Snapshot-only streams are
        // not affected.
        let resync = meta.coverage == UpdateCoverage::Snapshot
            && instrument.last_depth_coverage == Some(UpdateCoverage::Complete);
        instrument.last_depth_coverage = Some(meta.coverage);
        if meta.coverage == UpdateCoverage::Gapped || silent || resync {
            self.mark_gap(id, GapReason::UpstreamCoverageGap, now);
            if meta.coverage == UpdateCoverage::Gapped {
                return;
            }
        }
        if !self.prepare(id, now) {
            self.stats.rejected += 1;
            return;
        }

        let checkpoint = self.config.checkpoint_interval_ms;
        let Some(instrument) = self.instruments.get_mut(&id) else {
            return;
        };
        let at = meta.arrival_time.max(meta.exchange_time);
        let delta_base = instrument.book.as_mut().filter(|book| {
            book.generation == meta.generation && at.saturating_diff(book.snapshot_at) < checkpoint
        });

        let mut meta = meta;
        let payload = if let Some(book) = delta_base {
            let bids = diff_levels(&book.depth.bids, &depth.bids);
            let asks = diff_levels(&book.depth.asks, &depth.asks);
            if bids.is_empty() && asks.is_empty() {
                book.skipped_prev.get_or_insert(meta.prev_source_sequence);
                return;
            }
            apply_levels(&mut book.depth.bids, &bids);
            apply_levels(&mut book.depth.asks, &asks);
            if let Some(prev) = book.skipped_prev.take() {
                meta.prev_source_sequence = prev;
            }
            if meta.coverage == UpdateCoverage::Snapshot {
                meta.coverage = UpdateCoverage::Complete;
            }
            NormalizedEventPayload::DepthDelta { bids, asks }
        } else {
            instrument.book = Some(LastBook {
                depth: depth.clone(),
                generation: meta.generation,
                snapshot_at: at,
                skipped_prev: None,
            });
            if meta.coverage == UpdateCoverage::Complete {
                meta.coverage = UpdateCoverage::Snapshot;
            }
            NormalizedEventPayload::DepthSnapshot {
                bids: levels(&depth.bids),
                asks: levels(&depth.asks),
            }
        };

        let mut event = NormalizedEvent {
            instrument: id,
            generation: meta.generation,
            exchange_time: meta.exchange_time,
            arrival_time: Some(meta.arrival_time),
            availability_time: at,
            source_sequence: meta.source_sequence,
            prev_source_sequence: meta.prev_source_sequence,
            units: meta.units,
            session: meta.session,
            coverage: meta.coverage,
            payload,
        };
        self.write(id, &mut event, true, now);
    }

    /// Adapters do not say when a bar is final, and comparing the local clock
    /// with the bar's close is unreliable under clock skew. A bar is therefore
    /// recorded as forming until its successor appears (or see
    /// [`Self::complete_idle_bars`]).
    fn kline(
        &mut self,
        id: InstrumentId,
        timeframe: Timeframe,
        kline: Kline,
        meta: UpdateMeta,
        now: UnixMs,
    ) {
        let Some(instrument) = self.instruments.get_mut(&id) else {
            return;
        };
        if let Some(pending) = instrument.bars.get(&timeframe) {
            if kline.time < pending.kline.time
                || (kline.time == pending.kline.time && pending.completed)
            {
                return;
            }
            if kline.time > pending.kline.time && !pending.completed {
                // Only the adjacent bar of the same generation proves that the
                // pending one saw its last update; anything else leaves a gap.
                let successor = pending
                    .kline
                    .time
                    .saturating_add(timeframe.to_milliseconds())
                    == kline.time
                    && pending.meta.generation == meta.generation;
                if successor {
                    self.complete_bar(id, timeframe, meta.arrival_time, now);
                } else {
                    instrument.bars.remove(&timeframe);
                    self.mark_gap(id, GapReason::UpstreamCoverageGap, now);
                }
            }
        }
        if !self.prepare(id, now) {
            self.stats.rejected += 1;
            return;
        }
        let avail = meta.arrival_time.max(kline.time).max(meta.exchange_time);
        let mut event =
            NormalizedEvent::forming_bar(id, meta.units, timeframe, kline, meta.coverage, avail);
        set_bar_meta(&mut event, &meta);
        self.write(id, &mut event, false, now);
        if let Some(instrument) = self.instruments.get_mut(&id) {
            instrument.bars.insert(
                timeframe,
                PendingBar {
                    kline,
                    meta,
                    updated_at: now,
                    completed: false,
                },
            );
        }
    }

    fn complete_bar(&mut self, id: InstrumentId, timeframe: Timeframe, seen: UnixMs, now: UnixMs) {
        if !self.prepare(id, now) {
            self.stats.rejected += 1;
            return;
        }
        let Some(pending) = self
            .instruments
            .get_mut(&id)
            .and_then(|i| i.bars.get_mut(&timeframe))
        else {
            return;
        };
        pending.completed = true;
        let close = pending
            .kline
            .time
            .saturating_add(timeframe.to_milliseconds());
        let meta = pending.meta;
        let mut event = NormalizedEvent::completed_bar(
            id,
            meta.units,
            timeframe,
            pending.kline,
            meta.coverage,
            Some(close.max(seen)),
        );
        set_bar_meta(&mut event, &meta);
        self.write(id, &mut event, false, now);
    }

    /// Complete a bar that has no successor yet. Only a bar still updating
    /// around its close qualifies: one whose updates stopped earlier (pane
    /// closed, say) would be recorded with partial values.
    fn complete_idle_bars(&mut self, id: InstrumentId, now: UnixMs) {
        let grace = self.config.bar_grace_ms;
        let Some(instrument) = self.instruments.get(&id) else {
            return;
        };
        let due: Vec<Timeframe> = instrument
            .bars
            .iter()
            .filter(|(timeframe, bar)| {
                let close = bar.kline.time.saturating_add(timeframe.to_milliseconds());
                // A local clock running ahead by the offset seen on the bar's
                // last update would otherwise complete the bar early.
                let skew = bar
                    .meta
                    .arrival_time
                    .saturating_diff(bar.meta.exchange_time);
                let exchange_now = now.saturating_sub(skew);
                !bar.completed
                    && bar.updated_at.saturating_add(grace) >= close
                    && exchange_now >= close.max(bar.updated_at).saturating_add(grace)
            })
            .map(|(&timeframe, _)| timeframe)
            .collect();
        for timeframe in due {
            self.complete_bar(id, timeframe, now, now);
        }
    }

    /// Data was lost: forget everything a later record could depend on, and say
    /// so in the file.
    fn mark_gap(&mut self, id: InstrumentId, reason: GapReason, now: UnixMs) {
        let Some(instrument) = self.instruments.get_mut(&id) else {
            return;
        };
        instrument.book = None;
        if instrument.has_history() && !instrument.last_was_gap {
            instrument.pending_gap = Some(reason);
            self.prepare(id, now);
        }
    }

    /// Make sure a segment is open and not over its limits, and that any
    /// pending gap is written. `false` when recording is currently impossible.
    fn prepare(&mut self, id: InstrumentId, now: UnixMs) -> bool {
        let Some(instrument) = self.instruments.get(&id) else {
            return false;
        };
        if let Some(segment) = &instrument.segment {
            let full = segment.bytes >= self.config.max_segment_bytes
                || segment.checksums.len() >= self.config.max_segment_events
                || now.saturating_diff(segment.opened_at) >= self.config.max_segment_age_ms;
            if full {
                self.seal(id, now);
            }
        }
        if self
            .instruments
            .get(&id)
            .is_some_and(|i| i.segment.is_none())
            && !self.open(id, now)
        {
            return false;
        }

        let Some(instrument) = self.instruments.get_mut(&id) else {
            return false;
        };
        if let Some(reason) = instrument.pending_gap.take() {
            let exchange = instrument.last_exchange;
            let availability = instrument.availability_for(now, exchange, true);
            let marker = GapMarker {
                segment_id: instrument
                    .segment
                    .as_ref()
                    .map_or(0, |s| s.header.segment_id),
                instrument: id,
                from_sequence: Some(instrument.next_sequence),
                to_sequence: Some(instrument.next_sequence),
                from_availability_time: Some(instrument.last_availability),
                to_availability_time: Some(availability),
                reason: reason.clone(),
            };
            let mut event = NormalizedEvent::gap(marker, instrument.units, exchange, availability);
            if self.write(id, &mut event, true, now) {
                self.stats.gaps += 1;
            } else if let Some(instrument) = self.instruments.get_mut(&id) {
                instrument.pending_gap = Some(reason);
                return false;
            }
        }
        true
    }

    fn open(&mut self, id: InstrumentId, now: UnixMs) -> bool {
        if self
            .instruments
            .get(&id)
            .is_none_or(|i| now < i.backoff_until)
        {
            return false;
        }
        if !self.settle_failed(id, now) {
            return false;
        }
        let Some(first_sequence) = self.instruments.get(&id).map(|i| i.next_sequence) else {
            return false;
        };
        let counter = FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let header = SegmentHeader {
            schema_version: REPLAY_SCHEMA_VERSION,
            segment_id: now.as_u64().saturating_mul(1000) + counter % 1000,
            instrument: id,
            history_kind: HistoryKind::FullDepthAndTrades,
            first_sequence,
            // Adapters report inverse perpetuals in quote value whatever the setting.
            size_unit: (id.market_kind != MarketKind::InversePerps).then(volume_size_unit),
        };
        let path = self
            .config
            .dir
            .join(format!("{}{PARTIAL_SUFFIX}", file_stem(id, now, counter)));

        match create_segment_file(&path, &header) {
            Ok((file, bytes)) => {
                self.stats.bytes_written += bytes;
                if let Some(instrument) = self.instruments.get_mut(&id) {
                    instrument.backoff_until = UnixMs::ZERO;
                    instrument.book = None;
                    instrument.segment = Some(OpenSegment {
                        file,
                        path,
                        header,
                        checksums: Vec::new(),
                        min_availability: None,
                        max_availability: None,
                        bytes,
                        opened_at: now,
                    });
                }
                true
            }
            Err(error) => {
                self.io_error(format!("cannot open a recording file: {error}"));
                self.back_off(id, now);
                false
            }
        }
    }

    /// Seal the partial left by an earlier write error, so the sequence of the
    /// next segment continues exactly from what survived.
    fn settle_failed(&mut self, id: InstrumentId, now: UnixMs) -> bool {
        let Some(mut failed) = self.instruments.get_mut(&id).and_then(|i| i.failed.take()) else {
            return true;
        };
        let next_sequence = match recover_partial(&failed.path, UnixMs::ZERO) {
            Ok(Recovery::Sealed(footer)) => footer
                .last_sequence
                .map_or(failed.first_sequence, |s| s.saturating_add(1)),
            Ok(Recovery::Corrupt) => failed.first_sequence,
            result => {
                failed.attempts += 1;
                if let Err(error) = result {
                    self.io_error(format!("cannot recover a failed recording: {error}"));
                }
                if failed.attempts < MAX_RECOVERY_ATTEMPTS {
                    if let Some(instrument) = self.instruments.get_mut(&id) {
                        instrument.failed = Some(failed);
                    }
                    self.back_off(id, now);
                    return false;
                }
                // Leave it for the next start; skip the number its gap will use.
                failed.last_sequence.saturating_add(2)
            }
        };
        if let Some(instrument) = self.instruments.get_mut(&id) {
            instrument.next_sequence = next_sequence;
        }
        true
    }

    fn write(
        &mut self,
        id: InstrumentId,
        event: &mut NormalizedEvent,
        sensitive: bool,
        now: UnixMs,
    ) -> bool {
        let Some(instrument) = self.instruments.get_mut(&id) else {
            return false;
        };
        event.availability_time =
            instrument.availability_for(event.availability_time, event.exchange_time, sensitive);
        if let NormalizedEventPayload::Gap { marker } = &mut event.payload {
            marker.to_availability_time = Some(event.availability_time);
        }
        if let Err(error) = event.validate(Some(id)) {
            self.stats.rejected += 1;
            self.stats.last_error = Some(error.to_string());
            instrument.book = None;
            return false;
        }
        let Some(segment) = &mut instrument.segment else {
            return false;
        };

        let (availability, exchange) = (event.availability_time, event.exchange_time);
        let is_gap = matches!(event.payload, NormalizedEventPayload::Gap { .. });
        // The placeholder payload is never written; it avoids copying a book.
        let owned = std::mem::replace(event, placeholder(id, event.units));
        let record = RecordedEvent::new(segment.header.segment_id, instrument.next_sequence, owned);
        let checksum = record.checksum;
        let written = record
            .into_jsonl_line()
            .map_err(|e| io::Error::other(e.to_string()))
            .and_then(|line| segment.file.write_all(&line).map(|()| line.len() as u64));

        match written {
            Ok(bytes) => {
                segment.checksums.push(checksum);
                segment.bytes += bytes;
                segment.min_availability.get_or_insert(availability);
                segment.max_availability = Some(availability);
                instrument.next_sequence += 1;
                instrument.note_written(availability, exchange, sensitive);
                instrument.last_was_gap = is_gap;
                self.stats.events_written += 1;
                self.stats.bytes_written += bytes;
                true
            }
            Err(error) => {
                self.stats.rejected += 1;
                self.fail_segment(id, &error, now);
                false
            }
        }
    }

    fn seal(&mut self, id: InstrumentId, now: UnixMs) {
        let Some(instrument) = self.instruments.get_mut(&id) else {
            return;
        };
        let Some(mut segment) = instrument.segment.take() else {
            return;
        };
        instrument.book = None;

        let footer = SegmentFooter::for_contiguous(
            &segment.header,
            &segment.checksums,
            segment.min_availability,
            segment.max_availability,
        );
        let result = footer
            .to_jsonl_line()
            .map_err(|e| io::Error::other(e.to_string()))
            .and_then(|line| {
                segment.file.write_all(&line)?;
                segment.file.flush()?;
                segment.file.get_ref().sync_all()?;
                fs::rename(&segment.path, with_suffix(&segment.path, SEALED_SUFFIX))?;
                Ok(line.len() as u64)
            });
        match result {
            Ok(bytes) => {
                self.stats.bytes_written += bytes;
                self.stats.segments_sealed += 1;
                self.apply_retention(now);
            }
            Err(error) => {
                instrument.segment = Some(segment);
                self.fail_segment(id, &error, now);
            }
        }
    }

    /// Abandon the open segment after an I/O error, keeping its partial file.
    fn fail_segment(&mut self, id: InstrumentId, error: &io::Error, now: UnixMs) {
        if let Some(instrument) = self.instruments.get_mut(&id) {
            if let Some(segment) = instrument.segment.take() {
                instrument.failed = Some(FailedSegment {
                    path: segment.path,
                    first_sequence: segment.header.first_sequence,
                    last_sequence: instrument.next_sequence.saturating_sub(1),
                    attempts: 0,
                });
                // Dropping the writer would retry the failed bytes.
                let (file, _) = segment.file.into_parts();
                drop(file);
            }
            instrument.book = None;
            instrument.bars.clear();
            instrument.pending_gap = Some(GapReason::OrderingViolation {
                detail: "recorder write error".to_string(),
            });
        }
        self.io_error(format!("recording write failed: {error}"));
        self.back_off(id, now);
    }

    fn back_off(&mut self, id: InstrumentId, now: UnixMs) {
        if let Some(instrument) = self.instruments.get_mut(&id) {
            instrument.backoff_until = now.saturating_add(self.config.backoff_ms);
        }
    }

    fn io_error(&mut self, message: String) {
        log::warn!("Recorder: {message}");
        self.stats.io_errors += 1;
        self.stats.last_error = Some(message);
    }

    fn recover_leftovers(&mut self, now: UnixMs) {
        let entries = match fs::read_dir(&self.config.dir) {
            Ok(entries) => entries,
            Err(error) => {
                self.io_error(format!("cannot read recording folder: {error}"));
                return;
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if parse_start(name, PARTIAL_SUFFIX).is_some()
                && let Err(error) = recover_partial(&entry.path(), now)
            {
                self.io_error(format!("cannot recover {name}: {error}"));
            }
        }
    }

    /// Delete leftovers and the oldest sealed recordings beyond the age and
    /// size limits. Partials are never deleted: they may be open.
    fn apply_retention(&mut self, now: UnixMs) {
        self.retention_checked_at = now;
        let Ok(entries) = fs::read_dir(&self.config.dir) else {
            return;
        };
        let mut sealed = Vec::new();
        let mut leftovers = Vec::new();
        let mut total = 0u64;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let size = entry.metadata().map_or(0, |m| m.len());
            if let Some(start) = parse_start(name, SEALED_SUFFIX) {
                sealed.push((start, entry.path(), size));
            } else if let Some(start) = [CORRUPT_SUFFIX, TEMP_SUFFIX]
                .iter()
                .find_map(|suffix| parse_start(name, suffix))
            {
                leftovers.push((start, entry.path(), size));
            } else if parse_start(name, PARTIAL_SUFFIX).is_none()
                && parse_start(name, BOOKMARK_SUFFIX).is_none()
            {
                continue;
            }
            total += size;
        }
        sealed.sort_unstable();
        leftovers.sort_unstable();

        let limits = self.config.retention;
        // Leftovers go before any good recording.
        let candidates = leftovers
            .into_iter()
            .map(|c| (c, false))
            .chain(sealed.into_iter().map(|c| (c, true)));
        for ((start, path, size), is_recording) in candidates {
            let expired = now.as_u64().saturating_sub(start) > limits.max_age_ms;
            if !expired && total <= limits.max_total_bytes {
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    total = total.saturating_sub(size);
                    if is_recording {
                        let _ = fs::remove_file(crate::replay::bookmark_path(&path));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => self.io_error(format!("cannot delete an old recording: {error}")),
            }
        }
    }
}

fn set_bar_meta(event: &mut NormalizedEvent, meta: &UpdateMeta) {
    event.generation = meta.generation;
    event.arrival_time = Some(meta.arrival_time);
    event.source_sequence = meta.source_sequence;
    event.prev_source_sequence = meta.prev_source_sequence;
}

fn placeholder(id: InstrumentId, units: TickLotUnits) -> NormalizedEvent {
    NormalizedEvent::depth_delta(
        id,
        UpdateMeta {
            kline_confirmed: None,
            generation: 0,
            exchange_time: UnixMs::ZERO,
            arrival_time: UnixMs::ZERO,
            source_sequence: None,
            prev_source_sequence: None,
            units,
            session: exchange::SessionTag::from_exchange_time(UnixMs::ZERO),
            coverage: UpdateCoverage::Complete,
        },
        [],
        [],
        None,
    )
}

fn create_segment_file(path: &Path, header: &SegmentHeader) -> io::Result<(BufWriter<File>, u64)> {
    let line = header
        .to_jsonl_line()
        .map_err(|e| io::Error::other(e.to_string()))?;
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    // Held while the file is open, so another instance leaves it alone.
    let written = writer
        .get_ref()
        .try_lock()
        .map_err(io::Error::from)
        .and_then(|()| {
            writer.write_all(&line)?;
            writer.flush()
        });
    if let Err(error) = written {
        drop(writer);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok((writer, line.len() as u64))
}

struct Command {
    event: Event,
    at: UnixMs,
    /// Events dropped since the previous command that got through.
    lost_before: u64,
}

#[derive(Default)]
struct Shared {
    lost: AtomicU64,
    dropped: AtomicU64,
    stats: Mutex<RecorderStats>,
}

impl Shared {
    fn stats(&self) -> MutexGuard<'_, RecorderStats> {
        self.stats
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Handle to the writer thread.
pub struct Recorder {
    sender: Option<SyncSender<Command>>,
    shared: Arc<Shared>,
    writer: Option<JoinHandle<()>>,
}

impl Recorder {
    pub fn start(config: RecorderConfig) -> Self {
        let (sender, receiver) = sync_channel(config.queue_capacity.max(1));
        let shared = Arc::new(Shared::default());
        let writer_shared = Arc::clone(&shared);
        let writer = std::thread::Builder::new()
            .name("market-recorder".to_string())
            .spawn(move || run_writer(config, &receiver, &writer_shared));
        match writer {
            Ok(writer) => Self {
                sender: Some(sender),
                shared,
                writer: Some(writer),
            },
            Err(error) => {
                let mut stats = shared.stats();
                stats.state = RecorderState::Stopped;
                stats.last_error = Some(format!("cannot start the recorder: {error}"));
                drop(stats);
                Self {
                    sender: None,
                    shared,
                    writer: None,
                }
            }
        }
    }

    /// Queue a live event. Never blocks; a full queue is counted and later
    /// appears as a gap in the recording.
    pub fn submit(&self, event: &Event) {
        let Some(sender) = &self.sender else { return };
        if matches!(event, Event::Connected(_)) {
            return;
        }
        let lost_before = self.shared.lost.swap(0, Ordering::AcqRel);
        let command = Command {
            event: event.clone(),
            at: UnixMs::now(),
            lost_before,
        };
        if sender.try_send(command).is_err() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            self.shared
                .lost
                .fetch_add(lost_before + 1, Ordering::AcqRel);
        }
    }

    pub fn stats(&self) -> RecorderStats {
        let mut stats = self.shared.stats().clone();
        stats.dropped = self.shared.dropped.load(Ordering::Relaxed);
        stats
    }

    /// Stop recording without waiting; the writer seals in the background.
    pub fn stop(&mut self) {
        self.sender = None;
    }

    /// Stop and wait until every segment is sealed.
    pub fn shutdown(mut self) {
        self.stop();
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            log::warn!("Recorder: writer thread panicked");
        }
    }
}

fn run_writer(config: RecorderConfig, receiver: &Receiver<Command>, shared: &Shared) {
    let interval = Duration::from_millis(config.flush_interval_ms.max(1));
    let mut core = RecorderCore::new(config, UnixMs::now());
    let mut ticked = Instant::now();
    loop {
        *shared.stats() = core.stats();
        match receiver.recv_timeout(interval) {
            Ok(command) => {
                core.record_drop(command.lost_before, command.at);
                core.handle_event(&command.event, command.at);
            }
            Err(RecvTimeoutError::Timeout) => {
                // The queue is empty, so any loss happened after its contents.
                core.record_drop(shared.lost.swap(0, Ordering::AcqRel), UnixMs::now());
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if ticked.elapsed() >= interval {
            core.tick(UnixMs::now());
            ticked = Instant::now();
        }
    }
    core.record_drop(shared.lost.swap(0, Ordering::AcqRel), UnixMs::now());
    core.seal_all(UnixMs::now());
    let mut stats = core.stats();
    stats.state = RecorderState::Stopped;
    *shared.stats() = stats;
}

/// One sealed recording, described without reading the whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordingInfo {
    pub path: PathBuf,
    pub instrument: InstrumentId,
    pub segment_id: u64,
    pub start: Option<UnixMs>,
    pub end: Option<UnixMs>,
    pub size: u64,
    pub events: u64,
    /// `None` when the segment holds no events.
    pub first_sequence: Option<u64>,
    pub last_sequence: Option<u64>,
}

fn read_info(path: PathBuf) -> io::Result<Option<RecordingInfo>> {
    let mut reader = BufReader::new(File::open(&path)?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let Some(header) = SegmentHeader::from_jsonl_line(&first) else {
        return Ok(None);
    };
    let size = reader.get_ref().metadata()?.len();
    reader.seek(SeekFrom::Start(size.saturating_sub(4096)))?;
    let mut tail = Vec::new();
    reader.read_to_end(&mut tail)?;
    let Some(footer) = String::from_utf8_lossy(&tail)
        .lines()
        .rfind(|line| !line.is_empty())
        .and_then(SegmentFooter::from_jsonl_line)
    else {
        return Ok(None);
    };
    Ok(Some(RecordingInfo {
        path,
        instrument: header.instrument,
        segment_id: footer.segment_id,
        start: footer.min_availability_time,
        end: footer.max_availability_time,
        size,
        events: footer.event_count,
        first_sequence: footer.first_sequence,
        last_sequence: footer.last_sequence,
    }))
}

/// Sealed recordings in `dir`, oldest first. Unreadable files are left out.
pub fn list_recordings(dir: &Path) -> io::Result<Vec<RecordingInfo>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| parse_start(n, SEALED_SUFFIX).is_some())
        })
        .map(|e| e.path())
        .collect();
    paths.sort_unstable();
    Ok(paths
        .into_iter()
        .filter_map(|path| read_info(path).ok().flatten())
        .collect())
}

#[cfg(test)]
mod tests;
