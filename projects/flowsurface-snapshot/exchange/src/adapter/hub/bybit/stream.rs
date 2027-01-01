use crate::{
    AggressorSide, Event, PushFrequency, TickerInfo, Timeframe, UnixMs,
    adapter::{
        MarketKind, StreamTicksize,
        hub::{
            HeartbeatPolicy, control_message,
            venue_stream::{
                Book, BookFeed, BookMessage, BookVenue, Chain, KlineFeed, RawKline, RawTrade,
                RawVolume, StreamAdapter, Subscription, TradeFeed, Venue, fields, kline_scope,
                symbol, trade_scope,
            },
        },
    },
    depth::{DeOrder, DepthPayload},
    proxy::Proxy,
    serde_util::de_string_to_number,
};

use super::{WS_DOMAIN, raw_qty_unit_from_market_type};
use futures::Stream;
use serde_json::json;
use sonic_rs::{Deserialize, JsonValueTrait};
use std::time::Duration;

const BYBIT_PING_PAYLOAD: &[u8] = br#"{"op":"ping"}"#;
pub(super) const BYBIT_HEARTBEAT: HeartbeatPolicy = HeartbeatPolicy::periodic_text(
    BYBIT_PING_PAYLOAD,
    Duration::from_secs(20),
    Duration::from_secs(60),
);

#[derive(Deserialize)]
struct BybitDepth {
    #[serde(rename = "u")]
    update_id: u64,
    #[serde(rename = "b")]
    bids: Vec<DeOrder>,
    #[serde(rename = "a")]
    asks: Vec<DeOrder>,
}

#[derive(Deserialize)]
struct BybitTrade {
    #[serde(rename = "T")]
    time: u64,
    #[serde(rename = "p", deserialize_with = "de_string_to_number")]
    price: f64,
    #[serde(rename = "v", deserialize_with = "de_string_to_number")]
    qty: f64,
    #[serde(rename = "S")]
    side: String,
}

#[derive(Deserialize)]
struct BybitKline {
    #[serde(rename = "start")]
    time: u64,
    #[serde(deserialize_with = "de_string_to_number")]
    open: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    high: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    low: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    close: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    volume: f64,
    interval: String,
    #[serde(default)]
    confirm: Option<bool>,
}

struct Bybit;

impl Venue for Bybit {
    const REFUSAL_COVERS_ALL_STREAMS: bool = true;

    fn heartbeat(&self) -> HeartbeatPolicy {
        BYBIT_HEARTBEAT
    }

    /// Bybit answers a refused subscription with `"success": false`.
    fn refusal(&self, payload: &[u8]) -> Option<String> {
        let message = control_message(payload)?;
        (message.get("success")?.as_bool() == Some(false)).then(|| {
            message
                .get("ret_msg")
                .and_then(|reason| reason.as_str())
                .unwrap_or("no reason given")
                .to_owned()
        })
    }

    fn trades(&self, payload: &[u8], emit: &mut dyn FnMut(&str, RawTrade)) {
        let Some([Some(topic), Some(data)]) = fields(payload, ["topic", "data"]) else {
            return;
        };
        let Some(symbol) = topic.as_str().and_then(|t| t.strip_prefix("publicTrade.")) else {
            return;
        };
        let trades = sonic_rs::from_str::<Vec<BybitTrade>>(data.as_raw_str()).unwrap_or_default();
        for trade in trades {
            let side = match trade.side.as_str() {
                "Sell" | "sell" | "SELL" => AggressorSide::NativeSell,
                "Buy" | "buy" | "BUY" => AggressorSide::NativeBuy,
                _ => AggressorSide::Unknown,
            };
            emit(
                symbol,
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
        Some(match timeframe {
            Timeframe::D1 => "D".to_owned(),
            _ => timeframe.to_minutes().to_string(),
        })
    }

    fn klines(
        &self,
        payload: &[u8],
        emit: &mut dyn FnMut(&str, &str, RawKline),
    ) -> Result<(), String> {
        let Some([Some(topic), ts, Some(data)]) = fields(payload, ["topic", "ts", "data"]) else {
            return Ok(());
        };
        let Some((_, symbol)) = topic
            .as_str()
            .and_then(|t| t.strip_prefix("kline."))
            .and_then(|t| t.rsplit_once('.'))
        else {
            return Ok(());
        };
        let Ok(klines) = sonic_rs::from_str::<Vec<BybitKline>>(data.as_raw_str()) else {
            return Ok(());
        };
        // `ts` is when Bybit made the message, distinct from the candle start
        // and from the per-candle timestamp of the last matched trade.
        let sent_at = ts
            .as_u64()
            .ok_or_else(|| "Invalid Bybit kline timestamp".to_owned())?;
        for kline in klines {
            emit(
                symbol,
                &kline.interval,
                RawKline {
                    time: kline.time,
                    open: kline.open,
                    high: kline.high,
                    low: kline.low,
                    close: kline.close,
                    volume: RawVolume::Total(kline.volume),
                    sent_at: Some(sent_at),
                    confirmed: kline.confirm,
                },
            );
        }
        Ok(())
    }
}

impl BookVenue for Bybit {
    fn book(&self, payload: &[u8]) -> Option<BookMessage> {
        let [topic, kind, time, data] = fields(payload, ["topic", "type", "cts", "data"])?;
        if !topic?.as_str()?.starts_with("orderbook.") {
            return None;
        }
        let depth: BybitDepth = sonic_rs::from_str(data?.as_raw_str()).ok()?;
        let kind = kind?;
        let kind = kind.as_str()?;
        // Update id 1 is a book restarted after a service restart.
        let is_snapshot = kind == "snapshot" || depth.update_id == 1;
        if !is_snapshot && kind != "delta" {
            return None;
        }
        Some(BookMessage {
            is_snapshot,
            prev: None,
            depth: DepthPayload {
                last_update_id: depth.update_id,
                time: UnixMs::new(time?.as_u64()?),
                bids: depth.bids,
                asks: depth.asks,
            },
        })
    }

    fn chain(&self, seq: u64, _prev: Option<u64>, last: u64) -> Chain {
        if seq <= last {
            Chain::Stale
        } else if last > 0 && seq > last.saturating_add(1) {
            Chain::Gap(format!("expected update {}, got {seq}", last + 1))
        } else {
            Chain::Next
        }
    }
}

fn subscription(
    market_type: MarketKind,
    topics: Vec<String>,
    proxy_cfg: Option<Proxy>,
) -> Subscription {
    let category = match market_type {
        MarketKind::Spot => "spot",
        MarketKind::LinearPerps => "linear",
        MarketKind::InversePerps => "inverse",
    };
    Subscription {
        domain: WS_DOMAIN,
        path: format!("/v5/public/{category}"),
        messages: vec![json!({ "op": "subscribe", "args": topics })],
        proxy_cfg,
    }
}

fn trade_adapter(
    tickers: &[TickerInfo],
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Bybit, TradeFeed> {
    let topics = tickers
        .iter()
        .map(|info| format!("publicTrade.{}", symbol(info)))
        .collect();
    StreamAdapter {
        venue: Bybit,
        subscription: subscription(market_type, topics, proxy_cfg),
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
) -> StreamAdapter<Bybit, BookFeed> {
    let market_type = ticker_info.market_type();
    let depth_level = match push_freq {
        PushFrequency::Custom(Timeframe::MS300) => "1000",
        _ => "200",
    };
    let topic = format!("orderbook.{depth_level}.{}", symbol(&ticker_info));
    let raw_unit = raw_qty_unit_from_market_type(market_type);
    StreamAdapter {
        venue: Bybit,
        subscription: subscription(market_type, vec![topic], proxy_cfg),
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
) -> StreamAdapter<Bybit, KlineFeed> {
    let topics = streams
        .iter()
        .filter_map(|(info, tf)| Some(format!("kline.{}.{}", Bybit.interval(*tf)?, symbol(info))))
        .collect();
    let raw_unit = raw_qty_unit_from_market_type(market_type);
    StreamAdapter {
        venue: Bybit,
        subscription: subscription(market_type, topics, proxy_cfg),
        feed: KlineFeed::new(&Bybit, streams, raw_unit),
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

    fn ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BybitLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn adapter() -> StreamAdapter<Bybit, BookFeed> {
        let freq = PushFrequency::ServerDefault;
        let mut adapter = depth_adapter(ticker(), StreamTicksize::Client, freq, None);
        adapter.feed.0.qty_norm = QtyNormalization::with_raw_qty_unit(
            false,
            ticker(),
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

    fn book(kind: &str, update_id: u64, bid_qty: &str) -> Vec<u8> {
        format!(
            r#"{{"topic":"orderbook.200.BTCUSDT","type":"{kind}","ts":1700000000000,"data":{{"s":"BTCUSDT","b":[["100.0","{bid_qty}"]],"a":[["100.1","2"]],"u":{update_id},"seq":{update_id}}},"cts":1700000000000}}"#
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn gap_forces_a_resubscription_and_late_deltas_are_dropped() {
        let mut adapter = adapter();
        let events = adapter.on_text(&book("snapshot", 10, "1")).await.unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Snapshot));
        let events = adapter.on_text(&book("delta", 11, "5")).await.unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Complete));

        // A repeated delta must not restore an older size.
        assert!(
            adapter
                .on_text(&book("delta", 11, "9"))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            adapter
                .feed
                .0
                .cache
                .depth
                .bids
                .last_key_value()
                .map(|(_, qty)| qty.to_f64()),
            Some(5.0)
        );

        let events = adapter.on_text(&book("delta", 13, "7")).await.unwrap();
        assert_eq!(coverage(&events), Some(UpdateCoverage::Gapped));
        assert!(adapter.on_text(&book("delta", 14, "7")).await.is_err());
    }

    #[tokio::test]
    async fn kline_keeps_message_time_and_confirmation() {
        let mut adapter =
            kline_adapter(&[(ticker(), Timeframe::M1)], MarketKind::LinearPerps, None);
        for (confirm, expected) in [("true", Some(true)), ("false", Some(false)), ("null", None)] {
            let frame = format!(
                r#"{{"topic":"kline.1.BTCUSDT","ts":1700000001234,"data":[{{"start":1700000000000,"timestamp":1700000001111,"interval":"1","open":"100","high":"101","low":"99","close":"100","volume":"2","confirm":{confirm}}}]}}"#
            );
            let events = adapter.on_text(frame.as_bytes()).await.unwrap();
            let [Event::KlineReceived(_, kline, meta)] = events.as_slice() else {
                panic!("expected a kline event");
            };
            assert_eq!(kline.time, UnixMs::new(1700000000000));
            assert_eq!(meta.exchange_time, UnixMs::new(1700000001234));
            assert_eq!(meta.kline_confirmed, expected);
            assert_eq!(meta.source_sequence, None);
        }
        let missing_ts = br#"{"topic":"kline.1.BTCUSDT","data":[{"start":1700000000000,"interval":"1","open":"100","high":"101","low":"99","close":"100","volume":"2","confirm":true}]}"#;
        assert!(adapter.on_text(missing_ts).await.is_err());
    }

    #[test]
    fn refused_subscription_is_reported() {
        assert_eq!(
            Bybit.refusal(
                br#"{"success":false,"ret_msg":"Invalid symbol","conn_id":"x","op":"subscribe"}"#
            )
            .as_deref(),
            Some("Invalid symbol")
        );
        assert!(
            Bybit
                .refusal(br#"{"success":true,"ret_msg":"subscribe","op":"subscribe"}"#)
                .is_none()
        );
        assert!(Bybit.refusal(&book("delta", 1, "1")).is_none());
    }
}
