use crate::{
    Kline, OpenInterest, Price, Qty, Ticker, TickerInfo, TickerStats, Timeframe, Trade, UnixMs,
    Volume,
    depth::{DeOrder, DepthPayload},
    serde_util,
    serde_util::{de_opt_string_to_number, de_string_to_number},
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{
    BinanceLimiter, HttpHub, INVERSE_PERP_DOMAIN, LINEAR_PERP_DOMAIN, MarketKind, SPOT_DOMAIN,
    THIRTY_DAYS_MS, exchange_from_market_type, raw_qty_unit_from_market_type,
};
use crate::adapter::Venue;
use crate::adapter::http::gather_items;
use crate::adapter::hub::AdapterError;
use crate::adapter::{KlinePage, kline_page_end};
use csv::ReaderBuilder;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    io::BufReader,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::UNIX_EPOCH,
};

#[derive(Deserialize, Debug, Clone)]
struct FetchedKline(
    u64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    u64,
    String,
    u32,
    #[serde(deserialize_with = "de_string_to_number")] f64,
    String,
    String,
);

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeOpenInterest {
    #[serde(rename = "timestamp")]
    pub time: u64,
    #[serde(rename = "sumOpenInterest", deserialize_with = "de_string_to_number")]
    pub sum: f64,
}

#[derive(Deserialize, Debug)]
struct DeTrade {
    #[serde(rename = "T")]
    time: u64,
    #[serde(rename = "p", deserialize_with = "de_string_to_number")]
    price: f64,
    #[serde(rename = "q", deserialize_with = "de_string_to_number")]
    qty: f64,
    /// `qty` without trades against Retail Price Improvement orders, which the
    /// depth stream leaves out. Futures only.
    #[serde(rename = "nq", default, deserialize_with = "de_opt_string_to_number")]
    book_qty: Option<f64>,
    #[serde(rename = "m")]
    is_sell: bool,
}

#[derive(Deserialize, Clone)]
struct FetchedPerpDepth {
    #[serde(rename = "lastUpdateId")]
    update_id: u64,
    #[serde(rename = "T")]
    time: u64,
    #[serde(rename = "bids")]
    bids: Vec<DeOrder>,
    #[serde(rename = "asks")]
    asks: Vec<DeOrder>,
}

#[derive(Deserialize, Clone)]
struct FetchedSpotDepth {
    #[serde(rename = "lastUpdateId")]
    update_id: u64,
    #[serde(rename = "bids")]
    bids: Vec<DeOrder>,
    #[serde(rename = "asks")]
    asks: Vec<DeOrder>,
}

pub(super) async fn fetch_depth_snapshot(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker: Ticker,
) -> Result<DepthPayload, AdapterError> {
    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();

    let base_url = match market_type {
        MarketKind::Spot => format!("{SPOT_DOMAIN}/api/v3/depth"),
        MarketKind::LinearPerps => format!("{LINEAR_PERP_DOMAIN}/fapi/v1/depth"),
        MarketKind::InversePerps => format!("{INVERSE_PERP_DOMAIN}/dapi/v1/depth"),
    };

    let depth_limit = match market_type {
        MarketKind::Spot => 5000,
        MarketKind::LinearPerps | MarketKind::InversePerps => 1000,
    };

    let url = format!(
        "{}?symbol={}&limit={}",
        base_url,
        symbol_str.to_uppercase(),
        depth_limit
    );

    let weight = match market_type {
        MarketKind::Spot => match depth_limit {
            ..=100_i32 => 5,
            101_i32..=500_i32 => 25,
            501_i32..=1000_i32 => 50,
            1001_i32..=5000_i32 => 250,
            _ => {
                return Err(AdapterError::InvalidRequest(format!(
                    "Unsupported depth limit for spot market: {depth_limit}"
                )));
            }
        },
        MarketKind::LinearPerps | MarketKind::InversePerps => match depth_limit {
            ..100 => 2,
            100 => 5,
            500 => 10,
            1000 => 20,
            _ => {
                return Err(AdapterError::InvalidRequest(format!(
                    "Unsupported depth limit for perps market: {depth_limit}"
                )));
            }
        },
    };

    match market_type {
        MarketKind::Spot => {
            let fetched_depth: FetchedSpotDepth = hub.get_json(&url, weight).await?;

            Ok(DepthPayload {
                last_update_id: fetched_depth.update_id,
                time: (chrono::Utc::now().timestamp_millis() as u64).into(),
                bids: fetched_depth
                    .bids
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
                asks: fetched_depth
                    .asks
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
            })
        }
        MarketKind::LinearPerps | MarketKind::InversePerps => {
            let fetched_depth: FetchedPerpDepth = hub.get_json(&url, weight).await?;

            Ok(DepthPayload {
                last_update_id: fetched_depth.update_id,
                time: fetched_depth.time.into(),
                bids: fetched_depth
                    .bids
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
                asks: fetched_depth
                    .asks
                    .iter()
                    .map(|x| DeOrder {
                        price: x.price,
                        qty: x.qty,
                    })
                    .collect(),
            })
        }
    }
}

pub(super) async fn fetch_ticker_metadata(
    hub: &mut HttpHub<BinanceLimiter>,
    market: MarketKind,
) -> Result<super::super::TickerMetadataMap, AdapterError> {
    let (url, weight) = match market {
        MarketKind::Spot => (format!("{SPOT_DOMAIN}/api/v3/exchangeInfo"), 20),
        MarketKind::LinearPerps => (format!("{LINEAR_PERP_DOMAIN}/fapi/v1/exchangeInfo"), 1),
        MarketKind::InversePerps => (format!("{INVERSE_PERP_DOMAIN}/dapi/v1/exchangeInfo"), 1),
    };

    let response: Value = hub.get_json(&url, weight).await?;
    let symbols = response["symbols"]
        .as_array()
        .ok_or_else(|| AdapterError::ParseError("Missing symbols array".to_string()))?;

    let exchange = exchange_from_market_type(market);

    gather_items(
        Venue::Binance,
        "ticker_metadata",
        symbols,
        |item| -> Result<_, String> {
            let symbol_str = item["symbol"].as_str().ok_or("Missing symbol")?;

            if !exchange.is_symbol_supported(symbol_str, true) {
                return Ok(None);
            }
            if let Some(contract_type) = item["contractType"].as_str()
                && contract_type != "PERPETUAL"
                && contract_type != "TRADIFI_PERPETUAL"
            {
                return Ok(None);
            }
            if let Some(quote_asset) = item["quoteAsset"].as_str()
                && quote_asset != "USDT"
                && quote_asset != "USDC"
                && quote_asset != "USD"
            {
                return Ok(None);
            }
            if let Some(status) = item["status"]
                .as_str()
                .or_else(|| item["contractStatus"].as_str())
                && status != "TRADING"
            {
                return Ok(None);
            }

            let filters = item["filters"]
                .as_array()
                .ok_or_else(|| format!("Missing filters array for {symbol_str}"))?;

            let min_qty = filters
                .iter()
                .find(|x| x["filterType"].as_str().unwrap_or_default() == "LOT_SIZE")
                .and_then(|x| serde_util::value_as_f32(&x["minQty"]))
                .ok_or_else(|| {
                    format!("Missing or invalid minQty in LOT_SIZE filter for {symbol_str}")
                })?;

            let contract_size = serde_util::value_as_f32(&item["contractSize"]);
            let ticker = Ticker::new(symbol_str, exchange);

            let info = filters
                .iter()
                .find(|x| x["filterType"].as_str().unwrap_or_default() == "PRICE_FILTER")
                .map(|price_filter| {
                    let min_ticksize = serde_util::value_as_f32(&price_filter["tickSize"])
                        .ok_or_else(|| format!("tickSize not found for {symbol_str}"))?;
                    Ok::<_, String>(TickerInfo::new(
                        ticker,
                        min_ticksize,
                        min_qty,
                        contract_size,
                    ))
                })
                .transpose()?;

            Ok(Some((ticker, info)))
        },
    )
}

pub(super) async fn fetch_ticker_stats(
    hub: &mut HttpHub<BinanceLimiter>,
    market: MarketKind,
    contract_sizes: Option<&HashMap<Ticker, crate::unit::ContractSize>>,
) -> Result<super::super::TickerStatsMap, AdapterError> {
    let (url, weight) = match market {
        MarketKind::Spot => (format!("{SPOT_DOMAIN}/api/v3/ticker/24hr"), 80),
        MarketKind::LinearPerps => (format!("{LINEAR_PERP_DOMAIN}/fapi/v1/ticker/24hr"), 40),
        MarketKind::InversePerps => (format!("{INVERSE_PERP_DOMAIN}/dapi/v1/ticker/24hr"), 40),
    };

    let parsed_response: Vec<Value> = hub.get_json(&url, weight).await?;
    let exchange = exchange_from_market_type(market);

    gather_items(
        Venue::Binance,
        "ticker_stats",
        parsed_response,
        |item| -> Result<_, String> {
            let symbol = item["symbol"].as_str().ok_or("Symbol not found")?;

            if !exchange.is_symbol_supported(symbol, false) {
                return Ok(None);
            }

            let ticker = Ticker::new(symbol, exchange);
            let last_price = serde_util::value_as_f64(&item["lastPrice"])
                .ok_or_else(|| format!("Last price not found for {symbol}"))?;
            let price_change_pt = serde_util::value_as_f32(&item["priceChangePercent"])
                .ok_or_else(|| format!("Price change percent not found for {symbol}"))?;
            let volume = match market {
                MarketKind::Spot | MarketKind::LinearPerps => {
                    serde_util::value_as_f64(&item["quoteVolume"])
                        .or_else(|| serde_util::value_as_f64(&item["volume"]))
                }
                _ => serde_util::value_as_f64(&item["volume"]),
            }
            .ok_or_else(|| format!("Volume not found for {symbol}"))?;

            let daily_volume = match market {
                MarketKind::Spot | MarketKind::LinearPerps => Qty::from_f64(volume),
                MarketKind::InversePerps => {
                    let Some(size) = contract_sizes.and_then(|sizes| sizes.get(&ticker)).copied()
                    else {
                        log::debug!("Missing contract size for {ticker}, skipping ticker in stats");
                        return Ok(None);
                    };
                    Qty::from_f64(volume * size.as_f64())
                }
            };

            Ok(Some((
                ticker,
                TickerStats {
                    mark_price: Price::from_f64(last_price),
                    daily_price_chg: price_change_pt,
                    daily_volume,
                },
            )))
        },
    )
}

pub(super) async fn fetch_klines(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
) -> Result<KlinePage, AdapterError> {
    let max_bars = ticker_info.exchange().max_kline_fetch_bars();
    let page_to = kline_page_end(from, to, timeframe, max_bars)?;
    let ticker = ticker_info.ticker;

    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();
    let timeframe_str = timeframe.to_string();

    let base_url = match market_type {
        MarketKind::Spot => format!("{SPOT_DOMAIN}/api/v3/klines"),
        MarketKind::LinearPerps => format!("{LINEAR_PERP_DOMAIN}/fapi/v1/klines"),
        MarketKind::InversePerps => format!("{INVERSE_PERP_DOMAIN}/dapi/v1/klines"),
    };

    let mut url = format!("{base_url}?symbol={symbol_str}&interval={timeframe_str}");

    let start = from.as_u64();
    let end = page_to.saturating_sub(1).as_u64();
    let interval_ms = timeframe.to_milliseconds();
    let num_intervals = ((end - start) / interval_ms + 1).min(max_bars);

    let limit_param = if num_intervals < 3 {
        let new_start = start.saturating_sub(interval_ms * 5);
        let new_end = end.saturating_add(interval_ms * 5);
        let num_intervals = ((new_end - new_start) / interval_ms + 1).min(max_bars);

        url.push_str(&format!(
            "&startTime={new_start}&endTime={new_end}&limit={num_intervals}"
        ));
        num_intervals
    } else {
        url.push_str(&format!(
            "&startTime={start}&endTime={end}&limit={num_intervals}"
        ));
        num_intervals
    };

    let weight = match market_type {
        MarketKind::Spot => 2,
        MarketKind::LinearPerps | MarketKind::InversePerps => match limit_param {
            1..=100 => 1,
            101..=500 => 2,
            501..=1000 => 5,
            1001..=1500 => 10,
            _ => {
                return Err(AdapterError::InvalidRequest(format!(
                    "Unsupported kline limit parameter for perps market: {limit_param}"
                )));
            }
        },
    };

    let fetched_klines: Vec<FetchedKline> = hub.get_json(&url, weight).await?;

    let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        size_in_quote_ccy,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );
    let min_ticksize = ticker_info.min_ticksize;

    let klines: Vec<_> = fetched_klines
        .into_iter()
        .map(|k| {
            let FetchedKline(
                time,
                open,
                high,
                low,
                close,
                volume,
                _close_time,
                _quote_asset_volume,
                _number_of_trades,
                taker_buy_base_asset_volume,
                _taker_buy_quote_asset_volume,
                _ignore,
            ) = k;

            let buy_volume = taker_buy_base_asset_volume;
            let sell_volume = volume - buy_volume;

            let buy_volume = qty_norm.normalize_qty(buy_volume, close);
            let sell_volume = qty_norm.normalize_qty(sell_volume, close);

            Kline::new(
                time,
                open,
                high,
                low,
                close,
                Volume::BuySell(buy_volume, sell_volume),
                min_ticksize,
            )
        })
        .collect();

    Ok(KlinePage::new(klines, from, page_to))
}

pub(super) async fn fetch_historical_oi(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    range: Option<(UnixMs, UnixMs)>,
    period: Timeframe,
) -> Result<Vec<OpenInterest>, AdapterError> {
    let (ticker_str, market) = ticker_info.ticker.to_full_symbol_and_type();
    let period_str = period.to_string();

    let (base_url, pair_str, weight) = match market {
        MarketKind::LinearPerps => (
            format!("{LINEAR_PERP_DOMAIN}/futures/data/openInterestHist"),
            format!("?symbol={ticker_str}"),
            12,
        ),
        MarketKind::InversePerps => {
            let Some((pair, _)) = ticker_str.split_once('_') else {
                let err_msg =
                    format!("Unsupported inverse ticker format for open interest: {ticker_str}");
                return Err(AdapterError::InvalidRequest(err_msg));
            };

            (
                format!("{INVERSE_PERP_DOMAIN}/futures/data/openInterestHist"),
                format!("?pair={pair}&contractType=PERPETUAL"),
                1,
            )
        }
        _ => {
            let err_msg = format!("Unsupported market type for open interest: {market:?}");
            return Err(AdapterError::InvalidRequest(err_msg));
        }
    };

    let mut url = format!("{base_url}{pair_str}&period={period_str}");

    if let Some((start, end)) = range {
        let start = start.as_u64();
        let end = end.as_u64();
        let now_ms = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| {
                AdapterError::ParseError(format!("System clock before UNIX_EPOCH: {err}"))
            })?
            .as_millis() as u64;
        let thirty_days_ago = now_ms.saturating_sub(THIRTY_DAYS_MS);

        if end < thirty_days_ago {
            let err_msg = format!(
                "Requested end time {end} is before available data (30 days is the API limit)"
            );
            return Err(AdapterError::InvalidRequest(err_msg));
        }

        let adjusted_start = if start < thirty_days_ago {
            log::warn!(
                "Adjusting start time from {} to {} (30 days limit)",
                start,
                thirty_days_ago
            );
            thirty_days_ago
        } else {
            start
        };

        let interval_ms = period.to_milliseconds();
        let num_intervals = ((end - adjusted_start) / interval_ms).min(500);

        url.push_str(&format!(
            "&startTime={adjusted_start}&endTime={end}&limit={num_intervals}"
        ));
    } else {
        url.push_str("&limit=400");
    }

    let binance_oi: Vec<DeOpenInterest> = hub.get_json(&url, weight).await?;

    let contract_size = ticker_info.contract_size;
    let open_interest = binance_oi
        .iter()
        .map(|x| OpenInterest {
            time: x.time.into(),
            value: contract_size.map_or(x.sum, |size| x.sum * size.as_f64()),
        })
        .collect::<Vec<OpenInterest>>();

    Ok(open_interest)
}

const INTRADAY_PAGE_LIMIT: usize = 1000;

/// A full page may stop part way through its last millisecond, and the caller
/// resumes one millisecond after the last trade it got. Dropping that
/// millisecond makes the next page return all of it, once. A page that is one
/// single millisecond is kept, as nothing else would advance.
fn trim_cut_millisecond<T>(page: &mut Vec<T>, limit: usize, time: impl Fn(&T) -> u64) {
    if page.len() < limit {
        return;
    }
    let Some(last) = page.last().map(&time) else {
        return;
    };
    let keep = page.partition_point(|item| time(item) < last);
    if keep > 0 {
        page.truncate(keep);
    }
}

async fn fetch_intraday_trades(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    from: UnixMs,
) -> Result<Vec<Trade>, AdapterError> {
    let ticker = ticker_info.ticker;
    let (symbol_str, market_type) = ticker.to_full_symbol_and_type();

    let (base_url, weight) = match market_type {
        MarketKind::Spot => (format!("{SPOT_DOMAIN}/api/v3/aggTrades"), 4),
        MarketKind::LinearPerps => (format!("{LINEAR_PERP_DOMAIN}/fapi/v1/aggTrades"), 20),
        MarketKind::InversePerps => (format!("{INVERSE_PERP_DOMAIN}/dapi/v1/aggTrades"), 20),
    };

    let mut url = format!("{base_url}?symbol={symbol_str}&limit={INTRADAY_PAGE_LIMIT}");
    url.push_str(&format!("&startTime={}", from.as_u64()));

    let mut de_trades: Vec<DeTrade> = hub.get_json(&url, weight).await?;
    trim_cut_millisecond(&mut de_trades, INTRADAY_PAGE_LIMIT, |trade| trade.time);

    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );

    let trades = de_trades
        .into_iter()
        .map(|de_trade| {
            let trade = Trade::native(
                de_trade.time.into(),
                de_trade.is_sell,
                Price::from_f64(de_trade.price).round_to_min_tick(ticker_info.min_ticksize),
                qty_norm.normalize_qty(de_trade.qty, de_trade.price),
            );
            match de_trade.book_qty {
                Some(shown) => trade.with_book_qty(qty_norm.normalize_qty(shown, de_trade.price)),
                None => trade,
            }
        })
        .collect();

    Ok(trades)
}

type HistDayKey = (TickerInfo, chrono::NaiveDate, bool);

/// The day most recently parsed from its archive file. Paged callers ask for
/// the same day again on every page, so the parse is kept for the next one.
static HIST_DAY_CACHE: Mutex<Option<(HistDayKey, Arc<Vec<Trade>>)>> = Mutex::new(None);

fn lookup_hist_day(key: &HistDayKey) -> Option<Arc<Vec<Trade>>> {
    let cache = HIST_DAY_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    cache
        .as_ref()
        .filter(|(cached, _)| cached == key)
        .map(|(_, trades)| Arc::clone(trades))
}

fn store_hist_day(key: HistDayKey, trades: Arc<Vec<Trade>>) {
    let mut cache = HIST_DAY_CACHE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *cache = Some((key, trades));
}

/// Archive booleans are `True`/`False` in some files and `true`/`false` in others.
fn parse_archive_bool(raw: &str) -> Option<bool> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("true") {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// Archive timestamps are milliseconds, but spot files from 2025-01-01 on are
/// microseconds. Values past 1e14 cannot be milliseconds (that is year 5138),
/// so they are scaled down by magnitude.
fn archive_time_to_ms(raw: u64) -> u64 {
    match raw {
        t if t >= 100_000_000_000_000_000 => t / 1_000_000,
        t if t >= 100_000_000_000_000 => t / 1_000,
        t => t,
    }
}

async fn get_hist_trades_with_client(
    client: &reqwest::Client,
    ticker_info: TickerInfo,
    date: chrono::NaiveDate,
    base_path: PathBuf,
) -> Result<Vec<Trade>, AdapterError> {
    let ticker = ticker_info.ticker;
    let (symbol, market_type) = ticker.to_full_symbol_and_type();

    let market_subpath = match market_type {
        MarketKind::Spot => format!("data/spot/daily/aggTrades/{symbol}"),
        MarketKind::LinearPerps => format!("data/futures/um/daily/aggTrades/{symbol}"),
        MarketKind::InversePerps => format!("data/futures/cm/daily/aggTrades/{symbol}"),
    };

    let zip_file_name = format!(
        "{}-aggTrades-{}.zip",
        symbol.to_uppercase(),
        date.format("%Y-%m-%d"),
    );

    let base_path = base_path.join(&market_subpath);

    std::fs::create_dir_all(&base_path)
        .map_err(|e| AdapterError::ParseError(format!("Failed to create directories: {e}")))?;

    let zip_path = format!("{market_subpath}/{zip_file_name}");
    let base_zip_path = base_path.join(&zip_file_name);

    if std::fs::metadata(&base_zip_path).is_ok() {
        log::info!("Using cached {}", zip_path);
    } else {
        let url = format!("https://data.binance.vision/{zip_path}");

        log::info!("Downloading from {}", url);

        let resp = client.get(&url).send().await.map_err(AdapterError::from)?;

        if !resp.status().is_success() {
            return Err(AdapterError::InvalidRequest(format!(
                "Failed to fetch from {}: {}",
                url,
                resp.status()
            )));
        }

        let body = resp.bytes().await.map_err(AdapterError::from)?;

        std::fs::write(&base_zip_path, &body).map_err(|e| {
            AdapterError::ParseError(format!("Failed to write zip file: {e}, {base_zip_path:?}"))
        })?;
    }

    let file = std::fs::File::open(&base_zip_path)
        .map_err(|e| AdapterError::ParseError(format!("Failed to open compressed file: {e}")))?;

    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| AdapterError::ParseError(format!("Failed to unzip file: {e}")))?;

    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );

    let mut trades = Vec::new();
    for i in 0..archive.len() {
        let csv_file = archive
            .by_index(i)
            .map_err(|e| AdapterError::ParseError(format!("Failed to read csv: {e}")))?;
        trades.extend(parse_hist_trades_csv(csv_file, ticker_info, &qty_norm)?);
    }

    Ok(trades)
}

/// Parses one aggTrades csv. A file with rows but none parsable is an error,
/// not an empty day.
fn parse_hist_trades_csv(
    reader: impl std::io::Read,
    ticker_info: TickerInfo,
    qty_norm: &QtyNormalization,
) -> Result<Vec<Trade>, AdapterError> {
    let mut trades = Vec::new();
    let mut rows = 0_usize;
    let csv_reader = ReaderBuilder::new()
        .has_headers(false)
        .from_reader(BufReader::new(reader));

    for record in csv_reader.into_records() {
        rows += 1;
        let Ok(record) = record else {
            continue;
        };
        let parsed = (|| {
            let time = archive_time_to_ms(record.get(5)?.parse::<u64>().ok()?);
            let is_sell = parse_archive_bool(record.get(6)?)?;
            let price_f64 = record.get(1)?.parse::<f64>().ok()?;

            let price = Price::from_f64(price_f64).round_to_min_tick(ticker_info.min_ticksize);
            let qty = qty_norm.normalize_qty(record.get(2)?.parse::<f64>().ok()?, price_f64);

            Some(Trade::native(time.into(), is_sell, price, qty))
        })();
        trades.extend(parsed);
    }

    if rows > 0 && trades.is_empty() {
        return Err(AdapterError::ParseError(format!(
            "Historical trades file holds {rows} rows but none could be parsed"
        )));
    }
    Ok(trades)
}

async fn load_hist_day(
    client: &reqwest::Client,
    ticker_info: TickerInfo,
    date: chrono::NaiveDate,
    base_path: PathBuf,
) -> Result<Arc<Vec<Trade>>, AdapterError> {
    let key = (ticker_info, date, volume_size_unit() == SizeUnit::Quote);
    if let Some(day) = lookup_hist_day(&key) {
        return Ok(day);
    }
    let day = Arc::new(get_hist_trades_with_client(client, ticker_info, date, base_path).await?);
    store_hist_day(key, Arc::clone(&day));
    Ok(day)
}

pub(super) async fn fetch_trades(
    hub: &mut HttpHub<BinanceLimiter>,
    ticker_info: TickerInfo,
    from_time: UnixMs,
    data_path: Option<PathBuf>,
) -> Result<Vec<Trade>, AdapterError> {
    let Some(data_path) = data_path else {
        return Err(AdapterError::InvalidRequest(
            "Binance trades fetch requires data_path".to_string(),
        ));
    };

    let today_midnight = chrono::Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| {
            AdapterError::ParseError("Failed to construct UTC midnight timestamp".to_string())
        })?
        .and_utc();

    let from_time_ms = i64::try_from(from_time.as_u64())
        .map_err(|_| AdapterError::InvalidRequest("Timestamp exceeds i64 range".to_string()))?;

    if from_time_ms >= today_midnight.timestamp_millis() {
        return fetch_intraday_trades(hub, ticker_info, from_time).await;
    }

    let from_date = chrono::DateTime::from_timestamp_millis(from_time_ms)
        .ok_or_else(|| AdapterError::ParseError("Invalid timestamp".into()))?
        .date_naive();

    let client = hub.client().clone();

    match load_hist_day(&client, ticker_info, from_date, data_path).await {
        Ok(day) => {
            // The day file starts at midnight; earlier trades were already
            // delivered by the previous page.
            let mut trades: Vec<Trade> = day
                .iter()
                .filter(|trade| trade.time >= from_time)
                .copied()
                .collect();
            if let Some(latest_trade) = trades.last().copied() {
                // The file holds all of its last millisecond.
                let resume = latest_trade.time.saturating_add(1);
                match fetch_intraday_trades(hub, ticker_info, resume).await {
                    Ok(intraday_trades) => {
                        trades.extend(intraday_trades);
                    }
                    Err(e) => {
                        log::error!("Failed to fetch intraday trades: {}", e);
                    }
                }
                Ok(trades)
            } else {
                // Nothing left in this day file at or after `from_time`.
                fetch_intraday_trades(hub, ticker_info, from_time).await
            }
        }
        Err(e) => {
            log::warn!(
                "Historical trades fetch failed: {}, falling back to intraday fetch",
                e
            );
            fetch_intraday_trades(hub, ticker_info, from_time).await
        }
    }
}

#[cfg(test)]
mod hist_trade_csv_tests {
    use super::*;
    use crate::{Ticker, adapter::Exchange};

    fn btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn norm(ticker_info: TickerInfo) -> QtyNormalization {
        QtyNormalization::with_raw_qty_unit(
            false,
            ticker_info,
            raw_qty_unit_from_market_type(MarketKind::LinearPerps),
        )
    }

    fn parse(csv: &str) -> Result<Vec<Trade>, AdapterError> {
        let ticker_info = btc();
        parse_hist_trades_csv(csv.as_bytes(), ticker_info, &norm(ticker_info))
    }

    #[test]
    fn archive_booleans_are_accepted_in_any_case() {
        let trades = parse(
            "1,100.0,1.0,1,1,1700000000000,True\n\
             2,100.0,1.0,1,1,1700000000001,False\n\
             3,100.0,1.0,1,1,1700000000002,true\n\
             4,100.0,1.0,1,1,1700000000003,FALSE\n",
        )
        .expect("parses");
        let sells: Vec<bool> = trades.iter().map(|t| t.is_sell).collect();
        assert_eq!(sells, vec![true, false, true, false]);
    }

    #[test]
    fn archive_microsecond_timestamps_are_normalised_to_milliseconds() {
        // 2025-01-01T00:00:00Z in microseconds, then the same instant in ms.
        let trades = parse(
            "1,100.0,1.0,1,1,1735689600000000,False\n\
             2,100.0,1.0,1,1,1735689600001000,False\n\
             3,100.0,1.0,1,1,1735689600002,False\n",
        )
        .expect("parses");
        let times: Vec<u64> = trades.iter().map(|t| t.time.as_u64()).collect();
        assert_eq!(
            times,
            vec![1_735_689_600_000, 1_735_689_600_001, 1_735_689_600_002]
        );
    }

    #[test]
    fn archive_file_with_rows_but_no_parsable_row_is_an_error() {
        let err = parse("garbage,row,here\nmore,junk,rows,x,y,z,Maybe\n");
        assert!(matches!(err, Err(AdapterError::ParseError(_))));

        // An empty file is a genuinely empty day, not an error.
        assert_eq!(parse("").expect("empty file parses").len(), 0);
    }

    #[test]
    fn day_cache_returns_the_stored_day_for_the_same_key_only() {
        let ticker_info = btc();
        let day = chrono::NaiveDate::from_ymd_opt(2099, 1, 2).expect("date");
        let key = (ticker_info, day, false);
        let trades = Arc::new(vec![Trade::native(
            UnixMs::new(1),
            false,
            Price::from_f64(100.0),
            Qty::from_f64(1.0),
        )]);
        store_hist_day(key, Arc::clone(&trades));

        let hit = lookup_hist_day(&key).expect("cached day");
        assert!(Arc::ptr_eq(&hit, &trades));
        let other_day = (ticker_info, day.succ_opt().expect("next day"), false);
        assert!(lookup_hist_day(&other_day).is_none());
    }
}

#[cfg(test)]
mod trade_page_tests {
    use super::trim_cut_millisecond;

    #[test]
    fn a_full_page_gives_back_its_cut_millisecond() {
        let history: Vec<u64> = vec![1, 2, 3, 3, 3, 4, 5, 5, 6];
        let mut from = 0;
        let mut seen = Vec::new();
        loop {
            let mut page: Vec<u64> = history
                .iter()
                .copied()
                .filter(|&time| time >= from)
                .take(4)
                .collect();
            trim_cut_millisecond(&mut page, 4, |&time| time);
            let Some(&last) = page.last() else {
                break;
            };
            seen.extend(page);
            from = last + 1;
        }
        assert_eq!(seen, history);

        let mut one_instant = vec![7_u64; 4];
        trim_cut_millisecond(&mut one_instant, 4, |&time| time);
        assert_eq!(one_instant.len(), 4);
    }
}
