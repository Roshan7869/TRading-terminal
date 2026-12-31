//! Time-weighted resting size per price row and time column for one chart.
//! The grid is held in memory only and is never written to disk.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::{Display, Formatter};

use exchange::{
    UnixMs,
    depth::Depth,
    unit::{Price, PriceStep, Qty},
};
use serde::{Deserialize, Serialize};

/// Columns kept in memory. The open column counts toward this limit.
pub const MAX_COLUMNS: usize = 2_000;
/// Grouped cells one view may cover.
pub const MAX_VIEW_CELLS: usize = 24_000;
/// Highest shade level. Level 0 is not drawn.
pub const SHADE_MAX: u8 = 15;

const MIN_COLUMN_MS: u64 = 1_000;
const MAX_CLOSED_COLUMNS: usize = MAX_COLUMNS - 1;
const TARGET_ROWS: usize = 400;
/// Price levels read per side of one book. Levels are finer than rows.
const MAX_LEVELS_PER_SIDE: usize = 20_000;
const MIN_SEEN_PERCENT: u128 = 20;
const FLAT_SHADE: u8 = 8;
const MAX_FACTOR: i64 = 1 << 40;
const LOW_PERCENT: usize = 50;
const HIGH_PERCENT: usize = 99;

/// Column width for a chart bar: a quarter of the bar, at least one second.
pub fn column_ms_for_bar(bar_ms: u64) -> u64 {
    (bar_ms / 4).max(MIN_COLUMN_MS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum HeatContrast {
    /// Log scale between the 50th and 99th percentile of the visible sizes.
    #[default]
    Auto,
    /// Size divided by the 99th percentile.
    Linear,
}

impl Display for HeatContrast {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Auto => "Auto",
            Self::Linear => "Linear",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiquiditySide {
    Bid,
    Ask,
}

/// What a view is asked to draw. `min_column_ms` and `min_row_steps` are the
/// smallest group that stays visible: about 3 px of time and 2 px of price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LiquidityQuery {
    pub from: UnixMs,
    pub to: UnixMs,
    pub low: Price,
    pub high: Price,
    pub min_column_ms: u64,
    pub min_row_steps: u64,
    pub contrast: HeatContrast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiquidityRect {
    pub start: UnixMs,
    pub end: UnixMs,
    pub low: Price,
    pub high: Price,
    pub side: LiquiditySide,
    pub shade: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownRange {
    pub start: UnixMs,
    pub end: UnixMs,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiquidityView {
    pub rects: Vec<LiquidityRect>,
    pub unknown: Vec<UnknownRange>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Cell {
    row: i64,
    bid: f32,
    ask: f32,
}

/// Quantity times milliseconds, summed per side.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Sums {
    bid: f64,
    ask: f64,
}

#[derive(Debug)]
struct ClosedColumn {
    index: i64,
    seen_ms: u64,
    cells: Vec<Cell>,
}

#[derive(Debug)]
struct OpenColumn {
    index: i64,
    seen_ms: u64,
    cells: BTreeMap<i64, Sums>,
}

#[derive(Debug, Default)]
struct HeldBook {
    bids: BTreeMap<i64, f64>,
    asks: BTreeMap<i64, f64>,
}

/// One closed column: index, seen time and the cells as (row, quantity, held milliseconds).
type ColumnValues = (i64, u64, Vec<(i64, f64, f64)>);

#[derive(Debug)]
pub struct LiquidityGrid {
    column_ms: u64,
    min_tick: PriceStep,
    range_bps: u16,
    row_step: Option<PriceStep>,
    anchor_mid: Option<i64>,
    closed: VecDeque<ClosedColumn>,
    open: Option<OpenColumn>,
    held: Option<HeldBook>,
    last_time: Option<UnixMs>,
    version: u64,
}

#[derive(Debug, Clone, Copy)]
struct Plan {
    first: i64,
    last: i64,
    newest_span_ms: u64,
    col_factor: i64,
    row_factor: i64,
    cg0: i64,
    cg1: i64,
    rg0: i64,
    rg1: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupState {
    Outside,
    Unknown,
    Known,
}

#[derive(Debug)]
struct GroupDraw {
    start: u64,
    end: u64,
    state: GroupState,
    rows: Vec<(i64, f64, f64)>,
}

#[derive(Debug)]
struct OpenRect {
    group: i64,
    side: LiquiditySide,
    shade: u8,
    start: u64,
    end: u64,
}

impl LiquidityGrid {
    pub fn new(column_ms: u64, min_tick: PriceStep, range_bps: u16) -> Self {
        Self {
            column_ms: column_ms.max(MIN_COLUMN_MS),
            min_tick: PriceStep {
                units: min_tick.units.max(1),
            },
            range_bps: range_bps.max(1),
            row_step: None,
            anchor_mid: None,
            closed: VecDeque::new(),
            open: None,
            held: None,
            last_time: None,
            version: 0,
        }
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn column_ms(&self) -> u64 {
        self.column_ms
    }

    pub fn range_bps(&self) -> u16 {
        self.range_bps
    }

    pub fn row_step(&self) -> Option<PriceStep> {
        self.row_step
    }

    pub fn last_time(&self) -> Option<UnixMs> {
        self.last_time
    }

    pub fn column_count(&self) -> usize {
        self.closed.len() + usize::from(self.open.is_some())
    }

    /// Records a full order book at `time`. Returns false when the book was
    /// not used: crossed or one-sided (which also breaks the holding), or
    /// older than the last book.
    pub fn record(&mut self, depth: &Depth, time: UnixMs, max_hold_ms: u64) -> bool {
        let Some(range) = BookRange::from_book(depth, self.range_bps) else {
            self.mark_break();
            return false;
        };

        if self.last_time.is_some_and(|last| time < last) {
            return false;
        }

        let step = match self.row_step {
            Some(step) => step,
            None => {
                let step = step_for(self.min_tick, range.mid, self.range_bps);
                self.row_step = Some(step);
                self.anchor_mid = Some(range.mid);
                step
            }
        };

        let book = bin_book(depth, range, step);
        let previous = self.held.take();
        if let (Some(last), Some(previous)) = (self.last_time, previous.as_ref()) {
            let elapsed = time.as_u64() - last.as_u64();
            if elapsed > 0 && elapsed <= max_hold_ms {
                self.accrue(previous, last.as_u64(), time.as_u64());
            }
        }

        self.held = Some(book);
        self.last_time = Some(time);
        self.version += 1;
        true
    }

    /// Stops holding the book. Time until the next book stays unknown.
    pub fn mark_break(&mut self) {
        self.held = None;
    }

    /// Changes the price range. Keeps the columns when the row step stays
    /// the same and returns true; otherwise clears the grid.
    pub fn set_range_bps(&mut self, range_bps: u16) -> bool {
        let range_bps = range_bps.max(1);
        if range_bps == self.range_bps {
            return true;
        }

        let keep = match (self.anchor_mid, self.row_step) {
            (Some(mid), Some(step)) => step_for(self.min_tick, mid, range_bps) == step,
            _ => true,
        };
        self.range_bps = range_bps;
        if !keep {
            self.clear();
        }
        self.version += 1;
        keep
    }

    pub fn clear(&mut self) {
        self.row_step = None;
        self.anchor_mid = None;
        self.closed.clear();
        self.open = None;
        self.held = None;
        self.last_time = None;
        self.version += 1;
    }

    pub fn view(&self, query: LiquidityQuery) -> LiquidityView {
        let Some(plan) = self.plan(&query) else {
            return LiquidityView::default();
        };
        let Some(step) = self.row_step else {
            return LiquidityView::default();
        };
        let column_ms = self.column_ms;
        let groups_len = usize::try_from(plan.cg1 - plan.cg0 + 1).unwrap_or(0);
        let col_lo = plan.cg0.saturating_mul(plan.col_factor);
        let col_hi = plan
            .cg1
            .saturating_add(1)
            .saturating_mul(plan.col_factor)
            .saturating_sub(1);
        let row_lo = plan.rg0.saturating_mul(plan.row_factor);
        let row_hi = plan
            .rg1
            .saturating_add(1)
            .saturating_mul(plan.row_factor)
            .saturating_sub(1);

        let mut seen = vec![0u64; groups_len];
        let mut rows: Vec<BTreeMap<i64, Sums>> = vec![BTreeMap::new(); groups_len];
        for (index, seen_ms, cells) in self.column_values(col_lo, col_hi, row_lo, row_hi) {
            let slot = usize::try_from(index.div_euclid(plan.col_factor) - plan.cg0).ok();
            let Some(slot) = slot else { continue };
            let (Some(seen_slot), Some(rows_slot)) = (seen.get_mut(slot), rows.get_mut(slot))
            else {
                continue;
            };
            *seen_slot += seen_ms;
            for (row, bid, ask) in cells {
                let sums = rows_slot
                    .entry(row.div_euclid(plan.row_factor))
                    .or_default();
                sums.bid += bid;
                sums.ask += ask;
            }
        }

        let mut draws = Vec::with_capacity(groups_len);
        let mut values = Vec::new();
        for (slot, row_sums) in rows.iter().enumerate() {
            let cg = plan.cg0 + slot as i64;
            let group_first = cg * plan.col_factor;
            let group_last = group_first + plan.col_factor - 1;
            let lo = group_first.max(plan.first);
            let hi = group_last.min(plan.last);
            if lo > hi {
                draws.push(GroupDraw {
                    start: 0,
                    end: 0,
                    state: GroupState::Outside,
                    rows: Vec::new(),
                });
                continue;
            }

            let span = u128::from((hi - lo + 1) as u64) * u128::from(column_ms)
                - if hi == plan.last {
                    u128::from(column_ms - plan.newest_span_ms)
                } else {
                    0
                };
            let group_seen = seen[slot];
            let known = group_seen > 0 && u128::from(group_seen) * 100 >= span * MIN_SEEN_PERCENT;

            let start = lo as u64 * column_ms;
            let end = if hi == plan.last {
                ((hi as u64 + 1) * column_ms)
                    .min(self.last_time.map_or(u64::MAX, UnixMs::as_u64))
                    .max(start)
            } else {
                (hi as u64 + 1) * column_ms
            };

            let mut group_rows = Vec::new();
            if known {
                let seen_f = group_seen as f64;
                for (&rg, sums) in row_sums {
                    let bid = sums.bid / seen_f;
                    let ask = sums.ask / seen_f;
                    if bid > 0.0 {
                        values.push(bid);
                    }
                    if ask > 0.0 {
                        values.push(ask);
                    }
                    group_rows.push((rg, bid, ask));
                }
            }
            draws.push(GroupDraw {
                start,
                end,
                state: if known {
                    GroupState::Known
                } else {
                    GroupState::Unknown
                },
                rows: group_rows,
            });
        }

        let scale = Scale::new(values);
        let mut view = LiquidityView::default();
        let mut unknown_run: Option<(u64, u64)> = None;
        let mut open_rects: BTreeMap<i64, OpenRect> = BTreeMap::new();
        let mut finished: Vec<LiquidityRect> = Vec::new();

        for (slot, draw) in draws.iter().enumerate() {
            let cg = plan.cg0 + slot as i64;

            match draw.state {
                GroupState::Unknown => match unknown_run.as_mut() {
                    Some(run) => run.1 = draw.end,
                    None => unknown_run = Some((draw.start, draw.end)),
                },
                _ => flush_unknown(&mut unknown_run, &mut view.unknown),
            }

            let mut current: BTreeMap<i64, (LiquiditySide, u8)> = BTreeMap::new();
            if let (GroupState::Known, Some(scale)) = (draw.state, scale.as_ref()) {
                for &(rg, bid, ask) in &draw.rows {
                    let (side, value) = if bid >= ask {
                        (LiquiditySide::Bid, bid)
                    } else {
                        (LiquiditySide::Ask, ask)
                    };
                    let shade = scale.shade(value, query.contrast);
                    if shade > 0 {
                        current.insert(rg, (side, shade));
                    }
                }
            }

            let previous = std::mem::take(&mut open_rects);
            for (rg, mut rect) in previous {
                let extends = current.get(&rg).is_some_and(|&(side, shade)| {
                    rect.group + 1 == cg && side == rect.side && shade == rect.shade
                });
                if extends {
                    current.remove(&rg);
                    rect.group = cg;
                    rect.end = draw.end;
                    open_rects.insert(rg, rect);
                } else {
                    finished.push(rect_to_view(rg, &rect, &plan, step));
                }
            }
            for (rg, (side, shade)) in current {
                open_rects.insert(
                    rg,
                    OpenRect {
                        group: cg,
                        side,
                        shade,
                        start: draw.start,
                        end: draw.end,
                    },
                );
            }
        }

        flush_unknown(&mut unknown_run, &mut view.unknown);
        // Time before the first book was never recorded, which is no gap.
        let first_column_ms = plan.first.max(0) as u64 * column_ms;
        if view
            .unknown
            .first()
            .is_some_and(|range| range.start.as_u64() <= first_column_ms)
        {
            view.unknown.remove(0);
        }
        for (rg, rect) in open_rects {
            finished.push(rect_to_view(rg, &rect, &plan, step));
        }

        finished.sort_by_key(|rect| (rect.start, rect.low));
        view.rects = finished;
        view
    }

    fn accrue(&mut self, held: &HeldBook, from: u64, to: u64) {
        let column_ms = self.column_ms;
        let mut start = from;
        while start < to {
            let column_start = start / column_ms;
            let index = i64::try_from(column_start).unwrap_or(i64::MAX);
            let end = to.min(column_start.saturating_add(1).saturating_mul(column_ms));
            let ms = end - start;
            let weight = ms as f64;

            let mut column = self.take_open_column(index);
            column.seen_ms += ms;
            for (&row, &qty) in &held.bids {
                column.cells.entry(row).or_default().bid += qty * weight;
            }
            for (&row, &qty) in &held.asks {
                column.cells.entry(row).or_default().ask += qty * weight;
            }
            self.open = Some(column);
            start = end;
        }
    }

    fn take_open_column(&mut self, index: i64) -> OpenColumn {
        match self.open.take() {
            Some(column) if column.index == index => column,
            Some(previous) => {
                self.close(previous);
                OpenColumn {
                    index,
                    seen_ms: 0,
                    cells: BTreeMap::new(),
                }
            }
            None => OpenColumn {
                index,
                seen_ms: 0,
                cells: BTreeMap::new(),
            },
        }
    }

    fn close(&mut self, column: OpenColumn) {
        let seen = column.seen_ms as f64;
        let cells = column
            .cells
            .into_iter()
            .map(|(row, sums)| Cell {
                row,
                bid: (sums.bid / seen) as f32,
                ask: (sums.ask / seen) as f32,
            })
            .collect();
        self.closed.push_back(ClosedColumn {
            index: column.index,
            seen_ms: column.seen_ms,
            cells,
        });
        while self.closed.len() > MAX_CLOSED_COLUMNS {
            self.closed.pop_front();
        }
    }

    fn index_bounds(&self) -> Option<(i64, i64)> {
        let first = self
            .closed
            .front()
            .map(|column| column.index)
            .or_else(|| self.open.as_ref().map(|column| column.index))?;
        let last = self
            .open
            .as_ref()
            .map(|column| column.index)
            .or_else(|| self.closed.back().map(|column| column.index))?;
        Some((first, last))
    }

    fn plan(&self, query: &LiquidityQuery) -> Option<Plan> {
        let step = self.row_step?;
        let (first, last) = self.index_bounds()?;
        let last_time = self.last_time?;
        if query.to <= query.from {
            return None;
        }

        let c0 = index_of(query.from.as_u64(), self.column_ms);
        let c1 = index_of(query.to.as_u64() - 1, self.column_ms);
        let (low, high) = if query.low <= query.high {
            (query.low, query.high)
        } else {
            (query.high, query.low)
        };
        let r0 = low.units.div_euclid(step.units);
        let r1 = high.units.div_euclid(step.units);

        let mut col_factor: i64 = 1;
        while col_factor < MAX_FACTOR
            && (col_factor as u64).saturating_mul(self.column_ms) < query.min_column_ms
        {
            col_factor *= 2;
        }
        let mut row_factor: i64 = 1;
        while row_factor < MAX_FACTOR && (row_factor as u64) < query.min_row_steps {
            row_factor *= 2;
        }

        loop {
            let cols = group_count(c0, c1, col_factor);
            let rows = group_count(r0, r1, row_factor);
            if cols.saturating_mul(rows) <= MAX_VIEW_CELLS as u64 {
                break;
            }
            if cols >= rows {
                col_factor = col_factor.saturating_mul(2);
            } else {
                row_factor = row_factor.saturating_mul(2);
            }
        }

        let newest_span_ms = last_time
            .as_u64()
            .saturating_sub((last as u64).saturating_mul(self.column_ms))
            .min(self.column_ms);
        Some(Plan {
            first,
            last,
            newest_span_ms,
            col_factor,
            row_factor,
            cg0: c0.div_euclid(col_factor),
            cg1: c1.div_euclid(col_factor),
            rg0: r0.div_euclid(row_factor),
            rg1: r1.div_euclid(row_factor),
        })
    }

    /// Columns whose index is in `[col_lo, col_hi]`, each with its seen time
    /// and its cells in `[row_lo, row_hi]` as quantity times milliseconds.
    fn column_values(
        &self,
        col_lo: i64,
        col_hi: i64,
        row_lo: i64,
        row_hi: i64,
    ) -> Vec<ColumnValues> {
        let mut out = Vec::new();
        for column in &self.closed {
            if column.index < col_lo || column.index > col_hi {
                continue;
            }
            let seen = column.seen_ms as f64;
            let start = column.cells.partition_point(|cell| cell.row < row_lo);
            let cells = column.cells[start..]
                .iter()
                .take_while(|cell| cell.row <= row_hi)
                .map(|cell| {
                    (
                        cell.row,
                        f64::from(cell.bid) * seen,
                        f64::from(cell.ask) * seen,
                    )
                })
                .collect();
            out.push((column.index, column.seen_ms, cells));
        }
        if let Some(column) = &self.open
            && column.index >= col_lo
            && column.index <= col_hi
        {
            let cells = column
                .cells
                .range(row_lo..=row_hi)
                .map(|(&row, sums)| (row, sums.bid, sums.ask))
                .collect();
            out.push((column.index, column.seen_ms, cells));
        }
        out
    }
}

fn flush_unknown(run: &mut Option<(u64, u64)>, out: &mut Vec<UnknownRange>) {
    if let Some((start, end)) = run.take() {
        out.push(UnknownRange {
            start: UnixMs::new(start),
            end: UnixMs::new(end),
        });
    }
}

fn rect_to_view(row_group: i64, rect: &OpenRect, plan: &Plan, step: PriceStep) -> LiquidityRect {
    let row_units = step.units.saturating_mul(plan.row_factor);
    let low = row_group.saturating_mul(row_units);
    LiquidityRect {
        start: UnixMs::new(rect.start),
        end: UnixMs::new(rect.end),
        low: Price::from_units(low),
        high: Price::from_units(low.saturating_add(row_units)),
        side: rect.side,
        shade: rect.shade,
    }
}

fn index_of(ms: u64, column_ms: u64) -> i64 {
    i64::try_from(ms / column_ms).unwrap_or(i64::MAX)
}

fn group_count(a: i64, b: i64, factor: i64) -> u64 {
    u64::try_from(b.div_euclid(factor) - a.div_euclid(factor) + 1).unwrap_or(0)
}

/// The levels a book keeps for a given range around its mid: bids at or above
/// `low`, asks at or below `high`, at most `MAX_LEVELS_PER_SIDE` per side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BookRange {
    pub(crate) mid: i64,
    low: i64,
    high: i64,
}

impl BookRange {
    fn around(mid: i64, half: i64) -> Self {
        Self {
            mid,
            low: mid.saturating_sub(half),
            high: mid.saturating_add(half),
        }
    }

    /// The range `range_bps` either side of the mid of an uncrossed, two-sided
    /// book. `None` for a one-sided or crossed book.
    pub(crate) fn from_book(depth: &Depth, range_bps: u16) -> Option<Self> {
        let (best_bid, best_ask) = top_of_book(depth)?;
        let mid = ((i128::from(best_bid) + i128::from(best_ask)) / 2) as i64;
        Some(Self::around(mid, half_range(mid, range_bps)))
    }

    /// Price units from the low to the high edge.
    pub(crate) fn span(self) -> i64 {
        self.high.saturating_sub(self.low)
    }

    pub(crate) fn bids(self, depth: &Depth) -> impl Iterator<Item = (&Price, &Qty)> {
        depth
            .bids
            .iter()
            .rev()
            .take_while(move |(price, _)| price.units >= self.low)
            .take(MAX_LEVELS_PER_SIDE)
    }

    pub(crate) fn asks(self, depth: &Depth) -> impl Iterator<Item = (&Price, &Qty)> {
        depth
            .asks
            .iter()
            .take_while(move |(price, _)| price.units <= self.high)
            .take(MAX_LEVELS_PER_SIDE)
    }
}

fn top_of_book(depth: &Depth) -> Option<(i64, i64)> {
    let bid = depth
        .bids
        .iter()
        .rev()
        .find(|(_, qty)| qty.to_f64() > 0.0)?
        .0
        .units;
    let ask = depth
        .asks
        .iter()
        .find(|(_, qty)| qty.to_f64() > 0.0)?
        .0
        .units;
    (bid < ask).then_some((bid, ask))
}

fn half_range(mid: i64, range_bps: u16) -> i64 {
    let half = i128::from(mid) * i128::from(range_bps) / 10_000;
    i64::try_from(half).unwrap_or(i64::MAX)
}

/// Smallest power-of-two multiple of the tick that fits the range around the
/// first mid into `TARGET_ROWS` rows.
fn step_for(min_tick: PriceStep, mid: i64, range_bps: u16) -> PriceStep {
    let half = half_range(mid, range_bps);
    let low = Price::from_units(mid.saturating_sub(half));
    let high = Price::from_units(mid.saturating_add(half));
    min_tick
        .nested_coarsened_to_fit(low, high, TARGET_ROWS)
        .unwrap_or(min_tick)
}

fn bin_book(depth: &Depth, range: BookRange, step: PriceStep) -> HeldBook {
    let mut book = HeldBook::default();

    for (price, qty) in range.bids(depth) {
        let quantity = qty.to_f64();
        if quantity > 0.0 {
            *book
                .bids
                .entry(price.units.div_euclid(step.units))
                .or_insert(0.0) += quantity;
        }
    }

    for (price, qty) in range.asks(depth) {
        let quantity = qty.to_f64();
        if quantity > 0.0 {
            *book
                .asks
                .entry(price.units.div_euclid(step.units))
                .or_insert(0.0) += quantity;
        }
    }
    book
}

/// Shade scale over the visible non-zero sizes of both sides.
#[derive(Debug, Clone, Copy)]
struct Scale {
    p50: f64,
    p99: f64,
}

impl Scale {
    fn new(mut values: Vec<f64>) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        values.sort_by(f64::total_cmp);
        Some(Self {
            p50: percentile(&values, LOW_PERCENT),
            p99: percentile(&values, HIGH_PERCENT),
        })
    }

    fn shade(&self, value: f64, contrast: HeatContrast) -> u8 {
        if !value.is_finite() || value <= 0.0 {
            return 0;
        }
        if self.p99 <= self.p50 {
            return FLAT_SHADE;
        }
        let max = f64::from(SHADE_MAX);
        match contrast {
            HeatContrast::Linear => ((value / self.p99).clamp(0.0, 1.0) * max).round() as u8,
            HeatContrast::Auto => {
                if value <= self.p50 {
                    return 0;
                }
                if value >= self.p99 {
                    return SHADE_MAX;
                }
                let t = (value.ln() - self.p50.ln()) / (self.p99.ln() - self.p50.ln());
                (1.0 + (t * (max - 1.0)).round()).clamp(1.0, max) as u8
            }
        }
    }
}

fn percentile(sorted: &[f64], percent: usize) -> f64 {
    let last = sorted.len().saturating_sub(1);
    let index = (last * percent + 50) / 100;
    sorted.get(index.min(last)).copied().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::unit::Qty;

    const COL: u64 = 1_000;
    const TICK: i64 = 100_000_000_000;
    const RANGE_BPS: u16 = 500;
    const HOLD: u64 = 10_000;

    fn price(dollars: i64) -> Price {
        Price::from_units(dollars * TICK)
    }

    fn depth(bids: &[(i64, f64)], asks: &[(i64, f64)]) -> Depth {
        Depth {
            bids: bids
                .iter()
                .map(|&(p, q)| (price(p), Qty::from_f64(q)))
                .collect(),
            asks: asks
                .iter()
                .map(|&(p, q)| (price(p), Qty::from_f64(q)))
                .collect(),
        }
    }

    fn grid() -> LiquidityGrid {
        LiquidityGrid::new(COL, PriceStep { units: TICK }, RANGE_BPS)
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

    fn normal_book(bid_qty: f64) -> Depth {
        depth(&[(99, bid_qty)], &[(101, 5.0)])
    }

    #[test]
    fn column_width_is_a_quarter_bar_and_at_least_a_second() {
        assert_eq!(column_ms_for_bar(60_000), 15_000);
        assert_eq!(column_ms_for_bar(1_000), 1_000);
        assert_eq!(
            LiquidityGrid::new(10, PriceStep { units: TICK }, 100).column_ms(),
            1_000
        );
    }

    #[test]
    fn row_step_fits_the_first_book_range_into_400_rows() {
        let mut g = LiquidityGrid::new(COL, PriceStep { units: 1 }, 100);
        assert!(g.record(&depth(&[(99, 1.0)], &[(101, 1.0)]), UnixMs::new(0), HOLD));
        let step = g.row_step().expect("step fixed by first book");
        assert!(step.units >= 1);
        let span = 2 * half_range(100 * TICK, 100);
        let rows = span / step.units;
        assert!(rows <= TARGET_ROWS as i64, "rows {rows} for step {step:?}");
    }

    #[test]
    fn time_weight_splits_exactly_at_a_column_edge() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(500), HOLD));
        assert!(g.record(&normal_book(4.0), UnixMs::new(1_500), HOLD));
        assert!(g.record(&normal_book(4.0), UnixMs::new(2_000), HOLD));

        assert_eq!(g.closed.len(), 1);
        let first = &g.closed[0];
        assert_eq!(first.index, 0);
        assert_eq!(first.seen_ms, 500);
        assert_eq!(first.cells[0].row, 99);
        assert_eq!(first.cells[0].bid, 10.0);

        let open = g.open.as_ref().expect("open column");
        assert_eq!(open.index, 1);
        assert_eq!(open.seen_ms, 1_000);
        let bid = open.cells[&99].bid;
        assert!((bid - (10.0 * 500.0 + 4.0 * 500.0)).abs() < 1e-9);
    }

    #[test]
    fn long_silence_is_unknown_time() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(0), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(1_000), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(50_000), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(51_000), HOLD));

        let view = g.view(query(0, 52_000));
        assert_eq!(
            view.unknown,
            vec![UnknownRange {
                start: UnixMs::new(1_000),
                end: UnixMs::new(50_000),
            }]
        );
    }

    #[test]
    fn time_before_the_first_book_is_no_gap() {
        let mut g = grid();
        // The first book comes late in its column, so most of it is unseen.
        for t in [900, 1_900, 2_900] {
            assert!(g.record(&normal_book(10.0), UnixMs::new(t), HOLD));
        }
        let view = g.view(query(0, 3_000));
        assert!(view.unknown.is_empty(), "unknown: {:?}", view.unknown);
    }

    #[test]
    fn mark_break_leaves_the_span_unknown() {
        let mut g = grid();
        for t in [0, 1_000, 2_000] {
            assert!(g.record(&normal_book(10.0), UnixMs::new(t), HOLD));
        }
        g.mark_break();
        assert!(g.record(&normal_book(10.0), UnixMs::new(5_000), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(6_000), HOLD));

        let view = g.view(query(0, 7_000));
        assert!(
            view.unknown.contains(&UnknownRange {
                start: UnixMs::new(2_000),
                end: UnixMs::new(5_000),
            }),
            "unknown: {:?}",
            view.unknown
        );
    }

    #[test]
    fn older_book_is_ignored_and_equal_time_replaces_the_hold() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(2_000), HOLD));
        assert!(!g.record(&normal_book(10.0), UnixMs::new(1_000), HOLD));
        assert_eq!(g.last_time(), Some(UnixMs::new(2_000)));

        assert!(g.record(&normal_book(3.0), UnixMs::new(2_000), HOLD));
        assert!(g.record(&normal_book(3.0), UnixMs::new(3_000), HOLD));
        let open = g.open.as_ref().expect("open column");
        assert_eq!(open.index, 2);
        assert_eq!(open.seen_ms, 1_000);
        assert!((open.cells[&99].bid - 3.0 * 1_000.0).abs() < 1e-9);
    }

    #[test]
    fn column_count_is_capped_and_oldest_are_dropped() {
        let mut g = grid();
        for i in 0..2_100u64 {
            assert!(g.record(&normal_book(1.0), UnixMs::new(i * COL), HOLD));
        }
        assert!(g.column_count() <= MAX_COLUMNS);
        assert_eq!(g.column_count(), MAX_COLUMNS);
        assert_eq!(g.closed.front().map(|c| c.index), Some(99));
    }

    #[test]
    fn rows_outside_the_range_are_not_recorded() {
        let mut g = grid();
        let wide = depth(&[(99, 10.0), (50, 1_000.0)], &[(101, 5.0), (200, 900.0)]);
        assert!(g.record(&wide, UnixMs::new(0), HOLD));
        assert!(g.record(&wide, UnixMs::new(1_000), HOLD));
        assert!(g.record(&wide, UnixMs::new(2_000), HOLD));
        let rows: Vec<i64> = g.closed[0].cells.iter().map(|c| c.row).collect();
        assert_eq!(rows, vec![99, 101]);
    }

    #[test]
    fn crossed_or_one_sided_book_breaks_the_hold() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(0), HOLD));
        assert!(!g.record(
            &depth(&[(102, 1.0)], &[(101, 1.0)]),
            UnixMs::new(1_000),
            HOLD
        ));
        assert!(g.held.is_none());
        assert!(!g.record(&depth(&[(99, 1.0)], &[]), UnixMs::new(2_000), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(3_000), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(4_000), HOLD));
        // Only the time after the resumed book is known; nothing before it.
        assert_eq!(g.column_count(), 1);
        let view = g.view(query(0, 5_000));
        assert!(view.unknown.is_empty());
        assert!(view.rects.iter().all(|r| r.start >= UnixMs::new(3_000)));
    }

    #[test]
    fn newest_column_is_judged_against_time_to_last_book() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(0), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(150), HOLD));
        let view = g.view(query(0, COL));
        assert!(view.unknown.is_empty());
        // Bid and ask are both drawn; with two values the book is flat.
        assert_eq!(view.rects.len(), 2);
        assert!(view.rects.iter().all(|r| r.shade == FLAT_SHADE));
    }

    #[test]
    fn equal_cells_in_neighbouring_columns_merge_into_one_rect() {
        let mut g = grid();
        for t in 0..=4 {
            assert!(g.record(&normal_book(10.0), UnixMs::new(t * COL), HOLD));
        }
        let view = g.view(query(0, 4 * COL));
        assert_eq!(view.rects.len(), 2, "{:?}", view.rects);
        for rect in &view.rects {
            assert_eq!(rect.start, UnixMs::new(0));
            assert_eq!(rect.end, UnixMs::new(4 * COL));
        }
        let bid = view.rects.iter().find(|r| r.side == LiquiditySide::Bid);
        assert_eq!(bid.map(|r| r.low), Some(price(99)));
        assert_eq!(bid.map(|r| r.high), Some(price(100)));
    }

    #[test]
    fn unknown_column_breaks_a_merge() {
        let mut g = grid();
        for t in 0..=2 {
            assert!(g.record(&normal_book(10.0), UnixMs::new(t * COL), HOLD));
        }
        // An 18 s silence is longer than the hold, so columns 2 to 19 stay unknown.
        assert!(g.record(&normal_book(10.0), UnixMs::new(20 * COL), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(21 * COL), HOLD));
        let view = g.view(query(0, 22 * COL));
        let bid_rects: Vec<_> = view
            .rects
            .iter()
            .filter(|r| r.side == LiquiditySide::Bid)
            .collect();
        assert_eq!(bid_rects.len(), 2, "{:?}", view.rects);
        assert_eq!(bid_rects[0].end, UnixMs::new(2 * COL));
        assert_eq!(bid_rects[1].start, UnixMs::new(20 * COL));
    }

    #[test]
    fn grouping_is_aligned_and_stable_under_pan() {
        let mut g = grid();
        for t in 0..=8 {
            assert!(g.record(&normal_book(10.0), UnixMs::new(t * COL), HOLD));
        }
        let mut base = query(0, 8 * COL);
        base.min_column_ms = 2 * COL;
        let mut panned = query(COL, 9 * COL);
        panned.min_column_ms = 2 * COL;

        let a = g.plan(&base).expect("plan");
        let b = g.plan(&panned).expect("plan");
        assert_eq!(a.col_factor, 2);
        assert_eq!(b.col_factor, 2);

        for view in [g.view(base), g.view(panned)] {
            assert!(!view.rects.is_empty());
            for rect in &view.rects {
                assert_eq!(rect.start.as_u64() % (2 * COL), 0, "{rect:?}");
            }
        }
    }

    #[test]
    fn cell_cap_is_honoured_for_a_large_view() {
        let mut g = grid();
        for t in 0..2_100u64 {
            let bids: Vec<(i64, f64)> = (0..50).map(|i| (99 - i, 1.0 + i as f64)).collect();
            let asks: Vec<(i64, f64)> = (0..50).map(|i| (101 + i, 1.0 + i as f64)).collect();
            assert!(g.record(&depth(&bids, &asks), UnixMs::new(t * COL), HOLD));
        }
        let mut wide = query(0, 2_100 * COL);
        wide.low = price(0);
        wide.high = price(1_000_000);
        wide.min_row_steps = 1;
        let plan = g.plan(&wide).expect("plan");
        let cells = (plan.cg1 - plan.cg0 + 1) as u64 * (plan.rg1 - plan.rg0 + 1) as u64;
        assert!(cells <= MAX_VIEW_CELLS as u64, "cells {cells}");
        let view = g.view(wide);
        assert!(view.rects.len() <= MAX_VIEW_CELLS);
    }

    #[test]
    fn min_sizes_increase_the_grouping_factors() {
        let mut g = grid();
        for t in 0..=3 {
            assert!(g.record(&normal_book(10.0), UnixMs::new(t * COL), HOLD));
        }
        let mut q = query(0, 3 * COL);
        q.min_column_ms = 3_000;
        q.min_row_steps = 3;
        let plan = g.plan(&q).expect("plan");
        assert_eq!(plan.col_factor, 4);
        assert_eq!(plan.row_factor, 4);
    }

    #[test]
    fn scale_flat_book_and_single_cell_use_the_flat_shade() {
        let flat = Scale::new(vec![5.0, 5.0, 5.0]).expect("scale");
        assert_eq!(flat.shade(5.0, HeatContrast::Auto), FLAT_SHADE);
        assert_eq!(flat.shade(5.0, HeatContrast::Linear), FLAT_SHADE);

        let single = Scale::new(vec![42.0]).expect("scale");
        assert_eq!(single.shade(42.0, HeatContrast::Auto), FLAT_SHADE);
        assert!(Scale::new(Vec::new()).is_none());
    }

    #[test]
    fn scale_auto_is_log_between_p50_and_p99() {
        let values: Vec<f64> = (1..=100).map(f64::from).collect();
        let scale = Scale::new(values).expect("scale");
        assert_eq!(scale.p50, 51.0);
        assert_eq!(scale.p99, 99.0);
        assert_eq!(scale.shade(51.0, HeatContrast::Auto), 0);
        assert_eq!(scale.shade(99.0, HeatContrast::Auto), SHADE_MAX);
        assert_eq!(scale.shade(1_000.0, HeatContrast::Auto), SHADE_MAX);
        let mid = scale.shade(70.0, HeatContrast::Auto);
        assert!(mid > 0 && mid < SHADE_MAX, "mid {mid}");
        assert_eq!(scale.shade(99.0, HeatContrast::Linear), SHADE_MAX);
        assert_eq!(scale.shade(49.5, HeatContrast::Linear), 8);
    }

    #[test]
    fn empty_grid_draws_nothing() {
        let g = grid();
        let view = g.view(query(0, 10 * COL));
        assert!(view.rects.is_empty());
        assert!(view.unknown.is_empty());
    }

    #[test]
    fn clear_resets_the_grid() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(0), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(500), HOLD));
        g.clear();
        assert_eq!(g.column_count(), 0);
        assert!(g.row_step().is_none());
        assert!(g.record(&normal_book(10.0), UnixMs::new(100), HOLD));
    }

    #[test]
    fn range_change_keeps_columns_only_when_the_step_is_equal() {
        let mut g = grid();
        assert!(g.record(&normal_book(10.0), UnixMs::new(0), HOLD));
        assert!(g.record(&normal_book(10.0), UnixMs::new(1_000), HOLD));
        assert!(g.set_range_bps(200));
        assert_eq!(g.column_count(), 1);

        let mut tiny = LiquidityGrid::new(COL, PriceStep { units: 1 }, 100);
        assert!(tiny.record(&depth(&[(99, 1.0)], &[(101, 1.0)]), UnixMs::new(0), HOLD));
        assert!(tiny.record(
            &depth(&[(99, 1.0)], &[(101, 1.0)]),
            UnixMs::new(1_000),
            HOLD
        ));
        assert!(!tiny.set_range_bps(500));
        assert_eq!(tiny.column_count(), 0);
    }

    #[test]
    fn bin_book_counts_every_level_inside_the_range() {
        let mid = 1_000_000;
        let step = PriceStep { units: 1 };
        let bids = (1..=3_000).map(|i| (Price::from_units(mid - i), Qty::from_f64(1.0)));
        let asks = (1..=3_000).map(|i| (Price::from_units(mid + i), Qty::from_f64(2.0)));
        let depth = Depth {
            bids: bids.collect(),
            asks: asks.collect(),
        };

        let book = bin_book(&depth, BookRange::around(mid, 5_000), step);

        assert_eq!(book.bids.len(), 3_000);
        assert_eq!(book.asks.len(), 3_000);
        let bid_total: f64 = book.bids.values().sum();
        let ask_total: f64 = book.asks.values().sum();
        assert!((bid_total - 3_000.0).abs() < 1e-9, "bid total {bid_total}");
        assert!((ask_total - 6_000.0).abs() < 1e-9, "ask total {ask_total}");

        // Levels beyond the range are left out, even when they are on the book.
        let narrow = bin_book(&depth, BookRange::around(mid, 1_000), step);
        assert_eq!(narrow.bids.len(), 1_000);
        assert_eq!(narrow.asks.len(), 1_000);
    }

    #[test]
    fn contrast_display_and_default() {
        assert_eq!(HeatContrast::default(), HeatContrast::Auto);
        assert_eq!(HeatContrast::Auto.to_string(), "Auto");
        assert_eq!(HeatContrast::Linear.to_string(), "Linear");
    }
}
