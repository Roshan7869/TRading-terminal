use super::*;
use crate::aggr::TickCount;
use crate::aggr::bars::BarQty;
use crate::chart::Basis;
use exchange::AggressorSide::{self, NativeBuy, NativeSell, Unknown};
use exchange::UnixMs;
use std::num::NonZeroU32;

const TICK: i64 = 100;

fn step() -> PriceStep {
    PriceStep { units: TICK }
}

/// `price` is in instrument ticks.
fn trade(time: u64, price: i64, qty: u32, side: AggressorSide) -> Trade {
    let mut trade = Trade::native(
        UnixMs::new(time),
        matches!(side, NativeSell),
        Price {
            units: price * TICK,
        },
        Qty::from_units(BarQty::whole(qty).units()),
    );
    trade.side = side;
    trade
}

fn volume(size: u32) -> BarSize {
    BarSize::Volume(BarQty::whole(size))
}

fn delta(size: u32) -> BarSize {
    BarSize::Delta(BarQty::whole(size))
}

fn range(ticks: u32) -> BarSize {
    BarSize::Range(NonZeroU32::new(ticks).expect("positive"))
}

fn build(size: BarSize, trades: &[Trade]) -> TickAggr {
    TickAggr::new(size, step(), step(), SizeUnit::Base, trades)
}

fn counts(bars: &TickAggr) -> Vec<usize> {
    bars.datapoints.iter().map(|bar| bar.tick_count).collect()
}

#[test]
fn volume_bar_closes_with_the_reaching_trade() {
    let bars = build(
        volume(10),
        &[
            trade(1, 10, 4, NativeBuy),
            trade(2, 10, 6, NativeSell),
            trade(3, 10, 9, NativeBuy),
        ],
    );
    assert_eq!(counts(&bars), [2, 1]);
    assert!(bars.is_bar_full(0));
    assert!(!bars.is_bar_full(1));
    assert!(!bars.is_bar_full(2));
}

#[test]
fn a_trade_above_the_threshold_is_not_split() {
    let bars = build(
        volume(10),
        &[trade(1, 10, 35, NativeBuy), trade(2, 10, 1, Unknown)],
    );
    assert_eq!(counts(&bars), [1, 1]);
    assert_eq!(
        bars.datapoints[0]
            .footprint
            .bar_delta_summary()
            .total_qty
            .units,
        BarQty::whole(35).units()
    );
}

#[test]
fn unknown_side_counts_for_volume_but_not_delta() {
    let trades = [trade(1, 10, 8, Unknown), trade(2, 10, 8, Unknown)];
    assert!(build(volume(10), &trades).is_bar_full(0));
    let bars = build(delta(10), &trades);
    assert_eq!(counts(&bars), [2]);
    assert!(!bars.is_bar_full(0));
}

#[test]
fn delta_bar_uses_the_absolute_net() {
    // Net: +9, 0, -10, then a new bar.
    let bars = build(
        delta(10),
        &[
            trade(1, 10, 9, NativeBuy),
            trade(2, 10, 9, NativeSell),
            trade(3, 10, 10, NativeSell),
            trade(4, 10, 1, NativeBuy),
        ],
    );
    assert_eq!(counts(&bars), [3, 1]);
    assert!(bars.is_bar_full(0));
    assert!(!bars.is_bar_full(1));
}

#[test]
fn range_bar_closes_on_reaching_its_size() {
    let bars = build(
        range(5),
        &[
            trade(1, 100, 1, NativeBuy),
            trade(2, 104, 1, NativeBuy),
            trade(3, 105, 1, NativeBuy),
            trade(4, 105, 1, NativeBuy),
        ],
    );
    assert_eq!(counts(&bars), [3, 1]);
    assert!(bars.is_bar_full(0));
    assert!(!bars.is_bar_full(1));
}

#[test]
fn a_gap_starts_a_new_range_bar_without_filling_the_old_one() {
    let bars = build(
        range(5),
        &[trade(1, 100, 1, NativeBuy), trade(2, 120, 1, NativeBuy)],
    );
    assert_eq!(counts(&bars), [1, 1]);
    // Closed by the later bar although short of its size.
    assert!(bars.is_bar_full(0));
    assert!(!bars.is_bar_full(1));
    assert_eq!(bars.datapoints[0].kline.high, bars.datapoints[0].kline.low);
    assert_eq!(bars.datapoints[1].kline.open.units, 120 * TICK);
}

#[test]
fn range_counts_instrument_ticks_not_footprint_rows() {
    let trades = [trade(1, 100, 1, NativeBuy), trade(2, 105, 1, NativeBuy)];
    let coarse = PriceStep { units: TICK * 10 };
    let mut bars = TickAggr::new(range(5), coarse, step(), SizeUnit::Base, &trades);
    assert_eq!(counts(&bars), [2]);
    assert!(bars.is_bar_full(0));
    bars.change_tick_size(step());
    assert!(bars.is_bar_full(0));
}

fn mixed_trades() -> Vec<Trade> {
    (0..200u32)
        .map(|i| {
            let side = [NativeBuy, NativeBuy, NativeSell, Unknown][i as usize % 4];
            let price = 100 + (i64::from(i) * 7 % 23) - 11;
            trade(u64::from(i), price, 1 + i % 5, side)
        })
        .collect()
}

#[test]
fn footprint_rows_sum_to_bar_volume_and_ordinals_are_contiguous() {
    let trades = mixed_trades();
    for size in [volume(13), delta(6), range(8)] {
        let bars = build(size, &trades);
        assert!(bars.datapoints.len() > 1, "{size}");
        let mut next = 0;
        for (index, bar) in bars.datapoints.iter().enumerate() {
            let rows = bar
                .footprint
                .trades
                .values()
                .fold(Qty::ZERO, |sum, row| sum + row.total_qty());
            let traded = trades[next..next + bar.tick_count]
                .iter()
                .fold(Qty::ZERO, |sum, trade| sum + trade.qty);
            assert_eq!(rows, traded, "{size} bar {index}");
            assert_eq!(bars.first_trade(index), next);
            assert_eq!(bars.bar_of_trade(next), index);
            next += bar.tick_count;
        }
        assert_eq!(next, trades.len());
        assert_eq!(bars.first_trade(bars.datapoints.len()), trades.len());
    }
}

#[test]
fn incremental_insert_equals_batch_insert() {
    let trades = mixed_trades();
    let rules: [BarRule; 4] = [
        TickCount(7).into(),
        volume(13).into(),
        delta(6).into(),
        range(8).into(),
    ];
    for rule in rules {
        let batch = TickAggr::new(rule, step(), step(), SizeUnit::Base, &trades);
        let mut live = TickAggr::new(rule, step(), step(), SizeUnit::Base, &[]);
        for chunk in trades.chunks(3) {
            live.insert_trades(chunk);
        }
        assert_eq!(counts(&live), counts(&batch), "{rule:?}");
        for (a, b) in live.datapoints.iter().zip(&batch.datapoints) {
            assert_eq!(a.kline.open, b.kline.open);
            assert_eq!(a.kline.high, b.kline.high);
            assert_eq!(a.kline.low, b.kline.low);
            assert_eq!(a.kline.close, b.kline.close);
            assert_eq!(a.poc_price(), b.poc_price());
        }
    }
}

#[test]
fn quantity_thresholds_are_exact_and_positive() {
    assert_eq!(BarQty::parse("0.00000001").map(BarQty::units), Some(1));
    assert_eq!(BarQty::parse("0.1").map(BarQty::units), Some(10_000_000));
    assert_eq!(
        BarQty::parse("2.5").map(|qty| qty.to_string()),
        Some("2.5".into())
    );
    for bad in ["0", "0.0", "0.000000001", "-5", "99999999999999999999"] {
        assert_eq!(BarQty::parse(bad), None, "{bad}");
    }
}

#[test]
fn basis_serde_round_trips_and_keeps_old_json() {
    for basis in [
        Basis::Tick(TickCount(100)),
        Basis::Bar(volume(100)),
        Basis::Bar(delta(50)),
        Basis::Bar(range(20)),
    ] {
        let json = serde_json::to_string(&basis).expect("serialize");
        assert_eq!(serde_json::from_str::<Basis>(&json).expect("parse"), basis);
    }
    assert_eq!(
        serde_json::from_str::<Basis>(r#"{"Tick":100}"#).expect("tick"),
        Basis::Tick(TickCount(100))
    );
    assert!(serde_json::from_str::<Basis>(r#"{"Time":"M5"}"#).is_ok());
    for bad in [
        r#"{"Bar":{"Volume":0}}"#,
        r#"{"Bar":{"Delta":-1}}"#,
        r#"{"Bar":{"Range":0}}"#,
    ] {
        assert!(serde_json::from_str::<Basis>(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_saved_zero_size_falls_back_without_losing_the_settings() {
    let settings: crate::layout::pane::Settings =
        serde_json::from_str(r#"{"tick_multiply":5,"selected_basis":{"Bar":{"Range":0}}}"#)
            .expect("settings");
    assert_eq!(settings.selected_basis, None);
    assert!(settings.tick_multiply.is_some());
}

#[test]
fn volume_and_delta_sizes_are_base_quantity_when_trades_arrive_in_quote() {
    let quoted = |price: f64, value: f64, side: AggressorSide| {
        let mut trade = Trade::native(
            UnixMs::new(1),
            false,
            Price::from_f64(price),
            Qty::from_f64(value),
        );
        trade.side = side;
        trade
    };
    // 6 base then 4 base; 1000 quote alone must not close a 10 base bar.
    let trades = [
        quoted(50_000.0, 300_000.0, NativeBuy),
        quoted(25_000.0, 100_000.0, NativeSell),
        quoted(50_000.0, 1_000.0, NativeBuy),
    ];
    let bars = TickAggr::new(volume(10), step(), step(), SizeUnit::Quote, &trades);
    assert_eq!(counts(&bars), [2, 1]);
    assert_eq!(
        bars.datapoints[0].base_volume.units,
        BarQty::whole(10).units()
    );
    assert_eq!(
        bars.datapoints[0].base_delta.units,
        BarQty::whole(2).units()
    );
    assert!(!bars.is_bar_full(1));
}

#[test]
fn a_quote_trade_without_a_price_adds_no_base_quantity() {
    let trades = [trade(1, 0, 50, NativeBuy)];
    let bars = TickAggr::new(volume(10), step(), step(), SizeUnit::Quote, &trades);
    assert_eq!(bars.datapoints[0].base_volume, Qty::ZERO);
    assert!(!bars.is_bar_full(0));
}

#[test]
fn a_late_trade_counts_in_the_bar_but_only_a_newer_one_sets_the_close() {
    let mut bars = TickAggr::new(TickCount(10), step(), step(), SizeUnit::Base, &[]);
    bars.insert_trades(&[trade(10, 10, 4, NativeBuy), trade(20, 12, 2, NativeBuy)]);
    assert_eq!(bars.datapoints[0].kline.close.units, 12 * TICK);

    // Older than the newest trade (time 20): counted, but the close stays.
    bars.insert_trades(&[trade(15, 7, 3, NativeSell)]);
    let bar = &bars.datapoints[0];
    assert_eq!(bar.tick_count, 3);
    assert_eq!(bar.base_volume.units, BarQty::whole(9).units());
    assert_eq!(bar.kline.high.units, 12 * TICK);
    assert_eq!(bar.kline.low.units, 7 * TICK);
    assert_eq!(bar.kline.close.units, 12 * TICK);

    // Same time as the newest trade: becomes the close.
    bars.insert_trades(&[trade(20, 9, 1, NativeBuy)]);
    assert_eq!(bars.datapoints[0].tick_count, 4);
    assert_eq!(bars.datapoints[0].kline.close.units, 9 * TICK);

    // Newer trade: becomes the close.
    bars.insert_trades(&[trade(30, 11, 1, NativeBuy)]);
    assert_eq!(bars.datapoints[0].kline.close.units, 11 * TICK);
}

/// Seeded LCG, so the random tests repeat.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

/// Trades with about 5 percent older than the newest one.
fn random_trades(count: usize, seed: u64) -> Vec<Trade> {
    let mut rng = Lcg(seed);
    let mut newest = 1_000u64;
    (0..count)
        .map(|_| {
            let time = if rng.next(100) < 5 {
                newest.saturating_sub(1 + rng.next(50))
            } else {
                newest += rng.next(3);
                newest
            };
            let side = [NativeBuy, NativeSell, Unknown][rng.next(3) as usize];
            trade(
                time,
                100 + rng.next(20) as i64,
                1 + rng.next(5) as u32,
                side,
            )
        })
        .collect()
}

fn all_rules() -> [BarRule; 4] {
    [
        TickCount(7).into(),
        volume(13).into(),
        delta(6).into(),
        range(8).into(),
    ]
}

fn direct_vwap(trades: &[Trade]) -> f64 {
    let (pq, q) = trades.iter().fold((0.0, 0.0), |(pq, q), trade| {
        (
            pq + trade.price.units as f64 * trade.qty.units as f64,
            q + trade.qty.units as f64,
        )
    });
    pq / q
}

fn footprint_vwap(bar: &TickAccumulation) -> f64 {
    let (pq, q) = bar
        .footprint
        .trades
        .iter()
        .fold((0.0, 0.0), |(pq, q), (price, row)| {
            let qty = row.total_qty().units as f64;
            (pq + price.units as f64 * qty, q + qty)
        });
    pq / q
}

#[test]
fn batch_order_is_arrival_order_even_with_a_late_trade() {
    let mut bars = TickAggr::new(TickCount(2), step(), step(), SizeUnit::Base, &[]);
    let input = [
        trade(10, 10, 1, NativeBuy),
        trade(20, 12, 2, NativeBuy),
        trade(30, 13, 3, NativeSell),
        trade(25, 11, 4, NativeBuy),
        trade(40, 14, 5, NativeSell),
    ];
    bars.insert_trades(&input[..2]);
    bars.insert_trades(&input[2..3]);
    bars.insert_trades(&input[3..]);
    assert_eq!(counts(&bars), [2, 2, 1]);
    for (index, bar) in bars.datapoints.iter().enumerate() {
        let own = &input[bars.first_trade(index)..bars.first_trade(index) + bar.tick_count];
        assert!(
            (footprint_vwap(bar) - direct_vwap(own)).abs() < 1e-9,
            "bar {index}"
        );
    }
    assert!((footprint_vwap(&bars.datapoints[1]) - direct_vwap(&input[2..4])).abs() < 1e-9);
}

#[test]
fn a_late_trade_opens_a_bar_with_the_newest_time() {
    let mut bars = TickAggr::new(TickCount(1), step(), step(), SizeUnit::Base, &[]);
    bars.insert_trades(&[trade(30, 10, 1, NativeBuy)]);
    bars.insert_trades(&[trade(25, 11, 1, NativeBuy)]);
    assert_eq!(bars.datapoints.len(), 2);
    assert_eq!(bars.datapoints[1].kline.time, UnixMs::new(30));
    assert_eq!(bars.datapoints[1].first_trade, 1);
    assert_eq!(bars.datapoints[1].kline.open.units, 11 * TICK);
}

#[test]
fn a_trade_ordinal_points_at_the_bar_it_was_routed_to() {
    let mut bars = TickAggr::new(TickCount(2), step(), step(), SizeUnit::Base, &[]);
    bars.insert_trades(&[trade(10, 10, 1, NativeBuy), trade(20, 12, 2, NativeBuy)]);
    bars.insert_trades(&[trade(30, 13, 3, NativeSell)]);
    bars.insert_trades(&[trade(25, 11, 4, NativeBuy), trade(40, 14, 5, NativeSell)]);
    assert_eq!(bars.bar_of_trade(2), 1);
    assert_eq!(bars.bar_of_trade(3), 1);
    assert_eq!(bars.bar_of_trade(4), 2);
}

#[test]
fn every_batch_keeps_ordinals_contiguous_and_counts_every_trade() {
    let trades = random_trades(2_000, 7);
    for rule in all_rules() {
        let mut bars = TickAggr::new(rule, step(), step(), SizeUnit::Base, &[]);
        let mut rng = Lcg(11);
        let mut rest = &trades[..];
        let mut seen = 0;
        while !rest.is_empty() {
            let take = (1 + rng.next(50) as usize).min(rest.len());
            bars.insert_trades(&rest[..take]);
            seen += take;
            rest = &rest[take..];
            let counted: usize = bars.datapoints.iter().map(|bar| bar.tick_count).sum();
            assert_eq!(counted, seen, "{rule:?}");
            for index in 0..bars.datapoints.len() {
                assert_eq!(
                    bars.first_trade(index + 1),
                    bars.first_trade(index) + bars.datapoints[index].tick_count,
                    "{rule:?} bar {index}"
                );
            }
        }
    }
}

#[test]
fn live_inserts_in_random_batches_equal_one_rebuild() {
    let trades = random_trades(2_000, 3);
    for rule in all_rules() {
        let rebuilt = TickAggr::new(rule, step(), step(), SizeUnit::Base, &trades);
        let mut live = TickAggr::new(rule, step(), step(), SizeUnit::Base, &[]);
        let mut rng = Lcg(5);
        let mut rest = &trades[..];
        while !rest.is_empty() {
            let take = (1 + rng.next(50) as usize).min(rest.len());
            live.insert_trades(&rest[..take]);
            rest = &rest[take..];
        }
        assert_eq!(live.datapoints.len(), rebuilt.datapoints.len(), "{rule:?}");
        for (index, (a, b)) in live.datapoints.iter().zip(&rebuilt.datapoints).enumerate() {
            assert_eq!(a.tick_count, b.tick_count, "{rule:?} bar {index}");
            assert_eq!(a.first_trade, b.first_trade, "{rule:?} bar {index}");
            assert_eq!(a.kline.time, b.kline.time, "{rule:?} bar {index}");
            assert_eq!(a.kline.open, b.kline.open, "{rule:?} bar {index}");
            assert_eq!(a.kline.high, b.kline.high, "{rule:?} bar {index}");
            assert_eq!(a.kline.low, b.kline.low, "{rule:?} bar {index}");
            assert_eq!(a.kline.close, b.kline.close, "{rule:?} bar {index}");
            assert_eq!(a.base_volume, b.base_volume, "{rule:?} bar {index}");
            assert_eq!(a.base_delta, b.base_delta, "{rule:?} bar {index}");
        }
    }
}

#[test]
fn bar_vwap_from_the_footprint_equals_the_direct_sum() {
    let trades = random_trades(2_000, 9);
    for rule in all_rules() {
        let mut bars = TickAggr::new(rule, step(), step(), SizeUnit::Base, &[]);
        for chunk in trades.chunks(37) {
            bars.insert_trades(chunk);
        }
        for (index, bar) in bars.datapoints.iter().enumerate() {
            let first = bars.first_trade(index);
            let own = &trades[first..first + bar.tick_count];
            let (fp, direct) = (footprint_vwap(bar), direct_vwap(own));
            assert!(
                (fp - direct).abs() <= 1e-9 * direct.abs(),
                "{rule:?} bar {index}"
            );
        }
    }
}

#[test]
fn an_empty_batch_changes_nothing() {
    let mut bars = TickAggr::new(TickCount(3), step(), step(), SizeUnit::Base, &[]);
    bars.insert_trades(&[trade(1, 10, 1, NativeBuy)]);
    let before = counts(&bars);
    let insert = bars.insert_trades(&[]);
    assert_eq!(
        insert,
        TickInsert {
            first_updated: None,
            evicted: 0
        }
    );
    assert_eq!(counts(&bars), before);
}

#[test]
fn a_range_bar_gets_a_late_print_as_its_own_bar_with_the_newest_time() {
    let mut bars = TickAggr::new(range(2), step(), step(), SizeUnit::Base, &[]);
    bars.insert_trades(&[
        trade(10, 100, 1, NativeBuy),
        trade(20, 101, 1, NativeBuy),
        trade(30, 98, 1, NativeSell),
    ]);
    assert_eq!(counts(&bars), [2, 1]);
    assert_eq!(bars.datapoints[1].kline.time, UnixMs::new(30));
    assert_eq!(bars.datapoints[1].first_trade, 2);
}

#[test]
fn retention_cap_evicts_oldest_tick_bars_and_routes_late_trades_to_the_newest() {
    let default_bars = TickAggr::new(TickCount(2), step(), step(), SizeUnit::Base, &[]);
    assert_eq!(default_bars.max_history(), MAX_BAR_HISTORY);

    let mut bars = default_bars.with_max_history(3);
    let mut evicted = 0;
    for i in 0..10u64 {
        let insert = bars.insert_trades(&[trade((i + 1) * 10, 100 + i as i64, 1, NativeBuy)]);
        evicted += insert.evicted;
    }
    assert_eq!(evicted, 2);
    assert_eq!(bars.datapoints.len(), 3);
    assert_eq!(bars.datapoints[0].kline.time, UnixMs::new(50));
    assert_eq!(bars.datapoints[1].kline.time, UnixMs::new(70));
    assert_eq!(bars.datapoints[2].kline.time, UnixMs::new(90));
    assert_eq!(bars.datapoints[0].first_trade, 4);
    assert_eq!(bars.datapoints[1].first_trade, 6);
    assert_eq!(bars.datapoints[2].first_trade, 8);
    assert_eq!(bars.first_trade(3), 10);
    assert_eq!(bars.bar_of_trade(8), 2);

    // The newest bar is full, so this late trade opens a bar. Its time stays
    // at the newest bar's (90), and the oldest bar is evicted.
    let insert = bars.insert_trades(&[trade(20, 90, 5, NativeSell)]);
    assert_eq!(insert.evicted, 1);
    assert_eq!(insert.first_updated, Some(2));
    assert_eq!(bars.datapoints.len(), 3);
    assert_eq!(bars.datapoints[2].kline.time, UnixMs::new(90));
    assert_eq!(bars.datapoints[2].first_trade, 10);
    assert_eq!(bars.datapoints[2].tick_count, 1);

    // Lowering the cap trims older bars immediately.
    let trimmed = bars.with_max_history(2);
    assert_eq!(trimmed.datapoints.len(), 2);
    assert_eq!(trimmed.datapoints[0].first_trade, 8);
    assert_eq!(trimmed.datapoints[1].first_trade, 10);
}

#[test]
fn cap_drops_the_oldest_bars_and_each_kept_bar_keeps_its_own_trade() {
    let mut bars =
        TickAggr::new(TickCount(1), step(), step(), SizeUnit::Base, &[]).with_max_history(3);
    let mut evicted = 0;
    for i in 0..5u64 {
        let insert = bars.insert_trades(&[trade(10 * (i + 1), 100, 1, NativeBuy)]);
        evicted += insert.evicted;
        assert!(bars.datapoints.len() <= 3);
    }
    assert_eq!(evicted, 2);
    let firsts: Vec<usize> = bars.datapoints.iter().map(|bar| bar.first_trade).collect();
    assert_eq!(firsts, [2, 3, 4]);
    for bar in &bars.datapoints {
        assert_eq!(bar.kline.close.units, 100 * TICK);
        assert_eq!(bar.tick_count, 1);
    }
}

#[test]
fn eviction_starts_only_above_the_limit_plus_a_margin() {
    let mut bars =
        TickAggr::new(TickCount(1), step(), step(), SizeUnit::Base, &[]).with_max_history(50_000);
    let batch: Vec<Trade> = (0..55_000u64)
        .map(|t| trade(t + 1, 100, 1, NativeBuy))
        .collect();
    assert_eq!(bars.insert_trades(&batch).evicted, 0);
    assert_eq!(bars.datapoints.len(), 55_000);

    let insert = bars.insert_trades(&[trade(55_001, 100, 1, NativeBuy)]);
    assert_eq!(insert.evicted, 5_001);
    assert_eq!(bars.datapoints.len(), 50_000);
    assert_eq!(bars.first_trade(0), 5_001);
}

#[test]
fn one_batch_can_evict_more_bars_than_it_started_with() {
    let batch = |from: u64| -> Vec<Trade> {
        (from..from + 20)
            .map(|t| trade(t, 100, 1, NativeBuy))
            .collect()
    };
    let mut empty =
        TickAggr::new(TickCount(1), step(), step(), SizeUnit::Base, &[]).with_max_history(3);
    empty.insert_trades(&batch(1));
    let firsts: Vec<usize> = empty.datapoints.iter().map(|bar| bar.first_trade).collect();
    assert_eq!(firsts, [17, 18, 19]);

    let mut seeded =
        TickAggr::new(TickCount(1), step(), step(), SizeUnit::Base, &[]).with_max_history(3);
    seeded.insert_trades(&[trade(1, 100, 1, NativeBuy), trade(2, 100, 1, NativeBuy)]);
    seeded.insert_trades(&batch(100));
    let firsts: Vec<usize> = seeded
        .datapoints
        .iter()
        .map(|bar| bar.first_trade)
        .collect();
    assert_eq!(firsts, [19, 20, 21]);
    for bar in &seeded.datapoints {
        assert_eq!(bar.tick_count, 1);
        assert_eq!(bar.base_volume.units, BarQty::whole(1).units());
    }
}
