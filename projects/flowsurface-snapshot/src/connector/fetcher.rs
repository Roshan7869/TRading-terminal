use data::chart::kline::OpenInterestSeries;
use data::chart::kline::fetch_plan::supports_open_interest;
use exchange::adapter::{AdapterError, AdapterHandles, FetchError, KlinePage, StreamKind, Venue};
use exchange::{Kline, TickerInfo, Timeframe, Trade, UnixMs};
use iced::{
    Task,
    task::{Handle, Straw, sipper},
};
use rustc_hash::FxHashMap;
use std::path::PathBuf;
use std::sync::RwLock;
use uuid::Uuid;

use crate::connector::client::{DataSources, ServerClient};

pub use data::TradeFetchMode;
pub use data::chart::kline::FetchRange;

static TRADE_FETCH_MODE: RwLock<TradeFetchMode> = RwLock::new(TradeFetchMode::Off);

/// Maximum trades to request per Arrow IPC call to server.
const ARROW_LIMIT: usize = 400_000;
const HISTORY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const HISTORY_TIMEOUT_ATTEMPTS: usize = 2;

async fn history_call<T, F, Fut>(
    timeout: std::time::Duration,
    retry_deadline: bool,
    mut call: F,
) -> Result<T, AdapterError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, AdapterError>>,
{
    for attempt in 0..HISTORY_TIMEOUT_ATTEMPTS {
        match tokio::time::timeout(timeout, call()).await {
            Ok(Err(AdapterError::FetchError(error)))
                if error.is_timeout() && attempt + 1 < HISTORY_TIMEOUT_ATTEMPTS =>
            {
                log::warn!("History transport timed out; retrying once");
            }
            Ok(result) => return result,
            Err(_) if retry_deadline && attempt + 1 < HISTORY_TIMEOUT_ATTEMPTS => {
                log::warn!("History request timed out; retrying once");
            }
            Err(_) => {
                return Err(AdapterError::FetchError(FetchError::timeout(
                    "History request deadline exceeded".to_string(),
                )));
            }
        }
    }
    unreachable!()
}

/// Override the global trade-fetch mode at runtime.
pub fn set_trade_fetch_mode(mode: TradeFetchMode) {
    if let Ok(mut guard) = TRADE_FETCH_MODE.write() {
        *guard = mode;
    } else {
        log::error!("Trade fetch mode lock poisoned — resetting to Off");
    }
}

/// Return the current global trade-fetch mode.
pub fn trade_fetch_mode() -> TradeFetchMode {
    TRADE_FETCH_MODE
        .read()
        .map(|g| g.clone())
        .unwrap_or(TradeFetchMode::Off)
}

/// Returns `true` when trade history can be fetched for this exchange: from
/// the server, or from the venue's own API only where it offers history.
pub fn is_trade_fetch_enabled(exchange: exchange::adapter::Exchange) -> bool {
    trade_fetch_enabled_for(&trade_fetch_mode(), exchange)
}

fn trade_fetch_enabled_for(mode: &TradeFetchMode, exchange: exchange::adapter::Exchange) -> bool {
    match mode {
        TradeFetchMode::Off => false,
        TradeFetchMode::Server => true,
        TradeFetchMode::Exchange => exchange.has_trade_history(),
    }
}

#[derive(Debug, Clone)]
pub enum FetchedData {
    Trades {
        batch: Vec<Trade>,
        /// Upper bound of the fetch gap — trades beyond this timestamp
        /// already exist on the chart and must be filtered out.
        until_time: UnixMs,
        /// Whether the paging task has finished producing batches.
        is_batches_done: bool,
        /// Whether the source returned any trade data for the request.
        has_data: bool,
        /// Optional request ID to mark completion on the chart's
        /// [`RequestHandler`] once the batch is processed.
        req_id: Option<Uuid>,
    },
    Klines {
        data: Vec<Kline>,
        req_id: Option<uuid::Uuid>,
        is_batches_done: bool,
        has_data: bool,
    },
    OpenInterest {
        series: OpenInterestSeries,
        req_id: Option<uuid::Uuid>,
    },
}

#[derive(thiserror::Error, Debug, Clone)]
pub enum ReqError {
    #[error("Request overlaps with an existing request")]
    Overlaps,
    #[error("Source has no data for the requested range")]
    NoData,
    /// A previous attempt for this range failed and the retry cooldown
    /// has not yet elapsed.
    #[error("Previous request failed, retry not yet allowed")]
    Failed,
}

/// Lifecycle of a fetch request.
///
/// * `Failed` is retried after the cooldown (transient errors may resolve).
/// * `Completed` and `NoData` retain coverage evidence for non-profile inputs
///   until evicted by TTL or cap.
/// * Profile coverage lives in `ProfileKlineSource`, so completed profile
///   requests are removed.
#[derive(PartialEq, Clone, Debug)]
enum RequestStatus {
    Pending,
    /// Fetch succeeded and data was inserted.
    Completed,
    /// The source returned an empty result for this range.
    NoData,
    /// The fetch failed (network error, parse error, etc.).
    Failed(u64),
}

#[derive(Default)]
pub struct RequestHandler {
    requests: FxHashMap<Uuid, FetchRequest>,
    next_seq: u64,
}

impl RequestHandler {
    const RETRY_AFTER_MS: u64 = 30_000;
    const TERMINAL_TTL_MS: u64 = 30 * 60 * 1_000;
    const MAX_TERMINAL_REQUESTS: usize = 512;

    fn now_ms() -> u64 {
        chrono::Utc::now().timestamp_millis().max(0) as u64
    }

    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn prune_terminal(&mut self, now_ms: u64) {
        self.requests.retain(|_, request| {
            if !matches!(
                request.status,
                RequestStatus::Completed | RequestStatus::NoData
            ) {
                return true;
            }
            match request.completed_at_ms {
                Some(ts) => now_ms.saturating_sub(ts) < Self::TERMINAL_TTL_MS,
                None => true,
            }
        });

        let mut terminal: Vec<(u64, u64, Uuid)> = self
            .requests
            .iter()
            .filter_map(|(&id, request)| {
                matches!(
                    request.status,
                    RequestStatus::Completed | RequestStatus::NoData
                )
                .then_some((
                    request.completed_at_ms.unwrap_or(0),
                    request.completed_seq,
                    id,
                ))
            })
            .collect();

        if terminal.len() > Self::MAX_TERMINAL_REQUESTS {
            let excess = terminal.len() - Self::MAX_TERMINAL_REQUESTS;
            terminal.sort_unstable();
            for (_, _, id) in terminal.into_iter().take(excess) {
                self.requests.remove(&id);
            }
        }
    }

    pub fn add_request(&mut self, fetch: FetchRange) -> Result<Option<Uuid>, ReqError> {
        let now_ms = Self::now_ms();
        self.prune_terminal(now_ms);

        let request = FetchRequest::new(fetch);
        let id = Uuid::new_v4();

        if let Some((existing_id, status)) = self.requests.iter().find_map(|(k, v)| {
            if v.same_with(&request) {
                Some((*k, v.status.clone()))
            } else {
                None
            }
        }) {
            match status {
                RequestStatus::Completed => return Ok(None),
                RequestStatus::NoData => return Err(ReqError::NoData),
                RequestStatus::Pending if !is_history_fetch(&fetch) => {
                    return Err(ReqError::Overlaps);
                }
                RequestStatus::Failed(ts) if !is_history_fetch(&fetch) => {
                    if now_ms.saturating_sub(ts) > Self::RETRY_AFTER_MS {
                        if let Some(existing) = self.requests.get_mut(&existing_id) {
                            existing.status = RequestStatus::Pending;
                            existing.received_trades = 0;
                            existing.completed_at_ms = None;
                            existing.completed_seq = 0;
                        }
                        return Ok(Some(existing_id));
                    }
                    return Err(ReqError::Failed);
                }
                RequestStatus::Pending | RequestStatus::Failed(_) => {}
            }
        }

        if is_history_fetch(&fetch) {
            if self.requests.values().any(|existing| {
                existing.status == RequestStatus::Pending && existing.overlaps(&fetch)
            }) {
                return Err(ReqError::Overlaps);
            }

            let mut expired_failed = Vec::new();
            for (existing_id, existing) in &self.requests {
                let RequestStatus::Failed(failed_at) = existing.status else {
                    continue;
                };
                if !existing.overlaps(&fetch) {
                    continue;
                }
                if now_ms.saturating_sub(failed_at) <= Self::RETRY_AFTER_MS {
                    return Err(ReqError::Failed);
                }
                expired_failed.push(*existing_id);
            }
            for existing_id in expired_failed {
                self.requests.remove(&existing_id);
            }
        }

        self.requests.insert(id, request);
        Ok(Some(id))
    }

    pub fn is_pending(&self, id: Uuid) -> bool {
        self.requests
            .get(&id)
            .is_some_and(|request| request.status == RequestStatus::Pending)
    }

    pub fn is_profile_request(&self, id: Uuid) -> bool {
        self.requests.get(&id).is_some_and(|request| {
            request.status == RequestStatus::Pending
                && matches!(request.fetch_type, FetchRange::ProfileKline { .. })
        })
    }

    pub fn request_ids(&self) -> impl Iterator<Item = Uuid> + '_ {
        self.requests.keys().copied()
    }

    pub fn has_pending_trade_fetch(&self) -> bool {
        self.requests.values().any(|request| {
            request.status == RequestStatus::Pending
                && matches!(request.fetch_type, FetchRange::Trades(..))
        })
    }

    pub fn has_pending_profile_fetch(&self) -> bool {
        self.requests.values().any(|request| {
            request.status == RequestStatus::Pending
                && matches!(request.fetch_type, FetchRange::ProfileKline { .. })
        })
    }

    pub fn pending_ranges(&self) -> impl Iterator<Item = FetchRange> + '_ {
        self.requests
            .values()
            .filter(|request| request.status == RequestStatus::Pending)
            .map(|request| request.fetch_type)
    }

    pub fn pending_trade_count(&self) -> Option<usize> {
        self.requests.values().find_map(|request| {
            (request.status == RequestStatus::Pending
                && matches!(request.fetch_type, FetchRange::Trades(..)))
            .then_some(request.received_trades)
        })
    }

    pub fn record_trade_batch(&mut self, id: Uuid, count: usize) -> bool {
        let Some(request) = self.requests.get_mut(&id) else {
            return false;
        };

        if request.status != RequestStatus::Pending
            || !matches!(request.fetch_type, FetchRange::Trades(..))
        {
            return false;
        }

        request.received_trades = request.received_trades.saturating_add(count);
        true
    }

    pub fn mark_completed(&mut self, id: Uuid) -> bool {
        if self.is_profile_request(id) {
            return self.mark_profile_completed(id).is_some();
        }

        let now_ms = Self::now_ms();
        let seq = self.alloc_seq();
        let Some(request) = self.requests.get_mut(&id) else {
            return false;
        };
        if request.status != RequestStatus::Pending {
            return false;
        }

        request.status = RequestStatus::Completed;
        request.completed_at_ms = Some(now_ms);
        request.completed_seq = seq;
        self.prune_terminal(now_ms);
        true
    }

    pub fn mark_profile_completed(&mut self, id: Uuid) -> Option<FetchRange> {
        let request = self.requests.get(&id)?;
        if request.status != RequestStatus::Pending
            || !matches!(request.fetch_type, FetchRange::ProfileKline { .. })
        {
            return None;
        }
        self.requests.remove(&id).map(|request| request.fetch_type)
    }

    /// Mark a request as completed with no data — the source returned an
    /// empty result until evicted by TTL or cap.
    pub fn mark_no_data(&mut self, id: Uuid) -> bool {
        if self.is_profile_request(id) {
            self.requests.remove(&id);
            return true;
        }

        let now_ms = Self::now_ms();
        let seq = self.alloc_seq();
        let Some(request) = self.requests.get_mut(&id) else {
            return false;
        };
        if request.status != RequestStatus::Pending {
            return false;
        }
        request.status = RequestStatus::NoData;
        request.completed_at_ms = Some(now_ms);
        request.completed_seq = seq;
        self.prune_terminal(now_ms);
        true
    }

    pub fn mark_failed(&mut self, id: Uuid) -> bool {
        if let Some(request) = self.requests.get_mut(&id) {
            if request.status != RequestStatus::Pending {
                return false;
            }
            request.status = RequestStatus::Failed(Self::now_ms());
            true
        } else {
            false
        }
    }

    pub fn clear_open_interest_requests(&mut self) -> Vec<Uuid> {
        let removed = self
            .requests
            .iter()
            .filter(|(_, request)| matches!(request.fetch_type, FetchRange::OpenInterest { .. }))
            .map(|(id, _)| *id)
            .collect();
        self.requests
            .retain(|_, request| !matches!(request.fetch_type, FetchRange::OpenInterest { .. }));
        removed
    }

    pub fn clear_pending_profile_requests(&mut self) -> Vec<Uuid> {
        let removed = self
            .requests
            .iter()
            .filter(|(_, request)| {
                matches!(request.fetch_type, FetchRange::ProfileKline { .. })
                    && request.status == RequestStatus::Pending
            })
            .map(|(id, _)| *id)
            .collect();
        self.requests.retain(|_, request| {
            !matches!(request.fetch_type, FetchRange::ProfileKline { .. })
                || request.status != RequestStatus::Pending
        });
        removed
    }

    pub fn clear_pending_trade_requests(&mut self) -> Vec<Uuid> {
        let removed = self
            .requests
            .iter()
            .filter(|(_, request)| {
                matches!(request.fetch_type, FetchRange::Trades(..))
                    && request.status == RequestStatus::Pending
            })
            .map(|(id, _)| *id)
            .collect();
        self.requests.retain(|_, request| {
            !matches!(request.fetch_type, FetchRange::Trades(..))
                || request.status != RequestStatus::Pending
        });
        removed
    }

    pub fn reset_for_basis_change(&mut self) {
        self.requests.clear();
        self.next_seq = 0;
    }
}

#[derive(PartialEq, Debug)]
struct FetchRequest {
    fetch_type: FetchRange,
    status: RequestStatus,
    received_trades: usize,
    completed_at_ms: Option<u64>,
    completed_seq: u64,
}

impl FetchRequest {
    fn new(fetch_type: FetchRange) -> Self {
        FetchRequest {
            fetch_type,
            status: RequestStatus::Pending,
            received_trades: 0,
            completed_at_ms: None,
            completed_seq: 0,
        }
    }

    fn same_with(&self, other: &FetchRequest) -> bool {
        self.same_with_range(&other.fetch_type)
    }

    /// Check whether the stored [`FetchRange`] matches a given range.
    fn same_with_range(&self, range: &FetchRange) -> bool {
        match (&self.fetch_type, range) {
            (FetchRange::Kline(s1, e1), FetchRange::Kline(s2, e2)) => e1 == e2 && s1 == s2,
            (
                FetchRange::ProfileKline {
                    timeframe: t1,
                    from: s1,
                    to: e1,
                },
                FetchRange::ProfileKline {
                    timeframe: t2,
                    from: s2,
                    to: e2,
                },
            ) => t1 == t2 && e1 == e2 && s1 == s2,
            (
                FetchRange::OpenInterest { from: s1, to: e1 },
                FetchRange::OpenInterest { from: s2, to: e2 },
            ) => e1 == e2 && s1 == s2,
            (FetchRange::Trades(s1, e1), FetchRange::Trades(s2, e2)) => e1 == e2 && s1 == s2,
            _ => false,
        }
    }

    fn overlaps(&self, range: &FetchRange) -> bool {
        match (&self.fetch_type, range) {
            (FetchRange::Kline(s1, e1), FetchRange::Kline(s2, e2)) => s1 <= e2 && s2 <= e1,
            (
                FetchRange::OpenInterest { from: s1, to: e1 },
                FetchRange::OpenInterest { from: s2, to: e2 },
            ) => s1 <= e2 && s2 <= e1,
            (
                FetchRange::ProfileKline {
                    timeframe: t1,
                    from: s1,
                    to: e1,
                },
                FetchRange::ProfileKline {
                    timeframe: t2,
                    from: s2,
                    to: e2,
                },
            ) => t1 == t2 && s1 < e2 && s2 < e1,
            _ => false,
        }
    }
}

fn is_history_fetch(range: &FetchRange) -> bool {
    matches!(
        range,
        FetchRange::Kline(..) | FetchRange::ProfileKline { .. } | FetchRange::OpenInterest { .. }
    )
}

pub struct FetchSpec {
    pub req_id: uuid::Uuid,
    pub fetch: FetchRange,
    pub stream: Option<StreamKind>,
}

impl From<(uuid::Uuid, FetchRange, Option<StreamKind>)> for FetchSpec {
    fn from(t: (uuid::Uuid, FetchRange, Option<StreamKind>)) -> Self {
        FetchSpec {
            req_id: t.0,
            fetch: t.1,
            stream: t.2,
        }
    }
}

impl std::fmt::Debug for FetchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FetchSpec")
            .field("req_id", &self.req_id)
            .field("fetch", &self.fetch)
            .field("stream", &self.stream)
            .finish()
    }
}

impl Clone for FetchSpec {
    fn clone(&self) -> Self {
        FetchSpec {
            req_id: self.req_id,
            fetch: self.fetch,
            stream: self.stream,
        }
    }
}

#[derive(Debug, Clone)]
pub enum FetchUpdate {
    Data {
        pane_id: Uuid,
        stream: StreamKind,
        data: FetchedData,
    },
    Error {
        pane_id: Uuid,
        error: String,
        req_id: Option<Uuid>,
    },
}

pub fn request_fetch(
    sources: &DataSources,
    pane_id: Uuid,
    ready_streams: &[StreamKind],
    req_id: Uuid,
    fetch: FetchRange,
    stream: Option<StreamKind>,
    on_fetch_handle: &mut impl FnMut(Uuid, Handle),
) -> Task<FetchUpdate> {
    let handles = sources.exchange.clone();

    match fetch {
        FetchRange::Kline(from, to) | FetchRange::ProfileKline { from, to, .. } => {
            let kline_stream = if let Some(s) = stream {
                Some((s, pane_id))
            } else {
                ready_streams.iter().find_map(|stream| {
                    if let StreamKind::Kline { .. } = stream {
                        Some((*stream, pane_id))
                    } else {
                        None
                    }
                })
            };

            if let Some((
                StreamKind::Kline {
                    ticker_info,
                    timeframe,
                },
                pane_uid,
            )) = kline_stream
            {
                let now = UnixMs::now();
                let (timeframe, from, to) = match fetch {
                    FetchRange::ProfileKline { timeframe, .. } => {
                        (timeframe, from, to.min(now.floor_to(timeframe)))
                    }
                    _ => (
                        timeframe,
                        from.floor_to(timeframe),
                        to.floor_to(timeframe)
                            .offset_by_timeframe(timeframe, 1)
                            .min(now.floor_to(timeframe)),
                    ),
                };
                let (task, handle) = Task::sip(
                    fetch_klines_paged(handles, ticker_info, timeframe, from, to),
                    move |batch| FetchUpdate::Data {
                        pane_id: pane_uid,
                        stream: StreamKind::Kline {
                            ticker_info,
                            timeframe,
                        },
                        data: FetchedData::Klines {
                            data: batch,
                            req_id: Some(req_id),
                            is_batches_done: false,
                            has_data: true,
                        },
                    },
                    move |result| match result {
                        Ok(has_data) => FetchUpdate::Data {
                            pane_id: pane_uid,
                            stream: StreamKind::Kline {
                                ticker_info,
                                timeframe,
                            },
                            data: FetchedData::Klines {
                                data: Vec::new(),
                                req_id: Some(req_id),
                                is_batches_done: true,
                                has_data,
                            },
                        },
                        Err(err) => {
                            log::error!("Kline fetch failed: {err}");
                            FetchUpdate::Error {
                                pane_id: pane_uid,
                                error: err.ui_message(),
                                req_id: Some(req_id),
                            }
                        }
                    },
                )
                .abortable();

                on_fetch_handle(req_id, handle.abort_on_drop());
                return task;
            }
        }
        FetchRange::OpenInterest { from, to } => {
            let kline_stream = if let Some(s) = stream {
                Some((s, pane_id))
            } else {
                ready_streams.iter().find_map(|stream| {
                    if let StreamKind::Kline { .. } = stream {
                        Some((*stream, pane_id))
                    } else {
                        None
                    }
                })
            };

            if let Some((stream, pane_uid)) = kline_stream {
                return open_interest_fetch_task(
                    handles,
                    pane_uid,
                    stream,
                    Some(req_id),
                    Some((from, to)),
                    on_fetch_handle,
                );
            }
        }
        FetchRange::Trades(from_time, to_time) => {
            let trade_stream = stream
                .filter(|stream| matches!(stream, StreamKind::Trades { .. }))
                .or_else(|| {
                    ready_streams.iter().find_map(|stream| {
                        if let StreamKind::Trades { .. } = stream {
                            Some(*stream)
                        } else {
                            None
                        }
                    })
                });

            if let Some(trade_stream @ StreamKind::Trades { ticker_info }) = trade_stream {
                let mode = trade_fetch_mode();
                let server = sources.server.clone();
                let cache_root = match ticker_info.exchange().venue() {
                    Venue::Bybit => "market_data/bybit/",
                    _ => "market_data/binance/",
                };
                let data_path = data::data_path(Some(cache_root));

                if let Some(ref client) = server {
                    log::debug!(
                        "Trade fetch: using server at {} ({})",
                        client.base_url(),
                        ticker_info.exchange()
                    );
                } else if mode == TradeFetchMode::Server {
                    log::error!(
                        "Server mode selected but server URL is invalid, check Network Manager settings"
                    );
                    return Task::done(FetchUpdate::Error {
                        pane_id,
                        error: "Server mode selected but the server URL is invalid.".to_string(),
                        req_id: Some(req_id),
                    });
                } else if ticker_info.exchange().has_trade_history() {
                    log::debug!(
                        "Trade fetch: using direct exchange API for {}",
                        ticker_info.exchange()
                    );
                } else {
                    log::warn!(
                        "Trade fetch via exchange API is only supported for Binance, Bybit and OKX, got {}",
                        ticker_info.exchange()
                    );
                    return Task::done(FetchUpdate::Error {
                        pane_id,
                        error: format!(
                            "Trade fetch via exchange API is only supported for Binance, Bybit and OKX, got {}",
                            ticker_info.exchange()
                        ),
                        req_id: Some(req_id),
                    });
                }

                let (task, handle) = Task::sip(
                    fetch_trades_paged(server, handles, ticker_info, from_time, to_time, data_path),
                    move |batch| {
                        let data = FetchedData::Trades {
                            batch,
                            req_id: Some(req_id),
                            until_time: to_time,
                            is_batches_done: false,
                            has_data: true,
                        };

                        FetchUpdate::Data {
                            pane_id,
                            data,
                            stream: trade_stream,
                        }
                    },
                    move |result| match result {
                        Ok(true) => FetchUpdate::Data {
                            pane_id,
                            data: FetchedData::Trades {
                                batch: Vec::new(),
                                req_id: Some(req_id),
                                until_time: to_time,
                                is_batches_done: true,
                                has_data: true,
                            },
                            stream: trade_stream,
                        },
                        Ok(false) => {
                            // Source returned no data for this range. Produce
                            // an empty batch so the dashboard calls mark_no_data.
                            FetchUpdate::Data {
                                pane_id,
                                data: FetchedData::Trades {
                                    batch: Vec::new(),
                                    req_id: Some(req_id),
                                    until_time: to_time,
                                    is_batches_done: true,
                                    has_data: false,
                                },
                                stream: trade_stream,
                            }
                        }
                        Err(err) => {
                            log::error!("Trade fetch failed: {err}");
                            FetchUpdate::Error {
                                pane_id,
                                error: err.ui_message(),
                                req_id: Some(req_id),
                            }
                        }
                    },
                )
                .abortable();

                on_fetch_handle(req_id, handle.abort_on_drop());

                return task;
            }
        }
    }

    Task::none()
}

pub fn request_fetch_many(
    sources: &DataSources,
    pane_id: Uuid,
    ready_streams: &[StreamKind],
    reqs: impl IntoIterator<Item = (Uuid, FetchRange, Option<StreamKind>)>,
    mut on_fetch_handle: impl FnMut(Uuid, Handle),
) -> Task<FetchUpdate> {
    Task::batch(reqs.into_iter().map(|(req_id, fetch, stream)| {
        request_fetch(
            sources,
            pane_id,
            ready_streams,
            req_id,
            fetch,
            stream,
            &mut on_fetch_handle,
        )
    }))
}

pub fn open_interest_fetch_task(
    handles: AdapterHandles,
    pane_id: Uuid,
    stream: StreamKind,
    req_id: Option<Uuid>,
    range: Option<(UnixMs, UnixMs)>,
    on_fetch_handle: &mut impl FnMut(Uuid, Handle),
) -> Task<FetchUpdate> {
    let fetch_task = match stream {
        StreamKind::Kline {
            ticker_info,
            timeframe,
        } => {
            if !supports_open_interest(ticker_info, timeframe) {
                return Task::done(FetchUpdate::Error {
                    pane_id,
                    error: format!(
                        "Open Interest is not available for {}",
                        ticker_info.exchange()
                    ),
                    req_id,
                });
            }

            let fetch = async move {
                history_call(HISTORY_CALL_TIMEOUT, false, || {
                    handles.fetch_open_interest(ticker_info, timeframe, range)
                })
                .await
                .map(|data| {
                    OpenInterestSeries::from_points(
                        data.into_iter().map(|point| (point.time, point.value)),
                    )
                })
            };

            Task::perform(
                iced::futures::TryFutureExt::map_err(fetch, move |err| {
                    log::error!("Open Interest fetch failed: {err}");
                    err.ui_message()
                }),
                move |result| match result {
                    Ok(batch) => {
                        let data = FetchedData::OpenInterest {
                            series: batch,
                            req_id,
                        };
                        FetchUpdate::Data {
                            pane_id,
                            data,
                            stream,
                        }
                    }
                    Err(err) => FetchUpdate::Error {
                        pane_id,
                        error: err,
                        req_id,
                    },
                },
            )
        }
        _ => Task::none(),
    };

    let (task, handle) = fetch_task.abortable();
    if let Some(req_id) = req_id {
        on_fetch_handle(req_id, handle.abort_on_drop());
    }
    task
}

fn fetch_klines_paged(
    handles: AdapterHandles,
    ticker_info: TickerInfo,
    timeframe: Timeframe,
    from_time: UnixMs,
    to_time: UnixMs,
) -> impl Straw<bool, Vec<Kline>, AdapterError> {
    sipper(async move |mut progress| {
        let mut cursor = from_time;
        let mut had_data = false;
        let mut seen = FxHashMap::default();

        while cursor < to_time {
            let request_from = kline_page_request_from(from_time, cursor, timeframe);
            let page = history_call(HISTORY_CALL_TIMEOUT, false, || {
                handles.fetch_klines_page(ticker_info, timeframe, request_from, to_time)
            })
            .await?;
            let (next_cursor, data) =
                prepare_kline_page(cursor, to_time, page, &mut seen, timeframe, UnixMs::now())?;
            if !data.is_empty() {
                had_data = true;
                progress.send(data).await;
            }
            cursor = next_cursor;
        }

        Ok(had_data)
    })
}

/// Most candles one recovery request may cover. Longer holes are repaired
/// chunk by chunk, oldest first.
pub(crate) const RECOVERY_CHUNK_KLINES: u64 = 1_000;

/// How far the exchange clock may run ahead of the local one before a candle
/// that the exchange has closed still counts as open here.
const RECOVERY_CLOCK_TOLERANCE_MS: u64 = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryError {
    /// The request itself is wrong; asking again cannot help.
    Invalid(String),
    /// Network, exchange or paging failure; worth another try.
    Failed(String),
    /// The exchange answered but left candles out. Holds what it returned,
    /// because some venues publish no candle for an interval without trades.
    Incomplete(Vec<Kline>),
}

fn validate_recovery_range(
    from: UnixMs,
    end: UnixMs,
    timeframe: Timeframe,
    now: UnixMs,
) -> Result<(), RecoveryError> {
    let interval = timeframe.to_milliseconds();
    let start = from.as_u64();
    let finish = end.as_u64();
    if interval == 0
        || start >= finish
        || !start.is_multiple_of(interval)
        || !finish.is_multiple_of(interval)
    {
        return Err(RecoveryError::Invalid(
            "Invalid or unaligned kline recovery range".to_string(),
        ));
    }
    if (finish - start) / interval > RECOVERY_CHUNK_KLINES {
        return Err(RecoveryError::Invalid(format!(
            "Kline recovery range exceeds {RECOVERY_CHUNK_KLINES} candles"
        )));
    }
    if finish > now.as_u64().saturating_add(RECOVERY_CLOCK_TOLERANCE_MS) {
        // The range closes with time, so this is worth another try.
        return Err(RecoveryError::Failed(
            "Kline recovery range includes an open candle".to_string(),
        ));
    }
    Ok(())
}

fn finish_recovered_klines(
    from: UnixMs,
    end: UnixMs,
    timeframe: Timeframe,
    seen: FxHashMap<UnixMs, (Kline, bool)>,
) -> Result<Vec<Kline>, RecoveryError> {
    let interval = timeframe.to_milliseconds();
    let mut rows: Vec<_> = seen.into_values().map(|(kline, _)| kline).collect();
    rows.sort_by_key(|kline| kline.time);
    if rows.iter().any(|kline| {
        kline.time < from || kline.time >= end || !kline.time.as_u64().is_multiple_of(interval)
    }) {
        return Err(RecoveryError::Failed(
            "Kline recovery returned unaligned or out-of-range candles".to_string(),
        ));
    }
    // Rows are unique, aligned and in range, so the count proves coverage.
    if rows.len() as u64 != (end.as_u64() - from.as_u64()) / interval {
        return Err(RecoveryError::Incomplete(rows));
    }
    Ok(rows)
}

/// Fetch a bounded range without publishing intermediate pages.
pub(crate) async fn recover_closed_klines(
    handles: AdapterHandles,
    stream: StreamKind,
    from: UnixMs,
    end: UnixMs,
) -> Result<Vec<Kline>, RecoveryError> {
    let StreamKind::Kline {
        ticker_info,
        timeframe,
    } = stream
    else {
        return Err(RecoveryError::Invalid(
            "Kline recovery requires a kline stream".to_string(),
        ));
    };
    let now = UnixMs::now();
    validate_recovery_range(from, end, timeframe, now)?;
    // Everything before `end` is closed, even when the local clock is behind.
    let now = now.max(end);
    let mut cursor = from;
    let mut seen = FxHashMap::default();
    while cursor < end {
        let request_from = kline_page_request_from(from, cursor, timeframe);
        let page = history_call(HISTORY_CALL_TIMEOUT, false, || {
            handles.fetch_klines_page(ticker_info, timeframe, request_from, end)
        })
        .await
        .map_err(|error| RecoveryError::Failed(error.to_string()))?;
        let (next, _) = prepare_kline_page(cursor, end, page, &mut seen, timeframe, now)
            .map_err(|error| RecoveryError::Failed(error.to_string()))?;
        cursor = next;
    }
    finish_recovered_klines(from, end, timeframe, seen)
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::adapter::Exchange;

    #[test]
    fn exchange_history_is_only_requested_where_the_venue_has_it() {
        let exchange = TradeFetchMode::Exchange;
        assert!(trade_fetch_enabled_for(&exchange, Exchange::BinanceLinear));
        assert!(trade_fetch_enabled_for(&exchange, Exchange::BybitSpot));
        assert!(trade_fetch_enabled_for(&exchange, Exchange::OkexInverse));
        assert!(!trade_fetch_enabled_for(
            &exchange,
            Exchange::HyperliquidLinear
        ));
        assert!(!trade_fetch_enabled_for(&exchange, Exchange::MexcLinear));
    }

    #[test]
    fn server_and_off_modes_ignore_the_venue() {
        assert!(trade_fetch_enabled_for(
            &TradeFetchMode::Server,
            Exchange::MexcLinear
        ));
        assert!(!trade_fetch_enabled_for(
            &TradeFetchMode::Off,
            Exchange::BinanceLinear
        ));
    }

    fn candle(ms: u64) -> Kline {
        use exchange::unit::{Price, Qty};
        let price = Price { units: 1 };
        Kline {
            time: UnixMs::new(ms),
            open: price,
            high: price,
            low: price,
            close: price,
            volume: exchange::Volume::TotalOnly(Qty::ZERO),
        }
    }

    #[test]
    fn recovery_range_checks_alignment_closure_and_cap() {
        let check = |start: u64, end: u64, now: u64| {
            validate_recovery_range(
                UnixMs::new(start),
                UnixMs::new(end),
                Timeframe::M1,
                UnixMs::new(now),
            )
        };
        let now = 200_000_000;
        assert!(check(0, 120_000, now).is_ok());
        assert!(check(0, 1_000 * 60_000, now).is_ok());
        for (start, end) in [(1, 120_000), (0, 120_001), (0, 0), (0, 1_001 * 60_000)] {
            assert!(matches!(
                check(start, end, now),
                Err(RecoveryError::Invalid(_))
            ));
        }
        // A slightly slow local clock is fine; a really open candle is retried.
        assert!(check(0, 120_000, 118_000).is_ok());
        assert!(matches!(
            check(0, 120_000, 117_999),
            Err(RecoveryError::Failed(_))
        ));
    }

    #[test]
    fn recovery_requires_exact_ordered_candles() {
        let from = UnixMs::new(0);
        let end = UnixMs::new(180_000);
        let make_seen = |times: &[u64]| {
            times
                .iter()
                .map(|&time| (UnixMs::new(time), (candle(time), true)))
                .collect()
        };
        let rows =
            finish_recovered_klines(from, end, Timeframe::M1, make_seen(&[120_000, 0, 60_000]))
                .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.time.as_u64()).collect::<Vec<_>>(),
            vec![0, 60_000, 120_000]
        );
        for times in [&[0, 60_001, 120_000][..], &[0, 60_000, 180_000][..]] {
            assert!(matches!(
                finish_recovered_klines(from, end, Timeframe::M1, make_seen(times)),
                Err(RecoveryError::Failed(_))
            ));
        }
        assert_eq!(
            finish_recovered_klines(from, end, Timeframe::M1, make_seen(&[120_000, 0])),
            Err(RecoveryError::Incomplete(vec![candle(0), candle(120_000)]))
        );
    }

    #[test]
    fn overlapping_pages_emit_each_candle_once() {
        let start = UnixMs::new(0);
        let end = UnixMs::new(240_000);
        let mut seen = FxHashMap::default();
        assert_eq!(kline_page_request_from(start, start, Timeframe::M1), start);
        let (cursor, first) = prepare_kline_page(
            start,
            end,
            KlinePage {
                data: vec![candle(0), candle(60_000)],
                next_from: UnixMs::new(120_000),
            },
            &mut seen,
            Timeframe::M1,
            UnixMs::new(1_000_000),
        )
        .unwrap();
        assert_eq!(
            kline_page_request_from(start, cursor, Timeframe::M1),
            UnixMs::new(60_000)
        );
        let (_, second) = prepare_kline_page(
            cursor,
            end,
            KlinePage {
                data: vec![candle(60_000), candle(120_000), candle(180_000)],
                next_from: end,
            },
            &mut seen,
            Timeframe::M1,
            UnixMs::new(1_000_000),
        )
        .unwrap();
        let times: Vec<_> = first
            .into_iter()
            .chain(second)
            .map(|k| k.time.as_u64())
            .collect();
        assert_eq!(times, vec![0, 60_000, 120_000, 180_000]);
    }

    #[test]
    fn empty_page_advances_but_stalled_or_invalid_page_is_an_error() {
        let mut seen = FxHashMap::default();
        let cursor = UnixMs::new(60_000);
        let end = UnixMs::new(180_000);
        let (next, data) = prepare_kline_page(
            cursor,
            end,
            KlinePage {
                data: vec![],
                next_from: UnixMs::new(120_000),
            },
            &mut seen,
            Timeframe::M1,
            UnixMs::new(1_000_000),
        )
        .unwrap();
        assert_eq!(next, UnixMs::new(120_000));
        assert!(data.is_empty());
        for next_from in [cursor, UnixMs::new(180_001)] {
            assert!(
                prepare_kline_page(
                    cursor,
                    end,
                    KlinePage {
                        data: vec![],
                        next_from,
                    },
                    &mut seen,
                    Timeframe::M1,
                    UnixMs::new(1_000_000),
                )
                .is_err()
            );
        }
    }

    #[test]
    fn conflicting_closed_candles_are_rejected_within_and_across_pages() {
        let first = candle(0);
        let mut conflict = first;
        conflict.close.units += 1;
        for same_page in [true, false] {
            let mut seen = FxHashMap::default();
            let initial = if same_page {
                vec![first, conflict]
            } else {
                vec![first]
            };
            let result = prepare_kline_page(
                UnixMs::new(0),
                UnixMs::new(120_000),
                KlinePage {
                    data: initial,
                    next_from: UnixMs::new(60_000),
                },
                &mut seen,
                Timeframe::M1,
                UnixMs::new(120_000),
            );
            if same_page {
                assert!(result.is_err());
            } else {
                assert!(result.is_ok());
                assert!(
                    prepare_kline_page(
                        UnixMs::new(60_000),
                        UnixMs::new(120_000),
                        KlinePage {
                            data: vec![conflict],
                            next_from: UnixMs::new(120_000)
                        },
                        &mut seen,
                        Timeframe::M1,
                        UnixMs::new(120_000)
                    )
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn forming_candle_revision_is_emitted() {
        let first = candle(60_000);
        let mut updated = first;
        updated.close.units += 1;
        let mut seen = FxHashMap::default();
        let (_, rows) = prepare_kline_page(
            UnixMs::new(0),
            UnixMs::new(120_000),
            KlinePage {
                data: vec![first, updated],
                next_from: UnixMs::new(120_000),
            },
            &mut seen,
            Timeframe::M1,
            UnixMs::new(90_000),
        )
        .unwrap();
        assert_eq!(rows, vec![first, updated]);
    }

    #[test]
    fn history_timeout_retries_once_and_reports_failure() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let attempts = std::cell::Cell::new(0);
        let result: Result<(), AdapterError> = runtime.block_on(history_call(
            std::time::Duration::from_millis(1),
            true,
            || {
                attempts.set(attempts.get() + 1);
                std::future::pending()
            },
        ));
        assert!(matches!(result, Err(AdapterError::FetchError(_))));
        assert_eq!(attempts.get(), HISTORY_TIMEOUT_ATTEMPTS);
    }

    #[test]
    fn transport_timeout_retries_and_preserves_last_error() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let attempts = std::cell::Cell::new(0);
        let result: Result<(), AdapterError> = runtime.block_on(history_call(
            std::time::Duration::from_secs(1),
            false,
            || {
                let attempt = attempts.get() + 1;
                attempts.set(attempt);
                async move {
                    Err(AdapterError::FetchError(FetchError::timeout(format!(
                        "transport timeout {attempt}"
                    ))))
                }
            },
        ));
        assert_eq!(attempts.get(), 2);
        assert_eq!(result.unwrap_err().to_string(), "transport timeout 2");
    }

    #[test]
    fn worker_deadline_does_not_queue_retry() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let attempts = std::cell::Cell::new(0);
        let result: Result<(), AdapterError> = runtime.block_on(history_call(
            std::time::Duration::from_millis(1),
            false,
            || {
                attempts.set(attempts.get() + 1);
                std::future::pending()
            },
        ));
        assert!(result.is_err());
        assert_eq!(attempts.get(), 1);
    }

    #[test]
    fn history_timeout_then_empty_response_succeeds() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let attempts = std::cell::Cell::new(0);
        let result = runtime.block_on(history_call(
            std::time::Duration::from_millis(1),
            true,
            || {
                let attempt = attempts.get();
                attempts.set(attempt + 1);
                async move {
                    if attempt == 0 {
                        std::future::pending::<()>().await;
                    }
                    Ok::<_, AdapterError>(Vec::<Kline>::new())
                }
            },
        ));
        assert!(result.unwrap().is_empty());
        assert_eq!(attempts.get(), 2);
    }

    fn trade_range(start: u64, end: u64) -> FetchRange {
        FetchRange::Trades(UnixMs::new(start), UnixMs::new(end))
    }

    #[test]
    fn terminal_request_status_cannot_be_replaced_by_a_late_result() {
        let mut handler = RequestHandler::default();
        let failed = handler.add_request(trade_range(0, 10)).unwrap().unwrap();
        assert!(handler.mark_failed(failed));
        assert!(!handler.mark_no_data(failed));
        assert!(!handler.mark_completed(failed));
        assert!(matches!(
            handler.add_request(trade_range(0, 10)),
            Err(ReqError::Failed)
        ));

        let empty = handler.add_request(trade_range(20, 30)).unwrap().unwrap();
        assert!(handler.mark_no_data(empty));
        assert!(!handler.mark_failed(empty));
        assert!(!handler.mark_completed(empty));
        assert!(matches!(
            handler.add_request(trade_range(20, 30)),
            Err(ReqError::NoData)
        ));
    }

    #[test]
    fn evicts_completed_and_no_data_entries_past_ttl_but_keeps_pending() {
        let mut handler = RequestHandler::default();

        let pending_id = handler.add_request(trade_range(0, 10)).unwrap().unwrap();
        let completed_id = handler.add_request(trade_range(20, 30)).unwrap().unwrap();
        let no_data_id = handler.add_request(trade_range(40, 50)).unwrap().unwrap();

        assert!(handler.mark_completed(completed_id));
        assert!(handler.mark_no_data(no_data_id));

        let completed_at = handler.requests[&completed_id].completed_at_ms.unwrap();
        let no_data_at = handler.requests[&no_data_id].completed_at_ms.unwrap();
        let latest_at = completed_at.max(no_data_at);
        let earliest_at = completed_at.min(no_data_at);

        handler.prune_terminal(earliest_at + RequestHandler::TERMINAL_TTL_MS - 1);
        assert_eq!(handler.requests.len(), 3);

        handler.prune_terminal(latest_at + RequestHandler::TERMINAL_TTL_MS);
        assert_eq!(handler.requests.len(), 1);
        assert!(handler.is_pending(pending_id));
        assert!(!handler.requests.contains_key(&completed_id));
        assert!(!handler.requests.contains_key(&no_data_id));
    }

    #[test]
    fn evicts_oldest_terminal_entries_when_cap_exceeded() {
        let mut handler = RequestHandler::default();
        let pending_id = handler
            .add_request(trade_range(1_000_000, 1_000_010))
            .unwrap()
            .unwrap();

        let total = RequestHandler::MAX_TERMINAL_REQUESTS + 10;
        let mut terminal_ids = Vec::with_capacity(total);
        for i in 0..total as u64 {
            let start = i * 10;
            let id = handler
                .add_request(trade_range(start, start + 5))
                .unwrap()
                .unwrap();
            if i % 2 == 0 {
                assert!(handler.mark_completed(id));
            } else {
                assert!(handler.mark_no_data(id));
            }
            terminal_ids.push(id);
        }

        assert_eq!(
            handler.requests.len(),
            RequestHandler::MAX_TERMINAL_REQUESTS + 1
        );
        assert!(handler.is_pending(pending_id));
        for evicted_id in &terminal_ids[..10] {
            assert!(!handler.requests.contains_key(evicted_id));
        }
        for retained_id in &terminal_ids[10..] {
            assert!(handler.requests.contains_key(retained_id));
        }
    }
}

fn kline_page_request_from(start: UnixMs, cursor: UnixMs, timeframe: Timeframe) -> UnixMs {
    cursor.offset_by_timeframe(timeframe, -1).max(start)
}

fn prepare_kline_page(
    cursor: UnixMs,
    end: UnixMs,
    page: KlinePage,
    seen: &mut FxHashMap<UnixMs, (Kline, bool)>,
    timeframe: Timeframe,
    now: UnixMs,
) -> Result<(UnixMs, Vec<Kline>), AdapterError> {
    let next = advance_kline_page(cursor, end, &page)?;
    let mut data = Vec::new();
    for kline in page.data {
        let closed = kline.time.saturating_add(timeframe.to_milliseconds()) <= now;
        if let Some((previous, previously_closed)) = seen.get(&kline.time) {
            if *previous == kline {
                if closed {
                    seen.insert(kline.time, (kline, true));
                }
                continue;
            }
            if *previously_closed {
                return Err(AdapterError::ParseError(format!(
                    "Conflicting closed kline at {}",
                    kline.time.as_u64()
                )));
            }
        }
        seen.insert(kline.time, (kline, closed));
        data.push(kline);
    }
    Ok((next, data))
}

fn advance_kline_page(
    cursor: UnixMs,
    end: UnixMs,
    page: &KlinePage,
) -> Result<UnixMs, AdapterError> {
    if page.next_from <= cursor {
        return Err(AdapterError::ParseError(
            "Kline paging range did not advance".to_string(),
        ));
    }
    if page.next_from > end {
        return Err(AdapterError::ParseError(
            "Kline paging cursor exceeded requested end".to_string(),
        ));
    }
    Ok(page.next_from)
}

/// Fetch trades from the configured source using a single forward-paging
/// loop (oldest → newest).
///
/// Returns `Ok(true)` when at least one trade was received, `Ok(false)`
/// when the source confirmed the range has no data.
pub fn fetch_trades_paged(
    server: Option<ServerClient>,
    handles: AdapterHandles,
    ticker_info: TickerInfo,
    from_time: UnixMs,
    to_time: UnixMs,
    data_path: PathBuf,
) -> impl Straw<bool, Vec<Trade>, AdapterError> {
    sipper(async move |mut progress| {
        let mut cursor = from_time;
        let mut had_data = false;

        while cursor < to_time {
            let prev_cursor = cursor;

            if let Some(ref client) = server {
                let parsed = history_call(HISTORY_CALL_TIMEOUT, true, || {
                    client.fetch_trades_arrow(ticker_info, cursor, to_time, ARROW_LIMIT)
                })
                .await?;

                let is_empty = parsed.raw_row_count == 0;
                if !is_empty {
                    had_data = had_data || !parsed.trades.is_empty();
                    cursor = parsed.last_ts.map_or(cursor, |t| t.saturating_add(1));
                }
                if !parsed.trades.is_empty() {
                    progress.send(parsed.trades).await;
                }
                if is_empty {
                    break;
                }
            } else {
                let batch = history_call(HISTORY_CALL_TIMEOUT, false, || {
                    handles.fetch_trades(ticker_info, cursor, Some(data_path.clone()))
                })
                .await?;

                if batch.is_empty() {
                    break;
                }

                had_data = true;
                cursor = batch.last().map_or(cursor, |t| t.time.saturating_add(1));
                progress.send(batch).await;
            }

            if cursor <= prev_cursor {
                log::error!(
                    "paging cursor did not advance past {prev_cursor:?} despite a non-empty response; \
             aborting to avoid an infinite loop (source may be malformed)"
                );
                return Err(AdapterError::ParseError(
                    "Source may be malformed. Check logs for details.".to_string(),
                ));
            }
        }

        Ok(had_data)
    })
}

#[cfg(test)]
mod soak_retention_tests {
    use super::*;

    fn trade_range(start: u64, end: u64) -> FetchRange {
        FetchRange::Trades(UnixMs::new(start), UnixMs::new(end))
    }

    #[test]
    fn evicts_completed_and_no_data_entries_past_ttl_but_keeps_pending() {
        let mut handler = RequestHandler::default();

        let pending_id = handler.add_request(trade_range(0, 10)).unwrap().unwrap();
        let completed_id = handler.add_request(trade_range(20, 30)).unwrap().unwrap();
        let no_data_id = handler.add_request(trade_range(40, 50)).unwrap().unwrap();

        assert!(handler.mark_completed(completed_id));
        assert!(handler.mark_no_data(no_data_id));

        let completed_at = handler.requests[&completed_id].completed_at_ms.unwrap();
        let no_data_at = handler.requests[&no_data_id].completed_at_ms.unwrap();
        let latest_at = completed_at.max(no_data_at);
        let earliest_at = completed_at.min(no_data_at);

        handler.prune_terminal(earliest_at + RequestHandler::TERMINAL_TTL_MS - 1);
        assert_eq!(handler.requests.len(), 3);

        handler.prune_terminal(latest_at + RequestHandler::TERMINAL_TTL_MS);
        assert_eq!(handler.requests.len(), 1);
        assert!(handler.is_pending(pending_id));
        assert!(!handler.requests.contains_key(&completed_id));
        assert!(!handler.requests.contains_key(&no_data_id));
    }

    #[test]
    fn evicts_oldest_terminal_entries_when_cap_exceeded() {
        let mut handler = RequestHandler::default();
        let pending_id = handler
            .add_request(trade_range(1_000_000, 1_000_010))
            .unwrap()
            .unwrap();

        let total = RequestHandler::MAX_TERMINAL_REQUESTS + 10;
        let mut terminal_ids = Vec::with_capacity(total);
        for i in 0..total as u64 {
            let start = i * 10;
            let id = handler
                .add_request(trade_range(start, start + 5))
                .unwrap()
                .unwrap();
            if i % 2 == 0 {
                assert!(handler.mark_completed(id));
            } else {
                assert!(handler.mark_no_data(id));
            }
            terminal_ids.push(id);
        }

        assert_eq!(
            handler.requests.len(),
            RequestHandler::MAX_TERMINAL_REQUESTS + 1
        );
        assert!(handler.is_pending(pending_id));
        for evicted_id in &terminal_ids[..10] {
            assert!(!handler.requests.contains_key(evicted_id));
        }
        for retained_id in &terminal_ids[10..] {
            assert!(handler.requests.contains_key(retained_id));
        }
    }
}
