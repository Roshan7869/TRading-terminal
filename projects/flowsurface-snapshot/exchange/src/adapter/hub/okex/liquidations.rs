//! USDT linear swap liquidations from the `liquidation-orders` channel.
//!
//! OKX does not send every liquidation on this channel, and entries can arrive
//! late, so totals built from it are a lower bound.
//!
//! `side` is the order side: `sell` closes a long and `buy` closes a short.
//! `posSide` is not used because it reads `net` in one-way mode. `sz` counts
//! contracts, so the base quantity is `sz * ctVal` and the notional is that
//! times `bkPx`, the bankruptcy price. `ctVal` is read from the instrument list
//! itself, because `TickerInfo::contract_size` keeps powers of ten up to 1e6 only.

use super::stream::OKX_HEARTBEAT;
use super::{OkexHandle, REST_API_BASE, WS_DOMAIN};
use crate::adapter::Exchange;
use crate::adapter::hub::liquidation_feed::{
    self, IoTasks, LiquidationVenue, LiveFeed, spawn_reader,
};
use crate::adapter::ws::{WsTransport, control_message};
use crate::derivatives::{
    LiquidatedSide, Liquidation, LiquidationCoverage, LiquidationEvent, get_json,
};
use crate::serde_util::{value_as_f64, value_as_u64};
use crate::{Ticker, UnixMs};

use fastwebsockets::{Frame, Payload};
use futures::channel::mpsc;
use futures::{Stream, StreamExt};
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

const CHANNEL: &str = "liquidation-orders";
const ACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Swap instruments the feed reports on: `instId` to ticker and contract value (`ctVal`).
type Contracts = FxHashMap<String, (Ticker, f64)>;

impl OkexHandle {
    /// USDT linear swap liquidations. Starts the connection task immediately.
    pub fn liquidation_stream(&self) -> impl Stream<Item = LiquidationEvent> + Send + 'static {
        liquidation_feed::spawn(OkexLiquidations {
            handle: self.clone(),
            contracts: Arc::default(),
        })
    }
}

struct OkexLiquidations {
    handle: OkexHandle,
    /// Contracts of the last connect; the only instruments parsed.
    contracts: Arc<Contracts>,
}

impl LiquidationVenue for OkexLiquidations {
    async fn connect(&mut self) -> Result<LiveFeed, String> {
        let url = format!("{REST_API_BASE}/public/instruments?instType=SWAP");
        let instruments = get_json(&self.handle.client, &url)
            .await
            .map_err(|error| format!("OKX instrument list unavailable: {error}"))?;
        let contracts = parse_contracts(&instruments);
        if contracts.is_empty() {
            return Err("OKX has no USDT swaps with a contract size".to_string());
        }
        let covered: HashSet<Ticker> = contracts.values().map(|(ticker, _)| *ticker).collect();
        self.contracts = Arc::new(contracts);

        let url = format!("wss://{WS_DOMAIN}/ws/v5/public");
        let mut transport = WsTransport::establish(WS_DOMAIN, &url, self.handle.proxy_cfg.as_ref())
            .await
            .map_err(|error| format!("Failed to connect: {error}"))?;
        let request = json!({
            "op": "subscribe",
            "args": [{ "channel": CHANNEL, "instType": "SWAP" }],
        })
        .to_string();
        transport
            .write_frame(Frame::text(Payload::Borrowed(request.as_bytes())))
            .await
            .map_err(|error| format!("Failed subscribing: {error}"))?;

        let (frames_tx, mut frames) = mpsc::unbounded();
        let mut io = IoTasks::default();
        io.push(spawn_reader(transport, OKX_HEARTBEAT, frames_tx));

        // Wait for the ack on this connection. Data frames before it are dropped.
        let deadline = tokio::time::Instant::now() + ACK_TIMEOUT;
        loop {
            let frame = tokio::time::timeout_at(deadline, frames.next())
                .await
                .map_err(|_| "OKX did not acknowledge the liquidation subscription".to_string())?;
            match frame {
                None => return Err("OKX connection closed while subscribing".to_string()),
                Some(Err(reason)) => return Err(reason),
                Some(Ok(payload)) => {
                    let Some(message) = control_message(&payload) else {
                        continue;
                    };
                    if let Some(reply) = subscribe_reply(&message) {
                        reply?;
                        break;
                    }
                }
            }
        }

        Ok(LiveFeed {
            frames,
            coverage: LiquidationCoverage::Only(Arc::new(covered)),
            io,
        })
    }

    fn parse(&self, payload: &[u8]) -> Vec<Liquidation> {
        parse_liquidations(payload, &self.contracts)
    }
}

/// Live USDT linear swaps with a usable contract value. The rest is left out,
/// so it has no total rather than a wrong one.
fn parse_contracts(instruments: &Value) -> Contracts {
    let items = instruments["data"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    items
        .iter()
        .filter(|item| {
            item["state"] == "live" && item["ctType"] == "linear" && item["settleCcy"] == "USDT"
        })
        .filter_map(|item| {
            let symbol = item["instId"].as_str()?;
            if symbol.len() > Ticker::MAX_LEN as usize
                || !Exchange::OkexLinear.is_symbol_supported(symbol, true)
            {
                return None;
            }
            let positive =
                |key: &str| value_as_f64(&item[key]).filter(|v| v.is_finite() && *v > 0.0);
            let size = positive("ctVal")? * positive("ctMult").unwrap_or(1.0);
            let ticker = Ticker::new(symbol, Exchange::OkexLinear);
            Some((symbol.to_owned(), (ticker, size)))
        })
        .collect()
}

/// `Some(Ok)` for the subscribe ack, `Some(Err)` for a refusal, `None` for other messages.
fn subscribe_reply(message: &Value) -> Option<Result<(), String>> {
    match message["event"].as_str()? {
        "subscribe" => Some(Ok(())),
        "error" => {
            let reason = message["msg"].as_str().unwrap_or("no reason given");
            Some(Err(format!(
                "OKX refused the liquidation subscription: {reason}"
            )))
        }
        _ => None,
    }
}

/// Parses one frame. Acks and pongs yield nothing. Instruments outside the
/// contract map (inverse and USDC swaps) are skipped without a warning.
fn parse_liquidations(payload: &[u8], contracts: &Contracts) -> Vec<Liquidation> {
    // OKX answers the text ping with a bare "pong".
    if payload == b"pong" {
        return Vec::new();
    }

    let value: Value = match serde_json::from_slice(payload) {
        Ok(value) => value,
        Err(error) => {
            log::warn!("OKX liquidation message is not JSON, skipped: {error}");
            return Vec::new();
        }
    };

    if let Some(event) = value["event"].as_str() {
        if event == "error" {
            log::warn!(
                "OKX liquidation feed reported an error: {}",
                String::from_utf8_lossy(payload)
            );
        }
        return Vec::new();
    }
    if value["arg"]["channel"].as_str() != Some(CHANNEL) {
        return Vec::new();
    }

    let Some(items) = value["data"].as_array() else {
        log::warn!("OKX liquidation frame has no data array, skipped");
        return Vec::new();
    };

    items
        .iter()
        .flat_map(|item| parse_instrument(item, contracts))
        .collect()
}

fn parse_instrument(item: &Value, contracts: &Contracts) -> Vec<Liquidation> {
    let Some(inst_id) = item["instId"].as_str() else {
        log::warn!("OKX liquidation item has no instId, skipped");
        return Vec::new();
    };
    let Some((ticker, contract_value)) = contracts.get(inst_id) else {
        return Vec::new();
    };
    let Some(details) = item["details"].as_array() else {
        log::warn!("OKX liquidation for {inst_id} has no details, skipped");
        return Vec::new();
    };

    details
        .iter()
        .filter_map(
            |detail| match parse_detail(detail, *ticker, *contract_value) {
                Ok(liquidation) => Some(liquidation),
                Err(reason) => {
                    log::warn!("OKX liquidation skipped: {reason}");
                    None
                }
            },
        )
        .collect()
}

fn parse_detail(
    detail: &Value,
    ticker: Ticker,
    contract_value: f64,
) -> Result<Liquidation, String> {
    let side = match detail["side"].as_str() {
        Some("sell") => LiquidatedSide::Long,
        Some("buy") => LiquidatedSide::Short,
        _ => return Err(format!("{ticker}: unknown side")),
    };

    let positive = |key: &str| value_as_f64(&detail[key]).filter(|v| v.is_finite() && *v > 0.0);
    let contracts = positive("sz").ok_or_else(|| format!("{ticker}: missing size"))?;
    let price = positive("bkPx").ok_or_else(|| format!("{ticker}: missing bankruptcy price"))?;
    let time = value_as_u64(&detail["ts"])
        .filter(|ms| *ms > 0)
        .ok_or_else(|| format!("{ticker}: missing time"))?;

    let notional_usd = contracts * contract_value * price;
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
        Ticker::new(symbol, Exchange::OkexLinear)
    }

    fn contracts() -> Contracts {
        let mut contracts = Contracts::default();
        contracts.insert(
            "IOST-USDT-SWAP".to_string(),
            (ticker("IOST-USDT-SWAP"), 1000.0),
        );
        contracts.insert("BTC-USDT-SWAP".to_string(), (ticker("BTC-USDT-SWAP"), 0.01));
        contracts
    }

    const IOST_FRAME: &[u8] = br#"{"arg":{"channel":"liquidation-orders","instType":"SWAP"},"data":[{"details":[{"bkLoss":"0","bkPx":"0.007831","ccy":"","posSide":"short","side":"buy","sz":"13","ts":"1692266434010"}],"instFamily":"IOST-USDT","instId":"IOST-USDT-SWAP","instType":"SWAP","uly":"IOST-USDT"}]}"#;

    #[test]
    fn buy_order_closes_a_short_and_contracts_convert_to_base_quantity() {
        let out = parse_liquidations(IOST_FRAME, &contracts());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].ticker, ticker("IOST-USDT-SWAP"));
        assert_eq!(out[0].side, LiquidatedSide::Short);
        assert_eq!(out[0].time, UnixMs::from(1_692_266_434_010));
        assert_eq!(out[0].price, 0.007831);
        // 13 contracts of 1000 IOST each, at 0.007831.
        assert!((out[0].notional_usd - 101.803).abs() < 1e-9);
    }

    #[test]
    fn contract_values_are_kept_exactly_and_unusable_instruments_are_left_out() {
        let swap = |id: &str, value: &str, kind: &str, settle: &str, state: &str| {
            json!({"instId": id, "ctVal": value, "ctMult": "1", "ctType": kind,
                   "settleCcy": settle, "state": state})
        };
        let contracts = parse_contracts(&json!({"code": "0", "data": [
            swap("AAA-USDT-SWAP", "10000000", "linear", "USDT", "live"),
            swap("BBB-USDT-SWAP", "0.5", "linear", "USDT", "live"),
            swap("CCC-USDT-SWAP", "", "linear", "USDT", "live"),
            swap("DDD-USDT-SWAP", "0", "linear", "USDT", "live"),
            swap("EEE-USDT-SWAP", "1", "linear", "USDT", "suspend"),
            swap("BTC-USD-SWAP", "100", "inverse", "BTC", "live"),
            swap("BTC-USDC-SWAP", "0.01", "linear", "USDC", "live"),
        ]}));
        assert_eq!(contracts.len(), 2);
        assert_eq!(contracts["AAA-USDT-SWAP"], (ticker("AAA-USDT-SWAP"), 1e7));
        assert_eq!(contracts["BBB-USDT-SWAP"], (ticker("BBB-USDT-SWAP"), 0.5));
        assert!(parse_contracts(&json!({"code": "1"})).is_empty());
    }

    #[test]
    fn sell_order_closes_a_long() {
        let frame = br#"{"arg":{"channel":"liquidation-orders","instType":"SWAP"},"data":[{"details":[{"bkPx":"60000","side":"sell","sz":"2","ts":"5"}],"instId":"BTC-USDT-SWAP","instType":"SWAP"}]}"#;
        let out = parse_liquidations(frame, &contracts());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, LiquidatedSide::Long);
        assert!((out[0].notional_usd - 1_200.0).abs() < 1e-9);
    }

    #[test]
    fn instrument_outside_the_contract_map_is_skipped() {
        let frame = br#"{"arg":{"channel":"liquidation-orders","instType":"SWAP"},"data":[{"details":[{"bkPx":"60000","side":"sell","sz":"2","ts":"5"}],"instId":"BTC-USD-SWAP","instType":"SWAP"}]}"#;
        assert!(parse_liquidations(frame, &contracts()).is_empty());
    }

    #[test]
    fn malformed_detail_is_skipped_beside_a_valid_one() {
        let frame =
            br#"{"arg":{"channel":"liquidation-orders","instType":"SWAP"},"data":[{"details":[
            {"bkPx":"2","side":"hold","sz":"1","ts":"3"},
            {"bkPx":"2","side":"buy","sz":"1","ts":"3"},
            {"bkPx":"2","side":"sell","sz":"0","ts":"3"}
        ],"instId":"IOST-USDT-SWAP","instType":"SWAP"}]}"#;
        let out = parse_liquidations(frame, &contracts());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, LiquidatedSide::Short);
        assert!((out[0].notional_usd - 2_000.0).abs() < 1e-9);
    }

    #[test]
    fn acks_pongs_and_error_events_yield_nothing() {
        let ack = br#"{"event":"subscribe","arg":{"channel":"liquidation-orders","instType":"SWAP"},"connId":"a"}"#;
        let error = br#"{"event":"error","code":"60012","msg":"Invalid request"}"#;
        assert!(parse_liquidations(ack, &contracts()).is_empty());
        assert!(parse_liquidations(error, &contracts()).is_empty());
        assert!(parse_liquidations(b"pong", &contracts()).is_empty());
    }

    #[test]
    fn subscribe_reply_reads_ack_refusal_and_ignores_data() {
        let ack = json!({"event": "subscribe", "connId": "a"});
        assert!(matches!(subscribe_reply(&ack), Some(Ok(()))));

        let refused = json!({"event": "error", "code": "60012", "msg": "Invalid request"});
        assert!(matches!(
            subscribe_reply(&refused),
            Some(Err(reason)) if reason.contains("Invalid request")
        ));

        let data = json!({"arg": {"channel": "liquidation-orders"}, "data": []});
        assert!(subscribe_reply(&data).is_none());
    }
}
