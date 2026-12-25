//! All linear perpetual liquidations from the `allLiquidation.{symbol}` topics.
//!
//! Bybit pushes each symbol's liquidations every 500 ms. `S` is the side of the
//! liquidated position, so `Buy` closes a long and `Sell` closes a short. That
//! is the opposite of the order side Binance reports, and it is mapped here by
//! position. `v` is the size in base coin on linear perps and `p` the
//! bankruptcy price, so the notional is `v * p`.

use super::stream::BYBIT_HEARTBEAT;
use super::{BybitHandle, WS_DOMAIN};
use crate::adapter::Exchange;
use crate::adapter::MarketKind;
use crate::adapter::hub::liquidation_feed::{
    self, IoTasks, LiquidationVenue, LiveFeed, spawn_reader,
};
use crate::adapter::ws::{WsTransport, control_message};
use crate::derivatives::{LiquidatedSide, Liquidation, LiquidationCoverage, LiquidationEvent};
use crate::serde_util::{value_as_f64, value_as_u64};
use crate::{Ticker, UnixMs};

use fastwebsockets::{Frame, Payload};
use futures::channel::mpsc;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

const TOPIC_PREFIX: &str = "allLiquidation.";
/// Topics per subscribe request.
const BATCH_SIZE: usize = 25;
/// Serialized topic list allowed per connection, below Bybit's 21,000 character `args` limit.
const MAX_ARGS_CHARS: usize = 18_000;
const ACK_TIMEOUT: Duration = Duration::from_secs(10);

impl BybitHandle {
    /// All linear perpetual liquidations. Starts the connection tasks immediately.
    pub fn liquidation_stream(&self) -> impl Stream<Item = LiquidationEvent> + Send + 'static {
        liquidation_feed::spawn(BybitLiquidations {
            handle: self.clone(),
            subscribed: Arc::default(),
        })
    }
}

struct BybitLiquidations {
    handle: BybitHandle,
    /// Tickers of the last connect that went live; the only ones parsed.
    subscribed: Arc<HashSet<Ticker>>,
}

impl LiquidationVenue for BybitLiquidations {
    async fn connect(&mut self) -> Result<LiveFeed, String> {
        let metadata = self
            .handle
            .fetch_ticker_metadata(MarketKind::LinearPerps)
            .await
            .map_err(|error| format!("Bybit ticker metadata unavailable: {error}"))?;

        let mut symbols: Vec<Ticker> = metadata.into_keys().collect();
        if symbols.is_empty() {
            return Err("Bybit returned no linear perpetuals".to_string());
        }
        symbols.sort_unstable();

        let (shared_tx, frames) = mpsc::unbounded();
        let mut io = IoTasks::default();
        let mut next_req_id = 0;
        let mut accepted = Vec::new();
        for connection in split_connections(&symbols) {
            accepted.extend(
                open_connection(
                    self.handle.proxy_cfg.as_ref(),
                    &connection,
                    &mut next_req_id,
                    &shared_tx,
                    &mut io,
                )
                .await?,
            );
        }
        if accepted.is_empty() {
            return Err("Bybit refused every liquidation subscription".to_string());
        }

        let subscribed = Arc::new(accepted.into_iter().collect::<HashSet<Ticker>>());
        self.subscribed = subscribed.clone();
        Ok(LiveFeed {
            frames,
            coverage: LiquidationCoverage::Only(subscribed),
            io,
        })
    }

    fn parse(&self, payload: &[u8]) -> Vec<Liquidation> {
        parse_liquidations(payload, &self.subscribed)
    }
}

fn topic(ticker: &Ticker) -> String {
    format!("{TOPIC_PREFIX}{}", ticker.as_str())
}

/// Splits tickers into connections whose serialized topic lists stay under `MAX_ARGS_CHARS`.
fn split_connections(tickers: &[Ticker]) -> Vec<Vec<Ticker>> {
    let mut connections = Vec::new();
    let mut current = Vec::new();
    // Serialized length of the current list, starting from "[]".
    let mut chars = 2;
    for ticker in tickers {
        let name = topic(ticker);
        let name_chars = serde_json::to_string(&name).map_or(name.len() + 2, |json| json.len());
        if !current.is_empty() && chars + 1 + name_chars > MAX_ARGS_CHARS {
            connections.push(std::mem::take(&mut current));
            chars = 2;
        }
        chars += name_chars + usize::from(!current.is_empty());
        current.push(*ticker);
    }
    if !current.is_empty() {
        connections.push(current);
    }
    connections
}

/// Opens one connection, subscribes its topics in batches and waits for the
/// acks. Returns the tickers the server accepted. The connection's frames keep
/// flowing into `shared` afterwards.
async fn open_connection(
    proxy_cfg: Option<&crate::proxy::Proxy>,
    tickers: &[Ticker],
    next_req_id: &mut u64,
    shared: &mpsc::UnboundedSender<Result<Vec<u8>, String>>,
    io: &mut IoTasks,
) -> Result<Vec<Ticker>, String> {
    let url = format!("wss://{WS_DOMAIN}/v5/public/linear");
    let mut transport = WsTransport::establish(WS_DOMAIN, &url, proxy_cfg)
        .await
        .map_err(|error| format!("Failed to connect: {error}"))?;

    let mut acks = SubscribeAcks::default();
    for batch in tickers.chunks(BATCH_SIZE) {
        *next_req_id += 1;
        let req_id = next_req_id.to_string();
        let topics: Vec<String> = batch.iter().map(topic).collect();
        let request = json!({ "op": "subscribe", "args": topics, "req_id": req_id }).to_string();
        transport
            .write_frame(Frame::text(Payload::Borrowed(request.as_bytes())))
            .await
            .map_err(|error| format!("Failed subscribing: {error}"))?;
        acks.sent(req_id, batch.to_vec());
    }

    let (reader_tx, mut reader_rx) = mpsc::unbounded();
    io.push(spawn_reader(transport, BYBIT_HEARTBEAT, reader_tx));

    let deadline = tokio::time::Instant::now() + ACK_TIMEOUT;
    while !acks.is_settled() {
        match tokio::time::timeout_at(deadline, reader_rx.next()).await {
            // Batches still unanswered are left out by `finish`.
            Err(_) => break,
            Ok(None) => return Err("Bybit connection closed while subscribing".to_string()),
            Ok(Some(Err(reason))) => return Err(reason),
            // Market frames during the handshake are dropped; only short replies are read.
            Ok(Some(Ok(payload))) => {
                if let Some(message) = control_message(&payload) {
                    acks.reply(&message);
                }
            }
        }
    }
    let accepted = acks.finish();

    let shared = shared.clone();
    io.push(tokio::spawn(async move {
        while let Some(frame) = reader_rx.next().await {
            if shared.unbounded_send(frame).is_err() {
                break;
            }
        }
    }));

    Ok(accepted)
}

/// Subscribe replies of one connection, matched to the batches that were sent.
#[derive(Debug, Default)]
struct SubscribeAcks {
    /// Batches still waiting for a reply, oldest first.
    pending: VecDeque<PendingBatch>,
    accepted: Vec<Ticker>,
}

#[derive(Debug)]
struct PendingBatch {
    req_id: String,
    tickers: Vec<Ticker>,
}

impl SubscribeAcks {
    fn sent(&mut self, req_id: String, tickers: Vec<Ticker>) {
        self.pending.push_back(PendingBatch { req_id, tickers });
    }

    fn is_settled(&self) -> bool {
        self.pending.is_empty()
    }

    /// Applies one control reply. Only subscribe replies count; pongs and
    /// replies to unknown requests are ignored.
    fn reply(&mut self, message: &Value) {
        if message["op"].as_str() != Some("subscribe") {
            return;
        }
        let index = match message["req_id"].as_str() {
            Some(req_id) => self.pending.iter().position(|batch| batch.req_id == req_id),
            // Without a req_id, replies come back in the order requests were sent.
            None => (!self.pending.is_empty()).then_some(0),
        };
        let Some(batch) = index.and_then(|index| self.pending.remove(index)) else {
            return;
        };

        if message["success"].as_bool() == Some(true) {
            self.accepted.extend(batch.tickers);
        } else {
            let reason = message["ret_msg"].as_str().unwrap_or("no reason given");
            log::warn!(
                "Bybit refused liquidation subscription for {} symbols: {reason}",
                batch.tickers.len()
            );
        }
    }

    /// Ends the handshake. Batches that never got a reply are left out.
    fn finish(self) -> Vec<Ticker> {
        for batch in &self.pending {
            log::warn!(
                "Bybit did not acknowledge liquidation subscription for {} symbols",
                batch.tickers.len()
            );
        }
        self.accepted
    }
}

/// Parses one frame. Subscribe acks and pongs carry no topic and yield nothing.
fn parse_liquidations(payload: &[u8], subscribed: &HashSet<Ticker>) -> Vec<Liquidation> {
    let value: Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(error) => {
            log::warn!("Bybit liquidation message is not JSON, skipped: {error}");
            return Vec::new();
        }
    };

    let Some(symbol) = value["topic"]
        .as_str()
        .and_then(|topic| topic.strip_prefix(TOPIC_PREFIX))
    else {
        return Vec::new();
    };
    // `Ticker::new` panics on overlong or `|` symbols, so they are checked first.
    let fits = symbol.len() <= Ticker::MAX_LEN as usize && !symbol.contains('|');
    let Some(ticker) = fits
        .then(|| Ticker::new(symbol, Exchange::BybitLinear))
        .filter(|ticker| subscribed.contains(ticker))
    else {
        return Vec::new();
    };

    let Some(items) = value["data"].as_array() else {
        log::warn!("Bybit liquidation frame for {symbol} has no data array, skipped");
        return Vec::new();
    };

    items
        .iter()
        .filter_map(|item| match parse_item(item, ticker) {
            Ok(liquidation) => Some(liquidation),
            Err(reason) => {
                log::warn!("Bybit liquidation skipped: {reason}");
                None
            }
        })
        .collect()
}

fn parse_item(item: &Value, ticker: Ticker) -> Result<Liquidation, String> {
    if item["s"].as_str() != Some(ticker.as_str()) {
        return Err(format!("{ticker}: symbol does not match its topic"));
    }

    let side = match item["S"].as_str() {
        Some("Buy") => LiquidatedSide::Long,
        Some("Sell") => LiquidatedSide::Short,
        _ => return Err(format!("{ticker}: unknown side")),
    };

    let time = value_as_u64(&item["T"])
        .filter(|ms| *ms > 0)
        .ok_or_else(|| format!("{ticker}: missing time"))?;

    let positive = |key: &str| value_as_f64(&item[key]).filter(|v| v.is_finite() && *v > 0.0);
    let size = positive("v").ok_or_else(|| format!("{ticker}: missing size"))?;
    let price = positive("p").ok_or_else(|| format!("{ticker}: missing bankruptcy price"))?;

    let notional_usd = size * price;
    if !notional_usd.is_finite() {
        return Err(format!("{ticker}: notional is not finite"));
    }

    Ok(Liquidation {
        ticker,
        time: UnixMs::from(time),
        side,
        price,
        notional_usd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticker(symbol: &str) -> Ticker {
        Ticker::new(symbol, Exchange::BybitLinear)
    }

    fn subscribed() -> HashSet<Ticker> {
        HashSet::from([ticker("ROSEUSDT"), ticker("BTCUSDT")])
    }

    const ROSE_FRAME: &[u8] = br#"{"topic":"allLiquidation.ROSEUSDT","type":"snapshot","ts":1739502303204,"data":[{"T":1739502302929,"s":"ROSEUSDT","S":"Sell","v":"20000","p":"0.04499"}]}"#;

    #[test]
    fn sell_position_is_short_with_size_times_bankruptcy_price() {
        let out = parse_liquidations(ROSE_FRAME, &subscribed());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].ticker, ticker("ROSEUSDT"));
        assert_eq!(out[0].side, LiquidatedSide::Short);
        assert_eq!(out[0].time, UnixMs::from(1_739_502_302_929));
        assert_eq!(out[0].price, 0.04499);
        assert!((out[0].notional_usd - 899.8).abs() < 1e-9);
    }

    #[test]
    fn buy_position_is_long() {
        let frame = br#"{"topic":"allLiquidation.BTCUSDT","type":"snapshot","ts":1,"data":[{"T":5,"s":"BTCUSDT","S":"Buy","v":"0.5","p":"60000"}]}"#;
        let out = parse_liquidations(frame, &subscribed());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, LiquidatedSide::Long);
        assert_eq!(out[0].notional_usd, 30_000.0);
    }

    #[test]
    fn unsubscribed_symbol_is_ignored() {
        let frame = br#"{"topic":"allLiquidation.XRPUSDT","type":"snapshot","ts":1,"data":[{"T":5,"s":"XRPUSDT","S":"Buy","v":"1","p":"1"}]}"#;
        assert!(parse_liquidations(frame, &subscribed()).is_empty());
    }

    #[test]
    fn malformed_items_are_skipped_and_valid_siblings_kept() {
        let frame = br#"{"topic":"allLiquidation.ROSEUSDT","type":"snapshot","ts":1,"data":[
            {"T":1,"s":"ROSEUSDT","S":"Hold","v":"1","p":"1"},
            {"T":2,"s":"BTCUSDT","S":"Sell","v":"1","p":"1"},
            {"T":3,"s":"ROSEUSDT","S":"Buy","v":"-4","p":"1"},
            {"T":4,"s":"ROSEUSDT","S":"Buy","v":"2","p":"3"}
        ]}"#;
        let out = parse_liquidations(frame, &subscribed());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].notional_usd, 6.0);
    }

    #[test]
    fn acks_and_pongs_yield_nothing() {
        let subscribe_ack =
            br#"{"success":true,"ret_msg":"","conn_id":"abc","req_id":"1","op":"subscribe"}"#;
        let pong = br#"{"success":true,"ret_msg":"pong","conn_id":"abc","op":"ping"}"#;
        assert!(parse_liquidations(subscribe_ack, &subscribed()).is_empty());
        assert!(parse_liquidations(pong, &subscribed()).is_empty());
    }

    #[test]
    fn non_json_yields_nothing() {
        assert!(parse_liquidations(b"not json", &subscribed()).is_empty());
    }

    #[test]
    fn overlong_and_pipe_symbols_do_not_panic() {
        let long = format!(
            r#"{{"topic":"allLiquidation.{}","data":[]}}"#,
            "A".repeat(60)
        );
        assert!(parse_liquidations(long.as_bytes(), &subscribed()).is_empty());
        let pipe = br#"{"topic":"allLiquidation.BTC|X","data":[]}"#;
        assert!(parse_liquidations(pipe, &subscribed()).is_empty());
    }

    fn ack(req_id: Option<&str>, success: bool) -> Value {
        let ret_msg = if success { "" } else { "invalid topic" };
        let mut message = json!({
            "success": success,
            "ret_msg": ret_msg,
            "op": "subscribe",
            "conn_id": "abc",
        });
        if let Some(req_id) = req_id {
            message["req_id"] = json!(req_id);
        }
        message
    }

    #[test]
    fn accepted_batches_form_the_coverage() {
        let mut acks = SubscribeAcks::default();
        acks.sent("1".to_string(), vec![ticker("ROSEUSDT")]);
        acks.sent("2".to_string(), vec![ticker("BTCUSDT")]);
        acks.reply(&ack(Some("1"), true));
        acks.reply(&ack(Some("2"), true));
        assert!(acks.is_settled());
        assert_eq!(acks.finish(), vec![ticker("ROSEUSDT"), ticker("BTCUSDT")]);
    }

    #[test]
    fn refused_batch_is_left_out() {
        let mut acks = SubscribeAcks::default();
        acks.sent("1".to_string(), vec![ticker("ROSEUSDT")]);
        acks.sent("2".to_string(), vec![ticker("BTCUSDT")]);
        acks.reply(&ack(Some("1"), false));
        acks.reply(&ack(Some("2"), true));
        assert_eq!(acks.finish(), vec![ticker("BTCUSDT")]);
    }

    #[test]
    fn replies_match_their_req_id_when_out_of_order() {
        let mut acks = SubscribeAcks::default();
        acks.sent("1".to_string(), vec![ticker("ROSEUSDT")]);
        acks.sent("2".to_string(), vec![ticker("BTCUSDT")]);
        acks.sent("3".to_string(), vec![ticker("XRPUSDT")]);
        acks.reply(&ack(Some("3"), true));
        acks.reply(&ack(Some("1"), true));
        assert!(!acks.is_settled(), "batch 2 is still waiting");
        assert_eq!(acks.finish(), vec![ticker("XRPUSDT"), ticker("ROSEUSDT")]);
    }

    #[test]
    fn replies_without_req_id_follow_send_order() {
        let mut acks = SubscribeAcks::default();
        acks.sent("1".to_string(), vec![ticker("ROSEUSDT")]);
        acks.sent("2".to_string(), vec![ticker("BTCUSDT")]);
        acks.reply(&ack(None, true));
        acks.reply(&ack(None, false));
        assert!(acks.is_settled());
        assert_eq!(acks.finish(), vec![ticker("ROSEUSDT")]);
    }

    #[test]
    fn pongs_and_unknown_req_ids_do_not_settle_a_batch() {
        let mut acks = SubscribeAcks::default();
        acks.sent("1".to_string(), vec![ticker("ROSEUSDT")]);
        acks.reply(&json!({"success": true, "ret_msg": "pong", "op": "ping"}));
        acks.reply(&ack(Some("9"), true));
        assert!(!acks.is_settled());
        acks.reply(&ack(Some("1"), true));
        assert!(acks.is_settled());
        assert_eq!(acks.finish(), vec![ticker("ROSEUSDT")]);
    }

    #[test]
    fn unanswered_batches_are_left_out_at_the_deadline() {
        let mut acks = SubscribeAcks::default();
        acks.sent("1".to_string(), vec![ticker("ROSEUSDT")]);
        acks.sent("2".to_string(), vec![ticker("BTCUSDT")]);
        acks.reply(&ack(Some("1"), true));
        assert!(!acks.is_settled());
        assert_eq!(acks.finish(), vec![ticker("ROSEUSDT")]);
    }

    #[test]
    fn connections_stay_under_the_args_limit_and_keep_every_symbol() {
        let tickers: Vec<Ticker> = (0..1000)
            .map(|i| ticker(&format!("T{i:04}{}USDT", "X".repeat(i % 7))))
            .collect();

        let connections = split_connections(&tickers);
        assert!(connections.len() > 1);

        let mut seen: Vec<Ticker> = connections.iter().flatten().copied().collect();
        seen.sort_unstable();
        let mut expected = tickers.clone();
        expected.sort_unstable();
        assert_eq!(seen, expected);

        for connection in &connections {
            let args: Vec<String> = connection.iter().map(topic).collect();
            let serialized = serde_json::to_string(&args).unwrap();
            assert!(serialized.len() <= MAX_ARGS_CHARS);
            assert!(serialized.len() < 21_000);
        }
    }
}
