//! The liquidity heatmap behind a candle chart: a `LiquidityGrid` fed from the
//! depth stream, kept apart from the pane's analytics and sync state. Walls and
//! iceberg candidates share the same book and hold, in `LiquidityMarks`.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use data::chart::kline::{
    LiquidityGrid, LiquidityMarks, LiquidityQuery, LiquidityView, column_ms_for_bar,
};
use exchange::{Trade, UnixMs, UpdateCoverage, depth::Depth, unit::PriceStep};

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

/// What the walls and icebergs are measured in. Walls and icebergs use the
/// chart's row step, not the heatmap's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkSettings {
    pub step: PriceStep,
    pub min_tick: PriceStep,
    pub range_bps: u16,
    pub wall_multiple: u32,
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
    /// Present while walls or icebergs are shown.
    marks: Option<LiquidityMarks>,
    /// The marks version last folded into `shown_version`.
    marks_seen: u64,
    awaiting_snapshot: bool,
    last_sequence: Option<u64>,
    /// The last book held was a snapshot, with nothing awaited since.
    last_book_snapshot: bool,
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
            marks: None,
            marks_seen: 0,
            awaiting_snapshot: false,
            last_sequence: None,
            last_book_snapshot: false,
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

    /// Creates, updates or drops the marks to match `settings`. `None` drops them.
    pub fn sync_marks(&mut self, settings: Option<MarkSettings>) {
        match settings {
            None => {
                if self.marks.take().is_some() {
                    self.marks_seen = 0;
                    self.shown_version += 1;
                }
            }
            Some(settings) => match self.marks.as_mut() {
                Some(marks) => {
                    marks.set_step(settings.step);
                    marks.set_range_bps(settings.range_bps);
                    marks.set_wall_multiple(settings.wall_multiple);
                    self.note_marks();
                }
                None => {
                    self.marks = Some(
                        LiquidityMarks::new(
                            settings.step,
                            settings.range_bps,
                            settings.wall_multiple,
                        )
                        .with_min_tick(settings.min_tick),
                    );
                    self.marks_seen = 0;
                    self.shown_version += 1;
                }
            },
        }
    }

    pub fn marks(&self) -> Option<&LiquidityMarks> {
        self.marks.as_ref()
    }

    /// Forget all held data and the live sync state.
    pub fn clear(&mut self) {
        self.grid.clear();
        self.clear_marks();
        self.awaiting_snapshot = false;
        self.last_sequence = None;
        self.last_book_snapshot = false;
        self.last_redraw = None;
        self.shown_version += 1;
    }

    /// The depth stream dropped: stop holding and wait for the next snapshot.
    pub fn mark_disconnected(&mut self) {
        self.break_hold();
        self.awaiting_snapshot = false;
        self.last_sequence = None;
        self.last_book_snapshot = false;
    }

    /// The base trades stream lost trades: walls and icebergs stop, the heatmap keeps holding.
    pub fn break_marks(&mut self) {
        if let Some(marks) = self.marks.as_mut() {
            marks.break_now();
        }
        self.note_marks();
    }

    /// Live trades of the base ticker, while analytics are paused or not.
    pub fn ingest_trades(&mut self, trades: &[Trade]) {
        if let Some(marks) = self.marks.as_mut() {
            marks.on_trades(trades);
        }
    }

    /// Applies one live book. Only the grid and the marks change; the pane's sync state does not.
    pub fn ingest_live(
        &mut self,
        depth: &Depth,
        time: UnixMs,
        meta: BookMeta,
        now: Instant,
    ) -> BookOutcome {
        let is_snapshot = meta.coverage == UpdateCoverage::Snapshot;
        // A venue that sends only full books would break the hold on every
        // snapshot. Only a snapshot after another kind of book breaks it. A
        // refused book changes nothing, so it does not end the run either.
        let held_snapshot = self.last_book_snapshot;
        match meta.coverage {
            UpdateCoverage::Snapshot => {
                if !held_snapshot {
                    self.break_hold();
                }
                self.awaiting_snapshot = false;
                self.last_sequence = meta.sequence;
            }
            UpdateCoverage::Gapped => {
                self.break_hold();
                self.awaiting_snapshot = true;
                self.last_book_snapshot = false;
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
                    self.break_hold();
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
        if !self.feed_book(depth, time, LIVE_MAX_HOLD_MS) {
            // The grid broke its hold on a one-sided book.
            self.last_book_snapshot = false;
            // A snapshot restores the feed even when the book is one-sided.
            return BookOutcome {
                accepted: is_snapshot,
                redraw: false,
            };
        }
        self.last_book_snapshot = is_snapshot;

        let redraw = self
            .last_redraw
            .is_none_or(|last| now.saturating_duration_since(last) >= REDRAW_INTERVAL);
        if redraw {
            self.last_redraw = Some(now);
            self.refresh_marks();
            self.shown_version += 1;
        }
        BookOutcome {
            accepted: true,
            redraw,
        }
    }

    /// Applies the book of a replay snapshot, with the trades the snapshot
    /// carries. `None` means the snapshot has no usable depth.
    pub fn ingest_replay(&mut self, depth: Option<&Depth>, as_of: UnixMs, trades: &[Trade]) {
        self.awaiting_snapshot = false;
        self.last_sequence = None;
        self.last_book_snapshot = false;
        self.shown_version += 1;
        let Some(depth) = depth else {
            self.break_hold();
            return;
        };
        let max_hold = LIVE_MAX_HOLD_MS.max(self.grid.column_ms());
        if self.grid.last_time().is_some_and(|last| as_of < last) {
            self.grid.clear();
            self.clear_marks();
        }

        // A trade and the decrease it caused fall on the same sample time.
        // Only a continuous feed is paired: a break or the first book has no
        // earlier book to pair the trades with.
        if let (Some(marks), Some(last)) = (self.marks.as_mut(), self.grid.last_time())
            && as_of.as_u64() - last.as_u64() <= max_hold
        {
            let from = trades.partition_point(|trade| trade.time <= last);
            let to = trades.partition_point(|trade| trade.time <= as_of);
            let paired: Vec<Trade> = trades[from..to]
                .iter()
                .map(|trade| Trade {
                    time: as_of,
                    ..*trade
                })
                .collect();
            marks.on_trades(&paired);
        }
        self.feed_book(depth, as_of, max_hold);
        self.refresh_marks();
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

    /// Stops holding the heatmap and the marks together.
    fn break_hold(&mut self) {
        self.grid.mark_break();
        self.break_marks();
    }

    /// Feeds one book to the grid and to the marks. A gap longer than
    /// `max_hold_ms` breaks the marks, as it stops the grid from holding.
    /// Returns whether the grid used the book.
    fn feed_book(&mut self, depth: &Depth, time: UnixMs, max_hold_ms: u64) -> bool {
        if let Some(marks) = self.marks.as_mut() {
            let silent = self
                .grid
                .last_time()
                .is_some_and(|last| time.as_u64().saturating_sub(last.as_u64()) > max_hold_ms);
            if silent {
                marks.break_now();
            }
            marks.on_book(depth, time);
        }
        self.note_marks();
        self.grid.record(depth, time, max_hold_ms)
    }

    /// Runs the marks' once-a-second refresh, so the record matches what they list.
    fn refresh_marks(&mut self) {
        if let Some(marks) = self.marks.as_mut() {
            marks.refresh();
        }
        self.note_marks();
    }

    fn clear_marks(&mut self) {
        if let Some(marks) = self.marks.as_mut() {
            marks.clear();
        }
        self.note_marks();
    }

    /// Folds a change in the marks into the drawing version.
    fn note_marks(&mut self) {
        if let Some(marks) = self.marks.as_ref()
            && marks.version() != self.marks_seen
        {
            self.marks_seen = marks.version();
            self.shown_version += 1;
        }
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
    use data::chart::kline::{
        HeatContrast, LiquidityMark, LiquidityMarkKind, MarkFate, UnknownRange,
    };
    use data::panel::liquidity::WallState;
    use exchange::unit::{Price, Qty};
    use std::collections::BTreeMap;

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
        layer.ingest_replay(Some(&depth), UnixMs::new(0), &[]);
        layer.ingest_replay(Some(&depth), UnixMs::new(2_000), &[]);
        assert!(layer.grid.column_count() > 0);

        // Depth unavailable: the time until the next book is unknown.
        layer.ingest_replay(None, UnixMs::new(3_000), &[]);
        layer.ingest_replay(Some(&depth), UnixMs::new(6_000), &[]);
        layer.ingest_replay(Some(&depth), UnixMs::new(7_000), &[]);
        assert_eq!(unknown(&layer, 8_000), vec![range(2_000, 6_000)]);

        // Seeking back before the last book drops everything held.
        layer.ingest_replay(Some(&depth), UnixMs::new(1_000), &[]);
        assert_eq!(layer.grid.last_time(), Some(UnixMs::new(1_000)));
        assert_eq!(layer.grid.column_count(), 0);
    }

    #[test]
    fn full_book_venue_keeps_the_hold_between_snapshots() {
        let mut layer = layer();
        let now = Instant::now();
        for i in 0..10 {
            let out = layer.ingest_live(
                &book(10.0),
                UnixMs::new(i * 500),
                meta(Some(i + 1), None, UpdateCoverage::Snapshot),
                now,
            );
            assert!(out.accepted, "snapshot {i}");
        }
        assert!(unknown(&layer, 4_500).is_empty());
        assert!(layer.column_count() > 0);
    }

    #[test]
    fn snapshot_after_a_complete_book_breaks_the_hold() {
        let mut layer = layer();
        let now = Instant::now();
        let send = |layer: &mut LiquidityLayer, at: u64, seq: u64, coverage| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at),
                meta(Some(seq), None, coverage),
                now,
            )
        };
        assert!(send(&mut layer, 0, 1, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut layer, 1_000, 2, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut layer, 2_000, 3, UpdateCoverage::Complete).accepted);
        assert!(send(&mut layer, 3_000, 4, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut layer, 4_000, 5, UpdateCoverage::Snapshot).accepted);

        assert_eq!(unknown(&layer, 5_000), vec![range(2_000, 3_000)]);
    }

    #[test]
    fn a_refused_book_does_not_end_a_run_of_snapshots() {
        let mut layer = layer();
        let now = Instant::now();
        let send = |layer: &mut LiquidityLayer, at: u64, seq: u64, coverage| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at),
                meta(Some(seq), None, coverage),
                now,
            )
        };
        assert!(send(&mut layer, 0, 1, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut layer, 1_000, 2, UpdateCoverage::Snapshot).accepted);
        // A stale incremental book is refused and changes nothing.
        assert_eq!(
            send(&mut layer, 1_500, 1, UpdateCoverage::Complete),
            BookOutcome::REJECTED
        );
        assert!(send(&mut layer, 2_000, 3, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut layer, 3_000, 4, UpdateCoverage::Snapshot).accepted);
        assert!(unknown(&layer, 4_000).is_empty());
    }

    #[test]
    fn snapshot_after_a_gap_or_disconnect_breaks_the_hold() {
        let now = Instant::now();
        let mut gapped = layer();
        let send = |layer: &mut LiquidityLayer, at: u64, seq: u64, coverage| {
            layer.ingest_live(
                &book(10.0),
                UnixMs::new(at),
                meta(Some(seq), None, coverage),
                now,
            )
        };
        assert!(send(&mut gapped, 0, 1, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut gapped, 1_000, 2, UpdateCoverage::Snapshot).accepted);
        assert_eq!(
            send(&mut gapped, 1_500, 9, UpdateCoverage::Gapped),
            BookOutcome::REJECTED
        );
        assert!(send(&mut gapped, 3_000, 10, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut gapped, 4_000, 11, UpdateCoverage::Snapshot).accepted);
        assert_eq!(unknown(&gapped, 4_000), vec![range(1_000, 3_000)]);

        let mut dropped = layer();
        assert!(send(&mut dropped, 0, 1, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut dropped, 1_000, 2, UpdateCoverage::Snapshot).accepted);
        dropped.mark_disconnected();
        assert!(send(&mut dropped, 2_000, 3, UpdateCoverage::Snapshot).accepted);
        assert!(send(&mut dropped, 3_000, 4, UpdateCoverage::Snapshot).accepted);
        assert_eq!(unknown(&dropped, 3_000), vec![range(1_000, 2_000)]);
    }

    /// Marks are measured on whole-dollar rows, like a $1 tick on the chart.
    fn mark_step() -> PriceStep {
        PriceStep {
            units: Price::from_f64(1.0).units,
        }
    }

    /// A layer that also keeps walls and icebergs, on the rows of `mark_step`.
    fn layer_with_marks() -> LiquidityLayer {
        let mut layer = layer();
        layer.sync_marks(Some(MarkSettings {
            step: mark_step(),
            min_tick: mark_step(),
            range_bps: 500,
            wall_multiple: 5,
        }));
        layer
    }

    /// Bids 96 to 100 and asks 101 to 105, one lot each, with `overrides` set on the bids.
    fn dollar_book(bid_overrides: &[(f64, f64)]) -> Depth {
        let mut bids: BTreeMap<Price, Qty> = (96..=100)
            .map(|p| (Price::from_f64(f64::from(p)), Qty::from_f64(1.0)))
            .collect();
        for &(p, q) in bid_overrides {
            bids.insert(Price::from_f64(p), Qty::from_f64(q));
        }
        let asks = (101..=105)
            .map(|p| (Price::from_f64(f64::from(p)), Qty::from_f64(1.0)))
            .collect();
        Depth { bids, asks }
    }

    fn send_dollar_book(
        layer: &mut LiquidityLayer,
        at: u64,
        seq: u64,
        depth: &Depth,
    ) -> BookOutcome {
        let prev = (seq > 1).then(|| seq - 1);
        layer.ingest_live(
            depth,
            UnixMs::new(at),
            meta(Some(seq), prev, UpdateCoverage::Complete),
            Instant::now(),
        )
    }

    /// Books once a second from 0 to 6 s with the 98 bid at 20 lots: a wall
    /// listed from 1 s, and standing at 6 s.
    fn stand_wall(layer: &mut LiquidityLayer) {
        for seq in 1..=7 {
            let depth = dollar_book(&[(98.0, 20.0)]);
            assert!(send_dollar_book(layer, (seq - 1) * 1_000, seq, &depth).accepted);
        }
        layer.refresh_marks();
    }

    fn sell_at(layer: &mut LiquidityLayer, at: u64, price: f64, lots: f64) {
        layer.ingest_trades(&[Trade::native(
            UnixMs::new(at),
            true,
            Price::from_f64(price),
            Qty::from_f64(lots),
        )]);
    }

    fn mark_at(layer: &LiquidityLayer, price: f64) -> LiquidityMark {
        *layer
            .marks()
            .expect("marks are kept")
            .marks()
            .find(|mark| mark.is_bid && mark.price == Price::from_f64(price))
            .expect("mark at price")
    }

    #[test]
    fn a_trade_gap_breaks_the_marks_and_not_the_heatmap_hold() {
        let mut layer = layer_with_marks();
        stand_wall(&mut layer);
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Standing);
        let last = layer.grid.last_time();

        layer.break_marks();
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Unknown);
        assert_eq!(layer.grid.last_time(), last);
        assert!(unknown(&layer, 7_000).is_empty());

        // Depth keeps arriving: the hold goes on, and the wall is not listed again.
        assert!(send_dollar_book(&mut layer, 7_000, 8, &dollar_book(&[(98.0, 20.0)])).accepted);
        layer.refresh_marks();
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Unknown);
        assert!(unknown(&layer, 8_000).is_empty());
    }

    #[test]
    fn a_depth_gap_breaks_the_marks_and_the_heatmap_hold() {
        let mut layer = layer_with_marks();
        stand_wall(&mut layer);

        let gapped = layer.ingest_live(
            &dollar_book(&[(98.0, 20.0)]),
            UnixMs::new(6_500),
            meta(Some(20), Some(19), UpdateCoverage::Gapped),
            Instant::now(),
        );
        assert_eq!(gapped, BookOutcome::REJECTED);
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Unknown);

        let resumed = layer.ingest_live(
            &dollar_book(&[(98.0, 20.0)]),
            UnixMs::new(8_000),
            meta(Some(21), None, UpdateCoverage::Snapshot),
            Instant::now(),
        );
        assert!(resumed.accepted);
        // Time is unknown up to the first book after the snapshot.
        assert!(send_dollar_book(&mut layer, 9_000, 22, &dollar_book(&[(98.0, 20.0)])).accepted);
        assert_eq!(unknown(&layer, 10_000), vec![range(6_000, 8_000)]);
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Unknown);
    }

    #[test]
    fn a_disconnect_breaks_the_marks_and_the_heatmap_hold() {
        let mut layer = layer_with_marks();
        stand_wall(&mut layer);

        layer.mark_disconnected();
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Unknown);
        assert!(send_dollar_book(&mut layer, 9_000, 1, &dollar_book(&[(98.0, 20.0)])).accepted);
        assert!(send_dollar_book(&mut layer, 10_000, 2, &dollar_book(&[(98.0, 20.0)])).accepted);
        assert_eq!(unknown(&layer, 11_000), vec![range(6_000, 9_000)]);
    }

    #[test]
    fn live_trades_reach_the_marks_before_the_book_that_shows_the_decrease() {
        let mut layer = layer_with_marks();
        stand_wall(&mut layer);

        sell_at(&mut layer, 6_100, 98.0, 18.0);
        assert!(send_dollar_book(&mut layer, 6_100, 8, &dollar_book(&[(98.0, 2.0)])).accepted);
        layer.refresh_marks();
        let mark = mark_at(&layer, 98.0);
        assert_eq!(mark.fate, MarkFate::Ended(WallState::Consumed));
        assert!(matches!(
            mark.kind,
            LiquidityMarkKind::Wall { traded, .. } if traded == Qty::from_f64(18.0)
        ));
    }

    #[test]
    fn a_silence_longer_than_ten_seconds_makes_standing_walls_unknown() {
        let mut layer = layer_with_marks();
        stand_wall(&mut layer);

        // Exactly ten seconds after the last book is still held.
        assert!(send_dollar_book(&mut layer, 16_000, 8, &dollar_book(&[(98.0, 20.0)])).accepted);
        layer.refresh_marks();
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Standing);

        assert!(send_dollar_book(&mut layer, 26_001, 9, &dollar_book(&[(98.0, 20.0)])).accepted);
        layer.refresh_marks();
        assert_eq!(mark_at(&layer, 98.0).fate, MarkFate::Unknown);
    }

    /// Replays the standing books up to 6 s, with the 98 bid at 20 lots.
    fn replay_standing(layer: &mut LiquidityLayer) {
        let standing = dollar_book(&[(98.0, 20.0)]);
        for at in (0..=6_000).step_by(1_000) {
            layer.ingest_replay(Some(&standing), UnixMs::new(at), &[]);
        }
    }

    /// The 98 bid drops to 2 lots at 7 s, with 18 lots traded at 6.5 s when `traded`.
    fn replay_eat_wall(layer: &mut LiquidityLayer, traded: bool) {
        let trades = if traded {
            vec![Trade::native(
                UnixMs::new(6_500),
                true,
                Price::from_f64(98.0),
                Qty::from_f64(18.0),
            )]
        } else {
            Vec::new()
        };
        layer.ingest_replay(
            Some(&dollar_book(&[(98.0, 2.0)])),
            UnixMs::new(7_000),
            &trades,
        );
    }

    #[test]
    fn a_replay_trade_inside_one_tick_consumes_the_wall_and_is_not_withdrawn() {
        let mut eaten = layer_with_marks();
        replay_standing(&mut eaten);
        replay_eat_wall(&mut eaten, true);
        assert_eq!(
            mark_at(&eaten, 98.0).fate,
            MarkFate::Ended(WallState::Consumed)
        );

        // The same drop with no trades is a withdrawal.
        let mut bare = layer_with_marks();
        replay_standing(&mut bare);
        replay_eat_wall(&mut bare, false);
        assert_eq!(
            mark_at(&bare, 98.0).fate,
            MarkFate::Ended(WallState::Withdrawn)
        );
    }

    #[test]
    fn a_replay_seek_back_clears_the_marks() {
        let mut layer = layer_with_marks();
        replay_standing(&mut layer);
        assert_eq!(layer.marks().expect("marks").marks().count(), 1);

        layer.ingest_replay(Some(&dollar_book(&[(98.0, 20.0)])), UnixMs::new(2_000), &[]);
        assert_eq!(layer.marks().expect("marks").marks().count(), 0);
        assert_eq!(layer.grid.last_time(), Some(UnixMs::new(2_000)));
    }

    #[test]
    fn replays_at_the_same_time_change_nothing() {
        let mut layer = layer_with_marks();
        replay_standing(&mut layer);
        replay_eat_wall(&mut layer, true);
        let marks = layer.marks().expect("marks");
        let before: Vec<LiquidityMark> = marks.marks().copied().collect();
        let version = marks.version();
        let columns = layer.column_count();

        // Same time, same trades: the trades are not counted a second time.
        replay_eat_wall(&mut layer, true);
        let marks = layer.marks().expect("marks");
        assert_eq!(marks.marks().copied().collect::<Vec<_>>(), before);
        assert_eq!(marks.version(), version);
        assert_eq!(layer.column_count(), columns);
        assert!(matches!(
            before[0].kind,
            LiquidityMarkKind::Wall { traded, .. } if traded == Qty::from_f64(18.0)
        ));
    }
}
