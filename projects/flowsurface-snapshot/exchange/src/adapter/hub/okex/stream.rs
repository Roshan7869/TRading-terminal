use crate::{
    AggressorSide, Event, PushFrequency, TickerInfo, Timeframe,
    adapter::{
        MarketKind, StreamTicksize,
        hub::{
            HeartbeatPolicy, control_message,
            venue_stream::{
                Book, BookFeed, BookMessage, BookVenue, Chain, KlineFeed, RawKline, RawTrade,
                RawVolume, StreamAdapter, Subscription, TradeFeed, Venue, kline_scope, symbol,
                trade_scope,
            },
        },
    },
    depth::{DeOrder, DepthPayload},
    proxy::Proxy,
    serde_util::{self, de_string_to_number},
};

use super::{WS_DOMAIN, raw_qty_unit_from_market_type, timeframe_to_okx_bar};
use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const OKX_PING_PAYLOAD: &[u8] = b"ping";
pub(super) const OKX_HEARTBEAT: HeartbeatPolicy = HeartbeatPolicy::ping_after_idle_text(
    OKX_PING_PAYLOAD,
    Duration::from_secs(20),
    Duration::from_secs(20),
);

#[derive(Deserialize)]
struct OkexTrade {
    #[serde(rename = "ts", deserialize_with = "de_string_to_number")]
    time: u64,
    #[serde(rename = "px", deserialize_with = "de_string_to_number")]
    price: f64,
    #[serde(rename = "sz", deserialize_with = "de_string_to_number")]
    qty: f64,
    side: String,
}

/// One side of a book message; a missing side is empty.
fn levels(first: &Value, side: &str) -> Option<Vec<DeOrder>> {
    first.get(side).map_or(Some(Vec::new()), |levels| {
        serde_json::from_value(levels.clone()).ok()
    })
}

struct Okex;

impl Venue for Okex {
    fn heartbeat(&self) -> HeartbeatPolicy {
        OKX_HEARTBEAT
    }

    /// OKX answers a refused subscription with `"event": "error"`.
    fn refusal(&self, payload: &[u8]) -> Option<String> {
        let message = control_message(payload)?;
        (message.get("event")?.as_str() == Some("error")).then(|| {
            message
                .get("msg")
                .and_then(|reason| reason.as_str())
                .unwrap_or("no reason given")
                .to_owned()
        })
    }

    fn trades(&self, payload: &[u8], emit: &mut dyn FnMut(&str, RawTrade)) {
        let Ok(message) = serde_json::from_slice::<Value>(payload) else {
            return;
        };
        if !matches!(message["arg"]["channel"].as_str(), Some("trades" | "trade")) {
            return;
        }
        let (Some(inst_id), Ok(trades)) = (
            message["arg"]["instId"].as_str(),
            serde_json::from_value::<Vec<OkexTrade>>(message["data"].clone()),
        ) else {
            return;
        };
        for trade in trades {
            let side = if trade.side.eq_ignore_ascii_case("sell") {
                AggressorSide::NativeSell
            } else if trade.side.eq_ignore_ascii_case("buy") {
                AggressorSide::NativeBuy
            } else {
                AggressorSide::Unknown
            };
            emit(
                inst_id,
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
        timeframe_to_okx_bar(timeframe).map(|bar| format!("candle{bar}"))
    }

    fn klines(
        &self,
        payload: &[u8],
        emit: &mut dyn FnMut(&str, &str, RawKline),
    ) -> Result<(), String> {
        let Ok(message) = serde_json::from_slice::<Value>(payload) else {
            return Ok(());
        };
        let Some(interval) = message["arg"]["channel"]
            .as_str()
            .filter(|channel| channel.starts_with("candle"))
        else {
            return Ok(());
        };
        let (Some(inst_id), Some(rows)) = (
            message["arg"]["instId"].as_str(),
            message["data"].as_array(),
        ) else {
            return Ok(());
        };
        for row in rows {
            let (Some(time), Some(open), Some(high), Some(low), Some(close)) = (
                row.get(0).and_then(serde_util::value_as_u64),
                row.get(1).and_then(serde_util::value_as_f64),
                row.get(2).and_then(serde_util::value_as_f64),
                row.get(3).and_then(serde_util::value_as_f64),
                row.get(4).and_then(serde_util::value_as_f64),
            ) else {
                continue;
            };
            let volume = row.get(5).and_then(serde_util::value_as_f64).unwrap_or(0.0);
            emit(
                inst_id,
                interval,
                RawKline {
                    time,
                    open,
                    high,
                    low,
                    close,
                    volume: RawVolume::Total(volume),
                    sent_at: None,
                    confirmed: None,
                },
            );
        }
        Ok(())
    }
}

impl BookVenue for Okex {
    fn book(&self, payload: &[u8]) -> Option<BookMessage> {
        let message: Value = serde_json::from_slice(payload).ok()?;
        let action = message.get("action")?.as_str()?;
        if message["arg"]["channel"].as_str() != Some("books") {
            return None;
        }
        let first = message.get("data")?.get(0)?;
        let seq = first.get("seqId").and_then(Value::as_u64).unwrap_or(0);
        Some(BookMessage {
            is_snapshot: action != "update" || seq == 1,
            prev: first.get("prevSeqId").and_then(Value::as_u64),
            depth: DepthPayload {
                last_update_id: seq,
                time: first
                    .get("ts")
                    .and_then(serde_util::value_as_u64)
                    .unwrap_or(0)
                    .into(),
                bids: levels(first, "bids")?,
                asks: levels(first, "asks")?,
            },
        })
    }

    fn chain(&self, seq: u64, prev: Option<u64>, last: u64) -> Chain {
        let prev = prev.unwrap_or(last);
        if seq <= last && prev < last {
            Chain::Stale
        } else if prev != last || seq < last {
            // A chained update with a lower sequence is an exchange-side
            // sequence reset, which consumers can only follow by snapshot.
            Chain::Gap(format!("previous {prev}, book at {last}, update {seq}"))
        } else {
            Chain::Next
        }
    }
}

fn subscription(topic: &str, args: Vec<Value>, proxy_cfg: Option<Proxy>) -> Subscription {
    Subscription {
        domain: WS_DOMAIN,
        path: format!("/ws/v5/{topic}"),
        messages: vec![json!({ "op": "subscribe", "args": args })],
        proxy_cfg,
    }
}

fn trade_adapter(
    tickers: &[TickerInfo],
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Okex, TradeFeed> {
    let args = tickers
        .iter()
        .map(|info| json!({ "channel": "trades", "instId": symbol(info) }))
        .collect();
    StreamAdapter {
        venue: Okex,
        subscription: subscription("public", args, proxy_cfg),
        feed: TradeFeed::new(tickers, raw_qty_unit_from_market_type(market_type)),
    }
}

pub fn connect_trade_stream(
    tickers: Vec<TickerInfo>,
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    trade_adapter(&tickers, market_type, proxy_cfg).run(trade_scope(&tickers))
}

fn depth_adapter(
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Okex, BookFeed> {
    let args = vec![json!({ "channel": "books", "instId": symbol(&ticker_info) })];
    let raw_unit = raw_qty_unit_from_market_type(ticker_info.market_type());
    StreamAdapter {
        venue: Okex,
        subscription: subscription("public", args, proxy_cfg),
        feed: BookFeed(Book::new(ticker_info, depth_aggr, push_freq, raw_unit)),
    }
}

pub fn connect_depth_stream(
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    let adapter = depth_adapter(ticker_info, depth_aggr, push_freq, proxy_cfg);
    let scope = adapter.feed.0.scope();
    adapter.run(scope)
}

fn kline_adapter(
    streams: &[(TickerInfo, Timeframe)],
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Okex, KlineFeed> {
    let args = streams
        .iter()
        .filter_map(|(info, timeframe)| {
            Some(json!({ "channel": Okex.interval(*timeframe)?, "instId": symbol(info) }))
        })
        .collect();
    StreamAdapter {
        venue: Okex,
        subscription: subscription("business", args, proxy_cfg),
        feed: KlineFeed::new(&Okex, streams, raw_qty_unit_from_market_type(market_type)),
    }
}

pub fn connect_kline_stream(
    streams: Vec<(TickerInfo, Timeframe)>,
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    kline_adapter(&streams, market_type, proxy_cfg).run(kline_scope(&streams))
}

#[cfg(test)]
mod golden;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Ticker, UpdateCoverage,
        adapter::{Exchange, hub::WsAdapter},
        unit::qty::QtyNormalization,
    };

    fn adapter() -> StreamAdapter<Okex, BookFeed> {
        let ticker_info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::OkexLinear),
            0.1,
            0.001,
            None,
        );
        let mut adapter = depth_adapter(
            ticker_info,
            StreamTicksize::Client,
            PushFrequency::ServerDefault,
            None,
        );
        adapter.feed.0.qty_norm = QtyNormalization::with_raw_qty_unit(
            false,
            ticker_info,
            raw_qty_unit_from_market_type(MarketKind::LinearPerps),
        );
        adapter
    }

    fn coverage(events: &[Event]) -> Option<UpdateCoverage> {
        events.first().map(|event| match event {
            Event::DepthReceived(_, _, _, meta) => meta.coverage,
            other => panic!("unexpected event {other:?}"),
        })
    }

    fn book(action: &str, prev: i64, seq: u64, bid_qty: &str) -> Vec<u8> {
        format!(
            r#"{{"arg":{{"channel":"books","instId":"BTC-USDT-SWAP"}},"action":"{action}","data":[{{"asks":[["100.1","2","0","1"]],"bids":[["100.0","{bid_qty}","0","1"]],"ts":"1700000000000","prevSeqId":{prev},"seqId":{seq}}}]}}"#
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn gap_forces_a_resubscription_and_late_deltas_are_dropped() {
        let mut adapter = adapter();
        let events = adapter
            .on_text(&book("snapshot", -1, 10, "1"))
            .await
            .unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Snapshot));
        // OKX sequences are chained by `prevSeqId`, not consecutive.
        let events = adapter.on_text(&book("update", 10, 15, "5")).await.unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Complete));

        let before = adapter.feed.0.cache.depth.clone();
        assert!(
            adapter
                .on_text(&book("update", 10, 15, "9"))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(adapter.feed.0.cache.depth.bids, before.bids);

        let events = adapter.on_text(&book("update", 17, 20, "7")).await.unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Gapped));
        assert!(adapter.on_text(&book("update", 20, 21, "7")).await.is_err());
    }

    #[tokio::test]
    async fn sequence_reset_is_a_gap() {
        let mut adapter = adapter();
        adapter
            .on_text(&book("snapshot", -1, 10, "1"))
            .await
            .unwrap();
        let events = adapter.on_text(&book("update", 10, 3, "5")).await.unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Gapped));
    }

    #[test]
    fn refused_subscription_is_reported() {
        assert_eq!(
            Okex.refusal(br#"{"event":"error","code":"60012","msg":"Invalid request"}"#)
                .as_deref(),
            Some("Invalid request")
        );
        assert!(Okex.refusal(br#"{"event":"subscribe","arg":{}}"#).is_none());
        assert!(Okex.refusal(b"pong").is_none());
    }
}
