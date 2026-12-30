//! Causal level-1 order-flow imbalance (`OFI_k = ΔW_k - ΔV_k`) on a fixed native tick grid.
//!
//! Follows the Cont–Kukanov–Stoikov / Cont–Cucuringu–Zhang best-quote flow
//! decomposition using exact integer atomic units (`i128`) so size transitions
//! cannot overflow. Previous quote state and `unknown_ratio` are cleared to
//! `None` on [`UpdateCoverage::Gapped`] or disconnect so flow is never bridged
//! across a gap or session boundary.

use exchange::{
    UpdateCoverage,
    unit::{Price, PriceStep, Qty},
};
use std::cmp::Ordering;

/// Best bid and ask snapshot aligned to a fixed native price tick grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L1Quote {
    pub bid_px: Price,
    pub bid_qty: Qty,
    pub ask_px: Price,
    pub ask_qty: Qty,
}

/// One causal L1 OFI sample computed between two consecutive valid quotes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OfiSample {
    /// Bid-side contribution `ΔW_k` in atomic `Qty` units.
    pub delta_bid: i128,
    /// Ask-side contribution `ΔV_k` in atomic `Qty` units.
    pub delta_ask: i128,
    /// Order-flow imbalance `OFI_k = ΔW_k - ΔV_k` in atomic `Qty` units.
    pub ofi: i128,
    /// Share of volume with unknown aggressor side in `[0.0, 1.0]`.
    pub unknown_ratio: f64,
}

/// Stateful causal L1 OFI tracker on a fixed native tick grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct L1OfiTracker {
    tick_size: PriceStep,
    prev: Option<L1Quote>,
    unknown_ratio: Option<f64>,
}

impl L1OfiTracker {
    /// Creates an empty tracker for quotes snapped to `tick_size`.
    pub const fn new(tick_size: PriceStep) -> Self {
        Self {
            tick_size,
            prev: None,
            unknown_ratio: None,
        }
    }

    pub const fn tick_size(&self) -> PriceStep {
        self.tick_size
    }

    pub const fn prev(&self) -> Option<L1Quote> {
        self.prev
    }

    pub const fn unknown_ratio(&self) -> Option<f64> {
        self.unknown_ratio
    }

    pub const fn is_valid(&self) -> bool {
        self.prev.is_some() && self.unknown_ratio.is_some()
    }

    /// Clears previous quote state and `unknown_ratio` to `None`.
    pub fn reset(&mut self) {
        self.prev = None;
        self.unknown_ratio = None;
    }

    /// Resets state on stream disconnect so reconnect cannot bridge quotes.
    pub fn on_disconnect(&mut self) {
        self.reset();
    }

    /// Feeds one L1 quote with its coverage tag and `unknown_ratio` in `[0.0, 1.0]`.
    ///
    /// Returns `None` when seeding the first valid quote, after a snapshot
    /// resync, when a quote is stale/invalid, or after a gap resets state.
    pub fn update(
        &mut self,
        quote: L1Quote,
        coverage: UpdateCoverage,
        unknown_ratio: f64,
    ) -> Option<OfiSample> {
        match coverage {
            UpdateCoverage::Gapped => {
                self.reset();
                None
            }
            UpdateCoverage::Stale => None,
            UpdateCoverage::Snapshot => {
                let Some(normalized) = normalize_quote(quote, self.tick_size) else {
                    self.reset();
                    return None;
                };
                let Some(ratio) = sanitize_unknown_ratio(unknown_ratio) else {
                    self.reset();
                    return None;
                };
                self.prev = Some(normalized);
                self.unknown_ratio = Some(ratio);
                None
            }
            UpdateCoverage::Complete | UpdateCoverage::Partial => {
                let Some(normalized) = normalize_quote(quote, self.tick_size) else {
                    self.reset();
                    return None;
                };
                let Some(ratio) = sanitize_unknown_ratio(unknown_ratio) else {
                    self.reset();
                    return None;
                };
                let sample = self.prev.map(|prev| {
                    let (delta_bid, delta_ask, ofi) = l1_ofi_delta(prev, normalized);
                    OfiSample {
                        delta_bid,
                        delta_ask,
                        ofi,
                        unknown_ratio: ratio,
                    }
                });
                self.prev = Some(normalized);
                self.unknown_ratio = Some(ratio);
                sample
            }
        }
    }
}

/// Computes `unknown_qty / total_qty` clamped to `[0.0, 1.0]`.
///
/// Returns `0.0` when `total_qty` is zero or negative.
pub fn unknown_volume_ratio(unknown_qty: Qty, total_qty: Qty) -> f64 {
    if total_qty.units <= 0 {
        return 0.0;
    }
    let unknown = unknown_qty.units.clamp(0, total_qty.units);
    unknown as f64 / total_qty.units as f64
}

fn sanitize_unknown_ratio(unknown_ratio: f64) -> Option<f64> {
    (unknown_ratio.is_finite() && (0.0..=1.0).contains(&unknown_ratio)).then_some(unknown_ratio)
}

fn normalize_quote(quote: L1Quote, tick_size: PriceStep) -> Option<L1Quote> {
    if tick_size.units <= 0 || quote.bid_qty.units <= 0 || quote.ask_qty.units <= 0 {
        return None;
    }
    let bid_px = quote.bid_px.round_to_side_step(true, tick_size);
    let ask_px = quote.ask_px.round_to_side_step(false, tick_size);
    (bid_px < ask_px).then_some(L1Quote {
        bid_px,
        bid_qty: quote.bid_qty,
        ask_px,
        ask_qty: quote.ask_qty,
    })
}

fn l1_ofi_delta(prev: L1Quote, next: L1Quote) -> (i128, i128, i128) {
    let bid_qty = i128::from(next.bid_qty.units);
    let prev_bid_qty = i128::from(prev.bid_qty.units);
    let delta_bid = match next.bid_px.cmp(&prev.bid_px) {
        Ordering::Greater => bid_qty,
        Ordering::Equal => bid_qty - prev_bid_qty,
        Ordering::Less => -prev_bid_qty,
    };

    let ask_qty = i128::from(next.ask_qty.units);
    let prev_ask_qty = i128::from(prev.ask_qty.units);
    let delta_ask = match next.ask_px.cmp(&prev.ask_px) {
        Ordering::Greater => -prev_ask_qty,
        Ordering::Equal => ask_qty - prev_ask_qty,
        Ordering::Less => ask_qty,
    };

    (delta_bid, delta_ask, delta_bid - delta_ask)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TICK_UNITS: i64 = 10_000_000_000; // 0.10 in 10^-11 atomic price units
    const TICK: PriceStep = PriceStep { units: TICK_UNITS };

    fn px(ticks: i64) -> Price {
        Price::from_units(ticks * TICK_UNITS)
    }

    fn qty(units: i64) -> Qty {
        Qty::from_units(units)
    }

    fn quote(bid_ticks: i64, bid_qty: i64, ask_ticks: i64, ask_qty: i64) -> L1Quote {
        L1Quote {
            bid_px: px(bid_ticks),
            bid_qty: qty(bid_qty),
            ask_px: px(ask_ticks),
            ask_qty: qty(ask_qty),
        }
    }

    #[test]
    fn positive_ofi_transitions() {
        let mut tracker = L1OfiTracker::new(TICK);
        assert!(!tracker.is_valid());
        assert_eq!(tracker.prev(), None);
        assert_eq!(tracker.unknown_ratio(), None);

        // Initial quote seeds baseline with no emitted sample.
        assert_eq!(
            tracker.update(quote(1000, 10, 1001, 8), UpdateCoverage::Complete, 0.0),
            None
        );
        assert!(tracker.is_valid());

        // Same prices, bid size increases: ΔW = +5, ΔV = 0, OFI = +5.
        let s1 = tracker
            .update(quote(1000, 15, 1001, 8), UpdateCoverage::Complete, 0.1)
            .expect("second quote emits OFI");
        assert_eq!((s1.delta_bid, s1.delta_ask, s1.ofi), (5, 0, 5));
        assert_eq!(s1.unknown_ratio, 0.1);
        assert_eq!(tracker.unknown_ratio(), Some(0.1));

        // Same prices, ask size pulled: ΔW = 0, ΔV = -5, OFI = +5.
        let s2 = tracker
            .update(quote(1000, 15, 1001, 3), UpdateCoverage::Complete, 0.2)
            .expect("ask pull emits positive OFI");
        assert_eq!((s2.delta_bid, s2.delta_ask, s2.ofi), (0, -5, 5));

        // Bid steps up and ask retreats: ΔW = +6, ΔV = -3, OFI = +9.
        let s3 = tracker
            .update(quote(1001, 6, 1002, 7), UpdateCoverage::Complete, 0.0)
            .expect("bid up and ask up emits positive OFI");
        assert_eq!((s3.delta_bid, s3.delta_ask, s3.ofi), (6, -3, 9));
        assert_eq!(tracker.prev(), Some(quote(1001, 6, 1002, 7)));
    }

    #[test]
    fn negative_and_zero_ofi_transitions() {
        let mut tracker = L1OfiTracker::new(TICK);
        assert_eq!(
            tracker.update(quote(1000, 10, 1002, 8), UpdateCoverage::Complete, 0.0),
            None
        );

        // Unchanged quote yields zero OFI.
        let flat = tracker
            .update(quote(1000, 10, 1002, 8), UpdateCoverage::Complete, 0.0)
            .expect("unchanged quote emits zero OFI");
        assert_eq!((flat.delta_bid, flat.delta_ask, flat.ofi), (0, 0, 0));

        // Same prices, bid size pulled: ΔW = -4, ΔV = 0, OFI = -4.
        let s1 = tracker
            .update(quote(1000, 6, 1002, 8), UpdateCoverage::Complete, 0.0)
            .expect("bid pull emits negative OFI");
        assert_eq!((s1.delta_bid, s1.delta_ask, s1.ofi), (-4, 0, -4));

        // Same prices, ask size added: ΔW = 0, ΔV = +5, OFI = -5.
        let s2 = tracker
            .update(quote(1000, 6, 1002, 13), UpdateCoverage::Complete, 0.0)
            .expect("ask add emits negative OFI");
        assert_eq!((s2.delta_bid, s2.delta_ask, s2.ofi), (0, 5, -5));

        // Bid drops a tick and ask steps down a tick: ΔW = -6, ΔV = +7, OFI = -13.
        let s3 = tracker
            .update(quote(999, 20, 1001, 7), UpdateCoverage::Complete, 0.25)
            .expect("bid drop and ask step down emits negative OFI");
        assert_eq!((s3.delta_bid, s3.delta_ask, s3.ofi), (-6, 7, -13));
        assert_eq!(s3.unknown_ratio, 0.25);
    }

    #[test]
    fn gap_and_disconnect_reset_state_to_none() {
        let mut tracker = L1OfiTracker::new(TICK);
        tracker.update(quote(1000, 10, 1001, 8), UpdateCoverage::Complete, 0.0);
        assert!(tracker.is_valid());

        // Gap clears previous quote and unknown_ratio immediately.
        assert_eq!(
            tracker.update(quote(1005, 50, 1006, 2), UpdateCoverage::Gapped, 0.5),
            None
        );
        assert!(!tracker.is_valid());
        assert_eq!(tracker.prev(), None);
        assert_eq!(tracker.unknown_ratio(), None);

        // First quote after gap only re-seeds baseline (no cross-gap delta).
        assert_eq!(
            tracker.update(quote(1005, 50, 1006, 2), UpdateCoverage::Complete, 0.0),
            None
        );
        assert!(tracker.is_valid());

        // Disconnect clears state just like a gap.
        tracker.on_disconnect();
        assert!(!tracker.is_valid());
        assert_eq!(tracker.prev(), None);
        assert_eq!(tracker.unknown_ratio(), None);

        assert_eq!(
            tracker.update(quote(1010, 12, 1011, 9), UpdateCoverage::Complete, 0.1),
            None
        );
        let resumed = tracker
            .update(quote(1010, 15, 1011, 9), UpdateCoverage::Complete, 0.1)
            .expect("post-disconnect second quote emits OFI");
        assert_eq!(resumed.ofi, 3);
    }

    #[test]
    fn snapshot_reseeds_and_stale_is_ignored() {
        let mut tracker = L1OfiTracker::new(TICK);
        tracker.update(quote(1000, 10, 1001, 8), UpdateCoverage::Complete, 0.0);

        // Stale update leaves state unchanged.
        assert_eq!(
            tracker.update(quote(900, 1, 901, 1), UpdateCoverage::Stale, 0.9),
            None
        );
        assert_eq!(tracker.prev(), Some(quote(1000, 10, 1001, 8)));
        assert_eq!(tracker.unknown_ratio(), Some(0.0));

        // Snapshot replaces baseline without emitting flow.
        assert_eq!(
            tracker.update(quote(1002, 20, 1003, 15), UpdateCoverage::Snapshot, 0.3),
            None
        );
        assert_eq!(tracker.prev(), Some(quote(1002, 20, 1003, 15)));
        assert_eq!(tracker.unknown_ratio(), Some(0.3));
    }

    #[test]
    fn snaps_to_native_ticks_and_rejects_invalid_inputs() {
        let mut tracker = L1OfiTracker::new(TICK);
        let off_tick = L1Quote {
            bid_px: Price::from_units(1000 * TICK_UNITS + TICK_UNITS - 1),
            bid_qty: qty(10),
            ask_px: Price::from_units(1001 * TICK_UNITS + 1),
            ask_qty: qty(8),
        };
        assert_eq!(
            tracker.update(off_tick, UpdateCoverage::Complete, 0.0),
            None
        );
        assert_eq!(tracker.prev(), Some(quote(1000, 10, 1002, 8)));

        // Crossed book invalidates state.
        assert_eq!(
            tracker.update(quote(1002, 10, 1002, 8), UpdateCoverage::Complete, 0.0),
            None
        );
        assert!(!tracker.is_valid());

        // Non-finite / out-of-range unknown_ratio invalidates state.
        tracker.update(quote(1000, 10, 1001, 8), UpdateCoverage::Complete, 0.0);
        assert_eq!(
            tracker.update(quote(1000, 12, 1001, 8), UpdateCoverage::Complete, f64::NAN),
            None
        );
        assert!(!tracker.is_valid());

        // Non-positive tick size never produces state.
        let mut bad_tick = L1OfiTracker::new(PriceStep { units: 0 });
        assert_eq!(
            bad_tick.update(quote(1000, 10, 1001, 8), UpdateCoverage::Complete, 0.0),
            None
        );
        assert!(!bad_tick.is_valid());
    }

    #[test]
    fn extreme_qty_uses_i128_without_overflow_and_unknown_ratio_helper() {
        let mut tracker = L1OfiTracker::new(TICK);
        tracker.update(
            quote(1000, i64::MAX, 1002, i64::MAX),
            UpdateCoverage::Complete,
            0.0,
        );
        let s = tracker
            .update(
                quote(1001, i64::MAX, 1003, i64::MAX),
                UpdateCoverage::Complete,
                unknown_volume_ratio(qty(25), qty(100)),
            )
            .expect("extreme qty transition must not overflow");
        assert_eq!(s.delta_bid, i128::from(i64::MAX));
        assert_eq!(s.delta_ask, -i128::from(i64::MAX));
        assert_eq!(s.ofi, i128::from(i64::MAX) * 2);
        assert_eq!(s.unknown_ratio, 0.25);

        assert_eq!(unknown_volume_ratio(qty(5), qty(0)), 0.0);
        assert_eq!(unknown_volume_ratio(qty(-5), qty(10)), 0.0);
        assert_eq!(unknown_volume_ratio(qty(20), qty(10)), 1.0);
    }
}
