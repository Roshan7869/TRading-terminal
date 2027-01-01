use super::*;
use crate::adapter::{Exchange, hub::golden};

#[tokio::test]
async fn streams_match_the_saved_result() {
    let mut text = String::new();
    for (market, exchange) in [
        (MarketKind::Spot, Exchange::HyperliquidSpot),
        (MarketKind::LinearPerps, Exchange::HyperliquidLinear),
    ] {
        let a = golden::ticker("BTC", exchange);
        let b = golden::ticker("ETH", exchange);
        let handle = HyperliquidHandle::new(reqwest::Client::new(), None).unwrap();
        let freq = PushFrequency::ServerDefault;
        let depth = || {
            let aggr = StreamTicksize::ServerSide(TickMultiplier(5));
            depth_adapter(handle.clone(), a, aggr, freq, None)
        };
        let trade = || trade_adapter(&[a, b], market, None);
        let kline = || kline_adapter(&[(a, Timeframe::M5), (b, Timeframe::H4)], market, None);

        text += &golden::subscriptions("trade", &mut trade()).await;
        text += &golden::subscriptions("kline", &mut kline()).await;
        text += &golden::messages("trade", &mut trade(), &[
            r#"{"channel":"error","data":"bad coin"}"#,
            r#"{"channel":"trades","data":[{"coin":"BTC","side":"B","px":"100.04","sz":"0.5","time":1700000000050,"hash":"x","tid":1},{"coin":"ETH","side":"A","px":"10.16","sz":"2","time":1700000000051},{"coin":"XRP","side":"A","px":"1","sz":"2","time":1700000000051},{"coin":"BTC","side":"?","px":"100","sz":"2","time":1700000000052}]}"#,
        ]).await;
        text += &golden::messages("depth", &mut depth(), &[
            r#"{"channel":"l2Book","data":{"coin":"BTC","time":1700000000000,"levels":[[{"px":"100.0","sz":"1","n":1},{"px":"99.9","sz":"3","n":1}],[{"px":"100.1","sz":"2","n":1}]]}}"#,
            r#"{"channel":"l2Book","data":{"coin":"BTC","time":1700000000100,"levels":[[{"px":"100.0","sz":"4","n":1}],[{"px":"100.2","sz":"2","n":1}]]}}"#,
        ]).await;
        text += &golden::messages("kline", &mut kline(), &[
            r#"{"channel":"candle","data":{"t":1699999800000,"T":1,"s":"BTC","i":"5m","o":"100","c":"101.06","h":"102","l":"99","v":"12.5","n":1}}"#,
            r#"{"channel":"candle","data":{"t":1699999800000,"T":1,"s":"BTC","i":"1m","o":"100","c":"101.06","h":"102","l":"99","v":"12.5","n":1}}"#,
        ]).await;
    }
    golden::check("hyperliquid", &text);
}
