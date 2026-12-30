//! Archived Bybit REST bars through the production parser and chart series.
use exchange::{
    SizeUnit, Ticker, TickerInfo, Timeframe,
    adapter::{Exchange, MarketKind, parse_bybit_kline_json},
};
use flowsurface_data::chart::{
    Basis,
    kline::series::{KlineSeries, SeriesColor},
};

const RAW: &str = include_str!("fixtures/bybit_parity/raw.json");
const EXPECTED: &str = include_str!("fixtures/bybit_parity/expected.csv");
const PRICE_ATOMS_PER_TICK: i64 = 10_000_000_000; // BTCUSDT: 0.1 USDT
const QTY_ATOMS_PER_LOT: i64 = 100_000; // BTCUSDT: 0.001 BTC

#[test]
fn archived_bybit_closed_bars_match_chart_series_before_and_after_reinsertion() {
    let expected: Vec<[i64; 6]> = EXPECTED
        .lines()
        .skip(1)
        .map(|line| {
            let values: Vec<i64> = line.split(',').map(|v| v.parse().unwrap()).collect();
            values.try_into().unwrap()
        })
        .collect();
    assert_eq!(expected.len(), 20);
    for pair in expected.windows(2) {
        assert_eq!(pair[1][0] - pair[0][0], 60_000, "gap or duplicate");
    }
    let info = TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BybitLinear),
        0.1,
        0.001,
        None,
    );
    let parsed =
        parse_bybit_kline_json(RAW, info, MarketKind::LinearPerps, SizeUnit::Base).unwrap();
    let first = expected.first().unwrap()[0] as u64;
    let last = expected.last().unwrap()[0] as u64;
    let closed: Vec<_> = parsed
        .into_iter()
        .filter(|bar| (first..=last).contains(&bar.time.as_u64()))
        .collect();
    assert_eq!(closed.len(), 20, "missing or duplicate input bars");
    let basis = Basis::Time(Timeframe::M1);
    let mut series = KlineSeries::new_with_basis(
        info,
        SeriesColor::default(),
        basis,
        info.min_ticksize.into(),
    );
    for _ in 0..2 {
        series.insert_klines(&closed, basis);
        let actual: Vec<_> = series
            .points()
            .map(|point| {
                let bar = point.kline;
                assert!(bar.volume.buy_qty().is_none());
                assert!(bar.volume.sell_qty().is_none());
                let prices = [
                    bar.open.units,
                    bar.high.units,
                    bar.low.units,
                    bar.close.units,
                ];
                for price in prices {
                    assert_eq!(price % PRICE_ATOMS_PER_TICK, 0);
                }
                assert_eq!(bar.volume.total().units % QTY_ATOMS_PER_LOT, 0);
                [
                    bar.time.as_u64() as i64,
                    prices[0] / PRICE_ATOMS_PER_TICK,
                    prices[1] / PRICE_ATOMS_PER_TICK,
                    prices[2] / PRICE_ATOMS_PER_TICK,
                    prices[3] / PRICE_ATOMS_PER_TICK,
                    bar.volume.total().units / QTY_ATOMS_PER_LOT,
                ]
            })
            .collect();
        assert_eq!(actual, expected);
    }
}
