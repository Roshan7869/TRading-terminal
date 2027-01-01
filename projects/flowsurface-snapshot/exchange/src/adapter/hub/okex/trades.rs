//! Historical public trades from `GET /api/v5/market/history-trades`.
//!
//! The endpoint returns at most 100 trades a page, newest first, from the last
//! three months. `after` selects older records, by timestamp (`type=2`) or by
//! trade id (`type=1`). Backfill runs forwards in time, so a window is read
//! whole, backwards from its end, before the next window is started: a page
//! edge inside one millisecond is crossed by trade id, which neither loses nor
//! repeats trades.

use crate::{
    AggressorSide, Price, TickerInfo, Trade, UnixMs,
    unit::qty::{QtyNormalization, SizeUnit, volume_size_unit},
};

use super::{HttpHub, OkexLimiter, REST_API_BASE, raw_qty_unit_from_market_type};
use crate::adapter::hub::AdapterError;
use serde::Deserialize;

const PAGE_LIMIT: usize = 100;
/// Kept below the documented three months so a request never silently starts
/// later than asked.
const HISTORY_LIMIT_MS: u64 = 89 * 24 * 60 * 60 * 1000;
const FIRST_WINDOW_MS: u64 = 10_000;
const MAX_WINDOW_MS: u64 = 60 * 60 * 1000;
const BATCH_TARGET: usize = 1000;
/// Once a call holds some trades it returns after this many requests, so other
/// OKX requests are not kept waiting.
const REQUESTS_PER_CALL: usize = 30;
/// Pages one window may take before it is cut down and read again.
const MAX_WINDOW_PAGES: usize = 8;
/// Trades a window may hold, as predicted from its newest page, before it is cut down.
const WINDOW_TRADE_TARGET: u64 = 400;
const MIN_WINDOW_MS: u64 = 1;

#[derive(Debug, Clone, Deserialize)]
struct HistoryResponse {
    code: String,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    data: Vec<HistoryTrade>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct HistoryTrade {
    #[serde(rename = "tradeId", deserialize_with = "number_string")]
    id: u64,
    #[serde(rename = "ts", deserialize_with = "number_string")]
    time: u64,
    #[serde(rename = "px", deserialize_with = "number_string")]
    price: f64,
    #[serde(rename = "sz", deserialize_with = "number_string")]
    size: f64,
    /// Side of the taker.
    side: String,
}

fn number_string<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    OlderThanTime(u64),
    OlderThanId(u64),
}

trait Pages {
    fn page(
        &mut self,
        cursor: Cursor,
    ) -> impl std::future::Future<Output = Result<Vec<HistoryTrade>, AdapterError>> + Send;
}

struct RestPages<'a> {
    hub: &'a mut HttpHub<OkexLimiter>,
    symbol: String,
}

impl Pages for RestPages<'_> {
    async fn page(&mut self, cursor: Cursor) -> Result<Vec<HistoryTrade>, AdapterError> {
        let (kind, after) = match cursor {
            Cursor::OlderThanId(id) => (1, id),
            Cursor::OlderThanTime(time) => (2, time),
        };
        let url = format!(
            "{REST_API_BASE}/market/history-trades?instId={}&type={kind}&after={after}&limit={PAGE_LIMIT}",
            self.symbol
        );
        parse_page(self.hub.get_json(&url, 1).await?)
    }
}

fn parse_page(response: HistoryResponse) -> Result<Vec<HistoryTrade>, AdapterError> {
    if response.code != "0" {
        return Err(AdapterError::ParseError(format!(
            "OKX trade history request failed: {} ({})",
            response.msg, response.code
        )));
    }
    Ok(response.data)
}

/// All trades in `[from, end)` for some `end <= now`, oldest first. Empty only
/// if there are none up to `now`.
async fn collect<P: Pages>(
    pages: &mut P,
    from: u64,
    now: u64,
) -> Result<Vec<HistoryTrade>, AdapterError> {
    let mut trades: Vec<HistoryTrade> = Vec::new();
    let mut start = from;
    let mut width = FIRST_WINDOW_MS;
    let mut requests = 0;

    while start < now
        && trades.len() < BATCH_TARGET
        && (trades.is_empty() || requests < REQUESTS_PER_CALL)
    {
        // Ending at `now` at the latest leaves no millisecond half-read.
        let end = start.saturating_add(width).min(now);
        let mut window: Vec<HistoryTrade> = Vec::new();
        let mut cursor = Cursor::OlderThanTime(end);
        let mut oldest_seen = u64::MAX;
        let mut window_pages = 0;
        // A window that proves too dense is dropped unread and retried narrower.
        let mut cut_width = None;

        loop {
            let page = pages.page(cursor).await?;
            requests += 1;
            window_pages += 1;
            let full = page.len() >= PAGE_LIMIT;
            let Some(oldest) = page.iter().map(|t| t.id).min() else {
                break;
            };
            let oldest_time = page.iter().map(|t| t.time).min().unwrap_or(start);
            if window_pages == 1 && full && width > MIN_WINDOW_MS {
                // The newest page predicts the window's size; a full page that
                // covers little time means a busy window.
                let span = end.saturating_sub(oldest_time).max(1);
                let predicted = (page.len() as u64).saturating_mul(end - start) / span;
                if predicted > WINDOW_TRADE_TARGET {
                    let target = width.saturating_mul(WINDOW_TRADE_TARGET) / predicted;
                    cut_width = Some(target.max(MIN_WINDOW_MS));
                    break;
                }
            }
            if window_pages > MAX_WINDOW_PAGES && width > MIN_WINDOW_MS {
                cut_width = Some((width / 2).max(MIN_WINDOW_MS));
                break;
            }
            let reached_start = page.iter().any(|t| t.time < start);
            window.extend(
                page.into_iter()
                    .filter(|t| t.time >= start && t.time < end && t.id < oldest_seen),
            );
            if !full || reached_start {
                break;
            }
            if oldest >= oldest_seen {
                return Err(AdapterError::ParseError(
                    "OKX trade history paging did not advance".to_string(),
                ));
            }
            oldest_seen = oldest;
            cursor = Cursor::OlderThanId(oldest);
        }

        if let Some(next_width) = cut_width {
            width = next_width;
            continue;
        }
        window.sort_unstable_by_key(|t| (t.time, t.id));
        if window.len() < PAGE_LIMIT {
            width = (width * 2).min(MAX_WINDOW_MS);
        }
        trades.extend(window);
        start = end;
    }

    Ok(trades)
}

fn to_trade(raw: &HistoryTrade, ticker_info: TickerInfo, qty_norm: QtyNormalization) -> Trade {
    let side = if raw.side.eq_ignore_ascii_case("sell") {
        AggressorSide::NativeSell
    } else if raw.side.eq_ignore_ascii_case("buy") {
        AggressorSide::NativeBuy
    } else {
        AggressorSide::Unknown
    };
    Trade {
        time: raw.time.into(),
        is_sell: side.is_sell(),
        price: Price::from_f64(raw.price).round_to_min_tick(ticker_info.min_ticksize),
        qty: qty_norm.normalize_qty(raw.size, raw.price),
        side,
        off_book: crate::unit::Qty::ZERO,
    }
}

pub(super) async fn fetch_trades(
    hub: &mut HttpHub<OkexLimiter>,
    ticker_info: TickerInfo,
    from: UnixMs,
) -> Result<Vec<Trade>, AdapterError> {
    let now = UnixMs::now().as_u64();
    if from.as_u64() < now.saturating_sub(HISTORY_LIMIT_MS) {
        return Err(AdapterError::InvalidRequest(
            "OKX keeps public trades for three months only".to_string(),
        ));
    }

    let (symbol, market_type) = ticker_info.ticker.to_full_symbol_and_type();
    let qty_norm = QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_qty_unit_from_market_type(market_type),
    );
    let mut pages = RestPages { hub, symbol };
    let raw = collect(&mut pages, from.as_u64(), now).await?;

    Ok(raw
        .iter()
        .map(|trade| to_trade(trade, ticker_info, qty_norm))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ticker, adapter::Exchange};

    /// Serves a fixed history the way the endpoint describes: newest first,
    /// strictly older than the cursor.
    struct Fake {
        history: Vec<HistoryTrade>,
        requests: Vec<Cursor>,
    }

    impl Pages for Fake {
        async fn page(&mut self, cursor: Cursor) -> Result<Vec<HistoryTrade>, AdapterError> {
            self.requests.push(cursor);
            Ok(self
                .history
                .iter()
                .rev()
                .filter(|t| match cursor {
                    Cursor::OlderThanTime(time) => t.time < time,
                    Cursor::OlderThanId(id) => t.id < id,
                })
                .take(PAGE_LIMIT)
                .cloned()
                .collect())
        }
    }

    fn trade(id: u64, time: u64) -> HistoryTrade {
        HistoryTrade {
            id,
            time,
            price: 100.0,
            size: 1.0,
            side: "buy".to_string(),
        }
    }

    fn drain(history: Vec<HistoryTrade>, from: u64, now: u64) -> (Vec<u64>, usize) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let mut pages = Fake {
            history,
            requests: Vec::new(),
        };
        let mut cursor = from;
        let mut ids = Vec::new();
        // The same advance rule as the caller's paging loop.
        loop {
            let batch = runtime
                .block_on(collect(&mut pages, cursor, now))
                .expect("collect");
            let Some(last) = batch.last() else {
                break;
            };
            cursor = last.time + 1;
            ids.extend(batch.iter().map(|t| t.id));
        }
        (ids, pages.requests.len())
    }

    #[test]
    fn page_edges_inside_one_millisecond_lose_and_repeat_nothing() {
        // 250 trades share one millisecond, spanning three pages.
        let history: Vec<_> = (1..=1_500)
            .map(|id| {
                let time = match id {
                    1..=600 => 1_000 + id,
                    601..=850 => 5_000,
                    _ => 5_000 + id * 40,
                };
                trade(id, time)
            })
            .collect();
        let (ids, _) = drain(history, 1_000, 200_000);
        assert_eq!(ids, (1..=1_500).collect::<Vec<_>>());
    }

    #[test]
    fn range_bounds_are_respected_and_quiet_spans_are_crossed() {
        let history = vec![trade(1, 10), trade(2, 1_000), trade(3, 7_000_000)];
        let (ids, requests) = drain(history, 500, 7_000_000);
        // Before `from` and at `now` are both excluded.
        assert_eq!(ids, vec![2]);
        // Doubling windows cross two hours in about ten requests, per call.
        assert!(requests <= 25, "{requests}");
    }

    #[test]
    fn quiet_hours_then_a_busy_stretch_stay_near_the_request_bound() {
        const START: u64 = 1_000;
        let busy_from = START + 2 * 60 * 60 * 1000;
        // 20 trades a second for 600 s after two quiet hours: 12,000 trades.
        let history: Vec<_> = (1..=12_000)
            .map(|id| trade(id, busy_from + id * 50))
            .collect();
        let now = busy_from + 600_000 + 1;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let mut pages = Fake {
            history,
            requests: Vec::new(),
        };

        let mut cursor = START;
        let mut ids = Vec::new();
        loop {
            let before = pages.requests.len();
            let batch = runtime
                .block_on(collect(&mut pages, cursor, now))
                .expect("collect");
            let spent = pages.requests.len() - before;
            assert!(
                spent <= REQUESTS_PER_CALL + MAX_WINDOW_PAGES,
                "one call spent {spent} requests"
            );
            let Some(last) = batch.last() else {
                break;
            };
            cursor = last.time + 1;
            ids.extend(batch.iter().map(|t| t.id));
        }
        assert_eq!(ids, (1..=12_000).collect::<Vec<_>>());
    }

    #[test]
    fn documented_response_is_converted() {
        // Shape of the documented response; not a live capture.
        let response: HistoryResponse = serde_json::from_str(
            r#"{"code":"0","msg":"","data":[{"instId":"BTC-USDT-SWAP","side":"sell",
                "sz":"3","px":"29963.2","source":"0","tradeId":"242720720",
                "ts":"1654161646974"}]}"#,
        )
        .expect("parse");
        let raw = parse_page(response).expect("page");

        let info = TickerInfo::new(
            Ticker::new("BTC-USDT-SWAP", Exchange::OkexLinear),
            0.1,
            1.0,
            Some(0.01),
        );
        let norm = QtyNormalization::with_raw_qty_unit(
            false,
            info,
            raw_qty_unit_from_market_type(info.market_type()),
        );
        let converted = to_trade(&raw[0], info, norm);
        assert_eq!(converted.time, UnixMs::new(1_654_161_646_974));
        assert_eq!(converted.side, AggressorSide::NativeSell);
        assert_eq!(converted.price, Price::from_f64(29_963.2));
        // Three contracts of 0.01 BTC.
        assert_eq!(converted.qty.to_f64(), 0.03);

        let failed: HistoryResponse =
            serde_json::from_str(r#"{"code":"51001","msg":"Instrument ID does not exist"}"#)
                .expect("parse");
        assert!(parse_page(failed).is_err());
    }
}
