use crate::{
    AggressorSide, Event, PushFrequency, TickerInfo, Timeframe,
    adapter::{
        MarketKind, StreamTicksize,
        hub::{
            HeartbeatPolicy,
            venue_stream::{
                Book, Chain, DepthDiff, DiffFeed, DiffVenue, KlineFeed, RawKline, RawTrade,
                RawVolume, StreamAdapter, Subscription, TradeFeed, Venue, fields, kline_scope,
                symbol, trade_scope,
            },
        },
    },
    depth::{DeOrder, DepthPayload},
    proxy::Proxy,
    serde_util::{de_opt_string_to_number, de_string_to_number},
};

use super::{BinanceHandle, raw_qty_unit_from_market_type};
use futures::{FutureExt, Stream};
use serde::Deserialize;
use sonic_rs::JsonValueTrait;
use std::time::Duration;

pub(super) fn binance_heartbeat_policy(market: MarketKind) -> HeartbeatPolicy {
    let silence_timeout = match market {
        MarketKind::Spot => Duration::from_secs(45),
        MarketKind::LinearPerps | MarketKind::InversePerps => Duration::from_secs(240),
    };

    HeartbeatPolicy::server_driven(silence_timeout)
}

fn ws_domain_from_market_type(market: MarketKind) -> &'static str {
    match market {
        MarketKind::Spot => "stream.binance.com",
        MarketKind::LinearPerps => "fstream.binance.com",
        MarketKind::InversePerps => "dstream.binance.com",
    }
}

#[derive(Clone, Copy)]
pub(super) enum WsTrafficKind {
    Public,
    Market,
}

fn ws_stream_path(market: MarketKind, traffic_kind: WsTrafficKind) -> &'static str {
    match market {
        MarketKind::Spot => "stream",
        MarketKind::LinearPerps | MarketKind::InversePerps => match traffic_kind {
            WsTrafficKind::Public => "public/stream",
            WsTrafficKind::Market => "market/stream",
        },
    }
}

pub(super) fn subscription(
    market: MarketKind,
    traffic_kind: WsTrafficKind,
    streams: &str,
    proxy_cfg: Option<Proxy>,
) -> Subscription {
    let stream_path = ws_stream_path(market, traffic_kind);
    Subscription {
        domain: ws_domain_from_market_type(market),
        path: format!("/{stream_path}?streams={streams}"),
        messages: Vec::new(),
        proxy_cfg,
    }
}

#[derive(Deserialize)]
struct BinanceKline {
    #[serde(rename = "t")]
    time: u64,
    #[serde(rename = "o", deserialize_with = "de_string_to_number")]
    open: f64,
    #[serde(rename = "h", deserialize_with = "de_string_to_number")]
    high: f64,
    #[serde(rename = "l", deserialize_with = "de_string_to_number")]
    low: f64,
    #[serde(rename = "c", deserialize_with = "de_string_to_number")]
    close: f64,
    #[serde(rename = "v", deserialize_with = "de_string_to_number")]
    volume: f64,
    #[serde(rename = "V", deserialize_with = "de_string_to_number")]
    taker_buy_volume: f64,
    #[serde(rename = "i")]
    interval: String,
}

#[derive(Deserialize)]
struct BinanceKlineWrap {
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "k")]
    kline: BinanceKline,
}

#[derive(Deserialize)]
struct BinanceTrade {
    #[serde(rename = "a", default)]
    agg_id: Option<u64>,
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

#[derive(Deserialize)]
struct BinanceDepth {
    #[serde(rename = "E")]
    event_time: u64,
    /// Futures only.
    #[serde(rename = "T")]
    transaction_time: Option<u64>,
    #[serde(rename = "U")]
    first_id: u64,
    #[serde(rename = "u")]
    final_id: u64,
    /// Futures only: the final id of the event before this one.
    #[serde(rename = "pu")]
    prev_final_id: Option<u64>,
    #[serde(rename = "b")]
    bids: Vec<DeOrder>,
    #[serde(rename = "a")]
    asks: Vec<DeOrder>,
}

impl DepthDiff for BinanceDepth {
    const KEEPS_UNCHAINED: bool = false;

    fn chain(&self, last: u64, applied: bool) -> Chain {
        let (first_id, final_id) = (self.first_id, self.final_id);
        // Update ids of futures are not consecutive between events: the first
        // event spans the snapshot id or chains onto it. One ending exactly on
        // the snapshot id is the first to process, but a later repeat is stale.
        let (is_stale, is_next) = if let Some(prev) = self.prev_final_id {
            let spans = !applied && first_id <= last && last <= final_id;
            (
                final_id < last || (applied && final_id == last),
                spans || prev == last,
            )
        } else if applied {
            (final_id <= last, first_id == last.saturating_add(1))
        } else {
            (final_id <= last, first_id <= last.saturating_add(1))
        };

        if last == 0 || is_stale {
            Chain::Stale
        } else if is_next {
            Chain::Next
        } else {
            Chain::Gap(format!(
                "first_id={first_id}, final_id={final_id}, prev_final_id={:?}, book={last}",
                self.prev_final_id
            ))
        }
    }

    fn into_depth(self) -> DepthPayload {
        DepthPayload {
            last_update_id: self.final_id,
            time: self.transaction_time.unwrap_or(self.event_time).into(),
            bids: self.bids,
            asks: self.asks,
        }
    }
}

struct Binance(MarketKind);

/// Reads the data of a message whose stream name has this type, such as
/// `aggTrade` in `btcusdt@aggTrade`.
fn parse<T: serde::de::DeserializeOwned>(payload: &[u8], kind: &str) -> Option<(String, T)> {
    let [stream, data] = fields(payload, ["stream", "data"])?;
    let stream = stream?;
    let (symbol, stream_kind) = stream.as_str()?.split_once('@')?;
    if !stream_kind.starts_with(kind) {
        return None;
    }
    let data = sonic_rs::from_str(data?.as_raw_str()).ok()?;
    Some((symbol.to_uppercase(), data))
}

impl Venue for Binance {
    const UNKNOWN_SYMBOL_IS_ERROR: bool = true;

    fn heartbeat(&self) -> HeartbeatPolicy {
        binance_heartbeat_policy(self.0)
    }

    fn trades(&self, payload: &[u8], emit: &mut dyn FnMut(&str, RawTrade)) {
        if let Some((symbol, trade)) = parse::<BinanceTrade>(payload, "aggTrade") {
            emit(
                &symbol,
                RawTrade {
                    time: trade.time,
                    price: trade.price,
                    qty: trade.qty,
                    book_qty: trade.book_qty,
                    side: if trade.is_sell {
                        AggressorSide::NativeSell
                    } else {
                        AggressorSide::NativeBuy
                    },
                    seq: trade.agg_id,
                },
            );
        }
    }

    fn interval(&self, timeframe: Timeframe) -> Option<String> {
        Some(timeframe.to_string())
    }

    fn klines(
        &self,
        payload: &[u8],
        emit: &mut dyn FnMut(&str, &str, RawKline),
    ) -> Result<(), String> {
        if let Some((_, BinanceKlineWrap { symbol, kline })) = parse(payload, "kline") {
            let buy = kline.taker_buy_volume;
            emit(
                &symbol,
                &kline.interval,
                RawKline {
                    time: kline.time,
                    open: kline.open,
                    high: kline.high,
                    low: kline.low,
                    close: kline.close,
                    volume: RawVolume::BuySell(buy, kline.volume - buy),
                    sent_at: None,
                    confirmed: None,
                },
            );
        }
        Ok(())
    }
}

impl DiffVenue for Binance {
    type Diff = BinanceDepth;

    fn diff(&self, payload: &[u8]) -> Option<BinanceDepth> {
        parse(payload, "depth").map(|(_, diff)| diff)
    }
}

fn trade_adapter(
    tickers: &[TickerInfo],
    market: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Binance, TradeFeed> {
    let streams = tickers
        .iter()
        .map(|info| format!("{}@aggTrade", symbol(info).to_lowercase()))
        .collect::<Vec<_>>()
        .join("/");
    StreamAdapter {
        venue: Binance(market),
        subscription: subscription(market, WsTrafficKind::Market, &streams, proxy_cfg),
        feed: TradeFeed::new(tickers, raw_qty_unit_from_market_type(market)),
    }
}

pub fn connect_trade_stream(
    tickers: Vec<TickerInfo>,
    market: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    trade_adapter(&tickers, market, proxy_cfg).run(trade_scope(&tickers))
}

type DepthAdapter = StreamAdapter<Binance, DiffFeed<BinanceDepth>>;

fn depth_adapter(
    handle: BinanceHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> DepthAdapter {
    let market = ticker_info.market_type();
    let stream = format!("{}@depth@100ms", symbol(&ticker_info).to_lowercase());
    let raw_unit = raw_qty_unit_from_market_type(market);
    let fetch = move || {
        let handle = handle.clone();
        async move { handle.fetch_depth_snapshot(ticker_info.ticker).await }.boxed()
    };
    StreamAdapter {
        venue: Binance(market),
        subscription: subscription(market, WsTrafficKind::Public, &stream, proxy_cfg),
        feed: DiffFeed::new(
            Book::new(ticker_info, depth_aggr, push_freq, raw_unit),
            Box::new(fetch),
        ),
    }
}

pub fn connect_depth_stream(
    handle: BinanceHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    let adapter = depth_adapter(handle, ticker_info, depth_aggr, push_freq, proxy_cfg);
    let scope = adapter.feed.book.scope();
    adapter.run(scope)
}

fn kline_adapter(
    streams: &[(TickerInfo, Timeframe)],
    market: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Binance, KlineFeed> {
    let names = streams
        .iter()
        .map(|(info, timeframe)| format!("{}@kline_{timeframe}", symbol(info).to_lowercase()))
        .collect::<Vec<_>>()
        .join("/");
    let venue = Binance(market);
    let feed = KlineFeed::new(&venue, streams, raw_qty_unit_from_market_type(market));
    StreamAdapter {
        venue,
        subscription: subscription(market, WsTrafficKind::Market, &names, proxy_cfg),
        feed,
    }
}

pub fn connect_kline_stream(
    streams: Vec<(TickerInfo, Timeframe)>,
    market: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    kline_adapter(&streams, market, proxy_cfg).run(kline_scope(&streams))
}

#[cfg(test)]
mod golden;

#[cfg(test)]
mod depth_sync_tests {
    use super::*;
    use crate::{
        Ticker, UpdateCoverage,
        adapter::{Exchange, hub::WsAdapter},
    };

    /// Event shape from the futures "local order book" guide.
    fn diff(first: u64, last: u64, prev: u64) -> BinanceDepth {
        BinanceDepth {
            event_time: 1,
            transaction_time: Some(1),
            first_id: first,
            final_id: last,
            prev_final_id: Some(prev),
            bids: Vec::new(),
            asks: Vec::new(),
        }
    }

    #[test]
    fn a_trade_keeps_the_part_that_filled_orders_shown_in_the_book() {
        let trade = |fields: &str| {
            let text = format!(
                r#"{{"stream":"btcusdt@aggTrade","data":{{"a":1,"T":1,"p":"100","q":"5"{fields},"m":true}}}}"#
            );
            let mut seen = None;
            Binance(MarketKind::LinearPerps).trades(text.as_bytes(), &mut |_, trade| {
                seen = Some((trade.qty, trade.book_qty));
            });
            seen.expect("trade")
        };
        assert_eq!(trade(r#","nq":"2""#), (5.0, Some(2.0)));
        assert_eq!(trade(r#","nq":"0""#), (5.0, Some(0.0)));
        assert_eq!(trade(""), (5.0, None));
    }

    #[test]
    fn futures_first_event_may_end_on_or_chain_onto_the_snapshot_id() {
        let run = |events: &[BinanceDepth]| {
            let (mut last, mut applied) = (100, false);
            events
                .iter()
                .map(|event| match event.chain(last, applied) {
                    Chain::Next => {
                        (last, applied) = (event.final_id, true);
                        'a'
                    }
                    Chain::Stale => 's',
                    Chain::Gap(_) => 'r',
                })
                .collect::<String>()
        };

        // Ends on the snapshot id, then chains by `pu`; a repeat is ignored.
        assert_eq!(
            run(&[
                diff(80, 90, 70),
                diff(95, 100, 90),
                diff(104, 110, 100),
                diff(104, 110, 100),
            ]),
            "saas"
        );
        assert_eq!(run(&[diff(105, 110, 100)]), "a");
        assert_eq!(run(&[diff(105, 110, 103)]), "r");
        // U = lastUpdateId + 1 alone does not prove the chain: `pu` must match.
        assert_eq!(run(&[diff(101, 110, 50)]), "r");
        assert_eq!(run(&[diff(101, 110, 100)]), "a");
        assert_eq!(run(&[diff(90, 100, 80)]), "a");
    }

    #[test]
    fn trade_adapter_resets_seq_on_reconnect_and_errors_on_conflict() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("rt");
        rt.block_on(async {
            let ticker = Ticker::new("BTCUSDT", Exchange::BinanceLinear);
            let info = TickerInfo::new(ticker, 0.1, 0.001, None);
            let mut adapter = trade_adapter(&[info], MarketKind::LinearPerps, None);

            let trade_json = |agg_id: u64, price: &str| {
                format!(
                    r#"{{"stream":"btcusdt@aggTrade","data":{{"a":{agg_id},"T":1000,"p":"{price}","q":"1.0","m":false}}}}"#
                )
            };

            assert!(adapter.on_connected().await.is_empty());
            adapter
                .on_text(trade_json(100, "50000.0").as_bytes())
                .await
                .expect("first trade");
            let events = adapter.on_tick().await;
            assert_eq!(events.len(), 1);
            let Event::TradesReceived(_, _, _, meta) = &events[0] else {
                panic!("expected trades");
            };
            assert_eq!(meta.coverage, UpdateCoverage::Complete);

            // Reconnect clears last_seq and marks next batch Gapped.
            assert!(adapter.on_connected().await.is_empty());
            adapter
                .on_text(trade_json(1, "50000.0").as_bytes())
                .await
                .expect("trade after reconnect");
            let events = adapter.on_tick().await;
            assert_eq!(events.len(), 1);
            let Event::TradesReceived(_, _, trades, meta) = &events[0] else {
                panic!("expected trades");
            };
            assert_eq!(trades.len(), 1);
            assert_eq!(meta.coverage, UpdateCoverage::Gapped);

            // Duplicate seq with conflicting price errors to trigger resync.
            let err = adapter
                .on_text(trade_json(1, "50100.0").as_bytes())
                .await
                .expect_err("conflict must return Err");
            assert!(err.contains("mismatch"), "unexpected error: {err}");
        });
    }
}
