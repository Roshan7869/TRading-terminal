//! Real market data import: algotrading/Freqtrade candle and funding files.

use super::grid::default_settings;
use super::{
    CandidateReport, CodeRevision, CostModel, HoldoutSpec, MultipleTestCorrectionMethod,
    ResearchBar, ResearchDataset, ResearchRunConfig, StrategyParams, TradingCalendar,
};
use crate::replay::CanonicalHasher;
use arrow_array::{
    Array, Float64Array, RecordBatch, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray,
};
use arrow_ipc::reader::FileReader;
use arrow_schema::{DataType, TimeUnit};
use exchange::{
    InstrumentId, Ticker, TickerInfo, Timeframe, UnixMs,
    adapter::Exchange,
    unit::{Price, Qty},
};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const MAX_ROWS: usize = 5_000_000;
const MAX_SCAN_DEPTH: usize = 4;
const MAX_SCAN_ENTRIES: usize = 100_000;
/// Longest symbol a [`Ticker`] can hold.
const MAX_SYMBOL_LEN: usize = 28;
/// Largest relative error tolerated when a price is stored as fixed-point units.
const MAX_PRICE_ERROR: f64 = 1e-6;
/// Random-entry trials per candidate. The smallest possible p-value is
/// `1 / (trials + 1)`, which must stay below alpha after correction.
const BASELINE_TRIALS: usize = 1_000;

/// Typed failures while scanning or loading market data files.
#[derive(Debug, thiserror::Error)]
pub enum DatasetIoError {
    #[error("could not read {path}: {reason}")]
    Io { path: PathBuf, reason: String },
    #[error("unsupported file: {0}")]
    Unsupported(String),
    #[error("file is too large: {0}")]
    TooLarge(String),
    #[error("malformed file: {0}")]
    Malformed(String),
    #[error("no usable bars: {0}")]
    NoData(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataMarket {
    Spot,
    LinearPerp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandleFile {
    pub path: PathBuf,
    /// Freqtrade pair name, such as `BTC/USDT:USDT` or `BTC/USDT`.
    pub pair: String,
    /// Exchange symbol, such as `BTCUSDT`.
    pub symbol: String,
    pub timeframe: Timeframe,
    pub market: DataMarket,
    pub size_bytes: u64,
    pub funding_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct DataGap {
    pub after: UnixMs,
    pub before: UnixMs,
    pub missing_bars: u64,
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct DataQuality {
    pub rows_read: u64,
    pub bars_kept: u64,
    pub duplicates_dropped: u64,
    pub conflicting_duplicates: u64,
    pub invalid_dropped: u64,
    pub out_of_order: u64,
    pub off_grid: u64,
    pub gaps: Vec<DataGap>,
    pub missing_bars: u64,
    pub zero_volume_bars: u64,
    pub incomplete_last_dropped: bool,
    /// Bars whose volume exceeds the fixed-point quantity range and was capped.
    pub volume_capped: u64,
}

#[derive(Debug, Clone)]
pub struct LoadedCandles {
    pub dataset: ResearchDataset,
    pub quality: DataQuality,
    pub source: String,
    pub source_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FundingPoint {
    pub time: UnixMs,
    pub rate: f64,
}

/// One row as read from disk, before any validation. `None` marks a value
/// that was null or unreadable.
#[derive(Debug, Clone, Copy)]
pub(super) struct RawRow {
    pub(super) time_ms: Option<i64>,
    pub(super) values: [Option<f64>; 5],
}

pub(super) fn io_error(path: &Path, error: impl std::fmt::Display) -> DatasetIoError {
    DatasetIoError::Io {
        path: path.to_path_buf(),
        reason: error.to_string(),
    }
}

pub(super) fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(super) fn read_bounded(path: &Path) -> Result<Vec<u8>, DatasetIoError> {
    let file = std::fs::File::open(path).map_err(|e| io_error(path, e))?;
    let meta = file.metadata().map_err(|e| io_error(path, e))?;
    if !meta.is_file() {
        return Err(DatasetIoError::Unsupported(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let too_large = || {
        DatasetIoError::TooLarge(format!(
            "{} is over {} MB",
            path.display(),
            MAX_FILE_BYTES / (1024 * 1024)
        ))
    };
    if meta.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io_error(path, e))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Where the value columns of a table sit. Candles and order flow share the
/// readers; only the columns they pick differ.
pub(super) struct ColumnSpec {
    /// Feather column names for the value slots, in slot order.
    pub(super) feather: &'static [&'static str],
    /// CSV header names for the value slots, in slot order.
    pub(super) header: &'static [&'static str],
    /// Zero-based CSV positions of the value slots when there is no header.
    pub(super) positions: &'static [usize],
}

/// Open, high, low, close and volume, as in Freqtrade and Binance candle files.
pub(super) const CANDLE_COLUMNS: ColumnSpec = ColumnSpec {
    feather: &["open", "high", "low", "close", "volume"],
    header: &["open", "high", "low", "close", "volume"],
    positions: &[1, 2, 3, 4, 5],
};

/// Total volume, taker buy volume and (CVD feathers only) taker sell volume.
/// A Binance kline CSV has no sell column, so its sell side is derived later.
pub(super) const FLOW_COLUMNS: ColumnSpec = ColumnSpec {
    feather: &["volume", "taker_buy_vol", "taker_sell_vol"],
    header: &["volume", "taker_buy_volume"],
    positions: &[5, 9],
};

fn read_rows(path: &Path, bytes: &[u8]) -> Result<Vec<RawRow>, DatasetIoError> {
    read_rows_with(path, bytes, &CANDLE_COLUMNS)
}

pub(super) fn read_rows_with(
    path: &Path,
    bytes: &[u8],
    spec: &ColumnSpec,
) -> Result<Vec<RawRow>, DatasetIoError> {
    match extension(path).as_str() {
        // The Arrow decoder can panic on some corrupt inputs.
        "feather" => {
            std::panic::catch_unwind(|| feather_rows(bytes, spec.feather)).unwrap_or_else(|_| {
                Err(DatasetIoError::Malformed(
                    "the feather file is corrupt".to_owned(),
                ))
            })
        }
        "csv" => csv_rows(bytes, spec),
        other => Err(DatasetIoError::Unsupported(format!(
            "only .feather and .csv files are supported, not '.{other}'"
        ))),
    }
}

fn feather_rows(bytes: &[u8], names: &[&str]) -> Result<Vec<RawRow>, DatasetIoError> {
    let malformed = |e: arrow_schema::ArrowError| DatasetIoError::Malformed(e.to_string());
    let reader = FileReader::try_new(Cursor::new(bytes), None).map_err(malformed)?;
    let mut rows = Vec::new();
    for batch in reader {
        let batch = batch.map_err(malformed)?;
        if rows.len().saturating_add(batch.num_rows()) > MAX_ROWS {
            return Err(DatasetIoError::TooLarge(format!("over {MAX_ROWS} rows")));
        }
        append_batch(&batch, &mut rows, names)?;
    }
    Ok(rows)
}

fn append_batch(
    batch: &RecordBatch,
    rows: &mut Vec<RawRow>,
    names: &[&str],
) -> Result<(), DatasetIoError> {
    let column = |name: &str| {
        batch
            .column_by_name(name)
            .ok_or_else(|| DatasetIoError::Malformed(format!("missing column '{name}'")))
    };
    let date = column("date")?;
    let DataType::Timestamp(unit, _) = date.data_type() else {
        return Err(DatasetIoError::Malformed(
            "column 'date' is not a timestamp".to_owned(),
        ));
    };
    let any = date.as_any();
    let time_at = |i: usize| -> Option<i64> {
        if date.is_null(i) {
            return None;
        }
        match unit {
            TimeUnit::Second => any
                .downcast_ref::<TimestampSecondArray>()?
                .value(i)
                .checked_mul(1_000),
            TimeUnit::Millisecond => {
                Some(any.downcast_ref::<TimestampMillisecondArray>()?.value(i))
            }
            TimeUnit::Microsecond => Some(
                any.downcast_ref::<TimestampMicrosecondArray>()?
                    .value(i)
                    .div_euclid(1_000),
            ),
            TimeUnit::Nanosecond => Some(
                any.downcast_ref::<TimestampNanosecondArray>()?
                    .value(i)
                    .div_euclid(1_000_000),
            ),
        }
    };
    let mut values = Vec::with_capacity(names.len());
    for name in names {
        let array = column(name)?
            .as_any()
            .downcast_ref::<Float64Array>()
            .ok_or_else(|| DatasetIoError::Malformed(format!("column '{name}' is not a double")))?;
        values.push(array);
    }
    for i in 0..batch.num_rows() {
        rows.push(RawRow {
            time_ms: time_at(i),
            values: std::array::from_fn(|k| {
                values
                    .get(k)
                    .and_then(|array| (!array.is_null(i)).then(|| array.value(i)))
            }),
        });
    }
    Ok(())
}

/// Epoch seconds, milliseconds, microseconds or nanoseconds (chosen by
/// magnitude), or an ISO 8601 date and time. Times without a zone are UTC.
fn parse_time_ms(field: &str) -> Option<i64> {
    if let Ok(number) = field.parse::<i64>() {
        let magnitude = number.unsigned_abs();
        return if magnitude < 100_000_000_000 {
            number.checked_mul(1_000)
        } else if magnitude < 100_000_000_000_000 {
            Some(number)
        } else if magnitude < 100_000_000_000_000_000 {
            Some(number / 1_000)
        } else {
            Some(number / 1_000_000)
        };
    }
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(field) {
        return Some(time.timestamp_millis());
    }
    if let Ok(time) = chrono::DateTime::parse_from_str(field, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(time.timestamp_millis());
    }
    [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M",
    ]
    .iter()
    .find_map(|format| chrono::NaiveDateTime::parse_from_str(field, format).ok())
    .map(|time| time.and_utc().timestamp_millis())
}

fn csv_rows(bytes: &[u8], spec: &ColumnSpec) -> Result<Vec<RawRow>, DatasetIoError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| DatasetIoError::Malformed("the CSV file is not text".to_owned()))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    let clean = |field: &str| field.trim().trim_matches('"').to_owned();
    let Some(first) = lines.peek() else {
        return Err(DatasetIoError::NoData("the CSV file is empty".to_owned()));
    };
    let first: Vec<String> = first.split(',').map(clean).collect();

    // Column positions of the time column and of each value slot.
    let (time_column, value_columns): (usize, Vec<usize>) = if first[0].parse::<f64>().is_ok() {
        let needed = spec.positions.iter().max().map_or(0, |p| p + 1);
        if first.len() < needed {
            return Err(DatasetIoError::Malformed(format!(
                "a CSV without a header needs at least {needed} columns"
            )));
        }
        (0, spec.positions.to_vec())
    } else {
        lines.next();
        let find = |names: &[&str]| {
            first
                .iter()
                .position(|f| names.iter().any(|n| f.eq_ignore_ascii_case(n)))
                .ok_or_else(|| {
                    DatasetIoError::Malformed(format!("CSV header has no '{}' column", names[0]))
                })
        };
        let time = find(&["date", "timestamp", "open_time", "open time", "time"])?;
        let values = spec
            .header
            .iter()
            .map(|name| find(&[name]))
            .collect::<Result<Vec<usize>, _>>()?;
        (time, values)
    };

    let mut rows = Vec::new();
    for line in lines {
        if rows.len() >= MAX_ROWS {
            return Err(DatasetIoError::TooLarge(format!("over {MAX_ROWS} rows")));
        }
        let fields: Vec<&str> = line
            .split(',')
            .map(|f| f.trim().trim_matches('"'))
            .collect();
        rows.push(RawRow {
            time_ms: fields.get(time_column).and_then(|f| parse_time_ms(f)),
            values: std::array::from_fn(|k| {
                value_columns
                    .get(k)
                    .and_then(|&c| fields.get(c))
                    .and_then(|f| f.parse().ok())
            }),
        });
    }
    Ok(rows)
}

/// What a candle or funding file name says about its contents.
#[derive(Debug)]
struct FileName {
    pair: String,
    symbol: String,
    timeframe: Option<Timeframe>,
    market: DataMarket,
    /// Text after the timeframe, such as `futures`, `mark` or `funding_rate`.
    kind: Option<String>,
}

fn timeframe_from_name(name: &str) -> Option<Timeframe> {
    Some(match name {
        "1m" => Timeframe::M1,
        "3m" => Timeframe::M3,
        "5m" => Timeframe::M5,
        "15m" => Timeframe::M15,
        "30m" => Timeframe::M30,
        "1h" => Timeframe::H1,
        "2h" => Timeframe::H2,
        "4h" => Timeframe::H4,
        "12h" => Timeframe::H12,
        "1d" => Timeframe::D1,
        _ => return None,
    })
}

/// Accepts Freqtrade names (`BTC_USDT_USDT-1h-futures`, `BTC_USDT-1h`) and
/// Binance dump names (`BTCUSDT-1h-2024-01`). Returns `None` when no usable
/// symbol can be read.
fn parse_file_name(path: &Path) -> Option<FileName> {
    let stem = path.file_stem()?.to_str()?;
    let mut parts = stem.split('-');
    let head = parts.next()?;
    let tf = parts.next();
    let kind = parts.next().map(str::to_owned);

    let currencies: Vec<&str> = head.split('_').collect();
    if currencies
        .iter()
        .any(|c| c.is_empty() || !c.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return None;
    }
    let (pair, symbol, mut market) = match currencies.as_slice() {
        [symbol] => (
            symbol.to_ascii_uppercase(),
            symbol.to_ascii_uppercase(),
            DataMarket::LinearPerp,
        ),
        [base, quote] => (
            format!("{base}/{quote}"),
            format!("{base}{quote}"),
            DataMarket::Spot,
        ),
        // A settle currency other than the quote means an inverse contract.
        [base, quote, settle] if quote == settle => (
            format!("{base}/{quote}:{settle}"),
            format!("{base}{quote}"),
            DataMarket::LinearPerp,
        ),
        _ => return None,
    };
    if kind.as_deref() == Some("futures") {
        market = DataMarket::LinearPerp;
    }
    if symbol.len() > MAX_SYMBOL_LEN {
        return None;
    }
    Some(FileName {
        pair,
        symbol,
        timeframe: tf.and_then(timeframe_from_name),
        market,
        kind,
    })
}

/// Find candle files under an algotrading checkout, its `user_data/data`
/// folder, an exchange folder or a futures folder. Symlinks are not followed.
pub fn scan_candle_dir(root: &Path) -> Result<Vec<CandleFile>, DatasetIoError> {
    let mut found = Vec::new();
    let mut folders = vec![(root.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((folder, depth)) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) if depth == 0 => return Err(io_error(&folder, error)),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_SCAN_ENTRIES {
                return Err(DatasetIoError::TooLarge(
                    "the folder holds too many files; pick a data folder".to_owned(),
                ));
            }
            // `file_type` does not follow symlinks.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if depth < MAX_SCAN_DEPTH && !name.starts_with('.') && name != "target" {
                    folders.push((path, depth + 1));
                }
            } else if kind.is_file()
                && let Some(candle) = candle_file(&path, entry.metadata().map_or(0, |m| m.len()))
            {
                found.push(candle);
            }
        }
    }
    found.sort_by(|a, b| {
        (
            &a.symbol,
            a.market == DataMarket::Spot,
            a.timeframe,
            &a.path,
        )
            .cmp(&(
                &b.symbol,
                b.market == DataMarket::Spot,
                b.timeframe,
                &b.path,
            ))
    });
    Ok(found)
}

fn candle_file(path: &Path, size_bytes: u64) -> Option<CandleFile> {
    if !matches!(extension(path).as_str(), "feather" | "csv") {
        return None;
    }
    let name = parse_file_name(path)?;
    let timeframe = name.timeframe?;
    // Skip mark price and funding files. A trailing number is a dump's year.
    if let Some(kind) = &name.kind
        && kind != "futures"
        && kind.parse::<u32>().is_err()
    {
        return None;
    }
    let funding_path = (name.market == DataMarket::LinearPerp)
        .then(|| funding_file_for(path))
        .flatten();
    Some(CandleFile {
        path: path.to_path_buf(),
        pair: name.pair,
        symbol: name.symbol,
        timeframe,
        market: name.market,
        size_bytes,
        funding_path,
    })
}

/// The funding file next to `candles` that covers the longest time range.
fn funding_file_for(candles: &Path) -> Option<PathBuf> {
    let folder = candles.parent()?;
    let pair = candles.file_stem()?.to_str()?.split('-').next()?;
    let mut present: Vec<PathBuf> = ["1h", "8h"]
        .iter()
        .map(|tf| folder.join(format!("{pair}-{tf}-funding_rate.feather")))
        .filter(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .collect();
    if present.len() < 2 {
        return present.pop();
    }
    let span = |path: &Path| {
        load_funding(path).map_or(0, |points| match (points.first(), points.last()) {
            (Some(a), Some(b)) => b.time.as_u64().saturating_sub(a.time.as_u64()),
            _ => 0,
        })
    };
    // Ties keep the 1h-named file.
    let eight_is_longer = span(&present[1]) > span(&present[0]);
    Some(present.swap_remove(usize::from(eight_is_longer)))
}

#[derive(Debug, Clone, Copy)]
struct CleanRow {
    time_ms: u64,
    ohlc: [f64; 4],
    volume: f64,
}

fn price_is_exact(value: f64) -> bool {
    let limit = i64::MAX as f64 / 1e11;
    value < limit && ((Price::from_f64(value).to_f64() - value) / value).abs() <= MAX_PRICE_ERROR
}

fn clean_row(row: &RawRow) -> Option<CleanRow> {
    let time_ms = u64::try_from(row.time_ms?).ok()?;
    let [open, high, low, close, volume] = row.values;
    let (open, high, low, close, volume) = (open?, high?, low?, close?, volume?);
    let prices_ok = [open, high, low, close]
        .iter()
        .all(|p| p.is_finite() && *p > 0.0 && price_is_exact(*p));
    if !prices_ok
        || !volume.is_finite()
        || volume < 0.0
        || high < low
        || open > high
        || open < low
        || close > high
        || close < low
    {
        return None;
    }
    Some(CleanRow {
        time_ms,
        ohlc: [open, high, low, close],
        volume,
    })
}

/// The most common spacing between consecutive bars, if it is a known timeframe.
fn infer_timeframe(rows: &[CleanRow]) -> Option<Timeframe> {
    let mut counts = std::collections::BTreeMap::new();
    for pair in rows.windows(2) {
        *counts
            .entry(pair[1].time_ms - pair[0].time_ms)
            .or_insert(0u64) += 1;
    }
    let (delta, _) = counts
        .into_iter()
        .filter(|(delta, _)| *delta > 0)
        .max_by_key(|(_, count)| *count)?;
    Timeframe::KLINE
        .into_iter()
        .find(|tf| tf.to_milliseconds() == delta)
}

fn instrument_for(name: &FileName) -> InstrumentId {
    let exchange = match name.market {
        DataMarket::Spot => Exchange::BinanceSpot,
        DataMarket::LinearPerp => Exchange::BinanceLinear,
    };
    // The tick and lot sizes are not part of the instrument identity.
    InstrumentId::from_ticker_info(TickerInfo::new(
        Ticker::new(&name.symbol, exchange),
        1e-8,
        0.001,
        None,
    ))
}

/// Load one candle file. Gaps are reported and never filled.
pub fn load_candles(
    path: &Path,
    instrument_hint: Option<InstrumentId>,
) -> Result<LoadedCandles, DatasetIoError> {
    let bytes = read_bounded(path)?;
    let raw = read_rows(path, &bytes)?;
    let mut hasher = CanonicalHasher::new();
    hasher.update(&bytes);
    let source_sha256 = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    drop(bytes);

    let mut quality = DataQuality {
        rows_read: raw.len() as u64,
        ..DataQuality::default()
    };
    let mut rows = Vec::with_capacity(raw.len());
    let mut previous = 0u64;
    for row in &raw {
        let Some(row) = clean_row(row) else {
            quality.invalid_dropped += 1;
            continue;
        };
        if row.time_ms < previous {
            quality.out_of_order += 1;
        }
        previous = row.time_ms;
        rows.push(row);
    }
    drop(raw);
    // Stable, so the first row in file order wins among equal timestamps.
    rows.sort_by_key(|row| row.time_ms);
    rows.dedup_by(|later, kept| {
        if later.time_ms != kept.time_ms {
            return false;
        }
        let same = later.ohlc == kept.ohlc && later.volume == kept.volume;
        if same {
            quality.duplicates_dropped += 1;
        } else {
            quality.conflicting_duplicates += 1;
        }
        true
    });

    let name = parse_file_name(path);
    let timeframe = name
        .as_ref()
        .and_then(|n| n.timeframe)
        .or_else(|| infer_timeframe(&rows))
        .ok_or_else(|| {
            DatasetIoError::Unsupported(
                "could not tell the bar size from the file name or the timestamps".to_owned(),
            )
        })?;
    let instrument = match instrument_hint {
        Some(instrument) => instrument,
        None => instrument_for(name.as_ref().ok_or_else(|| {
            DatasetIoError::Unsupported(
                "could not read a symbol from the file name; rename it like BTCUSDT-1h.csv"
                    .to_owned(),
            )
        })?),
    };

    let step = timeframe.to_milliseconds();
    let before_grid = rows.len();
    rows.retain(|row| row.time_ms % step == 0);
    quality.off_grid = (before_grid - rows.len()) as u64;

    let now = UnixMs::now().as_u64();
    if rows
        .last()
        .is_some_and(|row| row.time_ms.saturating_add(step) > now)
    {
        rows.pop();
        quality.incomplete_last_dropped = true;
    }

    for pair in rows.windows(2) {
        let missing = (pair[1].time_ms - pair[0].time_ms) / step - 1;
        if missing > 0 {
            quality.missing_bars += missing;
            quality.gaps.push(DataGap {
                after: UnixMs::new(pair[0].time_ms),
                before: UnixMs::new(pair[1].time_ms),
                missing_bars: missing,
            });
        }
    }

    let largest_volume = Qty::from_units(i64::MAX).to_f64();
    let bars: Vec<ResearchBar> = rows
        .iter()
        .map(|row| {
            if row.volume == 0.0 {
                quality.zero_volume_bars += 1;
            }
            let volume = if row.volume >= largest_volume {
                quality.volume_capped += 1;
                Qty::from_units(i64::MAX)
            } else {
                Qty::from_f64(row.volume)
            };
            let [open, high, low, close] = row.ohlc.map(Price::from_f64);
            ResearchBar {
                time: UnixMs::new(row.time_ms),
                open,
                high,
                low,
                close,
                volume,
            }
        })
        .collect();
    quality.bars_kept = bars.len() as u64;
    if bars.is_empty() {
        return Err(DatasetIoError::NoData(format!(
            "none of the {} rows in {} could be used",
            quality.rows_read,
            path.display()
        )));
    }
    let dataset = ResearchDataset::new(instrument, timeframe, bars)
        .map_err(|e| DatasetIoError::Malformed(e.to_string()))?;
    Ok(LoadedCandles {
        dataset,
        quality,
        source: path.display().to_string(),
        source_sha256,
    })
}

/// Load a funding rate file (the rate is in the `open` column), sorted by time.
pub fn load_funding(path: &Path) -> Result<Vec<FundingPoint>, DatasetIoError> {
    let bytes = read_bounded(path)?;
    let mut points: Vec<FundingPoint> = read_rows(path, &bytes)?
        .iter()
        .filter_map(|row| {
            let time = u64::try_from(row.time_ms?).ok()?;
            let rate = row.values[0].filter(|r| r.is_finite())?;
            Some(FundingPoint {
                time: UnixMs::new(time),
                rate,
            })
        })
        .collect();
    points.sort_by_key(|p| p.time);
    points.dedup_by_key(|p| p.time);
    Ok(points)
}

/// A power of ten near one basis point of the typical price.
pub(super) fn scanner_price_step(dataset: &ResearchDataset) -> f64 {
    let mut closes: Vec<i64> = dataset.bars.iter().map(|b| b.close.units).collect();
    if closes.is_empty() {
        return 0.01;
    }
    let middle = closes.len() / 2;
    let (_, median, _) = closes.select_nth_unstable(middle);
    let median = Price::from_units(*median).to_f64();
    10f64.powf((median * 1e-4).log10().floor()).max(1e-11)
}

/// The standard run on imported data: 60/40 chronological holdout, costs of
/// 10 bps per side, and a fixed grid of 12 candidates sized for 1h bars.
pub fn default_run_config(dataset: &ResearchDataset, seed: u64) -> ResearchRunConfig {
    let candidate_grid = default_settings(scanner_price_step(dataset));
    ResearchRunConfig {
        run_id: format!("imported-{}-{seed}", dataset.dataset_hash().as_str()),
        instrument: dataset.instrument,
        timeframe: dataset.timeframe,
        initial_capital: 10_000.0,
        position_notional: 1_000.0,
        costs: CostModel {
            fee_bps_per_side: 5.0,
            slippage_bps_per_side: 5.0,
            funding_bps_per_day: 1.0,
            fixed_fee_per_trade: 0.0,
        },
        calendar: TradingCalendar::crypto_24x7_utc(),
        holdout: HoldoutSpec {
            train_fraction: 0.6,
            purge_bars: 72,
            min_holdout_bars: 10,
        },
        seed: Some(seed),
        code_revision: CodeRevision::current(),
        random_baseline_trials: BASELINE_TRIALS,
        correction_method: MultipleTestCorrectionMethod::HolmBonferroni,
        alpha: 0.05,
        candidate_grid,
    }
}

/// Plain-English verdict for one candidate. An edge is only claimed when the
/// corrected p-value is significant and holdout expectancy after costs is positive.
pub fn verdict(candidate: &CandidateReport) -> &'static str {
    if candidate.multiple_test.is_significant && candidate.holdout_metrics.net_expectancy > 0.0 {
        "Possible edge"
    } else {
        "No edge shown"
    }
}

/// Short plain-English strategy name with its settings.
pub fn strategy_label(params: &StrategyParams) -> String {
    match *params {
        StrategyParams::MovingAverageCrossover {
            fast_period,
            slow_period,
            hold_bars,
        } => format!("Average crossover {fast_period}/{slow_period}, hold {hold_bars}"),
        StrategyParams::MomentumBreakout {
            lookback,
            threshold_bps,
            hold_bars,
        } => format!("Momentum {lookback} bars over {threshold_bps} bps, hold {hold_bars}"),
        StrategyParams::MeanReversionZScore {
            lookback,
            entry_z,
            hold_bars,
        } => format!("Mean reversion {lookback} bars at {entry_z:?} z, hold {hold_bars}"),
        StrategyParams::OrderBlockSignal { hold_bars, .. } => {
            format!("Order block, hold {hold_bars}")
        }
    }
}

/// Net expectancy per trade expressed in basis points of the position size.
pub fn expectancy_bps(net_expectancy: f64, position_notional: f64) -> f64 {
    if position_notional > 0.0 {
        net_expectancy / position_notional * 10_000.0
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::ArrayRef;
    use arrow_ipc::CompressionType;
    use arrow_ipc::writer::{FileWriter, IpcWriteOptions};
    use arrow_schema::{Field, Schema};
    use std::sync::Arc;

    const T0: i64 = 1_700_000_000_000 - 1_700_000_000_000 % 3_600_000;
    const HOUR: i64 = 3_600_000;

    /// A temporary folder removed on drop.
    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "dataset_io-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    type Row = (i64, [f64; 5]);

    fn bar(hour: i64, price: f64) -> Row {
        (
            T0 + hour * HOUR,
            [price, price * 1.01, price * 0.99, price, 5.0],
        )
    }

    /// Encode rows as feather, in batches of two, with `time` in `unit`.
    fn feather(rows: &[Row], unit: TimeUnit, compression: Option<CompressionType>) -> Vec<u8> {
        let tz: Arc<str> = "UTC".into();
        let mut fields = vec![Field::new(
            "date",
            DataType::Timestamp(unit, Some(tz)),
            true,
        )];
        fields.extend(
            ["open", "high", "low", "close", "volume"]
                .map(|n| Field::new(n, DataType::Float64, true)),
        );
        let schema = Arc::new(Schema::new(fields));
        let options = IpcWriteOptions::default()
            .try_with_compression(compression)
            .unwrap();
        let mut out = Vec::new();
        let mut writer = FileWriter::try_new_with_options(&mut out, &schema, options).unwrap();
        for chunk in rows.chunks(2) {
            let times = chunk.iter().map(|r| r.0);
            let date: ArrayRef = match unit {
                TimeUnit::Nanosecond => Arc::new(
                    TimestampNanosecondArray::from_iter_values(times.map(|t| t * 1_000_000))
                        .with_timezone("UTC"),
                ),
                _ => Arc::new(
                    TimestampMillisecondArray::from_iter_values(times).with_timezone("UTC"),
                ),
            };
            let mut columns = vec![date];
            for k in 0..5 {
                columns.push(Arc::new(Float64Array::from_iter_values(
                    chunk.iter().map(|r| r.1[k]),
                )));
            }
            writer
                .write(&RecordBatch::try_new(schema.clone(), columns).unwrap())
                .unwrap();
        }
        writer.finish().unwrap();
        drop(writer);
        out
    }

    fn ms_feather(rows: &[Row]) -> Vec<u8> {
        feather(rows, TimeUnit::Millisecond, None)
    }

    #[test]
    fn reads_millisecond_and_nanosecond_files_with_both_compressions() {
        let dir = Temp::new("units");
        let rows = [bar(0, 100.0), bar(1, 101.0), bar(2, 102.0)];
        for (name, unit, compression) in [
            ("a", TimeUnit::Millisecond, Some(CompressionType::LZ4_FRAME)),
            ("b", TimeUnit::Nanosecond, Some(CompressionType::ZSTD)),
            ("c", TimeUnit::Nanosecond, None),
        ] {
            let path = dir.write(
                &format!("{name}/BTC_USDT_USDT-1h-futures.feather"),
                &feather(&rows, unit, compression),
            );
            let loaded = load_candles(&path, None).unwrap();
            assert_eq!(loaded.quality.bars_kept, 3);
            assert_eq!(loaded.dataset.bars[0].time.as_u64(), T0 as u64);
            assert_eq!(loaded.dataset.bars[2].close.to_f64(), 102.0);
            assert_eq!(loaded.dataset.timeframe, Timeframe::H1);
            assert_eq!(loaded.dataset.instrument.ticker.as_str(), "BTCUSDT");
            assert_eq!(loaded.source_sha256.len(), 64);
        }
    }

    #[test]
    fn counts_duplicates_gaps_order_grid_and_invalid_rows() {
        let dir = Temp::new("quality");
        let mut conflicting = bar(1, 101.0);
        conflicting.1[3] = 101.5;
        let mut off_grid = bar(2, 100.0);
        off_grid.0 += 1;
        let mut negative = bar(3, 100.0);
        negative.1[4] = -1.0;
        let mut not_a_number = bar(4, 100.0);
        not_a_number.1[0] = f64::NAN;
        let mut idle = bar(8, 104.0);
        idle.1[4] = 0.0;
        let rows = [
            bar(5, 103.0),
            bar(0, 100.0),
            bar(1, 101.0),
            bar(1, 101.0),
            conflicting,
            off_grid,
            negative,
            not_a_number,
            idle,
        ];
        let path = dir.write("ETH_USDT-1h.feather", &ms_feather(&rows));
        let loaded = load_candles(&path, None).unwrap();
        let q = &loaded.quality;
        assert_eq!((q.rows_read, q.bars_kept), (9, 4));
        assert_eq!((q.duplicates_dropped, q.conflicting_duplicates), (1, 1));
        assert_eq!((q.invalid_dropped, q.off_grid, q.out_of_order), (2, 1, 1));
        assert_eq!((q.gaps.len(), q.missing_bars), (2, 5));
        assert_eq!(q.gaps[0].missing_bars, 3);
        assert_eq!(q.zero_volume_bars, 1);
        assert_eq!(loaded.dataset.bars[1].close.to_f64(), 101.0, "first wins");
    }

    #[test]
    fn drops_an_unfinished_last_bar() {
        let dir = Temp::new("unfinished");
        let now = UnixMs::now().as_u64() as i64;
        let current = now - now % HOUR;
        let mut open = bar(0, 100.0);
        open.0 = current;
        let path = dir.write("BTCUSDT-1h.feather", &ms_feather(&[bar(0, 100.0), open]));
        let loaded = load_candles(&path, None).unwrap();
        assert!(loaded.quality.incomplete_last_dropped);
        assert_eq!(loaded.quality.bars_kept, 1);
    }

    #[test]
    fn keeps_low_prices_and_caps_huge_volume() {
        let dir = Temp::new("precision");
        let price = 0.000_012_345_67;
        let mut huge = bar(1, price);
        huge.1[4] = 1.5e11;
        let path = dir.write(
            "1000SHIB_USDT_USDT-1h-futures.feather",
            &ms_feather(&[bar(0, price), huge]),
        );
        let loaded = load_candles(&path, None).unwrap();
        let close = loaded.dataset.bars[0].close.to_f64();
        assert!(((close - price) / price).abs() < 1e-6);
        assert_eq!(loaded.quality.volume_capped, 1);
        assert_eq!(loaded.dataset.bars[1].volume.units, i64::MAX);

        // Below the fixed-point resolution the rows are refused, not rounded.
        let path = dir.write("TINY_USDT-1h.feather", &ms_feather(&[bar(0, 3.0e-11)]));
        assert!(matches!(
            load_candles(&path, None),
            Err(DatasetIoError::NoData(_))
        ));
    }

    #[test]
    fn reads_csv_with_a_header_or_as_a_binance_dump() {
        let dir = Temp::new("csv");
        let header = "close,date,open,high,low,volume\n\
                      10.5,2024-01-01 00:00:00+00:00,10,11,9,3\n\
                      11.5,2024-01-01T01:00:00Z,11,12,10,4\n\
                      oops,2024-01-01 02:00:00,11,12,10,4\n";
        let loaded = load_candles(&dir.write("SOL_USDT-1h.csv", header.as_bytes()), None).unwrap();
        assert_eq!(
            (loaded.quality.bars_kept, loaded.quality.invalid_dropped),
            (2, 1)
        );
        assert_eq!(loaded.dataset.bars[0].close.to_f64(), 10.5);

        // Headerless dump in microseconds; the bar size comes from the spacing.
        let dump = "1704067200000000,1,2,0.5,1.5,7,x\n\
                    1704067500000000,1,2,0.5,1.5,7,x\n\
                    1704067800000000,1,2,0.5,1.5,7,x\n";
        let loaded = load_candles(&dir.write("BNBUSDT.csv", dump.as_bytes()), None).unwrap();
        assert_eq!(loaded.dataset.timeframe, Timeframe::M5);
        assert_eq!(loaded.dataset.bars[0].time.as_u64(), 1_704_067_200_000);
    }

    #[test]
    fn bad_files_give_errors_not_panics() {
        let dir = Temp::new("bad");
        let good = ms_feather(&[bar(0, 100.0), bar(1, 101.0)]);
        let mut flipped = good.clone();
        let middle = flipped.len() / 2;
        flipped[middle..middle + 16].fill(0xFF);
        for (name, bytes) in [
            ("A_B-1h.feather", &good[..good.len() / 2]),
            ("C_D-1h.feather", b"not arrow at all".as_slice()),
            ("E_F-1h.feather", b"".as_slice()),
            ("G_H-1h.csv", b"".as_slice()),
            ("I_J-1h.csv", b"when,price\n1,2\n".as_slice()),
            ("K_L-1h.csv", &[0xFF, 0xFE, 0x00]),
            ("M_N-1h.parquet", b"x".as_slice()),
        ] {
            assert!(
                load_candles(&dir.write(name, bytes), None).is_err(),
                "{name}"
            );
        }
        // Damage inside the body may or may not be detectable; it must not panic.
        let _ = load_candles(&dir.write("O_P-1h.feather", &flipped), None);
        // A symbol too long for a ticker is an error.
        let long = format!("{}_USDT-1h.feather", "A".repeat(40));
        assert!(load_candles(&dir.write(&long, &good), None).is_err());
        assert!(load_candles(&dir.0.join("missing.feather"), None).is_err());
        assert!(scan_candle_dir(&dir.0.join("missing")).is_err());
    }

    #[test]
    fn scans_both_naming_schemes_and_picks_the_longer_funding_file() {
        let dir = Temp::new("scan");
        let data = ms_feather(&[bar(0, 100.0), bar(1, 101.0)]);
        let futures = "user_data/data/binance/futures";
        for name in [
            "BTC_USDT_USDT-1h-futures.feather",
            "BTC_USDT_USDT-5m-futures.feather",
            "BTC_USDT_USDT-1h-mark.feather",
            "BTC_USD_BTC-1h-futures.feather",
            "BTC_USDT_USDT-1w-futures.feather",
        ] {
            dir.write(&format!("{futures}/{name}"), &data);
        }
        dir.write("user_data/data/binance/BTC_USDT-1h.feather", &data);
        dir.write("user_data/data/binance/notes.json", b"{}");
        let short = dir.write(
            &format!("{futures}/BTC_USDT_USDT-1h-funding_rate.feather"),
            &ms_feather(&[bar(0, 1.0), bar(8, 1.0)]),
        );
        let long = dir.write(
            &format!("{futures}/BTC_USDT_USDT-8h-funding_rate.feather"),
            &ms_feather(&[bar(16, -0.0001), bar(0, 0.0001), bar(0, 0.0001)]),
        );

        let found = scan_candle_dir(&dir.0).unwrap();
        let summary: Vec<_> = found
            .iter()
            .map(|f| (f.pair.as_str(), f.market, f.timeframe))
            .collect();
        assert_eq!(
            summary,
            [
                ("BTC/USDT:USDT", DataMarket::LinearPerp, Timeframe::M5),
                ("BTC/USDT:USDT", DataMarket::LinearPerp, Timeframe::H1),
                ("BTC/USDT", DataMarket::Spot, Timeframe::H1),
            ]
        );
        assert_eq!(found[1].symbol, "BTCUSDT");
        assert_eq!(found[1].funding_path.as_ref(), Some(&long));
        assert_eq!(found[2].funding_path, None);
        for root in ["user_data/data", "user_data/data/binance", futures] {
            assert!(!scan_candle_dir(&dir.0.join(root)).unwrap().is_empty());
        }

        let points = load_funding(&long).unwrap();
        assert_eq!(points.len(), 2);
        assert!(points[0].time < points[1].time);
        assert_eq!(load_funding(&short).unwrap().len(), 2);
    }

    #[test]
    fn default_config_runs_and_can_reach_significance() {
        let dir = Temp::new("config");
        let rows: Vec<Row> = (0..700)
            .map(|i| bar(i, 100.0 + (i as f64 / 17.0).sin() * 8.0))
            .collect();
        let path = dir.write("BTC_USDT_USDT-1h-futures.feather", &ms_feather(&rows));
        let loaded = load_candles(&path, None).unwrap();
        let config = default_run_config(&loaded.dataset, 7);
        config.validate().unwrap();
        // With too few trials no corrected p-value could ever pass alpha.
        let smallest = 1.0 / (config.random_baseline_trials as f64 + 1.0);
        assert!(smallest * (config.candidate_grid.len() as f64) < config.alpha);
        let longest_hold = 72;
        assert!(config.holdout.purge_bars >= longest_hold);
        let report = super::super::run_research(&loaded.dataset, &config).unwrap();
        assert_eq!(report.candidates.len(), 12);
        for candidate in &report.candidates {
            assert!(!strategy_label(&candidate.params).is_empty());
            if candidate.holdout_metrics.net_expectancy <= 0.0 {
                assert_eq!(verdict(candidate), "No edge shown");
            }
        }
    }
}
