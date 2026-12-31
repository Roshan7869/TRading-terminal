//! Walls and iceberg candidates for a candle chart, from the same book and
//! trades as the heatmap. The rules are the ladder's `LiquidityTracker`; this
//! keeps a record of what it listed, so a mark outlives the tracker's window.
//! Held in memory only.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Formatter};

use exchange::{
    Trade, UnixMs,
    depth::Depth,
    unit::{Price, PriceStep, Qty},
};

use super::liquidity_grid::BookRange;
use crate::panel::ladder::{GroupedDepth, Side};
use crate::panel::liquidity::{IcebergCandidate, LiquidityTracker, Wall, WallState};

/// Most marks kept. The oldest by `last_seen` go first.
pub const MAX_MARKS: usize = 2_000;
/// Fewest rows the range should hold. Walls are judged against the median row,
/// so a coarse chart row on a low-priced market would hide them.
const MIN_RANGE_ROWS: i64 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkFate {
    /// The tracker still lists it.
    Standing,
    Ended(WallState),
    /// Lost before its end was seen, or the feed broke while it stood.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkKind {
    Wall {
        average: Qty,
        peak: Qty,
        traded: Qty,
        /// Share of the peak removed without trades, 0 to 10,000.
        pulled_bps: u16,
    },
    Iceberg {
        traded: Qty,
        max_displayed: Qty,
        refills: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiquidityMark {
    pub is_bid: bool,
    pub price: Price,
    pub first_seen: UnixMs,
    pub last_seen: UnixMs,
    pub fate: MarkFate,
    pub kind: MarkKind,
}

/// Identity of a mark: its kind, side, price and first sighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MarkKey {
    iceberg: bool,
    is_bid: bool,
    price: Price,
    first_seen: UnixMs,
}

pub struct LiquidityMarks {
    tracker: LiquidityTracker,
    bids: GroupedDepth,
    asks: GroupedDepth,
    /// The chart's row step.
    step: PriceStep,
    min_tick: PriceStep,
    /// The step in use: the chart's, or a finer one where that is too coarse.
    /// Chosen at the first book.
    rows: Option<PriceStep>,
    range_bps: u16,
    wall_multiple: u32,
    /// First sighting of each candidate listed now, by side and price.
    iceberg_first: BTreeMap<(bool, Price), UnixMs>,
    marks: BTreeMap<MarkKey, LiquidityMark>,
    last_time: Option<UnixMs>,
    version: u64,
}

impl Debug for LiquidityMarks {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiquidityMarks")
            .field("step", &self.step)
            .field("range_bps", &self.range_bps)
            .field("wall_multiple", &self.wall_multiple)
            .field("marks", &self.marks.len())
            .finish_non_exhaustive()
    }
}

impl LiquidityMarks {
    pub fn new(step: PriceStep, range_bps: u16, wall_multiple: u32) -> Self {
        let wall_multiple = wall_multiple.max(2);
        let mut tracker = LiquidityTracker::default();
        tracker.set_wall_multiple(wall_multiple);
        Self {
            tracker,
            bids: GroupedDepth::new(),
            asks: GroupedDepth::new(),
            step,
            min_tick: step,
            rows: None,
            range_bps: range_bps.max(1),
            wall_multiple,
            iceberg_first: BTreeMap::new(),
            marks: BTreeMap::new(),
            last_time: None,
            version: 0,
        }
    }

    /// Lets the rows be finer than the chart's, down to `min_tick`.
    pub fn with_min_tick(mut self, min_tick: PriceStep) -> Self {
        self.min_tick = PriceStep {
            units: min_tick.units.clamp(1, self.step.units.max(1)),
        };
        self
    }

    /// The step the marks are measured in.
    pub fn row_step(&self) -> PriceStep {
        self.rows.unwrap_or(self.step)
    }

    fn choose_rows(&self, range: BookRange) -> PriceStep {
        let widest = range.span() / MIN_RANGE_ROWS;
        if self.step.units <= widest {
            return self.step;
        }
        let ticks = (widest / self.min_tick.units).max(1);
        PriceStep {
            units: (ticks * self.min_tick.units).min(self.step.units),
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn marks(&self) -> impl Iterator<Item = &LiquidityMark> {
        self.marks.values()
    }

    /// Restarts on a new row step: the marks were measured in other rows.
    pub fn set_step(&mut self, step: PriceStep) {
        if self.step != step {
            self.step = step;
            self.clear();
        }
    }

    pub fn set_range_bps(&mut self, range_bps: u16) {
        let range_bps = range_bps.max(1);
        if self.range_bps != range_bps {
            self.range_bps = range_bps;
            self.break_now();
            self.rows = None;
        }
    }

    pub fn set_wall_multiple(&mut self, multiple: u32) {
        let multiple = multiple.max(2);
        if self.wall_multiple != multiple {
            self.wall_multiple = multiple;
            self.tracker.set_wall_multiple(multiple);
            self.break_now();
        }
    }

    /// Forgets the tracker and every mark.
    pub fn clear(&mut self) {
        self.tracker.clear();
        self.iceberg_first.clear();
        self.marks.clear();
        self.last_time = None;
        self.rows = None;
        self.version += 1;
    }

    /// Feeds one book, within the range and on the step. Like the grid, a
    /// one-sided or crossed book breaks the tracker and an older book is
    /// ignored.
    pub fn on_book(&mut self, depth: &Depth, time: UnixMs) {
        let Some(range) = BookRange::from_book(depth, self.range_bps) else {
            self.break_now();
            return;
        };
        if self.last_time.is_some_and(|last| time < last) {
            return;
        }
        let bids: BTreeMap<Price, Qty> = range
            .bids(depth)
            .filter(|(_, qty)| qty.units > 0)
            .map(|(price, qty)| (*price, *qty))
            .collect();
        let asks: BTreeMap<Price, Qty> = range
            .asks(depth)
            .filter(|(_, qty)| qty.units > 0)
            .map(|(price, qty)| (*price, *qty))
            .collect();
        let step = match self.rows {
            Some(step) => step,
            None => *self.rows.insert(self.choose_rows(range)),
        };
        self.bids.regroup_from_raw(&bids, Side::Bid, step);
        self.asks.regroup_from_raw(&asks, Side::Ask, step);
        self.tracker
            .on_book(&self.bids.orders, &self.asks.orders, time);
        self.last_time = Some(time);
    }

    pub fn on_trades(&mut self, trades: &[Trade]) {
        self.tracker.on_trades(trades, self.row_step());
    }

    /// The feed lost its continuity. Standing marks become unknown; the ended
    /// ones stay as they were.
    pub fn break_now(&mut self) {
        let mut changed = self.sync();
        for mark in self.marks.values_mut() {
            if mark.fate == MarkFate::Standing {
                mark.fate = MarkFate::Unknown;
                changed = true;
            }
        }
        self.iceberg_first.clear();
        self.tracker.reset();
        if changed {
            self.version += 1;
        }
    }

    /// Copies what the tracker lists into the record.
    pub fn refresh(&mut self) {
        if self.sync() {
            self.version += 1;
        }
    }

    /// Returns whether any mark changed.
    fn sync(&mut self) -> bool {
        let mut changed = false;
        let Some(now) = self.last_time else {
            return self.trim();
        };
        let mut listed = BTreeSet::new();

        let walls: Vec<(MarkKey, LiquidityMark)> = self
            .tracker
            .walls()
            .map(|wall| {
                let key = MarkKey {
                    iceberg: false,
                    is_bid: wall.is_bid,
                    price: wall.price,
                    first_seen: wall.first_seen,
                };
                (key, wall_mark(wall))
            })
            .collect();
        for (key, fresh) in walls {
            listed.insert(key);
            changed |= self.upsert(key, fresh);
        }

        let candidates: Vec<IcebergCandidate> = self.tracker.icebergs().collect();
        for candidate in candidates {
            let first_seen = *self
                .iceberg_first
                .entry((candidate.is_bid, candidate.price))
                .or_insert(now);
            let key = MarkKey {
                iceberg: true,
                is_bid: candidate.is_bid,
                price: candidate.price,
                first_seen,
            };
            listed.insert(key);
            changed |= self.upsert(key, iceberg_mark(&candidate, first_seen, now));
        }
        // A candidate that dropped out and comes back is a new mark.
        self.iceberg_first.retain(|(is_bid, price), first_seen| {
            listed.contains(&MarkKey {
                iceberg: true,
                is_bid: *is_bid,
                price: *price,
                first_seen: *first_seen,
            })
        });

        for (key, mark) in &mut self.marks {
            if mark.fate == MarkFate::Standing && !listed.contains(key) {
                mark.fate = MarkFate::Unknown;
                changed = true;
            }
        }

        changed |= self.trim();
        changed
    }

    /// Writes a listed mark. An unknown mark never changes back.
    fn upsert(&mut self, key: MarkKey, fresh: LiquidityMark) -> bool {
        match self.marks.get_mut(&key) {
            Some(mark) if mark.fate == MarkFate::Unknown => false,
            Some(mark) => {
                let changed = *mark != fresh;
                *mark = fresh;
                changed
            }
            None => {
                self.marks.insert(key, fresh);
                true
            }
        }
    }

    fn trim(&mut self) -> bool {
        if self.marks.len() <= MAX_MARKS {
            return false;
        }
        let excess = self.marks.len() - MAX_MARKS;
        let mut order: Vec<(UnixMs, MarkKey)> = self
            .marks
            .iter()
            .map(|(key, mark)| (mark.last_seen, *key))
            .collect();
        order.select_nth_unstable(excess - 1);
        for (_, key) in order.into_iter().take(excess) {
            self.marks.remove(&key);
        }
        true
    }
}

fn wall_mark(wall: &Wall) -> LiquidityMark {
    let fate = match wall.state() {
        WallState::Active => MarkFate::Standing,
        state => MarkFate::Ended(state),
    };
    LiquidityMark {
        is_bid: wall.is_bid,
        price: wall.price,
        first_seen: wall.first_seen,
        last_seen: wall.last_seen,
        fate,
        kind: MarkKind::Wall {
            average: wall.average(),
            peak: wall.peak,
            traded: wall.traded,
            pulled_bps: pulled_bps(wall.pulled(), wall.peak),
        },
    }
}

fn iceberg_mark(
    candidate: &IcebergCandidate,
    first_seen: UnixMs,
    last_seen: UnixMs,
) -> LiquidityMark {
    LiquidityMark {
        is_bid: candidate.is_bid,
        price: candidate.price,
        first_seen,
        last_seen,
        fate: MarkFate::Standing,
        kind: MarkKind::Iceberg {
            traded: candidate.traded,
            max_displayed: candidate.max_displayed,
            refills: candidate.refills,
        },
    }
}

fn pulled_bps(pulled: Qty, peak: Qty) -> u16 {
    if peak.units <= 0 {
        return 0;
    }
    let bps = i128::from(pulled.units) * 10_000 / i128::from(peak.units);
    bps.clamp(0, 10_000) as u16
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use exchange::unit::Price;

    fn price(p: f64) -> Price {
        Price::from_f64(p)
    }

    fn qty(q: f64) -> Qty {
        Qty::from_f64(q)
    }

    fn step() -> PriceStep {
        PriceStep {
            units: price(1.0).units,
        }
    }

    fn marks() -> LiquidityMarks {
        LiquidityMarks::new(step(), 500, 5)
    }

    /// Bids 96 to 100 and asks 101 to 105, one lot each, inside 5 % of the
    /// mid at 100.5. Overrides set (or with zero, remove) a level.
    fn depth(overrides: &[(f64, f64)]) -> Depth {
        let mut bids: BTreeMap<Price, Qty> = (96..=100)
            .map(|p| (price(f64::from(p)), qty(1.0)))
            .collect();
        let mut asks: BTreeMap<Price, Qty> = (101..=105)
            .map(|p| (price(f64::from(p)), qty(1.0)))
            .collect();
        for &(p, q) in overrides {
            let book = if p < 100.5 { &mut bids } else { &mut asks };
            if q > 0.0 {
                book.insert(price(p), qty(q));
            } else {
                book.remove(&price(p));
            }
        }
        Depth { bids, asks }
    }

    fn book(marks: &mut LiquidityMarks, time: u64, overrides: &[(f64, f64)]) {
        marks.on_book(&depth(overrides), UnixMs::new(time));
    }

    fn sell(marks: &mut LiquidityMarks, time: u64, at: f64, size: f64) {
        marks.on_trades(&[Trade::native(UnixMs::new(time), true, price(at), qty(size))]);
    }

    /// A 20 lot bid at 98, held from 0 to 6 s.
    fn standing_wall(marks: &mut LiquidityMarks) {
        for time in (0..=6_000).step_by(1_000) {
            book(marks, time, &[(98.0, 20.0)]);
        }
    }

    fn mark_at(marks: &LiquidityMarks, is_bid: bool, at: f64) -> LiquidityMark {
        *marks
            .marks()
            .find(|mark| mark.is_bid == is_bid && mark.price == price(at))
            .expect("mark at price")
    }

    fn wall_kind(mark: &LiquidityMark) -> (Qty, Qty, Qty, u16) {
        match mark.kind {
            MarkKind::Wall {
                average,
                peak,
                traded,
                pulled_bps,
            } => (average, peak, traded, pulled_bps),
            other => panic!("not a wall: {other:?}"),
        }
    }

    #[test]
    fn a_coarse_chart_row_is_refined_so_walls_still_show() {
        // One chart row of 25 dollars would hold the whole 5 % range.
        let coarse = PriceStep {
            units: step().units * 25,
        };
        let mut plain = LiquidityMarks::new(coarse, 500, 5);
        standing_wall(&mut plain);
        plain.refresh();
        assert_eq!(plain.marks().count(), 0);

        let mut refined = LiquidityMarks::new(coarse, 500, 5).with_min_tick(step());
        standing_wall(&mut refined);
        refined.refresh();
        assert_eq!(refined.row_step(), step());
        assert_eq!(mark_at(&refined, true, 98.0).fate, MarkFate::Standing);

        // A chart row that is fine enough is kept, so marks sit on footprint rows.
        let cents = PriceStep {
            units: step().units / 10,
        };
        let mut fine = LiquidityMarks::new(cents, 500, 5).with_min_tick(PriceStep {
            units: step().units / 100,
        });
        standing_wall(&mut fine);
        assert_eq!(fine.row_step(), cents);
    }

    #[test]
    fn a_wall_is_listed_once_it_has_stood_five_seconds() {
        let mut m = marks();
        for time in (0..=4_000).step_by(1_000) {
            book(&mut m, time, &[(98.0, 20.0)]);
        }
        m.refresh();
        assert_eq!(m.marks().count(), 0);

        book(&mut m, 5_000, &[(98.0, 20.0)]);
        book(&mut m, 6_000, &[(98.0, 20.0)]);
        m.refresh();
        let mark = mark_at(&m, true, 98.0);
        assert_eq!(mark.fate, MarkFate::Standing);
        assert_eq!(mark.first_seen, UnixMs::new(1_000));
        assert_eq!(mark.last_seen, UnixMs::new(6_000));
        assert_eq!(wall_kind(&mark), (qty(20.0), qty(20.0), Qty::ZERO, 0),);
    }

    #[test]
    fn a_wall_removed_by_trades_is_consumed_and_one_removed_bare_is_withdrawn() {
        let mut m = marks();
        standing_wall(&mut m);
        // The trade may print a moment after the book that shows the decrease.
        book(&mut m, 6_100, &[(98.0, 0.0)]);
        sell(&mut m, 6_100, 98.0, 18.0);
        m.refresh();
        let consumed = mark_at(&m, true, 98.0);
        assert_eq!(consumed.fate, MarkFate::Ended(WallState::Consumed));
        // 2 of the 20 lots went without a trade.
        assert_eq!(
            wall_kind(&consumed),
            (qty(20.0), qty(20.0), qty(18.0), 1_000)
        );

        let mut m = marks();
        standing_wall(&mut m);
        book(&mut m, 6_100, &[(98.0, 1.0)]);
        m.refresh();
        let withdrawn = mark_at(&m, true, 98.0);
        assert_eq!(withdrawn.fate, MarkFate::Ended(WallState::Withdrawn));
        assert_eq!(wall_kind(&withdrawn).3, 9_500);
    }

    #[test]
    fn a_late_trade_turns_a_withdrawn_wall_into_a_consumed_one() {
        let mut m = marks();
        standing_wall(&mut m);
        book(&mut m, 6_100, &[(98.0, 0.0)]);
        m.refresh();
        assert_eq!(
            mark_at(&m, true, 98.0).fate,
            MarkFate::Ended(WallState::Withdrawn)
        );
        sell(&mut m, 6_150, 98.0, 20.0);
        m.refresh();
        assert_eq!(
            mark_at(&m, true, 98.0).fate,
            MarkFate::Ended(WallState::Consumed)
        );
    }

    #[test]
    fn a_break_makes_standing_marks_unknown_and_keeps_ended_ones() {
        let mut m = marks();
        for time in (0..=6_000).step_by(1_000) {
            book(&mut m, time, &[(98.0, 20.0), (97.0, 20.0)]);
        }
        book(&mut m, 6_100, &[(98.0, 0.0), (97.0, 20.0)]);
        m.refresh();
        assert_eq!(
            mark_at(&m, true, 98.0).fate,
            MarkFate::Ended(WallState::Withdrawn)
        );
        assert_eq!(mark_at(&m, true, 97.0).fate, MarkFate::Standing);
        let version = m.version();

        m.break_now();
        assert_eq!(mark_at(&m, true, 97.0).fate, MarkFate::Unknown);
        assert_eq!(
            mark_at(&m, true, 98.0).fate,
            MarkFate::Ended(WallState::Withdrawn)
        );
        assert!(m.version() > version);

        // A book after the break restarts the tracker: the unknown mark stays unknown.
        for time in (7_000..=13_000).step_by(1_000) {
            book(&mut m, time, &[(97.0, 20.0)]);
        }
        m.refresh();
        assert_eq!(mark_at(&m, true, 97.0).fate, MarkFate::Unknown);
    }

    #[test]
    fn a_one_sided_book_breaks_the_marks() {
        let mut m = marks();
        standing_wall(&mut m);
        m.refresh();
        assert_eq!(mark_at(&m, true, 98.0).fate, MarkFate::Standing);

        let asks_only = Depth {
            bids: BTreeMap::new(),
            asks: depth(&[]).asks,
        };
        m.on_book(&asks_only, UnixMs::new(6_500));
        assert_eq!(mark_at(&m, true, 98.0).fate, MarkFate::Unknown);
    }

    /// One round of the tracker's refill pattern on the 100 bid: the book
    /// shows 5, a 4 lot sell lands, the level drops to 1 and comes back.
    fn refill_rounds(m: &mut LiquidityMarks, start: u64, rounds: u64) {
        for round in 0..rounds {
            let time = start + 1_000 + round * 2_000;
            book(m, time - 100, &[(100.0, 5.0)]);
            sell(m, time, 100.0, 4.0);
            book(m, time, &[(100.0, 1.0)]);
            book(m, time + 100, &[(100.0, 5.0)]);
            m.refresh();
        }
    }

    fn iceberg_marks(m: &LiquidityMarks) -> Vec<LiquidityMark> {
        m.marks()
            .filter(|mark| matches!(mark.kind, MarkKind::Iceberg { .. }))
            .copied()
            .collect()
    }

    #[test]
    fn an_iceberg_candidate_is_listed_and_a_relisting_is_a_new_mark() {
        let mut m = marks();
        book(&mut m, 0, &[(100.0, 5.0)]);
        refill_rounds(&mut m, 0, 4);

        let first = iceberg_marks(&m);
        assert_eq!(first.len(), 1);
        let mark = first[0];
        assert_eq!(mark.fate, MarkFate::Standing);
        assert!(mark.is_bid);
        assert_eq!(mark.price, price(100.0));
        assert_eq!(
            mark.kind,
            MarkKind::Iceberg {
                traded: qty(16.0),
                max_displayed: qty(5.0),
                refills: 4,
            }
        );

        // The level leaves the book for longer than a refill: the candidate ends.
        book(&mut m, 9_000, &[(100.0, 0.0)]);
        book(&mut m, 11_000, &[(100.0, 0.0)]);
        m.refresh();
        let gone = iceberg_marks(&m);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].fate, MarkFate::Unknown);

        // A new run at the same price is a new mark.
        book(&mut m, 20_000, &[(100.0, 5.0)]);
        refill_rounds(&mut m, 20_000, 4);
        let all = iceberg_marks(&m);
        assert_eq!(all.len(), 2);
        let standing: Vec<_> = all
            .iter()
            .filter(|mark| mark.fate == MarkFate::Standing)
            .collect();
        assert_eq!(standing.len(), 1);
        assert!(standing[0].first_seen > first[0].first_seen);
    }

    #[test]
    fn the_record_is_capped_and_the_least_recent_marks_go_first() {
        let mut m = marks();
        let total = MAX_MARKS as u64 + 5;
        for i in 0..total {
            let key = MarkKey {
                iceberg: false,
                is_bid: true,
                price: price(90.0),
                first_seen: UnixMs::new(i),
            };
            m.marks.insert(
                key,
                LiquidityMark {
                    is_bid: true,
                    price: price(90.0),
                    first_seen: UnixMs::new(i),
                    last_seen: UnixMs::new(i),
                    fate: MarkFate::Ended(WallState::Consumed),
                    kind: MarkKind::Wall {
                        average: qty(1.0),
                        peak: qty(1.0),
                        traded: qty(1.0),
                        pulled_bps: 0,
                    },
                },
            );
        }
        m.refresh();
        assert_eq!(m.marks().count(), MAX_MARKS);
        assert!(m.marks().all(|mark| mark.last_seen.as_u64() >= 5));
    }

    #[test]
    fn a_new_step_clears_everything_and_the_same_step_does_not() {
        let mut m = marks();
        standing_wall(&mut m);
        m.refresh();
        assert_eq!(m.marks().count(), 1);

        m.set_step(step());
        assert_eq!(m.marks().count(), 1);

        m.set_step(PriceStep {
            units: price(2.0).units,
        });
        assert_eq!(m.marks().count(), 0);
        // The tracker starts again: a new book only sets the baseline.
        book(&mut m, 7_000, &[(98.0, 20.0)]);
        book(&mut m, 8_000, &[(98.0, 20.0)]);
        m.refresh();
        assert_eq!(m.marks().count(), 0);
    }

    #[test]
    fn a_huge_order_outside_the_range_is_not_a_wall() {
        let mut m = marks();
        for time in (0..=6_000).step_by(1_000) {
            book(&mut m, time, &[(98.0, 20.0), (50.0, 100.0), (150.0, 100.0)]);
        }
        m.refresh();
        assert_eq!(m.marks().count(), 1);
        assert_eq!(mark_at(&m, true, 98.0).fate, MarkFate::Standing);
    }

    #[test]
    fn pulled_share_is_of_the_peak_and_stays_in_range() {
        assert_eq!(pulled_bps(qty(5.0), qty(20.0)), 2_500);
        assert_eq!(pulled_bps(qty(30.0), qty(20.0)), 10_000);
        assert_eq!(pulled_bps(qty(-3.0), qty(20.0)), 0);
        assert_eq!(pulled_bps(qty(3.0), Qty::ZERO), 0);
    }

    #[test]
    fn version_moves_when_marks_change_and_on_clear() {
        let mut m = marks();
        let start = m.version();
        standing_wall(&mut m);
        m.refresh();
        let listed = m.version();
        assert!(listed > start);
        m.refresh();
        assert_eq!(m.version(), listed);
        m.clear();
        assert!(m.version() > listed);
        assert_eq!(m.marks().count(), 0);
    }
}
