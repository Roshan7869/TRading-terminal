//! Runs `export_batch.py --grid` for one Python strategy and reads back its
//! summary. The exporter decides what is valid and writes the exports; this
//! module builds the grid, starts the program with an argument list (never a
//! shell), reports its progress and stops it on request.

use super::dataset_io::CandleFile;
use super::signals::{ParamSpace, SignalHeader, SignalSet};
use super::workbench::same_market;
use exchange::UnixMs;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Most variants one export may make. The exporter refuses more.
pub const GRID_LIMIT: usize = 64;
const MAX_VALUES_PER_SETTING: usize = 64;
/// Plain exports read for the strategy list. More are passed over.
const MAX_HEADER_FILES: usize = 500;
const MAX_SUMMARY_BYTES: u64 = 16 * 1024 * 1024;
const MAX_OUTPUT_LINE_BYTES: u64 = 4 * 1024;
const KEPT_STDERR_BYTES: usize = 8 * 1024;
const MAX_MESSAGES: usize = 20;
const MESSAGE_CHARS: usize = 200;
const POLL: Duration = Duration::from_millis(100);
const STOP_GRACE: Duration = Duration::from_secs(5);
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const SUMMARY_FILE: &str = "summary-grid.json";
const SCRIPT_FILE: &str = "export_batch.py";
/// The only environment variables the exporter gets. No secrets are passed.
const KEPT_ENV: [&str; 6] = ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "SYSTEMROOT"];

#[derive(Debug, thiserror::Error)]
pub enum ExportRunError {
    #[error("Choose at least one setting and type the values to test.")]
    NothingToExport,
    #[error("These values make {0} variants. The limit is 64, so use fewer values.")]
    TooMany(usize),
    #[error("The Python program was not found at {0}. Check the path to your venv's python.")]
    MissingPython(String),
    #[error("The exporter script export_batch.py was not found in {0}.")]
    MissingScript(String),
    #[error("The algotrading folder was not found at {0}.")]
    MissingAlgotrading(String),
    #[error("The signals folder could not be used: {0}")]
    OutFolder(String),
    #[error("The settings could not be written for the exporter: {0}")]
    Grid(String),
    #[error("The Python program could not be started: {0}")]
    Start(String),
    #[error("The exporter stopped with an error: {0}")]
    Exporter(String),
    #[error(
        "The exporter did not write its summary. Check the Python program and the algotrading folder."
    )]
    NoSummary,
    #[error("The exporter's summary could not be read: {0}")]
    Summary(String),
    #[error("The export was stopped. Exports that had already finished were kept.")]
    Cancelled,
}

/// A Python strategy that has a plain export to learn its settings from.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportableStrategy {
    pub name: String,
    pub file: Option<String>,
    /// Pair and timeframe of the plain export, which matches the dataset.
    pub pair: String,
    pub timeframe: String,
    /// Open time of the plain export's first candle, in milliseconds.
    pub range_start: Option<u64>,
    /// Each tunable setting with its type, range and value in force. Stoploss
    /// comes last, as an extra setting every strategy offers.
    pub params: Vec<(String, ParamSpace, Value)>,
    pub stoploss: f64,
}

impl ExportableStrategy {
    /// The date range of the plain export as the exporter takes it, `YYYYMMDD-`.
    pub fn timerange(&self) -> Option<String> {
        let start = UnixMs::from_millis(self.range_start?).as_datetime_utc()?;
        Some(format!("{}-", start.format("%Y%m%d")))
    }
}

/// Plain exports in `signals_dir` for the candles' market, one per strategy
/// file. Variant exports are left out, and so are strategies with no settings.
pub fn exportable_strategies(
    signals_dir: &Path,
    candles: &CandleFile,
) -> Result<Vec<ExportableStrategy>, ExportRunError> {
    let mut found = Vec::new();
    for path in header_paths(signals_dir)? {
        let Some(header) = SignalSet::peek_header(&path) else {
            continue;
        };
        if !header.variant.is_empty()
            || header.param_space.is_empty()
            || header.strategy.trim().is_empty()
            || !same_market(&header.pair, &header.timeframe, candles, candles.timeframe)
        {
            continue;
        }
        found.push(strategy_from(&header));
    }
    found.sort_by(|a, b| (&a.name, &a.file, a.range_start).cmp(&(&b.name, &b.file, b.range_start)));
    found.dedup_by(|later, kept| later.name == kept.name && later.file == kept.file);
    Ok(found)
}

fn header_paths(dir: &Path) -> Result<Vec<PathBuf>, ExportRunError> {
    let entries = std::fs::read_dir(dir).map_err(|e| ExportRunError::OutFolder(e.to_string()))?;
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && !entry.file_name().to_string_lossy().contains("__v-")
        })
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths.truncate(MAX_HEADER_FILES);
    Ok(paths)
}

fn strategy_from(header: &SignalHeader) -> ExportableStrategy {
    let mut params: Vec<(String, ParamSpace, Value)> = header
        .param_space
        .iter()
        .map(|(name, space)| {
            let value = header
                .params
                .get(name)
                .cloned()
                .unwrap_or_else(|| space.default.clone());
            (name.clone(), space.clone(), value)
        })
        .collect();
    if !header.param_space.contains_key("stoploss") {
        let space = ParamSpace {
            kind: "real".to_owned(),
            low: Some(-1.0),
            high: Some(0.0),
            options: None,
            default: Value::from(header.stoploss),
        };
        params.push(("stoploss".to_owned(), space, Value::from(header.stoploss)));
    }
    ExportableStrategy {
        name: header.strategy.clone(),
        file: header.strategy_file.clone(),
        pair: header.pair.clone(),
        timeframe: header.timeframe.clone(),
        range_start: header.range.map(|range| range.start),
        params,
        stoploss: header.stoploss,
    }
}

/// Reads one comma-separated list of values for a setting. Empty text means
/// "keep the value in force" and gives an empty list. Repeats count once.
pub fn parse_values(space: &ParamSpace, text: &str) -> Result<Vec<Value>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut values: Vec<Value> = Vec::new();
    for item in text.split(',') {
        let item = item.trim();
        if item.is_empty() {
            return Err(
                "There is an empty place between commas. Remove the extra comma.".to_owned(),
            );
        }
        let value = parse_one(space, item)?;
        if !values.contains(&value) {
            values.push(value);
        }
        if values.len() > MAX_VALUES_PER_SETTING {
            return Err(format!(
                "Give at most {MAX_VALUES_PER_SETTING} values for one setting."
            ));
        }
    }
    Ok(values)
}

fn parse_one(space: &ParamSpace, item: &str) -> Result<Value, String> {
    match space.kind.as_str() {
        "int" => {
            let number: i64 = item
                .parse()
                .map_err(|_| format!("{item} is not a whole number."))?;
            check_range(space, number as f64, item)?;
            Ok(Value::from(number))
        }
        "decimal" | "real" => {
            let number: f64 = item
                .parse()
                .ok()
                .filter(|n: &f64| n.is_finite())
                .ok_or_else(|| format!("{item} is not a number."))?;
            check_range(space, number, item)?;
            Ok(Value::from(number))
        }
        "bool" => match item.to_ascii_lowercase().as_str() {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(format!("{item} is not true or false.")),
        },
        "categorical" => {
            let options = space.options.as_deref().unwrap_or_default();
            let typed = serde_json::from_str::<Value>(item)
                .unwrap_or_else(|_| Value::String(item.to_owned()));
            if options.contains(&typed) {
                return Ok(typed);
            }
            let listed = options
                .iter()
                .map(|option| match option {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!("{item} is not one of these: {listed}."))
        }
        _ => Err("This setting cannot be changed from here.".to_owned()),
    }
}

fn check_range(space: &ParamSpace, number: f64, item: &str) -> Result<(), String> {
    let low = space.low.unwrap_or(f64::NEG_INFINITY);
    let high = space.high.unwrap_or(f64::INFINITY);
    if number < low || number > high {
        return Err(format!(
            "{item} is outside the allowed range, which is {low} to {high}."
        ));
    }
    Ok(())
}

/// The `YYYYMMDD-` form of a plain export's start, for [`ExportJob::timerange`].
pub fn timerange_from_start(start_ms: u64) -> Option<String> {
    let start = UnixMs::from_millis(start_ms).as_datetime_utc()?;
    Some(format!("{}-", start.format("%Y%m%d")))
}

/// One grid for one strategy, as the exporter reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportJob {
    pub python: PathBuf,
    pub scripts_dir: PathBuf,
    pub algotrading: PathBuf,
    pub out_dir: PathBuf,
    pub strategy: String,
    pub strategy_file: Option<String>,
    pub pair: String,
    pub timeframe: String,
    pub timerange: Option<String>,
    /// Values to test per setting. Settings left out keep their value in force.
    pub params: BTreeMap<String, Vec<Value>>,
}

impl ExportJob {
    /// Number of variants: the product of the value counts. Zero when no
    /// setting is given.
    pub fn count(&self) -> usize {
        if self.params.is_empty() {
            return 0;
        }
        self.params
            .values()
            .fold(1usize, |acc, values| acc.saturating_mul(values.len()))
    }
}

/// What the exporter reports once it is done.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExportOutcome {
    pub ok: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Plain-English reasons for the variants that were not exported.
    pub messages: Vec<String>,
}

enum Piece {
    Progress(String),
    Done,
}

/// Runs the grid and returns the exporter's outcome. `progress` gets one short
/// line per finished variant. `should_cancel` is polled while the exporter
/// runs; when it turns true the exporter gets SIGTERM, then a kill after five
/// seconds. The child is also killed if this function returns early.
pub fn run_export(
    job: &ExportJob,
    mut progress: impl FnMut(&str),
    should_cancel: impl Fn() -> bool,
) -> Result<ExportOutcome, ExportRunError> {
    let count = job.count();
    if count == 0 {
        return Err(ExportRunError::NothingToExport);
    }
    if count > GRID_LIMIT {
        return Err(ExportRunError::TooMany(count));
    }
    check_paths(job)?;

    let started = SystemTime::now();
    let grid_dir = GridDir::create()?;
    let grid_path = grid_dir.path.join("grid.json");
    let grid = serde_json::json!({
        "strategy": job.strategy,
        "strategy_file": job.strategy_file,
        "params": job.params,
    });
    let grid_text =
        serde_json::to_string_pretty(&grid).map_err(|e| ExportRunError::Grid(e.to_string()))?;
    write_private(&grid_path, grid_text.as_bytes())
        .map_err(|e| ExportRunError::Grid(e.to_string()))?;

    let mut command = Command::new(&job.python);
    command
        .arg("-I")
        .arg(job.scripts_dir.join(SCRIPT_FILE))
        .arg("--algotrading")
        .arg(&job.algotrading)
        .arg("--out")
        .arg(&job.out_dir)
        .arg("--pairs")
        .arg(&job.pair)
        .arg("--timeframe")
        .arg(&job.timeframe)
        .arg("--grid")
        .arg(&grid_path);
    if let Some(range) = &job.timerange {
        command.arg("--timerange").arg(range);
    }
    command.env_clear();
    for key in KEPT_ENV {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    progress("Starting the exports");
    let child = command
        .spawn()
        .map_err(|e| ExportRunError::Start(e.to_string()))?;
    let mut child = ChildGuard::new(child);
    let stdout = child.child.stdout.take();
    let stderr = child.child.stderr.take();
    let (tx, rx) = mpsc::channel::<Piece>();
    let stderr_kept = Arc::new(Mutex::new(String::new()));

    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            if let Some(pipe) = stdout {
                pump(pipe, |line| {
                    if let Some(text) = line.trim().strip_prefix("PROGRESS ") {
                        let _ = tx.send(Piece::Progress(text.to_owned()));
                    }
                });
            }
            let _ = tx.send(Piece::Done);
        });
    }
    {
        let tx = tx.clone();
        let kept = Arc::clone(&stderr_kept);
        std::thread::spawn(move || {
            if let Some(pipe) = stderr {
                pump(pipe, |line| {
                    if let Ok(mut text) = kept.lock() {
                        // The reason comes last, so the oldest text goes first.
                        text.push_str(line);
                        let mut from = text.len().saturating_sub(KEPT_STDERR_BYTES);
                        while !text.is_char_boundary(from) {
                            from += 1;
                        }
                        text.drain(..from);
                    }
                });
            }
            let _ = tx.send(Piece::Done);
        });
    }
    drop(tx);

    let mut readers_done = 0usize;
    let mut cancelled = false;
    let mut exited_at: Option<Instant> = None;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(Piece::Progress(text)) => {
                if let Some(line) = progress_line(&text) {
                    progress(&line);
                }
            }
            Ok(Piece::Done) => readers_done += 1,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if exited_at.is_none() {
            if !cancelled && should_cancel() {
                cancelled = true;
                child.stop()?;
                exited_at = Some(Instant::now());
            } else if child.poll()?.is_some() {
                exited_at = Some(Instant::now());
            }
        }
        if let Some(at) = exited_at
            && (readers_done >= 2 || at.elapsed() >= DRAIN_GRACE)
        {
            break;
        }
    }
    if child.poll()?.is_none() {
        child.stop()?;
    }
    if cancelled {
        return Err(ExportRunError::Cancelled);
    }
    let code = child.status().and_then(|status| status.code());
    let summary = match code {
        Some(0) | Some(1) => Some(read_summary(&job.out_dir, started)),
        _ => None,
    };
    match summary {
        // Python itself exits with 1 when it fails before the first export.
        Some(result) if code == Some(0) || !matches!(result, Err(ExportRunError::NoSummary)) => {
            result
        }
        _ => {
            let kept = stderr_kept
                .lock()
                .map(|text| text.clone())
                .unwrap_or_default();
            let last = kept
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("no message was written");
            Err(ExportRunError::Exporter(
                cut(last, MESSAGE_CHARS).to_owned(),
            ))
        }
    }
}

fn check_paths(job: &ExportJob) -> Result<(), ExportRunError> {
    if !job.python.is_file() {
        return Err(ExportRunError::MissingPython(
            job.python.display().to_string(),
        ));
    }
    if !job.scripts_dir.join(SCRIPT_FILE).is_file() {
        return Err(ExportRunError::MissingScript(
            job.scripts_dir.display().to_string(),
        ));
    }
    if !job.algotrading.is_dir() {
        return Err(ExportRunError::MissingAlgotrading(
            job.algotrading.display().to_string(),
        ));
    }
    if !job.out_dir.is_dir() {
        return Err(ExportRunError::OutFolder(format!(
            "{} does not exist",
            job.out_dir.display()
        )));
    }
    Ok(())
}

fn read_summary(out_dir: &Path, started: SystemTime) -> Result<ExportOutcome, ExportRunError> {
    let path = out_dir.join(SUMMARY_FILE);
    let meta = std::fs::metadata(&path).map_err(|_| ExportRunError::NoSummary)?;
    // A summary left by an earlier run is not this run's result. The margin
    // allows for coarse file times.
    let since = started
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(started);
    let fresh = meta.modified().is_ok_and(|modified| modified >= since);
    if !fresh {
        return Err(ExportRunError::NoSummary);
    }
    if meta.len() > MAX_SUMMARY_BYTES {
        return Err(ExportRunError::Summary(
            "the summary is too large".to_owned(),
        ));
    }
    let bytes = std::fs::read(&path).map_err(|e| ExportRunError::Summary(e.to_string()))?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|e| ExportRunError::Summary(e.to_string()))?;
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .ok_or_else(|| ExportRunError::Summary("it has no list of results".to_owned()))?;
    let mut outcome = ExportOutcome::default();
    for result in results {
        let status = result
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match status {
            "ok" => outcome.ok += 1,
            "skipped" => outcome.skipped += 1,
            _ => outcome.failed += 1,
        }
        if status != "ok" && outcome.messages.len() < MAX_MESSAGES {
            let strategy = result
                .get("strategy")
                .and_then(Value::as_str)
                .unwrap_or("strategy");
            let variant = result
                .get("variant")
                .filter(|v| v.is_object())
                .map_or_else(String::new, |v| format!(" [{}]", variant_text(v)));
            let reason = result
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("no reason was given");
            outcome.messages.push(format!(
                "{strategy}{variant}: {}",
                cut(reason, MESSAGE_CHARS)
            ));
        }
    }
    Ok(outcome)
}

fn variant_text(value: &Value) -> String {
    value
        .as_object()
        .map(|map| {
            map.iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// "3/12 ok ..." from the exporter becomes "3 of 12 done".
fn progress_line(text: &str) -> Option<String> {
    let first = text.split_whitespace().next()?;
    let (done, total) = first.split_once('/')?;
    let done: usize = done.parse().ok()?;
    let total: usize = total.parse().ok()?;
    Some(format!("{done} of {total} done"))
}

/// Reads lines as they come, without ever holding more than one line. Reading
/// to the end keeps the child from blocking on a full pipe.
fn pump(pipe: impl Read, mut on_line: impl FnMut(&str)) {
    let mut reader = BufReader::new(pipe);
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut reader)
            .take(MAX_OUTPUT_LINE_BYTES)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => break,
            Ok(_) => on_line(&String::from_utf8_lossy(&line)),
        }
    }
}

/// The longest prefix of `text` that fits in `max` bytes, on a character boundary.
fn cut(text: &str, max: usize) -> &str {
    let mut end = max.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(..end).unwrap_or_default()
}

struct ChildGuard {
    child: Child,
    status: Option<ExitStatus>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            status: None,
        }
    }

    fn status(&self) -> Option<ExitStatus> {
        self.status
    }

    /// The exit status once the child has exited, without waiting.
    fn poll(&mut self) -> Result<Option<ExitStatus>, ExportRunError> {
        if self.status.is_none() {
            self.status = self
                .child
                .try_wait()
                .map_err(|e| ExportRunError::Exporter(e.to_string()))?;
        }
        Ok(self.status)
    }

    /// SIGTERM, then up to five seconds for the exporter to stop its work,
    /// then a kill.
    fn stop(&mut self) -> Result<(), ExportRunError> {
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .arg("-TERM")
                .arg(self.child.id().to_string())
                .status();
        }
        let deadline = Instant::now() + STOP_GRACE;
        while self.poll()?.is_none() && Instant::now() < deadline {
            std::thread::sleep(POLL / 2);
        }
        if self.status.is_none() {
            let _ = self.child.kill();
            self.status = self.child.wait().ok();
        }
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// A private folder for the grid file, removed when the run ends.
struct GridDir {
    path: PathBuf,
}

impl GridDir {
    fn create() -> Result<Self, ExportRunError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path =
            std::env::temp_dir().join(format!("flowsurface-export-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&path).map_err(|e| ExportRunError::Grid(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| ExportRunError::Grid(e.to_string()))?;
        }
        Ok(Self { path })
    }
}

impl Drop for GridDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::dataset_io::DataMarket;
    use exchange::Timeframe;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};

    const JAN_2024_MS: u64 = 1_704_067_200_000;

    fn int_space(low: f64, high: f64) -> ParamSpace {
        ParamSpace {
            kind: "int".to_owned(),
            low: Some(low),
            high: Some(high),
            options: None,
            default: json!(9),
        }
    }

    fn candles(symbol: &str, market: DataMarket) -> CandleFile {
        CandleFile {
            path: PathBuf::from("/unused/candles.feather"),
            pair: "BTC/USDT:USDT".to_owned(),
            symbol: symbol.to_owned(),
            timeframe: Timeframe::H1,
            market,
            size_bytes: 0,
            funding_path: None,
        }
    }

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "export-runner-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn header_line(pair: &str, variant: &str, param_space: &str) -> String {
        format!(
            r#"{{"schema":"flowsurface-signals-v1","strategy":"EmaTrend","strategy_file":"ema.py","strategy_sha256":"x","algotrading_revision":"r","pair":"{pair}","timeframe":"1h","stoploss":-0.1,"range":{{"start":{JAN_2024_MS},"end":1704153600000}},"lookahead":{{"status":"clean"}},"params":{{"ema_fast":7}},"variant":{variant},"param_space":{param_space}}}"#
        )
    }

    const PLAIN_SPACE: &str = r#"{"ema_fast":{"type":"int","low":2,"high":50,"default":9}}"#;

    #[test]
    fn parses_a_list_and_keeps_ints_as_ints() {
        let parsed = parse_values(&int_space(2.0, 50.0), "7, 9, 7").expect("valid");
        assert_eq!(parsed, vec![json!(7), json!(9)]);
    }

    #[test]
    fn empty_text_keeps_the_current_value() {
        assert_eq!(
            parse_values(&int_space(2.0, 50.0), "  ").expect("valid"),
            Vec::<Value>::new()
        );
    }

    #[test]
    fn rejects_decimals_for_whole_numbers_and_values_out_of_range() {
        let space = int_space(2.0, 50.0);
        assert_eq!(
            parse_values(&space, "7.5").unwrap_err(),
            "7.5 is not a whole number."
        );
        assert!(
            parse_values(&space, "1")
                .unwrap_err()
                .contains("outside the allowed range")
        );
        assert!(
            parse_values(&space, "51")
                .unwrap_err()
                .contains("outside the allowed range")
        );
        assert!(
            parse_values(&space, "7,,9")
                .unwrap_err()
                .contains("empty place")
        );
    }

    #[test]
    fn decimals_and_booleans_parse_and_bad_text_is_refused() {
        let real = ParamSpace {
            kind: "real".to_owned(),
            low: Some(-1.0),
            high: Some(0.0),
            options: None,
            default: json!(-0.1),
        };
        assert_eq!(
            parse_values(&real, "-0.05").expect("valid"),
            vec![json!(-0.05)]
        );
        assert!(
            parse_values(&real, "nan")
                .unwrap_err()
                .contains("not a number")
        );
        let flag = ParamSpace {
            kind: "bool".to_owned(),
            ..ParamSpace::default()
        };
        assert_eq!(
            parse_values(&flag, "true, FALSE").expect("valid"),
            vec![json!(true), json!(false)]
        );
        assert!(
            parse_values(&flag, "yes")
                .unwrap_err()
                .contains("true or false")
        );
    }

    #[test]
    fn categorical_values_must_be_listed_options() {
        let space = ParamSpace {
            kind: "categorical".to_owned(),
            options: Some(vec![json!("fast"), json!("slow"), json!(3)]),
            ..ParamSpace::default()
        };
        assert_eq!(
            parse_values(&space, "fast, 3").expect("valid"),
            vec![json!("fast"), json!(3)]
        );
        let error = parse_values(&space, "medium").unwrap_err();
        assert!(error.contains("fast, slow, 3"), "{error}");
    }

    #[test]
    fn more_than_the_value_limit_is_refused() {
        let text = (0..65).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
        let error = parse_values(&int_space(0.0, 100.0), &text).unwrap_err();
        assert!(error.contains("at most 64"), "{error}");
    }

    #[test]
    fn job_count_is_the_product_of_the_value_counts() {
        let mut job = job_fixture();
        assert_eq!(job.count(), 0);
        job.params
            .insert("ema_fast".to_owned(), vec![json!(7), json!(9)]);
        job.params.insert(
            "stoploss".to_owned(),
            vec![json!(-0.1), json!(-0.2), json!(-0.3)],
        );
        assert_eq!(job.count(), 6);
        job.params.insert("empty".to_owned(), Vec::new());
        assert_eq!(job.count(), 0);
    }

    #[test]
    fn exportable_strategies_read_only_plain_exports_for_the_market() {
        let dir = unique_dir("list");
        let write = |name: &str, text: String| {
            std::fs::write(dir.join(name), text).expect("write");
        };
        write(
            "plain.jsonl",
            format!("{}\n", header_line("BTC/USDT:USDT", "{}", PLAIN_SPACE)),
        );
        write(
            "variant.jsonl",
            format!(
                "{}\n",
                header_line("BTC/USDT:USDT", r#"{"ema_fast":7}"#, PLAIN_SPACE)
            ),
        );
        write(
            "other-pair.jsonl",
            format!("{}\n", header_line("ETH/USDT:USDT", "{}", PLAIN_SPACE)),
        );
        write(
            "no-settings.jsonl",
            format!("{}\n", header_line("BTC/USDT:USDT", "{}", "{}")),
        );
        write("broken.jsonl", "not json\n".to_owned());

        let found = exportable_strategies(&dir, &candles("BTCUSDT", DataMarket::LinearPerp))
            .expect("listing");
        assert_eq!(found.len(), 1, "{found:?}");
        let strategy = &found[0];
        assert_eq!(strategy.name, "EmaTrend");
        assert_eq!(strategy.file.as_deref(), Some("ema.py"));
        assert_eq!(strategy.timerange().as_deref(), Some("20240101-"));
        assert_eq!(strategy.params.len(), 2);
        assert_eq!(strategy.params[0].0, "ema_fast");
        assert_eq!(
            strategy.params[0].2,
            json!(7),
            "the value in force is shown"
        );
        assert_eq!(strategy.params[1].0, "stoploss");
        assert_eq!(strategy.params[1].2, json!(-0.1));
        assert_eq!(strategy.stoploss, -0.1);

        // A spot dataset matches none of these perpetual exports.
        let spot =
            exportable_strategies(&dir, &candles("BTCUSDT", DataMarket::Spot)).expect("listing");
        assert!(spot.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_param_space_makes_the_export_unlisted_not_unreadable() {
        let dir = unique_dir("malformed");
        std::fs::write(
            dir.join("bad.jsonl"),
            format!("{}\n", header_line("BTC/USDT:USDT", "{}", "42")),
        )
        .expect("write");
        let found = exportable_strategies(&dir, &candles("BTCUSDT", DataMarket::LinearPerp))
            .expect("listing");
        assert!(found.is_empty());
        let header = SignalSet::peek_header(&dir.join("bad.jsonl")).expect("still a header");
        assert!(header.param_space.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_folder_is_reported() {
        let missing = std::env::temp_dir().join("export-runner-no-such-folder-xyz");
        let error = exportable_strategies(&missing, &candles("BTCUSDT", DataMarket::LinearPerp))
            .unwrap_err();
        assert!(matches!(error, ExportRunError::OutFolder(_)));
    }

    fn job_fixture() -> ExportJob {
        ExportJob {
            python: PathBuf::from("/unused/python"),
            scripts_dir: PathBuf::from("/unused/scripts"),
            algotrading: PathBuf::from("/unused/algo"),
            out_dir: PathBuf::from("/unused/out"),
            strategy: "EmaTrend".to_owned(),
            strategy_file: Some("ema.py".to_owned()),
            pair: "BTC/USDT:USDT".to_owned(),
            timeframe: "1h".to_owned(),
            timerange: Some("20240101-".to_owned()),
            params: BTreeMap::new(),
        }
    }

    #[test]
    fn nothing_or_too_many_variants_never_start_a_program() {
        let job = job_fixture();
        let error = run_export(&job, |_| {}, || false).unwrap_err();
        assert!(matches!(error, ExportRunError::NothingToExport));
        let mut big = job_fixture();
        big.params
            .insert("ema_fast".to_owned(), (0..65).map(|n| json!(n)).collect());
        let error = run_export(&big, |_| {}, || false).unwrap_err();
        assert!(matches!(error, ExportRunError::TooMany(65)));
    }

    #[test]
    fn missing_files_are_named_before_anything_starts() {
        let dir = unique_dir("missing");
        let mut job = job_fixture();
        job.params.insert("ema_fast".to_owned(), vec![json!(7)]);
        job.python = dir.join("no-python");
        assert!(matches!(
            run_export(&job, |_| {}, || false),
            Err(ExportRunError::MissingPython(_))
        ));
        let python = dir.join("python");
        std::fs::write(&python, "").expect("write");
        job.python = python;
        job.scripts_dir = dir.clone();
        assert!(matches!(
            run_export(&job, |_| {}, || false),
            Err(ExportRunError::MissingScript(_))
        ));
        std::fs::write(dir.join(SCRIPT_FILE), "").expect("write");
        job.scripts_dir = dir.clone();
        job.algotrading = dir.join("no-algo");
        assert!(matches!(
            run_export(&job, |_| {}, || false),
            Err(ExportRunError::MissingAlgotrading(_))
        ));
        job.algotrading = dir.clone();
        job.out_dir = dir.join("no-out");
        assert!(matches!(
            run_export(&job, |_| {}, || false),
            Err(ExportRunError::OutFolder(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_summary_from_before_this_run_is_not_read() {
        let dir = unique_dir("stale");
        std::fs::write(dir.join(SUMMARY_FILE), r#"{"results":[]}"#).expect("write");
        let future = SystemTime::now() + Duration::from_secs(3600);
        assert!(matches!(
            read_summary(&dir, future),
            Err(ExportRunError::NoSummary)
        ));
        let outcome = read_summary(&dir, SystemTime::UNIX_EPOCH).expect("fresh");
        assert_eq!(outcome, ExportOutcome::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_counts_and_reasons_are_read_with_the_variant() {
        let dir = unique_dir("summary");
        let text = r#"{"results":[
            {"status":"ok","strategy":"A","variant":{"x":1}},
            {"status":"skipped","strategy":"A","variant":{"x":2},"reason":"no candles"},
            {"status":"failed","strategy":"B","variant":null,"reason":"bad value"}
        ]}"#;
        std::fs::write(dir.join(SUMMARY_FILE), text).expect("write");
        let outcome = read_summary(&dir, SystemTime::UNIX_EPOCH).expect("read");
        assert_eq!((outcome.ok, outcome.skipped, outcome.failed), (1, 1, 1));
        assert_eq!(
            outcome.messages,
            vec!["A [x=2]: no candles".to_owned(), "B: bad value".to_owned()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_lines_become_plain_counts() {
        assert_eq!(
            progress_line("3/12 ok EmaTrend BTC/USDT:USDT 1h").as_deref(),
            Some("3 of 12 done")
        );
        assert_eq!(progress_line("nonsense"), None);
    }

    #[cfg(unix)]
    fn fake_python(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("python");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        path
    }

    #[cfg(unix)]
    fn runnable_job(dir: &Path, body: &str) -> ExportJob {
        let out = dir.join("out");
        std::fs::create_dir_all(&out).expect("out");
        std::fs::write(dir.join(SCRIPT_FILE), "").expect("script");
        let mut job = job_fixture();
        job.python = fake_python(dir, body);
        job.scripts_dir = dir.to_path_buf();
        job.algotrading = dir.to_path_buf();
        job.out_dir = out;
        job.params
            .insert("ema_fast".to_owned(), vec![json!(7), json!(9)]);
        job
    }

    #[cfg(unix)]
    #[test]
    fn progress_and_the_summary_come_back_from_a_run() {
        let dir = unique_dir("run");
        let out = dir.join("out");
        let body = format!(
            "echo 'PROGRESS 1/2 ok a'\n\
             echo 'PROGRESS 2/2 failed b'\n\
             cat > '{}' <<'JSON'\n\
             {{\"results\":[{{\"status\":\"ok\",\"strategy\":\"A\",\"variant\":{{\"x\":1}}}},{{\"status\":\"failed\",\"strategy\":\"A\",\"variant\":{{\"x\":2}},\"reason\":\"bad value\"}}]}}\n\
             JSON\n\
             exit 1",
            out.join(SUMMARY_FILE).display()
        );
        let job = runnable_job(&dir, &body);
        let mut lines = Vec::new();
        let outcome = run_export(&job, |line| lines.push(line.to_owned()), || false)
            .expect("a run with some failures still completes");
        assert_eq!((outcome.ok, outcome.failed), (1, 1));
        assert_eq!(outcome.messages, vec!["A [x=2]: bad value".to_owned()]);
        assert!(lines.contains(&"1 of 2 done".to_owned()), "{lines:?}");
        assert!(lines.contains(&"2 of 2 done".to_owned()), "{lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cancel_stops_the_child_promptly() {
        let dir = unique_dir("cancel");
        let job = runnable_job(&dir, "exec sleep 30");
        let flag = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            setter.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = run_export(&job, |_| {}, || flag.load(Ordering::Acquire));
        assert!(
            matches!(result, Err(ExportRunError::Cancelled)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_writes_a_lot_of_stderr_does_not_hang() {
        let dir = unique_dir("stderr");
        let job = runnable_job(
            &dir,
            "yes 'a line of noise on stderr' | head -c 2000000 >&2\n\
             echo 'error: the strategy is broken' >&2\n\
             exit 2",
        );
        let started = Instant::now();
        let result = run_export(&job, |_| {}, || false);
        assert!(
            matches!(&result, Err(ExportRunError::Exporter(reason)) if reason.contains("the strategy is broken")),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(30));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn exit_zero_without_a_summary_is_an_error() {
        let dir = unique_dir("nosummary");
        let job = runnable_job(&dir, "exit 0");
        assert!(matches!(
            run_export(&job, |_| {}, || false),
            Err(ExportRunError::NoSummary)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_child_gets_only_the_allowed_environment() {
        let dir = unique_dir("env");
        let out = dir.join("out");
        let body = format!(
            "env > '{}'\nprintf '{{\"results\":[]}}' > '{}'\nexit 0",
            out.join("env.txt").display(),
            out.join(SUMMARY_FILE).display()
        );
        let job = runnable_job(&dir, &body);
        run_export(&job, |_| {}, || false).expect("completes");
        let env = std::fs::read_to_string(out.join("env.txt")).expect("env written");
        // The shell may add its own bookkeeping variables; nothing else may appear.
        let shell_added = ["PWD", "SHLVL", "OLDPWD", "_"];
        for line in env.lines() {
            let Some((name, _)) = line.split_once('=') else {
                continue;
            };
            assert!(
                KEPT_ENV.contains(&name) || shell_added.contains(&name),
                "unexpected variable {name} reached the exporter"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
