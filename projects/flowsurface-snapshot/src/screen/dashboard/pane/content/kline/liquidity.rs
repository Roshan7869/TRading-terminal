//! The liquidity heatmap behind a candle chart: a `LiquidityGrid` fed from the
//! depth stream, kept apart from the pane's analytics and sync state.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use data::chart::kline::{LiquidityGrid, LiquidityQuery, LiquidityView, column_ms_for_bar};
use exchange::{UnixMs, UpdateCoverage, depth::Depth, unit::PriceStep};

/// Longest gap a live book may span and still count as held time.
pub const LIVE_MAX_HOLD_MS: u64 = 10_000;
const REDRAW_INTERVAL: Duration = Duration::from_millis(1_000);

/// Sequence and sync fields of one depth update.
#[derive(Debug, Clone, Copy)]
pub struct BookMeta {
    pub coverage: UpdateCoverage,
    pub sequence: Option<u64>,
    pub prev_sequence: Option<u64>,
}

/// What a live book did to the layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BookOutcome {
    /// The book was used, so the chart may use it for paper fills.
    pub accepted: bool,
    /// The chart may redraw now (at most once per `REDRAW_INTERVAL`).
    pub redraw: bool,
}

impl BookOutcome {
    const REJECTED: Self = Self {
        accepted: false,
        redraw: false,
    };
}

#[derive(Debug)]
struct Memo {
    version: u64,
    query: LiquidityQuery,
    view: Arc<LiquidityView>,
}

#[derive(Debug)]
pub struct LiquidityLayer {
    grid: LiquidityGrid,
    awaiting_snapshot: bool,
    last_sequence: Option<u64>,
    last_redraw: Option<Instant>,
    /// Bumped only when the drawing may change, so other chart redraws reuse the view.
    shown_version: u64,
    memo: RefCell<Option<Memo>>,
}

impl LiquidityLayer {
    /// `bar_ms` is the chart's timeframe; the columns are a quarter of a bar.
    pub fn new(bar_ms: u64, min_tick: PriceStep, range_bps: u16) -> Self {
        Self {
            grid: LiquidityGrid::new(column_ms_for_bar(bar_ms), min_tick, range_bps),
            awaiting_snapshot: false,
            last_sequence: None,
            last_redraw: None,
            shown_version: 0,
            memo: RefCell::new(None),
        }
    }

    pub fn set_range_bps(&mut self, range_bps: u16) {
        if self.grid.range_bps() != range_bps {
            self.grid.set_range_bps(range_bps);
            self.shown_version += 1;
        }
    }

    /// Forget all held data and the live sync state.
    pub fn clear(&mut self) {
        self.grid.clear();
        self.awaiting_snapshot = false;
        self.last_sequence = None;
        self.last_redraw = None;
        self.shown_version += 1;
    }

    /// The depth stream dropped: stop holding and wait for the next snapshot.
    pub fn mark_disconnected(&mut self) {
        self.grid.mark_break();
        self.awaiting_snapshot = false;
        self.last_sequence = None;
    }

    /// Applies one live book. Only the grid changes; the pane's sync state does not.
    pub fn ingest_live(
        &mut self,
        depth: &Depth,
        time: UnixMs,
        meta: BookMeta,
        now: Instant,
    ) -> BookOutcome {
        let is_snapshot = meta.coverage == UpdateCoverage::Snapshot;
        match meta.coverage {
            UpdateCoverage::Snapshot => {
                self.grid.mark_break();
                self.awaiting_snapshot = false;
                self.last_sequence = meta.sequence;
            }
            UpdateCoverage::Gapped => {
                self.grid.mark_break();
                self.awaiting_snapshot = true;
                return BookOutcome::REJECTED;
            }
            _ => {
                if self.awaiting_snapshot {
                    return BookOutcome::REJECTED;
                }
                if let (Some(seq), Some(last)) = (meta.sequence, self.last_sequence)
                    && seq <= last
                {
                    return BookOutcome::REJECTED;
                }
                let jumped = match (meta.prev_sequence, self.last_sequence, meta.sequence) {
                    (Some(prev), Some(last), _) => prev > last,
                    (None, Some(last), Some(seq)) => seq > last.saturating_add(1),
                    _ => false,
                };
                if jumped {
                    self.grid.mark_break();
                }
                if let Some(seq) = meta.sequence {
                    self.last_sequence = Some(seq);
                }
            }
        }

        // A snapshot can be stamped slightly before the last update. It is still the newest book.
        let time = match self.grid.last_time() {
            Some(last) if is_snapshot => time.max(last),
            _ => time,
        };
        if !self.grid.record(depth, time, LIVE_MAX_HOLD_MS) {
            // A snapshot restores the feed even when the book is one-sided.
            return BookOutcome {
                accepted: is_snapshot,
                redraw: false,
            };
        }

        let redraw = self
            .last_redraw
            .is_none_or(|last| now.saturating_duration_since(last) >= REDRAW_INTERVAL);
        if redraw {
            self.last_redraw = Some(now);
            self.shown_version += 1;
        }
        BookOutcome {
            accepted: true,
            redraw,
        }
    }

    /// Applies the book of a replay snapshot. `None` means the snapshot has no usable depth.
    pub fn ingest_replay(&mut self, depth: Option<&Depth>, as_of: UnixMs) {
        self.awaiting_snapshot = false;
        self.last_sequence = None;
        self.shown_version += 1;
        let Some(depth) = depth else {
            self.grid.mark_break();
            return;
        };
        if self.grid.last_time().is_some_and(|last| as_of < last) {
            self.grid.clear();
        }
        let max_hold = LIVE_MAX_HOLD_MS.max(self.grid.column_ms());
        self.grid.record(depth, as_of, max_hold);
    }

    #[cfg(test)]
    pub(crate) fn column_count(&self) -> usize {
        self.grid.column_count()
    }

    /// The view for `query`, reused until the next redraw or a new query.
    pub fn view(&self, query: LiquidityQuery) -> Arc<LiquidityView> {
        let version = self.shown_version;
        let cached = self
            .memo
            .borrow()
            .as_ref()
            .filter(|memo| memo.version == version && memo.query == query)
            .map(|memo| memo.view.clone());
        if let Some(view) = cached {
            return view;
        }

        let view = Arc::new(self.grid.view(query));
        *self.memo.borrow_mut() = Some(Memo {
            version,
            query,
            view: view.clone(),
        });
        view
    }
}

impl crate::widget::chart::kline::studies::LiquiditySource for LiquidityLayer {
    fn version(&self) -> u64 {
        self.shown_version
    }

    fn row_step(&self) -> Option<PriceStep> {
        self.grid.row_step()
    }

    fn view(&self, query: LiquidityQuery) -> Arc<LiquidityView> {
        LiquidityLayer::view(self, query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::chart::kline::{HeatContrast, UnknownRange};
    use exchange::unit::{Price, Qty};

    /// Columns are one second wide on a four second bar.
    const BAR_MS: u64 = 4_000;
    const TICK: i64 = 100_000_000_000;
    const RANGE_BPS: u16 = 500;

    fn price(dollars: i64) -> Price {
        Price::from_units(dollars * TICK)
    }

    fn book(bid_qty: f64) -> Depth {
        Depth {
            bids: [(price(99), Qty::from_f64(bid_qty))].into_iter().collect(),
            asks: [(price(101), Qty::from_f64(5.0))].into_iter().collect(),
        }
    }

    fn meta(sequence: Option<u64>, prev: Option<u64>, coverage: UpdateCoverage) -> BookMeta {
        BookMeta {
            coverage,
            sequence,
            prev_sequence: prev,
        }
    }

    fn layer() -> LiquidityLayer {
        LiquidityLayer::new(BAR_MS, PriceStep { units: TICK }, RANGE_BPS)
    }

    fn query(from: u64, to: u64) -> LiquidityQuery {
        LiquidityQuery {
            from: UnixMs::new(from),
            to: UnixMs::new(to),
            low: price(0),
            high: price(1_000),
            min_column_ms: 0,
            min_row_steps: 1,
            contrast: HeatContrast::Linear,
        }
    }

    fn unknown(layer: &LiquidityLayer, to: u64) -> Vec<UnknownRange> {
        layer.view(query(0, to)).unknown.clone()
    }

    fn range(start: u64, end: u64) -> UnknownRange {
        UnknownRange {
            start: UnixMs::new(start),
            end: UnixMs::new(end),
        }
    }

    #[test]
    fn first_incremental_book_is_used_without_a_snapshot() {
        let mut layer = layer();
        let now = Instant::now();
        let out = layer.ingest_live(
            &book(10.0),
            UnixMs::new(0),
            meta(Some(5), None, UpdateCoverage::Complete),
            now,
        );
        assert!(out.accepted);
        assert!(out.redraw);
        assert_eq!(layer.grid.last_time(), Some(UnixMs::new(0)));
    }

    #[test]
    fn stale_sequence_is_refused_and_changes_nothing() {
        let mut layer = layer();
        let now = Instant::now();
        let first = layer.ingest_live(
            &book(10.0),
            UnixMs::new(0),
            meta(Some(5), None, UpdateCoverage::Complete),
            now,
        );
        assert!(first.accepted);
        let version = layer.grid.version();

        for seq in [5, 4] {
            let out = layer.ingest_live(
                &book(3.0),
                UnixMs::new(1_000),
                meta(Some(seq), Some(5), UpdateCoverage::Complete),
                now,
            );
            assert_eq!(out, BookOutcome::REJECTED, "sequence {seq}");
        }
        assert_eq!(layer.grid.version(), version);
        assert_eq!(layer.grid.last_time(), Some(UnixMs::new(0)));
        assert_eq!(layer.last_sequence, Some(5));
    }

    #[test]
    fn sequence_jump_stops_holding_and_restarts_from_the_jump() {
        let mut layer = layer();
        let now = Instant::now();
        let send = |layer: &mut LiquidityLayer, at: u64, seq: u64, prev: Option<u64>| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at),
                meta(Some(seq), prev, UpdateCoverage::Complete),
                now,
            )
        };
        assert!(send(&mut layer, 0, 1, None).accepted);
        assert!(send(&mut layer, 1_000, 2, Some(1)).accepted);
        // Books 3 to 9 were missed: the next book's `prev` is past the last one.
        assert!(send(&mut layer, 2_000, 10, Some(9)).accepted);
        assert!(send(&mut layer, 3_000, 11, Some(10)).accepted);

        // [0, 1000) and [2000, 3000) are held; the missed span is not.
        assert_eq!(unknown(&layer, 4_000), vec![range(1_000, 2_000)]);
        assert_eq!(layer.last_sequence, Some(11));
    }

    #[test]
    fn jump_without_prev_sequence_breaks_only_when_the_number_skips() {
        let mut layer = layer();
        let now = Instant::now();
        let send = |layer: &mut LiquidityLayer, at: u64, seq: u64| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at),
                meta(Some(seq), None, UpdateCoverage::Complete),
                now,
            )
        };
        assert!(send(&mut layer, 0, 1).accepted);
        assert!(send(&mut layer, 1_000, 2).accepted);
        // Consecutive numbers: no break, so [1000, 2000) is held.
        assert!(send(&mut layer, 2_000, 3).accepted);
        assert!(unknown(&layer, 3_000).is_empty());

        assert!(send(&mut layer, 3_000, 9).accepted);
        assert!(send(&mut layer, 4_000, 10).accepted);
        assert_eq!(unknown(&layer, 5_000), vec![range(2_000, 3_000)]);
    }

    #[test]
    fn gapped_book_waits_for_a_snapshot_and_a_snapshot_resumes() {
        let mut layer = layer();
        let now = Instant::now();
        assert!(
            layer
                .ingest_live(
                    &book(10.0),
                    UnixMs::new(0),
                    meta(Some(1), None, UpdateCoverage::Complete),
                    now,
                )
                .accepted
        );
        let gapped = layer.ingest_live(
            &book(10.0),
            UnixMs::new(1_000),
            meta(Some(5), Some(4), UpdateCoverage::Gapped),
            now,
        );
        assert_eq!(gapped, BookOutcome::REJECTED);
        // Incremental books are ignored until a snapshot arrives.
        let ignored = layer.ingest_live(
            &book(10.0),
            UnixMs::new(2_000),
            meta(Some(6), Some(5), UpdateCoverage::Complete),
            now,
        );
        assert_eq!(ignored, BookOutcome::REJECTED);
        let snapshot = layer.ingest_live(
            &book(10.0),
            UnixMs::new(3_000),
            meta(Some(7), None, UpdateCoverage::Snapshot),
            now,
        );
        assert!(snapshot.accepted);
        assert!(!layer.awaiting_snapshot);
    }

    #[test]
    fn disconnect_leaves_the_time_until_the_next_book_unknown() {
        let mut layer = layer();
        let now = Instant::now();
        let send = |layer: &mut LiquidityLayer, at: u64, seq: u64, prev: Option<u64>| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at),
                meta(Some(seq), prev, UpdateCoverage::Complete),
                now,
            )
        };
        assert!(send(&mut layer, 0, 1, None).accepted);
        assert!(send(&mut layer, 1_000, 2, Some(1)).accepted);
        assert!(send(&mut layer, 2_000, 3, Some(2)).accepted);

        layer.mark_disconnected();
        assert!(!layer.awaiting_snapshot);
        assert_eq!(layer.last_sequence, None);
        // The reconnected feed starts again with a fresh sequence and no snapshot.
        assert!(send(&mut layer, 5_000, 10, None).accepted);
        assert!(send(&mut layer, 6_000, 11, Some(10)).accepted);

        assert_eq!(unknown(&layer, 7_000), vec![range(2_000, 5_000)]);
    }

    #[test]
    fn view_is_reused_until_a_redraw_and_redraws_at_most_once_a_second() {
        let mut layer = layer();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let send = |layer: &mut LiquidityLayer, now: Instant, at_ms: u64, seq: u64| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at_ms),
                meta(Some(seq), Some(seq - 1), UpdateCoverage::Complete),
                now,
            )
        };
        let q = query(0, 10_000);

        assert!(send(&mut layer, at(0), 0, 1).redraw);
        let first = layer.view(q);
        assert!(Arc::ptr_eq(&first, &layer.view(q)));

        // Within the second the book is held but the drawing is not refreshed.
        let inside = send(&mut layer, at(500), 1_000, 2);
        assert!(inside.accepted && !inside.redraw);
        assert!(Arc::ptr_eq(&first, &layer.view(q)));
        let edge = send(&mut layer, at(999), 2_000, 3);
        assert!(!edge.redraw);
        assert!(Arc::ptr_eq(&first, &layer.view(q)));

        let after = send(&mut layer, at(1_000), 3_000, 4);
        assert!(after.redraw);
        let second = layer.view(q);
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&second, &layer.view(q)));

        // A different query is computed on its own.
        let other = layer.view(query(0, 5_000));
        assert!(!Arc::ptr_eq(&second, &other));
    }

    #[test]
    fn snapshot_stamped_before_the_last_book_is_accepted_at_the_last_time() {
        let mut layer = layer();
        let now = Instant::now();
        assert!(
            layer
                .ingest_live(
                    &book(10.0),
                    UnixMs::new(2_000),
                    meta(Some(1), None, UpdateCoverage::Complete),
                    now,
                )
                .accepted
        );
        let snapshot = layer.ingest_live(
            &book(4.0),
            UnixMs::new(1_500),
            meta(Some(2), None, UpdateCoverage::Snapshot),
            now,
        );
        assert!(snapshot.accepted);
        assert_eq!(layer.grid.last_time(), Some(UnixMs::new(2_000)));
    }

    #[test]
    fn replay_clears_on_an_earlier_seek_and_breaks_on_missing_depth() {
        let mut layer = layer();
        let depth = book(10.0);
        layer.ingest_replay(Some(&depth), UnixMs::new(0));
        layer.ingest_replay(Some(&depth), UnixMs::new(2_000));
        assert!(layer.grid.column_count() > 0);

        // Depth unavailable: the time until the next book is unknown.
        layer.ingest_replay(None, UnixMs::new(3_000));
        layer.ingest_replay(Some(&depth), UnixMs::new(6_000));
        layer.ingest_replay(Some(&depth), UnixMs::new(7_000));
        assert_eq!(unknown(&layer, 8_000), vec![range(2_000, 6_000)]);

        // Seeking back before the last book drops everything held.
        layer.ingest_replay(Some(&depth), UnixMs::new(1_000));
        assert_eq!(layer.grid.last_time(), Some(UnixMs::new(1_000)));
        assert_eq!(layer.grid.column_count(), 0);
    }
}
