use crate::{
    AggressorSide, Event, PushFrequency, TickerInfo, Timeframe,
    adapter::{
        MarketKind, StreamKind, StreamTicksize,
        hub::{
            HeartbeatPolicy, control_message,
            venue_stream::{
                Book, Chain, DepthDiff, DiffFeed, DiffVenue, KlineFeed, RawKline, RawTrade,
                RawVolume, StreamAdapter, Subscription, TradeFeed, Venue, fields, kline_scope,
                symbol, trade_scope, unsupported,
            },
        },
    },
    depth::{DeOrder, DepthPayload},
    proxy::Proxy,
};

use super::{
    MEXC_FUTURES_WS_DOMAIN, MEXC_FUTURES_WS_PATH, MexcHandle, contract_size_for_market,
    convert_to_mexc_timeframe, raw_qty_unit_from_market_type,
};
use futures::{FutureExt, Stream, StreamExt};
use serde_json::{Value, json};
use sonic_rs::{Deserialize, JsonValueTrait};
use std::{collections::VecDeque, sync::Arc, time::Duration};

const PING_PAYLOAD: &[u8] = br#"{"method":"ping"}"#;
const MEXC_HEARTBEAT: HeartbeatPolicy = HeartbeatPolicy::periodic_text(
    PING_PAYLOAD,
    Duration::from_secs(15),
    Duration::from_secs(45),
);

#[derive(Deserialize)]
struct MexcTrade {
    #[serde(rename = "p")]
    price: f64,
    #[serde(rename = "v")]
    qty: f64,
    #[serde(rename = "T")]
    direction: u8,
    #[serde(rename = "t")]
    time: u64,
}

#[derive(Deserialize)]
struct MexcKline {
    #[serde(rename = "t")]
    time: u64,
    #[serde(rename = "o")]
    open: f64,
    #[serde(rename = "h")]
    high: f64,
    #[serde(rename = "l")]
    low: f64,
    #[serde(rename = "c")]
    close: f64,
    #[serde(rename = "q")]
    volume: f64,
    #[serde(rename = "a")]
    _amount: f64,
    interval: String,
    symbol: String,
}

/// A depth change; the time comes from the message, not its data.
#[derive(Deserialize)]
struct MexcDepth {
    version: u64,
    #[serde(skip)]
    time: u64,
    bids: Vec<DeOrder>,
    asks: Vec<DeOrder>,
}

impl DepthDiff for MexcDepth {
    /// Changes can arrive out of order, so one that does not chain yet is kept.
    const KEEPS_UNCHAINED: bool = true;

    fn chain(&self, last: u64, _applied: bool) -> Chain {
        if self.version <= last {
            Chain::Stale
        } else if last > 0 && self.version > last.saturating_add(1) {
            Chain::Gap(format!(
                "expected version {}, got {}",
                last + 1,
                self.version
            ))
        } else {
            Chain::Next
        }
    }

    fn into_depth(self) -> DepthPayload {
        DepthPayload {
            last_update_id: self.version,
            time: self.time.into(),
            bids: self.bids,
            asks: self.asks,
        }
    }

    fn sort(pending: &mut VecDeque<Self>) {
        pending
            .make_contiguous()
            .sort_unstable_by_key(|diff| diff.version);
    }
}

struct Mexc(MarketKind);

impl Venue for Mexc {
    fn heartbeat(&self) -> HeartbeatPolicy {
        MEXC_HEARTBEAT
    }

    /// MEXC answers a refused subscription on the `rs.error` channel.
    fn refusal(&self, payload: &[u8]) -> Option<String> {
        let message = control_message(payload)?;
        (message.get("channel")?.as_str() == Some("rs.error")).then(|| {
            message
                .get("data")
                .map_or_else(|| "no reason given".to_owned(), ToString::to_string)
        })
    }

    fn trades(&self, payload: &[u8], emit: &mut dyn FnMut(&str, RawTrade)) {
        let Some([Some(channel), Some(inst), Some(data)]) =
            fields(payload, ["channel", "symbol", "data"])
        else {
            return;
        };
        if channel.as_str() != Some("push.deal") {
            return;
        }
        let (Some(inst), Ok(mut trades)) = (
            inst.as_str(),
            sonic_rs::from_str::<Vec<MexcTrade>>(data.as_raw_str()),
        ) else {
            return;
        };
        trades.sort_unstable_by_key(|trade| trade.time);
        for trade in trades {
            let side = match trade.direction {
                1 => AggressorSide::NativeBuy,
                2 => AggressorSide::NativeSell,
                _ => AggressorSide::Unknown,
            };
            emit(
                inst,
                RawTrade {
                    time: trade.time,
                    price: trade.price,
                    qty: trade.qty,
                    book_qty: None,
                    side,
                    seq: None,
                },
            );
        }
    }

    fn interval(&self, timeframe: Timeframe) -> Option<String> {
        convert_to_mexc_timeframe(timeframe, self.0).map(str::to_owned)
    }

    fn klines(
        &self,
        payload: &[u8],
        emit: &mut dyn FnMut(&str, &str, RawKline),
    ) -> Result<(), String> {
        let Some([Some(channel), Some(data)]) = fields(payload, ["channel", "data"]) else {
            return Ok(());
        };
        if channel.as_str() != Some("push.kline") {
            return Ok(());
        }
        if let Ok(kline) = sonic_rs::from_str::<MexcKline>(data.as_raw_str()) {
            emit(
                &kline.symbol,
                &kline.interval,
                RawKline {
                    time: kline.time * 1000,
                    open: kline.open,
                    high: kline.high,
                    low: kline.low,
                    close: kline.close,
                    volume: RawVolume::Total(kline.volume),
                    sent_at: None,
                    confirmed: None,
                },
            );
        }
        Ok(())
    }
}

impl DiffVenue for Mexc {
    type Diff = MexcDepth;

    fn diff(&self, payload: &[u8]) -> Option<MexcDepth> {
        let [channel, ts, data] = fields(payload, ["channel", "ts", "data"])?;
        if channel?.as_str() != Some("push.depth") {
            return None;
        }
        let time = ts.map_or(Some(0), |ts| ts.as_u64())?;
        Some(MexcDepth {
            time,
            ..sonic_rs::from_str(data?.as_raw_str()).ok()?
        })
    }
}

fn subscription(messages: Vec<Value>, proxy_cfg: Option<Proxy>) -> Subscription {
    Subscription {
        domain: MEXC_FUTURES_WS_DOMAIN,
        path: MEXC_FUTURES_WS_PATH.to_owned(),
        messages,
        proxy_cfg,
    }
}

fn trade_adapter(
    tickers: &[TickerInfo],
    market: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Mexc, TradeFeed> {
    let messages = tickers
        .iter()
        .map(|info| json!({ "method": "sub.deal", "param": { "symbol": symbol(info) } }))
        .collect();
    StreamAdapter {
        venue: Mexc(market),
        subscription: subscription(messages, proxy_cfg),
        feed: TradeFeed::new(tickers, raw_qty_unit_from_market_type(market)),
    }
}

pub fn connect_trade_stream(
    tickers: Vec<TickerInfo>,
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    let scope = trade_scope(&tickers);
    if market_type == MarketKind::Spot {
        return unsupported(scope, "MEXC spot trade WebSocket is unsupported");
    }
    trade_adapter(&tickers, market_type, proxy_cfg)
        .run(scope)
        .boxed()
}

type DepthAdapter = StreamAdapter<Mexc, DiffFeed<MexcDepth>>;

fn depth_adapter(
    handle: MexcHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> DepthAdapter {
    let market = ticker_info.market_type();
    let ticker = ticker_info.ticker;
    let messages =
        vec![json!({ "method": "sub.depth", "param": { "symbol": symbol(&ticker_info) } })];
    let fetch = move || {
        let handle = handle.clone();
        async move { handle.fetch_depth_snapshot(ticker).await }.boxed()
    };
    let book = Book::new(
        ticker_info,
        depth_aggr,
        push_freq,
        raw_qty_unit_from_market_type(market),
    );
    StreamAdapter {
        venue: Mexc(market),
        subscription: subscription(messages, proxy_cfg),
        feed: DiffFeed::new(book, Box::new(fetch)),
    }
}

pub fn connect_depth_stream(
    handle: MexcHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    if ticker_info.market_type() == MarketKind::Spot {
        return unsupported(
            Arc::from([StreamKind::Depth {
                ticker_info,
                depth_aggr,
                push_freq,
            }]),
            "MEXC spot depth WebSocket is unsupported",
        );
    }
    let adapter = depth_adapter(handle, ticker_info, depth_aggr, push_freq, proxy_cfg);
    let scope = adapter.feed.book.scope();
    adapter.run(scope).boxed()
}

fn kline_adapter(
    streams: &[(TickerInfo, Timeframe)],
    market: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Mexc, KlineFeed> {
    let venue = Mexc(market);
    let messages = streams
        .iter()
        .filter_map(|(info, timeframe)| {
            let Some(interval) = venue.interval(*timeframe) else {
                log::error!(
                    "Unsupported MEXC kline timeframe requested: {} ({})",
                    timeframe,
                    info.ticker
                );
                return None;
            };
            Some(json!({
                "method": "sub.kline",
                "param": { "symbol": symbol(info).to_uppercase(), "interval": interval },
                "gzip": false,
            }))
        })
        .collect();
    // Streams without a contract size stay subscribed but get no events.
    let feed_streams: Vec<_> = streams
        .iter()
        .copied()
        .filter(|(info, _)| contract_size_for_market(*info, market, "connect_kline_stream").is_ok())
        .collect();
    let feed = KlineFeed::new(&venue, &feed_streams, raw_qty_unit_from_market_type(market));
    StreamAdapter {
        venue,
        subscription: subscription(messages, proxy_cfg),
        feed,
    }
}

pub fn connect_kline_stream(
    streams: Vec<(TickerInfo, Timeframe)>,
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    let scope = kline_scope(&streams);
    if market_type == MarketKind::Spot {
        return unsupported(scope, "MEXC spot kline WebSocket is unsupported");
    }
    let adapter = kline_adapter(&streams, market_type, proxy_cfg);
    if adapter.subscription.messages.is_empty() {
        return unsupported(scope, "No supported MEXC kline timeframes requested");
    }
    adapter.run(scope).boxed()
}

#[cfg(test)]
mod golden;

#[cfg(test)]
mod depth_replay_tests {
    use super::*;
    use crate::adapter::hub::venue_stream::SnapshotFetch;
    use crate::{
        Ticker, UnixMs,
        adapter::{Exchange, hub::AdapterError},
    };

    #[tokio::test]
    async fn buffered_diffs_never_bridge_a_version_hole() {
        let info = TickerInfo::new(
            Ticker::new("BTC_USDT", Exchange::MexcLinear),
            0.1,
            1.0,
            Some(0.0001),
        );
        let fetch: SnapshotFetch =
            Box::new(|| futures::future::pending::<Result<DepthPayload, AdapterError>>().boxed());
        let book = Book::new(
            info,
            StreamTicksize::Client,
            PushFrequency::ServerDefault,
            raw_qty_unit_from_market_type(MarketKind::LinearPerps),
        );
        let mut feed = DiffFeed::<MexcDepth>::new(book, fetch);
        feed.pending
            .extend([9, 11, 12, 14, 15].map(|version| MexcDepth {
                version,
                time: 1,
                bids: vec![DeOrder {
                    price: 100.0,
                    qty: 1.0,
                }],
                asks: Vec::new(),
            }));

        feed.replay_onto(DepthPayload {
            last_update_id: 10,
            time: UnixMs::new(1),
            bids: Vec::new(),
            asks: Vec::new(),
        });

        assert_eq!(feed.book.cache.last_update_id, 12);
        assert_eq!(
            feed.pending
                .iter()
                .map(|diff| diff.version)
                .collect::<Vec<_>>(),
            [14, 15]
        );
    }
}

#[cfg(test)]
mod kline_routing_tests {
    use super::*;
    use crate::Ticker;
    use std::{
        pin::Pin,
        task::{Context, Poll},
    };

    #[test]
    fn spot_trade_reports_unsupported_once_without_connecting() {
        let info = TickerInfo::new(
            Ticker::new("BTC_USDT", crate::adapter::Exchange::MexcSpot),
            0.1,
            1.0,
            None,
        );
        let mut stream = connect_trade_stream(vec![info], MarketKind::Spot, None);
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(
            matches!(Pin::new(&mut stream).poll_next(&mut cx), Poll::Ready(Some(Event::Disconnected(scope, reason))) if matches!(scope.as_ref(), [StreamKind::Trades { ticker_info }] if ticker_info.ticker == info.ticker) && reason.contains("spot trade") && reason.contains("unsupported"))
        );
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Pending
        ));
    }

    #[test]
    fn spot_depth_reports_unsupported_once_without_connecting() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let handle = MexcHandle::new(reqwest::Client::new(), None).unwrap();
        let info = TickerInfo::new(
            Ticker::new("BTC_USDT", crate::adapter::Exchange::MexcSpot),
            0.1,
            1.0,
            None,
        );
        let mut stream = connect_depth_stream(
            handle,
            info,
            StreamTicksize::Client,
            PushFrequency::ServerDefault,
            None,
        );
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(
            matches!(Pin::new(&mut stream).poll_next(&mut cx), Poll::Ready(Some(Event::Disconnected(scope, reason))) if matches!(scope.as_ref(), [StreamKind::Depth { ticker_info, depth_aggr: StreamTicksize::Client, push_freq: PushFrequency::ServerDefault }] if ticker_info.ticker == info.ticker) && reason.contains("spot depth") && reason.contains("unsupported"))
        );
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Pending
        ));
    }

    #[test]
    fn spot_kline_reports_unsupported_once_without_connecting() {
        let info = TickerInfo::new(
            Ticker::new("BTC_USDT", crate::adapter::Exchange::MexcSpot),
            0.1,
            1.0,
            None,
        );
        let mut stream = connect_kline_stream(vec![(info, Timeframe::M1)], MarketKind::Spot, None);
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match Pin::new(&mut stream).poll_next(&mut cx) {
            Poll::Ready(Some(Event::Disconnected(scope, reason))) => {
                assert!(
                    matches!(scope.as_ref(), [StreamKind::Kline { ticker_info, timeframe: Timeframe::M1 }] if ticker_info.ticker == info.ticker)
                );
                assert!(reason.contains("spot") && reason.contains("unsupported"));
            }
            _ => panic!("expected an explicit unsupported disconnect"),
        }
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut cx),
            Poll::Pending
        ));
    }
}
