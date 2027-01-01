use crate::{
    AggressorSide, Event, PushFrequency, TickMultiplier, TickerInfo, Timeframe, UnixMs,
    UpdateCoverage,
    adapter::{
        MarketKind, StreamTicksize,
        hub::{
            HeartbeatPolicy, WsAdapter, WsSession, WsTransport, control_message,
            venue_stream::{
                Book, KlineFeed, RawKline, RawTrade, RawVolume, StreamAdapter, Subscription,
                TradeFeed, Venue, fields, kline_scope, symbol, trade_scope,
            },
        },
    },
    depth::{DeOrder, DepthPayload, DepthUpdate},
    proxy::Proxy,
    serde_util::de_string_to_number,
};

use super::{HyperliquidHandle, WS_DOMAIN, raw_qty_unit_from_market_type};
use futures::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use sonic_rs::JsonValueTrait;
use std::time::Duration;

const SIG_FIG_LIMIT: i32 = 5;
const ALLOWED_MANTISSA: [i32; 3] = [1, 2, 5];
const HYPERLIQUID_PING_PAYLOAD: &[u8] = br#"{"method":"ping"}"#;
const HYPERLIQUID_HEARTBEAT: HeartbeatPolicy = HeartbeatPolicy::ping_after_idle_text(
    HYPERLIQUID_PING_PAYLOAD,
    Duration::from_secs(30),
    Duration::from_secs(30),
);

#[derive(Clone, Copy, Debug)]
struct DepthFeedConfig {
    pub n_sig_figs: Option<i32>,
    pub mantissa: Option<i32>,
}

impl DepthFeedConfig {
    fn new(n_sig_figs: Option<i32>, mantissa: Option<i32>) -> Self {
        Self {
            n_sig_figs,
            mantissa,
        }
    }

    fn full_precision() -> Self {
        Self {
            n_sig_figs: None,
            mantissa: None,
        }
    }
}

fn snap_multiplier_to_125(multiplier: u16) -> (i32, i32) {
    const SQRT2: f32 = std::f32::consts::SQRT_2;
    const SQRT10: f32 = 3.162_277_7;
    const SQRT50: f32 = 7.071_068;

    let m = (multiplier as f32).max(1.0);
    let mut kf = m.log10().floor();
    let rem = m / 10_f32.powf(kf);

    let (mantissa, bump) = if rem < SQRT2 {
        (1, false)
    } else if rem < SQRT10 {
        (2, false)
    } else if rem < SQRT50 {
        (5, false)
    } else {
        (1, true)
    };

    if bump {
        kf += 1.0;
    }

    (kf as i32, mantissa)
}

fn config_from_multiplier(price: f64, multiplier: u16) -> DepthFeedConfig {
    if price <= 0.0 {
        return DepthFeedConfig::full_precision();
    }
    if multiplier <= 1 {
        return DepthFeedConfig::full_precision();
    }

    let int_digits = if price >= 1.0 {
        (price.abs().log10().floor() as i32 + 1).max(1)
    } else {
        0
    };

    let (k, m125) = snap_multiplier_to_125(multiplier);
    let n = if int_digits > SIG_FIG_LIMIT {
        (int_digits - k).clamp(2, SIG_FIG_LIMIT)
    } else {
        (SIG_FIG_LIMIT - k).clamp(2, SIG_FIG_LIMIT)
    };

    let mantissa = if n == SIG_FIG_LIMIT && (m125 == 2 || m125 == 5) {
        Some(m125)
    } else {
        None
    };

    DepthFeedConfig::new(Some(n), mantissa)
}

#[derive(Deserialize)]
struct HyperliquidDepth {
    levels: [Vec<HyperliquidLevel>; 2],
    time: u64,
}

#[derive(Deserialize)]
struct HyperliquidLevel {
    #[serde(deserialize_with = "de_string_to_number")]
    px: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    sz: f64,
}

#[derive(Deserialize)]
struct HyperliquidTrade {
    coin: String,
    side: String,
    #[serde(deserialize_with = "de_string_to_number")]
    px: f64,
    #[serde(deserialize_with = "de_string_to_number")]
    sz: f64,
    time: u64,
}

#[derive(Deserialize)]
struct HyperliquidKline {
    #[serde(rename = "t")]
    time: u64,
    #[serde(rename = "s")]
    symbol: String,
    #[serde(rename = "i")]
    interval: String,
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
}

struct Hyperliquid;

impl Venue for Hyperliquid {
    fn heartbeat(&self) -> HeartbeatPolicy {
        HYPERLIQUID_HEARTBEAT
    }

    /// Hyperliquid answers a refused subscription on the `error` channel.
    /// A repeated subscription is reported there too, but its data keeps flowing.
    fn refusal(&self, payload: &[u8]) -> Option<String> {
        let message = control_message(payload)?;
        if message.get("channel")?.as_str() != Some("error") {
            return None;
        }
        let reason = message
            .get("data")
            .map_or_else(|| "no reason given".to_owned(), ToString::to_string);
        (!reason.contains("Already subscribed")).then_some(reason)
    }

    fn trades(&self, payload: &[u8], emit: &mut dyn FnMut(&str, RawTrade)) {
        let Some([Some(channel), Some(data)]) = fields(payload, ["channel", "data"]) else {
            return;
        };
        if channel.as_str() != Some("trades") {
            return;
        }
        let Ok(trades) = sonic_rs::from_str::<Vec<HyperliquidTrade>>(data.as_raw_str()) else {
            return;
        };
        for trade in trades {
            let side = match trade.side.as_str() {
                "A" => AggressorSide::NativeSell,
                "B" => AggressorSide::NativeBuy,
                _ => AggressorSide::Unknown,
            };
            emit(
                &trade.coin,
                RawTrade {
                    time: trade.time,
                    price: trade.px,
                    qty: trade.sz,
                    book_qty: None,
                    side,
                    seq: None,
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
        let Some([Some(channel), Some(data)]) = fields(payload, ["channel", "data"]) else {
            return Ok(());
        };
        if channel.as_str() != Some("candle") {
            return Ok(());
        }
        if let Ok(kline) = sonic_rs::from_str::<HyperliquidKline>(data.as_raw_str()) {
            emit(
                &kline.symbol,
                &kline.interval,
                RawKline {
                    time: kline.time,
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

fn subscription(messages: Vec<Value>, proxy_cfg: Option<Proxy>) -> Subscription {
    Subscription {
        domain: WS_DOMAIN,
        path: "/ws".to_owned(),
        messages,
        proxy_cfg,
    }
}

fn trade_adapter(
    tickers: &[TickerInfo],
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Hyperliquid, TradeFeed> {
    let messages = tickers
        .iter()
        .map(|info| json!({ "method": "subscribe", "subscription": { "type": "trades", "coin": symbol(info) } }))
        .collect();
    StreamAdapter {
        venue: Hyperliquid,
        subscription: subscription(messages, proxy_cfg),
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

/// Depth is not a diff stream: each message is a whole book, and the first
/// one comes from a snapshot request made before connecting.
struct DepthAdapter {
    handle: HyperliquidHandle,
    book: Book,
    user_multiplier: u16,
    pending_snapshot_emit_ms: Option<u64>,
    proxy_cfg: Option<Proxy>,
}

impl WsAdapter for DepthAdapter {
    fn heartbeat_policy(&self) -> HeartbeatPolicy {
        HYPERLIQUID_HEARTBEAT
    }

    fn subscription_error(&self, payload: &[u8]) -> Option<String> {
        Hyperliquid.refusal(payload)
    }

    async fn connect(&mut self) -> Result<WsTransport, String> {
        let snapshot = self
            .handle
            .fetch_depth_snapshot(self.book.ticker_info.ticker)
            .await
            .map_err(|e| format!("Failed to fetch depth snapshot: {e}"))?;

        let Some(best_bid_price) = snapshot.bids.first().map(|o| o.price) else {
            return Err("Depth snapshot missing bids".to_string());
        };

        let depth_cfg = config_from_multiplier(best_bid_price, self.user_multiplier);
        self.pending_snapshot_emit_ms = Some(snapshot.time.as_u64());
        self.book.apply(DepthUpdate::Snapshot(snapshot));

        let mut depth_subscription = json!({
            "method": "subscribe",
            "subscription": {
                "type": "l2Book",
                "coin": symbol(&self.book.ticker_info),
            }
        });

        if let Some(n) = depth_cfg.n_sig_figs {
            depth_subscription["subscription"]["nSigFigs"] = json!(n);
        }
        if let (Some(m), Some(5)) = (depth_cfg.mantissa, depth_cfg.n_sig_figs)
            && m != 1
            && ALLOWED_MANTISSA.contains(&m)
        {
            depth_subscription["subscription"]["mantissa"] = json!(m);
        }

        subscription(vec![depth_subscription], self.proxy_cfg.clone())
            .open()
            .await
    }

    async fn on_connected(&mut self) -> Vec<Event> {
        match self.pending_snapshot_emit_ms.take() {
            Some(ms) => {
                vec![
                    self.book
                        .event(UnixMs::from_millis(ms), ms, None, UpdateCoverage::Snapshot),
                ]
            }
            None => Vec::new(),
        }
    }

    async fn on_text(&mut self, payload: &[u8]) -> Result<Vec<Event>, String> {
        let Some([Some(channel), Some(data)]) = fields(payload, ["channel", "data"]) else {
            return Ok(Vec::new());
        };
        if channel.as_str() != Some("l2Book") {
            return Ok(Vec::new());
        }
        let Ok(depth) = sonic_rs::from_str::<HyperliquidDepth>(data.as_raw_str()) else {
            return Ok(Vec::new());
        };

        let [bids, asks] = depth.levels.map(|levels| {
            levels
                .into_iter()
                .map(|level| DeOrder {
                    price: level.px,
                    qty: level.sz,
                })
                .collect::<Vec<_>>()
        });
        let time = depth.time;
        self.book.apply(DepthUpdate::Snapshot(DepthPayload {
            last_update_id: time,
            time: time.into(),
            bids,
            asks,
        }));
        Ok(vec![self.book.event(
            UnixMs::from_millis(time),
            time,
            None,
            UpdateCoverage::Snapshot,
        )])
    }

    async fn on_disconnected(&mut self, _reason: &str) -> Vec<Event> {
        Vec::new()
    }
}

fn depth_adapter(
    handle: HyperliquidHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> DepthAdapter {
    let user_multiplier = match depth_aggr {
        StreamTicksize::ServerSide(TickMultiplier(multiplier)) => multiplier,
        StreamTicksize::Client => 1,
    };
    let raw_unit = raw_qty_unit_from_market_type(ticker_info.market_type());
    DepthAdapter {
        handle,
        book: Book::new(ticker_info, depth_aggr, push_freq, raw_unit),
        user_multiplier,
        pending_snapshot_emit_ms: None,
        proxy_cfg,
    }
}

pub fn connect_depth_stream(
    handle: HyperliquidHandle,
    ticker_info: TickerInfo,
    depth_aggr: StreamTicksize,
    push_freq: PushFrequency,
    proxy_cfg: Option<Proxy>,
) -> impl Stream<Item = Event> {
    let adapter = depth_adapter(handle, ticker_info, depth_aggr, push_freq, proxy_cfg);
    let scope = adapter.book.scope();
    WsSession::new(scope).run(adapter)
}

fn kline_adapter(
    streams: &[(TickerInfo, Timeframe)],
    market_type: MarketKind,
    proxy_cfg: Option<Proxy>,
) -> StreamAdapter<Hyperliquid, KlineFeed> {
    let messages = streams
        .iter()
        .map(|(info, timeframe)| json!({ "method": "subscribe", "subscription": { "type": "candle", "coin": symbol(info), "interval": timeframe.to_string() } }))
        .collect();
    StreamAdapter {
        venue: Hyperliquid,
        subscription: subscription(messages, proxy_cfg),
        feed: KlineFeed::new(
            &Hyperliquid,
            streams,
            raw_qty_unit_from_market_type(market_type),
        ),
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

    #[test]
    fn only_real_refusals_are_reported() {
        assert!(
            Hyperliquid
                .refusal(br#"{"channel":"error","data":"Invalid subscription"}"#)
                .is_some()
        );
        assert!(
            Hyperliquid
                .refusal(br#"{"channel":"error","data":"Already subscribed: x"}"#)
                .is_none()
        );
        assert!(
            Hyperliquid
                .refusal(br#"{"channel":"trades","data":[]}"#)
                .is_none()
        );
    }
}
