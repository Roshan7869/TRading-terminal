//! Cost of one live update against a large history, measured on the UI
//! thread's ingest path. Timings depend on the machine, so this is ignored by
//! default. Run it with:
//!
//! `cargo test --release -p flowsurface ingest_cost -- --ignored --nocapture`

use super::{
    heatmap::HeatmapShader,
    kline::{DataUpdate, KlineChart},
    ladder::Ladder,
    timesales::TimeAndSales,
};
use data::chart::Basis;
use exchange::{
    Kline, Ticker, TickerInfo, Timeframe, Trade, UnixMs, Volume,
    adapter::Exchange,
    depth::Depth,
    unit::{MinTicksize, Price, PriceStep, Qty},
};
use std::time::{Duration, Instant};

const UPDATES: u64 = 200;
/// At 50 batches per second this keeps one pane under 5% of the UI thread.
const BUDGET: Duration = Duration::from_millis(1);

fn ticker() -> TickerInfo {
    TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        0.1,
        0.001,
        None,
    )
}

fn trade(time: UnixMs, n: u64) -> Trade {
    Trade::native(
        time,
        n.is_multiple_of(3),
        Price::from_f64(64_000.0 + (n * 7 % 400) as f64 * 0.1),
        Qty::from_f64(0.01 + (n % 50) as f64 * 0.01),
    )
}

fn median_update_time(name: &str, mut update: impl FnMut(u64)) -> Duration {
    let mut times: Vec<Duration> = (0..UPDATES)
        .map(|n| {
            let started = Instant::now();
            update(n);
            started.elapsed()
        })
        .collect();
    times.sort_unstable();
    let median = times[times.len() / 2];
    println!(
        "{name}: median {median:?}, p95 {:?}",
        times[times.len() * 95 / 100]
    );
    median
}

#[test]
#[ignore = "timing depends on the machine"]
fn ingest_cost_with_a_large_history() {
    let info = ticker();
    let now = UnixMs::now().as_u64();
    let mut medians = Vec::new();

    let config = data::panel::timesales::Config {
        trade_retention: Duration::from_secs(3600),
        ..Default::default()
    };
    let mut tape = TimeAndSales::new(Some(config), &[info]);
    let history: Vec<Trade> = (0..300_000)
        .map(|n| trade(UnixMs::new(now - 1_800_000 + n * 6), n))
        .collect();
    tape.insert_buffer(info, &history);
    medians.push(median_update_time("tape, 300k trades", |n| {
        tape.insert_buffer(info, &[trade(UnixMs::new(now + n), n)]);
    }));

    let mut ladder = Ladder::new(None, info, PriceStep::from(MinTicksize::new(-1)));
    let mut depth = Depth::default();
    for level in 0..1_000u32 {
        let offset = f64::from(level) * 0.1;
        depth
            .bids
            .insert(Price::from_f64(63_999.9 - offset), Qty::from_f64(1.0));
        depth
            .asks
            .insert(Price::from_f64(64_000.0 + offset), Qty::from_f64(1.0));
    }
    let recent: Vec<Trade> = (0..50_000)
        .map(|n| trade(UnixMs::new(now - 300_000 + n * 6), n))
        .collect();
    ladder.insert_trades(&recent);
    ladder.insert_depth(&depth, UnixMs::new(now));
    medians.push(median_update_time("ladder trades, 50k trades", |n| {
        ladder.insert_trades(&[trade(UnixMs::new(now + n), n)]);
    }));
    medians.push(median_update_time("ladder depth, 2x1000 levels", |n| {
        ladder.insert_depth(&depth, UnixMs::new(now + n));
    }));

    let mut heatmap = HeatmapShader::new(
        Basis::Time(Timeframe::MS100),
        PriceStep::from(MinTicksize::new(-1)),
        info,
        None,
        Default::default(),
    );
    for n in 0..5_000 {
        heatmap.insert_depth(&depth, UnixMs::new(now - 500_000 + n * 100));
    }
    medians.push(median_update_time("heatmap depth, 2x1000 levels", |n| {
        heatmap.insert_depth(&depth, UnixMs::new(now + n * 100));
    }));
    medians.push(median_update_time("heatmap trades", |n| {
        let at = UnixMs::new(now + UPDATES * 100 + n);
        heatmap.insert_trades(&[trade(at, n)], at);
    }));

    let bars = 5_000u64;
    let first = UnixMs::new(now - (bars - 1) * 60_000).floor_to(Timeframe::M1);
    let klines: Vec<Kline> = (0..bars)
        .map(|n| {
            Kline::new(
                UnixMs::new(first.as_u64() + n * 60_000),
                64_010.0,
                64_040.0,
                64_000.0,
                64_020.0,
                Volume::BuySell(Qty::from_f64(10.0), Qty::from_f64(8.0)),
                info.min_ticksize,
            )
        })
        .collect();
    let mut chart = KlineChart::new(Basis::Time(Timeframe::M1), &[info]);
    chart.apply_data(DataUpdate::HistoricalKlines {
        req_id: None,
        timeframe: Timeframe::M1,
        ticker_info: info,
        klines: &klines,
        is_batches_done: true,
        has_data: true,
    });
    let trades: Vec<Trade> = (0..bars * 60)
        .map(|n| trade(UnixMs::new(first.as_u64() + n * 1_000), n))
        .collect();
    chart.apply_data(DataUpdate::HistoricalTrades {
        ticker_info: info,
        trades: &trades,
        is_batches_done: true,
        req_id: None,
    });
    let last = *klines.last().unwrap();
    medians.push(median_update_time("chart trades, 5000 bars", |n| {
        chart.apply_data(DataUpdate::LiveTrades {
            ticker_info: &info,
            trades: &[trade(UnixMs::new(last.time.as_u64() + n), n)],
        });
    }));
    medians.push(median_update_time("chart candle, 5000 bars", |_| {
        chart.apply_data(DataUpdate::LiveKline {
            timeframe: Timeframe::M1,
            ticker_info: &info,
            kline: &last,
        });
    }));

    medians.push(median_update_time("chart upkeep, 5000 bars", |_| {
        let _ = chart.invalidate(Some(Instant::now()));
    }));

    assert!(
        medians.iter().all(|median| *median < BUDGET),
        "an update costs more than {BUDGET:?}: {medians:?}"
    );
}
