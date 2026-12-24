//! Multi-level order-flow imbalance and its price impact, after Cont,
//! Cucuringu and Zhang, "Cross-impact of order flow imbalance in equity
//! markets" (arXiv:2112.13213), equations 1 to 4.
//!
//! The paper integrates levels with fitted PCA weights. There are none here,
//! so levels are equal-weighted.

use exchange::{
    depth::Depth,
    unit::{Price, Qty},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub const FLOW_LEVELS: usize = 10;
/// Buckets in the rolling price-impact regression.
const IMPACT_WINDOW: usize = 60;
const IMPACT_MIN_SAMPLES: usize = 20;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OfiLevels {
    One,
    Five,
    #[default]
    Ten,
}

impl OfiLevels {
    pub const ALL: [Self; 3] = [Self::One, Self::Five, Self::Ten];

    pub const fn count(self) -> usize {
        match self {
            Self::One => 1,
            Self::Five => 5,
            Self::Ten => FLOW_LEVELS,
        }
    }
}

impl std::fmt::Display for OfiLevels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::One => f.write_str("Level 1"),
            _ => write!(f, "Levels 1-{}", self.count()),
        }
    }
}

/// The best `FLOW_LEVELS` prices and sizes of each side, best first.
#[derive(Debug, Clone, Copy)]
pub struct LevelBook {
    bids: [(Price, Qty); FLOW_LEVELS],
    asks: [(Price, Qty); FLOW_LEVELS],
    /// Levels present on both sides.
    levels: usize,
}

impl LevelBook {
    /// `None` without a two-sided, uncrossed book.
    pub fn from_depth(depth: &Depth) -> Option<Self> {
        fn fill<'a>(
            levels: impl Iterator<Item = (&'a Price, &'a Qty)>,
        ) -> ([(Price, Qty); FLOW_LEVELS], usize) {
            let mut out = [(Price::from_units(0), Qty::ZERO); FLOW_LEVELS];
            let mut count = 0;
            for (slot, (price, qty)) in out
                .iter_mut()
                .zip(levels.filter(|(_, qty)| **qty > Qty::ZERO))
            {
                *slot = (*price, *qty);
                count += 1;
            }
            (out, count)
        }

        let (bids, bid_count) = fill(depth.bids.iter().rev());
        let (asks, ask_count) = fill(depth.asks.iter());
        let levels = bid_count.min(ask_count);
        (levels > 0 && bids[0].0 < asks[0].0).then_some(Self { bids, asks, levels })
    }

    /// Twice the mid, in price units.
    fn double_mid(&self) -> i64 {
        self.bids[0].0.units.saturating_add(self.asks[0].0.units)
    }
}

/// Flow accumulated between the books of one time bucket.
#[derive(Debug, Clone, Copy)]
pub struct BucketFlow {
    ofi: [i128; FLOW_LEVELS],
    /// Sum of bid plus ask size per level, over updates.
    size: [i128; FLOW_LEVELS],
    updates: u32,
    /// Levels every update in the bucket had.
    levels: usize,
    open: i64,
    close: i64,
}

impl BucketFlow {
    pub fn new(previous: &LevelBook) -> Self {
        Self {
            ofi: [0; FLOW_LEVELS],
            size: [0; FLOW_LEVELS],
            updates: 0,
            levels: FLOW_LEVELS,
            open: previous.double_mid(),
            close: previous.double_mid(),
        }
    }

    pub fn add(&mut self, previous: &LevelBook, next: &LevelBook) {
        let common = previous.levels.min(next.levels);
        for level in 0..common {
            let ((bid, bid_qty), (old_bid, old_bid_qty)) =
                (next.bids[level], previous.bids[level]);
            let ((ask, ask_qty), (old_ask, old_ask_qty)) =
                (next.asks[level], previous.asks[level]);
            let (q, old_q) = (i128::from(bid_qty.units), i128::from(old_bid_qty.units));
            let bid_flow = match bid.cmp(&old_bid) {
                std::cmp::Ordering::Greater => q,
                std::cmp::Ordering::Equal => q - old_q,
                std::cmp::Ordering::Less => -old_q,
            };
            let (q, old_q) = (i128::from(ask_qty.units), i128::from(old_ask_qty.units));
            let ask_flow = match ask.cmp(&old_ask) {
                std::cmp::Ordering::Greater => -old_q,
                std::cmp::Ordering::Equal => q - old_q,
                std::cmp::Ordering::Less => q,
            };
            self.ofi[level] += bid_flow - ask_flow;
            self.size[level] += i128::from(bid_qty.units) + i128::from(ask_qty.units);
        }
        self.levels = self.levels.min(common);
        self.updates += 1;
        self.close = next.double_mid();
    }

    /// Mean OFI of the levels over the mean one-sided size of those levels.
    /// `None` if any update lacked one of them.
    pub fn normalized(&self, levels: OfiLevels) -> Option<f64> {
        let count = levels.count();
        if self.updates == 0 || self.levels < count {
            return None;
        }
        let ofi = self.ofi[..count].iter().sum::<i128>() as f64 / count as f64;
        let size = self.size[..count].iter().sum::<i128>() as f64
            / (2.0 * f64::from(self.updates) * count as f64);
        (size > 0.0).then(|| ofi / size)
    }

    pub fn mid_change_ticks(&self, tick_units: i64) -> f64 {
        (self.close - self.open) as f64 / (2.0 * tick_units.max(1) as f64)
    }
}

/// Rolling least squares of mid change on normalised OFI over closed buckets.
#[derive(Debug, Default)]
pub struct PriceImpact {
    samples: VecDeque<Option<(f64, f64)>>,
}

impl PriceImpact {
    /// Adds a closed bucket. One without a complete OFI still takes its slot.
    pub fn push(&mut self, sample: Option<(f64, f64)>) {
        if self.samples.len() == IMPACT_WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// Ticks of mid change per unit of normalised OFI.
    pub fn slope(&self) -> Option<f64> {
        let samples = || self.samples.iter().flatten();
        let count = samples().count();
        if count < IMPACT_MIN_SAMPLES {
            return None;
        }
        let n = count as f64;
        let mean_x = samples().map(|(x, _)| x).sum::<f64>() / n;
        let mean_y = samples().map(|(_, y)| y).sum::<f64>() / n;
        let variance: f64 = samples().map(|(x, _)| (x - mean_x).powi(2)).sum();
        let covariance: f64 = samples().map(|(x, y)| (x - mean_x) * (y - mean_y)).sum();
        (variance > f64::EPSILON).then(|| covariance / variance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn book(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> LevelBook {
        let side = |levels: &[(f64, f64)]| -> BTreeMap<Price, Qty> {
            levels
                .iter()
                .map(|&(p, q)| (Price::from_f64(p), Qty::from_f64(q)))
                .collect()
        };
        LevelBook::from_depth(&Depth {
            bids: side(bids),
            asks: side(asks),
        })
        .expect("two-sided book")
    }

    fn normalized(previous: LevelBook, next: LevelBook, levels: OfiLevels) -> Option<f64> {
        let mut flow = BucketFlow::new(&previous);
        flow.add(&previous, &next);
        flow.normalized(levels)
    }

    #[test]
    fn level_flow_follows_the_paper_and_divides_by_average_size() {
        let base = book(&[(100.0, 4.0)], &[(101.0, 4.0)]);
        let one = |next| normalized(base, next, OfiLevels::One);
        // +2 at the bid, average size (6 + 4) / 2.
        assert_eq!(one(book(&[(100.0, 6.0)], &[(101.0, 4.0)])), Some(0.4));
        // A lost bid removes the previous size.
        assert_eq!(one(book(&[(99.0, 4.0)], &[(101.0, 4.0)])), Some(-1.0));
        // A retreating ask is demand by its previous size.
        assert_eq!(one(book(&[(100.0, 4.0)], &[(102.0, 4.0)])), Some(1.0));
        assert_eq!(one(base), Some(0.0));
    }

    #[test]
    fn deeper_levels_are_unknown_when_the_book_is_short_or_crossed() {
        let base = book(&[(100.0, 4.0)], &[(101.0, 4.0)]);
        assert_eq!(normalized(base, base, OfiLevels::Five), None);
        let crossed = Depth {
            bids: BTreeMap::from([(Price::from_f64(102.0), Qty::from_f64(1.0))]),
            asks: BTreeMap::from([(Price::from_f64(101.0), Qty::from_f64(1.0))]),
        };
        assert!(LevelBook::from_depth(&crossed).is_none());
    }

    #[test]
    fn impact_needs_samples_and_variance() {
        let mut impact = PriceImpact::default();
        for i in 0..19 {
            impact.push(Some((f64::from(i), 2.0 * f64::from(i) + 1.0)));
        }
        assert_eq!(impact.slope(), None);
        impact.push(None);
        assert_eq!(impact.slope(), None);
        impact.push(Some((19.0, 39.0)));
        assert!((impact.slope().expect("slope") - 2.0).abs() < 1e-9);

        let mut flat = PriceImpact::default();
        for _ in 0..60 {
            flat.push(Some((1.0, 3.0)));
        }
        assert_eq!(flat.slope(), None);
        // Old buckets roll out of the window.
        for _ in 0..60 {
            impact.push(None);
        }
        assert_eq!(impact.slope(), None);
    }
}
