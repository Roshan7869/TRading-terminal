use crate::connector::fetcher::{self, FetchRange, FetchSpec, FetchedData};
use data::chart::kline::OpenInterestSeries;
use exchange::{
    Kline, PushFrequency, Ticker, TickerInfo, Timeframe, Trade, UnixMs, UpdateCoverage, UpdateMeta,
    Volume,
    adapter::{Exchange, StreamKind, StreamTicksize},
    depth::Depth,
    unit::{
        Price, Qty,
        qty::{SizeUnit, volume_size_unit},
    },
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
    time::Instant,
};

pub const MAX_DEMO_TRADE_QUEUE: usize = 256;
pub const MAX_DEMO_DEPTH_QUEUE: usize = 64;
pub const MAX_DEMO_KLINE_QUEUE: usize = 64;
pub const MAX_DEMO_FETCH_QUEUE: usize = 32;

const DEMO_BASE_PRICE: f64 = 64_000.0;
const DEMO_STEP_INTERVAL_MS: u64 = 250;
const DEMO_MAX_HISTORY_BARS: u64 = 160;
/// Profile sources ask for short bars over many sessions, and ask again for
/// whatever part of the range an answer leaves out.
const DEMO_MAX_PROFILE_BARS: u64 = 50_000;
const DEMO_MAX_HISTORY_TRADES: u64 = 64;

/// The bar immediately before the pipeline anchor bar — already closed
/// once the anchor (successor) bar is present, at any anchor offset inside
/// its period — carries the deterministic stacked buy zone. The zone is
/// seeded with actual historical trades (see `take_startup_zone_seed` and
/// `deterministic_historical_trades`) on the first DEMO step, so it is
/// confirmed from first load instead of only after the forming anchor bar
/// closes. At each zone level (base price −8, −7 and −6 real ticks for the
/// demo ticker, spaced by the minimum ticksize rather than the 25× display
/// grouping) buyers print [`DEMO_STACKED_ZONE_BUY_QTY`] against a nonzero
/// diagonal sell of [`DEMO_STACKED_ZONE_SELL_QTY`] one tick below (ratio
/// 7, clearing the production 200% threshold of strictly more than 3×).
/// Generic historical bars never trade below base −7 ticks and generic
/// live bars never below base −5, both strictly above the zone low
/// (base −8), so neither the immediate successor nor later bars mitigate
/// the zone immediately.
const DEMO_STACKED_ZONE_BUY_QTY: f64 = 3.5;
const DEMO_STACKED_ZONE_SELL_QTY: f64 = 0.5;

/// Levels per side of the demo book, enough for the near and far liquidity
/// bands (5 and 25 bp) to be measured.
const DEMO_BOOK_LEVELS: u64 = 60;
/// Tick gaps between neighbouring levels, cycled. Uneven on purpose; the
/// average gap puts the outermost level about 31 bp from mid.
const DEMO_BOOK_TICK_GAPS: [u64; 10] = [10, 20, 35, 50, 25, 40, 15, 60, 30, 55];
/// Typical level size in base units; sizes vary around it by step and level.
const DEMO_BOOK_TYPICAL_QTY: f64 = 2.0;
/// One wall per side: a level at this many times the typical size, shown
/// for `DEMO_WALL_STEPS` steps (7.5 s, past the 5 s wall minimum) once per
/// `DEMO_WALL_CYCLE_STEPS` (60 s), starting `DEMO_WALL_START_STEP` in.
const DEMO_WALL_MULTIPLE: f64 = 8.0;
const DEMO_WALL_CYCLE_STEPS: u64 = 240;
const DEMO_WALL_START_STEP: u64 = 20;
const DEMO_WALL_STEPS: u64 = 30;
const DEMO_BID_WALL_LEVEL: u64 = 12;
const DEMO_ASK_WALL_LEVEL: u64 = 9;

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

    pub const fn is_live_connected(self) -> bool {
        matches!(self, Self::Live { connected: true })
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
    seeded_zone_panes: BTreeSet<uuid::Uuid>,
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
            seeded_zone_panes: BTreeSet::new(),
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
        self.seeded_zone_panes.remove(&pane_id);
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
        self.seeded_zone_panes.clear();
    }

    /// One-time startup seed for a footprint pane: the stacked zone's real
    /// trades as batches-done historical data covering only the closed bar
    /// before the anchor bar. Queued by `step_demo` after the startup kline
    /// fetches, so the zone bucket already exists when the trades land, and
    /// drained through the production fetched-trades path. It carries no
    /// request id because no fetch-plan request is pending for it; the
    /// normal (globally gated) historical trade fetch is untouched, and
    /// live steps stay in the forming bar. Re-armed by `clear_pane` /
    /// `clear_all` so a recreated pane or a fresh DEMO session reseeds.
    pub fn take_startup_zone_seed(
        &mut self,
        pane_id: uuid::Uuid,
        ticker: TickerInfo,
        timeframe: Timeframe,
    ) -> Option<fetcher::FetchUpdate> {
        if !self.seeded_zone_panes.insert(pane_id) {
            return None;
        }
        let zone_ms = demo_stacked_zone_bar_ms(self.anchor_ms, timeframe);
        let dt = timeframe.to_milliseconds().max(1);
        let from = UnixMs::from_millis(zone_ms);
        let to = UnixMs::from_millis(zone_ms.saturating_add(dt));
        let batch = deterministic_historical_trades(ticker, timeframe, from, to, self.anchor_ms);
        let has_data = !batch.is_empty();
        Some(fetcher::FetchUpdate::Data {
            pane_id,
            stream: StreamKind::Trades {
                ticker_info: ticker,
            },
            data: FetchedData::Trades {
                batch,
                until_time: to,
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
        let event_time = UnixMs::from_millis(self.anchor_ms.saturating_add(offset_ms));

        let depth_stream = StreamKind::Depth {
            ticker_info: ticker,
            depth_aggr,
            push_freq,
        };
        let trade_stream = StreamKind::Trades {
            ticker_info: ticker,
        };

        // 1. Deterministic live candle update anchored to the current bar.
        // Live bars are always generic — including the anchor bar, which is
        // the zone's non-mitigating successor — never the zone bar, whose
        // candle and trades arrive only as historical data.
        // Live klines carry no source sequence, so each timeframe is sent
        // without one. Several timeframes of one instrument can share a pane
        // (the TPO and profile sources add an M1 stream), and a shared
        // per-instrument sequence would reject the other timeframe's bars.
        for &timeframe in timeframes {
            let bar_time = event_time.floor_to(timeframe);
            let kline = deterministic_kline_at(step, bar_time, ticker);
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

        // 2. Deterministic orderbook depth (initial snapshot, then incremental updates).
        let depth_next_seq = self.depth_seq.saturating_add(1);
        let (depth_prev, depth_coverage) = if !self.depth_snapshot_sent {
            (None, UpdateCoverage::Snapshot)
        } else {
            (Some(self.depth_seq), UpdateCoverage::Complete)
        };
        let depth = Arc::new(deterministic_depth(step, ticker));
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

        // 3. Deterministic trades queued individually (never coalesced).
        // Live trades stay in the forming bar; the seven zone trades are
        // historical seed data for the previous bar (see
        // `take_startup_zone_seed`), so the zone bar's footprint stays
        // exact instead of blending with live prints.
        let trades = deterministic_trades(step, ticker, event_time);
        for trade in trades {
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
                let timeframe = match stream {
                    StreamKind::Kline { timeframe, .. } => timeframe,
                    _ => Timeframe::M5,
                };
                let bars = deterministic_historical_klines(
                    stream.ticker_info(),
                    timeframe,
                    from,
                    to,
                    anchor_ms,
                    DEMO_MAX_HISTORY_BARS,
                );
                FetchedData::Klines {
                    has_data: !bars.is_empty(),
                    data: bars,
                    req_id: Some(req.req_id),
                    is_batches_done: true,
                }
            }
            FetchRange::ProfileKline {
                timeframe,
                from,
                to,
            } => {
                let bars = deterministic_historical_klines(
                    stream.ticker_info(),
                    timeframe,
                    from,
                    to,
                    anchor_ms,
                    DEMO_MAX_PROFILE_BARS,
                );
                FetchedData::Klines {
                    has_data: !bars.is_empty(),
                    data: bars,
                    req_id: Some(req.req_id),
                    is_batches_done: true,
                }
            }
            FetchRange::Trades(from, to) => {
                let timeframe = ready_streams
                    .iter()
                    .find_map(|ready| match ready {
                        StreamKind::Kline { timeframe, .. } => Some(*timeframe),
                        _ => None,
                    })
                    .unwrap_or(Timeframe::M5);
                let trades = deterministic_historical_trades(
                    stream.ticker_info(),
                    timeframe,
                    from,
                    to,
                    anchor_ms,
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
                let points = deterministic_open_interest(from, to);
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

fn deterministic_mid(step: u64, ticker: TickerInfo) -> f64 {
    let tick = tick_step(ticker);
    let wave = match step % 8 {
        0 => 0.0,
        1 => 2.0,
        2 => 4.0,
        3 => 3.0,
        4 => 1.0,
        5 => -2.0,
        6 => -3.0,
        _ => -1.0,
    };
    DEMO_BASE_PRICE + wave * tick
}

fn deterministic_kline_at(step: u64, bar_time: UnixMs, ticker: TickerInfo) -> Kline {
    let tick = tick_step(ticker);
    let mid = deterministic_mid(step, ticker);
    let open = Price::from_f64(DEMO_BASE_PRICE);
    let close = Price::from_f64(mid);
    let high = Price::from_f64(DEMO_BASE_PRICE + 6.0 * tick);
    let low = Price::from_f64(DEMO_BASE_PRICE - 5.0 * tick);
    let buy = demo_qty(12.5 + ((step % 5) as f64) * 1.5, mid);
    let sell = demo_qty(10.0 + ((step % 4) as f64) * 1.25, mid);

    Kline {
        time: bar_time,
        open,
        high,
        low,
        close,
        volume: Volume::BuySell(buy, sell),
    }
}

/// Whether a demo wall is on the book at `step`.
fn demo_wall_active(step: u64) -> bool {
    let phase = step % DEMO_WALL_CYCLE_STEPS;
    (DEMO_WALL_START_STEP..DEMO_WALL_START_STEP + DEMO_WALL_STEPS).contains(&phase)
}

/// Size of one demo level in base units, deterministic in level and step.
fn demo_book_qty(level: u64, step: u64, side_offset: u64, wall: bool) -> f64 {
    if wall {
        return DEMO_BOOK_TYPICAL_QTY * DEMO_WALL_MULTIPLE;
    }
    let spread = ((level * 7 + step * 3 + side_offset) % 7) as f64;
    DEMO_BOOK_TYPICAL_QTY * (0.8 + spread * 0.1)
}

/// A full demo book: `DEMO_BOOK_LEVELS` levels a side on the tick grid,
/// reaching past 30 bp from mid, with one wall per side on the cycle above.
fn deterministic_depth(step: u64, ticker: TickerInfo) -> Depth {
    let tick = tick_step(ticker);
    let mid = deterministic_mid(step, ticker);
    let wall = demo_wall_active(step);
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();

    let mut ticks = 0u64;
    for level in 1..=DEMO_BOOK_LEVELS {
        ticks += DEMO_BOOK_TICK_GAPS[((level - 1) % DEMO_BOOK_TICK_GAPS.len() as u64) as usize];
        let offset = ticks as f64 * tick;
        let bid_price = Price::from_f64(mid - offset);
        let ask_price = Price::from_f64(mid + offset);
        let bid_wall = wall && level == DEMO_BID_WALL_LEVEL;
        let ask_wall = wall && level == DEMO_ASK_WALL_LEVEL;
        bids.insert(
            bid_price,
            demo_qty(demo_book_qty(level, step, 0, bid_wall), bid_price.to_f64()),
        );
        asks.insert(
            ask_price,
            demo_qty(demo_book_qty(level, step, 3, ask_wall), ask_price.to_f64()),
        );
    }

    Depth { bids, asks }
}

fn deterministic_trades(step: u64, ticker: TickerInfo, base_time: UnixMs) -> Vec<Trade> {
    let tick = tick_step(ticker);
    let mid = deterministic_mid(step, ticker);
    let t0 = base_time.as_u64();

    vec![
        Trade::native(
            UnixMs::from_millis(t0),
            false,
            Price::from_f64(mid + tick),
            demo_qty(1.25 + ((step % 3) as f64) * 0.25, mid + tick),
        ),
        Trade::native(
            UnixMs::from_millis(t0.saturating_add(40)),
            true,
            Price::from_f64(mid - tick),
            demo_qty(0.90 + ((step % 4) as f64) * 0.20, mid - tick),
        ),
        Trade::native(
            UnixMs::from_millis(t0.saturating_add(80)),
            false,
            Price::from_f64(mid + 2.0 * tick),
            demo_qty(1.60 + ((step % 2) as f64) * 0.30, mid + 2.0 * tick),
        ),
        Trade::native(
            UnixMs::from_millis(t0.saturating_add(120)),
            true,
            Price::from_f64(mid),
            demo_qty(1.10 + ((step % 5) as f64) * 0.15, mid),
        ),
    ]
}

/// Start time of the stacked-zone bar for a pipeline anchor: the bar
/// immediately before the anchor bar. It is already closed whenever the
/// anchor (successor) bar is present, at any anchor offset inside the
/// anchor period — no waiting for a boundary crossing.
fn demo_stacked_zone_bar_ms(anchor_ms: u64, timeframe: Timeframe) -> u64 {
    let dt = timeframe.to_milliseconds().max(1);
    UnixMs::from_millis(anchor_ms)
        .floor_to(timeframe)
        .as_u64()
        .saturating_sub(dt)
}

/// The seven real trades of the stacked-zone bar, one second apart: a
/// diagonal sell one tick below the lowest buy level, then alternating
/// 3.5-lot buys and 0.5-lot sells at the three adjacent buy levels
/// (base −8/−7/−6 ticks). Open/high/low/close of the matching kline are
/// exactly the first/last extremes of this sequence.
fn demo_stacked_zone_trades(bar_ms: u64, tick: f64) -> Vec<Trade> {
    let price = |ticks: f64| Price::from_f64(DEMO_BASE_PRICE + ticks * tick);
    let at = |offset_ms: u64, is_sell: bool, ticks: f64, base: f64| {
        let trade_price = price(ticks);
        Trade::native(
            UnixMs::from_millis(bar_ms.saturating_add(offset_ms)),
            is_sell,
            trade_price,
            demo_qty(base, trade_price.to_f64()),
        )
    };
    let (buy, sell) = (DEMO_STACKED_ZONE_BUY_QTY, DEMO_STACKED_ZONE_SELL_QTY);
    vec![
        at(0, true, -9.0, sell),
        at(1_000, false, -8.0, buy),
        at(2_000, true, -8.0, sell),
        at(3_000, false, -7.0, buy),
        at(4_000, true, -7.0, sell),
        at(5_000, false, -6.0, buy),
        at(6_000, true, -6.0, sell),
    ]
}

/// Kline matching [`demo_stacked_zone_trades`] exactly: open 63999.1,
/// high/close 63999.4, low 63999.1 for the demo ticker's 0.1 tick, with
/// buy/sell volume 10.5 / 2.0 summed from those trades.
fn demo_stacked_zone_kline(bar_ms: u64, tick: f64) -> Kline {
    let price = |ticks: f64| Price::from_f64(DEMO_BASE_PRICE + ticks * tick);
    // Summed from the seven trades, so the bar volume matches them exactly
    // in whichever unit volume is reported.
    let (mut buy, mut sell) = (Qty::ZERO, Qty::ZERO);
    for trade in demo_stacked_zone_trades(bar_ms, tick) {
        if trade.is_sell {
            sell += trade.qty;
        } else {
            buy += trade.qty;
        }
    }
    Kline {
        time: UnixMs::from_millis(bar_ms),
        open: price(-9.0),
        high: price(-6.0),
        low: price(-9.0),
        close: price(-6.0),
        volume: Volume::BuySell(buy, sell),
    }
}

/// OHLC offsets (open, high, low, close), in demo ticks from
/// `DEMO_BASE_PRICE`, of the deterministic displacement sequence ending
/// just before the stacked-zone bar. This is real demo market data the
/// Scanner's production order-block scan detects through its normal
/// kline ingest: the confirming bar (two bars before the stacked zone)
/// closes above the prior five-bar range high after a tight
/// consolidation, its last opposing bar (three bars before) becomes the
/// order-block origin at [base-14t, base-10t], and the following bar
/// plus the stacked-zone bar (low base-9t, close base-6t) stay above
/// both the zone's mitigation midpoint (base-12t) and its distal low,
/// so the zone reaches the end of the seeded series Fresh. The generic
/// wave bars alone never satisfy the production displacement gates
/// (range multiplier / breakout beyond the prior range), so without
/// this sequence the DEMO scanner would seed no zone at all.
fn demo_scanner_displacement_ticks(
    bar_ms: u64,
    stacked_zone_ms: u64,
    dt: u64,
) -> Option<(f64, f64, f64, f64)> {
    let before = stacked_zone_ms.checked_sub(bar_ms)?;
    match before {
        x if x == dt.saturating_mul(7) => Some((-8.0, -6.0, -10.0, -7.0)),
        x if x == dt.saturating_mul(6) => Some((-7.0, -5.0, -9.0, -8.0)),
        x if x == dt.saturating_mul(5) => Some((-8.0, -6.0, -11.0, -9.0)),
        x if x == dt.saturating_mul(4) => Some((-9.0, -7.0, -12.0, -10.0)),
        // Order-block origin (last opposing bar).
        x if x == dt.saturating_mul(3) => Some((-12.0, -10.0, -14.0, -13.0)),
        // Bullish confirming/displacement bar.
        x if x == dt.saturating_mul(2) => Some((-12.0, 1.0, -13.0, 0.0)),
        x if x == dt => Some((-2.0, -1.0, -4.0, -3.0)),
        _ => None,
    }
}

fn deterministic_historical_klines(
    ticker: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
    anchor_ms: u64,
    max_bars: u64,
) -> Vec<Kline> {
    let dt = timeframe.to_milliseconds().max(1);
    let anchor_bar_ms = UnixMs::from_millis(anchor_ms).floor_to(timeframe).as_u64();
    let end_ms = to.floor_to(timeframe).as_u64().max(anchor_bar_ms);
    let requested_start = from.floor_to(timeframe).as_u64();
    let max_span = max_bars.saturating_mul(dt);
    let start_ms = requested_start.max(end_ms.saturating_sub(max_span));

    let tick = tick_step(ticker);
    let mut bars = Vec::new();
    let mut cur = start_ms;
    let mut idx = 0u64;

    let stacked_zone_ms = demo_stacked_zone_bar_ms(anchor_ms, timeframe);

    while cur <= end_ms {
        let bar = if cur == stacked_zone_ms {
            demo_stacked_zone_kline(cur, tick)
        } else if let Some((open_t, high_t, low_t, close_t)) =
            demo_scanner_displacement_ticks(cur, stacked_zone_ms, dt)
        {
            let price = |ticks: f64| Price::from_f64(DEMO_BASE_PRICE + ticks * tick);
            let buy = demo_qty(8.0 + ((idx % 6) as f64) * 1.1, price(close_t).to_f64());
            let sell = demo_qty(7.5 + ((idx % 5) as f64) * 1.1, price(close_t).to_f64());
            Kline {
                time: UnixMs::from_millis(cur),
                open: price(open_t),
                high: price(high_t),
                low: price(low_t),
                close: price(close_t),
                volume: Volume::BuySell(buy, sell),
            }
        } else {
            let open_px = deterministic_mid(idx, ticker);
            let close_px = deterministic_mid(idx + 1, ticker);
            let high_px = open_px.max(close_px) + 4.0 * tick;
            let low_px = open_px.min(close_px) - 4.0 * tick;
            let buy = demo_qty(8.0 + ((idx % 6) as f64) * 1.1, close_px);
            let sell = demo_qty(7.5 + ((idx % 5) as f64) * 1.1, close_px);
            Kline {
                time: UnixMs::from_millis(cur),
                open: Price::from_f64(open_px),
                high: Price::from_f64(high_px),
                low: Price::from_f64(low_px),
                close: Price::from_f64(close_px),
                volume: Volume::BuySell(buy, sell),
            }
        };
        bars.push(bar);
        idx = idx.saturating_add(1);
        cur = cur.saturating_add(dt);
    }

    bars
}

fn deterministic_historical_trades(
    ticker: TickerInfo,
    timeframe: Timeframe,
    from: UnixMs,
    to: UnixMs,
    anchor_ms: u64,
) -> Vec<Trade> {
    let from_ms = from.as_u64();
    let to_ms = to.as_u64().max(from_ms);
    let span = to_ms.saturating_sub(from_ms).max(1);
    let count = DEMO_MAX_HISTORY_TRADES;
    let tick = tick_step(ticker);
    let stacked_zone_ms = demo_stacked_zone_bar_ms(anchor_ms, timeframe);
    let mut trades = Vec::with_capacity(count as usize);

    for idx in 0..count {
        let time = from_ms.saturating_add(span.saturating_mul(idx) / count);
        // The stacked-zone (previous, already-closed) bar carries only
        // its seven seeded trades (appended below), so its footprint
        // quantities, delta summary and matching kline volume stay exact
        // instead of being blended with generic historical prints.
        if UnixMs::from_millis(time).floor_to(timeframe).as_u64() == stacked_zone_ms {
            continue;
        }
        let price = deterministic_mid(idx, ticker) + if idx % 2 == 0 { tick } else { -tick };
        let qty = demo_qty(0.5 + ((idx % 5) as f64) * 0.25, price);
        trades.push(Trade::native(
            UnixMs::from_millis(time),
            idx % 2 == 1,
            Price::from_f64(price),
            qty,
        ));
    }

    // Actual historical zone trades when the requested range covers the
    // zone bar, merged back into time order so bar runs and the ordered
    // delta path stay chronological.
    let zone_end_ms = stacked_zone_ms.saturating_add(timeframe.to_milliseconds().max(1));
    if from_ms < zone_end_ms && to_ms >= stacked_zone_ms {
        trades.extend(demo_stacked_zone_trades(stacked_zone_ms, tick));
        trades.sort_by_key(|trade| trade.time.as_u64());
    }

    trades
}

fn deterministic_open_interest(from: UnixMs, to: UnixMs) -> Vec<(UnixMs, f64)> {
    let from_ms = from.as_u64();
    let to_ms = to.as_u64().max(from_ms);
    let step = ((to_ms.saturating_sub(from_ms)) / 16).max(60_000);
    let mut points = Vec::new();
    let mut cur = from_ms;
    let mut idx = 0u64;
    while cur <= to_ms && points.len() < 32 {
        points.push((UnixMs::from_millis(cur), 12_500.0 + (idx as f64) * 25.0));
        cur = cur.saturating_add(step);
        idx = idx.saturating_add(1);
    }
    points
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::dashboard::{Dashboard, pane::Content};
    use data::chart::Basis;
    use data::chart::kline::footprint::StackedImbalanceSide;
    use data::layout::pane::ContentKind;
    use data::snapshot::TradeSideBreakdown;
    use std::time::Instant;

    /// Startup proof through the production DEMO path: Open DEMO
    /// construction plus a single `step_demo` (exactly what
    /// `Dashboard::demo()` does) at arbitrary mid-period anchors, with the
    /// real 25× display grouping in place and the renderer's zone
    /// derivation at the base tick step. No step is taken across a bar
    /// boundary: the zone origin is the already-closed previous bar and
    /// its successor is present from the first load.
    #[test]
    fn demo_stacked_zone_visible() {
        use exchange::TickMultiplier;

        let dt = Timeframe::M5.to_milliseconds();
        // 86s in is the captured case (03:34 left in the forming bar); the
        // near-start and near-end offsets pin arbitrary mid-period anchors.
        for offset_ms in [1_000_u64, 86_000, 299_000] {
            let bar_start = UnixMs::now().floor_to(Timeframe::M5).as_u64();
            let anchor_ms = bar_start.saturating_add(offset_ms);
            let mut dash = Dashboard::demo_with_anchor(anchor_ms);
            let main = crate::window::Id::unique();
            dash.step_demo(main, Instant::now());

            let (_, tape_state) = dash
                .panes
                .iter()
                .find(|(_, state)| state.content.kind() == ContentKind::TimeAndSales)
                .expect("DEMO tape pane");
            let tape = tape_state
                .content
                .tape_snapshot()
                .expect("DEMO tape snapshot");
            assert!(
                !tape.rows.is_empty(),
                "tape must be populated on startup (anchor offset {offset_ms}ms)"
            );

            let (_, state) = dash
                .panes
                .iter()
                .find(|(_, state)| state.content.kind() == ContentKind::CandlestickChart)
                .expect("DEMO footprint pane");
            assert_eq!(state.feed_source(), FeedSource::Demo);
            assert_eq!(state.source_badge_label(), Some("DEMO"));
            let Content::Kline {
                chart: Some(chart), ..
            } = &state.content
            else {
                panic!("DEMO footprint chart must be initialized");
            };

            let footprint = chart.footprint_config();
            assert!(footprint.visible, "DEMO footprint must be visible");
            assert!(
                footprint.imbalance.show,
                "DEMO preset must enable diagonal imbalance markers"
            );
            assert_eq!(footprint.imbalance.threshold_percent, 200);
            assert!(footprint.imbalance.ignore_zeros);
            assert_eq!(chart.basis(), Basis::Time(Timeframe::M5));
            assert_eq!(
                chart.tick_multiplier(),
                TickMultiplier(25),
                "real DEMO display grouping stays 25x the minimum tick"
            );

            // Mirror the renderer's derivation: stacked config from the
            // footprint imbalance config, minimum run of three levels.
            let mut stacked_config = footprint.imbalance.stacked_imbalance_config();
            stacked_config.min_consecutive_levels = 3;
            assert_eq!(stacked_config.min_ratio, 3.0);
            assert_eq!(stacked_config.diagonal_steps, 1);

            let series = chart.series().first().expect("DEMO base series");
            assert_eq!(series.ticker_info, demo_ticker());
            // Despite the 25x display grouping above, no tick-size/coalescing
            // change is applied here: `stacked_imbalance_zones` derives zones
            // at the base tick step (the demo ticker's minimum tick, 0.1),
            // exactly as the renderer calls it, and the seeded trades are
            // spaced by that real tick.

            let anchor_bar_time = UnixMs::from_millis(anchor_ms).floor_to(Timeframe::M5);
            let origin_time = UnixMs::from_millis(anchor_bar_time.as_u64().saturating_sub(dt));
            let origin_index = series
                .points()
                .find(|point| point.kline.time == origin_time)
                .map(|point| point.index)
                .expect("stacked-zone bar must be in the DEMO series");
            assert!(
                origin_index + 1 < series.point_count(),
                "successor bar must be present from first load, closing the zone bar"
            );
            let successor = series
                .point_at(origin_index + 1)
                .expect("zone successor point");
            assert_eq!(
                successor.kline.time, anchor_bar_time,
                "successor is the forming anchor bar at anchor offset {offset_ms}ms"
            );

            let point = series.point_at(origin_index).expect("zone origin point");
            assert_eq!(point.kline.open, Price::from_f64(63_999.1));
            assert_eq!(point.kline.high, Price::from_f64(63_999.4));
            assert_eq!(point.kline.low, Price::from_f64(63_999.1));
            assert_eq!(point.kline.close, Price::from_f64(63_999.4));
            let zone_trades =
                demo_stacked_zone_trades(point.kline.time.as_u64(), tick_step(demo_ticker()));
            let (buy, sell) =
                zone_trades
                    .iter()
                    .fold((Qty::ZERO, Qty::ZERO), |(buy, sell), trade| {
                        if trade.is_sell {
                            (buy, sell + trade.qty)
                        } else {
                            (buy + trade.qty, sell)
                        }
                    });
            assert_eq!(
                point.kline.volume,
                Volume::BuySell(buy, sell),
                "zone kline volume is the sum of its seven trades"
            );
            // Quantities in the reported unit: one base unit at a level's
            // price is `demo_qty(1.0, price)`, so these hold in base and in
            // quote value alike.
            let tick = tick_step(demo_ticker());
            let at = |base: f64, ticks: f64| demo_qty(base, DEMO_BASE_PRICE + ticks * tick);
            let zone_buy = at(3.5, -8.0) + at(3.5, -7.0) + at(3.5, -6.0);
            let zone_sell = at(0.5, -8.0) + at(0.5, -7.0) + at(0.5, -6.0);
            let sell_total = zone_sell + at(0.5, -9.0);
            let summary = point.bar_delta_summary();
            assert_eq!(summary.event_count, 7);
            assert_eq!(summary.total_qty, zone_buy + sell_total);
            assert_eq!(summary.buy_qty, zone_buy);
            assert_eq!(summary.sell_qty, sell_total);
            assert_eq!(summary.delta, zone_buy - sell_total);
            assert_eq!(summary.buy_count, 3);
            assert_eq!(summary.sell_count, 4);
            assert!(!summary.incomplete);
            assert!(summary.ordered_extrema);

            let zones: Vec<_> = (0..series.point_count())
                .flat_map(|index| series.stacked_imbalance_zones(index, &stacked_config))
                .collect();
            assert_eq!(
                zones.len(),
                1,
                "expected one DEMO stacked zone, got {zones:?}"
            );
            let zone = &zones[0];
            assert_eq!(zone.side, StackedImbalanceSide::Buy);
            assert_eq!(zone.low_price, Price::from_f64(63_999.2));
            assert_eq!(zone.high_price, Price::from_f64(63_999.4));
            assert_eq!(
                zone.prices().collect::<Vec<_>>(),
                vec![
                    Price::from_f64(63_999.2),
                    Price::from_f64(63_999.3),
                    Price::from_f64(63_999.4),
                ]
            );
            for level in &zone.levels {
                assert_eq!(
                    level.side_qty,
                    demo_qty(3.5, level.price.to_f64()),
                    "buy level {:?}",
                    level.price
                );
                // The opposing sell is the diagonal one tick below the level.
                assert_eq!(
                    level.opposite_qty,
                    demo_qty(0.5, level.price.to_f64() - tick)
                );
                assert!(
                    level.side_qty.to_f64()
                        > level.opposite_qty.to_f64() * stacked_config.min_ratio,
                    "buy level {:?} must clear the production threshold",
                    level.price
                );
            }
            assert_eq!(
                zone.side_breakdown,
                TradeSideBreakdown {
                    native_buy: zone_buy,
                    native_sell: zone_sell,
                    inferred_buy: Qty::ZERO,
                    inferred_sell: Qty::ZERO,
                    unknown: Qty::ZERO,
                }
            );
            let buy_qty =
                zone.side_breakdown.native_buy.to_f64() + zone.side_breakdown.inferred_buy.to_f64();
            let sell_qty = zone.side_breakdown.native_sell.to_f64()
                + zone.side_breakdown.inferred_sell.to_f64();
            let volume = buy_qty + sell_qty + zone.side_breakdown.unknown.to_f64();
            let delta = buy_qty - sell_qty;
            assert!((volume - (zone_buy + zone_sell).to_f64()).abs() < 1e-6);
            assert!((delta - (zone_buy - zone_sell).to_f64()).abs() < 1e-6);
            assert!((delta / volume * 100.0 - 75.0).abs() < 1e-9);

            // Open zone: every later bar holds at or above the zone low, so
            // none mitigates a buy zone (strictly below the low) immediately.
            for index in origin_index + 1..series.point_count() {
                let later = series.point_at(index).expect("later bar");
                assert!(
                    later.kline.low >= zone.low_price,
                    "later bar {index} low {:?} must not mitigate buy zone low {:?}",
                    later.kline.low,
                    zone.low_price
                );
            }
        }

        // Actual Open DEMO entry (preset -> `Dashboard::demo()`): a single
        // internal startup step at whatever the current mid-period anchor
        // happens to be must already show the closed zone.
        let dash = Dashboard::demo();
        let (_, state) = dash
            .panes
            .iter()
            .find(|(_, state)| state.content.kind() == ContentKind::CandlestickChart)
            .expect("DEMO footprint pane");
        let Content::Kline {
            chart: Some(chart), ..
        } = &state.content
        else {
            panic!("DEMO footprint chart must be initialized");
        };
        assert_eq!(chart.tick_multiplier(), TickMultiplier(25));
        let mut stacked_config = chart
            .footprint_config()
            .imbalance
            .stacked_imbalance_config();
        stacked_config.min_consecutive_levels = 3;
        let series = chart.series().first().expect("DEMO base series");
        let zones: Vec<_> = (0..series.point_count())
            .flat_map(|index| series.stacked_imbalance_zones(index, &stacked_config))
            .collect();
        assert_eq!(
            zones.len(),
            1,
            "expected one DEMO stacked zone, got {zones:?}"
        );
        assert_eq!(zones[0].side, StackedImbalanceSide::Buy);
        assert_eq!(zones[0].low_price, Price::from_f64(63_999.2));
        assert_eq!(zones[0].high_price, Price::from_f64(63_999.4));
        let origin_index = series
            .points()
            .find(|point| {
                point.kline.open == Price::from_f64(63_999.1)
                    && point.kline.volume
                        == demo_stacked_zone_kline(
                            point.kline.time.as_u64(),
                            tick_step(demo_ticker()),
                        )
                        .volume
            })
            .map(|point| point.index)
            .expect("zone origin bar on actual DEMO startup");
        assert!(
            origin_index + 1 < series.point_count(),
            "actual startup must include the zone successor bar"
        );
    }

    /// Size of the largest level on a side, if it is at least five times the
    /// side's median: the wall rule the liquidity tracker applies.
    fn wall_levels(side: &BTreeMap<Price, Qty>) -> usize {
        let mut sizes: Vec<f64> = side.values().map(|qty| qty.to_f64()).collect();
        sizes.sort_by(f64::total_cmp);
        let median = sizes[sizes.len() / 2];
        sizes.iter().filter(|size| **size >= 5.0 * median).count()
    }

    #[test]
    fn demo_book_is_deep_uneven_on_the_tick_grid_and_deterministic() {
        let ticker = demo_ticker();
        let tick = tick_step(ticker);
        let mid = deterministic_mid(0, ticker);
        let depth = deterministic_depth(0, ticker);
        assert_eq!(depth.bids.len(), DEMO_BOOK_LEVELS as usize);
        assert_eq!(depth.asks.len(), DEMO_BOOK_LEVELS as usize);

        // Both sides reach past the 25 bp far band, so near and far
        // liquidity are measured rather than "n/a".
        let thirty_bp = mid * 0.0030;
        let furthest_bid = depth.bids.keys().next().expect("bid levels").to_f64();
        let furthest_ask = depth.asks.keys().next_back().expect("ask levels").to_f64();
        assert!(mid - furthest_bid >= thirty_bp, "bid depth {furthest_bid}");
        assert!(furthest_ask - mid >= thirty_bp, "ask depth {furthest_ask}");

        // Every price sits on the tick grid, and the gaps are uneven.
        let mut gaps = BTreeSet::new();
        let mut previous = mid;
        for price in depth.asks.keys() {
            let ticks = (price.to_f64() - mid) / tick;
            assert!((ticks - ticks.round()).abs() < 1e-6, "off grid: {price:?}");
            gaps.insert(((price.to_f64() - previous) / tick).round() as i64);
            previous = price.to_f64();
        }
        assert!(gaps.len() >= 4, "gaps must vary: {gaps:?}");

        let again = deterministic_depth(0, ticker);
        assert!(depth.bids == again.bids && depth.asks == again.asks);
    }

    #[test]
    fn demo_book_walls_hold_past_the_minimum_then_go() {
        let ticker = demo_ticker();
        let mut wall_steps = Vec::new();
        for step in 0..DEMO_WALL_CYCLE_STEPS {
            let depth = deterministic_depth(step, ticker);
            let bid_walls = wall_levels(&depth.bids);
            let ask_walls = wall_levels(&depth.asks);
            assert_eq!(bid_walls, ask_walls, "one wall per side at step {step}");
            assert!(bid_walls <= 1, "at most one wall a side at step {step}");
            if bid_walls == 1 {
                wall_steps.push(step);
            }
        }

        // One contiguous stretch, long enough to pass the 5 s minimum, then
        // gone for the rest of the cycle.
        assert_eq!(wall_steps.len() as u64, DEMO_WALL_STEPS);
        assert_eq!(wall_steps[0], DEMO_WALL_START_STEP);
        assert_eq!(
            wall_steps.last().copied(),
            Some(DEMO_WALL_START_STEP + DEMO_WALL_STEPS - 1)
        );
        const { assert!(DEMO_WALL_STEPS * DEMO_STEP_INTERVAL_MS >= 5_000) };
    }
}
