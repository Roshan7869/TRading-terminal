//! Replays recorded-style messages through the stream adapters and compares
//! every event and subscription with a saved result. The saved results come
//! from the separate per-exchange code that the shared layer replaced.

use super::WsAdapter;
use crate::{Event, Ticker, TickerInfo, UnixMs, adapter::Exchange, depth::DepthPayload};
use serde_json::Value;
use std::{cell::Cell, collections::BTreeMap};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

thread_local! {
    static LOCAL_PORT: Cell<Option<u16>> = const { Cell::new(None) };
}

/// Sends test connections to a local socket instead of the exchange.
pub(in crate::adapter) fn local_url(url: &str) -> Option<String> {
    LOCAL_PORT.get().map(|port| {
        let path = url.splitn(4, '/').nth(3).unwrap_or_default();
        format!("ws://127.0.0.1:{port}/{path}")
    })
}

pub(super) fn ticker(symbol: &str, exchange: Exchange) -> TickerInfo {
    TickerInfo::new(Ticker::new(symbol, exchange), 0.1, 0.001, Some(0.01))
}

pub(super) fn snapshot(id: u64) -> DepthPayload {
    let side = |price: f64| {
        (0..3)
            .map(|i| crate::depth::DeOrder {
                price: price + f64::from(i),
                qty: f64::from(i + 1),
            })
            .collect()
    };
    DepthPayload {
        last_update_id: id,
        time: UnixMs::new(1_700_000_000_000),
        bids: side(90.0),
        asks: side(101.0),
    }
}

fn describe(events: &[Event]) -> String {
    let mut text = String::new();
    for event in events {
        let mut event = event.clone();
        if let Event::DepthReceived(_, _, _, meta)
        | Event::TradesReceived(_, _, _, meta)
        | Event::KlineReceived(_, _, meta) = &mut event
        {
            meta.arrival_time = UnixMs::ZERO;
        }
        text.push_str(&format!("  {event:?}\n"));
    }
    text
}

/// Feeds each message, then one tick, and describes what comes out.
pub(super) async fn messages<A: WsAdapter>(
    title: &str,
    adapter: &mut A,
    payloads: &[&str],
) -> String {
    let mut text = format!("# {title}\n");
    text.push_str(&describe(&adapter.on_connected().await));
    for payload in payloads {
        text.push_str(&format!("> {payload}\n"));
        if let Some(refusal) = adapter.subscription_error(payload.as_bytes()) {
            text.push_str(&format!("  refused: {refusal}\n"));
        }
        match adapter.on_text(payload.as_bytes()).await {
            Ok(events) => text.push_str(&describe(&events)),
            Err(error) => text.push_str(&format!("  error: {error}\n")),
        }
        text.push_str(&describe(&adapter.on_tick().await));
    }
    text.push_str(&describe(&adapter.on_disconnected("test").await));
    text.push_str(&format!(
        "  {:?} all={}\n",
        adapter.heartbeat_policy(),
        adapter.refusal_covers_all_streams()
    ));
    text
}

/// JSON text with sorted keys: their order depends on which crates are built
/// together (`preserve_order` in serde_json).
fn sorted(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let entries: BTreeMap<_, _> = map.iter().collect();
            let entries: Vec<_> = entries
                .into_iter()
                .map(|(key, value)| format!("\"{key}\":{}", sorted(value)))
                .collect();
            format!("{{{}}}", entries.join(","))
        }
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(sorted).collect();
            format!("[{}]", items.join(","))
        }
        _ => value.to_string(),
    }
}

/// Connects to a local socket and lists the address and the text frames sent.
pub(super) async fn subscriptions<A: WsAdapter>(title: &str, adapter: &mut A) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    LOCAL_PORT.set(Some(listener.local_addr().unwrap().port()));
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(socket.read_u8().await.unwrap());
        }
        let request = String::from_utf8(bytes).unwrap();
        let mut text = format!("  {}\n", request.lines().next().unwrap());
        socket
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
            .await
            .unwrap();
        while let Ok(_opcode) = socket.read_u8().await {
            let mut len = usize::from(socket.read_u8().await.unwrap() & 0x7f);
            if len == 126 {
                len = usize::from(socket.read_u16().await.unwrap());
            }
            let mask = socket.read_u32().await.unwrap().to_be_bytes();
            let mut body = vec![0; len];
            socket.read_exact(&mut body).await.unwrap();
            for (i, byte) in body.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
            let message = serde_json::from_slice(&body).unwrap();
            text.push_str(&format!("  {}\n", sorted(&message)));
        }
        text
    });
    let transport = adapter.connect().await;
    LOCAL_PORT.set(None);
    let error = transport.err();
    format!("# {title}\n{}  error: {error:?}\n", server.await.unwrap())
}

pub(super) fn check(venue: &str, actual: &str) {
    let path = format!("{}/tests/golden/{venue}.txt", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap();
    for (number, (expected, actual)) in expected.lines().zip(actual.lines()).enumerate() {
        assert_eq!(expected, actual, "{venue} line {}", number + 1);
    }
    assert_eq!(
        expected.lines().count(),
        actual.lines().count(),
        "{venue} length"
    );
}
