use super::*;
use crate::adapter::{Exchange, hub::golden};

#[tokio::test]
async fn streams_match_the_saved_result() {
    let mut text = String::new();
    for (market, exchange) in [
        (MarketKind::Spot, Exchange::BybitSpot),
        (MarketKind::LinearPerps, Exchange::BybitLinear),
        (MarketKind::InversePerps, Exchange::BybitInverse),
    ] {
        let a = golden::ticker("BTCUSDT", exchange);
        let b = golden::ticker("ETHUSDT", exchange);
        let freq = PushFrequency::Custom(Timeframe::MS300);
        let depth = || depth_adapter(a, StreamTicksize::Client, freq, None);
        let trade = || trade_adapter(&[a, b], market, None);
        let kline = || kline_adapter(&[(a, Timeframe::M5), (b, Timeframe::D1)], market, None);

        text += &golden::subscriptions("trade", &mut trade()).await;
        text += &golden::subscriptions("depth", &mut depth()).await;
        text += &golden::subscriptions("kline", &mut kline()).await;
        text += &golden::messages("trade", &mut trade(), &[
            r#"{"success":false,"ret_msg":"bad topic","op":"subscribe"}"#,
            r#"{"success":true,"op":"subscribe"}"#,
            r#"{"topic":"publicTrade.BTCUSDT","type":"snapshot","ts":1700000000100,"data":[{"T":1700000000050,"s":"BTCUSDT","S":"Buy","v":"0.5","p":"100.04"},{"T":1700000000051,"s":"BTCUSDT","S":"Sell","v":"2","p":"100.16"},{"T":1700000000052,"s":"BTCUSDT","S":"x","v":"2","p":"100.1"}]}"#,
            r#"{"topic":"publicTrade.XRPUSDT","type":"snapshot","ts":1700000000100,"data":[{"T":1700000000050,"s":"XRPUSDT","S":"Buy","v":"0.5","p":"1"}]}"#,
            r#"{"topic":"kline.5.BTCUSDT","type":"snapshot","ts":1,"data":[]}"#,
            "not json",
        ]).await;
        text += &golden::messages("depth", &mut depth(), &[
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"snapshot","ts":1,"data":{"s":"BTCUSDT","b":[["100.0","1"],["99.9","3"]],"a":[["100.1","2"]],"u":10,"seq":1},"cts":1700000000000}"#,
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","ts":1,"data":{"s":"BTCUSDT","b":[["99.9","0"],["100.0","4"]],"a":[],"u":11,"seq":1},"cts":1700000000100}"#,
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","ts":1,"data":{"s":"BTCUSDT","b":[["100.0","9"]],"a":[],"u":11,"seq":1},"cts":1700000000100}"#,
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","ts":1,"data":{"s":"BTCUSDT","b":[["100.0","7"]],"a":[],"u":1,"seq":1},"cts":1700000000200}"#,
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","ts":1,"data":{"s":"BTCUSDT","b":[["100.0","9"]],"a":[],"u":5,"seq":1},"cts":1700000000300}"#,
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","ts":1,"data":{"s":"BTCUSDT","b":[["100.0","9"]],"a":[],"u":6,"seq":1},"cts":1700000000400}"#,
        ]).await;
        text += &golden::messages("depth without a snapshot", &mut depth(), &[
            r#"{"topic":"orderbook.1000.BTCUSDT","type":"delta","ts":1,"data":{"s":"BTCUSDT","b":[["100.0","4"]],"a":[],"u":11,"seq":1},"cts":1700000000100}"#,
        ]).await;
        text += &golden::messages("kline", &mut kline(), &[
            r#"{"topic":"kline.5.BTCUSDT","type":"snapshot","ts":1700000000123,"data":[{"start":1699999800000,"end":1,"interval":"5","open":"100","close":"101.06","high":"102","low":"99","volume":"12.5","turnover":"1","confirm":false,"timestamp":1}]}"#,
            r#"{"topic":"kline.D.ETHUSDT","type":"snapshot","ts":1700000000124,"data":[{"start":1699920000000,"end":1,"interval":"D","open":"100","close":"101","high":"102","low":"99","volume":"12.5","turnover":"1","confirm":true,"timestamp":1}]}"#,
            r#"{"topic":"kline.7.BTCUSDT","type":"snapshot","ts":1700000000124,"data":[{"start":1,"end":1,"interval":"7","open":"100","close":"101","high":"102","low":"99","volume":"12.5","turnover":"1"}]}"#,
            r#"{"topic":"kline.5.XRPUSDT","type":"snapshot","ts":1700000000124,"data":[{"start":1,"end":1,"interval":"5","open":"100","close":"101","high":"102","low":"99","volume":"12.5","turnover":"1"}]}"#,
        ]).await;
    }
    golden::check("bybit", &text);
}
