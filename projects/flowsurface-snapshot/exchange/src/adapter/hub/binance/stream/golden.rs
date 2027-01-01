use super::*;
use crate::adapter::hub::WsAdapter;
use crate::{
    Timeframe,
    adapter::{Exchange, hub::golden},
};
use crate::{UnixMs, adapter::hub::venue_stream::SyncState};
use tokio::sync::oneshot;

fn answer(adapter: &mut DepthAdapter, id: u64) {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(Ok(golden::snapshot(id)));
    adapter.feed.state = SyncState::WaitingSnapshot(rx);
}

#[tokio::test]
async fn streams_match_the_saved_result() {
    let mut text = String::new();
    for (market, exchange) in [
        (MarketKind::Spot, Exchange::BinanceSpot),
        (MarketKind::LinearPerps, Exchange::BinanceLinear),
        (MarketKind::InversePerps, Exchange::BinanceInverse),
    ] {
        let a = golden::ticker("BTCUSDT", exchange);
        let b = golden::ticker("ETHUSDT", exchange);
        let handle = BinanceHandle::new(reqwest::Client::new(), None).unwrap();
        let freq = PushFrequency::ServerDefault;
        let depth = || depth_adapter(handle.clone(), a, StreamTicksize::Client, freq, None);
        let trade = || trade_adapter(&[a, b], market, None);
        let kline = || kline_adapter(&[(a, Timeframe::M5), (b, Timeframe::H4)], market, None);
        let diff = |id: u64| {
            let (first, prev) = (id * 10 - 9, (id - 1) * 10);
            let last = id * 10;
            format!(
                r#"{{"stream":"btcusdt@depth@100ms","data":{{"e":"depthUpdate","E":17000000000{id},"T":17000000000{id},"s":"BTCUSDT","U":{first},"u":{last},"pu":{prev},"b":[["90.0","0"]],"a":[["101.0","{id}"]]}}}}"#
            )
        };

        text += &golden::subscriptions("trade", &mut trade()).await;
        text += &golden::subscriptions("depth", &mut depth()).await;
        text += &golden::subscriptions("kline", &mut kline()).await;
        text += &golden::messages("trade", &mut trade(), &[
            r#"{"stream":"btcusdt@aggTrade","data":{"a":100,"T":1700000000050,"p":"100.04","q":"0.5","m":false}}"#,
            r#"{"stream":"ethusdt@aggTrade","data":{"a":7,"T":1700000000050,"p":"10.16","q":"2","m":true}}"#,
            r#"{"stream":"btcusdt@aggTrade","data":{"a":102,"T":1700000000052,"p":"100.1","q":"0.5","m":false}}"#,
            r#"{"stream":"btcusdt@aggTrade","data":{"a":102,"T":1700000000052,"p":"100.9","q":"0.5","m":false}}"#,
            r#"{"stream":"xrpusdt@aggTrade","data":{"a":1,"T":1700000000050,"p":"1","q":"0.5","m":false}}"#,
        ]).await;
        text += &golden::messages("kline", &mut kline(), &[
            r#"{"stream":"btcusdt@kline_5m","data":{"s":"BTCUSDT","k":{"t":1699999800000,"o":"100","h":"102","l":"99","c":"101.06","v":"12.5","V":"4.5","i":"5m"}}}"#,
            r#"{"stream":"btcusdt@kline_1m","data":{"s":"BTCUSDT","k":{"t":1699999800000,"o":"100","h":"102","l":"99","c":"101.06","v":"12.5","V":"4.5","i":"1m"}}}"#,
            r#"{"stream":"xrpusdt@kline_5m","data":{"s":"XRPUSDT","k":{"t":1699999800000,"o":"100","h":"102","l":"99","c":"101.06","v":"12.5","V":"4.5","i":"5m"}}}"#,
        ]).await;

        let mut adapter = depth();
        adapter.feed.begin_resync();
        for (answered, id) in [
            (None, 10),
            (None, 11),
            (None, 12),
            (Some(105), 13),
            (None, 13),
            (None, 14),
            (None, 17),
            (None, 18),
            (Some(155), 19),
            (None, 20),
            (Some(195), 21),
            (None, 22),
        ] {
            if let Some(id) = answered {
                answer(&mut adapter, id);
            }
            let events = adapter.on_text(diff(id).as_bytes()).await;
            let mut events = events.unwrap();
            for event in &mut events {
                if let Event::DepthReceived(_, _, _, meta) = event {
                    meta.arrival_time = UnixMs::ZERO;
                }
            }
            let machine = &adapter.feed;
            let waiting = matches!(machine.state, SyncState::WaitingSnapshot(_));
            let pending = machine.pending.len();
            text +=
                &format!("> {answered:?} {id}: waiting={waiting} pending={pending} {events:?}\n");
        }
    }
    golden::check("binance", &text);
}
