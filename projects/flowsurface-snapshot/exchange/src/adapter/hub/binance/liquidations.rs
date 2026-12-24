//! USD-M all-market liquidation feed (`!forceOrder@arr`).
//!
//! Binance publishes at most one liquidation per symbol per 1000 ms window,
//! and the largest one in that window is the one sent. Totals built from this
//! feed are therefore a lower bound on real liquidation volume.

use super::BinanceHandle;
use super::stream::{WsTrafficKind, binance_heartbeat_policy, connect_stream_socket};
use crate::adapter::Exchange;
use crate::adapter::MarketKind;
use crate::adapter::ws::{AnySender, ReconnectBackoff};
use crate::derivatives::{LiquidatedSide, Liquidation, LiquidationEvent};
use crate::serde_util::{value_as_f64, value_as_u64};
use crate::{Ticker, UnixMs};

use futures::channel::mpsc;
use futures::{Stream, StreamExt};
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::task::JoinHandle;

const FORCE_ORDER_STREAM: &str = "!forceOrder@arr";
const FORCE_ORDER_EVENT: &str = "forceOrder";
/// Bounded output queue. A full queue drops the update, as the trade adapters do.
const EVENT_CAPACITY: usize = 512;

fn is_usd_linear_symbol(symbol: &str) -> bool {
    !symbol.contains('_') && (symbol.ends_with("USDT") || symbol.ends_with("USDC"))
}

/// Parses one feed message. The payload is the combined envelope
/// `{"stream":..,"data":..}` where `data` is one event or an array of events.
/// Malformed events are logged and skipped; nothing here panics.
pub(super) fn parse_liquidations(payload: &[u8]) -> Vec<Liquidation> {
    let value: Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(error) => {
            log::warn!("Binance liquidation message is not JSON, skipped: {error}");
            return Vec::new();
        }
    };

    let data = value.get("data").unwrap_or(&value);
    let items: Vec<&Value> = match data {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };

    items
        .into_iter()
        .filter_map(|item| match parse_event(item) {
            Ok(liquidation) => liquidation,
            Err(reason) => {
                log::warn!("Binance liquidation event skipped: {reason}");
                None
            }
        })
        .collect()
}

/// `Ok(None)` means a valid event that is not a USD-linear perp (skipped
/// silently). `Err` means the event is malformed.
fn parse_event(item: &Value) -> Result<Option<Liquidation>, String> {
    let event = item["e"].as_str().ok_or("missing event type")?;
    if event != FORCE_ORDER_EVENT {
        return Ok(None);
    }

    let order = &item["o"];
    if !order.is_object() {
        return Err("missing order object".to_string());
    }

    let symbol = order["s"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or("missing symbol")?;
    if !is_usd_linear_symbol(symbol) {
        return Ok(None);
    }
    if symbol.len() > Ticker::MAX_LEN as usize || symbol.contains('|') {
        return Err(format!("symbol cannot form a ticker: {symbol}"));
    }

    // A SELL order closes a long; a BUY order closes a short.
    let side = match order["S"].as_str() {
        Some("SELL") => LiquidatedSide::Long,
        Some("BUY") => LiquidatedSide::Short,
        _ => return Err(format!("{symbol}: unknown side")),
    };

    let time = value_as_u64(&order["T"])
        .filter(|ms| *ms > 0)
        .or_else(|| value_as_u64(&item["E"]).filter(|ms| *ms > 0))
        .ok_or_else(|| format!("{symbol}: missing time"))?;

    let positive = |key: &str| value_as_f64(&order[key]).filter(|v| v.is_finite() && *v > 0.0);

    // Average fill price and cumulative filled quantity give the traded notional.
    // Without both, fall back to the order's quantity and price.
    let (price, notional_usd) = match (positive("ap"), positive("z")) {
        (Some(avg), Some(filled)) => (avg, filled * avg),
        _ => {
            let order_price = positive("p").ok_or_else(|| format!("{symbol}: missing price"))?;
            let qty = positive("q").ok_or_else(|| format!("{symbol}: missing quantity"))?;
            (order_price, qty * order_price)
        }
    };
    if !notional_usd.is_finite() {
        return Err(format!("{symbol}: notional is not finite"));
    }

    Ok(Some(Liquidation {
        ticker: Ticker::new(symbol, Exchange::BinanceLinear),
        time: UnixMs::from(time),
        side,
        price,
        notional_usd,
    }))
}

/// Sends without waiting. Returns `false` once the receiver is gone.
fn emit(out: &mut mpsc::Sender<LiquidationEvent>, event: LiquidationEvent) -> bool {
    match out.try_send(event) {
        Ok(()) => true,
        Err(error) if error.is_full() => {
            log::warn!("Liquidation feed queue full, update dropped");
            true
        }
        Err(_) => false,
    }
}

/// Connection loop: connect, read frames, reconnect with backoff. It runs
/// until the receiver is dropped or the task is aborted.
async fn run_session(
    mut out: mpsc::Sender<LiquidationEvent>,
    proxy_cfg: Option<crate::proxy::Proxy>,
) {
    let mut backoff = ReconnectBackoff::new();

    loop {
        let reason = match connect_stream_socket(
            MarketKind::LinearPerps,
            WsTrafficKind::Market,
            FORCE_ORDER_STREAM,
            proxy_cfg.as_ref(),
        )
        .await
        {
            Ok(transport) => {
                let (frame_tx, mut frame_rx) = futures::channel::mpsc::unbounded();
                let io = tokio::spawn(transport.read_frame(
                    binance_heartbeat_policy(MarketKind::LinearPerps),
                    AnySender::Unbounded(frame_tx),
                ));

                if !emit(&mut out, LiquidationEvent::Connected(UnixMs::now())) {
                    io.abort();
                    return;
                }

                let reason = loop {
                    match frame_rx.next().await {
                        // Empty payloads are pong replies, not data.
                        Some(Ok(payload)) if payload.is_empty() => continue,
                        Some(Ok(payload)) => {
                            // Any text from the server shows the feed is live. This
                            // stream has no subscription ack, so a quiet market must
                            // not keep the backoff raised.
                            backoff.record_success();

                            let liquidations = parse_liquidations(&payload);
                            if !liquidations.is_empty()
                                && !emit(&mut out, LiquidationEvent::Liquidations(liquidations))
                            {
                                io.abort();
                                return;
                            }
                        }
                        Some(Err(reason)) => break reason,
                        None => break "I/O task exited".to_string(),
                    }
                };

                io.abort();
                reason
            }
            Err(reason) => reason,
        };

        if !emit(&mut out, LiquidationEvent::Disconnected(reason)) {
            return;
        }

        tokio::time::sleep(backoff.delay()).await;
        backoff.record_failure();
    }
}

/// Liquidation stream. Dropping it aborts the connection task.
pub struct LiquidationStream {
    receiver: mpsc::Receiver<LiquidationEvent>,
    task: JoinHandle<()>,
}

impl Stream for LiquidationStream {
    type Item = LiquidationEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().receiver).poll_next(cx)
    }
}

impl Drop for LiquidationStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl BinanceHandle {
    /// All-market USD-M liquidations on `!forceOrder@arr`. Starts the
    /// connection task immediately, as the other `connect_*` methods do.
    pub fn liquidation_stream(&self) -> impl Stream<Item = LiquidationEvent> + Send + 'static {
        let (out, receiver) = mpsc::channel(EVENT_CAPACITY);
        let task = tokio::spawn(run_session(out, self.proxy_cfg.clone()));
        LiquidationStream { receiver, task }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn btc_ticker() -> Ticker {
        Ticker::new("BTCUSDT", Exchange::BinanceLinear)
    }

    #[test]
    fn liquidation_object_sell_is_long_with_avg_price_notional() {
        let payload = br#"{"stream":"!forceOrder@arr","data":{"e":"forceOrder","E":1735686000123,
            "o":{"s":"BTCUSDT","S":"SELL","o":"LIMIT","q":"3","p":"49000","ap":"50000",
            "X":"FILLED","l":"2","z":"2","T":1735686000100}}}"#;
        let out = parse_liquidations(payload);
        assert_eq!(out.len(), 1);
        let liq = out[0];
        assert_eq!(liq.ticker, btc_ticker());
        assert_eq!(liq.side, LiquidatedSide::Long);
        assert_eq!(liq.time, UnixMs::from(1_735_686_000_100));
        assert_eq!(liq.price, 50_000.0);
        assert_eq!(liq.notional_usd, 100_000.0);
    }

    #[test]
    fn liquidation_array_buy_is_short_and_each_item_parsed() {
        let payload = br#"{"stream":"!forceOrder@arr","data":[
            {"e":"forceOrder","E":1,"o":{"s":"ETHUSDC","S":"BUY","q":"10","p":"3000","ap":"3100","z":"10","T":5}},
            {"e":"forceOrder","E":2,"o":{"s":"SOLUSDT","S":"SELL","q":"1","p":"200","ap":"201","z":"1","T":6}}
        ]}"#;
        let out = parse_liquidations(payload);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].ticker,
            Ticker::new("ETHUSDC", Exchange::BinanceLinear)
        );
        assert_eq!(out[0].side, LiquidatedSide::Short);
        assert_eq!(out[0].notional_usd, 31_000.0);
        assert_eq!(out[1].side, LiquidatedSide::Long);
        assert_eq!(out[1].notional_usd, 201.0);
    }

    #[test]
    fn liquidation_zero_cumulative_fill_falls_back_to_qty_times_price() {
        let payload = br#"{"data":{"e":"forceOrder","E":1,"o":{"s":"BTCUSDT","S":"BUY",
            "q":"0.5","p":"60000","ap":"0","z":"0","T":9}}}"#;
        let out = parse_liquidations(payload);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, LiquidatedSide::Short);
        assert_eq!(out[0].price, 60_000.0);
        assert_eq!(out[0].notional_usd, 30_000.0);
    }

    #[test]
    fn liquidation_zero_avg_price_with_fills_falls_back_to_qty_times_price() {
        let payload = br#"{"data":{"e":"forceOrder","E":1,"o":{"s":"BTCUSDT","S":"SELL",
            "q":"2","p":"10000","ap":"0","z":"1","T":9}}}"#;
        let out = parse_liquidations(payload);
        assert_eq!(out[0].notional_usd, 20_000.0);
        assert_eq!(out[0].price, 10_000.0);
    }

    #[test]
    fn liquidation_missing_time_uses_event_time() {
        let payload =
            br#"{"data":{"e":"forceOrder","E":1735686000999,"o":{"s":"BTCUSDT","S":"SELL",
            "q":"1","p":"1","ap":"1","z":"1"}}}"#;
        let out = parse_liquidations(payload);
        assert_eq!(out[0].time, UnixMs::from(1_735_686_000_999));
    }

    #[test]
    fn liquidation_malformed_events_are_skipped_and_valid_siblings_kept() {
        let payload = br#"{"data":[
            {"e":"forceOrder","E":1,"o":{"s":"BTCUSDT","S":"HOLD","q":"1","p":"1","ap":"1","z":"1","T":1}},
            {"e":"forceOrder","E":1,"o":"not-an-object"},
            {"e":"forceOrder","E":1,"o":{"s":"BTCUSDT","S":"SELL","q":"-1","p":"0","ap":"0","z":"0","T":1}},
            {"e":"forceOrder","E":1,"o":{"s":"BTCUSDT","S":"SELL","q":"1","p":"NaN","ap":"0","z":"0","T":1}},
            {"e":"forceOrder","o":{"s":"BTCUSDT","S":"SELL","q":"1","p":"5","ap":"5","z":"1"}},
            {"e":"forceOrder","E":1,"o":{"s":"BTCUSDT|X","S":"SELL","q":"1","p":"5","ap":"5","z":"1","T":1}},
            {"e":"forceOrder","E":1,"o":{"s":"BTCUSDT","S":"SELL","q":"1","p":"5","ap":"5","z":"1","T":1}}
        ]}"#;
        let out = parse_liquidations(payload);
        assert_eq!(out.len(), 1, "only the last event is valid");
        assert_eq!(out[0].notional_usd, 5.0);
    }

    #[test]
    fn liquidation_non_json_and_wrong_shape_return_nothing() {
        assert!(parse_liquidations(b"not json").is_empty());
        assert!(parse_liquidations(b"{\"result\":null,\"id\":1}").is_empty());
        assert!(parse_liquidations(b"42").is_empty());
        assert!(parse_liquidations(b"").is_empty());
    }

    #[test]
    fn liquidation_skips_dated_non_usd_and_other_event_types() {
        let payload = br#"{"data":[
            {"e":"forceOrder","E":1,"o":{"s":"BTCUSDT_250328","S":"SELL","q":"1","p":"1","ap":"1","z":"1","T":1}},
            {"e":"forceOrder","E":1,"o":{"s":"ETHBTC","S":"SELL","q":"1","p":"1","ap":"1","z":"1","T":1}},
            {"e":"forceOrder","E":1,"o":{"s":"BTCBUSD","S":"SELL","q":"1","p":"1","ap":"1","z":"1","T":1}},
            {"e":"aggTrade","E":1,"o":{"s":"BTCUSDT"}}
        ]}"#;
        assert!(parse_liquidations(payload).is_empty());
    }

    #[test]
    fn liquidation_overlong_symbol_is_rejected_without_panic() {
        let symbol = format!("{}USDT", "A".repeat(200));
        let payload = format!(
            r#"{{"data":{{"e":"forceOrder","E":1,"o":{{"s":"{symbol}","S":"SELL","q":"1","p":"1","ap":"1","z":"1","T":1}}}}}}"#
        );
        assert!(parse_liquidations(payload.as_bytes()).is_empty());
    }
}
