//! Venue-wide perpetual-swap snapshots (funding, open interest, mark/index,
//! top of book) used by the market scanner and metric alerts.
//!
//! Every value a venue does not publish stays `None`; it is never replaced
//! by zero.

use crate::adapter::{AdapterError, Exchange, Venue};
use crate::serde_util::{value_as_f64, value_as_u64};
use crate::{Ticker, UnixMs};

use rustc_hash::FxHashMap;
use serde_json::{Value, json};

use std::collections::HashSet;
use std::sync::Arc;

/// One perpetual contract as reported by a venue's bulk endpoints.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerpSnapshot {
    pub ticker: Ticker,
    /// Venue timestamp of the data, or arrival time when the venue omits it.
    pub time: UnixMs,
    pub mark_price: Option<f64>,
    pub index_price: Option<f64>,
    /// Funding rate per funding interval, as a fraction (0.0001 = 0.01%).
    pub funding_rate: Option<f64>,
    pub funding_interval_hours: Option<f64>,
    pub next_funding: Option<UnixMs>,
    pub open_interest_usd: Option<f64>,
    pub turnover_24h_usd: Option<f64>,
    /// 24h price change as a fraction (0.05 = +5%).
    pub price_change_24h: Option<f64>,
    pub trade_count_24h: Option<u64>,
    /// Best bid `(price, base quantity)`.
    pub bid: Option<(f64, f64)>,
    /// Best ask `(price, base quantity)`.
    pub ask: Option<(f64, f64)>,
}

impl PerpSnapshot {
    pub fn new(ticker: Ticker, time: UnixMs) -> Self {
        Self {
            ticker,
            time,
            mark_price: None,
            index_price: None,
            funding_rate: None,
            funding_interval_hours: None,
            next_funding: None,
            open_interest_usd: None,
            turnover_24h_usd: None,
            price_change_24h: None,
            trade_count_24h: None,
            bid: None,
            ask: None,
        }
    }

    /// Perpetual premium over the index, as a fraction.
    pub fn premium(&self) -> Option<f64> {
        match (self.mark_price, self.index_price) {
            (Some(mark), Some(index)) if index > 0.0 => Some(mark / index - 1.0),
            _ => None,
        }
    }

    /// Funding rate scaled to an 8h interval so venues are comparable.
    pub fn funding_rate_8h(&self) -> Option<f64> {
        match (self.funding_rate, self.funding_interval_hours) {
            (Some(rate), Some(hours)) if hours > 0.0 => Some(rate * 8.0 / hours),
            _ => None,
        }
    }
}

/// Which side of the market was force-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LiquidatedSide {
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Liquidation {
    pub ticker: Ticker,
    pub time: UnixMs,
    pub side: LiquidatedSide,
    pub price: f64,
    pub notional_usd: f64,
}

/// Venues with a market-wide liquidation feed. Hyperliquid publishes
/// liquidations only per user address, so it has no such feed.
pub const LIQUIDATION_VENUES: [Venue; 3] = [Venue::Binance, Venue::Bybit, Venue::Okex];

const BINANCE_FAPI: &str = "https://fapi.binance.com";
const BYBIT_API: &str = "https://api.bybit.com";
const HYPERLIQUID_INFO: &str = "https://api.hyperliquid.xyz/info";
const OKX_API: &str = "https://www.okx.com/api/v5";

/// Interval used for Binance symbols that are absent from `fundingInfo`.
const BINANCE_DEFAULT_FUNDING_HOURS: f64 = 8.0;
/// Hyperliquid perpetuals settle funding every hour.
const HYPERLIQUID_FUNDING_HOURS: f64 = 1.0;
const MILLIS_PER_HOUR: u64 = 3_600_000;

/// Fetches the linear USDT/USDC perpetual snapshots of one venue.
///
/// Binance and OKX fail only when their main table fails; the auxiliary
/// endpoints log a warning and leave their fields `None`. MEXC is not
/// supported.
pub async fn fetch_perp_snapshots(
    client: &reqwest::Client,
    venue: Venue,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let now = UnixMs::now();
    match venue {
        Venue::Binance => fetch_binance(client, now).await,
        Venue::Bybit => fetch_bybit(client, now).await,
        Venue::Hyperliquid => fetch_hyperliquid(client, now).await,
        Venue::Okex => fetch_okx(client, now).await,
        Venue::Mexc => Err(AdapterError::InvalidRequest(
            "MEXC perp snapshots not supported".to_string(),
        )),
    }
}

// ---------------------------------------------------------------------------
// Fetch layer
// ---------------------------------------------------------------------------

async fn read_json(
    method: reqwest::Method,
    url: &str,
    request: reqwest::RequestBuilder,
) -> Result<Value, AdapterError> {
    let response = request
        .send()
        .await
        .map_err(|error| AdapterError::request_failed(&method, url, error))?;

    let status = response.status();
    if !status.is_success() {
        return Err(AdapterError::http_status_failed(
            status,
            format!("HTTP {status} for {url}"),
        ));
    }

    response
        .json::<Value>()
        .await
        .map_err(|error| AdapterError::request_failed(&method, url, error))
}

pub(crate) async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value, AdapterError> {
    read_json(reqwest::Method::GET, url, client.get(url)).await
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
) -> Result<Value, AdapterError> {
    read_json(reqwest::Method::POST, url, client.post(url).json(body)).await
}

async fn fetch_binance(
    client: &reqwest::Client,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let premium_url = format!("{BINANCE_FAPI}/fapi/v1/premiumIndex");
    let premium = get_json(client, &premium_url).await?;
    let mut snaps = parse_binance_premium_index(&premium, now)?;

    let url = format!("{BINANCE_FAPI}/fapi/v1/ticker/24hr");
    if let Err(error) = get_json(client, &url)
        .await
        .and_then(|value| merge_binance_24hr(&mut snaps, &value))
    {
        log::warn!("Binance 24h tickers unavailable, fields left empty: {error}");
    }

    let url = format!("{BINANCE_FAPI}/fapi/v1/ticker/bookTicker");
    if let Err(error) = get_json(client, &url)
        .await
        .and_then(|value| merge_binance_book_ticker(&mut snaps, &value))
    {
        log::warn!("Binance book tickers unavailable, bid/ask left empty: {error}");
    }

    // Without fundingInfo the interval stays None rather than assuming 8h.
    let url = format!("{BINANCE_FAPI}/fapi/v1/fundingInfo");
    if let Err(error) = get_json(client, &url)
        .await
        .and_then(|value| merge_binance_funding_info(&mut snaps, &value))
    {
        log::warn!("Binance fundingInfo unavailable, funding interval left empty: {error}");
    }

    Ok(snaps)
}

async fn fetch_bybit(
    client: &reqwest::Client,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let url = format!("{BYBIT_API}/v5/market/tickers?category=linear");
    let value = get_json(client, &url).await?;
    parse_bybit_tickers(&value, now)
}

async fn fetch_hyperliquid(
    client: &reqwest::Client,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let meta = post_json(
        client,
        HYPERLIQUID_INFO,
        &json!({ "type": "metaAndAssetCtxs" }),
    )
    .await?;

    // Perp tickers carry the collateral name as display suffix (BTC -> BTCUSDC),
    // resolved from the spot token table exactly like the metadata fetch does.
    let spot = post_json(
        client,
        HYPERLIQUID_INFO,
        &json!({ "type": "spotMetaAndAssetCtxs" }),
    )
    .await;
    let collateral = hyperliquid_collateral(&meta, spot)?;

    parse_hyperliquid_meta_and_asset_ctxs(&meta, collateral.as_deref(), now)
}

/// Resolves the collateral name from the spot request. A failed spot request
/// is an error: building tickers without the display suffix would produce
/// tickers that differ from the metadata ones.
fn hyperliquid_collateral(
    meta: &Value,
    spot: Result<Value, AdapterError>,
) -> Result<Option<String>, AdapterError> {
    spot.map(|spot| collateral_token_name(meta, &spot))
}

async fn fetch_okx(
    client: &reqwest::Client,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let url = format!("{OKX_API}/market/tickers?instType=SWAP");
    let tickers = get_json(client, &url).await?;
    let mut snaps = parse_okx_swap_tickers(&tickers, now)?;

    let url = format!("{OKX_API}/public/mark-price?instType=SWAP");
    if let Err(error) = get_json(client, &url)
        .await
        .and_then(|value| merge_okx_mark_prices(&mut snaps, &value))
    {
        log::warn!("OKX mark prices unavailable, mark left empty: {error}");
    }

    let url = format!("{OKX_API}/public/open-interest?instType=SWAP");
    if let Err(error) = get_json(client, &url)
        .await
        .and_then(|value| merge_okx_open_interest(&mut snaps, &value))
    {
        log::warn!("OKX open interest unavailable, OI left empty: {error}");
    }

    let url = format!("{OKX_API}/public/funding-rate?instId=ANY");
    if let Err(error) = get_json(client, &url)
        .await
        .and_then(|value| merge_okx_funding_rates(&mut snaps, &value))
    {
        log::warn!("OKX funding rates unavailable, funding left empty: {error}");
    }

    Ok(snaps)
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn parse_err(message: impl Into<String>) -> AdapterError {
    AdapterError::ParseError(message.into())
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

fn positive(value: Option<f64>) -> Option<f64> {
    finite(value).filter(|v| *v > 0.0)
}

fn field_f64(item: &Value, key: &str) -> Option<f64> {
    finite(value_as_f64(&item[key]))
}

fn field_positive(item: &Value, key: &str) -> Option<f64> {
    positive(value_as_f64(&item[key]))
}

fn field_ms(item: &Value, key: &str) -> Option<UnixMs> {
    value_as_u64(&item[key])
        .filter(|ms| *ms > 0)
        .map(UnixMs::from)
}

/// Non-empty string field.
fn str_field<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item[key].as_str().filter(|s| !s.is_empty())
}

fn array<'a>(value: &'a Value, what: &str) -> Result<&'a Vec<Value>, AdapterError> {
    value
        .as_array()
        .ok_or_else(|| parse_err(format!("{what} is not an array")))
}

/// Bid or ask level as `(price, base quantity)`.
fn book_side(item: &Value, price_key: &str, qty_key: &str) -> Option<(f64, f64)> {
    let price = field_positive(item, price_key)?;
    let qty = field_f64(item, qty_key).filter(|q| *q >= 0.0)?;
    Some((price, qty))
}

/// Builds a ticker that the `Ticker` constructor will accept. Only the
/// length and `|` rules can panic in `Ticker::new`; the venue-specific
/// symbol filters run before this.
fn perp_ticker(symbol: &str, exchange: Exchange) -> Option<Ticker> {
    let fits = symbol.len() <= Ticker::MAX_LEN as usize && !symbol.contains('|');
    fits.then(|| Ticker::new(symbol, exchange))
}

fn is_usd_linear_symbol(symbol: &str) -> bool {
    symbol.ends_with("USDT") || symbol.ends_with("USDC")
}

fn index_by_symbol(snaps: &[PerpSnapshot]) -> FxHashMap<String, usize> {
    snaps
        .iter()
        .enumerate()
        .map(|(index, snap)| (snap.ticker.as_str().to_owned(), index))
        .collect()
}

// ---------------------------------------------------------------------------
// Binance (USDT/USDC-margined futures)
// ---------------------------------------------------------------------------

/// Parses `/fapi/v1/premiumIndex`, the required base table for Binance.
/// Dated contracts (`BTCUSDT_250328`) are skipped by the suffix filter.
pub fn parse_binance_premium_index(
    value: &Value,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let items = array(value, "Binance premiumIndex")?;
    let mut out = Vec::with_capacity(items.len());

    for item in items {
        let Some(symbol) = str_field(item, "symbol") else {
            continue;
        };
        if !is_usd_linear_symbol(symbol) {
            continue;
        }
        let Some(ticker) = perp_ticker(symbol, Exchange::BinanceLinear) else {
            log::warn!("Binance perp symbol skipped, cannot build ticker: {symbol}");
            continue;
        };

        let mut snap = PerpSnapshot::new(ticker, field_ms(item, "time").unwrap_or(now));
        snap.mark_price = field_positive(item, "markPrice");
        snap.index_price = field_positive(item, "indexPrice");
        snap.funding_rate = field_f64(item, "lastFundingRate");
        snap.next_funding = field_ms(item, "nextFundingTime");
        out.push(snap);
    }

    Ok(out)
}

/// Merges `/fapi/v1/ticker/24hr`. `priceChangePercent` is in percent and is
/// scaled to a fraction.
pub fn merge_binance_24hr(snaps: &mut [PerpSnapshot], value: &Value) -> Result<(), AdapterError> {
    let items = array(value, "Binance ticker/24hr")?;
    let index = index_by_symbol(snaps);

    for item in items {
        let Some(&i) = str_field(item, "symbol").and_then(|s| index.get(s)) else {
            continue;
        };
        let snap = &mut snaps[i];
        snap.turnover_24h_usd = field_f64(item, "quoteVolume");
        snap.trade_count_24h = value_as_u64(&item["count"]);
        snap.price_change_24h = field_f64(item, "priceChangePercent").map(|pct| pct / 100.0);
    }

    Ok(())
}

/// Merges `/fapi/v1/ticker/bookTicker` (`bidQty`/`askQty` are base quantities).
pub fn merge_binance_book_ticker(
    snaps: &mut [PerpSnapshot],
    value: &Value,
) -> Result<(), AdapterError> {
    let items = array(value, "Binance bookTicker")?;
    let index = index_by_symbol(snaps);

    for item in items {
        let Some(&i) = str_field(item, "symbol").and_then(|s| index.get(s)) else {
            continue;
        };
        let snap = &mut snaps[i];
        snap.bid = book_side(item, "bidPrice", "bidQty");
        snap.ask = book_side(item, "askPrice", "askQty");
    }

    Ok(())
}

/// Merges `/fapi/v1/fundingInfo`. Symbols that the endpoint omits use the
/// Binance default of 8 hours. Call only when the endpoint succeeded.
pub fn merge_binance_funding_info(
    snaps: &mut [PerpSnapshot],
    value: &Value,
) -> Result<(), AdapterError> {
    let items = array(value, "Binance fundingInfo")?;
    let index = index_by_symbol(snaps);
    let mut listed = vec![false; snaps.len()];

    for item in items {
        let Some(&i) = str_field(item, "symbol").and_then(|s| index.get(s)) else {
            continue;
        };
        listed[i] = true;
        snaps[i].funding_interval_hours = field_positive(item, "fundingIntervalHours");
    }

    for (snap, listed) in snaps.iter_mut().zip(listed) {
        if !listed {
            snap.funding_interval_hours = Some(BINANCE_DEFAULT_FUNDING_HOURS);
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Bybit (v5 linear tickers)
// ---------------------------------------------------------------------------

/// Parses `/v5/market/tickers?category=linear`. `price24hPcnt` is already a
/// fraction. Dated futures (symbols containing `-`) are skipped.
pub fn parse_bybit_tickers(value: &Value, now: UnixMs) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let ret_code = value_as_f64(&value["retCode"]);
    if ret_code != Some(0.0) {
        let msg = value["retMsg"].as_str().unwrap_or("no retMsg");
        return Err(parse_err(format!(
            "Bybit tickers failed: retCode {:?}: {msg}",
            ret_code
        )));
    }

    let time = field_ms(value, "time").unwrap_or(now);
    let items = array(&value["result"]["list"], "Bybit tickers list")?;
    let mut out = Vec::with_capacity(items.len());

    for item in items {
        let Some(symbol) = str_field(item, "symbol") else {
            continue;
        };
        if symbol.contains('-') || !is_usd_linear_symbol(symbol) {
            continue;
        }
        let Some(ticker) = perp_ticker(symbol, Exchange::BybitLinear) else {
            log::warn!("Bybit perp symbol skipped, cannot build ticker: {symbol}");
            continue;
        };

        let mut snap = PerpSnapshot::new(ticker, time);
        snap.mark_price = field_positive(item, "markPrice");
        snap.index_price = field_positive(item, "indexPrice");
        snap.funding_rate = field_f64(item, "fundingRate");
        snap.funding_interval_hours = field_positive(item, "fundingIntervalHour");
        snap.next_funding = field_ms(item, "nextFundingTime");
        snap.open_interest_usd = field_f64(item, "openInterestValue");
        snap.turnover_24h_usd = field_f64(item, "turnover24h");
        snap.price_change_24h = field_f64(item, "price24hPcnt");
        snap.bid = book_side(item, "bid1Price", "bid1Size");
        snap.ask = book_side(item, "ask1Price", "ask1Size");
        out.push(snap);
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// Hyperliquid (metaAndAssetCtxs)
// ---------------------------------------------------------------------------

/// Name of the perp collateral token (`meta.collateralToken` index looked up
/// in `spotMetaAndAssetCtxs` tokens).
fn collateral_token_name(perp_pair: &Value, spot_pair: &Value) -> Option<String> {
    let index = value_as_u64(&perp_pair[0]["collateralToken"])?;
    spot_pair[0]["tokens"]
        .as_array()?
        .iter()
        .find(|token| value_as_u64(&token["index"]) == Some(index))
        .and_then(|token| str_field(token, "name"))
        .map(str::to_owned)
}

/// Mirrors the metadata fetch: `BTC` with collateral `USDC` becomes the
/// display symbol `BTCUSDC` on the same internal symbol.
fn hyperliquid_perp_ticker(symbol: &str, collateral: Option<&str>) -> Option<Ticker> {
    let exchange = Exchange::HyperliquidLinear;
    let Some(quote) = collateral else {
        return perp_ticker(symbol, exchange);
    };
    if symbol.ends_with(quote) {
        return perp_ticker(symbol, exchange);
    }

    let display = format!("{symbol}{quote}");
    if display.len() > Ticker::MAX_LEN as usize || !display.is_ascii() {
        log::warn!("Hyperliquid perp display symbol unusable, keeping raw symbol: {symbol}");
        return perp_ticker(symbol, exchange);
    }

    perp_ticker(symbol, exchange)?;
    Some(Ticker::new_with_display(symbol, exchange, Some(&display)))
}

/// Parses the `[meta, assetCtxs]` pair from `{"type":"metaAndAssetCtxs"}`.
/// `openInterest` is in base coin and is converted with `markPx` to USD.
/// Delisted markets are skipped.
pub fn parse_hyperliquid_meta_and_asset_ctxs(
    value: &Value,
    collateral: Option<&str>,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    let pair = value
        .as_array()
        .filter(|pair| pair.len() == 2)
        .ok_or_else(|| parse_err("Hyperliquid metaAndAssetCtxs is not a [meta, ctxs] pair"))?;
    let universe = array(&pair[0]["universe"], "Hyperliquid meta.universe")?;
    let ctxs = array(&pair[1], "Hyperliquid asset contexts")?;

    let mut out = Vec::with_capacity(universe.len());
    for (index, asset) in universe.iter().enumerate() {
        let Some(name) = str_field(asset, "name") else {
            continue;
        };
        if asset["isDelisted"].as_bool().unwrap_or(false) {
            continue;
        }
        let Some(ctx) = ctxs.get(index) else {
            log::warn!("Hyperliquid asset context missing for {name}");
            continue;
        };
        let Some(ticker) = hyperliquid_perp_ticker(name, collateral) else {
            continue;
        };

        let mark = field_positive(ctx, "markPx");
        let mut snap = PerpSnapshot::new(ticker, now);
        snap.mark_price = mark;
        snap.index_price = field_positive(ctx, "oraclePx");
        snap.funding_rate = field_f64(ctx, "funding");
        snap.funding_interval_hours = Some(HYPERLIQUID_FUNDING_HOURS);
        snap.open_interest_usd = match (field_f64(ctx, "openInterest"), mark) {
            (Some(oi), Some(price)) if oi >= 0.0 => Some(oi * price),
            _ => None,
        };
        snap.turnover_24h_usd = field_f64(ctx, "dayNtlVlm");
        snap.price_change_24h = match (mark, field_positive(ctx, "prevDayPx")) {
            (Some(price), Some(prev)) => Some(price / prev - 1.0),
            _ => None,
        };
        out.push(snap);
    }

    Ok(out)
}

// ---------------------------------------------------------------------------
// OKX (SWAP)
// ---------------------------------------------------------------------------

fn okx_code_check(value: &Value, what: &str) -> Result<(), AdapterError> {
    let code = value["code"].as_str().unwrap_or("missing");
    if code == "0" {
        return Ok(());
    }
    let msg = value["msg"].as_str().unwrap_or("no msg");
    Err(parse_err(format!("OKX {what} failed: code {code}: {msg}")))
}

/// Only USDT-settled linear swaps. The OKX metadata fetch keeps only
/// `-USDT-SWAP` (and `-USD-SWAP` inverse) rows, so USDC rows could never
/// open a chart.
fn is_okx_usd_swap(inst_id: &str) -> bool {
    inst_id.ends_with("-USDT-SWAP")
}

/// Parses `/market/tickers?instType=SWAP`. The ticker symbol is the `instId`
/// (for example `BTC-USDT-SWAP`), as in the metadata fetch. `volCcy24h` is
/// base-coin volume and is converted with `last` to USD. Bid and ask stay
/// `None` because `bidSz`/`askSz` are contract counts.
pub fn parse_okx_swap_tickers(
    value: &Value,
    now: UnixMs,
) -> Result<Vec<PerpSnapshot>, AdapterError> {
    okx_code_check(value, "tickers")?;
    let items = array(&value["data"], "OKX tickers data")?;
    let mut out = Vec::with_capacity(items.len());

    for item in items {
        let Some(inst_id) = str_field(item, "instId") else {
            continue;
        };
        if !is_okx_usd_swap(inst_id) {
            continue;
        }
        let Some(ticker) = perp_ticker(inst_id, Exchange::OkexLinear) else {
            log::warn!("OKX perp symbol skipped, cannot build ticker: {inst_id}");
            continue;
        };

        let last = field_positive(item, "last");
        let open = field_positive(item, "open24h");

        let mut snap = PerpSnapshot::new(ticker, field_ms(item, "ts").unwrap_or(now));
        snap.price_change_24h = match (last, open) {
            (Some(last), Some(open)) => Some(last / open - 1.0),
            _ => None,
        };
        snap.turnover_24h_usd = match (field_f64(item, "volCcy24h"), last) {
            (Some(vol), Some(price)) if vol >= 0.0 => Some(vol * price),
            _ => None,
        };
        out.push(snap);
    }

    Ok(out)
}

/// Merges `/public/mark-price?instType=SWAP` (`markPx`).
pub fn merge_okx_mark_prices(
    snaps: &mut [PerpSnapshot],
    value: &Value,
) -> Result<(), AdapterError> {
    okx_code_check(value, "mark-price")?;
    let items = array(&value["data"], "OKX mark-price data")?;
    let index = index_by_symbol(snaps);

    for item in items {
        let Some(&i) = str_field(item, "instId").and_then(|s| index.get(s)) else {
            continue;
        };
        snaps[i].mark_price = field_positive(item, "markPx");
    }

    Ok(())
}

/// Merges `/public/open-interest?instType=SWAP` (`oiUsd`).
pub fn merge_okx_open_interest(
    snaps: &mut [PerpSnapshot],
    value: &Value,
) -> Result<(), AdapterError> {
    okx_code_check(value, "open-interest")?;
    let items = array(&value["data"], "OKX open-interest data")?;
    let index = index_by_symbol(snaps);

    for item in items {
        let Some(&i) = str_field(item, "instId").and_then(|s| index.get(s)) else {
            continue;
        };
        snaps[i].open_interest_usd = field_f64(item, "oiUsd");
    }

    Ok(())
}

/// Merges `/public/funding-rate`. The interval is `nextFundingTime -
/// fundingTime` in hours.
pub fn merge_okx_funding_rates(
    snaps: &mut [PerpSnapshot],
    value: &Value,
) -> Result<(), AdapterError> {
    okx_code_check(value, "funding-rate")?;
    let items = array(&value["data"], "OKX funding-rate data")?;
    let index = index_by_symbol(snaps);

    for item in items {
        let Some(&i) = str_field(item, "instId").and_then(|s| index.get(s)) else {
            continue;
        };
        let snap = &mut snaps[i];
        snap.funding_rate = field_f64(item, "fundingRate");
        snap.next_funding = field_ms(item, "nextFundingTime");

        let funding_time = field_ms(item, "fundingTime").map(UnixMs::as_u64);
        let next_time = snap.next_funding.map(UnixMs::as_u64);
        snap.funding_interval_hours = match (funding_time, next_time) {
            (Some(start), Some(end)) if end > start => {
                Some((end - start) as f64 / MILLIS_PER_HOUR as f64)
            }
            _ => None,
        };
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> UnixMs {
        UnixMs::from(1_735_686_000_000)
    }

    fn find<'a>(snaps: &'a [PerpSnapshot], symbol: &str, exchange: Exchange) -> &'a PerpSnapshot {
        // Match on the internal symbol: Hyperliquid tickers also carry a
        // display symbol that a plain `Ticker::new` lookup would not equal.
        snaps
            .iter()
            .find(|s| s.ticker.as_str() == symbol && s.ticker.exchange == exchange)
            .unwrap_or_else(|| panic!("{symbol} missing"))
    }

    fn assert_close(actual: Option<f64>, expected: f64) {
        let actual = actual.expect("expected a value");
        assert!(
            (actual - expected).abs() < 1e-9 * expected.abs().max(1.0),
            "{actual} != {expected}"
        );
    }

    fn binance_premium() -> Value {
        json!([
            {
                "symbol": "BTCUSDT",
                "markPrice": "94250.10000000",
                "indexPrice": "94231.45000000",
                "estimatedSettlePrice": "94200.10",
                "lastFundingRate": "0.00010000",
                "interestRate": "0.00010000",
                "nextFundingTime": 1735689600000u64,
                "time": 1735686000000u64
            },
            {
                "symbol": "ETHUSDT",
                "markPrice": "3350.20",
                "indexPrice": "3349.10",
                "lastFundingRate": "-0.00020000",
                "nextFundingTime": 1735689600000u64,
                "time": 1735686000000u64
            },
            {
                "symbol": "BTCUSDT_250328",
                "markPrice": "95000.0",
                "indexPrice": "94000.0",
                "lastFundingRate": "",
                "nextFundingTime": 0,
                "time": 1735686000000u64
            },
            {
                "symbol": "SOLUSDC",
                "markPrice": "0",
                "indexPrice": "210.5",
                "lastFundingRate": "0.0001",
                "time": 1735686000000u64
            },
            {
                "symbol": "XRPUSDT",
                "indexPrice": "2.10",
                "lastFundingRate": "NaN"
            }
        ])
    }

    #[test]
    fn binance_premium_index_parses_and_skips_dated_contracts() {
        let snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        let symbols: Vec<&str> = snaps.iter().map(|s| s.ticker.as_str()).collect();
        assert_eq!(symbols, ["BTCUSDT", "ETHUSDT", "SOLUSDC", "XRPUSDT"]);

        let btc = find(&snaps, "BTCUSDT", Exchange::BinanceLinear);
        assert_eq!(btc.mark_price, Some(94250.1));
        assert_eq!(btc.index_price, Some(94231.45));
        assert_eq!(btc.funding_rate, Some(0.0001));
        assert_eq!(btc.next_funding, Some(UnixMs::from(1_735_689_600_000)));
        assert_eq!(btc.time, UnixMs::from(1_735_686_000_000));
        assert_eq!(btc.funding_interval_hours, None);
        assert_eq!(btc.open_interest_usd, None, "Binance has no bulk OI");
    }

    #[test]
    fn binance_premium_index_missing_and_invalid_fields_become_none() {
        let snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();

        // markPrice "0" is not a valid price.
        let sol = find(&snaps, "SOLUSDC", Exchange::BinanceLinear);
        assert_eq!(sol.mark_price, None);
        assert_eq!(sol.index_price, Some(210.5));
        assert_eq!(sol.next_funding, None);

        // Missing time falls back to arrival time; NaN funding is dropped.
        let xrp = find(&snaps, "XRPUSDT", Exchange::BinanceLinear);
        assert_eq!(xrp.time, now());
        assert_eq!(xrp.mark_price, None);
        assert_eq!(xrp.funding_rate, None);
    }

    #[test]
    fn binance_premium_index_rejects_non_array() {
        let err = parse_binance_premium_index(&json!({"code": -1121}), now()).unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));
    }

    #[test]
    fn binance_24hr_scales_percent_and_fills_volume() {
        let mut snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        let ticker_24h = json!([
            {"symbol": "BTCUSDT", "priceChangePercent": "-1.25", "quoteVolume": "15234567890.5", "count": 1234567},
            {"symbol": "ETHUSDT", "priceChangePercent": "2.5", "quoteVolume": "", "count": 0},
            {"symbol": "BTCUSDT_250328", "priceChangePercent": "9", "quoteVolume": "1", "count": 1}
        ]);
        merge_binance_24hr(&mut snaps, &ticker_24h).unwrap();

        let btc = find(&snaps, "BTCUSDT", Exchange::BinanceLinear);
        assert_close(btc.price_change_24h, -0.0125);
        assert_close(btc.turnover_24h_usd, 15_234_567_890.5);
        assert_eq!(btc.trade_count_24h, Some(1_234_567));

        let eth = find(&snaps, "ETHUSDT", Exchange::BinanceLinear);
        assert_close(eth.price_change_24h, 0.025);
        assert_eq!(eth.turnover_24h_usd, None, "empty quoteVolume is None");
    }

    #[test]
    fn binance_24hr_rejects_non_array() {
        let mut snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        let err = merge_binance_24hr(&mut snaps, &json!({"code": -1003})).unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));
        assert_eq!(snaps[0].price_change_24h, None);
    }

    #[test]
    fn binance_book_ticker_fills_top_of_book_in_base_quantity() {
        let mut snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        let book = json!([
            {"symbol": "BTCUSDT", "bidPrice": "94249.9", "bidQty": "1.234", "askPrice": "94250.1", "askQty": "0.456"},
            {"symbol": "ETHUSDT", "bidPrice": "3350.1", "bidQty": "", "askPrice": "3350.3", "askQty": "8.0"}
        ]);
        merge_binance_book_ticker(&mut snaps, &book).unwrap();

        let btc = find(&snaps, "BTCUSDT", Exchange::BinanceLinear);
        assert_eq!(btc.bid, Some((94249.9, 1.234)));
        assert_eq!(btc.ask, Some((94250.1, 0.456)));

        let eth = find(&snaps, "ETHUSDT", Exchange::BinanceLinear);
        assert_eq!(eth.bid, None, "empty bid quantity drops the level");
        assert_eq!(eth.ask, Some((3350.3, 8.0)));
    }

    #[test]
    fn binance_funding_info_uses_listed_interval_and_defaults_absent_to_8() {
        let mut snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        let info = json!([
            {"symbol": "BTCUSDT", "adjustedFundingRateCap": "0.02", "adjustedFundingRateFloor": "-0.02", "fundingIntervalHours": 8, "disclaimer": false},
            {"symbol": "ETHUSDT", "fundingIntervalHours": 4}
        ]);
        merge_binance_funding_info(&mut snaps, &info).unwrap();

        assert_eq!(
            find(&snaps, "BTCUSDT", Exchange::BinanceLinear).funding_interval_hours,
            Some(8.0)
        );
        assert_eq!(
            find(&snaps, "ETHUSDT", Exchange::BinanceLinear).funding_interval_hours,
            Some(4.0)
        );
        // SOLUSDC is absent from fundingInfo, so the Binance default applies.
        assert_eq!(
            find(&snaps, "SOLUSDC", Exchange::BinanceLinear).funding_interval_hours,
            Some(8.0)
        );
    }

    #[test]
    fn binance_funding_info_failure_leaves_interval_none() {
        let mut snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        // A failed fundingInfo request never reaches the merge, so it must
        // not assign the 8h default. A malformed body must also leave None.
        let err = merge_binance_funding_info(&mut snaps, &json!({"msg": "error"})).unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));
        assert!(snaps.iter().all(|s| s.funding_interval_hours.is_none()));
    }

    #[test]
    fn binance_funding_rate_8h_scales_from_interval() {
        let mut snaps = parse_binance_premium_index(&binance_premium(), now()).unwrap();
        merge_binance_funding_info(
            &mut snaps,
            &json!([{"symbol": "ETHUSDT", "fundingIntervalHours": 4}]),
        )
        .unwrap();
        let eth = find(&snaps, "ETHUSDT", Exchange::BinanceLinear);
        assert_close(eth.funding_rate_8h(), -0.0004);
    }

    fn bybit_tickers() -> Value {
        json!({
            "retCode": 0,
            "retMsg": "OK",
            "result": {
                "category": "linear",
                "list": [
                    {
                        "symbol": "BTCUSDT",
                        "lastPrice": "94250.1",
                        "indexPrice": "94231.4",
                        "markPrice": "94248.7",
                        "prevPrice24h": "93000",
                        "price24hPcnt": "0.0134",
                        "fundingRate": "0.0001",
                        "nextFundingTime": "1735689600000",
                        "fundingIntervalHour": "8",
                        "openInterestValue": "25000000000.5",
                        "turnover24h": "1800000000.1",
                        "bid1Price": "94248.6",
                        "bid1Size": "3.2",
                        "ask1Price": "94248.8",
                        "ask1Size": "1.1"
                    },
                    {
                        "symbol": "BTC-27JUN25",
                        "markPrice": "96000",
                        "indexPrice": "94231.4",
                        "price24hPcnt": "0.01"
                    },
                    {
                        "symbol": "BTCPERP",
                        "markPrice": "94000",
                        "indexPrice": "94000"
                    },
                    {
                        "symbol": "SOLUSDT",
                        "markPrice": "",
                        "indexPrice": "210.0",
                        "fundingRate": "0.00005",
                        "fundingIntervalHour": "4",
                        "price24hPcnt": "-0.02",
                        "openInterestValue": "NaN",
                        "bid1Price": "0",
                        "bid1Size": "10",
                        "ask1Price": "210.2"
                    }
                ]
            },
            "retExtInfo": {},
            "time": 1735686000123u64
        })
    }

    #[test]
    fn bybit_tickers_parse_linear_usdt_and_keep_fraction_scale() {
        let snaps = parse_bybit_tickers(&bybit_tickers(), now()).unwrap();
        let symbols: Vec<&str> = snaps.iter().map(|s| s.ticker.as_str()).collect();
        assert_eq!(
            symbols,
            ["BTCUSDT", "SOLUSDT"],
            "dated and PERP symbols skipped"
        );

        let btc = find(&snaps, "BTCUSDT", Exchange::BybitLinear);
        assert_eq!(btc.time, UnixMs::from(1_735_686_000_123));
        assert_eq!(btc.mark_price, Some(94248.7));
        assert_eq!(btc.index_price, Some(94231.4));
        assert_eq!(btc.funding_rate, Some(0.0001));
        assert_eq!(btc.funding_interval_hours, Some(8.0));
        assert_eq!(btc.next_funding, Some(UnixMs::from(1_735_689_600_000)));
        assert_eq!(btc.open_interest_usd, Some(25_000_000_000.5));
        assert_eq!(btc.turnover_24h_usd, Some(1_800_000_000.1));
        // price24hPcnt is already a fraction and must not be divided by 100.
        assert_eq!(btc.price_change_24h, Some(0.0134));
        assert_eq!(btc.bid, Some((94248.6, 3.2)));
        assert_eq!(btc.ask, Some((94248.8, 1.1)));
    }

    #[test]
    fn bybit_tickers_missing_and_invalid_fields_become_none() {
        let snaps = parse_bybit_tickers(&bybit_tickers(), now()).unwrap();
        let sol = find(&snaps, "SOLUSDT", Exchange::BybitLinear);
        assert_eq!(sol.mark_price, None, "empty markPrice");
        assert_eq!(sol.index_price, Some(210.0));
        assert_eq!(sol.open_interest_usd, None, "NaN is not finite");
        assert_eq!(sol.next_funding, None, "missing nextFundingTime");
        assert_eq!(sol.bid, None, "zero bid price");
        assert_eq!(sol.ask, None, "missing ask quantity");
        assert_eq!(sol.funding_interval_hours, Some(4.0));
    }

    #[test]
    fn bybit_tickers_error_code_is_rejected() {
        let body = json!({"retCode": 10001, "retMsg": "params error", "result": {}, "time": 1});
        let err = parse_bybit_tickers(&body, now()).unwrap_err();
        match err {
            AdapterError::ParseError(msg) => {
                assert!(msg.contains("10001") && msg.contains("params error"))
            }
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn bybit_tickers_missing_retcode_is_rejected() {
        let body = json!({"result": {"list": []}, "time": 1});
        assert!(parse_bybit_tickers(&body, now()).is_err());
    }

    fn hyperliquid_pair() -> Value {
        json!([
            {
                "universe": [
                    {"name": "BTC", "szDecimals": 5, "maxLeverage": 40, "onlyIsolated": false},
                    {"name": "OLDCOIN", "szDecimals": 2, "maxLeverage": 5, "isDelisted": true},
                    {"name": "ETH", "szDecimals": 4, "maxLeverage": 25}
                ],
                "collateralToken": 0
            },
            [
                {
                    "funding": "0.0000125",
                    "openInterest": "18000.5",
                    "prevDayPx": "93000.0",
                    "dayNtlVlm": "2500000000.0",
                    "premium": "0.0001",
                    "oraclePx": "94231.4",
                    "markPx": "94250.1",
                    "midPx": "94249.9",
                    "impactPxs": ["94240.0", "94260.0"]
                },
                {
                    "funding": "0.5",
                    "openInterest": "1",
                    "prevDayPx": "1",
                    "dayNtlVlm": "1",
                    "oraclePx": "1",
                    "markPx": "1"
                },
                {
                    "funding": "0.00001",
                    "openInterest": "250.0",
                    "prevDayPx": "3300",
                    "dayNtlVlm": "",
                    "oraclePx": "3349.0",
                    "markPx": "0",
                    "midPx": null,
                    "impactPxs": null
                }
            ]
        ])
    }

    fn hyperliquid_spot_pair() -> Value {
        json!([
            {"tokens": [{"name": "USDC", "index": 0}, {"name": "HYPE", "index": 1}], "universe": []},
            []
        ])
    }

    #[test]
    fn hyperliquid_perp_display_symbol_uses_collateral_and_matches_metadata_ticker() {
        let collateral = collateral_token_name(&hyperliquid_pair(), &hyperliquid_spot_pair());
        assert_eq!(collateral.as_deref(), Some("USDC"));

        let snaps = parse_hyperliquid_meta_and_asset_ctxs(
            &hyperliquid_pair(),
            collateral.as_deref(),
            now(),
        )
        .unwrap();

        // Delisted OLDCOIN is skipped; ETH has markPx 0 but is still listed.
        let symbols: Vec<&str> = snaps.iter().map(|s| s.ticker.as_str()).collect();
        assert_eq!(symbols, ["BTC", "ETH"]);

        let btc = find(&snaps, "BTC", Exchange::HyperliquidLinear);
        // Equality includes the display symbol, so it must match the metadata ticker.
        let metadata_ticker =
            Ticker::new_with_display("BTC", Exchange::HyperliquidLinear, Some("BTCUSDC"));
        assert_eq!(btc.ticker, metadata_ticker);
        assert_eq!(btc.ticker.display_symbol(), Some("BTCUSDC"));
    }

    #[test]
    fn hyperliquid_converts_base_oi_and_scales_change() {
        let snaps = parse_hyperliquid_meta_and_asset_ctxs(&hyperliquid_pair(), Some("USDC"), now())
            .unwrap();
        let btc = find(&snaps, "BTC", Exchange::HyperliquidLinear);

        assert_eq!(btc.mark_price, Some(94250.1));
        assert_eq!(btc.index_price, Some(94231.4));
        assert_eq!(btc.funding_rate, Some(0.0000125));
        assert_eq!(btc.funding_interval_hours, Some(1.0));
        assert_close(btc.open_interest_usd, 18000.5 * 94250.1);
        assert_eq!(btc.turnover_24h_usd, Some(2_500_000_000.0));
        assert_close(btc.price_change_24h, 94250.1 / 93000.0 - 1.0);
        assert_eq!(
            btc.next_funding, None,
            "funding time is not in this endpoint"
        );
        assert_eq!(btc.bid, None);
        assert_eq!(btc.time, now());

        let eth = find(&snaps, "ETH", Exchange::HyperliquidLinear);
        assert_eq!(eth.mark_price, None, "zero mark price");
        assert_eq!(eth.open_interest_usd, None, "no mark price to convert OI");
        assert_eq!(eth.price_change_24h, None);
        assert_eq!(eth.turnover_24h_usd, None, "empty volume");
    }

    #[test]
    fn hyperliquid_without_collateral_keeps_raw_symbol() {
        let snaps =
            parse_hyperliquid_meta_and_asset_ctxs(&hyperliquid_pair(), None, now()).unwrap();
        let btc = find(&snaps, "BTC", Exchange::HyperliquidLinear);
        assert_eq!(btc.ticker.display_symbol(), None);
    }

    #[test]
    fn hyperliquid_rejects_malformed_pair() {
        assert!(
            parse_hyperliquid_meta_and_asset_ctxs(&json!({"universe": []}), None, now()).is_err()
        );
        assert!(
            parse_hyperliquid_meta_and_asset_ctxs(&json!([{"universe": []}]), None, now()).is_err()
        );
    }

    fn okx_tickers() -> Value {
        json!({
            "code": "0",
            "msg": "",
            "data": [
                {
                    "instType": "SWAP",
                    "instId": "BTC-USDT-SWAP",
                    "last": "94250.1",
                    "open24h": "93000.0",
                    "vol24h": "123456",
                    "volCcy24h": "1234.5678",
                    "bidPx": "94250.0",
                    "bidSz": "12",
                    "askPx": "94250.2",
                    "askSz": "5",
                    "ts": "1735686000000"
                },
                {"instType": "SWAP", "instId": "BTC-USD-SWAP", "last": "94000", "open24h": "93000", "volCcy24h": "1"},
                {"instType": "SWAP", "instId": "ETH-USDC-SWAP", "last": "3350.2", "open24h": "3300", "volCcy24h": "5000", "ts": "1735686000000"},
                {"instType": "SWAP", "instId": "DOGE-USDT-SWAP", "last": "", "open24h": "0.1", "volCcy24h": "1000"}
            ]
        })
    }

    #[test]
    fn okx_tickers_use_instid_symbols_and_convert_volume_to_usd() {
        let snaps = parse_okx_swap_tickers(&okx_tickers(), now()).unwrap();
        let symbols: Vec<&str> = snaps.iter().map(|s| s.ticker.as_str()).collect();
        assert_eq!(symbols, ["BTC-USDT-SWAP", "DOGE-USDT-SWAP"]);

        let btc = find(&snaps, "BTC-USDT-SWAP", Exchange::OkexLinear);
        assert_close(btc.turnover_24h_usd, 1234.5678 * 94250.1);
        assert_close(btc.price_change_24h, 94250.1 / 93000.0 - 1.0);
        assert_eq!(
            btc.bid, None,
            "bidSz is a contract count, not base quantity"
        );
        assert_eq!(btc.ask, None);
        assert_eq!(btc.time, UnixMs::from(1_735_686_000_000));

        let doge = find(&snaps, "DOGE-USDT-SWAP", Exchange::OkexLinear);
        assert_eq!(doge.turnover_24h_usd, None, "no last price to convert with");
        assert_eq!(doge.price_change_24h, None);
        assert_eq!(doge.time, now(), "missing ts falls back to arrival time");
    }

    #[test]
    fn okx_usdc_swaps_are_excluded() {
        let body = json!({"code": "0", "data": [
            {"instId": "ETH-USDC-SWAP", "last": "3350.2", "open24h": "3300", "volCcy24h": "5000"},
            {"instId": "BTC-USDT-SWAP", "last": "94250.1", "open24h": "93000", "volCcy24h": "1"}
        ]});
        let snaps = parse_okx_swap_tickers(&body, now()).unwrap();
        let symbols: Vec<&str> = snaps.iter().map(|s| s.ticker.as_str()).collect();
        assert_eq!(symbols, ["BTC-USDT-SWAP"]);
    }

    #[test]
    fn hyperliquid_failed_spot_request_is_an_error() {
        let meta = hyperliquid_pair();
        let err = hyperliquid_collateral(
            &meta,
            Err(AdapterError::ParseError("spot request failed".to_string())),
        )
        .unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));

        let collateral = hyperliquid_collateral(&meta, Ok(hyperliquid_spot_pair())).unwrap();
        assert_eq!(collateral.as_deref(), Some("USDC"));
    }

    #[test]
    fn okx_nonzero_code_is_rejected() {
        let body = json!({"code": "51000", "msg": "Parameter error", "data": []});
        let err = parse_okx_swap_tickers(&body, now()).unwrap_err();
        match err {
            AdapterError::ParseError(msg) => assert!(msg.contains("51000")),
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn okx_auxiliary_merges_fill_mark_oi_and_funding_interval() {
        let mut snaps = parse_okx_swap_tickers(&okx_tickers(), now()).unwrap();

        let mark = json!({"code": "0", "data": [
            {"instId": "BTC-USDT-SWAP", "markPx": "94248.7", "ts": "1735686000000"},
            {"instId": "DOGE-USDT-SWAP", "markPx": "0", "ts": "1735686000000"}
        ]});
        merge_okx_mark_prices(&mut snaps, &mark).unwrap();

        let oi = json!({"code": "0", "data": [
            {"instId": "BTC-USDT-SWAP", "oi": "2100", "oiUsd": "197900000000.5", "ts": "1735686000000"}
        ]});
        merge_okx_open_interest(&mut snaps, &oi).unwrap();

        let funding = json!({"code": "0", "data": [
            {"instId": "BTC-USDT-SWAP", "fundingRate": "0.0001", "fundingTime": "1735689600000", "nextFundingTime": "1735718400000"}
        ]});
        merge_okx_funding_rates(&mut snaps, &funding).unwrap();

        let btc = find(&snaps, "BTC-USDT-SWAP", Exchange::OkexLinear);
        assert_eq!(btc.mark_price, Some(94248.7));
        assert_eq!(btc.open_interest_usd, Some(197_900_000_000.5));
        assert_eq!(btc.funding_rate, Some(0.0001));
        assert_eq!(btc.next_funding, Some(UnixMs::from(1_735_718_400_000)));
        assert_eq!(btc.funding_interval_hours, Some(8.0));

        // The USDC row is not in the snapshot set, so merges skip it.
        assert!(snaps.iter().all(|s| s.ticker.as_str() != "ETH-USDC-SWAP"));
        let doge = find(&snaps, "DOGE-USDT-SWAP", Exchange::OkexLinear);
        assert_eq!(doge.mark_price, None, "no mark row");
        assert_eq!(doge.funding_interval_hours, None, "no funding row");
        assert_eq!(doge.open_interest_usd, None);
    }

    #[test]
    fn okx_funding_error_code_leaves_funding_untouched() {
        let mut snaps = parse_okx_swap_tickers(&okx_tickers(), now()).unwrap();
        let err = merge_okx_funding_rates(&mut snaps, &json!({"code": "50014", "msg": "bad"}))
            .unwrap_err();
        assert!(matches!(err, AdapterError::ParseError(_)));
        assert!(snaps.iter().all(|s| s.funding_rate.is_none()));
    }

    #[test]
    fn okx_funding_reversed_or_missing_times_give_no_interval() {
        let mut snaps = parse_okx_swap_tickers(&okx_tickers(), now()).unwrap();
        let funding = json!({"code": "0", "data": [
            {"instId": "BTC-USDT-SWAP", "fundingRate": "0.0001", "fundingTime": "1735718400000", "nextFundingTime": "1735689600000"}
        ]});
        merge_okx_funding_rates(&mut snaps, &funding).unwrap();
        assert_eq!(
            find(&snaps, "BTC-USDT-SWAP", Exchange::OkexLinear).funding_interval_hours,
            None
        );
    }

    #[tokio::test]
    async fn mexc_is_not_supported() {
        let client = reqwest::Client::new();
        let err = fetch_perp_snapshots(&client, Venue::Mexc)
            .await
            .unwrap_err();
        assert!(matches!(err, AdapterError::InvalidRequest(msg) if msg.contains("not supported")));
    }
}

/// Symbols a liquidation feed reports on. A ticker outside it has no
/// liquidation total at all, which is not the same as zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiquidationCoverage {
    /// Every symbol of the feed's market.
    All,
    Only(Arc<HashSet<Ticker>>),
}

impl LiquidationCoverage {
    pub fn includes(&self, ticker: &Ticker) -> bool {
        match self {
            Self::All => true,
            Self::Only(tickers) => tickers.contains(ticker),
        }
    }
}

/// One update from a venue's liquidation feed.
#[derive(Debug, Clone, PartialEq)]
pub enum LiquidationEvent {
    /// The feed is live for `coverage`; events before `since` are not known.
    Connected {
        since: UnixMs,
        coverage: LiquidationCoverage,
    },
    /// The feed dropped; a reconnect follows after backoff.
    Disconnected(String),
    /// Liquidations received in one message. Never empty.
    Liquidations(Vec<Liquidation>),
}
