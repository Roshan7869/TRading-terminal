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
