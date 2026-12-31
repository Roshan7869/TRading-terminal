//! Live signals from a Python worker that runs one Freqtrade strategy at each
//! candle close, and the rules that turn a closed candle into paper decisions.
//!
//! The worker appends JSON lines to `<Strategy>__<PAIR>__<tf>.live.jsonl`. This
//! module reads those files incrementally, keeps only the newest candle of each
//! file, and decides with [`decide`]. It reads no clock and places no order:
//! callers pass the time in and submit the paper orders themselves.

use crate::journal::{TradeEpisode, build_episodes};
use crate::paper::{PaperEngine, PaperLedgerEventKind, PositionOwner};
use crate::research::signals::{
    Lookahead, LookaheadStatus, SignalKind, SignalSide, TrailRule, check_exit_rules,
    profit_ratio_at, trailing_stop_at_best,
};
use exchange::adapter::Exchange;
use exchange::{TickerInfo, Timeframe};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const LIVE_SCHEMA: &str = "flowsurface-live-v1";
const FILE_SUFFIX: &str = ".live.jsonl";
const MAX_FILES: usize = 50;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_POLL_BYTES: usize = 1024 * 1024;
const MAX_SIGNALS_PER_CANDLE: usize = 8;
const MAX_TAG_BYTES: usize = 64;
const MAX_STRATEGY_LEN: usize = 80;
const MAX_PAIR_LEN: usize = 40;
const VERSION_LEN: usize = 64;
const VERSION_PREFIX_LEN: usize = 12;
/// Largest distance from the candle close that a live price may have for an entry.
const MAX_PRICE_DEVIATION: f64 = 0.02;
const MAX_ENTRY_AGE_MS: u64 = 5 * 60_000;
const FUTURE_TOLERANCE_MS: u64 = 5_000;
/// A candle that closes further ahead than this is a broken clock, not a candle.
const MAX_FUTURE_CANDLE_MS: u64 = 5 * 60_000;
const LATE_GRACE_MS: u64 = 2 * 60_000;
/// The only data source whose prices may trade the live paper account.
pub const LIVE_SOURCE: &str = "binance-usdm";

/// The session line: one per worker start.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveSession {
    pub strategy: String,
    /// 64 lowercase hex digits over the strategy file, params file and helpers.
    pub version: String,
    pub pair: String,
    pub timeframe: Timeframe,
    /// Freqtrade stoploss, a negative ratio in (-1, 0).
    pub stoploss: f64,
    pub can_short: bool,
    pub lookahead: LookaheadStatus,
    /// Take-profit levels by minutes, as the worker sent them.
    pub minimal_roi: BTreeMap<String, f64>,
    /// Whether the strategy has a trailing stop, as the worker sent it.
    pub trailing_stop: bool,
    /// The ROI and trailing settings the live link applies. `None` when the
    /// worker did not send them (an older worker) or they are not valid.
    pub exit_rules: Option<LiveExitRules>,
    /// Parts of the strategy the worker does not model, shown to the user.
    pub not_modelled: Vec<String>,
    /// Data series the worker could not load; non-empty blocks approval/entries.
    pub missing_data: Vec<String>,
    pub source: String,
    pub started_at: u64,
}

/// Exit settings of a strategy that the live link applies to its own positions.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveExitRules {
    /// Take-profit levels, sorted by minutes open.
    pub roi: Vec<(u64, f64)>,
    pub trailing_stop: bool,
    /// Freqtrade stoploss, a negative ratio.
    pub stoploss: f64,
    pub trailing_stop_positive: Option<f64>,
    pub trailing_stop_positive_offset: f64,
    pub trailing_only_offset_is_reached: bool,
    pub ignore_roi_if_entry_signal: bool,
}

impl LiveSession {
    /// Returns a refusal reason when this session cannot be approved or enter trades.
    pub fn entry_block_reason(&self) -> Option<RefusalReason> {
        if !self.missing_data.is_empty() {
            return Some(RefusalReason::MissingData);
        }
        if (!self.minimal_roi.is_empty() || self.trailing_stop) && self.exit_rules.is_none() {
            return Some(RefusalReason::UnmodelledExitRules);
        }
        None
    }
}

/// One signal inside a candle line.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct LiveSignal {
    pub side: SignalSide,
    pub kind: SignalKind,
    #[serde(default)]
    pub tag: String,
}

/// One closed candle with the signals the worker raised on it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LiveCandle {
    /// Open time in milliseconds.
    pub t: u64,
    pub close_time: u64,
    pub evaluated_at: u64,
    pub close: f64,
    pub signals: Vec<LiveSignal>,
}

/// A candle together with the session it was read under.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveCandleEvent {
    pub path: PathBuf,
    pub session: LiveSession,
    pub candle: LiveCandle,
}

/// What one [`LiveSignalFile::poll`] read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollReport {
    pub new_candles: usize,
    pub malformed_lines: usize,
    /// The byte limit stopped this poll early; call `poll` again.
    pub more_pending: bool,
}

/// Plain summary of one file for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFileStatus {
    pub path: PathBuf,
    pub strategy: Option<String>,
    pub version: Option<String>,
    pub pair: Option<String>,
    pub timeframe: Option<Timeframe>,
    pub lookahead: Option<LookaheadStatus>,
    pub last_candle_time: Option<u64>,
    pub last_evaluated_at: Option<u64>,
    pub malformed_lines: u64,
    /// The latest line problem or read error, in plain English.
    pub problem: Option<String>,
    /// Why entries cannot be approved for this strategy: only the old-worker case.
    pub entry_block: Option<RefusalReason>,
}

/// Incremental reader for one live file.
#[derive(Debug)]
pub struct LiveSignalFile {
    path: PathBuf,
    /// Bytes of complete lines already consumed.
    offset: u64,
    lines_seen: u64,
    /// Inside a line longer than the limit; its bytes are skipped until newline.
    discarding: bool,
    /// Length and fingerprint of the first line, to notice a replaced file.
    head: Option<(usize, u64)>,
    identity: Option<u64>,
    session: Option<LiveSession>,
    newest: Option<LiveCandleEvent>,
    malformed_lines: u64,
    problem: Option<String>,
}

impl LiveSignalFile {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            offset: 0,
            lines_seen: 0,
            discarding: false,
            head: None,
            identity: None,
            session: None,
            newest: None,
            malformed_lines: 0,
            problem: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn session(&self) -> Option<&LiveSession> {
        self.session.as_ref()
    }

    pub fn newest(&self) -> Option<&LiveCandleEvent> {
        self.newest.as_ref()
    }

    pub fn status(&self) -> LiveFileStatus {
        let session = self.session.as_ref();
        LiveFileStatus {
            path: self.path.clone(),
            strategy: session.map(|s| s.strategy.clone()),
            version: session.map(|s| s.version.clone()),
            pair: session.map(|s| s.pair.clone()),
            timeframe: session.map(|s| s.timeframe),
            lookahead: session.map(|s| s.lookahead),
            last_candle_time: self.newest.as_ref().map(|n| n.candle.t),
            last_evaluated_at: self.newest.as_ref().map(|n| n.candle.evaluated_at),
            malformed_lines: self.malformed_lines,
            problem: self.problem.clone(),
            entry_block: session
                .and_then(LiveSession::entry_block_reason)
                .filter(|reason| *reason == RefusalReason::UnmodelledExitRules),
        }
    }

    /// Reads the complete lines appended since the last poll, at most 1 MiB.
    /// A partial last line waits for its newline. A truncated or replaced file
    /// is read again from the start. `now` is the time in ms, for candles that
    /// close in the future.
    pub fn poll(&mut self, now: u64) -> std::io::Result<PollReport> {
        let meta = std::fs::symlink_metadata(&self.path)?;
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let len = meta.len();
        if self.must_start_again(&meta, len)? {
            self.start_again();
        }
        if self.identity.is_none() {
            self.identity = file_identity(&meta);
        }

        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        (&mut file)
            .take(MAX_POLL_BYTES as u64)
            .read_to_end(&mut buf)?;

        let malformed_before = self.malformed_lines;
        let mut new_candles = 0;
        let mut consumed = 0;
        loop {
            let rest = &buf[consumed..];
            let Some(end) = rest.iter().position(|&b| b == b'\n') else {
                if !self.discarding && rest.len() > MAX_LINE_BYTES {
                    self.lines_seen += 1;
                    self.reject("line is longer than 64 KiB");
                    self.discarding = true;
                }
                if self.discarding {
                    consumed = buf.len();
                }
                break;
            };
            let line_start = self.offset + consumed as u64;
            consumed += end + 1;
            if self.discarding {
                self.discarding = false;
                continue;
            }
            self.lines_seen += 1;
            if self.head.is_none() && line_start == 0 {
                self.head = Some((end + 1, fingerprint(&rest[..=end])));
            }
            if end > MAX_LINE_BYTES {
                self.reject("line is longer than 64 KiB");
                continue;
            }
            match self.handle_line(&rest[..end], now) {
                Ok(true) => new_candles += 1,
                Ok(false) => {}
                Err(reason) => self.reject(&reason),
            }
        }
        self.offset += consumed as u64;

        Ok(PollReport {
            new_candles,
            malformed_lines: (self.malformed_lines - malformed_before) as usize,
            more_pending: buf.len() == MAX_POLL_BYTES && self.offset < len,
        })
    }

    fn must_start_again(&self, meta: &Metadata, len: u64) -> std::io::Result<bool> {
        if len < self.offset {
            return Ok(true);
        }
        if let (Some(known), Some(current)) = (self.identity, file_identity(meta))
            && known != current
        {
            return Ok(true);
        }
        if let Some((head_len, hash)) = self.head {
            if len < head_len as u64 {
                return Ok(true);
            }
            let mut head = vec![0; head_len];
            File::open(&self.path)?.read_exact(&mut head)?;
            if fingerprint(&head) != hash {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn start_again(&mut self) {
        self.offset = 0;
        self.lines_seen = 0;
        self.discarding = false;
        self.head = None;
        self.identity = None;
        self.session = None;
        self.newest = None;
    }

    fn reject(&mut self, reason: &str) {
        self.malformed_lines += 1;
        self.problem = Some(format!("line {}: {reason}", self.lines_seen));
    }

    /// Returns `Ok(true)` when the line was a new candle.
    fn handle_line(&mut self, line: &[u8], now: u64) -> Result<bool, String> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(false);
        }
        let value: serde_json::Value =
            serde_json::from_slice(line).map_err(|e| format!("not valid JSON ({e})"))?;
        let kind = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match kind.as_str() {
            "session" => match parse_session(value) {
                Ok(session) => {
                    self.session = Some(session);
                    Ok(false)
                }
                Err(reason) => {
                    // Fail closed: candles after a bad session line are not trusted.
                    self.session = None;
                    self.newest = None;
                    Err(reason)
                }
            },
            "candle" => {
                let session = self
                    .session
                    .clone()
                    .ok_or_else(|| "candle line comes before a valid session line".to_owned())?;
                let candle = parse_candle(value, session.timeframe)?;
                if candle.close_time > now.saturating_add(MAX_FUTURE_CANDLE_MS) {
                    return Err(
                        "candle closes more than 5 minutes in the future, so the clock is wrong"
                            .to_owned(),
                    );
                }
                if self.newest.as_ref().is_some_and(|n| candle.t <= n.candle.t) {
                    return Err("candle time does not increase".to_owned());
                }
                self.newest = Some(LiveCandleEvent {
                    path: self.path.clone(),
                    session,
                    candle,
                });
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[cfg(unix)]
fn file_identity(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(meta.ino())
}

#[cfg(not(unix))]
fn file_identity(_meta: &Metadata) -> Option<u64> {
    None
}

/// FNV-1a, enough to tell two first lines apart.
fn fingerprint(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Session keys that only a worker with the exit settings sends.
const EXIT_KEYS: [&str; 4] = [
    "trailing_stop_positive",
    "trailing_stop_positive_offset",
    "trailing_only_offset_is_reached",
    "ignore_roi_if_entry_signal",
];

#[derive(Deserialize)]
struct RawSession {
    strategy: String,
    version: String,
    pair: String,
    timeframe: String,
    stoploss: f64,
    #[serde(default)]
    can_short: bool,
    lookahead: Lookahead,
    #[serde(default)]
    minimal_roi: BTreeMap<String, f64>,
    #[serde(default)]
    trailing_stop: bool,
    #[serde(default)]
    trailing_stop_positive: Option<f64>,
    #[serde(default)]
    trailing_stop_positive_offset: Option<f64>,
    #[serde(default)]
    trailing_only_offset_is_reached: Option<bool>,
    #[serde(default)]
    ignore_roi_if_entry_signal: Option<bool>,
    #[serde(default)]
    not_modelled: Vec<String>,
    #[serde(default)]
    missing_data: Vec<String>,
    #[serde(default)]
    source: String,
    started_at: u64,
}

/// The exit settings of a session line, when they are all there and valid.
fn exit_rules_of(raw: &RawSession) -> Option<LiveExitRules> {
    let offset = raw.trailing_stop_positive_offset?;
    let only_offset = raw.trailing_only_offset_is_reached?;
    let ignore_roi = raw.ignore_roi_if_entry_signal?;
    let roi = check_exit_rules(
        raw.stoploss,
        raw.trailing_stop_positive,
        offset,
        &raw.minimal_roi,
    )
    .ok()?;
    Some(LiveExitRules {
        roi,
        trailing_stop: raw.trailing_stop,
        stoploss: raw.stoploss,
        trailing_stop_positive: raw.trailing_stop_positive,
        trailing_stop_positive_offset: offset,
        trailing_only_offset_is_reached: only_offset,
        ignore_roi_if_entry_signal: ignore_roi,
    })
}

fn parse_session(value: serde_json::Value) -> Result<LiveSession, String> {
    let schema = value
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if schema != LIVE_SCHEMA {
        return Err(format!("unsupported schema {schema:?}"));
    }
    // An older worker does not send the exit settings: the line still parses, without them.
    let has_exit_keys = EXIT_KEYS.iter().all(|key| value.get(*key).is_some());
    let raw: RawSession =
        serde_json::from_value(value).map_err(|e| format!("bad session line ({e})"))?;
    if !valid_strategy(&raw.strategy) {
        return Err(format!("strategy name {:?} is not allowed", raw.strategy));
    }
    if !valid_version(&raw.version) {
        return Err("version is not 64 lowercase hex digits".to_owned());
    }
    if !valid_pair(&raw.pair) {
        return Err(format!("pair {:?} is not allowed", raw.pair));
    }
    let timeframe = parse_timeframe(&raw.timeframe)
        .ok_or_else(|| format!("unsupported timeframe {:?}", raw.timeframe))?;
    if !(raw.stoploss.is_finite() && raw.stoploss > -1.0 && raw.stoploss < 0.0) {
        return Err(format!("stoploss {} is outside (-1, 0)", raw.stoploss));
    }
    let exit_rules = has_exit_keys.then(|| exit_rules_of(&raw)).flatten();
    Ok(LiveSession {
        strategy: raw.strategy,
        version: raw.version,
        pair: raw.pair,
        timeframe,
        stoploss: raw.stoploss,
        can_short: raw.can_short,
        lookahead: raw.lookahead.status,
        minimal_roi: raw.minimal_roi,
        trailing_stop: raw.trailing_stop,
        exit_rules,
        not_modelled: raw.not_modelled,
        missing_data: raw.missing_data,
        source: raw.source,
        started_at: raw.started_at,
    })
}

fn parse_candle(value: serde_json::Value, timeframe: Timeframe) -> Result<LiveCandle, String> {
    let candle: LiveCandle =
        serde_json::from_value(value).map_err(|e| format!("bad candle line ({e})"))?;
    if !(candle.close.is_finite() && candle.close > 0.0) {
        return Err("close price must be a positive number".to_owned());
    }
    if candle.t.checked_add(timeframe.to_milliseconds()) != Some(candle.close_time) {
        return Err("close_time is not one timeframe after t".to_owned());
    }
    if candle.evaluated_at < candle.close_time {
        return Err("candle was evaluated before it closed".to_owned());
    }
    if candle.signals.len() > MAX_SIGNALS_PER_CANDLE {
        return Err(format!(
            "more than {MAX_SIGNALS_PER_CANDLE} signals on one candle"
        ));
    }
    if candle
        .signals
        .iter()
        .any(|signal| signal.tag.len() > MAX_TAG_BYTES)
    {
        return Err(format!("signal tag is longer than {MAX_TAG_BYTES} bytes"));
    }
    Ok(candle)
}

/// The timeframes the worker may write, by their display name ("1h").
fn parse_timeframe(text: &str) -> Option<Timeframe> {
    Timeframe::KLINE
        .into_iter()
        .find(|timeframe| timeframe.to_string() == text)
}

fn valid_strategy(name: &str) -> bool {
    (1..=MAX_STRATEGY_LEN).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn valid_version(version: &str) -> bool {
    version.len() == VERSION_LEN
        && version
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_pair(pair: &str) -> bool {
    !pair.is_empty()
        && pair.len() <= MAX_PAIR_LEN
        && pair.contains('/')
        && pair
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b':' | b'_' | b'-' | b'.'))
}

/// Reads every `*.live.jsonl` regular file of one folder, up to 50 of them.
#[derive(Debug)]
pub struct LiveSignalInbox {
    folder: PathBuf,
    files: BTreeMap<PathBuf, LiveSignalFile>,
    /// Newest open time already returned, per file.
    delivered: BTreeMap<PathBuf, u64>,
}

/// What one [`LiveSignalInbox::poll`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveInboxUpdate {
    /// Newest candle of each strategy, pair and timeframe, not returned before.
    pub candles: Vec<LiveCandleEvent>,
    pub files: Vec<LiveFileStatus>,
}

impl LiveSignalInbox {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
            files: BTreeMap::new(),
            delivered: BTreeMap::new(),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// A missing folder is empty, not an error. Per-file read problems are
    /// reported in that file's status. `now` is the time in ms.
    ///
    /// Each file is read to its end before its newest candle is returned. When
    /// two fresh files hold the same strategy, pair and timeframe, both are
    /// reported as a problem and their entries are dropped; their exits are still
    /// returned. A file that is behind (see `worker_is_late`) does not count, and
    /// while a fresh file holds its row, its candles are not returned.
    pub fn poll(&mut self, now: u64) -> std::io::Result<LiveInboxUpdate> {
        let paths = self.list_files()?;
        self.files.retain(|path, _| paths.contains(path));
        for path in &paths {
            let file = self
                .files
                .entry(path.clone())
                .or_insert_with(|| LiveSignalFile::new(path));
            loop {
                match file.poll(now) {
                    Ok(report) if report.more_pending => continue,
                    Ok(_) => break,
                    Err(error) => {
                        file.problem = Some(format!("cannot read the file: {error}"));
                        break;
                    }
                }
            }
        }

        // A file that has fallen behind does not count as a duplicate, and while
        // a fresh file holds its row, its candles are not returned at all.
        let mut fresh_per_row: BTreeMap<String, usize> = BTreeMap::new();
        for file in self.files.values() {
            if let Some(session) = file.session().filter(|_| !is_behind(file, now)) {
                *fresh_per_row.entry(row_of(session)).or_default() += 1;
            }
        }
        let mut update = LiveInboxUpdate::default();
        for (path, file) in &self.files {
            let row = file.session().map(row_of);
            let behind = is_behind(file, now);
            let shared = !behind
                && row
                    .as_ref()
                    .is_some_and(|row| fresh_per_row.get(row).copied().unwrap_or(0) > 1);
            let superseded = behind
                && row
                    .as_ref()
                    .is_some_and(|row| fresh_per_row.get(row).copied().unwrap_or(0) > 0);
            let mut status = file.status();
            if shared {
                status.problem = Some(
                    "two files hold this strategy, pair and timeframe: no entries are placed until one is removed"
                        .to_owned(),
                );
            }
            update.files.push(status);
            let Some(event) = file.newest().filter(|_| !superseded) else {
                continue;
            };
            let is_new = self
                .delivered
                .get(path)
                .is_none_or(|&last| event.candle.t > last);
            if !is_new {
                continue;
            }
            self.delivered.insert(path.clone(), event.candle.t);
            let mut event = event.clone();
            if shared {
                event
                    .candle
                    .signals
                    .retain(|signal| signal.kind == SignalKind::Exit);
            }
            update.candles.push(event);
        }
        Ok(update)
    }

    fn list_files(&self) -> std::io::Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(&self.folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut paths = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            if !name.to_str().is_some_and(|n| n.ends_with(FILE_SUFFIX)) {
                continue;
            }
            let path = entry.path();
            // symlink_metadata does not follow links, so a symlink is not a file here.
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
                paths.push(path);
            }
        }
        paths.sort();
        paths.truncate(MAX_FILES);
        Ok(paths)
    }
}

/// Whether a file's newest candle is older than the worker's late limit.
fn is_behind(file: &LiveSignalFile, now: u64) -> bool {
    worker_is_late(&file.status(), now)
}

/// Strategy, pair and timeframe of a session, the identity of a row in the UI.
fn row_of(session: &LiveSession) -> String {
    format!(
        "{}|{}|{}",
        session.strategy, session.pair, session.timeframe
    )
}

/// Approval mode. `ShowOnly` shows the signal and places nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    ShowOnly,
    Paper,
}

/// The user's approval of one strategy version on one pair and timeframe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategyApproval {
    pub strategy: String,
    pub pair: String,
    /// Display name of the timeframe, such as "1h".
    pub timeframe: String,
    pub version: String,
    pub mode: ApprovalMode,
    pub notional_cents: i64,
    pub approved_at: u64,
}

impl StrategyApproval {
    fn matches(&self, session: &LiveSession) -> bool {
        self.strategy == session.strategy
            && self.pair == session.pair
            && self.timeframe == session.timeframe.to_string()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LiveLinkError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("settings file is not valid: {0}")]
    Format(String),
}

/// An exit that did not go through while its position was still open. Kept for
/// the live account, so the warning survives a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StuckExitRecord {
    pub strategy: String,
    pub pair: String,
    /// Display name of the timeframe, such as "1h".
    pub timeframe: String,
    pub side: SignalSide,
    pub reason: String,
}

/// Live link settings. Saved as JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveLinkSettings {
    pub folder: Option<PathBuf>,
    pub approvals: Vec<StrategyApproval>,
    /// Keys of signals that already got their final outcome, oldest first, so a
    /// restart does not report them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decided: Vec<String>,
    /// Exits of the live account that are not done and whose position is open.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stuck: Vec<StuckExitRecord>,
}

/// Most decided keys kept in the settings file.
const DECIDED_KEEP: usize = 500;

impl LiveLinkSettings {
    pub fn has_decided(&self, key: &str) -> bool {
        self.decided.iter().any(|known| known == key)
    }

    pub fn remember_decided(&mut self, key: String) {
        self.decided.push(key);
        let excess = self.decided.len().saturating_sub(DECIDED_KEEP);
        self.decided.drain(..excess);
    }

    /// A missing file is the default. An unreadable file is an error.
    pub fn load(path: &Path) -> Result<Self, LiveLinkError> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).map_err(|e| LiveLinkError::Format(e.to_string()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(LiveLinkError::Io {
                path: path.display().to_string(),
                source,
            }),
        }
    }

    /// Fails closed: on any error the result has no folder and no approvals.
    pub fn load_or_default(path: &Path) -> (Self, Option<LiveLinkError>) {
        match Self::load(path) {
            Ok(settings) => (settings, None),
            Err(error) => (Self::default(), Some(error)),
        }
    }

    /// Writes to a temporary file, syncs it, then renames it over `path`.
    pub fn save(&self, path: &Path) -> Result<(), LiveLinkError> {
        let json =
            serde_json::to_string_pretty(self).map_err(|e| LiveLinkError::Format(e.to_string()))?;
        let io = |source| LiveLinkError::Io {
            path: path.display().to_string(),
            source,
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let tmp_path = path.with_extension("json.tmp");
        let written = File::create(&tmp_path).and_then(|mut file| {
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp_path, path)
        });
        if let Err(source) = written {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(io(source));
        }
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            // Best effort: makes the rename itself durable where the platform allows it.
            let _ = File::open(parent).and_then(|dir| dir.sync_all());
        }
        Ok(())
    }
}

/// Why an order or exit is not placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    AlreadySent,
    NotApproved,
    CandleBeforeApproval,
    VersionChanged,
    LookaheadBiased,
    LookaheadUnchecked,
    MissingData,
    UnmodelledExitRules,
    TooOld,
    InFuture,
    ExitSameCandle,
    ShortNotAllowed,
    MissingLimits,
    OpenPosition,
    WaitingForClose,
    WorkingOrder,
    PriceUnknown,
    PriceAway,
    MixedPosition,
    NotOwnPosition,
    NotLiveSource,
    NothingToClose,
}

impl std::fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::AlreadySent => "this candle was already sent",
            Self::NotApproved => "this strategy is not approved for this pair and timeframe",
            Self::CandleBeforeApproval => "the candle closed before you approved the strategy",
            Self::VersionChanged => "the strategy changed since you approved it",
            Self::LookaheadBiased => {
                "the backtest looked ahead in time, so its signals are not trusted"
            }
            Self::LookaheadUnchecked => {
                "the look-ahead check has not run, so the signals are not trusted"
            }
            Self::MissingData => {
                "the strategy is missing required data series, so entries are refused"
            }
            Self::UnmodelledExitRules => {
                "the worker is too old to send the strategy's take-profit and trailing-stop settings; restart it with the current live_worker.py"
            }
            Self::TooOld => "the candle is too old to act on",
            Self::InFuture => "the candle is dated in the future",
            Self::ExitSameCandle => "an exit for this side is in the same candle",
            Self::ShortNotAllowed => "this strategy does not short",
            Self::MissingLimits => {
                "set a daily loss limit and a maximum order size in the paper account first"
            }
            Self::OpenPosition => "a position is already open on this instrument",
            Self::WaitingForClose => "waiting for the open position to close",
            Self::WorkingOrder => "an order is already working on this instrument",
            Self::PriceUnknown => "no live price is available",
            Self::PriceAway => "the live price is more than 2% away from the candle close",
            Self::MixedPosition => {
                "the open position was changed by another order, so the strategy leaves it alone"
            }
            Self::NotOwnPosition => "the open position was not opened by this strategy",
            Self::NothingToClose => "there is no open position on this side to close",
            Self::NotLiveSource => {
                "this strategy's prices are not from Binance futures, so it cannot trade the live account"
            }
        };
        f.write_str(text)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    PlaceEntry {
        key: String,
        side: SignalSide,
        notional_cents: i64,
        /// Protective stop distance as a fraction of the entry price.
        stop_ratio: f64,
    },
    /// Close the position this strategy opened. The exit is not refused for
    /// version, look-ahead or limit reasons.
    CloseOwn { key: String },
    /// The approval is show-only: the signal is shown, nothing is placed.
    ShowOnly {
        key: String,
        side: SignalSide,
        kind: SignalKind,
    },
    Refuse {
        key: String,
        side: SignalSide,
        kind: SignalKind,
        reason: RefusalReason,
    },
}

/// The account facts a decision needs, read by the caller.
pub struct AccountContext<'a> {
    /// Live price, `None` when unknown.
    pub price: Option<f64>,
    pub position: PositionOwner,
    /// Side of the open position on the instrument, if any.
    pub position_side: Option<SignalSide>,
    pub has_working_orders: bool,
    pub daily_loss_limit_set: bool,
    pub max_order_size_set: bool,
    /// True when the paper account is the live one, not a replay or demo practice account.
    pub live_account: bool,
    /// True when the client order key was already submitted.
    pub key_used: &'a dyn Fn(&str) -> bool,
}

/// Idempotency key of one signal: `sig1|<strategy>|<version 12>|<pair>|<tf>|<t>|<side>|<kind>`.
pub fn signal_key(session: &LiveSession, candle: &LiveCandle, signal: &LiveSignal) -> String {
    let version = session
        .version
        .get(..VERSION_PREFIX_LEN)
        .unwrap_or(&session.version);
    format!(
        "sig1|{}|{version}|{}|{}|{}|{}|{}",
        session.strategy,
        session.pair,
        session.timeframe,
        candle.t,
        side_name(signal.side),
        kind_name(signal.kind),
    )
}

fn side_name(side: SignalSide) -> &'static str {
    match side {
        SignalSide::Long => "long",
        SignalSide::Short => "short",
    }
}

fn kind_name(kind: SignalKind) -> &'static str {
    match kind {
        SignalKind::Entry => "entry",
        SignalKind::Exit => "exit",
    }
}

/// Decides what to do with one closed candle. Exits come first, then entries.
/// A repeated (side, kind) pair on one candle is decided once.
pub fn decide(
    candle: &LiveCandle,
    session: &LiveSession,
    approval: Option<&StrategyApproval>,
    ctx: &AccountContext<'_>,
    now: u64,
) -> Vec<Decision> {
    let approval = approval.filter(|a| a.matches(session));
    let mut seen: Vec<(SignalSide, SignalKind)> = Vec::new();
    let mut unique = Vec::new();
    for signal in &candle.signals {
        if !seen.contains(&(signal.side, signal.kind)) {
            seen.push((signal.side, signal.kind));
            unique.push(signal);
        }
    }

    let exits = unique.iter().filter(|s| s.kind == SignalKind::Exit);
    let entries = unique.iter().filter(|s| s.kind == SignalKind::Entry);
    let mut decisions: Vec<Decision> = exits
        .filter_map(|exit| decide_exit(candle, session, exit, ctx, now))
        .collect();
    decisions.extend(entries.map(|entry| decide_entry(candle, session, entry, approval, ctx, now)));
    decisions
}

fn refuse(key: String, signal: &LiveSignal, reason: RefusalReason) -> Decision {
    Decision::Refuse {
        key,
        side: signal.side,
        kind: signal.kind,
        reason,
    }
}

/// Longest time after a candle's close that an entry may still be placed.
pub fn entry_max_age_ms(timeframe: Timeframe) -> u64 {
    (timeframe.to_milliseconds() / 4).min(MAX_ENTRY_AGE_MS)
}

fn exit_age_problem(candle: &LiveCandle, session: &LiveSession, now: u64) -> Option<RefusalReason> {
    if candle.close_time > now.saturating_add(FUTURE_TOLERANCE_MS) {
        Some(RefusalReason::InFuture)
    } else if now.saturating_sub(candle.close_time) > session.timeframe.to_milliseconds() {
        Some(RefusalReason::TooOld)
    } else {
        None
    }
}

fn decide_exit(
    candle: &LiveCandle,
    session: &LiveSession,
    signal: &LiveSignal,
    ctx: &AccountContext<'_>,
    now: u64,
) -> Option<Decision> {
    if ctx.position_side != Some(signal.side) {
        return None;
    }
    let key = signal_key(session, candle, signal);
    let problem = |reason| Some(refuse(key.clone(), signal, reason));
    match &ctx.position {
        PositionOwner::Flat => None,
        PositionOwner::Mixed { .. } => problem(RefusalReason::MixedPosition),
        PositionOwner::Other => problem(RefusalReason::NotOwnPosition),
        PositionOwner::Keyed { .. } => {
            if (ctx.key_used)(&key) {
                return problem(RefusalReason::AlreadySent);
            }
            if let Some(reason) = exit_age_problem(candle, session, now) {
                return problem(reason);
            }
            Some(Decision::CloseOwn { key })
        }
    }
}

fn decide_entry(
    candle: &LiveCandle,
    session: &LiveSession,
    signal: &LiveSignal,
    approval: Option<&StrategyApproval>,
    ctx: &AccountContext<'_>,
    now: u64,
) -> Decision {
    let key = signal_key(session, candle, signal);
    if (ctx.key_used)(&key) {
        return refuse(key, signal, RefusalReason::AlreadySent);
    }
    let Some(approval) = approval.filter(|a| a.notional_cents > 0) else {
        return refuse(key, signal, RefusalReason::NotApproved);
    };
    if approval.mode == ApprovalMode::ShowOnly {
        return Decision::ShowOnly {
            key,
            side: signal.side,
            kind: signal.kind,
        };
    }
    match entry_problem(candle, session, signal, approval, ctx, now) {
        Some(reason) => refuse(key, signal, reason),
        None => Decision::PlaceEntry {
            key,
            side: signal.side,
            notional_cents: approval.notional_cents,
            stop_ratio: -session.stoploss,
        },
    }
}

/// The first entry check that fails, in the order of the contract.
fn entry_problem(
    candle: &LiveCandle,
    session: &LiveSession,
    signal: &LiveSignal,
    approval: &StrategyApproval,
    ctx: &AccountContext<'_>,
    now: u64,
) -> Option<RefusalReason> {
    if candle.close_time <= approval.approved_at {
        return Some(RefusalReason::CandleBeforeApproval);
    }
    if session.version != approval.version {
        return Some(RefusalReason::VersionChanged);
    }
    match session.lookahead {
        LookaheadStatus::Clean => {}
        LookaheadStatus::Biased => return Some(RefusalReason::LookaheadBiased),
        LookaheadStatus::Unchecked => return Some(RefusalReason::LookaheadUnchecked),
    }
    if let Some(reason) = session.entry_block_reason() {
        return Some(reason);
    }
    if ctx.live_account && session.source != LIVE_SOURCE {
        return Some(RefusalReason::NotLiveSource);
    }
    let max_age = entry_max_age_ms(session.timeframe);
    if candle.close_time > now.saturating_add(FUTURE_TOLERANCE_MS) {
        return Some(RefusalReason::InFuture);
    }
    if now.saturating_sub(candle.close_time) > max_age {
        return Some(RefusalReason::TooOld);
    }
    let exit_same_side = candle
        .signals
        .iter()
        .any(|s| s.kind == SignalKind::Exit && s.side == signal.side);
    let exit_other_side = candle
        .signals
        .iter()
        .any(|s| s.kind == SignalKind::Exit && s.side != signal.side);
    if exit_same_side {
        return Some(RefusalReason::ExitSameCandle);
    }
    if signal.side == SignalSide::Short && !session.can_short {
        return Some(RefusalReason::ShortNotAllowed);
    }
    if !(ctx.daily_loss_limit_set && ctx.max_order_size_set) {
        return Some(RefusalReason::MissingLimits);
    }
    if ctx.position != PositionOwner::Flat {
        return Some(if exit_other_side {
            RefusalReason::WaitingForClose
        } else {
            RefusalReason::OpenPosition
        });
    }
    if ctx.has_working_orders {
        return Some(RefusalReason::WorkingOrder);
    }
    match ctx.price {
        Some(price) if price.is_finite() && price > 0.0 => {
            if (price - candle.close).abs() > MAX_PRICE_DEVIATION * candle.close {
                Some(RefusalReason::PriceAway)
            } else {
                None
            }
        }
        _ => Some(RefusalReason::PriceUnknown),
    }
}

/// True when the worker has missed its next candle by more than the grace.
/// The next candle closes two timeframes after the last candle's open.
pub fn worker_is_late(status: &LiveFileStatus, now: u64) -> bool {
    let (Some(last), Some(timeframe)) = (status.last_candle_time, status.timeframe) else {
        return false;
    };
    let width = timeframe.to_milliseconds();
    let successor_close = last.saturating_add(2 * width);
    now > successor_close.saturating_add(LATE_GRACE_MS)
}

/// Which exit rule of the strategy a live position hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitRuleKind {
    Roi,
    TrailingStop,
}

/// Checks the trailing stop and the ROI levels against the live `price` of an
/// open position. `peak_price` is the best price since entry: the high of a long,
/// the low of a short. The trailing stop is checked first. Only a trailing stop
/// that is better than the original stoploss counts, because that stop is
/// already a working order in the account. `fee_ratio` is the taker fee per side.
#[allow(clippy::too_many_arguments)]
pub fn exit_rule_hit(
    rules: &LiveExitRules,
    side: SignalSide,
    entry_price: f64,
    peak_price: f64,
    price: f64,
    minutes_open: u64,
    fee_ratio: f64,
    entry_signal_now: bool,
) -> Option<ExitRuleKind> {
    let usable = |value: f64| value.is_finite() && value > 0.0;
    if ![entry_price, peak_price, price].into_iter().all(usable)
        || !fee_ratio.is_finite()
        || fee_ratio < 0.0
    {
        return None;
    }
    let sign = match side {
        SignalSide::Long => 1.0,
        SignalSide::Short => -1.0,
    };
    if rules.trailing_stop {
        let best = if sign > 0.0 {
            peak_price.max(price)
        } else {
            peak_price.min(price)
        };
        let rule = TrailRule {
            stoploss: rules.stoploss,
            positive: rules.trailing_stop_positive,
            offset: rules.trailing_stop_positive_offset,
            only_offset_reached: rules.trailing_only_offset_is_reached,
        };
        let original = entry_price * (1.0 + sign * rules.stoploss);
        let stop = trailing_stop_at_best(rule, sign, entry_price, best, fee_ratio)
            .filter(|stop| sign * (stop - original) > 0.0);
        if stop.is_some_and(|stop| sign * (price - stop) <= 0.0) {
            return Some(ExitRuleKind::TrailingStop);
        }
    }
    if rules.ignore_roi_if_entry_signal && entry_signal_now {
        return None;
    }
    let (_, ratio) = rules
        .roi
        .iter()
        .rev()
        .find(|(from, _)| *from <= minutes_open)?;
    (profit_ratio_at(sign, entry_price, price, fee_ratio) >= *ratio).then_some(ExitRuleKind::Roi)
}

/// Whether a freqtrade pair such as "BTC/USDT:USDT" is exactly this instrument:
/// Binance USDT linear perpetual "BTCUSDT". Other quotes, settlements, venues
/// and dated contracts such as "BTCUSDT_260327" do not match.
pub fn pair_matches_ticker(pair: &str, ticker: &TickerInfo) -> bool {
    if ticker.exchange() != Exchange::BinanceLinear {
        return false;
    }
    let Some((base_quote, settle)) = pair.split_once(':') else {
        return false;
    };
    let Some((base, quote)) = base_quote.split_once('/') else {
        return false;
    };
    if quote != "USDT"
        || settle != "USDT"
        || base.is_empty()
        || !base.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return false;
    }
    ticker.ticker.as_str() == format!("{base}{quote}")
}

/// Whether a client key was made for this strategy, pair and timeframe by any
/// version of it: `sig1|<strategy>|<version>|<pair>|<timeframe>|...`.
pub fn key_belongs_to(key: &str, session: &LiveSession) -> bool {
    key_belongs_to_row(
        key,
        &session.strategy,
        &session.pair,
        &session.timeframe.to_string(),
    )
}

/// `key_belongs_to` for a row given by its strategy, pair and timeframe name.
pub fn key_belongs_to_row(key: &str, strategy: &str, pair: &str, timeframe: &str) -> bool {
    let mut parts = key.split('|');
    parts.next() == Some("sig1")
        && parts.next() == Some(strategy)
        && parts.next().is_some()
        && parts.next() == Some(pair)
        && parts.next() == Some(timeframe)
}

/// Strategy name inside a client key such as `sig1|EmaTrendFollowing|...`.
pub fn strategy_of_key(key: &str) -> Option<&str> {
    let mut parts = key.split('|');
    if parts.next()? != "sig1" {
        return None;
    }
    parts.next().filter(|name| valid_strategy(name))
}

/// The engine's episodes, each named with its strategy when the order that
/// opened it carries a signal key. Every journal view and export uses this.
pub fn episodes_with_strategy(engine: &PaperEngine) -> Vec<TradeEpisode> {
    let mut episodes = build_episodes(engine.ledger());
    let keys = engine.client_order_state().client_order_keys;
    let key_of_order: BTreeMap<u64, &str> = keys
        .iter()
        .map(|(key, &order_id)| (order_id, key.as_str()))
        .collect();
    let order_of_entry: BTreeMap<u64, u64> = engine
        .ledger()
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            PaperLedgerEventKind::OrderFilled { order_id, .. } => Some((entry.index, *order_id)),
            _ => None,
        })
        .collect();
    for episode in &mut episodes {
        episode.strategy = order_of_entry
            .get(&episode.open_ledger_index)
            .and_then(|order_id| key_of_order.get(order_id))
            .and_then(|key| strategy_of_key(key))
            .map(str::to_owned);
    }
    episodes
}

#[cfg(test)]
mod tests {
    use super::*;

    const H1: u64 = 3_600_000;
    const T0: u64 = 1_704_067_200_000;
    /// A clock far after every test candle, so no candle is dated in the future.
    const POLL_AT: u64 = u64::MAX / 4;
    const VERSION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "flowsurface-live-{name}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn session_line(version: &str, started_at: u64) -> String {
        format!(
            r#"{{"type":"session","schema":"flowsurface-live-v1","strategy":"EmaTrendFollowing","version":"{version}","pair":"BTC/USDT:USDT","timeframe":"1h","stoploss":-0.06,"can_short":false,"lookahead":{{"status":"clean"}},"minimal_roi":{{}},"trailing_stop":false,"not_modelled":["custom_exit"],"missing_data":[],"source":"binance-usdm","started_at":{started_at}}}"#
        )
    }

    fn candle_line(t: u64, close: f64, signals: &str) -> String {
        format!(
            r#"{{"type":"candle","t":{t},"close_time":{},"evaluated_at":{},"close":{close},"signals":[{signals}]}}"#,
            t + H1,
            t + H1 + 1_000,
        )
    }

    const LONG_ENTRY: &str = r#"{"side":"long","kind":"entry","tag":"ema_cross"}"#;
    const LONG_EXIT: &str = r#"{"side":"long","kind":"exit","tag":"ema_exit"}"#;

    fn write_lines(path: &Path, lines: &[String]) {
        let mut text = String::new();
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        std::fs::write(path, text).expect("write file");
    }

    fn append(path: &Path, text: &str) {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .expect("open for append");
        file.write_all(text.as_bytes()).expect("append");
    }

    fn poll_ok(file: &mut LiveSignalFile) -> PollReport {
        file.poll(POLL_AT).expect("poll")
    }

    fn session() -> LiveSession {
        LiveSession {
            strategy: "EmaTrendFollowing".to_owned(),
            version: VERSION.to_owned(),
            pair: "BTC/USDT:USDT".to_owned(),
            timeframe: Timeframe::H1,
            stoploss: -0.06,
            can_short: false,
            lookahead: LookaheadStatus::Clean,
            minimal_roi: BTreeMap::new(),
            trailing_stop: false,
            exit_rules: None,
            not_modelled: vec!["custom_exit".to_owned()],
            missing_data: Vec::new(),
            source: "binance-usdm".to_owned(),
            started_at: T0,
        }
    }

    fn signal(side: SignalSide, kind: SignalKind) -> LiveSignal {
        LiveSignal {
            side,
            kind,
            tag: String::new(),
        }
    }

    fn candle(t: u64, signals: Vec<LiveSignal>) -> LiveCandle {
        LiveCandle {
            t,
            close_time: t + H1,
            evaluated_at: t + H1 + 1_000,
            close: 100.0,
            signals,
        }
    }

    fn approval() -> StrategyApproval {
        StrategyApproval {
            strategy: "EmaTrendFollowing".to_owned(),
            pair: "BTC/USDT:USDT".to_owned(),
            timeframe: "1h".to_owned(),
            version: VERSION.to_owned(),
            mode: ApprovalMode::Paper,
            notional_cents: 10_000,
            approved_at: T0,
        }
    }

    fn no_keys(_: &str) -> bool {
        false
    }

    fn ctx<'a>(key_used: &'a dyn Fn(&str) -> bool) -> AccountContext<'a> {
        AccountContext {
            price: Some(100.5),
            position: PositionOwner::Flat,
            position_side: None,
            has_working_orders: false,
            daily_loss_limit_set: true,
            max_order_size_set: true,
            live_account: false,
            key_used,
        }
    }

    /// Ready to enter: candle closed an hour after approval, checked at close + 1 minute.
    fn now_for(t: u64) -> u64 {
        t + H1 + 60_000
    }

    fn keyed_owner() -> PositionOwner {
        PositionOwner::Keyed {
            order_key: "sig1|EmaTrendFollowing|0123456789ab|BTC/USDT:USDT|1h|0|long|entry"
                .to_owned(),
        }
    }

    // ---- file reader -------------------------------------------------------

    #[test]
    fn reads_session_and_keeps_only_the_newest_candle() {
        let dir = TempDir::new("newest");
        let path = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        write_lines(
            &path,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, ""),
                candle_line(T0 + H1, 101.0, LONG_ENTRY),
            ],
        );
        let mut file = LiveSignalFile::new(&path);
        let report = poll_ok(&mut file);
        assert_eq!(report.new_candles, 2);
        assert_eq!(report.malformed_lines, 0);
        assert!(!report.more_pending);
        let newest = file.newest().expect("newest");
        assert_eq!(newest.candle.t, T0 + H1);
        assert_eq!(newest.candle.signals.len(), 1);
        assert_eq!(newest.session.strategy, "EmaTrendFollowing");
        assert_eq!(newest.session.timeframe, Timeframe::H1);
        assert_eq!(newest.session.lookahead, LookaheadStatus::Clean);
        assert_eq!(
            file.session().expect("session").not_modelled,
            ["custom_exit"]
        );
    }

    #[test]
    fn partial_last_line_waits_for_its_newline() {
        let dir = TempDir::new("partial");
        let path = dir.file("a.live.jsonl");
        write_lines(&path, &[session_line(VERSION, T0)]);
        let next = candle_line(T0, 100.0, LONG_ENTRY);
        let (head, tail) = next.split_at(40);
        append(&path, head);
        let mut file = LiveSignalFile::new(&path);
        assert_eq!(poll_ok(&mut file).new_candles, 0);
        assert!(file.newest().is_none());

        append(&path, tail);
        assert_eq!(poll_ok(&mut file).new_candles, 0);
        append(&path, "\n");
        let report = poll_ok(&mut file);
        assert_eq!(report.new_candles, 1);
        assert_eq!(report.malformed_lines, 0);
        assert_eq!(file.status().malformed_lines, 0);
    }

    #[test]
    fn appended_candles_are_read_on_later_polls_only() {
        let dir = TempDir::new("append");
        let path = dir.file("a.live.jsonl");
        write_lines(
            &path,
            &[session_line(VERSION, T0), candle_line(T0, 100.0, "")],
        );
        let mut file = LiveSignalFile::new(&path);
        assert_eq!(poll_ok(&mut file).new_candles, 1);
        assert_eq!(poll_ok(&mut file).new_candles, 0);
        append(&path, &format!("{}\n", candle_line(T0 + H1, 102.0, "")));
        assert_eq!(poll_ok(&mut file).new_candles, 1);
        assert_eq!(file.newest().expect("newest").candle.t, T0 + H1);
    }

    #[test]
    fn malformed_lines_are_counted_and_reading_goes_on() {
        let dir = TempDir::new("malformed");
        let path = dir.file("a.live.jsonl");
        let mut lines = vec![
            session_line(VERSION, T0),
            "not json at all".to_owned(),
            r#"{"type":"session","schema":"flowsurface-live-v0"}"#.to_owned(),
            session_line(VERSION, T0),
            candle_line(T0, 0.0, ""),
            candle_line(T0, -1.0, ""),
            format!(
                r#"{{"type":"candle","t":{T0},"close_time":{},"evaluated_at":{},"close":100.0,"signals":[]}}"#,
                T0 + H1 + 1,
                T0 + H1 + 1_000
            ),
            format!(
                r#"{{"type":"candle","t":{T0},"close_time":{},"evaluated_at":{T0},"close":100.0,"signals":[]}}"#,
                T0 + H1
            ),
            candle_line(T0, 100.0, &[LONG_ENTRY; 9].join(",")),
            candle_line(
                T0,
                100.0,
                r#"{"side":"long","kind":"entry","tag":"0123456789012345678901234567890123456789012345678901234567890123456789"}"#,
            ),
            candle_line(T0 + H1, 100.0, LONG_ENTRY),
            candle_line(T0 + H1, 100.0, LONG_ENTRY),
        ];
        lines.push(candle_line(T0 + 2 * H1, 103.0, LONG_EXIT));
        let mut file = LiveSignalFile::new(&path);
        write_lines(&path, &lines);
        let report = poll_ok(&mut file);
        // not json, wrong schema, close 0, close -1, close_time off, evaluated before
        // close, 9 signals, long tag, repeated t: nine problems in all.
        assert_eq!(report.malformed_lines, 9);
        assert_eq!(report.new_candles, 2);
        assert_eq!(file.newest().expect("newest").candle.t, T0 + 2 * H1);
        assert!(file.status().problem.expect("problem").starts_with("line "));
    }

    #[test]
    fn candle_before_any_session_is_malformed() {
        let dir = TempDir::new("nosession");
        let path = dir.file("a.live.jsonl");
        write_lines(&path, &[candle_line(T0, 100.0, "")]);
        let mut file = LiveSignalFile::new(&path);
        assert_eq!(poll_ok(&mut file).malformed_lines, 1);
        assert!(file.newest().is_none());
    }

    #[test]
    fn invalid_session_fields_fail_closed() {
        let dir = TempDir::new("badsession");
        let path = dir.file("a.live.jsonl");
        let good = session_line(VERSION, T0);
        let bad_sessions = [
            good.replace(VERSION, &VERSION.to_uppercase()),
            good.replace(VERSION, &VERSION[..63]),
            good.replace("EmaTrendFollowing", "Ema Trend"),
            good.replace("BTC/USDT:USDT", "BTCUSDT"),
            good.replace("\"1h\"", "\"7m\""),
            good.replace("-0.06", "-1.0"),
            good.replace("-0.06", "0.0"),
            good.replace(r#""status":"clean""#, r#""status":"maybe""#),
            good.replace("flowsurface-live-v1", "flowsurface-live-v2"),
        ];
        for bad in bad_sessions {
            write_lines(
                &path,
                &[good.clone(), candle_line(T0, 100.0, LONG_ENTRY), bad],
            );
            let mut file = LiveSignalFile::new(&path);
            let report = poll_ok(&mut file);
            assert_eq!(
                report.malformed_lines,
                1,
                "{}",
                file.status().problem.unwrap_or_default()
            );
            // Fail closed: a bad session drops the session and the candle with it.
            assert!(file.session().is_none());
            assert!(file.newest().is_none());
        }
    }

    #[test]
    fn unknown_line_types_are_skipped_silently() {
        let dir = TempDir::new("unknown");
        let path = dir.file("a.live.jsonl");
        write_lines(
            &path,
            &[
                session_line(VERSION, T0),
                r#"{"type":"heartbeat","t":1}"#.to_owned(),
                candle_line(T0, 100.0, ""),
            ],
        );
        let mut file = LiveSignalFile::new(&path);
        let report = poll_ok(&mut file);
        assert_eq!(report.malformed_lines, 0);
        assert_eq!(report.new_candles, 1);
    }

    #[test]
    fn overlong_line_is_skipped_across_polls() {
        let dir = TempDir::new("overlong");
        let path = dir.file("a.live.jsonl");
        write_lines(&path, &[session_line(VERSION, T0)]);
        append(&path, &"x".repeat(100 * 1024));
        let mut file = LiveSignalFile::new(&path);
        assert_eq!(poll_ok(&mut file).malformed_lines, 1);
        append(&path, &format!("{}\n", "y".repeat(10)));
        assert_eq!(poll_ok(&mut file).malformed_lines, 0);
        append(&path, &format!("\n{}\n", candle_line(T0, 100.0, "")));
        let report = poll_ok(&mut file);
        assert_eq!(report.new_candles, 1);
        assert_eq!(file.status().malformed_lines, 1);
    }

    #[test]
    fn one_poll_reads_at_most_one_megabyte() {
        let dir = TempDir::new("bytes");
        let path = dir.file("a.live.jsonl");
        // Blank padding lines of 1000 spaces: about 1.2 MB in all.
        let mut lines = vec![session_line(VERSION, T0)];
        lines.extend(std::iter::repeat_n(" ".repeat(1000), 1_200));
        lines.push(candle_line(T0, 100.0, ""));
        write_lines(&path, &lines);
        let mut file = LiveSignalFile::new(&path);
        let first = poll_ok(&mut file);
        assert!(first.more_pending);
        assert_eq!(first.new_candles, 0);
        let second = poll_ok(&mut file);
        assert!(!second.more_pending);
        assert_eq!(second.new_candles, 1);
    }

    #[test]
    fn truncated_file_is_read_from_the_start() {
        let dir = TempDir::new("truncate");
        let path = dir.file("a.live.jsonl");
        write_lines(
            &path,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, ""),
                candle_line(T0 + H1, 101.0, ""),
            ],
        );
        let mut file = LiveSignalFile::new(&path);
        poll_ok(&mut file);
        assert_eq!(file.newest().expect("newest").candle.t, T0 + H1);

        write_lines(
            &path,
            &[session_line(VERSION, T0 + 9), candle_line(T0, 99.0, "")],
        );
        let report = poll_ok(&mut file);
        assert_eq!(report.new_candles, 1);
        assert_eq!(file.newest().expect("newest").candle.t, T0);
        assert_eq!(file.session().expect("session").started_at, T0 + 9);
    }

    #[test]
    fn replaced_file_is_read_from_the_start() {
        let dir = TempDir::new("replace");
        let path = dir.file("a.live.jsonl");
        write_lines(
            &path,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, ""),
                candle_line(T0 + H1, 101.0, ""),
                candle_line(T0 + 2 * H1, 101.0, ""),
            ],
        );
        let mut file = LiveSignalFile::new(&path);
        poll_ok(&mut file);

        // A longer replacement with a different first line, written in place.
        let other = "0".repeat(64);
        write_lines(
            &path,
            &[
                session_line(&other, T0 + 1),
                candle_line(T0 + 5 * H1, 100.0, ""),
                candle_line(T0 + 6 * H1, 100.0, ""),
                candle_line(T0 + 7 * H1, 100.0, ""),
                candle_line(T0 + 8 * H1, 100.0, ""),
            ],
        );
        poll_ok(&mut file);
        assert_eq!(file.session().expect("session").version, other);
        assert_eq!(file.newest().expect("newest").candle.t, T0 + 8 * H1);
    }

    #[test]
    fn non_regular_path_is_an_error_not_a_panic() {
        let dir = TempDir::new("notfile");
        let mut file = LiveSignalFile::new(dir.0.clone());
        assert!(file.poll(POLL_AT).is_err());
        let mut missing = LiveSignalFile::new(dir.file("missing.live.jsonl"));
        assert!(missing.poll(POLL_AT).is_err());
    }

    // ---- inbox -------------------------------------------------------------

    #[test]
    fn inbox_returns_each_newest_candle_once() {
        let dir = TempDir::new("inbox");
        let path = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        write_lines(
            &path,
            &[session_line(VERSION, T0), candle_line(T0, 100.0, "")],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);

        let first = inbox.poll(POLL_AT).expect("poll");
        assert_eq!(first.candles.len(), 1);
        assert_eq!(first.files.len(), 1);
        assert_eq!(
            first.files[0].strategy.as_deref(),
            Some("EmaTrendFollowing")
        );
        assert_eq!(first.files[0].last_candle_time, Some(T0));
        assert_eq!(first.files[0].last_evaluated_at, Some(T0 + H1 + 1_000));

        assert!(inbox.poll(POLL_AT).expect("poll").candles.is_empty());

        append(
            &path,
            &format!("{}\n", candle_line(T0 + H1, 101.0, LONG_ENTRY)),
        );
        let third = inbox.poll(POLL_AT).expect("poll");
        assert_eq!(third.candles.len(), 1);
        assert_eq!(third.candles[0].candle.t, T0 + H1);
    }

    #[test]
    fn inbox_skips_other_names_directories_and_symlinks() {
        let dir = TempDir::new("filter");
        write_lines(&dir.file("a.live.jsonl"), &[session_line(VERSION, T0)]);
        write_lines(&dir.file("notes.jsonl"), &[session_line(VERSION, T0)]);
        write_lines(&dir.file("b.live.json"), &[session_line(VERSION, T0)]);
        std::fs::create_dir_all(dir.file("c.live.jsonl")).expect("dir");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.file("a.live.jsonl"), dir.file("link.live.jsonl"))
                .expect("symlink");
        }

        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(POLL_AT).expect("poll");
        assert_eq!(update.files.len(), 1);
        assert!(update.files[0].path.ends_with("a.live.jsonl"));
    }

    #[test]
    fn inbox_reads_at_most_fifty_files() {
        let dir = TempDir::new("cap");
        for i in 0..55 {
            write_lines(
                &dir.file(&format!("s{i:02}.live.jsonl")),
                &[session_line(VERSION, T0)],
            );
        }
        let mut inbox = LiveSignalInbox::new(&dir.0);
        assert_eq!(inbox.poll(POLL_AT).expect("poll").files.len(), 50);
    }

    #[test]
    fn missing_folder_is_empty() {
        let dir = TempDir::new("nofolder");
        let mut inbox = LiveSignalInbox::new(dir.file("absent"));
        assert_eq!(
            inbox.poll(POLL_AT).expect("poll"),
            LiveInboxUpdate::default()
        );
    }

    #[test]
    fn file_replaced_by_a_directory_drops_out_of_the_listing() {
        let dir = TempDir::new("problem");
        let path = dir.file("a.live.jsonl");
        write_lines(
            &path,
            &[session_line(VERSION, T0), candle_line(T0, 100.0, "")],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        inbox.poll(POLL_AT).expect("poll");
        // Make the file look replaced by a directory of the same name: poll fails.
        std::fs::remove_file(&path).expect("remove");
        std::fs::create_dir_all(&path).expect("dir");
        let update = inbox.poll(POLL_AT).expect("poll");
        assert!(update.candles.is_empty());
        assert!(update.files.is_empty(), "directories are not listed");
    }

    // ---- settings ----------------------------------------------------------

    #[test]
    fn settings_round_trip_and_missing_file_is_default() {
        let dir = TempDir::new("settings");
        let path = dir.file("live-link.json");
        assert_eq!(
            LiveLinkSettings::load(&path).expect("missing"),
            LiveLinkSettings::default()
        );

        let settings = LiveLinkSettings {
            folder: Some(dir.0.join("signals")),
            approvals: vec![approval()],
            decided: vec![
                "sig1|EmaTrendFollowing|0123456789ab|BTC/USDT:USDT|1h|0|long|entry".to_owned(),
            ],
            stuck: vec![StuckExitRecord {
                strategy: "EmaTrendFollowing".to_owned(),
                pair: "BTC/USDT:USDT".to_owned(),
                timeframe: "1h".to_owned(),
                side: SignalSide::Long,
                reason: "the candle is too old to act on".to_owned(),
            }],
        };
        settings.save(&path).expect("save");
        assert_eq!(LiveLinkSettings::load(&path).expect("load"), settings);
        assert!(!dir.file("live-link.json.tmp").exists());
    }

    #[test]
    fn unreadable_settings_fail_closed() {
        let dir = TempDir::new("badsettings");
        let path = dir.file("live-link.json");
        std::fs::write(&path, b"{ not json").expect("write");
        assert!(matches!(
            LiveLinkSettings::load(&path),
            Err(LiveLinkError::Format(_))
        ));
        let (settings, error) = LiveLinkSettings::load_or_default(&path);
        assert!(error.is_some());
        assert!(settings.approvals.is_empty());
        assert!(settings.folder.is_none());

        let as_dir = dir.file("as-dir");
        std::fs::create_dir_all(&as_dir).expect("dir");
        assert!(matches!(
            LiveLinkSettings::load(&as_dir),
            Err(LiveLinkError::Io { .. })
        ));
    }

    #[test]
    fn settings_without_fields_load_with_defaults() {
        let dir = TempDir::new("defaults");
        let path = dir.file("live-link.json");
        std::fs::write(&path, b"{}").expect("write");
        assert_eq!(
            LiveLinkSettings::load(&path).expect("load"),
            LiveLinkSettings::default()
        );
    }

    // ---- decisions ---------------------------------------------------------

    #[test]
    fn entry_is_placed_when_every_check_passes() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let s = session();
        let decisions = decide(&c, &s, Some(&approval()), &ctx(&no_keys), now_for(T0));
        assert_eq!(decisions.len(), 1);
        let Decision::PlaceEntry {
            key,
            side,
            notional_cents,
            stop_ratio,
        } = &decisions[0]
        else {
            panic!("expected an entry, got {:?}", decisions[0]);
        };
        assert_eq!(
            key,
            &format!(
                "sig1|EmaTrendFollowing|{}|BTC/USDT:USDT|1h|{T0}|long|entry",
                &VERSION[..12]
            )
        );
        assert_eq!(*side, SignalSide::Long);
        assert_eq!(*notional_cents, 10_000);
        assert!((stop_ratio - 0.06).abs() < 1e-12);
    }

    #[test]
    fn heartbeat_candle_has_no_decisions() {
        let c = candle(T0, vec![]);
        assert!(
            decide(
                &c,
                &session(),
                Some(&approval()),
                &ctx(&no_keys),
                now_for(T0)
            )
            .is_empty()
        );
    }

    #[test]
    fn duplicate_signals_on_one_candle_are_decided_once() {
        let entry = signal(SignalSide::Long, SignalKind::Entry);
        let c = candle(T0, vec![entry.clone(), entry]);
        let decisions = decide(
            &c,
            &session(),
            Some(&approval()),
            &ctx(&no_keys),
            now_for(T0),
        );
        assert_eq!(decisions.len(), 1);
    }

    #[test]
    fn exits_come_before_entries_and_same_side_entry_is_refused() {
        let c = candle(
            T0,
            vec![
                signal(SignalSide::Long, SignalKind::Entry),
                signal(SignalSide::Long, SignalKind::Exit),
            ],
        );
        let owner = keyed_owner();
        let mut context = ctx(&no_keys);
        context.position = owner;
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert!(matches!(decisions[0], Decision::CloseOwn { .. }));
        assert!(matches!(
            decisions[1],
            Decision::Refuse {
                reason: RefusalReason::ExitSameCandle,
                kind: SignalKind::Entry,
                ..
            }
        ));
    }

    #[test]
    fn opposite_entry_waits_for_the_open_position_to_close() {
        let c = candle(
            T0,
            vec![
                signal(SignalSide::Short, SignalKind::Entry),
                signal(SignalSide::Long, SignalKind::Exit),
            ],
        );
        let mut context = ctx(&no_keys);
        context.position = keyed_owner();
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        let mut s = session();
        s.can_short = true;
        let decisions_short = decide(&c, &s, Some(&approval()), &context, now_for(T0));
        assert!(matches!(decisions[0], Decision::CloseOwn { .. }));
        assert!(matches!(
            decisions_short[1],
            Decision::Refuse {
                reason: RefusalReason::WaitingForClose,
                ..
            }
        ));
    }

    #[test]
    fn opposite_entry_is_allowed_when_flat() {
        let c = candle(
            T0,
            vec![
                signal(SignalSide::Short, SignalKind::Entry),
                signal(SignalSide::Long, SignalKind::Exit),
            ],
        );
        let mut s = session();
        s.can_short = true;
        let decisions = decide(&c, &s, Some(&approval()), &ctx(&no_keys), now_for(T0));
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            decisions[0],
            Decision::PlaceEntry {
                side: SignalSide::Short,
                ..
            }
        ));
    }

    #[test]
    fn show_only_shows_and_places_nothing() {
        let mut show = approval();
        show.mode = ApprovalMode::ShowOnly;
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let decisions = decide(&c, &session(), Some(&show), &ctx(&no_keys), now_for(T0));
        assert!(matches!(
            decisions[0],
            Decision::ShowOnly {
                side: SignalSide::Long,
                kind: SignalKind::Entry,
                ..
            }
        ));
    }

    #[test]
    fn missing_or_other_approval_refuses_entry() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let mut other_pair = approval();
        other_pair.pair = "ETH/USDT:USDT".to_owned();
        let mut other_tf = approval();
        other_tf.timeframe = "4h".to_owned();
        for approval in [None, Some(&other_pair), Some(&other_tf)] {
            let decisions = decide(&c, &session(), approval, &ctx(&no_keys), now_for(T0));
            assert!(matches!(
                decisions[0],
                Decision::Refuse {
                    reason: RefusalReason::NotApproved,
                    ..
                }
            ));
        }
    }

    #[test]
    fn candle_closed_before_approval_is_refused() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let mut late_approval = approval();
        late_approval.approved_at = T0 + H1;
        let decisions = decide(
            &c,
            &session(),
            Some(&late_approval),
            &ctx(&no_keys),
            now_for(T0),
        );
        assert!(matches!(
            decisions[0],
            Decision::Refuse {
                reason: RefusalReason::CandleBeforeApproval,
                ..
            }
        ));
    }

    fn refusal(decisions: &[Decision]) -> RefusalReason {
        match decisions.first() {
            Some(Decision::Refuse { reason, .. }) => *reason,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn changed_version_is_refused_for_entries() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let mut s = session();
        s.version = "f".repeat(64);
        let decisions = decide(&c, &s, Some(&approval()), &ctx(&no_keys), now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::VersionChanged);
    }

    #[test]
    fn biased_and_unchecked_lookahead_refuse_entries() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        for (status, reason) in [
            (LookaheadStatus::Biased, RefusalReason::LookaheadBiased),
            (
                LookaheadStatus::Unchecked,
                RefusalReason::LookaheadUnchecked,
            ),
        ] {
            let mut s = session();
            s.lookahead = status;
            let decisions = decide(&c, &s, Some(&approval()), &ctx(&no_keys), now_for(T0));
            assert_eq!(refusal(&decisions), reason);
        }
    }

    #[test]
    fn late_and_future_candles_are_refused() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        // Entry age limit is min(1h / 4, 5 min) = 5 min.
        let decisions = decide(
            &c,
            &session(),
            Some(&approval()),
            &ctx(&no_keys),
            T0 + H1 + 5 * 60_000 + 1,
        );
        assert_eq!(refusal(&decisions), RefusalReason::TooOld);
        let decisions = decide(
            &c,
            &session(),
            Some(&approval()),
            &ctx(&no_keys),
            T0 + H1 + 5 * 60_000,
        );
        assert!(matches!(decisions[0], Decision::PlaceEntry { .. }));

        let decisions = decide(
            &c,
            &session(),
            Some(&approval()),
            &ctx(&no_keys),
            T0 + H1 - 5_001,
        );
        assert_eq!(refusal(&decisions), RefusalReason::InFuture);
        let decisions = decide(
            &c,
            &session(),
            Some(&approval()),
            &ctx(&no_keys),
            T0 + H1 - 5_000,
        );
        assert!(!matches!(
            decisions[0],
            Decision::Refuse {
                reason: RefusalReason::InFuture,
                ..
            }
        ));
    }

    #[test]
    fn short_needs_can_short() {
        let c = candle(T0, vec![signal(SignalSide::Short, SignalKind::Entry)]);
        let decisions = decide(
            &c,
            &session(),
            Some(&approval()),
            &ctx(&no_keys),
            now_for(T0),
        );
        assert_eq!(refusal(&decisions), RefusalReason::ShortNotAllowed);
    }

    #[test]
    fn missing_limits_refuse_entries() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        for (daily, size) in [(false, true), (true, false), (false, false)] {
            let mut context = ctx(&no_keys);
            context.daily_loss_limit_set = daily;
            context.max_order_size_set = size;
            let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
            assert_eq!(refusal(&decisions), RefusalReason::MissingLimits);
        }
    }

    #[test]
    fn open_position_and_working_orders_refuse_entries() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let mut context = ctx(&no_keys);
        context.position = PositionOwner::Other;
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::OpenPosition);

        let mut context = ctx(&no_keys);
        context.has_working_orders = true;
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::WorkingOrder);
    }

    #[test]
    fn price_must_be_known_and_within_two_percent() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let mut context = ctx(&no_keys);
        context.price = None;
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::PriceUnknown);

        let mut context = ctx(&no_keys);
        context.price = Some(102.0 + 1e-9);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::PriceAway);

        let mut context = ctx(&no_keys);
        context.price = Some(f64::NAN);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::PriceUnknown);

        let mut context = ctx(&no_keys);
        context.price = Some(98.0);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert!(matches!(decisions[0], Decision::PlaceEntry { .. }));
    }

    #[test]
    fn used_key_is_never_sent_again() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let used = |_: &str| true;
        let decisions = decide(&c, &session(), Some(&approval()), &ctx(&used), now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::AlreadySent);
    }

    #[test]
    fn exit_closes_own_position_even_when_entry_rules_fail() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);
        let mut s = session();
        s.version = "f".repeat(64);
        s.lookahead = LookaheadStatus::Biased;
        let mut context = ctx(&no_keys);
        context.daily_loss_limit_set = false;
        context.position = keyed_owner();
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &s, None, &context, now_for(T0));
        assert!(matches!(decisions.as_slice(), [Decision::CloseOwn { .. }]));
    }

    #[test]
    fn exit_is_refused_when_the_candle_is_older_than_one_timeframe() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);
        let mut context = ctx(&no_keys);
        context.position = keyed_owner();
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &session(), Some(&approval()), &context, T0 + 2 * H1 + 1);
        assert_eq!(refusal(&decisions), RefusalReason::TooOld);
        let decisions = decide(&c, &session(), Some(&approval()), &context, T0 + 2 * H1);
        assert!(matches!(decisions[0], Decision::CloseOwn { .. }));
    }

    #[test]
    fn exit_on_a_mixed_position_is_left_alone_and_said_so() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);
        let mut context = ctx(&no_keys);
        context.position = PositionOwner::Mixed {
            order_key: "sig1|EmaTrendFollowing|x|BTC/USDT:USDT|1h|0|long|entry".to_owned(),
        };
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::MixedPosition);
    }

    #[test]
    fn exit_on_a_position_nobody_keyed_is_refused() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);
        let mut context = ctx(&no_keys);
        context.position = PositionOwner::Other;
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &session(), Some(&approval()), &context, now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::NotOwnPosition);
    }

    #[test]
    fn exit_without_a_matching_position_does_nothing() {
        let c = candle(T0, vec![signal(SignalSide::Short, SignalKind::Exit)]);
        let mut context = ctx(&no_keys);
        context.position = keyed_owner();
        context.position_side = Some(SignalSide::Long);
        assert!(decide(&c, &session(), Some(&approval()), &context, now_for(T0)).is_empty());
        let flat = ctx(&no_keys);
        assert!(decide(&c, &session(), Some(&approval()), &flat, now_for(T0)).is_empty());
    }

    #[test]
    fn live_account_refuses_entries_from_a_source_other_than_binance_usdm() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let mut s = session();
        s.source = "demo-feed".to_owned();
        let mut context = ctx(&no_keys);
        context.live_account = true;
        let live = decide(&c, &s, Some(&approval()), &context, now_for(T0));
        assert!(matches!(
            live[0],
            Decision::Refuse {
                reason: RefusalReason::NotLiveSource,
                ..
            }
        ));
        context.live_account = false;
        let practice = decide(&c, &s, Some(&approval()), &context, now_for(T0));
        assert!(matches!(practice[0], Decision::PlaceEntry { .. }));
    }

    #[test]
    fn live_account_still_closes_an_own_position_from_any_source() {
        let c = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);
        let mut s = session();
        s.source = "demo-feed".to_owned();
        let mut context = ctx(&no_keys);
        context.live_account = true;
        context.position = keyed_owner();
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&c, &s, Some(&approval()), &context, now_for(T0));
        assert!(matches!(decisions[0], Decision::CloseOwn { .. }));
    }

    #[test]
    fn strategy_name_is_read_from_a_signal_key_only() {
        assert_eq!(
            strategy_of_key("sig1|EmaTrendFollowing|0123456789ab|BTC/USDT:USDT|1h|0|long|entry"),
            Some("EmaTrendFollowing")
        );
        assert_eq!(strategy_of_key("manual|EmaTrendFollowing"), None);
        assert_eq!(strategy_of_key("sig1|bad name|x"), None);
        assert_eq!(strategy_of_key("sig1"), None);
    }

    #[test]
    fn worker_is_late_two_minutes_after_the_next_candle_closed() {
        let mut status = LiveFileStatus {
            path: PathBuf::from("a.live.jsonl"),
            strategy: None,
            version: None,
            pair: None,
            timeframe: Some(Timeframe::H1),
            lookahead: None,
            last_candle_time: Some(T0),
            last_evaluated_at: None,
            malformed_lines: 0,
            problem: None,
            entry_block: None,
        };
        let limit = T0 + 2 * H1 + 2 * 60_000;
        assert!(!worker_is_late(&status, limit));
        assert!(worker_is_late(&status, limit + 1));
        status.last_candle_time = None;
        assert!(!worker_is_late(&status, limit + 1));
    }

    #[test]
    fn pairs_match_only_binance_usdt_linear_perpetual() {
        use exchange::{Ticker, TickerInfo};
        let ticker = |symbol: &str, exchange: Exchange| {
            TickerInfo::new(Ticker::new(symbol, exchange), 0.1, 0.001, None)
        };
        let btc = ticker("BTCUSDT", Exchange::BinanceLinear);
        assert!(pair_matches_ticker("BTC/USDT:USDT", &btc));
        assert!(!pair_matches_ticker(
            "BTC/USDT:USDT",
            &ticker("BTCUSDC", Exchange::BinanceLinear)
        ));
        assert!(!pair_matches_ticker(
            "BTC/USDT:USDT",
            &ticker("BTCUSDT_260327", Exchange::BinanceLinear)
        ));
        assert!(!pair_matches_ticker(
            "BTC/USDT:USDT",
            &ticker("BTCUSDT", Exchange::BybitLinear)
        ));
        assert!(!pair_matches_ticker(
            "BTC/USDT:USDT",
            &ticker("BTCUSDT", Exchange::BinanceSpot)
        ));
        assert!(!pair_matches_ticker("BTC/USDT", &btc));
        assert!(!pair_matches_ticker("BTC/USDC:USDC", &btc));
        assert!(!pair_matches_ticker("ETH/USDT:USDT", &btc));
        assert!(!pair_matches_ticker("btc/usdt:usdt", &btc));
    }

    #[test]
    fn signal_key_matches_the_contract_format() {
        let c = candle(T0, vec![]);
        let key = signal_key(&session(), &c, &signal(SignalSide::Short, SignalKind::Exit));
        assert_eq!(
            key,
            format!("sig1|EmaTrendFollowing|0123456789ab|BTC/USDT:USDT|1h|{T0}|short|exit")
        );
    }

    // ---- restart with the same file ---------------------------------------

    #[test]
    fn restart_with_the_same_file_does_not_place_twice() {
        use crate::paper::{
            PaperConfig, PaperEngine, PaperMarketQuote, PaperOrderRequest, PaperOrderSide,
        };
        use exchange::unit::{Price, Qty};
        use exchange::{Ticker, TickerInfo, UnixMs};

        let dir = TempDir::new("restart");
        let path = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        write_lines(
            &path,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let instrument_ticker = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let instrument = instrument_ticker.instrument_id();
        let now = now_for(T0);
        let journal = dir.file("paper.json");

        let mut engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 0).expect("config"),
            UnixMs::from_millis(T0),
        )
        .expect("engine");
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(now),
                Price::from_f64(100.0),
            ))
            .expect("quote");

        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(POLL_AT).expect("poll");
        let event = update.candles.first().expect("candle");
        let key_used = |k: &str| engine.client_order_id(k).is_some();
        let context = AccountContext {
            price: Some(100.0),
            position: PositionOwner::Flat,
            position_side: None,
            has_working_orders: false,
            daily_loss_limit_set: true,
            max_order_size_set: true,
            live_account: false,
            key_used: &key_used,
        };
        let decisions = decide(
            &event.candle,
            &event.session,
            Some(&approval()),
            &context,
            now,
        );
        let Decision::PlaceEntry { key, .. } = &decisions[0] else {
            panic!("expected an entry, got {decisions:?}");
        };
        // 100 USD of notional at 100 USD per coin.
        let qty = Qty::from_f64(1.0);
        let request = PaperOrderRequest::market(instrument, PaperOrderSide::Buy, qty);
        engine
            .submit_order_idempotent(key.clone(), request, UnixMs::from_millis(now))
            .expect("submit");
        engine.save_journal_to_path(&journal).expect("save");
        let orders_before = engine.ledger().entries.len();

        // Restart: a new engine from the saved journal, and a new reader of the same file.
        let restarted = PaperEngine::load_journal_from_path(&journal).expect("load");
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(POLL_AT).expect("poll");
        let event = update.candles.first().expect("candle again");
        let key_used = |k: &str| restarted.client_order_id(k).is_some();
        let context = AccountContext {
            price: Some(100.0),
            position: PositionOwner::Flat,
            position_side: None,
            has_working_orders: false,
            daily_loss_limit_set: true,
            max_order_size_set: true,
            live_account: false,
            key_used: &key_used,
        };
        let decisions = decide(
            &event.candle,
            &event.session,
            Some(&approval()),
            &context,
            now,
        );
        assert_eq!(refusal(&decisions), RefusalReason::AlreadySent);
        assert_eq!(restarted.ledger().entries.len(), orders_before);
    }

    #[test]
    fn candle_dated_more_than_five_minutes_ahead_is_a_file_problem_and_not_delivered() {
        let dir = TempDir::new("future-file");
        let path = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        // The first candle closed a minute ago; the second closes an hour from now.
        let now = T0 + H1 + 60_000;
        write_lines(
            &path,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, LONG_ENTRY),
                candle_line(T0 + H1, 100.0, LONG_ENTRY),
            ],
        );
        let mut file = LiveSignalFile::new(&path);
        let report = file.poll(now).expect("poll");
        assert_eq!(report.malformed_lines, 1);
        assert_eq!(file.newest().expect("newest").candle.t, T0);
        assert!(file.status().problem.unwrap_or_default().contains("future"));

        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(now).expect("poll");
        assert_eq!(update.candles.len(), 1);
        assert_eq!(update.candles[0].candle.t, T0);
        // The later poll returns nothing new: the marker stayed at the first candle.
        assert!(inbox.poll(now).expect("poll").candles.is_empty());
    }

    #[test]
    fn two_files_for_one_row_drop_entries_but_keep_exits() {
        let dir = TempDir::new("two-files");
        let first = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        let second = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h_b.live.jsonl");
        write_lines(
            &first,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let other_version = session_line(&VERSION.replace('0', "1"), T0);
        write_lines(
            &second,
            &[
                other_version,
                candle_line(T0, 100.0, &format!("{LONG_ENTRY},{LONG_EXIT}")),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(T0 + H1 + 30_000).expect("poll");
        assert_eq!(update.files.len(), 2);
        assert!(
            update
                .files
                .iter()
                .all(|f| f.problem.as_deref().unwrap_or("").contains("two files"))
        );
        let kinds: Vec<SignalKind> = update
            .candles
            .iter()
            .flat_map(|e| e.candle.signals.iter().map(|s| s.kind))
            .collect();
        assert!(!kinds.contains(&SignalKind::Entry));
        assert!(kinds.contains(&SignalKind::Exit));
    }

    #[test]
    fn a_file_that_fell_behind_is_not_a_duplicate_and_its_candles_are_not_returned() {
        let dir = TempDir::new("behind");
        let behind = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        let fresh = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h_b.live.jsonl");
        write_lines(
            &behind,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        write_lines(
            &fresh,
            &[
                session_line(VERSION, T0),
                candle_line(T0 + H1, 101.0, LONG_EXIT),
            ],
        );
        // The first file's newest candle is more than two timeframes and two minutes old.
        let now = T0 + 3 * H1;
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(now).expect("poll");
        assert_eq!(update.candles.len(), 1, "{:?}", update.candles);
        assert_eq!(update.candles[0].path, fresh);
        assert_eq!(update.candles[0].candle.signals.len(), 1);
        assert_eq!(update.candles[0].candle.signals[0].kind, SignalKind::Exit);
        assert!(update.files.iter().all(|f| f.problem.is_none()));
    }

    #[test]
    fn a_file_that_fell_behind_is_read_when_no_fresher_file_holds_its_row() {
        let dir = TempDir::new("behind-alone");
        let behind = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        write_lines(
            &behind,
            &[
                session_line(VERSION, T0),
                candle_line(T0, 100.0, LONG_ENTRY),
            ],
        );
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(T0 + 3 * H1).expect("poll");
        assert_eq!(update.candles.len(), 1);
        assert_eq!(update.candles[0].path, behind);
    }

    #[test]
    fn only_the_newest_candle_of_a_long_file_is_returned() {
        let dir = TempDir::new("long");
        let path = dir.file("EmaTrendFollowing__BTC_USDT_USDT__1h.live.jsonl");
        let mut lines = vec![session_line(VERSION, T0)];
        // More than the 1 MiB one poll reads, so the file needs several reads.
        for k in 0..6_000u64 {
            lines.push(candle_line(T0 + k * H1, 100.0, ""));
        }
        write_lines(&path, &lines);
        let mut inbox = LiveSignalInbox::new(&dir.0);
        let update = inbox.poll(POLL_AT).expect("poll");
        assert_eq!(update.candles.len(), 1);
        assert_eq!(update.candles[0].candle.t, T0 + 5_999 * H1);
    }

    #[test]
    fn key_belongs_to_matches_strategy_pair_and_timeframe_for_any_version() {
        let session = session();
        let key = |strategy: &str, version: &str, pair: &str, tf: &str| {
            format!("sig1|{strategy}|{version}|{pair}|{tf}|{T0}|long|entry")
        };
        let short_version = &VERSION[..12];
        assert!(key_belongs_to(
            &key("EmaTrendFollowing", short_version, "BTC/USDT:USDT", "1h"),
            &session
        ));
        assert!(key_belongs_to(
            &key(
                "EmaTrendFollowing",
                "f".repeat(12).as_str(),
                "BTC/USDT:USDT",
                "1h"
            ),
            &session
        ));
        assert!(!key_belongs_to(
            &key("EmaTrendFollowing", short_version, "BTC/USDT:USDT", "4h"),
            &session
        ));
        assert!(!key_belongs_to(
            &key("EmaTrendFollowing", short_version, "ETH/USDT:USDT", "1h"),
            &session
        ));
        assert!(!key_belongs_to(
            &key("EmaTrend", short_version, "BTC/USDT:USDT", "1h"),
            &session
        ));
        assert!(!key_belongs_to("manual|EmaTrendFollowing", &session));
    }

    #[test]
    fn missing_data_is_deserialized_and_refuses_entries_but_allows_exits() {
        let dir = TempDir::new("missing-data");
        let path = dir.file("a.live.jsonl");
        let line = format!(
            r#"{{"type":"session","schema":"flowsurface-live-v1","strategy":"EmaTrendFollowing","version":"{VERSION}","pair":"BTC/USDT:USDT","timeframe":"1h","stoploss":-0.06,"can_short":false,"lookahead":{{"status":"clean"}},"minimal_roi":{{}},"trailing_stop":false,"not_modelled":[],"missing_data":["ETH/USDT:USDT 1h"],"source":"binance-usdm","started_at":{T0}}}"#
        );
        write_lines(&path, &[line]);
        let mut file = LiveSignalFile::new(&path);
        poll_ok(&mut file);
        let s = file.session().expect("session").clone();
        assert_eq!(s.missing_data, vec!["ETH/USDT:USDT 1h".to_owned()]);
        assert_eq!(s.entry_block_reason(), Some(RefusalReason::MissingData));

        let entry = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let decisions = decide(&entry, &s, Some(&approval()), &ctx(&no_keys), now_for(T0));
        assert_eq!(refusal(&decisions), RefusalReason::MissingData);

        let exit = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);
        let mut context = ctx(&no_keys);
        context.position = keyed_owner();
        context.position_side = Some(SignalSide::Long);
        let decisions = decide(&exit, &s, Some(&approval()), &context, now_for(T0));
        assert!(matches!(decisions.as_slice(), [Decision::CloseOwn { .. }]));
    }

    #[test]
    fn unmodelled_roi_and_trailing_stop_refuse_entries_but_allow_exits() {
        let entry = candle(T0, vec![signal(SignalSide::Long, SignalKind::Entry)]);
        let exit = candle(T0, vec![signal(SignalSide::Long, SignalKind::Exit)]);

        let mut with_roi = session();
        with_roi.minimal_roi.insert("0".to_owned(), 0.2);
        let mut with_trailing = session();
        with_trailing.trailing_stop = true;

        for s in [with_roi, with_trailing] {
            assert_eq!(
                s.entry_block_reason(),
                Some(RefusalReason::UnmodelledExitRules)
            );
            let decisions = decide(&entry, &s, Some(&approval()), &ctx(&no_keys), now_for(T0));
            assert_eq!(refusal(&decisions), RefusalReason::UnmodelledExitRules);

            let mut context = ctx(&no_keys);
            context.position = keyed_owner();
            context.position_side = Some(SignalSide::Long);
            let decisions = decide(&exit, &s, Some(&approval()), &context, now_for(T0));
            assert!(matches!(decisions.as_slice(), [Decision::CloseOwn { .. }]));
        }
    }

    fn session_line_with(exits: &str) -> String {
        format!(
            r#"{{"type":"session","schema":"flowsurface-live-v1","strategy":"EmaTrendFollowing","version":"{VERSION}","pair":"BTC/USDT:USDT","timeframe":"1h","stoploss":-0.06,"can_short":false,"lookahead":{{"status":"clean"}},"minimal_roi":{{"0":0.2,"60":0.05}},"trailing_stop":true{exits},"not_modelled":[],"missing_data":[],"source":"binance-usdm","started_at":{T0}}}"#
        )
    }

    fn read_session(line: String) -> (LiveSession, LiveFileStatus) {
        let dir = TempDir::new("exit-session");
        let path = dir.file("a.live.jsonl");
        write_lines(&path, &[line]);
        let mut file = LiveSignalFile::new(&path);
        poll_ok(&mut file);
        (file.session().expect("session").clone(), file.status())
    }

    #[test]
    fn new_session_line_carries_the_exit_settings_and_allows_entries() {
        let (s, status) = read_session(session_line_with(
            r#","trailing_stop_positive":0.02,"trailing_stop_positive_offset":0.05,"trailing_only_offset_is_reached":true,"ignore_roi_if_entry_signal":false"#,
        ));
        let rules = s.exit_rules.clone().expect("exit rules");
        assert_eq!(rules.roi, vec![(0, 0.2), (60, 0.05)]);
        assert!(rules.trailing_stop && rules.trailing_only_offset_is_reached);
        assert_eq!(rules.trailing_stop_positive, Some(0.02));
        assert_eq!(rules.trailing_stop_positive_offset, 0.05);
        assert!(!rules.ignore_roi_if_entry_signal);
        assert_eq!(s.entry_block_reason(), None);
        assert_eq!(status.entry_block, None);

        // A null positive distance means the stoploss distance is used.
        let (s, _) = read_session(session_line_with(
            r#","trailing_stop_positive":null,"trailing_stop_positive_offset":0,"trailing_only_offset_is_reached":false,"ignore_roi_if_entry_signal":true"#,
        ));
        let rules = s.exit_rules.expect("exit rules");
        assert_eq!(rules.trailing_stop_positive, None);
        assert!(rules.ignore_roi_if_entry_signal);
    }

    #[test]
    fn old_session_line_still_parses_and_blocks_only_the_entries_it_cannot_judge() {
        let (s, status) = read_session(session_line_with(""));
        assert_eq!(s.exit_rules, None);
        assert_eq!(
            s.entry_block_reason(),
            Some(RefusalReason::UnmodelledExitRules)
        );
        assert_eq!(status.entry_block, Some(RefusalReason::UnmodelledExitRules));

        // Invalid values (a positive distance of 1.5) leave the rules unknown too.
        let (s, status) = read_session(session_line_with(
            r#","trailing_stop_positive":1.5,"trailing_stop_positive_offset":0,"trailing_only_offset_is_reached":false,"ignore_roi_if_entry_signal":false"#,
        ));
        assert_eq!(s.exit_rules, None);
        assert_eq!(status.entry_block, Some(RefusalReason::UnmodelledExitRules));

        // A plain strategy without ROI or trailing stop never needed the settings.
        let mut plain = session();
        plain.minimal_roi.clear();
        plain.trailing_stop = false;
        assert_eq!(plain.entry_block_reason(), None);
    }

    fn exit_rules(roi: &[(u64, f64)], trailing: Option<(Option<f64>, f64, bool)>) -> LiveExitRules {
        let (positive, offset, only, on) = match trailing {
            Some((positive, offset, only)) => (positive, offset, only, true),
            None => (None, 0.0, false, false),
        };
        LiveExitRules {
            roi: roi.to_vec(),
            trailing_stop: on,
            stoploss: -0.05,
            trailing_stop_positive: positive,
            trailing_stop_positive_offset: offset,
            trailing_only_offset_is_reached: only,
            ignore_roi_if_entry_signal: false,
        }
    }

    fn hit(
        rules: &LiveExitRules,
        side: SignalSide,
        peak: f64,
        price: f64,
        minutes: u64,
    ) -> Option<ExitRuleKind> {
        exit_rule_hit(rules, side, 100.0, peak, price, minutes, 0.0, false)
    }

    #[test]
    fn roi_levels_are_checked_by_minutes_open_and_profit() {
        let rules = exit_rules(&[(0, 0.05), (60, 0.01)], None);
        assert_eq!(hit(&rules, SignalSide::Long, 100.0, 104.9, 30), None);
        assert_eq!(
            hit(&rules, SignalSide::Long, 100.0, 105.0, 30),
            Some(ExitRuleKind::Roi)
        );
        assert_eq!(hit(&rules, SignalSide::Long, 100.0, 101.0, 59), None);
        assert_eq!(
            hit(&rules, SignalSide::Long, 100.0, 101.0, 60),
            Some(ExitRuleKind::Roi)
        );
        let later = exit_rules(&[(10, 0.02)], None);
        assert_eq!(hit(&later, SignalSide::Long, 100.0, 110.0, 5), None);
        assert_eq!(
            hit(&later, SignalSide::Long, 100.0, 102.0, 10),
            Some(ExitRuleKind::Roi)
        );
    }

    #[test]
    fn roi_is_net_of_the_taker_fee_on_each_side() {
        let rules = exit_rules(&[(0, 0.02)], None);
        let at = |price: f64| {
            exit_rule_hit(
                &rules,
                SignalSide::Long,
                100.0,
                100.0,
                price,
                0,
                0.001,
                false,
            )
        };
        assert_eq!(at(102.0), None);
        assert_eq!(at(102.5), Some(ExitRuleKind::Roi));
    }

    #[test]
    fn short_positions_mirror_roi_and_trailing() {
        let rules = exit_rules(&[(0, 0.02)], None);
        assert_eq!(
            hit(&rules, SignalSide::Short, 100.0, 98.0, 0),
            Some(ExitRuleKind::Roi)
        );
        assert_eq!(hit(&rules, SignalSide::Short, 100.0, 98.1, 0), None);

        let trailing = exit_rules(&[], Some((None, 0.0, false)));
        // Peak (lowest) 90: the stop is 90 * 1.05 = 94.5.
        assert_eq!(
            hit(&trailing, SignalSide::Short, 90.0, 94.6, 0),
            Some(ExitRuleKind::TrailingStop)
        );
        assert_eq!(hit(&trailing, SignalSide::Short, 90.0, 94.4, 0), None);
    }

    #[test]
    fn trailing_stop_without_a_positive_distance_uses_the_stoploss_distance() {
        let rules = exit_rules(&[], Some((None, 0.0, false)));
        // Peak 110: the stop is 110 * 0.95 = 104.5.
        assert_eq!(
            hit(&rules, SignalSide::Long, 110.0, 104.4, 0),
            Some(ExitRuleKind::TrailingStop)
        );
        assert_eq!(hit(&rules, SignalSide::Long, 110.0, 104.6, 0), None);
        // The peak is the best price so far: a price above it moves the stop up.
        assert_eq!(hit(&rules, SignalSide::Long, 110.0, 120.0, 0), None);
        // A stop that is not better than the original stop is not a trailing exit.
        assert_eq!(hit(&rules, SignalSide::Long, 100.0, 94.9, 0), None);
    }

    #[test]
    fn positive_distance_applies_only_after_the_offset() {
        let rules = exit_rules(&[], Some((Some(0.02), 0.05, true)));
        // Peak 110 is past the 5% offset: the stop is 110 * 0.98 = 107.8.
        assert_eq!(
            hit(&rules, SignalSide::Long, 110.0, 107.7, 0),
            Some(ExitRuleKind::TrailingStop)
        );
        assert_eq!(hit(&rules, SignalSide::Long, 110.0, 108.0, 0), None);
        // Peak 103 is short of the offset: with only-offset there is no trailing stop at all.
        assert_eq!(hit(&rules, SignalSide::Long, 103.0, 99.0, 0), None);

        let not_only = exit_rules(&[], Some((Some(0.02), 0.05, false)));
        // Before the offset the stop follows the peak at the stoploss distance: 103 * 0.95.
        assert_eq!(
            hit(&not_only, SignalSide::Long, 103.0, 97.8, 0),
            Some(ExitRuleKind::TrailingStop)
        );
        assert_eq!(hit(&not_only, SignalSide::Long, 103.0, 98.0, 0), None);
    }

    #[test]
    fn stop_beats_roi_and_ignore_flag_holds_roi_back_only_for_a_known_entry() {
        let both = exit_rules(&[(0, 0.02)], Some((Some(0.02), 0.05, true)));
        assert_eq!(
            hit(&both, SignalSide::Long, 110.0, 107.7, 0),
            Some(ExitRuleKind::TrailingStop)
        );

        let mut ignore = exit_rules(&[(0, 0.02)], None);
        ignore.ignore_roi_if_entry_signal = true;
        let at =
            |now: bool| exit_rule_hit(&ignore, SignalSide::Long, 100.0, 100.0, 102.0, 0, 0.0, now);
        assert_eq!(at(true), None);
        assert_eq!(at(false), Some(ExitRuleKind::Roi));
    }

    #[test]
    fn unusable_prices_never_hit() {
        let rules = exit_rules(&[(0, 0.0)], Some((None, 0.0, false)));
        for bad in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert_eq!(hit(&rules, SignalSide::Long, 100.0, bad, 0), None);
            assert_eq!(
                exit_rule_hit(&rules, SignalSide::Long, 100.0, bad, 100.0, 0, 0.0, false),
                None
            );
        }
        assert_eq!(
            exit_rule_hit(
                &rules,
                SignalSide::Long,
                100.0,
                100.0,
                f64::NAN,
                0,
                0.0,
                false
            ),
            None
        );
    }
}
