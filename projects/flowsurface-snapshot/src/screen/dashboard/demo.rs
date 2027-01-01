use crate::connector::fetcher::{self, FetchRange, FetchSpec, FetchedData};
use data::chart::kline::OpenInterestSeries;
use exchange::{
    Kline, PushFrequency, Ticker, TickerInfo, Timeframe, Trade, UnixMs, UpdateCoverage, UpdateMeta,
    adapter::{Exchange, StreamKind, StreamTicksize},
    depth::Depth,
    unit::{
        Qty,
        qty::{SizeUnit, volume_size_unit},
    },
};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
    time::Instant,
};

mod market;

pub const MAX_DEMO_TRADE_QUEUE: usize = 256;
pub const MAX_DEMO_DEPTH_QUEUE: usize = 64;
pub const MAX_DEMO_KLINE_QUEUE: usize = 64;
pub const MAX_DEMO_FETCH_QUEUE: usize = 32;

const DEMO_STEP_INTERVAL_MS: u64 = 250;
const DEMO_MAX_HISTORY_BARS: u64 = 1_000;
/// Profile sources ask for short bars over many sessions, and ask again for
/// whatever part of the range an answer leaves out.
const DEMO_MAX_PROFILE_BARS: u64 = 50_000;

/// Startup footprint seed: the trades of this many bars before the anchor
/// bar (and of the forming bar), capped at an hour.
const STARTUP_TRADE_BARS: u64 = 12;
/// Open interest points per request.
const DEMO_MAX_OPEN_INTEREST_POINTS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FeedSource {
    #[default]
    None,
    Demo,
    Replay,
    Paper,
    Live {
        connected: bool,
    },
}

impl FeedSource {
    pub const fn status_label(self) -> &'static str {
        match self {
            Self::None => "No stream",
            Self::Demo => "DEMO (Offline)",
            Self::Replay => "REPLAY",
            Self::Paper => "PAPER",
            Self::Live { connected: true } => "LIVE",
            Self::Live { connected: false } => "LIVE (DISCONNECTED)",
        }
    }

    pub const fn pane_badge_label(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Demo => Some("DEMO"),
            Self::Replay => Some("REPLAY"),
            Self::Paper => Some("PAPER"),
            Self::Live { connected: true } => Some("LIVE"),
            Self::Live { connected: false } => Some("DISCONNECTED"),
        }
    }

    pub const fn is_demo(self) -> bool {
        matches!(self, Self::Demo)
    }

    pub const fn is_replay(self) -> bool {
        matches!(self, Self::Replay)
    }

    pub const fn is_paper(self) -> bool {
        matches!(self, Self::Paper)
    }

    pub const fn is_live_mode(self) -> bool {
        matches!(self, Self::Live { .. })
    }

    pub const fn uses_live_transport(self) -> bool {
        matches!(self, Self::Live { .. })
    }

    /// Only an active, connected live feed may satisfy the public-feed
    /// acceptance check. DEMO, replay, paper, and disconnected live feeds
    /// never satisfy it.
    pub const fn satisfies_public_feed_acceptance(self) -> bool {
        matches!(self, Self::Live { connected: true })
    }

    /// Feed source to keep when initializing parked content on `ResolveContent`.
    /// Non-live modes (`Demo`, `Replay`, `Paper`) retain their mode; `None` and
    /// `Live` become disconnected `Live` until a stream delivers live data.
    pub const fn resolved_content_source(self) -> Self {
        match self {
            Self::Demo => Self::Demo,
            Self::Replay => Self::Replay,
            Self::Paper => Self::Paper,
            Self::None | Self::Live { .. } => Self::Live { connected: false },
        }
    }
}

impl From<FeedSource> for data::layout::PersistedFeedSource {
    fn from(source: FeedSource) -> Self {
        match source {
            FeedSource::None => Self::None,
            FeedSource::Demo => Self::Demo,
            FeedSource::Replay => Self::Replay,
            FeedSource::Paper => Self::Paper,
            FeedSource::Live { .. } => Self::Live,
        }
    }
}

impl From<data::layout::PersistedFeedSource> for FeedSource {
    fn from(source: data::layout::PersistedFeedSource) -> Self {
        match source {
            data::layout::PersistedFeedSource::None => Self::None,
            data::layout::PersistedFeedSource::Demo => Self::Demo,
            data::layout::PersistedFeedSource::Replay => Self::Replay,
            data::layout::PersistedFeedSource::Paper => Self::Paper,
            data::layout::PersistedFeedSource::Live => Self::Live { connected: false },
        }
    }
}

pub fn demo_ticker() -> TickerInfo {
    TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        0.1,
        0.001,
        None,
    )
}

#[derive(Debug, Clone)]
pub struct DemoTradeBatch {
    pub pane_id: Option<uuid::Uuid>,
    pub stream: StreamKind,
    pub trades: Vec<Trade>,
    pub update_t: UnixMs,
    pub meta: UpdateMeta,
}

#[derive(Debug, Clone)]
pub struct DemoDepthUpdate {
    pub pane_id: Option<uuid::Uuid>,
    pub stream: StreamKind,
    pub depth: Arc<Depth>,
    pub update_t: UnixMs,
    pub meta: UpdateMeta,
}

#[derive(Debug, Clone)]
pub struct DemoKlineUpdate {
    pub pane_id: Option<uuid::Uuid>,
    pub stream: StreamKind,
    pub kline: Kline,
    pub meta: UpdateMeta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DemoQueueStats {
    pub trade_queue_len: usize,
    pub depth_queue_len: usize,
    pub kline_queue_len: usize,
    pub fetch_queue_len: usize,
    pub pending_paint_panes: usize,
    pub coalesced_paint_count: u64,
    pub flushed_paint_count: u64,
    pub dropped_trade_batches: u64,
    pub dropped_depth_updates: u64,
    pub dropped_kline_updates: u64,
    pub dropped_fetch_updates: u64,
}

pub struct DemoPipeline {
    anchor_ms: u64,
    step_index: u64,
    trade_seq: u64,
    depth_seq: u64,
    depth_snapshot_sent: bool,
    last_step_at: Option<Instant>,
    trade_queue: VecDeque<DemoTradeBatch>,
    depth_queue: VecDeque<DemoDepthUpdate>,
    kline_queue: VecDeque<DemoKlineUpdate>,
    fetch_queue: VecDeque<fetcher::FetchUpdate>,
    pending_paints: BTreeSet<uuid::Uuid>,
    seeded_trade_panes: BTreeSet<uuid::Uuid>,
    coalesced_paint_count: u64,
    flushed_paint_count: u64,
    dropped_trade_batches: u64,
    dropped_depth_updates: u64,
    dropped_kline_updates: u64,
    dropped_fetch_updates: u64,
}

impl Default for DemoPipeline {
    fn default() -> Self {
        Self::new()
    }
}

impl DemoPipeline {
    pub fn new() -> Self {
        Self::new_with_anchor(UnixMs::now().as_u64())
    }

    pub fn new_with_anchor(anchor_ms: u64) -> Self {
        // Slots are whole multiples of the step, so the pipeline's slot grid
        // lines up. Rounded up, so the anchor is never before the moment it was asked for.
        let anchor_ms = anchor_ms.div_ceil(DEMO_STEP_INTERVAL_MS) * DEMO_STEP_INTERVAL_MS;
        Self {
            anchor_ms,
            step_index: 0,
            trade_seq: 0,
            depth_seq: 0,
            depth_snapshot_sent: false,
            last_step_at: None,
            trade_queue: VecDeque::with_capacity(MAX_DEMO_TRADE_QUEUE),
            depth_queue: VecDeque::with_capacity(MAX_DEMO_DEPTH_QUEUE),
            kline_queue: VecDeque::with_capacity(MAX_DEMO_KLINE_QUEUE),
            fetch_queue: VecDeque::with_capacity(MAX_DEMO_FETCH_QUEUE),
            pending_paints: BTreeSet::new(),
            seeded_trade_panes: BTreeSet::new(),
            coalesced_paint_count: 0,
            flushed_paint_count: 0,
            dropped_trade_batches: 0,
            dropped_depth_updates: 0,
            dropped_kline_updates: 0,
            dropped_fetch_updates: 0,
        }
    }

    pub fn anchor_ms(&self) -> u64 {
        self.anchor_ms
    }

    pub fn stats(&self) -> DemoQueueStats {
        DemoQueueStats {
            trade_queue_len: self.trade_queue.len(),
            depth_queue_len: self.depth_queue.len(),
            kline_queue_len: self.kline_queue.len(),
            fetch_queue_len: self.fetch_queue.len(),
            pending_paint_panes: self.pending_paints.len(),
            coalesced_paint_count: self.coalesced_paint_count,
            flushed_paint_count: self.flushed_paint_count,
            dropped_trade_batches: self.dropped_trade_batches,
            dropped_depth_updates: self.dropped_depth_updates,
            dropped_kline_updates: self.dropped_kline_updates,
            dropped_fetch_updates: self.dropped_fetch_updates,
        }
    }

    /// Trades are never coalesced: each batch stays distinct, bounded by
    /// `MAX_DEMO_TRADE_QUEUE`.
    pub fn enqueue_trades(&mut self, item: DemoTradeBatch) -> bool {
        if self.trade_queue.len() >= MAX_DEMO_TRADE_QUEUE {
            self.dropped_trade_batches = self.dropped_trade_batches.saturating_add(1);
            return false;
        }
        self.trade_queue.push_back(item);
        true
    }

    pub fn enqueue_depth(&mut self, item: DemoDepthUpdate) -> bool {
        if self.depth_queue.len() >= MAX_DEMO_DEPTH_QUEUE {
            self.dropped_depth_updates = self.dropped_depth_updates.saturating_add(1);
            return false;
        }
        self.depth_queue.push_back(item);
        true
    }

    pub fn enqueue_kline(&mut self, item: DemoKlineUpdate) -> bool {
        if self.kline_queue.len() >= MAX_DEMO_KLINE_QUEUE {
            self.dropped_kline_updates = self.dropped_kline_updates.saturating_add(1);
            return false;
        }
        self.kline_queue.push_back(item);
        true
    }

    pub fn enqueue_fetch(&mut self, item: fetcher::FetchUpdate) -> bool {
        if self.fetch_queue.len() >= MAX_DEMO_FETCH_QUEUE {
            self.dropped_fetch_updates = self.dropped_fetch_updates.saturating_add(1);
            return false;
        }
        self.fetch_queue.push_back(item);
        true
    }

    /// Coalesce paints per pane so redundant redraws collapse to one pending
    /// paint per dirty pane.
    pub fn request_paint(&mut self, pane_id: uuid::Uuid) {
        if !self.pending_paints.insert(pane_id) {
            self.coalesced_paint_count = self.coalesced_paint_count.saturating_add(1);
        }
    }

    pub fn take_pending_paints(&mut self) -> Vec<uuid::Uuid> {
        let panes: Vec<uuid::Uuid> = self.pending_paints.iter().copied().collect();
        self.pending_paints.clear();
        self.flushed_paint_count = self.flushed_paint_count.saturating_add(panes.len() as u64);
        panes
    }

    pub fn pop_fetch(&mut self) -> Option<fetcher::FetchUpdate> {
        self.fetch_queue.pop_front()
    }

    pub fn pop_kline(&mut self) -> Option<DemoKlineUpdate> {
        self.kline_queue.pop_front()
    }

    pub fn pop_depth(&mut self) -> Option<DemoDepthUpdate> {
        self.depth_queue.pop_front()
    }

    pub fn pop_trades(&mut self) -> Option<DemoTradeBatch> {
        self.trade_queue.pop_front()
    }

    pub fn is_step_due(&self, now: Instant) -> bool {
        self.last_step_at.is_none_or(|prev| {
            now.saturating_duration_since(prev)
                >= std::time::Duration::from_millis(DEMO_STEP_INTERVAL_MS)
        })
    }

    pub fn clear_pane(&mut self, pane_id: uuid::Uuid) {
        self.trade_queue
            .retain(|item| item.pane_id != Some(pane_id));
        self.depth_queue
            .retain(|item| item.pane_id != Some(pane_id));
        self.kline_queue
            .retain(|item| item.pane_id != Some(pane_id));
        self.fetch_queue.retain(|item| match item {
            fetcher::FetchUpdate::Data { pane_id: id, .. }
            | fetcher::FetchUpdate::Error { pane_id: id, .. } => *id != pane_id,
        });
        self.pending_paints.remove(&pane_id);
        self.seeded_trade_panes.remove(&pane_id);
        self.resend_depth_snapshot();
    }

    /// Makes the next depth update a full book, for panes that start over and
    /// can't use an incremental one.
    pub fn resend_depth_snapshot(&mut self) {
        self.depth_snapshot_sent = false;
    }

    pub fn clear_all(&mut self) {
        self.step_index = 0;
        self.trade_seq = 0;
        self.depth_seq = 0;
        self.depth_snapshot_sent = false;
        self.last_step_at = None;
        self.trade_queue.clear();
        self.depth_queue.clear();
        self.kline_queue.clear();
        self.fetch_queue.clear();
        self.pending_paints.clear();
        self.seeded_trade_panes.clear();
    }

    /// One-time startup seed for a footprint pane: the real trades of the
    /// last twelve bars before the anchor bar and of the forming bar (at
    /// most an hour back), as historical data through the production
    /// fetched-trades path. Queued by `step_demo` after the startup kline
    /// fetches, so the bars already exist when the trades land. It carries
    /// no request id because no fetch-plan request is pending for it. Live
    /// steps start at the anchor, so nothing is counted twice. Re-armed by
    /// `clear_pane` / `clear_all`.
    pub fn take_startup_trades(
        &mut self,
        pane_id: uuid::Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<fetcher::FetchUpdate> {
        if !self.seeded_trade_panes.insert(pane_id) {
            return None;
        }
        let bar_ms = timeframe.to_milliseconds().max(1);
        let batch = market::startup_trades(self.anchor_ms, bar_ms, STARTUP_TRADE_BARS, ticker);
        let until = UnixMs::from_millis(self.anchor_ms);
        let has_data = !batch.is_empty();
        Some(fetcher::FetchUpdate::Data {
            pane_id,
            stream: StreamKind::Trades {
                ticker_info: ticker,
            },
            data: FetchedData::Trades {
                batch,
                until_time: until,
                is_batches_done: true,
                has_data,
                req_id: None,
            },
        })
    }

    pub fn generate_step(
        &mut self,
        ticker: TickerInfo,
        generation: u64,
        timeframes: &[Timeframe],
        depth_aggr: StreamTicksize,
        push_freq: PushFrequency,
        now: Instant,
    ) {
        self.last_step_at = Some(now);
        let step = self.step_index;
        self.step_index = self.step_index.saturating_add(1);

        let offset_ms = step.saturating_mul(DEMO_STEP_INTERVAL_MS);
        let event_ms = self.anchor_ms.saturating_add(offset_ms);
        let event_time = UnixMs::from_millis(event_ms);
        // Slots are 250 ms, and the anchor is aligned to them, so this step
        // covers exactly one slot of the market.
        let slot = event_ms / DEMO_STEP_INTERVAL_MS;
        let slot_end = (slot + 1) * DEMO_STEP_INTERVAL_MS;

        let depth_stream = StreamKind::Depth {
            ticker_info: ticker,
            depth_aggr,
            push_freq,
        };
        let trade_stream = StreamKind::Trades {
            ticker_info: ticker,
        };

        // 1. Live candle for each timeframe: the forming bar up to this slot,
        // read from the same market as history, so it agrees with it.
        // Live klines carry no source sequence, so each timeframe is sent
        // without one. Several timeframes of one instrument can share a pane
        // (the TPO and profile sources add an M1 stream), and a shared
        // per-instrument sequence would reject the other timeframe's bars.
        for &timeframe in timeframes {
            let bar_time = event_time.floor_to(timeframe);
            let dt = timeframe.to_milliseconds().max(1);
            let kline = market::kline(bar_time.as_u64(), dt, slot_end, ticker);
            let _ = self.enqueue_kline(DemoKlineUpdate {
                pane_id: None,
                stream: StreamKind::Kline {
                    ticker_info: ticker,
                    timeframe,
                },
                kline,
                meta: UpdateMeta::new(
                    generation,
                    ticker,
                    event_time,
                    event_time,
                    None,
                    None,
                    UpdateCoverage::Complete,
                ),
            });
        }

        // 2. Orderbook depth (initial snapshot, then incremental updates).
        let depth_next_seq = self.depth_seq.saturating_add(1);
        let (depth_prev, depth_coverage) = if !self.depth_snapshot_sent {
            (None, UpdateCoverage::Snapshot)
        } else {
            (Some(self.depth_seq), UpdateCoverage::Complete)
        };
        let depth = Arc::new(market::book(event_ms, ticker));
        if self.enqueue_depth(DemoDepthUpdate {
            pane_id: None,
            stream: depth_stream,
            depth,
            update_t: event_time,
            meta: UpdateMeta::new(
                generation,
                ticker,
                event_time,
                event_time,
                Some(depth_next_seq),
                depth_prev,
                depth_coverage,
            ),
        }) {
            self.depth_seq = depth_next_seq;
            if depth_coverage == UpdateCoverage::Snapshot {
                self.depth_snapshot_sent = true;
            }
        }

        // 3. The slot's trades, queued individually (never coalesced).
        for trade in market::slot_trades(slot, ticker) {
            let trade_next_seq = self.trade_seq.saturating_add(1);
            let trade_prev = (self.trade_seq > 0).then_some(self.trade_seq);
            if self.enqueue_trades(DemoTradeBatch {
                pane_id: None,
                stream: trade_stream,
                trades: vec![trade],
                update_t: trade.time,
                meta: UpdateMeta::new(
                    generation,
                    ticker,
                    trade.time,
                    trade.time,
                    Some(trade_next_seq),
                    trade_prev,
                    UpdateCoverage::Complete,
                ),
            }) {
                self.trade_seq = trade_next_seq;
            }
        }
    }
}

pub fn fulfill_fetch_requests(
    pane_id: uuid::Uuid,
    ready_streams: &[StreamKind],
    requests: &[FetchSpec],
    anchor_ms: u64,
) -> Vec<fetcher::FetchUpdate> {
    let mut updates = Vec::with_capacity(requests.len());

    for req in requests {
        let Some(stream) = resolve_stream_for_fetch(ready_streams, req) else {
            continue;
        };

        let data = match req.fetch {
            FetchRange::Kline(from, to) => {
                // Requests are made by the clock. An anchor behind it gets the
                // same span of history, ending at the anchor.
                let from = from.min(UnixMs::from_millis(
                    anchor_ms.saturating_sub(to.saturating_diff(from)),
                ));
                let timeframe = match stream {
                    StreamKind::Kline { timeframe, .. } => timeframe,
                    _ => Timeframe::M5,
                };
                let bars = historical_klines(
                    stream.ticker_info(),
                    timeframe,
                    from,
                    anchor_ms,
                    DEMO_MAX_HISTORY_BARS,
                    false,
                );
                FetchedData::Klines {
                    has_data: !bars.is_empty(),
                    data: bars,
                    req_id: Some(req.req_id),
                    is_batches_done: true,
                }
            }
            FetchRange::ProfileKline {
                timeframe, from, ..
            } => {
                let bars = historical_klines(
                    stream.ticker_info(),
                    timeframe,
                    from,
                    anchor_ms,
                    DEMO_MAX_PROFILE_BARS,
                    true,
                );
                FetchedData::Klines {
                    has_data: !bars.is_empty(),
                    data: bars,
                    req_id: Some(req.req_id),
                    is_batches_done: true,
                }
            }
            FetchRange::Trades(from, to) => {
                let trades = market::history_trades(
                    from.as_u64(),
                    to.as_u64(),
                    anchor_ms,
                    stream.ticker_info(),
                );
                FetchedData::Trades {
                    has_data: !trades.is_empty(),
                    batch: trades,
                    until_time: to,
                    is_batches_done: true,
                    req_id: Some(req.req_id),
                }
            }
            FetchRange::OpenInterest { from, to } => {
                let points = open_interest_points(from, to);
                FetchedData::OpenInterest {
                    series: OpenInterestSeries::from_points(points),
                    req_id: Some(req.req_id),
                }
            }
        };

        updates.push(fetcher::FetchUpdate::Data {
            pane_id,
            stream,
            data,
        });
    }

    updates
}

fn resolve_stream_for_fetch(ready_streams: &[StreamKind], req: &FetchSpec) -> Option<StreamKind> {
    if let Some(stream) = req.stream {
        return Some(stream);
    }
    match req.fetch {
        FetchRange::Kline(..)
        | FetchRange::ProfileKline { .. }
        | FetchRange::OpenInterest { .. } => ready_streams
            .iter()
            .find(|s| matches!(s, StreamKind::Kline { .. }))
            .cloned(),
        FetchRange::Trades(..) => ready_streams
            .iter()
            .find(|s| matches!(s, StreamKind::Trades { .. } | StreamKind::Kline { .. }))
            .cloned(),
    }
}

/// A demo quantity given in base units, expressed in the unit the app reads
/// volume in: base as is, or its quote value at `price`.
pub(super) fn demo_qty(base: f64, price: f64) -> Qty {
    match volume_size_unit() {
        SizeUnit::Base => Qty::from_f64(base),
        SizeUnit::Quote => Qty::from_f64(base * price),
    }
}

fn tick_step(ticker: TickerInfo) -> f64 {
    ticker.min_ticksize.as_f64().max(0.01)
}

/// Historical klines from `from` up to the anchor's forming bar, at most
/// `max_bars` bars. The forming bar is always the last one, cut at the
/// anchor, so no bar past the anchor is ever returned. `sampled` uses the
/// cheaper sampled kline for every bar (profile requests).
fn historical_klines(
    ticker: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    anchor_ms: u64,
    max_bars: u64,
    sampled: bool,
) -> Vec<Kline> {
    let dt = timeframe.to_milliseconds().max(1);
    let end_ms = UnixMs::from_millis(anchor_ms).floor_to(timeframe).as_u64();
    let requested_start = from.floor_to(timeframe).as_u64();
    let start_ms = requested_start.max(end_ms.saturating_sub(max_bars.saturating_mul(dt)));

    let mut bars = Vec::new();
    let mut cur = start_ms;
    while cur <= end_ms {
        let until = cur.saturating_add(dt).min(anchor_ms);
        bars.push(if sampled {
            market::kline_sampled(cur, dt, until, ticker, 6)
        } else {
            market::kline(cur, dt, until, ticker)
        });
        cur = cur.saturating_add(dt);
    }

    bars
}

fn open_interest_points(from: UnixMs, to: UnixMs) -> Vec<(UnixMs, f64)> {
    let from_ms = from.as_u64();
    let to_ms = to.as_u64().max(from_ms);
    let step = ((to_ms.saturating_sub(from_ms)) / 16).max(60_000);
    let mut points = Vec::new();
    let mut cur = from_ms;
    while cur <= to_ms && points.len() < DEMO_MAX_OPEN_INTEREST_POINTS {
        points.push((UnixMs::from_millis(cur), market::open_interest(cur)));
        cur = cur.saturating_add(step);
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::dashboard::{Dashboard, pane::Content};
    use data::chart::kline::LiquidityMarks;
    use data::chart::kline::liquidity_marks::MarkKind;
    use data::layout::pane::ContentKind;
    use exchange::unit::PriceStep;
    use exchange::{Volume, unit::Price};
    use std::collections::BTreeMap;
    use std::time::Instant;

    /// 2026-01-01 00:00 UTC, the start of a six-minute iceberg cycle, plus
    /// offsets that stay on 250 ms slot boundaries.
    const EPOCH_2026: u64 = 1_767_225_600_000;
    const ANCHORS: [u64; 3] = [
        EPOCH_2026 + 1_000,
        EPOCH_2026 + 86_250,
        EPOCH_2026 + 299_750,
    ];

    fn buy_sell(trades: &[Trade]) -> (Qty, Qty) {
        trades
            .iter()
            .fold((Qty::ZERO, Qty::ZERO), |(buy, sell), trade| {
                if trade.is_sell {
                    (buy, sell + trade.qty)
                } else {
                    (buy + trade.qty, sell)
                }
            })
    }

    /// Each five-minute bar of the startup seed, and the forming bar, has
    /// footprint trades inside its low..high, and their summed quantity is
    /// the kline volume.
    #[test]
    fn demo_footprint_trades_fit_their_bars_and_sum_to_the_volume() {
        let ticker = demo_ticker();
        let dt = Timeframe::M5.to_milliseconds();
        for anchor in ANCHORS {
            let anchor_bar = anchor - anchor % dt;
            let trades = market::startup_trades(anchor, dt, STARTUP_TRADE_BARS, ticker);
            let bars = (anchor_bar - STARTUP_TRADE_BARS * dt..anchor_bar)
                .step_by(dt as usize)
                .chain(std::iter::once(anchor_bar));
            for bar in bars {
                let until = (bar + dt).min(anchor);
                let kline = market::kline(bar, dt, until, ticker);
                let in_bar: Vec<Trade> = trades
                    .iter()
                    .filter(|t| (bar..until).contains(&t.time.as_u64()))
                    .copied()
                    .collect();
                assert!(!in_bar.is_empty(), "bar {bar} has no footprint trades");
                for trade in &in_bar {
                    assert!(
                        trade.price >= kline.low && trade.price <= kline.high,
                        "trade at {:?} outside bar {bar} low {:?} high {:?}",
                        trade.price,
                        kline.low,
                        kline.high
                    );
                }
                let (buy, sell) = buy_sell(&in_bar);
                assert_eq!(kline.volume, Volume::BuySell(buy, sell), "bar {bar}");
            }
        }
    }

    /// Over 160 five-minute bars the median range is $40 to $250, and no
    /// close is more than $15 from the next open.
    #[test]
    fn demo_five_minute_bars_have_real_ranges_and_no_gaps() {
        let ticker = demo_ticker();
        let dt = Timeframe::M5.to_milliseconds();
        let anchor = ANCHORS[1];
        let bars = historical_klines(
            ticker,
            Timeframe::M5,
            UnixMs::from_millis(anchor - DEMO_MAX_HISTORY_BARS * dt),
            anchor,
            DEMO_MAX_HISTORY_BARS,
            false,
        );
        assert!(bars.len() >= 160, "got {} bars", bars.len());

        let mut ranges: Vec<f64> = bars
            .iter()
            .map(|bar| bar.high.to_f64() - bar.low.to_f64())
            .collect();
        ranges.sort_by(f64::total_cmp);
        let median = ranges[ranges.len() / 2];
        assert!(
            (40.0..=250.0).contains(&median),
            "median 5m range {median} outside $40..250"
        );

        for pair in bars.windows(2) {
            let gap = (pair[1].open.to_f64() - pair[0].close.to_f64()).abs();
            assert!(gap <= 15.0, "gap {gap} at {:?}", pair[1].time);
        }
    }

    fn side_median(side: &BTreeMap<Price, Qty>) -> f64 {
        let mut sizes: Vec<f64> = side.values().map(|q| q.to_f64()).collect();
        sizes.sort_by(f64::total_cmp);
        sizes[sizes.len() / 2]
    }

    /// The book is never empty and never crossed. A level of at least five
    /// times the median side size stands for five seconds or more within a
    /// ten-minute run. The size at a fixed grid price moves slowly.
    #[test]
    fn demo_book_is_uncrossed_and_walls_stand_and_levels_move_slowly() {
        let ticker = demo_ticker();
        let start = ANCHORS[0];
        let mid0 = market::price(start, ticker);
        let fixed = Price::from_f64((mid0 / 2.5).round() * 2.5 - 50.0);

        let mut wall_run: BTreeMap<(bool, Price), u32> = BTreeMap::new();
        let mut longest_wall_steps = 0u32;
        let mut previous_fixed: Option<f64> = None;
        let mut max_relative_move = 0.0f64;

        for step in 0..2_400u64 {
            let ms = start + step * DEMO_STEP_INTERVAL_MS;
            let depth = market::book(ms, ticker);
            assert!(!depth.bids.is_empty() && !depth.asks.is_empty());
            let best_bid = *depth.bids.keys().next_back().expect("bid");
            let best_ask = *depth.asks.keys().next().expect("ask");
            assert!(best_bid < best_ask, "crossed book at {ms}");

            let mut walls = BTreeSet::new();
            for (is_bid, side) in [(true, &depth.bids), (false, &depth.asks)] {
                let threshold = 5.0 * side_median(side);
                for (price, qty) in side {
                    if qty.to_f64() >= threshold {
                        walls.insert((is_bid, *price));
                    }
                }
            }
            wall_run.retain(|key, _| walls.contains(key));
            for key in walls {
                let run = wall_run.entry(key).or_insert(0);
                *run += 1;
                longest_wall_steps = longest_wall_steps.max(*run);
            }

            if let Some(qty) = depth.bids.get(&fixed) {
                let size = qty.to_f64();
                if size < 5.0 * side_median(&depth.bids) {
                    if let Some(prev) = previous_fixed {
                        max_relative_move = max_relative_move.max((size - prev).abs() / prev);
                    }
                    previous_fixed = Some(size);
                }
            }
        }

        // 21 samples 250 ms apart span five seconds.
        assert!(
            longest_wall_steps >= 21,
            "longest wall stood {longest_wall_steps} steps"
        );
        assert!(
            max_relative_move <= 0.5,
            "a level at a fixed price moved {max_relative_move} in one step"
        );
    }

    /// Ten minutes of book and trades, fed to the liquidity marks the chart
    /// uses, list at least one wall and one iceberg.
    #[test]
    fn demo_ten_minutes_of_book_and_trades_give_a_wall_and_an_iceberg() {
        let ticker = demo_ticker();
        let step = PriceStep {
            units: Price::from_f64(0.1).units,
        };
        let mut marks = LiquidityMarks::new(step, 500, 5);
        for n in 0..2_400u64 {
            let ms = EPOCH_2026 + n * DEMO_STEP_INTERVAL_MS;
            marks.on_book(&market::book(ms, ticker), UnixMs::from_millis(ms));
            marks.on_trades(&market::slot_trades(ms / DEMO_STEP_INTERVAL_MS, ticker));
            // The chart refreshes the marks on every update; a listed mark is
            // kept only while it is seen.
            marks.refresh();
        }
        marks.refresh();

        let walls = marks
            .marks()
            .filter(|mark| matches!(mark.kind, MarkKind::Wall { .. }))
            .count();
        let icebergs = marks
            .marks()
            .filter(|mark| matches!(mark.kind, MarkKind::Iceberg { .. }))
            .count();
        assert!(walls >= 1, "no wall listed");
        assert!(icebergs >= 1, "no iceberg listed");
    }

    /// The market is a pure function: the same inputs give the same values.
    #[test]
    fn demo_market_gives_the_same_values_on_every_call() {
        let ticker = demo_ticker();
        let ms = ANCHORS[1] + 123_000;
        let a = market::book(ms, ticker);
        let b = market::book(ms, ticker);
        assert!(a.bids == b.bids && a.asks == b.asks);
        let slot = ms / DEMO_STEP_INTERVAL_MS;
        assert_eq!(
            market::slot_trades(slot, ticker),
            market::slot_trades(slot, ticker)
        );
        let hourly = |m: u64| market::kline(m, 3_600_000, m + 60_000, ticker);
        assert_eq!(hourly(ms), hourly(ms));
        assert_eq!(market::price(ms, ticker), market::price(ms, ticker));
    }

    /// Startup through the production DEMO path: the footprint pane holds
    /// trades in the last twelve bars and the forming bar, and the tape is
    /// populated.
    #[test]
    fn demo_startup_footprints_cover_the_recent_bars() {
        let dt = Timeframe::M5.to_milliseconds();
        for offset_ms in [1_000_u64, 86_000, 299_000] {
            let bar_start = UnixMs::now().floor_to(Timeframe::M5).as_u64();
            let anchor_ms = bar_start.saturating_add(offset_ms);
            let mut dash = Dashboard::demo_with_anchor(anchor_ms);
            let main = crate::window::Id::unique();
            dash.step_demo(main, Instant::now());
            // A slot can hold no trades, so the tape may take a few steps.
            let tape_rows = |dash: &Dashboard| {
                dash.panes
                    .iter()
                    .find(|(_, state)| state.content.kind() == ContentKind::TimeAndSales)
                    .and_then(|(_, state)| state.content.tape_snapshot())
                    .map_or(0, |tape| tape.rows.len())
            };
            for _ in 0..8 {
                if tape_rows(&dash) > 0 {
                    break;
                }
                dash.step_demo(main, Instant::now());
            }
            assert!(
                tape_rows(&dash) > 0,
                "tape must be populated shortly after startup (anchor offset {offset_ms}ms)"
            );

            let (_, state) = dash
                .panes
                .iter()
                .find(|(_, state)| state.content.kind() == ContentKind::CandlestickChart)
                .expect("DEMO footprint pane");
            assert_eq!(state.feed_source(), FeedSource::Demo);
            let Content::Kline {
                chart: Some(chart), ..
            } = &state.content
            else {
                panic!("DEMO footprint chart must be initialized");
            };
            let series = chart.series().first().expect("DEMO base series");
            let anchor_bar = UnixMs::from_millis(anchor_ms)
                .floor_to(Timeframe::M5)
                .as_u64();
            let recent: Vec<_> = series
                .points()
                .filter(|point| {
                    let t = point.kline.time.as_u64();
                    t <= anchor_bar && t + 12 * dt >= anchor_bar
                })
                .collect();
            assert_eq!(recent.len(), 13, "twelve bars and the forming bar");
            for point in recent {
                assert!(
                    point.bar_delta_summary().event_count > 0,
                    "bar {:?} has no footprint trades (offset {offset_ms}ms)",
                    point.kline.time
                );
            }
        }
    }

    /// The default demo chart shows big trades from its first hour of trades.
    #[test]
    fn the_demo_chart_has_big_trade_bubbles() {
        let dash = Dashboard::demo();
        let chart = dash
            .panes
            .iter()
            .find_map(|(_, state)| match &state.content {
                Content::Kline {
                    chart: Some(chart), ..
                } => Some(chart),
                _ => None,
            })
            .expect("demo chart");
        let series = chart.series().first().expect("base series");
        let bubbles = series.big_trades_in_time_range(UnixMs::new(0), UnixMs::new(u64::MAX));
        assert!(
            (5..=60).contains(&bubbles.len()),
            "{} {:?}",
            bubbles.len(),
            series.big_trades_auto_status()
        );
    }
}
