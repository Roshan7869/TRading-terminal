//! Shared loop for the public liquidation feeds. A venue supplies how to
//! connect and how to parse a text frame; this module owns reconnects,
//! lifecycle events, backoff and the bounded delivery queue.

use crate::UnixMs;
use crate::adapter::tap::WsSessionInfo;
use crate::adapter::ws::{AnySender, HeartbeatPolicy, ReconnectBackoff, WsTransport};
use crate::derivatives::{Liquidation, LiquidationCoverage, LiquidationEvent};

use futures::channel::mpsc;
use futures::{SinkExt, Stream, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::task::JoinHandle;

/// Bounded output queue. A full queue drops liquidation batches; the consumer
/// is told about the gap before any later batch.
const EVENT_CAPACITY: usize = 512;
const GAP_REASON: &str = "liquidations were dropped: consumer too slow";

/// What a venue supplies to the shared loop.
pub(super) trait LiquidationVenue: Send + 'static {
    /// Connects and returns once the feed is live. Called again after every drop.
    fn connect(&mut self) -> impl Future<Output = Result<LiveFeed, String>> + Send;

    /// Turns one text payload into liquidations. Control replies yield nothing.
    fn parse(&self, payload: &[u8]) -> Vec<Liquidation>;
}

/// A connected feed: its frames, what it covers, and the tasks carrying it.
pub(super) struct LiveFeed {
    /// Text payloads, an empty payload for a pong, or the reason a connection failed.
    pub frames: mpsc::UnboundedReceiver<Result<Vec<u8>, String>>,
    pub coverage: LiquidationCoverage,
    pub io: IoTasks,
}

/// Connection tasks, aborted when dropped. A cancelled connect or session
/// therefore never leaves a socket behind.
#[derive(Default)]
pub(super) struct IoTasks(Vec<JoinHandle<()>>);

impl IoTasks {
    pub(super) fn push(&mut self, task: JoinHandle<()>) {
        self.0.push(task);
    }
}

impl Drop for IoTasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// Runs a transport's reader on its own task, sending frames to `frames`.
pub(super) fn spawn_reader(
    transport: WsTransport,
    heartbeat: HeartbeatPolicy,
    frames: mpsc::UnboundedSender<Result<Vec<u8>, String>>,
) -> JoinHandle<()> {
    // No `StreamKind` describes these feeds, so their sessions list none.
    let session = WsSessionInfo::new(transport.host.as_str(), Arc::from([]));
    tokio::spawn(transport.read_frame(session, heartbeat, AnySender::Unbounded(frames)))
}

/// Result of a non-blocking send into the bounded queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Sent,
    Full,
    Closed,
}

/// Whether the consumer's view of the feed has a gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Continuity {
    /// Every batch so far reached the consumer.
    Continuous,
    /// A batch was dropped and the gap marker has not been sent yet.
    Dropped,
    /// The gap `Disconnected` was sent; the `Connected` that restarts coverage is owed.
    Reopening,
}

/// Decides what reaches the consumer when the bounded queue may be full.
///
/// After any dropped batch, the consumer gets `Disconnected(GAP_REASON)` and
/// then `Connected` (with this session's coverage) as soon as there is room,
/// both before any later batch. Lifecycle events from the feed itself are not
/// handled here: they are awaited (never dropped), and a new relay starts for
/// each session, because a real disconnect already ends coverage.
#[derive(Debug)]
struct LiquidationRelay {
    continuity: Continuity,
    coverage: LiquidationCoverage,
}

impl LiquidationRelay {
    fn new(coverage: LiquidationCoverage) -> Self {
        Self {
            continuity: Continuity::Continuous,
            coverage,
        }
    }

    /// Delivers a batch (possibly empty, which only repairs a pending gap).
    /// Returns `false` once the receiver is gone.
    fn deliver(
        &mut self,
        liquidations: Vec<Liquidation>,
        now: UnixMs,
        mut try_send: impl FnMut(LiquidationEvent) -> Slot,
    ) -> bool {
        if self.continuity == Continuity::Dropped {
            match try_send(LiquidationEvent::Disconnected(GAP_REASON.to_string())) {
                Slot::Sent => self.continuity = Continuity::Reopening,
                Slot::Full => return true,
                Slot::Closed => return false,
            }
        }
        if self.continuity == Continuity::Reopening {
            let connected = LiquidationEvent::Connected {
                since: now,
                coverage: self.coverage.clone(),
            };
            match try_send(connected) {
                Slot::Sent => self.continuity = Continuity::Continuous,
                Slot::Full => return true,
                Slot::Closed => return false,
            }
        }
        if liquidations.is_empty() {
            return true;
        }
        match try_send(LiquidationEvent::Liquidations(liquidations)) {
            Slot::Sent => true,
            Slot::Full => {
                log::warn!("Liquidation feed queue full, batch dropped");
                self.continuity = Continuity::Dropped;
                true
            }
            Slot::Closed => false,
        }
    }
}

fn try_slot(out: &mut mpsc::Sender<LiquidationEvent>, event: LiquidationEvent) -> Slot {
    match out.try_send(event) {
        Ok(()) => Slot::Sent,
        Err(error) if error.is_full() => Slot::Full,
        Err(_) => Slot::Closed,
    }
}

/// Waits for room, so lifecycle events are never lost. Returns `false` once the receiver is gone.
async fn send_lifecycle(out: &mut mpsc::Sender<LiquidationEvent>, event: LiquidationEvent) -> bool {
    out.send(event).await.is_ok()
}

/// Connection loop: connect, read frames, reconnect with backoff. It runs
/// until the receiver is dropped or the task is aborted.
async fn run_session<V: LiquidationVenue>(mut venue: V, mut out: mpsc::Sender<LiquidationEvent>) {
    let mut backoff = ReconnectBackoff::new();

    loop {
        let reason = match venue.connect().await {
            Ok(feed) => {
                let LiveFeed {
                    mut frames,
                    coverage,
                    io,
                } = feed;
                let mut relay = LiquidationRelay::new(coverage.clone());
                let connected = LiquidationEvent::Connected {
                    since: UnixMs::now(),
                    coverage,
                };
                if !send_lifecycle(&mut out, connected).await {
                    return;
                }

                let reason = loop {
                    match frames.next().await {
                        // Empty payloads are pong replies, not data.
                        Some(Ok(payload)) if payload.is_empty() => continue,
                        Some(Ok(payload)) => {
                            // Any text from the server shows the feed is live. A quiet
                            // market must not keep the backoff raised.
                            backoff.record_success();

                            let liquidations = venue.parse(&payload);
                            let sent = relay.deliver(liquidations, UnixMs::now(), |event| {
                                try_slot(&mut out, event)
                            });
                            if !sent {
                                return;
                            }
                        }
                        Some(Err(reason)) => break reason,
                        None => break "I/O task exited".to_string(),
                    }
                };

                // Stop the connection tasks before the `Disconnected` that follows.
                drop(io);
                reason
            }
            Err(reason) => reason,
        };

        if !send_lifecycle(&mut out, LiquidationEvent::Disconnected(reason)).await {
            return;
        }

        tokio::time::sleep(backoff.delay()).await;
        backoff.record_failure();
    }
}

/// Liquidation stream. Dropping it aborts the connection task.
struct LiquidationStream {
    receiver: mpsc::Receiver<LiquidationEvent>,
    task: JoinHandle<()>,
}

impl Stream for LiquidationStream {
    type Item = LiquidationEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().receiver).poll_next(cx)
    }
}

impl Drop for LiquidationStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts the venue's feed task immediately and returns its events.
pub(super) fn spawn<V: LiquidationVenue>(
    venue: V,
) -> impl Stream<Item = LiquidationEvent> + Send + 'static {
    let (out, receiver) = mpsc::channel(EVENT_CAPACITY);
    let task = tokio::spawn(run_session(venue, out));
    LiquidationStream { receiver, task }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Exchange, Ticker};
    use futures::channel::oneshot;
    use std::collections::{HashSet, VecDeque};

    fn btc_ticker() -> Ticker {
        Ticker::new("BTCUSDT", Exchange::BinanceLinear)
    }

    /// Fake bounded queue: `room` free slots, delivered events recorded.
    struct FakeQueue {
        room: usize,
        closed: bool,
        events: Vec<LiquidationEvent>,
    }

    impl FakeQueue {
        fn new(room: usize) -> Self {
            Self {
                room,
                closed: false,
                events: Vec::new(),
            }
        }

        fn slot(&mut self, event: LiquidationEvent) -> Slot {
            if self.closed {
                Slot::Closed
            } else if self.room == 0 {
                Slot::Full
            } else {
                self.room -= 1;
                self.events.push(event);
                Slot::Sent
            }
        }
    }

    fn batch() -> Vec<Liquidation> {
        vec![Liquidation {
            ticker: btc_ticker(),
            time: UnixMs::from(1),
            side: crate::derivatives::LiquidatedSide::Long,
            price: 1.0,
            notional_usd: 1.0,
        }]
    }

    fn is_batch(event: &LiquidationEvent) -> bool {
        matches!(event, LiquidationEvent::Liquidations(_))
    }

    fn all_coverage() -> LiquidationCoverage {
        LiquidationCoverage::All
    }

    #[test]
    fn relay_full_queue_drops_batch_then_reports_gap_before_next_batch() {
        let now = UnixMs::from(500);
        let mut relay = LiquidationRelay::new(all_coverage());
        let mut queue = FakeQueue::new(0);

        assert!(relay.deliver(batch(), now, |e| queue.slot(e)));
        assert!(queue.events.is_empty(), "nothing fits, batch dropped");

        queue.room = 1;
        assert!(relay.deliver(batch(), now, |e| queue.slot(e)));
        // Only the gap marker fits; the batch waits for the Connected that follows it.
        assert!(matches!(
            queue.events.as_slice(),
            [LiquidationEvent::Disconnected(reason)] if reason == GAP_REASON
        ));

        queue.room = 10;
        assert!(relay.deliver(batch(), now, |e| queue.slot(e)));
        assert!(matches!(
            queue.events.as_slice(),
            [
                LiquidationEvent::Disconnected(reason),
                LiquidationEvent::Connected { since, .. },
                LiquidationEvent::Liquidations(_),
            ] if reason == GAP_REASON && *since == now
        ));
    }

    #[test]
    fn relay_empty_batch_repairs_gap_without_sending_data() {
        let now = UnixMs::from(7);
        let mut relay = LiquidationRelay::new(all_coverage());
        let mut queue = FakeQueue::new(0);
        relay.deliver(batch(), now, |e| queue.slot(e));

        queue.room = 10;
        assert!(relay.deliver(Vec::new(), now, |e| queue.slot(e)));
        assert!(matches!(
            queue.events.as_slice(),
            [LiquidationEvent::Disconnected(_), LiquidationEvent::Connected { since, .. }] if *since == now
        ));
        assert!(!queue.events.iter().any(is_batch));
    }

    #[test]
    fn relay_reopen_after_gap_keeps_session_coverage() {
        let now = UnixMs::from(3);
        let coverage = LiquidationCoverage::Only(Arc::new(HashSet::from([btc_ticker()])));
        let mut relay = LiquidationRelay::new(coverage.clone());
        let mut queue = FakeQueue::new(0);
        relay.deliver(batch(), now, |e| queue.slot(e));

        queue.room = 10;
        assert!(relay.deliver(Vec::new(), now, |e| queue.slot(e)));
        assert!(matches!(
            queue.events.as_slice(),
            [LiquidationEvent::Disconnected(_), LiquidationEvent::Connected { coverage: sent, .. }]
                if *sent == coverage
        ));
    }

    #[test]
    fn relay_without_drops_forwards_batches_unchanged() {
        let now = UnixMs::from(1);
        let mut relay = LiquidationRelay::new(all_coverage());
        let mut queue = FakeQueue::new(10);
        assert!(relay.deliver(batch(), now, |e| queue.slot(e)));
        assert!(relay.deliver(Vec::new(), now, |e| queue.slot(e)));
        assert_eq!(queue.events.len(), 1);
        assert!(is_batch(&queue.events[0]));
    }

    #[test]
    fn relay_new_session_starts_without_the_previous_gap() {
        let now = UnixMs::from(1);
        let mut old_session = LiquidationRelay::new(all_coverage());
        let mut queue = FakeQueue::new(0);
        old_session.deliver(batch(), now, |e| queue.slot(e));

        // A real disconnect ends the old session; the next one starts a fresh relay.
        let mut relay = LiquidationRelay::new(all_coverage());
        queue.room = 10;
        assert!(relay.deliver(Vec::new(), now, |e| queue.slot(e)));
        assert!(
            queue.events.is_empty(),
            "a real disconnect already ended coverage"
        );
    }

    #[test]
    fn relay_closed_receiver_is_reported() {
        let now = UnixMs::from(1);
        let mut relay = LiquidationRelay::new(all_coverage());
        let mut queue = FakeQueue::new(10);
        queue.closed = true;
        assert!(!relay.deliver(batch(), now, |e| queue.slot(e)));
    }

    #[tokio::test]
    async fn lifecycle_event_is_delivered_then_reports_closed_receiver() {
        let (mut tx, mut rx) = mpsc::channel::<LiquidationEvent>(1);
        assert!(send_lifecycle(&mut tx, LiquidationEvent::Disconnected("real".to_string())).await);
        assert!(matches!(
            rx.next().await,
            Some(LiquidationEvent::Disconnected(reason)) if reason == "real"
        ));

        drop(rx);
        let connected = LiquidationEvent::Connected {
            since: UnixMs::from(1),
            coverage: all_coverage(),
        };
        assert!(!send_lifecycle(&mut tx, connected).await);
    }

    #[tokio::test]
    async fn io_tasks_are_aborted_when_dropped() {
        let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // Dropped together with the future when the task is aborted.
            let _held = cancelled_tx;
            std::future::pending::<()>().await;
        });

        let mut io = IoTasks::default();
        io.push(task);
        drop(io);

        assert!(cancelled_rx.await.is_err(), "the task future was dropped");
    }

    /// Venue whose connects are scripted in advance.
    struct ScriptedVenue {
        feeds: VecDeque<Result<LiveFeed, String>>,
    }

    impl LiquidationVenue for ScriptedVenue {
        async fn connect(&mut self) -> Result<LiveFeed, String> {
            self.feeds
                .pop_front()
                .unwrap_or_else(|| Err("no scripted feed left".to_string()))
        }

        fn parse(&self, _payload: &[u8]) -> Vec<Liquidation> {
            batch()
        }
    }

    #[tokio::test]
    async fn session_reports_feed_coverage_and_forwards_frames() {
        let coverage = LiquidationCoverage::Only(Arc::new(HashSet::from([btc_ticker()])));
        let (frames_tx, frames) = mpsc::unbounded();
        frames_tx.unbounded_send(Ok(b"{}".to_vec())).unwrap();
        frames_tx.unbounded_send(Err("boom".to_string())).unwrap();
        let feed = LiveFeed {
            frames,
            coverage: coverage.clone(),
            io: IoTasks::default(),
        };

        let venue = ScriptedVenue {
            feeds: VecDeque::from([Ok(feed)]),
        };
        let mut events = spawn(venue);

        assert!(matches!(
            events.next().await,
            Some(LiquidationEvent::Connected { coverage: sent, .. }) if sent == coverage
        ));
        assert!(matches!(
            events.next().await,
            Some(LiquidationEvent::Liquidations(liquidations)) if liquidations.len() == 1
        ));
        assert!(matches!(
            events.next().await,
            Some(LiquidationEvent::Disconnected(reason)) if reason == "boom"
        ));
    }
}
