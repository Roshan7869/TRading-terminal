//! Historical public trades from Bybit's daily files on `public.bybit.com`,
//! and the recent-trade endpoint for the newest trades.
//!
//! Perpetual days are `trading/{SYMBOL}/{SYMBOL}{YYYY-MM-DD}.csv.gz` with
//! timestamps in seconds, possibly with a fraction. Spot days are
//! `spot/{SYMBOL}/{SYMBOL}_{YYYY-MM-DD}.csv.gz` with timestamps in
//! milliseconds. Either file may list its rows newest first.

use super::{BybitLimiter, FETCH_DOMAIN, HttpHub, MarketKind, raw_qty_unit_from_market_type};
use crate::adapter::hub::AdapterError;
use crate::{
    AggressorSide, Price, TickerInfo, Trade, UnixMs,
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use chrono::NaiveDate;
use csv::{ReaderBuilder, StringRecord, Trim};
use flate2::read::MultiGzDecoder;
use serde::Deserialize;
use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};

const PUBLIC_BASE: &str = "https://public.bybit.com";
const MAX_COMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const RECENT_LIMIT: usize = 1000;
const RECENT_LIMIT_SPOT: usize = 60;
const MS_PER_DAY: u64 = 86_400_000;
/// Timestamps from here up are milliseconds. In seconds this is the year 5138,
/// and in milliseconds the year 1973, so the two never overlap in practice.
const MILLIS_FROM: u64 = 100_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    Perp,
    Spot,
}

impl Layout {
    fn of(market: MarketKind) -> Self {
        match market {
            MarketKind::Spot => Self::Spot,
            MarketKind::LinearPerps | MarketKind::InversePerps => Self::Perp,
        }
    }

    fn dir(self) -> &'static str {
        match self {
            Self::Perp => "trading",
            Self::Spot => "spot",
        }
    }

    fn file_name(self, symbol: &str, day: NaiveDate) -> String {
        let day = day.format("%Y-%m-%d");
        match self {
            Self::Perp => format!("{symbol}{day}.csv.gz"),
            Self::Spot => format!("{symbol}_{day}.csv.gz"),
        }
    }

    fn qty_column(self) -> &'static str {
        match self {
            Self::Perp => "size",
            Self::Spot => "volume",
        }
    }
}

fn category_and_recent_limit(market: MarketKind) -> (&'static str, usize) {
    match market {
        MarketKind::Spot => ("spot", RECENT_LIMIT_SPOT),
        MarketKind::LinearPerps => ("linear", RECENT_LIMIT),
        MarketKind::InversePerps => ("inverse", RECENT_LIMIT),
    }
}

/// Symbols become path components, so only plain names pass.
fn validate_symbol(symbol: &str) -> Result<(), AdapterError> {
    let plain = !symbol.is_empty()
        && symbol.len() <= 64
        && symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if plain {
        Ok(())
    } else {
        Err(AdapterError::InvalidRequest(format!(
            "Symbol is not usable as a Bybit file name: {symbol:?}"
        )))
    }
}

fn io_error(context: &str, err: io::Error) -> AdapterError {
    AdapterError::ParseError(format!("{context}: {err}"))
}

/// Milliseconds since the epoch from a Bybit timestamp, read as decimal text so
/// that no float rounding moves a trade into another millisecond. Fractions
/// below a millisecond are cut.
fn parse_time_ms(raw: &str) -> Option<u64> {
    let (whole, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() || !digits(whole) || !digits(fraction) {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    if whole >= MILLIS_FROM {
        return Some(whole);
    }
    let mut millis = 0;
    for (place, digit) in fraction.bytes().take(3).enumerate() {
        millis += u64::from(digit - b'0') * 10u64.pow(2 - place as u32);
    }
    whole.checked_mul(1000)?.checked_add(millis)
}

fn parse_positive(raw: &str) -> Option<f64> {
    let value: f64 = raw.parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn side_of(raw: &str) -> AggressorSide {
    if raw.eq_ignore_ascii_case("buy") {
        AggressorSide::NativeBuy
    } else if raw.eq_ignore_ascii_case("sell") {
        AggressorSide::NativeSell
    } else {
        AggressorSide::Unknown
    }
}

fn to_trade(
    time_ms: u64,
    side: AggressorSide,
    price: f64,
    size: f64,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
) -> Trade {
    Trade {
        time: UnixMs::new(time_ms),
        is_sell: side.is_sell(),
        price: Price::from_f64(price).round_to_min_tick(ticker_info.min_ticksize),
        qty: qty_norm.normalize_qty(size, price),
        side,
        off_book: crate::unit::Qty::ZERO,
    }
}

/// Files list rows newest first in some cases. Trades that share a timestamp
/// are ordered only by their place in the file, so the file order is restored
/// before the stable sort.
fn restore_order(trades: &mut [Trade]) {
    let newest_first = matches!(
        (trades.first(), trades.last()),
        (Some(first), Some(last)) if first.time.as_u64() > last.time.as_u64()
    );
    if newest_first {
        trades.reverse();
    }
    trades.sort_by_key(|trade| trade.time.as_u64());
}

/// Malformed rows are skipped and counted; more than one in a thousand means
/// the file itself is not what it claims to be.
fn check_malformed(malformed: u64, total: u64) -> Result<(), AdapterError> {
    if malformed == 0 {
        return Ok(());
    }
    if malformed.saturating_mul(1000) > total {
        return Err(AdapterError::ParseError(format!(
            "{malformed} of {total} Bybit trade rows are malformed"
        )));
    }
    log::warn!("Skipped {malformed} malformed of {total} Bybit trade rows");
    Ok(())
}

/// Column positions are looked up by header name, so a reordered file still
/// reads correctly.
struct Columns {
    time: usize,
    side: usize,
    price: usize,
    size: usize,
}

impl Columns {
    fn find(headers: &StringRecord, layout: Layout) -> Result<Self, AdapterError> {
        let index = |name: &str| {
            headers
                .iter()
                .position(|header| header.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    AdapterError::ParseError(format!("Bybit trade file has no `{name}` column"))
                })
        };
        Ok(Self {
            time: index("timestamp")?,
            side: index("side")?,
            price: index("price")?,
            size: index(layout.qty_column())?,
        })
    }

    fn trade(
        &self,
        record: &StringRecord,
        ticker_info: TickerInfo,
        qty_norm: QtyNormalization,
    ) -> Option<Trade> {
        let time = parse_time_ms(record.get(self.time)?)?;
        let side = side_of(record.get(self.side)?);
        let price = parse_positive(record.get(self.price)?)?;
        let size = parse_positive(record.get(self.size)?)?;
        Some(to_trade(time, side, price, size, ticker_info, qty_norm))
    }
}

#[derive(Debug)]
enum DayError {
    /// The compressed stream is damaged or cut short.
    Corrupt(String),
    Invalid(AdapterError),
}

fn read_failure(err: csv::Error) -> DayError {
    if err.is_io_error() {
        DayError::Corrupt(err.to_string())
    } else {
        DayError::Invalid(AdapterError::ParseError(format!(
            "Bybit trade file is unreadable: {err}"
        )))
    }
}

/// Counts the decompressed bytes and records when the limit is hit, so the
/// caller can tell a size violation from a damaged stream.
struct Bounded<R> {
    inner: R,
    read: u64,
    limit: u64,
    exceeded: bool,
}

impl<R: Read> Read for Bounded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            self.exceeded = true;
            return Err(io::Error::other("decompressed size limit exceeded"));
        }
        Ok(n)
    }
}

fn read_rows<R: Read>(
    reader: R,
    layout: Layout,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
    from_ms: u64,
) -> Result<Vec<Trade>, DayError> {
    let mut csv = ReaderBuilder::new().trim(Trim::All).from_reader(reader);
    let headers = csv.headers().map_err(read_failure)?.clone();
    if headers.is_empty() {
        log::warn!("Bybit trade file is empty");
        return Ok(Vec::new());
    }
    let columns = Columns::find(&headers, layout).map_err(DayError::Invalid)?;

    let mut trades = Vec::new();
    let mut total: u64 = 0;
    let mut malformed: u64 = 0;
    for record in csv.records() {
        total += 1;
        let record = match record {
            Ok(record) => record,
            Err(err) if err.is_io_error() => return Err(DayError::Corrupt(err.to_string())),
            Err(_) => {
                malformed += 1;
                continue;
            }
        };
        match columns.trade(&record, ticker_info, qty_norm) {
            Some(trade) if trade.time.as_u64() >= from_ms => trades.push(trade),
            Some(_) => {}
            None => malformed += 1,
        }
    }
    check_malformed(malformed, total).map_err(DayError::Invalid)?;
    restore_order(&mut trades);
    Ok(trades)
}

/// Trades at or after `from_ms`, oldest first. The day's compressed bytes are
/// read as a stream, so only the decoded rows are held in memory.
fn parse_day<R: Read>(
    source: R,
    layout: Layout,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
    from_ms: u64,
    max_decompressed: u64,
) -> Result<Vec<Trade>, DayError> {
    let mut bounded = Bounded {
        inner: MultiGzDecoder::new(source),
        read: 0,
        limit: max_decompressed,
        exceeded: false,
    };
    let parsed = read_rows(&mut bounded, layout, ticker_info, qty_norm, from_ms);
    if bounded.exceeded {
        return Err(DayError::Invalid(AdapterError::ParseError(format!(
            "Bybit trade file is larger than {max_decompressed} bytes once decompressed"
        ))));
    }
    parsed
}

async fn parse_file(
    path: PathBuf,
    layout: Layout,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
    from_ms: u64,
) -> Result<Vec<Trade>, DayError> {
    let parsed = tokio::task::spawn_blocking(move || -> Result<Vec<Trade>, DayError> {
        let size = std::fs::metadata(&path)
            .map_err(|e| DayError::Invalid(io_error("Failed to read trade file size", e)))?
            .len();
        if size > MAX_COMPRESSED_BYTES {
            return Err(DayError::Invalid(AdapterError::ParseError(format!(
                "Bybit trade file is larger than {MAX_COMPRESSED_BYTES} bytes"
            ))));
        }
        let file = File::open(&path)
            .map_err(|e| DayError::Invalid(io_error("Failed to open trade file", e)))?;
        parse_day(
            BufReader::new(file),
            layout,
            ticker_info,
            qty_norm,
            from_ms,
            MAX_DECOMPRESSED_BYTES,
        )
    })
    .await;

    parsed.unwrap_or_else(|err| {
        Err(DayError::Invalid(AdapterError::ParseError(format!(
            "Bybit trade parsing task failed: {err}"
        ))))
    })
}

fn write_bounded(
    out: &mut impl Write,
    written: &mut u64,
    chunk: &[u8],
    limit: u64,
) -> Result<(), AdapterError> {
    *written = written.saturating_add(chunk.len() as u64);
    if *written > limit {
        return Err(AdapterError::ParseError(format!(
            "Bybit trade file is larger than {limit} bytes"
        )));
    }
    out.write_all(chunk)
        .map_err(|e| io_error("Failed to write trade file", e))
}

/// Downloads a day into `dir` under a temporary name and renames it into place
/// only when complete, so an interrupted download is never read as a cache.
/// Returns `false` when the day is not published.
async fn download(
    client: &reqwest::Client,
    url: &str,
    dir: &Path,
    name: &str,
) -> Result<bool, AdapterError> {
    log::info!("Downloading {url}");
    let mut response = client.get(url).send().await.map_err(AdapterError::from)?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if !status.is_success() {
        return Err(AdapterError::InvalidRequest(format!(
            "Failed to fetch {url}: {status}"
        )));
    }

    std::fs::create_dir_all(dir).map_err(|e| io_error("Failed to create cache folder", e))?;
    let part = dir.join(format!("{name}.part"));
    if let Err(err) = write_body(&mut response, &part).await {
        let _ = std::fs::remove_file(&part);
        return Err(err);
    }
    std::fs::rename(&part, dir.join(name))
        .map_err(|e| io_error("Failed to move trade file into place", e))?;
    Ok(true)
}

async fn write_body(response: &mut reqwest::Response, part: &Path) -> Result<(), AdapterError> {
    let mut file = File::create(part).map_err(|e| io_error("Failed to create trade file", e))?;
    let mut written = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(AdapterError::from)? {
        write_bounded(&mut file, &mut written, &chunk, MAX_COMPRESSED_BYTES)?;
    }
    file.sync_all()
        .map_err(|e| io_error("Failed to flush trade file", e))
}

enum DayFile {
    Trades(Vec<Trade>),
    Missing,
}

/// A cached day that cannot be decompressed is deleted and downloaded once
/// more; a freshly downloaded day that is damaged is an error.
async fn load_day(
    client: &reqwest::Client,
    dir: &Path,
    layout: Layout,
    symbol: &str,
    day: NaiveDate,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
    from_ms: u64,
) -> Result<DayFile, AdapterError> {
    let name = layout.file_name(symbol, day);
    let url = format!("{PUBLIC_BASE}/{}/{symbol}/{name}", layout.dir());
    let path = dir.join(&name);

    if path.is_file() {
        match parse_file(path.clone(), layout, ticker_info, qty_norm, from_ms).await {
            Ok(trades) => return Ok(DayFile::Trades(trades)),
            Err(DayError::Corrupt(reason)) => {
                log::warn!(
                    "Cached Bybit trade file {} is damaged, downloading it again: {reason}",
                    path.display()
                );
                if let Err(err) = std::fs::remove_file(&path) {
                    log::warn!("Failed to delete {}: {err}", path.display());
                }
            }
            Err(DayError::Invalid(err)) => return Err(err),
        }
    }

    if !download(client, &url, dir, &name).await? {
        return Ok(DayFile::Missing);
    }
    match parse_file(path.clone(), layout, ticker_info, qty_norm, from_ms).await {
        Ok(trades) => Ok(DayFile::Trades(trades)),
        Err(DayError::Corrupt(reason)) => {
            let _ = std::fs::remove_file(&path);
            Err(AdapterError::ParseError(format!(
                "Downloaded Bybit trade file {url} is damaged: {reason}"
            )))
        }
        Err(DayError::Invalid(err)) => Err(err),
    }
}

#[derive(Debug, Deserialize)]
struct RecentResponse {
    #[serde(rename = "retCode")]
    ret_code: i64,
    #[serde(rename = "retMsg", default)]
    ret_msg: String,
    result: RecentResult,
}

#[derive(Debug, Deserialize)]
struct RecentResult {
    #[serde(default)]
    list: Vec<RecentTrade>,
}

#[derive(Debug, Deserialize)]
struct RecentTrade {
    time: String,
    side: String,
    price: String,
    size: String,
}

impl RecentTrade {
    fn to_trade(&self, ticker_info: TickerInfo, qty_norm: QtyNormalization) -> Option<Trade> {
        let time = parse_time_ms(&self.time)?;
        let price = parse_positive(&self.price)?;
        let size = parse_positive(&self.size)?;
        Some(to_trade(
            time,
            side_of(&self.side),
            price,
            size,
            ticker_info,
            qty_norm,
        ))
    }
}

/// The recent-trade list holds every trade from its oldest entry up to now,
/// so it can stand in for the missing part of a day only if that oldest entry
/// is strictly before `from`. An entry exactly at `from` may share its
/// millisecond with trades the list has already dropped.
fn recent_covers(oldest_ms: Option<u64>, from: u64) -> bool {
    oldest_ms.is_some_and(|oldest| oldest < from)
}

/// Trades at or after `cursor` from the recent-trade endpoint. Refuses when
/// the list does not reach back to `cursor`, since trades would be missing.
async fn recent_trades(
    hub: &mut HttpHub<BybitLimiter>,
    ticker_info: TickerInfo,
    market: MarketKind,
    symbol: &str,
    qty_norm: QtyNormalization,
    cursor: u64,
) -> Result<Vec<Trade>, AdapterError> {
    let (category, limit) = category_and_recent_limit(market);
    let url = format!(
        "{FETCH_DOMAIN}/v5/market/recent-trade?category={category}&symbol={symbol}&limit={limit}"
    );
    let response: RecentResponse = hub.get_json(&url, 1).await?;
    if response.ret_code != 0 {
        return Err(AdapterError::ParseError(format!(
            "Bybit recent trade request failed: {} ({})",
            response.ret_msg, response.ret_code
        )));
    }

    let total = response.result.list.len() as u64;
    let mut malformed = 0u64;
    let mut trades: Vec<Trade> = response
        .result
        .list
        .iter()
        .filter_map(|raw| {
            let trade = raw.to_trade(ticker_info, qty_norm);
            if trade.is_none() {
                malformed += 1;
            }
            trade
        })
        .collect();
    check_malformed(malformed, total)?;
    restore_order(&mut trades);

    let oldest = trades.first().map(|trade| trade.time.as_u64());
    if !recent_covers(oldest, cursor) {
        let day = utc_date(cursor)?;
        return Err(AdapterError::InvalidRequest(format!(
            "Bybit has not published the trade file for {day} yet, and the recent-trade endpoint does not reach back to {cursor}"
        )));
    }
    trades.retain(|trade| trade.time.as_u64() >= cursor);
    Ok(trades)
}

/// The day most recently read to its end, with the time from which it holds no
/// more trades. Paging asks for the same day again and again, so this lets a
/// call skip a day it has already served instead of parsing it again.
static DAY_EXHAUSTED: Mutex<Option<(PathBuf, NaiveDate, u64)>> = Mutex::new(None);

fn exhausted_from(dir: &Path, day: NaiveDate) -> Option<u64> {
    let slot = DAY_EXHAUSTED.lock().unwrap_or_else(PoisonError::into_inner);
    slot.as_ref()
        .filter(|(cached_dir, cached_day, _)| cached_dir == dir && *cached_day == day)
        .map(|(_, _, from_ms)| *from_ms)
}

fn remember_exhausted(dir: &Path, day: NaiveDate, from_ms: u64) {
    let mut slot = DAY_EXHAUSTED.lock().unwrap_or_else(PoisonError::into_inner);
    *slot = Some((dir.to_path_buf(), day, from_ms));
}

#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// A UTC day that is over, read from its published file.
    Day(NaiveDate),
    /// Today, which has no file yet.
    Recent,
}

fn utc_date(ms: u64) -> Result<NaiveDate, AdapterError> {
    i64::try_from(ms)
        .ok()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|time| time.date_naive())
        .ok_or_else(|| AdapterError::InvalidRequest(format!("Timestamp {ms} is out of range")))
}

fn source_at(cursor_ms: u64, now_ms: u64) -> Result<Source, AdapterError> {
    let day = utc_date(cursor_ms)?;
    let today = utc_date(now_ms)?;
    Ok(if day < today {
        Source::Day(day)
    } else {
        Source::Recent
    })
}

/// UTC days are whole multiples of 24 hours since the epoch.
fn next_utc_midnight(ms: u64) -> u64 {
    (ms / MS_PER_DAY + 1) * MS_PER_DAY
}

/// Trades from `from` onwards, oldest first. A past day returns the rest of
/// its file. A day with no trades from `from` on is skipped, so paging does
/// not stop early. Today, and any day whose file is not published, use the
/// recent-trade endpoint when it covers `from`.
pub(super) async fn fetch_trades(
    hub: &mut HttpHub<BybitLimiter>,
    ticker_info: TickerInfo,
    from: UnixMs,
    data_path: Option<PathBuf>,
) -> Result<Vec<Trade>, AdapterError> {
    let Some(data_path) = data_path else {
        return Err(AdapterError::InvalidRequest(
            "Bybit trades fetch requires data_path".to_string(),
        ));
    };

    let (symbol, market) = ticker_info.ticker.to_full_symbol_and_type();
    validate_symbol(&symbol)?;
    let layout = Layout::of(market);
    let dir = data_path.join(layout.dir()).join(&symbol);
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(market),
    );
    let now = UnixMs::now().as_u64();
    let client = hub.client().clone();

    let mut cursor = from.as_u64();
    if cursor >= now {
        return Ok(Vec::new());
    }

    loop {
        match source_at(cursor, now)? {
            Source::Recent => {
                return recent_trades(hub, ticker_info, market, &symbol, qty_norm, cursor).await;
            }
            Source::Day(day) => {
                if exhausted_from(&dir, day).is_some_and(|from_ms| cursor >= from_ms) {
                    cursor = next_utc_midnight(cursor);
                    continue;
                }
                match load_day(
                    &client,
                    &dir,
                    layout,
                    &symbol,
                    day,
                    ticker_info,
                    qty_norm,
                    cursor,
                )
                .await?
                {
                    DayFile::Trades(trades) if !trades.is_empty() => {
                        // The rest of the file was returned, so nothing in this
                        // day follows its last trade.
                        if let Some(last) = trades.last() {
                            remember_exhausted(&dir, day, last.time.as_u64().saturating_add(1));
                        }
                        return Ok(trades);
                    }
                    DayFile::Trades(_) => {
                        remember_exhausted(&dir, day, cursor);
                        cursor = next_utc_midnight(cursor);
                    }
                    DayFile::Missing => {
                        return recent_trades(hub, ticker_info, market, &symbol, qty_norm, cursor)
                            .await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ticker, adapter::Exchange};

    const HEADER_PERP: &str = "timestamp,symbol,side,size,price,tickDirection,trdMatchID,grossValue,homeNotional,foreignNotional";

    fn info(exchange: Exchange) -> TickerInfo {
        TickerInfo::new(Ticker::new("BTCUSDT", exchange), 0.1, 0.001, None)
    }

    fn norm(ticker_info: TickerInfo, market: MarketKind) -> QtyNormalization {
        QtyNormalization::with_raw_qty_unit(
            false,
            ticker_info,
            raw_qty_unit_from_market_type(market),
        )
    }

    fn gzip(text: &str) -> Vec<u8> {
        use flate2::{Compression, write::GzEncoder};
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(text.as_bytes()).expect("write");
        encoder.finish().expect("finish")
    }

    fn perp_row(time: &str, side: &str, size: &str) -> String {
        format!("{time},BTCUSDT,{side},{size},35000.5,ZeroPlusTick,id,1,1,1")
    }

    fn parse_perp(text: &str, from_ms: u64) -> Result<Vec<Trade>, DayError> {
        let info = info(Exchange::BybitLinear);
        parse_day(
            &gzip(text)[..],
            Layout::Perp,
            info,
            norm(info, MarketKind::LinearPerps),
            from_ms,
            MAX_DECOMPRESSED_BYTES,
        )
    }

    #[test]
    fn parses_time_in_seconds_with_fraction_at_millisecond_precision() {
        assert_eq!(parse_time_ms("1700000000"), Some(1_700_000_000_000));
        assert_eq!(parse_time_ms("1700000000.5"), Some(1_700_000_000_500));
        assert_eq!(parse_time_ms("1700000000.1"), Some(1_700_000_000_100));
        assert_eq!(parse_time_ms("1700000000.123456"), Some(1_700_000_000_123));
        assert_eq!(parse_time_ms("1700000000.1234"), Some(1_700_000_000_123));
        assert_eq!(parse_time_ms("1700000000."), Some(1_700_000_000_000));
        // Milliseconds, with or without a fraction.
        assert_eq!(parse_time_ms("1700000000123"), Some(1_700_000_000_123));
        assert_eq!(parse_time_ms("1700000000123.9"), Some(1_700_000_000_123));
    }

    #[test]
    fn rejects_malformed_timestamps() {
        for raw in ["", ".5", "1.2.3", "-1", "1e9", "12a", "1700000000.1x", " 1"] {
            assert_eq!(parse_time_ms(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn perpetual_file_in_fractional_seconds_is_read() {
        let text = format!(
            "{HEADER_PERP}\n{}\n{}\n",
            perp_row("1700000000.5", "Buy", "0.5"),
            perp_row("1700000001.25", "Sell", "2"),
        );
        let trades = parse_perp(&text, 0).expect("parse");
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0].time.as_u64(), 1_700_000_000_500);
        assert_eq!(trades[0].side, AggressorSide::NativeBuy);
        assert_eq!(trades[0].qty.to_f64(), 0.5);
        assert_eq!(trades[1].time.as_u64(), 1_700_000_001_250);
        assert_eq!(trades[1].side, AggressorSide::NativeSell);
        assert!(trades[1].is_sell);
    }

    #[test]
    fn spot_file_in_milliseconds_is_read() {
        let info = info(Exchange::BybitSpot);
        let text = "id,timestamp,price,volume,side\n\
                    1,1700000000123,35000.5,0.01,Buy\n\
                    2,1700000000124,35001.0,0.02,Sell\n\
                    3,1700000000125,35001.0,0.03,Other\n";
        let trades = parse_day(
            &gzip(text)[..],
            Layout::Spot,
            info,
            norm(info, MarketKind::Spot),
            0,
            MAX_DECOMPRESSED_BYTES,
        )
        .expect("parse");
        assert_eq!(trades.len(), 3);
        assert_eq!(trades[0].time.as_u64(), 1_700_000_000_123);
        assert_eq!(trades[0].qty.to_f64(), 0.01);
        assert_eq!(
            trades[0].price,
            Price::from_f64(35000.5).round_to_min_tick(info.min_ticksize)
        );
        assert_eq!(trades[1].side, AggressorSide::NativeSell);
        assert_eq!(trades[2].side, AggressorSide::Unknown);
    }

    #[test]
    fn newest_first_file_is_restored_to_file_order_within_a_second() {
        // Newest first. The two trades at 1.5 s keep their file order: the
        // Buy is the later trade.
        let text = format!(
            "{HEADER_PERP}\n{}\n{}\n{}\n{}\n",
            perp_row("1700000002", "Sell", "1"),
            perp_row("1700000001.5", "Buy", "2"),
            perp_row("1700000001.5", "Sell", "3"),
            perp_row("1700000000.25", "Buy", "4"),
        );
        let trades = parse_perp(&text, 0).expect("parse");
        let sizes: Vec<f64> = trades.iter().map(|t| t.qty.to_f64()).collect();
        assert_eq!(sizes, vec![4.0, 3.0, 2.0, 1.0]);
        let times: Vec<u64> = trades.iter().map(|t| t.time.as_u64()).collect();
        assert!(times.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn rows_before_from_are_dropped() {
        let text = format!(
            "{HEADER_PERP}\n{}\n{}\n",
            perp_row("1700000000", "Buy", "1"),
            perp_row("1700000005", "Buy", "2"),
        );
        let trades = parse_perp(&text, 1_700_000_001_000).expect("parse");
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].qty.to_f64(), 2.0);
    }

    #[test]
    fn one_bad_row_in_three_is_an_error_and_one_in_two_thousand_is_skipped() {
        let bad = format!(
            "{HEADER_PERP}\n{}\n{}\nnot-a-time,BTCUSDT,Buy,1,35000,x,y,1,1,1\n",
            perp_row("1700000000", "Buy", "1"),
            perp_row("1700000001", "Buy", "1"),
        );
        assert!(matches!(
            parse_perp(&bad, 0),
            Err(DayError::Invalid(AdapterError::ParseError(_)))
        ));

        let mut many = format!("{HEADER_PERP}\n");
        for i in 0..1999u64 {
            many.push_str(&perp_row(&format!("{}", 1_700_000_000 + i), "Buy", "1"));
            many.push('\n');
        }
        many.push_str("garbage\n");
        let trades = parse_perp(&many, 0).expect("one bad row in 2000 is skipped");
        assert_eq!(trades.len(), 1999);
    }

    #[test]
    fn missing_column_is_an_error_even_when_other_columns_move() {
        let no_price = "timestamp,symbol,side,size,tickDirection\n1700000000,BTCUSDT,Buy,1,x\n";
        let err = parse_perp(no_price, 0).expect_err("missing price");
        match err {
            DayError::Invalid(AdapterError::ParseError(msg)) => {
                assert!(msg.contains("price"), "{msg}");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Reordered columns still read by name.
        let reordered = "side,price,size,timestamp\nBuy,35000.5,2,1700000000\n";
        let trades = parse_perp(reordered, 0).expect("reordered");
        assert_eq!(trades[0].qty.to_f64(), 2.0);
    }

    #[test]
    fn truncated_gzip_is_reported_as_corrupt() {
        let mut text = format!("{HEADER_PERP}\n");
        for i in 0..500u64 {
            text.push_str(&perp_row(&format!("{}", 1_700_000_000 + i), "Buy", "1"));
            text.push('\n');
        }
        let bytes = gzip(&text);
        let cut = &bytes[..bytes.len() - 12];
        let info = info(Exchange::BybitLinear);
        let result = parse_day(
            cut,
            Layout::Perp,
            info,
            norm(info, MarketKind::LinearPerps),
            0,
            MAX_DECOMPRESSED_BYTES,
        );
        assert!(matches!(result, Err(DayError::Corrupt(_))), "{result:?}");
    }

    #[test]
    fn decompressed_size_bound_is_enforced() {
        let text = format!("{HEADER_PERP}\n{}\n", perp_row("1700000000", "Buy", "1"));
        let info = info(Exchange::BybitLinear);
        let result = parse_day(
            &gzip(&text)[..],
            Layout::Perp,
            info,
            norm(info, MarketKind::LinearPerps),
            0,
            32,
        );
        match result {
            Err(DayError::Invalid(AdapterError::ParseError(msg))) => {
                assert!(msg.contains("larger"), "{msg}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn compressed_size_bound_is_enforced() {
        let mut out = Vec::new();
        let mut written = 0;
        write_bounded(&mut out, &mut written, b"0123", 8).expect("within bound");
        write_bounded(&mut out, &mut written, b"4567", 8).expect("at bound");
        assert!(write_bounded(&mut out, &mut written, b"8", 8).is_err());
    }

    #[test]
    fn path_unsafe_symbols_are_refused() {
        for symbol in [
            "",
            "../BTCUSDT",
            "BTC/USDT",
            "BTC USDT",
            "BTC.USDT",
            "BTC\\X",
        ] {
            assert!(validate_symbol(symbol).is_err(), "{symbol:?}");
        }
        for symbol in ["BTCUSDT", "BTC-USD_1", "1000PEPEUSDT"] {
            assert!(validate_symbol(symbol).is_ok(), "{symbol:?}");
        }
    }

    #[test]
    fn file_names_follow_the_published_layout() {
        let day = NaiveDate::from_ymd_opt(2025, 6, 2).expect("date");
        assert_eq!(
            Layout::Perp.file_name("BTCUSDT", day),
            "BTCUSDT2025-06-02.csv.gz"
        );
        assert_eq!(
            Layout::Spot.file_name("BTCUSDT", day),
            "BTCUSDT_2025-06-02.csv.gz"
        );
        assert_eq!(Layout::Spot.dir(), "spot");
        assert_eq!(Layout::Perp.dir(), "trading");
    }

    fn ms(text: &str) -> u64 {
        chrono::DateTime::parse_from_rfc3339(text)
            .expect("rfc3339")
            .timestamp_millis() as u64
    }

    #[test]
    fn day_selection_uses_the_utc_day_of_the_cursor() {
        let now = ms("2025-06-03T08:00:00Z");
        assert_eq!(
            source_at(ms("2025-06-01T12:00:00Z"), now).expect("day"),
            Source::Day(NaiveDate::from_ymd_opt(2025, 6, 1).expect("date"))
        );
        // Yesterday, late in the day, is still a past day.
        assert_eq!(
            source_at(ms("2025-06-02T23:59:59.999Z"), now).expect("day"),
            Source::Day(NaiveDate::from_ymd_opt(2025, 6, 2).expect("date"))
        );
        assert_eq!(
            source_at(ms("2025-06-03T00:00:00Z"), now).expect("today"),
            Source::Recent
        );
        assert_eq!(
            next_utc_midnight(ms("2025-06-01T12:00:00Z")),
            ms("2025-06-02T00:00:00Z")
        );
    }

    #[test]
    fn a_day_read_to_its_end_is_not_parsed_again_for_later_cursors() {
        let dir = PathBuf::from("/tmp/bybit-test-exhausted-day");
        let day = NaiveDate::from_ymd_opt(2020, 1, 2).expect("date");
        assert_eq!(exhausted_from(&dir, day), None);

        // The served trades ended at 1_577_923_200_500; the next cursor is one ms on.
        remember_exhausted(&dir, day, 1_577_923_200_501);
        let skip = |cursor: u64| exhausted_from(&dir, day).is_some_and(|from| cursor >= from);
        assert!(skip(1_577_923_200_501));
        assert!(!skip(1_577_923_200_500));

        // Another day, or another folder, is not known to be exhausted.
        let next_day = day.succ_opt().expect("next day");
        assert_eq!(exhausted_from(&dir, next_day), None);
        assert_eq!(
            exhausted_from(&PathBuf::from("/tmp/bybit-test-other"), day),
            None
        );
    }

    #[test]
    fn recent_fallback_is_accepted_only_when_it_reaches_back_to_from() {
        assert!(recent_covers(Some(100), 150));
        assert!(!recent_covers(Some(150), 150));
        assert!(!recent_covers(Some(200), 150));
        assert!(!recent_covers(None, 150));
    }

    #[test]
    fn recent_trade_response_in_documented_shape_is_converted() {
        // Shape of the documented response, not a live capture.
        let json = r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[
            {"execId":"2","symbol":"BTCUSDT","price":"35000.5","size":"0.5","side":"Sell",
             "time":"1700000001250","isBlockTrade":false,"seq":2},
            {"execId":"1","symbol":"BTCUSDT","price":"35000.0","size":"1","side":"Buy",
             "time":"1700000000500","isBlockTrade":false,"seq":1}]}}"#;
        let response: RecentResponse = serde_json::from_str(json).expect("parse");
        assert_eq!(response.ret_code, 0);
        let info = info(Exchange::BybitLinear);
        let qty = norm(info, MarketKind::LinearPerps);
        let mut trades: Vec<Trade> = response
            .result
            .list
            .iter()
            .filter_map(|raw| raw.to_trade(info, qty))
            .collect();
        assert_eq!(trades.len(), 2);
        restore_order(&mut trades);
        assert_eq!(trades[0].time.as_u64(), 1_700_000_000_500);
        assert_eq!(trades[0].side, AggressorSide::NativeBuy);
        assert_eq!(trades[1].qty.to_f64(), 0.5);
    }
}
