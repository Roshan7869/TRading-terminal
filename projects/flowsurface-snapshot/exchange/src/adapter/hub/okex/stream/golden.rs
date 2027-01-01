use super::*;
use crate::adapter::{Exchange, hub::golden};

#[tokio::test]
async fn streams_match_the_saved_result() {
    let mut text = String::new();
    for (market, exchange) in [
        (MarketKind::Spot, Exchange::OkexSpot),
        (MarketKind::LinearPerps, Exchange::OkexLinear),
        (MarketKind::InversePerps, Exchange::OkexInverse),
    ] {
        let a = golden::ticker("BTC-USDT-SWAP", exchange);
        let b = golden::ticker("ETH-USDT-SWAP", exchange);
        let freq = PushFrequency::ServerDefault;
        let depth = || depth_adapter(a, StreamTicksize::Client, freq, None);
        let trade = || trade_adapter(&[a, b], market, None);
        let kline = || kline_adapter(&[(a, Timeframe::M5), (b, Timeframe::H4)], market, None);

        text += &golden::subscriptions("trade", &mut trade()).await;
        text += &golden::subscriptions("depth", &mut depth()).await;
        text += &golden::subscriptions("kline", &mut kline()).await;
        text += &golden::messages("trade", &mut trade(), &[
            r#"{"event":"error","msg":"bad channel","code":"60012"}"#,
            r#"{"event":"subscribe","arg":{"channel":"trades","instId":"BTC-USDT-SWAP"}}"#,
            r#"{"arg":{"channel":"trades","instId":"BTC-USDT-SWAP"},"data":[{"instId":"BTC-USDT-SWAP","tradeId":"1","px":"100.04","sz":"3","side":"buy","ts":"1700000000050"},{"px":"100.16","sz":"2","side":"SELL","ts":"1700000000051"},{"px":"100.1","sz":"2","side":"x","ts":"1700000000052"}]}"#,
            r#"{"arg":{"channel":"trades","instId":"XRP-USDT-SWAP"},"data":[{"px":"100.04","sz":"3","side":"buy","ts":"1700000000050"}]}"#,
            "pong",
        ]).await;
        text += &golden::messages("depth", &mut depth(), &[
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"snapshot","data":[{"asks":[["100.1","2","0","1"]],"bids":[["100.0","1","0","1"],["99.9","3","0","1"]],"ts":"1700000000000","prevSeqId":-1,"seqId":10}]}"#,
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"update","data":[{"asks":[],"bids":[["99.9","0","0","1"],["100.0","4","0","1"]],"ts":"1700000000100","prevSeqId":10,"seqId":15}]}"#,
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"update","data":[{"asks":[],"bids":[["100.0","9","0","1"]],"ts":"1700000000100","prevSeqId":10,"seqId":15}]}"#,
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"update","data":[{"asks":[],"bids":[],"ts":"1700000000150","prevSeqId":15,"seqId":15}]}"#,
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"update","data":[{"asks":[],"bids":[["100.0","6","0","1"]],"ts":"1700000000200","prevSeqId":15,"seqId":3}]}"#,
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"update","data":[{"asks":[],"bids":[["100.0","6","0","1"]],"ts":"1700000000300","prevSeqId":3,"seqId":4}]}"#,
        ]).await;
        text += &golden::messages("depth hole", &mut depth(), &[
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"snapshot","data":[{"asks":[["100.1","2","0","1"]],"bids":[["100.0","1","0","1"]],"ts":"1700000000000","prevSeqId":-1,"seqId":10}]}"#,
            r#"{"arg":{"channel":"books","instId":"BTC-USDT-SWAP"},"action":"update","data":[{"asks":[],"bids":[["100.0","4","0","1"]],"ts":"1700000000100","prevSeqId":12,"seqId":15}]}"#,
        ]).await;
        text += &golden::messages("kline", &mut kline(), &[
            r#"{"arg":{"channel":"candle5m","instId":"BTC-USDT-SWAP"},"data":[["1699999800000","100","102","99","101.06","12","1","1","0"],["bad"],["1699999500000","100","102","99","101"]]}"#,
            r#"{"arg":{"channel":"candle4H","instId":"ETH-USDT-SWAP"},"data":[["1699992000000","100","102","99","101","12","1","1","1"]]}"#,
            r#"{"arg":{"channel":"candle1m","instId":"BTC-USDT-SWAP"},"data":[["1","100","102","99","101","12"]]}"#,
        ]).await;
    }
    golden::check("okex", &text);
}
