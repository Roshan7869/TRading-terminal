use super::*;
use crate::chart::kline::studies::volume_profile::ProfileLevel;
use exchange::Volume;

fn step() -> PriceStep {
    PriceStep {
        units: Price::from_f64(1.0).units,
    }
}

fn price(value: i64) -> Price {
    Price::from_f64(value as f64)
}

fn qty(value: i64) -> Qty {
    Qty::from_f64(value as f64)
}

fn profile(volumes: &[i64]) -> ProfileDistribution {
    ProfileDistribution {
        levels: volumes
            .iter()
            .enumerate()
            .filter(|(_, volume)| **volume > 0)
            .map(|(index, &volume)| ProfileLevel {
                price: price(100 + index as i64),
                positive_qty: qty(volume),
                negative_qty: Qty::ZERO,
            })
            .collect(),
        price_step: step(),
        ..ProfileDistribution::default()
    }
}

fn nodes(volumes: &[i64]) -> Vec<(Price, NodeKind)> {
    volume_nodes(&profile(volumes), NodeSettings::default())
        .into_iter()
        .map(|node| (node.price, node.kind))
        .collect()
}

#[test]
fn two_peaks_give_two_high_nodes_and_the_valley_between_them() {
    assert_eq!(
        nodes(&[1, 5, 30, 5, 0, 0, 0, 5, 30, 5, 1]),
        vec![
            (price(102), NodeKind::High),
            (price(105), NodeKind::Low),
            (price(108), NodeKind::High),
        ]
    );
}

#[test]
fn shallow_valleys_small_peaks_and_tiny_profiles_give_no_extra_nodes() {
    // The dip stays above 35% of the peaks.
    let shallow = nodes(&[10, 30, 30, 30, 20, 30, 30, 30, 10]);
    assert!(shallow.iter().all(|(_, kind)| *kind == NodeKind::High));
    // The second bump is under 60% of the peak.
    assert_eq!(
        nodes(&[0, 1, 90, 90, 90, 1, 1, 9, 9, 9, 1]),
        vec![(price(103), NodeKind::High)]
    );
    assert!(nodes(&[1, 9, 1, 1]).is_empty());
    assert!(nodes(&[]).is_empty());
}

#[test]
fn a_plateau_gives_one_node_at_its_middle() {
    assert_eq!(nodes(&[5; 7]), vec![(price(103), NodeKind::High)]);
}

/// A bar with its classified trades as `(price, buy, sell)`.
type TradeBar = (Kline, Vec<(Price, Qty, Qty)>);

#[derive(Default)]
struct Bars(Vec<TradeBar>);

impl BarSource for Bars {
    fn bar_count(&self) -> usize {
        self.0.len()
    }

    fn bar(&self, index: usize) -> Option<Kline> {
        self.0.get(index).map(|(bar, _)| *bar)
    }

    fn visit_trades(&self, index: usize, visit: &mut dyn FnMut(Price, Qty, Qty)) {
        for &(price, buy, sell) in self.0.get(index).into_iter().flat_map(|(_, t)| t) {
            visit(price, buy, sell);
        }
    }
}

/// A flat bar at `at` whose trades cover `traded` of its `volume`.
fn bar(time: u64, at: i64, volume: i64, traded: i64) -> (Kline, Vec<(Price, Qty, Qty)>) {
    let kline = Kline {
        time: UnixMs::new(time),
        open: price(at),
        high: price(at),
        low: price(at),
        close: price(at),
        volume: Volume::TotalOnly(qty(volume)),
    };
    (kline, vec![(price(at), qty(traded), Qty::ZERO)])
}

#[test]
fn range_profile_uses_trades_only_when_every_bar_is_covered() {
    let mut bars = Bars(vec![bar(1, 100, 10, 10), bar(2, 101, 20, 20)]);
    let mut builder = RangeProfileBuilder::default();
    let full = builder.build(&bars, 0, 1, step(), 0).unwrap();
    assert_eq!(full.basis, ProfileBasis::Trades);
    assert_eq!(full.distribution.poc.unwrap().price, price(101));

    bars.0.push(bar(3, 102, 50, 1));
    let partial = builder.build(&bars, 0, 2, step(), 0).unwrap();
    assert_eq!(partial.basis, ProfileBasis::CandleApproximation);
    assert_eq!(partial.distribution.total_volume(), qty(80));
}

#[test]
fn range_profile_appends_without_reprocessing_and_rebuilds_on_history_change() {
    let mut bars = Bars((0..10).map(|i| bar(i, 100, 1, 1)).collect());
    let mut builder = RangeProfileBuilder::default();
    builder.build(&bars, 0, 9, step(), 0).unwrap();
    assert_eq!(builder.bars_processed, 9);

    bars.0.push(bar(10, 100, 1, 1));
    let appended = builder.build(&bars, 0, 10, step(), 0).unwrap();
    assert_eq!(builder.bars_processed, 10);
    assert_eq!(appended.distribution.total_volume(), qty(11));

    builder.build(&bars, 0, 10, step(), 1).unwrap();
    assert_eq!(builder.bars_processed, 20);
    assert!(builder.build(&bars, 5, 20, step(), 1).is_none());
}

#[test]
fn vwap_matches_the_direct_calculation_and_updates_incrementally() {
    let mut bars = Bars(vec![
        bar(1, 500, 99, 0),
        bar(2, 100, 1, 0),
        bar(3, 104, 3, 0),
    ]);
    let mut vwap = AnchoredVwap::default();
    let points = vwap.update(&bars, 1, 0);
    assert_eq!(points.len(), 2);
    let last = points[1].unwrap();
    assert!((last.vwap - 103.0).abs() < 1e-9);
    assert!((last.deviation - 3.0f64.sqrt()).abs() < 1e-9);
    drop(points);

    // The forming bar changing must not be counted twice.
    bars.0[2] = bar(3, 104, 1, 0);
    assert!((vwap.update(&bars, 1, 0)[1].unwrap().vwap - 102.0).abs() < 1e-9);
    bars.0.push(bar(4, 102, 2, 0));
    let points = vwap.update(&bars, 1, 0);
    assert_eq!(points.len(), 3);
    assert!((points[2].unwrap().vwap - 102.0).abs() < 1e-9);
    assert_eq!(vwap.bars_processed, 2);
}

#[test]
fn vwap_without_volume_has_no_value() {
    let bars = Bars(vec![bar(1, 100, 0, 0), bar(2, 101, 0, 0)]);
    let points = AnchoredVwap::default().update(&bars, 0, 0);
    assert_eq!(points.as_slice(), &[None, None]);
    assert!(AnchoredVwap::default().update(&bars, 7, 0).is_empty());
}

#[test]
fn developing_points_never_look_ahead() {
    let mut bars = Bars(vec![bar(1, 100, 5, 5), bar(2, 101, 3, 3)]);
    let mut developing = DevelopingProfile::default();
    let early = developing.update(&bars, 0, step(), false, 70, 0).to_vec();
    assert_eq!(early[0].poc, price(100));
    assert_eq!(early[1].poc, price(100));

    bars.0.push(bar(3, 101, 9, 9));
    let later = developing.update(&bars, 0, step(), false, 70, 0);
    assert_eq!(later[..2], early[..]);
    assert_eq!(later[2].poc, price(101));
    assert_eq!(later.len(), 3);
    assert_eq!(developing.bars_processed, 2);
}

#[test]
fn equal_volume_rows_pick_the_higher_poc_and_the_value_area_is_contiguous() {
    let mut accumulator = ProfileAccumulator::new(step());
    for (at, volume) in [(100, 5), (101, 1), (102, 1), (103, 5)] {
        accumulator.add_volume(price(at), qty(volume), Qty::ZERO);
    }
    let distribution = accumulator.finish().unwrap();
    assert_eq!(distribution.poc.unwrap().price, price(103));
    let area = distribution.value_area(70).unwrap();
    // Reaching the far 5-lot row takes every row between it and the POC.
    assert_eq!((area.val, area.vah), (price(100), price(103)));
    assert_eq!(area.volume, qty(12));
}

#[test]
fn current_period_starts_at_the_bar_that_opens_the_latest_period() {
    let bars = Bars(vec![
        bar(0, 100, 1, 1),
        bar(500, 100, 1, 1),
        bar(1_000, 100, 1, 1),
        bar(1_500, 100, 1, 1),
        bar(2_000, 100, 1, 1),
    ]);
    assert_eq!(current_period_first_index(&bars, 1_000), Some(4));
    assert_eq!(current_period_first_index(&bars, 2_000), Some(4));
    assert_eq!(current_period_first_index(&bars, 10_000), Some(0));
}

#[test]
fn current_period_is_empty_without_bars_and_skips_bars_of_earlier_periods() {
    assert_eq!(current_period_first_index(&Bars(Vec::new()), 1_000), None);
    let bars = Bars(vec![
        bar(0, 100, 1, 1),
        bar(999, 100, 1, 1),
        bar(1_000, 100, 1, 1),
    ]);
    assert_eq!(current_period_first_index(&bars, 1_000), Some(2));
    let bars = Bars(vec![
        bar(0, 100, 1, 1),
        bar(1_000, 100, 1, 1),
        bar(1_001, 100, 1, 1),
    ]);
    assert_eq!(current_period_first_index(&bars, 1_000), Some(1));
}
