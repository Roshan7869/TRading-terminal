//! The one stream layer behind all five exchanges.
//!
//! An exchange implements [`Venue`] to read its message formats. Everything
//! after that is shared: subscribing, matching symbols to tickers, rounding
//! prices, normalizing sizes, keeping the order book and building events.

use crate::{
    AggressorSide, Event, Kline, Price, PushFrequency, Ticker, TickerInfo, Timeframe, Trade,
    UnixMs, UpdateCoverage, UpdateMeta, Volume,
    adapter::{StreamKind, StreamTicksize},
    depth::{DepthPayload, DepthUpdate, LocalDepthCache},
    proxy::Proxy,
    unit::qty::{QtyNormalization, RawQtyUnit, SizeUnit, volume_size_unit},
};

use super::{AdapterError, HeartbeatPolicy, TradeBuffer, WsAdapter, WsSession, WsTransport};
use fastwebsockets::{Frame, Payload};
use futures::{Stream, StreamExt, future::BoxFuture, stream::BoxStream};
use rustc_hash::FxHashMap;
use serde_json::Value;
use sonic_rs::{LazyValue, to_object_iter};
use std::{collections::VecDeque, sync::Arc};
use tokio::sync::oneshot::{self, error::TryRecvError};

/// What one exchange sends and how to read it.
pub(super) trait Venue: Send + 'static {
    /// See [`WsAdapter::refusal_covers_all_streams`].
    const REFUSAL_COVERS_ALL_STREAMS: bool = false;
    /// Whether data for a symbol that was not requested ends the connection.
    const UNKNOWN_SYMBOL_IS_ERROR: bool = false;

    fn heartbeat(&self) -> HeartbeatPolicy;

    /// See [`WsAdapter::subscription_error`].
    fn refusal(&self, _payload: &[u8]) -> Option<String> {
        None
    }

    /// Passes on each trade in the message with its symbol.
    fn trades(&self, payload: &[u8], emit: &mut dyn FnMut(&str, RawTrade));

    /// The exchange's own name for a timeframe, as its kline messages carry it.
    fn interval(&self, timeframe: Timeframe) -> Option<String>;

    /// Passes on each kline in the message with its symbol and interval.
    fn klines(
        &self,
        payload: &[u8],
        emit: &mut dyn FnMut(&str, &str, RawKline),
    ) -> Result<(), String>;
}

pub(super) struct RawTrade {
    pub time: u64,
    pub price: f64,
    pub qty: f64,
    /// Part of `qty` that filled orders shown in the book, where reported.
    pub book_qty: Option<f64>,
    pub side: AggressorSide,
    /// Trade number, where the exchange numbers trades without holes.
    pub seq: Option<u64>,
}

pub(super) struct RawKline {
    pub time: u64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: RawVolume,
    /// When the message was made, if that differs from the kline's start.
    pub sent_at: Option<u64>,
    pub confirmed: Option<bool>,
}

pub(super) enum RawVolume {
    Total(f64),
    BuySell(f64, f64),
}

/// How an order book update continues from the book held so far.
pub(super) enum Chain {
    Next,
    /// Repeated or late: replaying it would bring back sizes that newer
    /// updates already replaced.
    Stale,
    Gap(String),
}

/// Where to connect and what to send first.
pub(super) struct Subscription {
    pub domain: &'static str,
    /// Path and query, starting with a slash.
    pub path: String,
    pub messages: Vec<Value>,
    pub proxy_cfg: Option<Proxy>,
}

impl Subscription {
    pub(super) async fn open(&self) -> Result<WsTransport, String> {
        let url = format!("wss://{}{}", self.domain, self.path);
        let mut websocket = WsTransport::establish(self.domain, &url, self.proxy_cfg.as_ref())
            .await
            .map_err(|e| format!("Failed to connect: {e}"))?;

        for message in &self.messages {
            let text = message.to_string();
            websocket
                .write_frame(Frame::text(Payload::Borrowed(text.as_bytes())))
                .await
                .map_err(|e| format!("Failed subscribing: {e}"))?;
        }
        Ok(websocket)
    }
}

/// The named top-level fields of a JSON object, or `None` if it is not one.
pub(super) fn fields<'a, const N: usize>(
    payload: &'a [u8],
    names: [&str; N],
) -> Option<[Option<LazyValue<'a>>; N]> {
    let mut found = [const { None }; N];
    for entry in to_object_iter(payload) {
        let (key, value) = entry.ok()?;
        if let Some(index) = names.iter().position(|name| key == *name) {
            found[index] = Some(value);
        }
    }
    Some(found)
}

pub(super) fn symbol(ticker_info: &TickerInfo) -> String {
    ticker_info.ticker.to_full_symbol_and_type().0
}

pub(super) fn qty_norm(ticker_info: TickerInfo, raw_unit: RawQtyUnit) -> QtyNormalization {
    QtyNormalization::with_raw_qty_unit(
        volume_size_unit() == SizeUnit::Quote,
        ticker_info,
        raw_unit,
    )
}

pub(super) fn trade_scope(tickers: &[TickerInfo]) -> Arc<[StreamKind]> {
    tickers
        .iter()
        .map(|&ticker_info| StreamKind::Trades { ticker_info })
        .collect()
}

pub(super) fn kline_scope(streams: &[(TickerInfo, Timeframe)]) -> Arc<[StreamKind]> {
    streams
        .iter()
        .map(|&(ticker_info, timeframe)| StreamKind::Kline {
            ticker_info,
            timeframe,
        })
        .collect()
}

/// Reports once that the exchange has no such stream, without connecting.
pub(super) fn unsupported(
    scope: Arc<[StreamKind]>,
    reason: &'static str,
) -> BoxStream<'static, Event> {
    futures::stream::once(async move { Event::Disconnected(scope, reason.to_owned()) })
        .chain(futures::stream::pending())
        .boxed()
}

/// One kind of data on a connection: trades, klines or an order book.
pub(super) trait Feed<V: Venue>: Send + 'static {
    fn connecting(&mut self) {}
    fn connected(&mut self) -> Vec<Event> {
        Vec::new()
    }
    fn text(&mut self, venue: &V, payload: &[u8]) -> Result<Vec<Event>, String>;
    /// Hands over what was held back. Called every tick and on a disconnect.
    fn flush(&mut self) -> Vec<Event> {
        Vec::new()
    }
}

pub(super) struct StreamAdapter<V, F> {
    pub venue: V,
    pub subscription: Subscription,
    pub feed: F,
}

impl<V: Venue, F: Feed<V>> StreamAdapter<V, F> {
    pub(super) fn run(self, scope: Arc<[StreamKind]>) -> impl Stream<Item = Event> + use<V, F> {
        WsSession::new(scope).run(self)
    }
}

impl<V: Venue, F: Feed<V>> WsAdapter for StreamAdapter<V, F> {
    fn heartbeat_policy(&self) -> HeartbeatPolicy {
        self.venue.heartbeat()
    }

    fn subscription_error(&self, payload: &[u8]) -> Option<String> {
        self.venue.refusal(payload)
    }

    fn refusal_covers_all_streams(&self) -> bool {
        V::REFUSAL_COVERS_ALL_STREAMS
    }

    async fn connect(&mut self) -> Result<WsTransport, String> {
        self.feed.connecting();
        self.subscription.open().await
    }

    async fn on_connected(&mut self) -> Vec<Event> {
        self.feed.connected()
    }

    async fn on_text(&mut self, payload: &[u8]) -> Result<Vec<Event>, String> {
        self.feed.text(&self.venue, payload)
    }

    async fn on_tick(&mut self) -> Vec<Event> {
        self.feed.flush()
    }

    async fn on_disconnected(&mut self, _reason: &str) -> Vec<Event> {
        self.feed.flush()
    }
}

pub(super) struct TradeFeed {
    tickers: FxHashMap<String, Ticker>,
    buffer: TradeBuffer,
}

impl TradeFeed {
    pub(super) fn new(tickers: &[TickerInfo], raw_unit: RawQtyUnit) -> Self {
        let infos = tickers
            .iter()
            .map(|&info| (info.ticker, (info, qty_norm(info, raw_unit))))
            .collect();
        Self {
            tickers: tickers
                .iter()
                .map(|info| (symbol(info), info.ticker))
                .collect(),
            buffer: TradeBuffer::new(infos),
        }
    }

    fn push(&mut self, symbol: &str, raw: &RawTrade) -> Option<Result<(), String>> {
        let ticker = *self.tickers.get(symbol)?;
        let &(ticker_info, qty_norm) = self.buffer.ticker_info(&ticker)?;
        let trade = Trade {
            time: raw.time.into(),
            is_sell: raw.side.is_sell(),
            price: Price::from_f64(raw.price).round_to_min_tick(ticker_info.min_ticksize),
            qty: qty_norm.normalize_qty(raw.qty, raw.price),
            side: raw.side,
            off_book: crate::unit::Qty::ZERO,
        };
        let trade = match raw.book_qty {
            Some(shown) => trade.with_book_qty(qty_norm.normalize_qty(shown, raw.price)),
            None => trade,
        };
        Some(self.buffer.push_with_seq(ticker, trade, raw.seq))
    }
}

impl<V: Venue> Feed<V> for TradeFeed {
    fn connected(&mut self) -> Vec<Event> {
        self.buffer.on_connected()
    }

    fn text(&mut self, venue: &V, payload: &[u8]) -> Result<Vec<Event>, String> {
        let mut result = Ok(());
        venue.trades(payload, &mut |symbol, trade| {
            if result.is_ok() {
                result = self.push(symbol, &trade).unwrap_or_else(|| {
                    log::error!("Ticker info not found for symbol: {symbol}");
                    if V::UNKNOWN_SYMBOL_IS_ERROR {
                        return Err("Received trade for unknown ticker".to_owned());
                    }
                    Ok(())
                });
            }
        });
        result.map(|()| Vec::new())
    }

    fn flush(&mut self) -> Vec<Event> {
        self.buffer.flush()
    }
}

struct KlineStream {
    symbol: String,
    interval: String,
    timeframe: Timeframe,
    ticker_info: TickerInfo,
    qty_norm: QtyNormalization,
}

pub(super) struct KlineFeed(Vec<KlineStream>);

impl KlineFeed {
    /// Leaves out timeframes the exchange does not have.
    pub(super) fn new<V: Venue>(
        venue: &V,
        streams: &[(TickerInfo, Timeframe)],
        raw_unit: RawQtyUnit,
    ) -> Self {
        let streams = streams.iter().filter_map(|&(ticker_info, timeframe)| {
            Some(KlineStream {
                symbol: symbol(&ticker_info),
                interval: venue.interval(timeframe)?,
                timeframe,
                ticker_info,
                qty_norm: qty_norm(ticker_info, raw_unit),
            })
        });
        Self(streams.collect())
    }

    fn event(&self, symbol: &str, interval: &str, raw: &RawKline) -> Option<Event> {
        let stream = self
            .0
            .iter()
            .find(|stream| stream.symbol == symbol && stream.interval == interval)?;
        let ticker_info = stream.ticker_info;
        let size = |qty| stream.qty_norm.normalize_qty(qty, raw.close);
        let kline = Kline::new(
            raw.time,
            raw.open,
            raw.high,
            raw.low,
            raw.close,
            match raw.volume {
                RawVolume::Total(total) => Volume::TotalOnly(size(total)),
                RawVolume::BuySell(buy, sell) => Volume::BuySell(size(buy), size(sell)),
            },
            ticker_info.min_ticksize,
        );
        let mut meta = UpdateMeta::new(
            1,
            ticker_info,
            raw.sent_at.map_or(kline.time, UnixMs::new),
            UnixMs::now(),
            None,
            None,
            UpdateCoverage::Complete,
        );
        meta.kline_confirmed = raw.confirmed;
        let kind = StreamKind::Kline {
            ticker_info,
            timeframe: stream.timeframe,
        };
        Some(Event::KlineReceived(kind, kline, meta))
    }
}

impl<V: Venue> Feed<V> for KlineFeed {
    fn text(&mut self, venue: &V, payload: &[u8]) -> Result<Vec<Event>, String> {
        let mut events = Vec::new();
        let mut unknown_symbol = false;
        venue.klines(payload, &mut |symbol, interval, kline| {
            if let Some(event) = self.event(symbol, interval, &kline) {
                events.push(event);
            } else {
                log::error!("No kline stream requested for {symbol} {interval}");
                unknown_symbol |= self.0.iter().all(|stream| stream.symbol != symbol);
            }
        })?;
        if V::UNKNOWN_SYMBOL_IS_ERROR && unknown_symbol {
            return Err("Received kline for unknown ticker".to_owned());
        }
        Ok(events)
    }
}

/// The book of one ticker and the stream its events belong to.
pub(super) struct Book {
    pub stream: StreamKind,
    pub ticker_info: TickerInfo,
    pub qty_norm: QtyNormalization,
    pub cache: LocalDepthCache,
}

impl Book {
    pub(super) fn new(
        ticker_info: TickerInfo,
        depth_aggr: StreamTicksize,
        push_freq: PushFrequency,
        raw_unit: RawQtyUnit,
    ) -> Self {
        Self {
            stream: StreamKind::Depth {
                ticker_info,
                depth_aggr,
                push_freq,
            },
            ticker_info,
            qty_norm: qty_norm(ticker_info, raw_unit),
            cache: LocalDepthCache::default(),
        }
    }

    pub(super) fn scope(&self) -> Arc<[StreamKind]> {
        Arc::from([self.stream])
    }

    pub(super) fn apply(&mut self, update: DepthUpdate) {
        self.cache
            .update_with_qty_norm(update, self.ticker_info.min_ticksize, Some(self.qty_norm));
    }

    pub(super) fn event(
        &self,
        time: UnixMs,
        seq: u64,
        prev_seq: Option<u64>,
        coverage: UpdateCoverage,
    ) -> Event {
        let meta = UpdateMeta::new(
            1,
            self.ticker_info,
            time,
            UnixMs::now(),
            Some(seq),
            prev_seq,
            coverage,
        );
        Event::DepthReceived(self.stream, time, self.cache.depth.clone(), meta)
    }
}

/// An exchange that sends a snapshot on the stream, then changes to it.
pub(super) trait BookVenue: Venue {
    fn book(&self, payload: &[u8]) -> Option<BookMessage>;

    /// `prev` is the number the message names as the one before it, if it does.
    fn chain(&self, seq: u64, prev: Option<u64>, last: u64) -> Chain;
}

pub(super) struct BookMessage {
    pub is_snapshot: bool,
    pub prev: Option<u64>,
    pub depth: DepthPayload,
}

pub(super) struct BookFeed(pub Book);

impl<V: BookVenue> Feed<V> for BookFeed {
    fn connecting(&mut self) {
        self.0.cache.reset();
    }

    fn text(&mut self, venue: &V, payload: &[u8]) -> Result<Vec<Event>, String> {
        let Self(book) = self;
        if book.cache.resync_required {
            // Only a new subscription makes the exchange send a snapshot.
            return Err("Order book sequence gap; resubscribing for a snapshot".to_owned());
        }
        let Some(message) = venue.book(payload) else {
            return Ok(Vec::new());
        };
        let (time, seq) = (message.depth.time, message.depth.last_update_id);

        if message.is_snapshot {
            book.apply(DepthUpdate::Snapshot(message.depth));
            return Ok(vec![book.event(time, seq, None, UpdateCoverage::Snapshot)]);
        }

        let last = book.cache.last_update_id;
        let chain = if book.cache.is_synced {
            venue.chain(seq, message.prev, last)
        } else {
            Chain::Gap("no snapshot yet".to_owned())
        };
        let coverage = match chain {
            Chain::Stale => return Ok(Vec::new()),
            Chain::Next => {
                book.apply(DepthUpdate::Diff(message.depth));
                UpdateCoverage::Complete
            }
            Chain::Gap(reason) => {
                log::warn!("Order book out of sync: {reason}");
                book.cache.mark_resync_required();
                UpdateCoverage::Gapped
            }
        };
        let prev = message.prev.or((last > 0).then_some(last));
        Ok(vec![book.event(time, seq, prev, coverage)])
    }
}

/// An exchange that only streams changes: the snapshot comes from a request.
pub(super) trait DiffVenue: Venue {
    type Diff: DepthDiff;

    fn diff(&self, payload: &[u8]) -> Option<Self::Diff>;
}

pub(super) trait DepthDiff: Send + Sized + 'static {
    /// Whether the change that does not continue from a new snapshot is kept
    /// for the next one.
    const KEEPS_UNCHAINED: bool;

    /// `last` is the book's update id. `applied` is false until the first
    /// change after a snapshot is in the book.
    fn chain(&self, last: u64, applied: bool) -> Chain;

    fn into_depth(self) -> DepthPayload;

    /// Puts buffered changes in order, where they can arrive out of it.
    fn sort(_pending: &mut VecDeque<Self>) {}
}

pub(super) type SnapshotFetch =
    Box<dyn Fn() -> BoxFuture<'static, Result<DepthPayload, AdapterError>> + Send>;

pub(super) enum SyncState {
    /// Changes are buffered until the requested snapshot is here, and no book
    /// is passed on.
    WaitingSnapshot(oneshot::Receiver<Result<DepthPayload, AdapterError>>),
    /// Changes go straight into the book, and each one passes the book on.
    Live,
}

/// Joins the change stream to a requested snapshot, and starts over on a gap.
pub(super) struct DiffFeed<D> {
    pub book: Book,
    pub state: SyncState,
    pub pending: VecDeque<D>,
    fetch: SnapshotFetch,
    applied: bool,
    snapshot_pending_emit: bool,
}

impl<D: DepthDiff> DiffFeed<D> {
    const MAX_PENDING: usize = 512;

    pub(super) fn new(book: Book, fetch: SnapshotFetch) -> Self {
        Self {
            book,
            state: SyncState::Live,
            pending: VecDeque::new(),
            fetch,
            applied: false,
            snapshot_pending_emit: false,
        }
    }

    pub(super) fn begin_resync(&mut self) {
        let (tx, rx) = oneshot::channel();
        let snapshot = (self.fetch)();
        tokio::spawn(async move {
            let _ = tx.send(snapshot.await);
        });
        self.book.cache.mark_resync_required();
        self.snapshot_pending_emit = false;
        self.state = SyncState::WaitingSnapshot(rx);
    }

    fn poll_snapshot(&mut self) -> Result<(), String> {
        let SyncState::WaitingSnapshot(snapshot) = &mut self.state else {
            return Ok(());
        };
        match snapshot.try_recv() {
            Ok(Ok(snapshot)) => self.replay_onto(snapshot),
            Ok(Err(e)) => return Err(format!("Depth fetch failed: {e}")),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Closed) => return Err("Depth fetch channel closed".to_owned()),
        }
        Ok(())
    }

    pub(super) fn replay_onto(&mut self, snapshot: DepthPayload) {
        self.book.apply(DepthUpdate::Snapshot(snapshot));
        self.applied = false;
        self.snapshot_pending_emit = true;

        D::sort(&mut self.pending);
        while let Some(diff) = self.pending.pop_front() {
            match self.chain(&diff) {
                Chain::Next => self.apply(diff),
                Chain::Stale => {}
                Chain::Gap(reason) => {
                    log::warn!("Depth snapshot does not reach the buffered updates: {reason}");
                    if D::KEEPS_UNCHAINED {
                        self.pending.push_front(diff);
                    }
                    self.begin_resync();
                    return;
                }
            }
        }
        self.state = SyncState::Live;
    }

    fn chain(&self, diff: &D) -> Chain {
        diff.chain(self.book.cache.last_update_id, self.applied)
    }

    fn apply(&mut self, diff: D) {
        self.book.apply(DepthUpdate::Diff(diff.into_depth()));
        self.applied = true;
    }

    fn handle(&mut self, diff: D) -> Option<Event> {
        if matches!(self.state, SyncState::WaitingSnapshot(_)) {
            if self.pending.len() == Self::MAX_PENDING {
                self.pending.pop_front();
            }
            self.pending.push_back(diff);
            return None;
        }
        match self.chain(&diff) {
            Chain::Stale => return None,
            Chain::Gap(reason) => {
                log::warn!("Depth update gap: {reason}");
                self.pending.clear();
                self.pending.push_back(diff);
                self.begin_resync();
                return None;
            }
            Chain::Next => self.apply(diff),
        }
        let coverage = if std::mem::take(&mut self.snapshot_pending_emit) {
            UpdateCoverage::Snapshot
        } else {
            UpdateCoverage::Complete
        };
        let cache = &self.book.cache;
        let (time, seq, prev) = (cache.time, cache.last_update_id, cache.prev_sequence);
        Some(self.book.event(time, seq, prev, coverage))
    }
}

impl<V: DiffVenue> Feed<V> for DiffFeed<V::Diff> {
    fn connecting(&mut self) {
        self.pending.clear();
        self.book.cache = LocalDepthCache::default();
        self.state = SyncState::Live;
    }

    fn connected(&mut self) -> Vec<Event> {
        self.begin_resync();
        Vec::new()
    }

    fn text(&mut self, venue: &V, payload: &[u8]) -> Result<Vec<Event>, String> {
        self.poll_snapshot()?;
        let event = venue.diff(payload).and_then(|diff| self.handle(diff));
        Ok(event.into_iter().collect())
    }
}
