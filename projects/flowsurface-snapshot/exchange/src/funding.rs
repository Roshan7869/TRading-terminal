//! Settled funding history for perpetual contracts, read from public REST endpoints.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::{Client, Method};
use serde_json::Value;

use crate::{
    Price, Ticker, UnixMs,
    adapter::{AdapterError, FetchError, MarketKind, Venue},
};

/// Fraction of a funding interval, stored in 1e-10 units (`0.0001` is `1_000_000`).
const RATE_SCALE: u32 = 10;

/// Decimal places of the atomic unit used by `Price` (10^-11).
const PRICE_SCALE: u32 = 11;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PAGES: usize = 100;

const BINANCE_LINEAR_URL: &str = "https://fapi.binance.com/fapi/v1/fundingRate";
const BINANCE_INVERSE_URL: &str = "https://dapi.binance.com/dapi/v1/fundingRate";
const BINANCE_PAGE_LIMIT: usize = 1000;

const BYBIT_URL: &str = "https://api.bybit.com/v5/market/funding/history";
const BYBIT_PAGE_LIMIT: usize = 200;

const OKX_URL: &str = "https://www.okx.com/api/v5/public/funding-rate-history";
const OKX_PAGE_LIMIT: usize = 100;

const HYPERLIQUID_URL: &str = "https://api.hyperliquid.xyz/info";
const HOUR_MS: u64 = 3_600_000;
const BYBIT_CANDLE_URL: &str = "https://api.bybit.com/v5/market/mark-price-kline";
const BYBIT_CANDLE_LIMIT: u64 = 1000;
const OKX_CANDLE_URL: &str = "https://www.okx.com/api/v5/market/history-mark-price-candles";

const HYPERLIQUID_PAGE_LIMIT: usize = 500;

/// One funding settlement a venue has published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingSettlement {
    pub settled_at: UnixMs,
    /// Fraction per interval, in 1e-10 units.
    pub rate_e10: i64,
    /// Price at settlement: the venue's own mark for Binance, otherwise the
    /// close of the hour that ended then (mark price, or last trade for
    /// Hyperliquid). `None` when that hour is not published yet.
    pub mark_price: Option<Price>,
}

/// Whether a venue publishes settled funding history through this module.
pub const fn supports_funding(venue: Venue) -> bool {
    matches!(
        venue,
        Venue::Binance | Venue::Bybit | Venue::Hyperliquid | Venue::Okex
    )
}

/// Settlements after `since` (exclusive), oldest first, no duplicates.
pub async fn fetch_settled_funding(
    client: &Client,
    ticker: Ticker,
    since: UnixMs,
) -> Result<Vec<FundingSettlement>, AdapterError> {
    let venue = ticker.exchange.venue();

    if !supports_funding(venue) {
        return Err(AdapterError::InvalidRequest(format!(
            "Funding history is not available for {venue}"
        )));
    }

    let rows = match venue {
        Venue::Binance => fetch_binance(client, ticker, since).await?,
        Venue::Bybit => fetch_bybit(client, ticker, since).await?,
        Venue::Okex => fetch_okx(client, ticker, since).await?,
        Venue::Hyperliquid => fetch_hyperliquid(client, ticker, since).await?,
        Venue::Mexc => return Err(not_supported(venue)),
    };

    let mut rows = finish(rows, since)?;
    if rows.iter().any(|row| row.mark_price.is_none())
        && let (Some(first), Some(last)) = (rows.first(), rows.last())
    {
        let from = hour_before(first.settled_at);
        let to = hour_before(last.settled_at);
        let closes = fetch_hour_closes(client, ticker, from, to).await?;
        for row in rows.iter_mut().filter(|row| row.mark_price.is_none()) {
            row.mark_price = closes.get(&hour_before(row.settled_at)).copied();
        }
    }
    Ok(rows)
}

/// Opening time of the hourly candle that closes at a settlement. Hyperliquid
/// stamps settlements a few milliseconds past the hour.
fn hour_before(settled_at: UnixMs) -> u64 {
    let ms = settled_at.as_u64();
    (ms - ms % HOUR_MS).saturating_sub(HOUR_MS)
}

/// Close of each hourly candle opening in `from..=to`, by opening time.
async fn fetch_hour_closes(
    client: &Client,
    ticker: Ticker,
    from: u64,
    to: u64,
) -> Result<BTreeMap<u64, Price>, AdapterError> {
    let (symbol, market) = ticker.to_full_symbol_and_type();
    let mut closes = BTreeMap::new();
    match ticker.exchange.venue() {
        Venue::Bybit => {
            let category = match market {
                MarketKind::InversePerps => "inverse",
                _ => "linear",
            };
            let symbol = symbol.to_uppercase();
            let mut start = from;
            while start <= to {
                let end = to.min(start + (BYBIT_CANDLE_LIMIT - 1) * HOUR_MS);
                let url = format!(
                    "{BYBIT_CANDLE_URL}?category={category}&symbol={symbol}&interval=60&start={start}&end={end}&limit={BYBIT_CANDLE_LIMIT}"
                );
                let value = request_json(client, Method::GET, &url, None).await?;
                closes.extend(parse_bybit_closes(&value)?);
                start = end + HOUR_MS;
            }
        }
        Venue::Okex => {
            // `after` returns candles older than it, newest first.
            let mut after = to + 1;
            while after > from {
                let url = format!(
                    "{OKX_CANDLE_URL}?instId={symbol}&bar=1H&after={after}&limit={OKX_PAGE_LIMIT}"
                );
                let value = request_json(client, Method::GET, &url, None).await?;
                let page = parse_okx_closes(&value)?;
                let Some(oldest) = page.iter().map(|(time, _)| *time).min() else {
                    break;
                };
                closes.extend(page);
                if oldest >= after {
                    break;
                }
                after = oldest;
            }
        }
        Venue::Hyperliquid => {
            let body = serde_json::json!({
                "type": "candleSnapshot",
                "req": { "coin": symbol, "interval": "1h", "startTime": from, "endTime": to },
            });
            let value = request_json(client, Method::POST, HYPERLIQUID_URL, Some(&body)).await?;
            closes.extend(parse_hyperliquid_closes(&value)?);
        }
        Venue::Binance | Venue::Mexc => {}
    }
    Ok(closes)
}

fn parse_bybit_closes(value: &Value) -> Result<Vec<(u64, Price)>, AdapterError> {
    let ret_code = field(value, "retCode")?.as_i64().unwrap_or(-1);
    if ret_code != 0 {
        let msg = value.get("retMsg").and_then(Value::as_str).unwrap_or("");
        return Err(venue_error("Bybit", &ret_code.to_string(), msg));
    }
    candle_rows(field(field(value, "result")?, "list")?, 0, 4)
}

fn parse_okx_closes(value: &Value) -> Result<Vec<(u64, Price)>, AdapterError> {
    let code = field(value, "code")?.as_str().unwrap_or("?");
    if code != "0" {
        let msg = value.get("msg").and_then(Value::as_str).unwrap_or("");
        return Err(venue_error("OKX", code, msg));
    }
    candle_rows(field(value, "data")?, 0, 4)
}

fn parse_hyperliquid_closes(value: &Value) -> Result<Vec<(u64, Price)>, AdapterError> {
    candle_rows(value, "t", "c")
}

/// Opening time and close of each candle, given where they sit in a row.
fn candle_rows<I: serde_json::value::Index + Copy>(
    rows: &Value,
    time: I,
    close: I,
) -> Result<Vec<(u64, Price)>, AdapterError> {
    rows.as_array()
        .ok_or_else(|| parse_err("candle response has no rows"))?
        .iter()
        .map(|row| {
            let missing = || parse_err("candle row is incomplete");
            let opened = time_value(row.get(time).ok_or_else(missing)?, "candle time")?;
            let text = row.get(close).and_then(Value::as_str).ok_or_else(missing)?;
            let units = parse_decimal_units(text, PRICE_SCALE).map_err(parse_err)?;
            Ok((opened.as_u64(), Price::from_units(units)))
        })
        .collect()
}

async fn fetch_binance(
    client: &Client,
    ticker: Ticker,
    since: UnixMs,
) -> Result<Vec<FundingSettlement>, AdapterError> {
    let (symbol, market) = ticker.to_full_symbol_and_type();
    let base = match market {
        MarketKind::LinearPerps => BINANCE_LINEAR_URL,
        MarketKind::InversePerps => BINANCE_INVERSE_URL,
        MarketKind::Spot => return Err(not_perpetual(ticker)),
    };
    let symbol = symbol.to_uppercase();

    // The endpoint's startTime is inclusive; `since` is exclusive.
    let mut start = since.as_u64().saturating_add(1);
    let mut rows = Vec::new();

    for _ in 0..MAX_PAGES {
        let url = format!("{base}?symbol={symbol}&startTime={start}&limit={BINANCE_PAGE_LIMIT}");
        let page = parse_binance(&request_json(client, Method::GET, &url, None).await?)?;

        let count = page.len();
        let newest = page.iter().map(|row| row.settled_at.as_u64()).max();
        rows.extend(page);

        if count < BINANCE_PAGE_LIMIT {
            return Ok(rows);
        }
        let Some(newest) = newest else {
            return Ok(rows);
        };
        start = newest.saturating_add(1);
    }

    Err(page_limit_exceeded("Binance"))
}

async fn fetch_bybit(
    client: &Client,
    ticker: Ticker,
    since: UnixMs,
) -> Result<Vec<FundingSettlement>, AdapterError> {
    let (symbol, market) = ticker.to_full_symbol_and_type();
    let category = match market {
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
        MarketKind::Spot => return Err(not_perpetual(ticker)),
    };
    let symbol = symbol.to_uppercase();

    // Bybit rejects a request with only startTime, so the window is always bounded.
    // Results come newest first, so the window is walked backwards with endTime.
    let start = since.as_u64().saturating_add(1);
    let mut end = UnixMs::now().as_u64();
    let mut rows = Vec::new();

    for _ in 0..MAX_PAGES {
        if end < start {
            return Ok(rows);
        }
        let url = format!(
            "{BYBIT_URL}?category={category}&symbol={symbol}&startTime={start}&endTime={end}&limit={BYBIT_PAGE_LIMIT}"
        );
        let page = parse_bybit(&request_json(client, Method::GET, &url, None).await?)?;

        let count = page.len();
        let oldest = page.iter().map(|row| row.settled_at.as_u64()).min();
        rows.extend(page);

        if count < BYBIT_PAGE_LIMIT {
            return Ok(rows);
        }
        let Some(oldest) = oldest else {
            return Ok(rows);
        };
        end = oldest.saturating_sub(1);
    }

    Err(page_limit_exceeded("Bybit"))
}

async fn fetch_okx(
    client: &Client,
    ticker: Ticker,
    since: UnixMs,
) -> Result<Vec<FundingSettlement>, AdapterError> {
    let (inst_id, market) = ticker.to_full_symbol_and_type();
    if market == MarketKind::Spot {
        return Err(not_perpetual(ticker));
    }

    // `before` returns records newer than the timestamp; `after` returns older ones.
    // Start with the newest records after `since`, then page backwards until `since`.
    let mut url = format!(
        "{OKX_URL}?instId={inst_id}&before={}&limit={OKX_PAGE_LIMIT}",
        since.as_u64()
    );
    let mut rows = Vec::new();

    for _ in 0..MAX_PAGES {
        let page = parse_okx(&request_json(client, Method::GET, &url, None).await?)?;

        let count = page.len();
        let oldest = page.iter().map(|row| row.settled_at).min();
        rows.extend(page);

        if count < OKX_PAGE_LIMIT {
            return Ok(rows);
        }
        let Some(oldest) = oldest else {
            return Ok(rows);
        };
        if oldest <= since {
            return Ok(rows);
        }
        url = format!(
            "{OKX_URL}?instId={inst_id}&after={}&limit={OKX_PAGE_LIMIT}",
            oldest.as_u64()
        );
    }

    Err(page_limit_exceeded("OKX"))
}

async fn fetch_hyperliquid(
    client: &Client,
    ticker: Ticker,
    since: UnixMs,
) -> Result<Vec<FundingSettlement>, AdapterError> {
    let (coin, market) = ticker.to_full_symbol_and_type();
    if market != MarketKind::LinearPerps {
        return Err(not_perpetual(ticker));
    }

    let mut start = since.as_u64().saturating_add(1);
    let mut rows = Vec::new();

    for _ in 0..MAX_PAGES {
        let body = serde_json::json!({
            "type": "fundingHistory",
            "coin": coin,
            "startTime": start,
        });
        let page = parse_hyperliquid(
            &request_json(client, Method::POST, HYPERLIQUID_URL, Some(&body)).await?,
        )?;

        let count = page.len();
        let newest = page.iter().map(|row| row.settled_at.as_u64()).max();
        rows.extend(page);

        if count < HYPERLIQUID_PAGE_LIMIT {
            return Ok(rows);
        }
        let Some(newest) = newest else {
            return Ok(rows);
        };
        start = newest.saturating_add(1);
    }

    Err(page_limit_exceeded("Hyperliquid"))
}

/// Pure parser for a Binance `fundingRate` response (a JSON array, oldest first).
pub fn parse_binance(value: &Value) -> Result<Vec<FundingSettlement>, AdapterError> {
    let items = value
        .as_array()
        .ok_or_else(|| parse_err("Binance funding response is not an array"))?;

    items
        .iter()
        .map(|item| {
            Ok(FundingSettlement {
                settled_at: time_field(item, "fundingTime")?,
                rate_e10: rate_field(item, "fundingRate")?,
                mark_price: optional_price_field(item, "markPrice")?,
            })
        })
        .collect()
}

/// Pure parser for a Bybit v5 funding history response (`list` is newest first).
pub fn parse_bybit(value: &Value) -> Result<Vec<FundingSettlement>, AdapterError> {
    let ret_code = field(value, "retCode")?
        .as_i64()
        .ok_or_else(|| parse_err("field `retCode` is not an integer"))?;
    if ret_code != 0 {
        let msg = value
            .get("retMsg")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(venue_error("Bybit", &ret_code.to_string(), msg));
    }

    let list = field(value, "result")?
        .get("list")
        .and_then(Value::as_array)
        .ok_or_else(|| parse_err("Bybit funding response has no `result.list` array"))?;

    list.iter()
        .map(|item| {
            Ok(FundingSettlement {
                settled_at: time_field(item, "fundingRateTimestamp")?,
                rate_e10: rate_field(item, "fundingRate")?,
                mark_price: None,
            })
        })
        .collect()
}

/// Pure parser for an OKX `funding-rate-history` response (`data` is newest first).
///
/// Uses `realizedRate` (the rate actually charged) and falls back to `fundingRate`
/// only when `realizedRate` is absent or null.
pub fn parse_okx(value: &Value) -> Result<Vec<FundingSettlement>, AdapterError> {
    let code = field(value, "code")?
        .as_str()
        .ok_or_else(|| parse_err("field `code` is not a string"))?;
    if code != "0" {
        let msg = value.get("msg").and_then(Value::as_str).unwrap_or("");
        return Err(venue_error("OKX", code, msg));
    }

    let data = field(value, "data")?
        .as_array()
        .ok_or_else(|| parse_err("field `data` is not an array"))?;

    data.iter()
        .map(|item| {
            let rate_value = match item.get("realizedRate") {
                Some(realized) if !realized.is_null() => realized,
                _ => field(item, "fundingRate")?,
            };
            Ok(FundingSettlement {
                settled_at: time_field(item, "fundingTime")?,
                rate_e10: rate_value_e10(rate_value, "realizedRate")?,
                mark_price: None,
            })
        })
        .collect()
}

/// Pure parser for a Hyperliquid `fundingHistory` response (oldest first).
pub fn parse_hyperliquid(value: &Value) -> Result<Vec<FundingSettlement>, AdapterError> {
    let items = value
        .as_array()
        .ok_or_else(|| parse_err("Hyperliquid funding response is not an array"))?;

    items
        .iter()
        .map(|item| {
            Ok(FundingSettlement {
                settled_at: time_field(item, "time")?,
                rate_e10: rate_field(item, "fundingRate")?,
                mark_price: None,
            })
        })
        .collect()
}

/// Filters to rows after `since`, sorts oldest first and removes duplicates.
///
/// Two rows for the same settlement time must be identical; conflicting rows are an error.
fn finish(
    mut rows: Vec<FundingSettlement>,
    since: UnixMs,
) -> Result<Vec<FundingSettlement>, AdapterError> {
    rows.retain(|row| row.settled_at > since);
    rows.sort_by_key(|row| row.settled_at);

    let mut out: Vec<FundingSettlement> = Vec::with_capacity(rows.len());
    for row in rows {
        match out.last() {
            Some(previous) if previous.settled_at == row.settled_at => {
                if *previous != row {
                    return Err(parse_err(format!(
                        "conflicting funding settlements at {}",
                        row.settled_at.as_u64()
                    )));
                }
            }
            _ => out.push(row),
        }
    }

    Ok(out)
}

/// Parses a decimal string into an integer number of `10^-scale` units, exactly.
///
/// Accepts an optional sign, digits, and an optional fraction. Digits beyond `scale`
/// are rounded half away from zero. Exponents, whitespace and any other text are errors.
fn parse_decimal_units(text: &str, scale: u32) -> Result<i64, String> {
    let (negative, unsigned) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };

    let (int_part, frac_part) = match unsigned.split_once('.') {
        Some((int_part, frac_part)) => (int_part, Some(frac_part)),
        None => (unsigned, None),
    };

    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(int_part) {
        return Err(format!("invalid decimal {text:?}"));
    }
    if frac_part.is_some_and(|frac| !all_digits(frac)) {
        return Err(format!("invalid decimal {text:?}"));
    }

    let frac = frac_part.unwrap_or("").as_bytes();
    let overflow = || format!("decimal {text:?} is out of range");

    let mut magnitude: u128 = 0;
    for &b in int_part.as_bytes() {
        magnitude = magnitude
            .checked_mul(10)
            .and_then(|m| m.checked_add(u128::from(b - b'0')))
            .ok_or_else(overflow)?;
    }

    let scale = scale as usize;
    for index in 0..scale {
        let digit = frac.get(index).map_or(0, |b| b - b'0');
        magnitude = magnitude
            .checked_mul(10)
            .and_then(|m| m.checked_add(u128::from(digit)))
            .ok_or_else(overflow)?;
    }

    // The first dropped digit decides rounding; a 5 or more rounds away from zero.
    if frac.get(scale).is_some_and(|&b| b >= b'5') {
        magnitude = magnitude.checked_add(1).ok_or_else(overflow)?;
    }

    let signed = if negative {
        -i128::try_from(magnitude).map_err(|_| overflow())?
    } else {
        i128::try_from(magnitude).map_err(|_| overflow())?
    };
    i64::try_from(signed).map_err(|_| overflow())
}

fn not_perpetual(ticker: Ticker) -> AdapterError {
    AdapterError::InvalidRequest(format!(
        "Funding history needs a perpetual contract, got {ticker}"
    ))
}

fn not_supported(venue: Venue) -> AdapterError {
    AdapterError::InvalidRequest(format!("Funding history is not available for {venue}"))
}

fn page_limit_exceeded(venue: &str) -> AdapterError {
    AdapterError::FetchError(FetchError::new(
        format!("{venue} funding history exceeded {MAX_PAGES} pages"),
        "Funding history is too large to fetch. Check logs for details.",
    ))
}

fn venue_error(venue: &str, code: &str, msg: &str) -> AdapterError {
    AdapterError::FetchError(FetchError::new(
        format!("{venue} funding history error {code}: {msg}"),
        "Venue rejected the request. Check logs for details.",
    ))
}

fn parse_err(message: impl Into<String>) -> AdapterError {
    AdapterError::ParseError(message.into())
}

fn field<'a>(item: &'a Value, name: &str) -> Result<&'a Value, AdapterError> {
    item.get(name)
        .filter(|value| !value.is_null())
        .ok_or_else(|| parse_err(format!("missing field `{name}`")))
}

fn time_value(value: &Value, name: &str) -> Result<UnixMs, AdapterError> {
    let ms = match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) if text.bytes().all(|b| b.is_ascii_digit()) && !text.is_empty() => {
            text.parse::<u64>().ok()
        }
        _ => None,
    };
    ms.map(UnixMs::from)
        .ok_or_else(|| parse_err(format!("field `{name}` is not a millisecond timestamp")))
}

fn time_field(item: &Value, name: &str) -> Result<UnixMs, AdapterError> {
    time_value(field(item, name)?, name)
}

fn rate_value_e10(value: &Value, name: &str) -> Result<i64, AdapterError> {
    let text = value
        .as_str()
        .ok_or_else(|| parse_err(format!("field `{name}` is not a decimal string")))?;
    parse_decimal_units(text, RATE_SCALE)
        .map_err(|error| parse_err(format!("field `{name}`: {error}")))
}

fn rate_field(item: &Value, name: &str) -> Result<i64, AdapterError> {
    rate_value_e10(field(item, name)?, name)
}

/// A missing, null or empty mark price is `None`; any other unparsable value is an error.
fn optional_price_field(item: &Value, name: &str) -> Result<Option<Price>, AdapterError> {
    let Some(value) = item.get(name).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let text = value
        .as_str()
        .ok_or_else(|| parse_err(format!("field `{name}` is not a decimal string")))?;
    if text.is_empty() {
        return Ok(None);
    }
    parse_decimal_units(text, PRICE_SCALE)
        .map(|units| Some(Price::from_units(units)))
        .map_err(|error| parse_err(format!("field `{name}`: {error}")))
}

fn preview(text: &str) -> String {
    text.trim().chars().take(200).collect()
}

async fn request_json(
    client: &Client,
    method: Method,
    url: &str,
    body: Option<&Value>,
) -> Result<Value, AdapterError> {
    let mut request = client.request(method.clone(), url).timeout(REQUEST_TIMEOUT);
    if let Some(body) = body {
        request = request.json(body);
    }

    let response = request
        .send()
        .await
        .map_err(|error| AdapterError::request_failed(&method, url, error))?;

    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_string();

    let bytes = response.bytes().await.map_err(|error| {
        AdapterError::response_body_failed(&method, url, status, &content_type, error)
    })?;
    let text = String::from_utf8_lossy(&bytes);

    if !status.is_success() {
        let msg = format!(
            "{method} {url}: HTTP {status} | content-type={content_type} | response_len={} | preview={:?}",
            bytes.len(),
            preview(&text)
        );
        return Err(AdapterError::http_status_failed(status, msg));
    }

    serde_json::from_str(&text).map_err(|error| {
        parse_err(format!(
            "JSON parse failed: {error} | url={url} | response_len={} | preview={:?}",
            bytes.len(),
            preview(&text)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::Exchange;
    use serde_json::json;

    fn settlement(time: u64, rate_e10: i64) -> FundingSettlement {
        FundingSettlement {
            settled_at: UnixMs::from(time),
            rate_e10,
            mark_price: None,
        }
    }

    #[test]
    fn funding_decimal_exact_units() {
        assert_eq!(parse_decimal_units("0.0001", 10), Ok(1_000_000));
        assert_eq!(parse_decimal_units("-0.00012345", 10), Ok(-1_234_500));
        assert_eq!(parse_decimal_units("+0.5", 10), Ok(5_000_000_000));
        assert_eq!(parse_decimal_units("0.00010000", 10), Ok(1_000_000));
        assert_eq!(parse_decimal_units("0", 10), Ok(0));
        assert_eq!(parse_decimal_units("-0", 10), Ok(0));
    }

    #[test]
    fn funding_decimal_rounds_half_away_from_zero() {
        // Eleven digits: the 11th decides.
        assert_eq!(parse_decimal_units("0.00000000014", 10), Ok(1));
        assert_eq!(parse_decimal_units("0.00000000015", 10), Ok(2));
        assert_eq!(parse_decimal_units("-0.00000000015", 10), Ok(-2));
        assert_eq!(parse_decimal_units("0.00000000005", 10), Ok(1));
        assert_eq!(parse_decimal_units("1.23456789049", 10), Ok(12_345_678_905));
        // Carry out of the fraction.
        assert_eq!(parse_decimal_units("0.99999999995", 10), Ok(10_000_000_000));
    }

    #[test]
    fn funding_decimal_rejects_bad_text() {
        for text in [
            "", "-", "+", ".5", "5.", "1e-4", "1E4", "0.1.2", " 0.1", "0.1 ", "abc", "+-1", "--1",
            "0.0x", "NaN", "inf", "1_000",
        ] {
            assert!(parse_decimal_units(text, 10).is_err(), "accepted {text:?}");
        }
    }

    #[test]
    fn funding_decimal_rejects_overflow() {
        assert!(parse_decimal_units("922337203.6854775808", 10).is_err());
        assert!(parse_decimal_units("99999999999999999999999999999999999999999", 10).is_err());
        assert_eq!(
            parse_decimal_units("-922337203.6854775808", 10),
            Ok(i64::MIN)
        );
    }

    #[test]
    fn funding_price_uses_atomic_scale() {
        assert_eq!(parse_decimal_units("0.1", PRICE_SCALE), Ok(10_000_000_000));
        let row = json!({ "fundingTime": 1, "fundingRate": "0", "markPrice": "94321.5" });
        let price = optional_price_field(&row, "markPrice").unwrap();
        assert_eq!(price, Some(Price::from_units(9_432_150_000_000_000)));
    }

    #[test]
    fn funding_binance_parses_linear_payload() {
        let payload = json!([
            {
                "symbol": "BTCUSDT",
                "fundingTime": 1735689600000u64,
                "fundingRate": "0.00010000",
                "markPrice": "94321.50000000",
                "rateType": "Regular"
            },
            {
                "symbol": "BTCUSDT",
                "fundingTime": 1735718400000u64,
                "fundingRate": "-0.00002500",
                "markPrice": ""
            }
        ]);

        let rows = parse_binance(&payload).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].settled_at, UnixMs::from(1_735_689_600_000));
        assert_eq!(rows[0].rate_e10, 1_000_000);
        assert_eq!(
            rows[0].mark_price,
            Some(Price::from_units(9_432_150_000_000_000))
        );
        assert_eq!(rows[1].rate_e10, -250_000);
        assert_eq!(rows[1].mark_price, None);
    }

    #[test]
    fn funding_binance_parses_inverse_payload_with_null_mark() {
        let payload = json!([
            {"symbol":"BTCUSD_PERP","fundingTime":1735689600000u64,"fundingRate":"0.00005000","markPrice":null}
        ]);
        let rows = parse_binance(&payload).unwrap();
        assert_eq!(rows, vec![settlement(1_735_689_600_000, 500_000)]);
    }

    #[test]
    fn funding_binance_bad_row_fails_whole_response() {
        let payload = json!([
            {"fundingTime":1735689600000u64,"fundingRate":"0.0001","markPrice":""},
            {"fundingTime":1735718400000u64,"fundingRate":"1e-4","markPrice":""}
        ]);
        assert!(matches!(
            parse_binance(&payload),
            Err(AdapterError::ParseError(_))
        ));

        let missing_time = json!([{"fundingRate":"0.0001","markPrice":""}]);
        assert!(parse_binance(&missing_time).is_err());

        let bad_mark = json!([{"fundingTime":1u64,"fundingRate":"0.0001","markPrice":"x"}]);
        assert!(parse_binance(&bad_mark).is_err());

        let not_array = json!({"code": -1121, "msg": "Invalid symbol."});
        assert!(parse_binance(&not_array).is_err());
    }

    #[test]
    fn funding_bybit_parses_newest_first_list() {
        let payload = json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "category": "linear",
                "list": [
                    {"symbol": "BTCUSDT", "fundingRate": "0.0001", "fundingRateTimestamp": "1735718400000"},
                    {"symbol": "BTCUSDT", "fundingRate": "-0.00008", "fundingRateTimestamp": "1735689600000"}
                ]
            },
            "retExtInfo": {},
            "time": 1735700000000u64
        });

        let rows = parse_bybit(&payload).unwrap();
        assert_eq!(
            rows,
            vec![
                settlement(1_735_718_400_000, 1_000_000),
                settlement(1_735_689_600_000, -800_000),
            ]
        );
    }

    #[test]
    fn funding_bybit_venue_error_is_error() {
        let payload = json!({
            "retCode": 10001,
            "retMsg": "Params Error",
            "result": {},
            "time": 1735700000000u64
        });
        let error = parse_bybit(&payload).unwrap_err();
        assert!(matches!(error, AdapterError::FetchError(_)));
        assert!(error.to_string().contains("10001"));
        assert!(error.to_string().contains("Params Error"));
    }

    #[test]
    fn funding_bybit_bad_row_fails_whole_response() {
        let payload = json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {"list": [
                {"fundingRate": "0.0001", "fundingRateTimestamp": "1735718400000"},
                {"fundingRate": "0.0001", "fundingRateTimestamp": "soon"}
            ]}
        });
        assert!(parse_bybit(&payload).is_err());

        let no_list = json!({"retCode": 0, "result": {}});
        assert!(parse_bybit(&no_list).is_err());
    }

    #[test]
    fn funding_okx_prefers_realized_rate() {
        let payload = json!({
            "code": "0",
            "msg": "",
            "data": [
                {
                    "instId": "BTC-USDT-SWAP",
                    "instType": "SWAP",
                    "method": "next_period",
                    "fundingRate": "0.00011234",
                    "realizedRate": "0.00010000",
                    "fundingTime": "1735718400000"
                },
                {
                    "instId": "BTC-USDT-SWAP",
                    "instType": "SWAP",
                    "method": "current_period",
                    "fundingRate": "0.00009",
                    "realizedRate": null,
                    "fundingTime": "1735689600000"
                }
            ]
        });

        let rows = parse_okx(&payload).unwrap();
        assert_eq!(
            rows,
            vec![
                settlement(1_735_718_400_000, 1_000_000),
                // null realizedRate counts as absent, so fundingRate is used.
                settlement(1_735_689_600_000, 900_000),
            ]
        );
    }

    #[test]
    fn funding_okx_falls_back_when_realized_rate_absent() {
        let payload = json!({
            "code": "0",
            "msg": "",
            "data": [{"fundingRate": "-0.0003", "fundingTime": "1735689600000"}]
        });
        assert_eq!(
            parse_okx(&payload).unwrap(),
            vec![settlement(1_735_689_600_000, -3_000_000)]
        );
    }

    #[test]
    fn funding_okx_blank_realized_rate_is_bad_row() {
        let payload = json!({
            "code": "0",
            "msg": "",
            "data": [{"fundingRate": "0.0001", "realizedRate": "", "fundingTime": "1735689600000"}]
        });
        assert!(parse_okx(&payload).is_err());
    }

    #[test]
    fn funding_okx_error_code_is_error() {
        let payload = json!({"code": "51001", "msg": "Instrument ID does not exist", "data": []});
        let error = parse_okx(&payload).unwrap_err();
        assert!(matches!(error, AdapterError::FetchError(_)));
        assert!(error.to_string().contains("51001"));

        let numeric_zero = json!({"code": 0, "msg": "", "data": []});
        assert!(parse_okx(&numeric_zero).is_err());
    }

    #[test]
    fn funding_hyperliquid_parses_ascending_rows_without_mark() {
        let payload = json!([
            {"coin": "BTC", "fundingRate": "0.0000125", "premium": "0.00002", "time": 1735689603120u64},
            {"coin": "BTC", "fundingRate": "-0.00000625", "premium": "-0.0000125", "time": 1735693200004u64}
        ]);

        let rows = parse_hyperliquid(&payload).unwrap();
        assert_eq!(
            rows,
            vec![
                FundingSettlement {
                    settled_at: UnixMs::from(1_735_689_603_120),
                    rate_e10: 125_000,
                    mark_price: None,
                },
                FundingSettlement {
                    settled_at: UnixMs::from(1_735_693_200_004),
                    rate_e10: -62_500,
                    mark_price: None,
                },
            ]
        );
    }

    #[test]
    fn funding_hyperliquid_nan_rate_is_bad_row() {
        let payload = json!([
            {"coin": "BTC", "fundingRate": "0.0000125", "time": 1735689603120u64},
            {"coin": "BTC", "fundingRate": "NaN", "time": 1735693200004u64}
        ]);
        assert!(parse_hyperliquid(&payload).is_err());

        let not_array = json!({"status": "err", "response": "bad"});
        assert!(parse_hyperliquid(&not_array).is_err());
    }

    #[test]
    fn funding_finish_filters_since_exclusive() {
        let rows = vec![settlement(100, 1), settlement(200, 2), settlement(300, 3)];
        let out = finish(rows, UnixMs::from(200)).unwrap();
        assert_eq!(out, vec![settlement(300, 3)]);
    }

    #[test]
    fn funding_finish_sorts_oldest_first() {
        let rows = vec![settlement(300, 3), settlement(100, 1), settlement(200, 2)];
        let out = finish(rows, UnixMs::from(0)).unwrap();
        assert_eq!(
            out,
            vec![settlement(100, 1), settlement(200, 2), settlement(300, 3)]
        );
    }

    #[test]
    fn funding_finish_removes_identical_duplicates() {
        let rows = vec![settlement(200, 2), settlement(100, 1), settlement(200, 2)];
        let out = finish(rows, UnixMs::from(0)).unwrap();
        assert_eq!(out, vec![settlement(100, 1), settlement(200, 2)]);
    }

    #[test]
    fn funding_finish_conflicting_duplicates_are_error() {
        let rows = vec![settlement(200, 2), settlement(200, 3)];
        assert!(finish(rows, UnixMs::from(0)).is_err());
    }

    #[test]
    fn funding_supported_venues() {
        assert!(supports_funding(Venue::Binance));
        assert!(supports_funding(Venue::Bybit));
        assert!(supports_funding(Venue::Hyperliquid));
        assert!(supports_funding(Venue::Okex));
        assert!(!supports_funding(Venue::Mexc));
    }

    #[tokio::test]
    async fn funding_rejects_spot_and_mexc_without_network() {
        let client = Client::new();
        let since = UnixMs::from(0);

        let spot = Ticker::new("BTCUSDT", Exchange::BinanceSpot);
        assert!(matches!(
            fetch_settled_funding(&client, spot, since).await,
            Err(AdapterError::InvalidRequest(_))
        ));

        let mexc = Ticker::new("BTC_USDT", Exchange::MexcLinear);
        assert!(matches!(
            fetch_settled_funding(&client, mexc, since).await,
            Err(AdapterError::InvalidRequest(_))
        ));

        let hyperliquid_spot = Ticker::new("@107", Exchange::HyperliquidSpot);
        assert!(matches!(
            fetch_settled_funding(&client, hyperliquid_spot, since).await,
            Err(AdapterError::InvalidRequest(_))
        ));
    }

    #[test]
    fn hour_closes_are_read_from_each_venue() {
        let hour = 1_670_608_800_000;
        let expected = vec![(hour, Price::from_f64(17131.64))];
        let row = json!([
            hour.to_string(),
            "17164.16",
            "17170",
            "17121.5",
            "17131.64",
            "1"
        ]);
        let bybit = json!({"retCode": 0, "result": {"list": [row]}});
        assert_eq!(parse_bybit_closes(&bybit).unwrap(), expected);
        let okx = json!({"code": "0", "msg": "", "data": [row]});
        assert_eq!(parse_okx_closes(&okx).unwrap(), expected);
        let hyperliquid = json!([{"t": hour, "T": hour + 1, "o": "1", "c": "17131.64"}]);
        assert_eq!(parse_hyperliquid_closes(&hyperliquid).unwrap(), expected);
        assert!(parse_bybit_closes(&json!({"retCode": 10001, "retMsg": "x"})).is_err());
        assert!(parse_okx_closes(&json!({"code": "51000", "data": []})).is_err());
        // The candle that closes at the settlement, a few ms late or not.
        assert_eq!(hour_before(UnixMs::from(hour + HOUR_MS)), hour);
        assert_eq!(hour_before(UnixMs::from(hour + HOUR_MS + 73)), hour);
    }
}
