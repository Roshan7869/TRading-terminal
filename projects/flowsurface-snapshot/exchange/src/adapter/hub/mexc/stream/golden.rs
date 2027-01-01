use super::*;
use crate::adapter::hub::WsAdapter;
use crate::adapter::{Exchange, hub::golden};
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
        (MarketKind::LinearPerps, Exchange::MexcLinear),
        (MarketKind::InversePerps, Exchange::MexcInverse),
    ] {
        let a = golden::ticker("BTC_USDT", exchange);
        let b = golden::ticker("ETH_USDT", exchange);
        let handle = MexcHandle::new(reqwest::Client::new(), None).unwrap();
        let freq = PushFrequency::ServerDefault;
        let depth = || depth_adapter(handle.clone(), a, StreamTicksize::Client, freq, None);
        let trade = || trade_adapter(&[a, b], market, None);
        let kline = || kline_adapter(&[(a, Timeframe::M5), (b, Timeframe::H4)], market, None);
        let diff = |version: u64| {
            format!(
                r#"{{"channel":"push.depth","data":{{"asks":[[101.0,{version},1]],"bids":[[90.0,0,0]],"version":{version}}},"symbol":"BTC_USDT","ts":1700000000{version}}}"#
            )
        };

        text += &golden::subscriptions("trade", &mut trade()).await;
        text += &golden::subscriptions("depth", &mut depth()).await;
        text += &golden::subscriptions("kline", &mut kline()).await;
        text += &golden::messages("trade", &mut trade(), &[
            r#"{"channel":"rs.error","data":"bad symbol","ts":1}"#,
            r#"{"symbol":"BTC_USDT","data":[{"p":100.16,"v":3,"T":2,"O":3,"M":1,"t":1700000000051},{"p":100.04,"v":1,"T":1,"O":3,"M":1,"t":1700000000050},{"p":100.1,"v":1,"T":7,"O":3,"M":1,"t":1700000000052}],"channel":"push.deal","ts":1700000000060}"#,
            r#"{"symbol":"XRP_USDT","data":[{"p":1,"v":3,"T":2,"O":3,"M":1,"t":1700000000051}],"channel":"push.deal","ts":1700000000060}"#,
            r#"{"channel":"pong","data":1700000000000,"ts":1}"#,
        ]).await;
        text += &golden::messages("kline", &mut kline(), &[
            r#"{"channel":"push.kline","data":{"a":1,"c":101.06,"h":102,"interval":"Min5","l":99,"o":100,"q":12,"symbol":"BTC_USDT","t":1699999800},"symbol":"BTC_USDT","ts":1}"#,
            r#"{"channel":"push.kline","data":{"a":1,"c":101.06,"h":102,"interval":"Min7","l":99,"o":100,"q":12,"symbol":"BTC_USDT","t":1699999800},"symbol":"BTC_USDT","ts":1}"#,
        ]).await;

        let mut adapter = depth();
        adapter.feed.begin_resync();
        for (answered, version) in [
            (None, 101),
            (None, 99),
            (None, 102),
            (Some(100), 103),
            (None, 103),
            (None, 104),
            (None, 107),
            (None, 108),
            (Some(105), 109),
            (Some(106), 110),
            (None, 111),
        ] {
            if let Some(id) = answered {
                answer(&mut adapter, id);
            }
            let events = adapter.on_text(diff(version).as_bytes()).await;
            let mut events = events.unwrap();
            for event in &mut events {
                if let Event::DepthReceived(_, _, _, meta) = event {
                    meta.arrival_time = UnixMs::ZERO;
                }
            }
            let machine = &adapter.feed;
            let waiting = matches!(machine.state, SyncState::WaitingSnapshot(_));
            let pending = machine.pending.len();
            text += &format!(
                "> {answered:?} {version}: waiting={waiting} pending={pending} {events:?}\n"
            );
        }
    }
    golden::check("mexc", &text);
}
