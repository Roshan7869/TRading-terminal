//! Seek timing on a synthetic deep book. Run with
//! `cargo test -p flowsurface-data --release seek_timing -- --ignored --nocapture`.

use super::*;
use exchange::{Ticker, adapter::Exchange};
use std::time::Instant;

pub(super) fn ticker() -> TickerInfo {
    TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        0.1,
        0.001,
        None,
    )
}

/// `updates` depth deltas at 10 per second on a book of `levels` a side, each
/// changing `changed` levels a side, with a trade every second update.
pub(super) fn deep_segment(levels: u64, updates: u64, changed: u64) -> ReplaySegment {
    let ticker = ticker();
    let instrument = ticker.instrument_id();
    let mut recorder = ReplayRecorder::new(ReplayRecorderConfig::new(
        1,
        instrument,
        HistoryKind::FullDepthAndTrades,
    ))
    .unwrap();
    let meta = |time: u64| {
        UpdateMeta::new(
            1,
            ticker,
            UnixMs::new(time),
            UnixMs::new(time),
            None,
            None,
            UpdateCoverage::Complete,
        )
    };
    let bid = |level: u64| Price::from_f64(64_000.0 - level as f64 * 0.1);
    let ask = |level: u64| Price::from_f64(64_000.1 + level as f64 * 0.1);
    let mut book = Depth::default();
    for level in 0..levels {
        book.bids.insert(bid(level), Qty::from_f64(1.0));
        book.asks.insert(ask(level), Qty::from_f64(1.0));
    }
    recorder
        .record(NormalizedEvent::depth_snapshot(
            instrument,
            meta(1_000),
            &book,
            None,
        ))
        .unwrap();
    for step in 1..=updates {
        let time = 1_000 + step * 100;
        let (mut bids, mut asks) = (Vec::new(), Vec::new());
        for change in 0..changed {
            let level = (step * 31 + change * 97) % levels;
            let quantity = Qty::from_f64(((step + change) % 9) as f64 * 0.25);
            bids.push((bid(level), quantity));
            asks.push((ask(level), quantity));
        }
        recorder
            .record(NormalizedEvent::depth_delta(
                instrument,
                meta(time),
                bids,
                asks,
                None,
            ))
            .unwrap();
        if step % 2 == 0 {
            recorder
                .record(NormalizedEvent::trade(
                    instrument,
                    meta(time),
                    Trade::native(
                        UnixMs::new(time),
                        step % 4 == 0,
                        ask(step % 20),
                        Qty::from_f64(0.01),
                    ),
                    None,
                ))
                .unwrap();
        }
    }
    recorder.finish_segment()
}

#[test]
#[ignore = "benchmark"]
fn seek_timing() {
    for updates in [6_000u64, 36_000] {
        let stream = ReplayStream::from_segments(vec![deep_segment(1_000, updates, 40)]).unwrap();
        let mut player = ReplayPlayer::new(stream, ReplayPlayerConfig::new(ticker())).unwrap();
        let end = 1_000 + updates * 100;
        let time = |player: &mut ReplayPlayer, target: u64| {
            let started = Instant::now();
            player.seek(UnixMs::new(target)).unwrap();
            started.elapsed()
        };
        let first = time(&mut player, end);
        let again = time(&mut player, end);
        let back = time(&mut player, end * 9 / 10);
        let early = time(&mut player, end / 10);
        println!(
            "{updates} updates ({} events): first seek to end {first:?}, again {again:?}, \
             to 90% {back:?}, to 10% {early:?}",
            player.total_events()
        );
    }
}

/// Two segments with trades, bars and a gap, for comparing seeks.
pub(super) fn mixed_segments() -> Vec<ReplaySegment> {
    let ticker = ticker();
    let instrument = ticker.instrument_id();
    let mut first = deep_segment(60, 500, 6).events;
    let mut recorder = ReplayRecorder::new(ReplayRecorderConfig::new(
        1,
        instrument,
        HistoryKind::FullDepthAndTrades,
    ))
    .unwrap();
    let last = first.last().unwrap().event.availability_time;
    for event in first.drain(..) {
        recorder.record(event.event).unwrap();
    }
    let gap = GapMarker {
        segment_id: 1,
        instrument,
        from_sequence: None,
        to_sequence: None,
        from_availability_time: Some(last),
        to_availability_time: None,
        reason: GapReason::UpstreamCoverageGap,
    };
    recorder
        .record(NormalizedEvent::gap(
            gap,
            ticker.tick_lot_units(),
            last,
            last,
        ))
        .unwrap();
    let first = recorder.finish_segment();

    // The second segment restarts the clock after the first and has bars.
    let mut recorder = ReplayRecorder::new(
        ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
            .with_first_sequence(first.footer.last_sequence.unwrap() + 1),
    )
    .unwrap();
    for (index, event) in deep_segment(60, 700, 6).events.into_iter().enumerate() {
        let mut event = event.event;
        let shift = 120_000;
        event.exchange_time = event.exchange_time.saturating_add(shift);
        event.availability_time = event.availability_time.saturating_add(shift);
        if let NormalizedEventPayload::Trade { trade } = &mut event.payload {
            trade.time = event.exchange_time;
        }
        let now = event.availability_time;
        recorder.record(event).unwrap();
        if index % 97 == 96 {
            let open = UnixMs::new(now.as_u64() / 1_000 * 1_000 - 2_000);
            let kline = Kline::new(
                open,
                64_000.0,
                64_002.0,
                63_998.0,
                64_001.0,
                Volume::TotalOnly(Qty::from_f64(1.0)),
                ticker.min_ticksize,
            );
            recorder
                .record(NormalizedEvent::completed_bar(
                    instrument,
                    ticker.tick_lot_units(),
                    Timeframe::MS1000,
                    kline,
                    UpdateCoverage::Complete,
                    Some(now),
                ))
                .unwrap();
        }
    }
    vec![first, recorder.finish_segment()]
}

fn player(spacing: usize, max_count: usize) -> ReplayPlayer {
    let stream = ReplayStream::from_segments(mixed_segments()).unwrap();
    let config = ReplayPlayerConfig::new(ticker())
        .with_timeframe(Timeframe::MS1000)
        .with_price_step(PriceStep {
            units: Price::from_f64(0.5).units,
        });
    let mut player = ReplayPlayer::new(stream, config).unwrap();
    player.checkpoints.interval = spacing;
    player.checkpoints.max_count = max_count;
    player
}

#[test]
fn seeking_through_checkpoints_equals_sequential_playback() {
    let mut fast = player(50, 6);
    let total = fast.total_events();
    let end = 250_000u64;
    let positions: Vec<u64> = (0..60u64)
        .map(|i| 900 + (i * 7_919_113) % end)
        .chain([0, 1_000, 1_100, 51_000, 121_000, end, end, 1_050])
        .collect();

    for &position in &positions {
        let as_of = UnixMs::new(position);
        fast.seek(as_of).unwrap();
        // The oracle replays from zero with no checkpoints at all.
        let mut slow = player(usize::MAX, 1);
        slow.play();
        slow.advance_to(as_of).unwrap();
        assert_eq!(fast.cursor(), slow.cursor(), "cursor at {position}");
        assert_eq!(
            fast.snapshot().to_canonical_bytes().unwrap(),
            slow.snapshot().to_canonical_bytes().unwrap(),
            "state at {position}"
        );
    }
    assert!(!fast.checkpoints.entries.is_empty());
    assert!(fast.checkpoints.entries.len() <= 6);
    assert!(fast.checkpoints.interval > 50, "spacing widened");
    assert!(total > 1_800);

    // Playing on from a restored checkpoint stays identical too.
    fast.seek(UnixMs::new(60_000)).unwrap();
    fast.play();
    fast.advance_to(UnixMs::new(end)).unwrap();
    let mut slow = player(usize::MAX, 1);
    slow.play();
    slow.advance_to(UnixMs::new(end)).unwrap();
    assert_eq!(
        fast.snapshot().to_canonical_bytes().unwrap(),
        slow.snapshot().to_canonical_bytes().unwrap()
    );
}

#[test]
fn incremental_grouping_equals_full_regrouping() {
    let mut seed = 11u64;
    let mut random = move |bound: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % bound
    };
    for step_units in [0i64, 1, 7, 10] {
        let step = PriceStep { units: step_units };
        for side in [Side::Bid, Side::Ask] {
            let mut raw: BTreeMap<Price, Qty> = BTreeMap::new();
            let mut incremental = GroupedDepth::new();
            let mut fast = InferredBookTracker::new();
            let mut slow = InferredBookTracker::new();
            let empty = BTreeMap::new();
            fast.resync_from_snapshot(&empty, &empty);
            slow.resync_from_snapshot(&empty, &empty);
            for round in 0..400 {
                let mut changed = Vec::new();
                for _ in 0..random(6) {
                    let price = Price::from_units(1_000 + random(80) as i64);
                    // Quantity zero removes; negative levels are ignored.
                    match random(5) {
                        0 => raw.remove(&price),
                        1 => raw.insert(price, Qty { units: -1 }),
                        2 if round % 3 == 0 => raw.insert(price, Qty::ZERO),
                        n => raw.insert(price, Qty { units: n as i64 }),
                    };
                    changed.push(price);
                }
                let groups = incremental.regroup_changed(&raw, changed, side, step);
                let mut full = GroupedDepth::new();
                full.regroup_from_raw(&raw, side, step);
                assert_eq!(incremental.orders, full.orders, "step {step_units}");

                assert!(fast.derive_changed(&incremental.orders, &empty, &groups, &[]));
                assert!(slow.derive_update(&full.orders, &empty));
                assert_eq!(fast.bid_changes(), slow.bid_changes(), "step {step_units}");
            }
        }
    }
}
