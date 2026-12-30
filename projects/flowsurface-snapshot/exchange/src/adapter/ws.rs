use crate::adapter::tap::{self, WsSessionInfo};
use crate::adapter::{AdapterError, Event, StreamKind};
use crate::proxy::{Proxy, ProxyStream};
use crate::unit::qty::QtyNormalization;
use crate::{Ticker, TickerInfo, Trade, UnixMs, UpdateCoverage, UpdateMeta};

use bytes::Bytes;
use fastwebsockets::{
    FragmentCollectorRead, Frame, OpCode, Payload, WebSocket, WebSocketError, WebSocketWrite,
};
use http_body_util::Empty;
use hyper::{
    Request,
    header::{CONNECTION, UPGRADE},
    upgrade::Upgraded,
};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustc_hash::FxHashMap;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, pki_types::ServerName},
};
use url::Url;

use futures::StreamExt;
#[cfg(not(feature = "unbounded-channel"))]
use futures::channel::mpsc::Sender;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use std::collections::VecDeque;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

const HEARTBEAT_SEND_FAILED_REASON: &str = "Failed to send heartbeat ping";
const HEARTBEAT_PONG_FAILED_REASON: &str = "Failed to reply pong";
const HEARTBEAT_TIMEOUT_REASON: &str = "Heartbeat timeout (no websocket activity)";

const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_DRAIN_PER_TICK: usize = 256;

pub(super) static TLS_CONNECTOR: LazyLock<TlsConnector> = LazyLock::new(|| {
    let root_store = tokio_rustls::rustls::RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    );

    let config = ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();

    TlsConnector::from(Arc::new(config))
});

pub(super) enum AnySender<T> {
    #[cfg(not(feature = "unbounded-channel"))]
    Bounded(Sender<T>),
    Unbounded(UnboundedSender<T>),
}

impl<T> AnySender<T> {
    fn send(&mut self, item: T) -> Result<(), futures::channel::mpsc::TrySendError<T>> {
        match self {
            #[cfg(not(feature = "unbounded-channel"))]
            AnySender::Bounded(tx) => tx.try_send(item),
            AnySender::Unbounded(tx) => tx.unbounded_send(item),
        }
    }
}

enum AnyReceiver<T> {
    #[cfg(not(feature = "unbounded-channel"))]
    Bounded(futures::channel::mpsc::Receiver<T>),
    Unbounded(UnboundedReceiver<T>),
}

impl<T> futures::Stream for AnyReceiver<T> {
    type Item = T;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.get_mut() {
            #[cfg(not(feature = "unbounded-channel"))]
            AnyReceiver::Bounded(rx) => std::pin::Pin::new(rx).poll_next(cx),
            AnyReceiver::Unbounded(rx) => std::pin::Pin::new(rx).poll_next(cx),
        }
    }
}

impl<T> AnyReceiver<T> {
    fn try_recv(&mut self) -> Option<T> {
        match self {
            #[cfg(not(feature = "unbounded-channel"))]
            AnyReceiver::Bounded(rx) => rx.try_recv().ok(),
            AnyReceiver::Unbounded(rx) => rx.try_recv().ok(),
        }
    }
}

fn channel<T>(_capacity: usize) -> (AnySender<T>, AnyReceiver<T>) {
    #[cfg(not(feature = "unbounded-channel"))]
    {
        let (tx, rx) = futures::channel::mpsc::channel(_capacity);
        (AnySender::Bounded(tx), AnyReceiver::Bounded(rx))
    }
    #[cfg(feature = "unbounded-channel")]
    {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        (AnySender::Unbounded(tx), AnyReceiver::Unbounded(rx))
    }
}

pub(super) struct ChannelStream<T> {
    receiver: AnyReceiver<T>,
    task: tokio::task::JoinHandle<()>,
}

impl<T> futures::Stream for ChannelStream<T> {
    type Item = T;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.get_mut().receiver).poll_next(cx)
    }
}

impl<T> Drop for ChannelStream<T> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Debug)]
pub(super) struct WsSession {
    streams: Arc<[StreamKind]>,
}

/// How often [`on_tick`](WsAdapter::on_tick) fires. Also serves as the time-bucket
/// granularity for trade aggregation — trades within one interval are collapsed
/// into a single [`Event::TradesReceived`].
const ADAPTER_TICK_INTERVAL: Duration = Duration::from_micros(33_333);

pub(super) trait WsAdapter {
    /// Selects the transport heartbeat policy for this adapter.
    ///
    /// The session reads this policy after each successful connection. The
    /// policy owns all venue-specific timing and wire-format decisions, while
    /// the shared transport handles frame activity and control replies.
    fn heartbeat_policy(&self) -> HeartbeatPolicy;

    /// Connects to the WebSocket and returns a transport for it.
    /// This will be retried indefinitely until it succeeds, with an exponential backoff
    /// between attempts (base ~500ms, doubling, capped at 30s, with jitter).
    fn connect(&mut self) -> impl std::future::Future<Output = Result<WsTransport, String>> + Send;

    /// Tick interval controlling how often [`on_tick`](WsAdapter::on_tick) is called
    /// and the time-bucket granularity for trade aggregation.
    fn tick_interval(&self) -> Duration {
        ADAPTER_TICK_INTERVAL
    }

    /// Called when a connection is established.
    /// This is called on every successful connection, including after reconnects.
    fn on_connected(&mut self) -> impl std::future::Future<Output = Vec<Event>> + Send;

    /// Called periodically while connected, at the cadence returned by
    /// [`tick_interval`].
    ///
    /// This is where **trade adapters** flush their [`TradeBuffer`] — trades are
    /// batched across one tick interval and emerge as a single
    /// [`Event::TradesReceived`]. Non-trade adapters leave this as the default
    /// no-op because they push events directly in [`on_text`](Self::on_text).
    fn on_tick(&mut self) -> impl std::future::Future<Output = Vec<Event>> + Send {
        async { Vec::new() }
    }

    /// Reads an exchange's refusal of a subscription from a text message.
    ///
    /// A refused subscription delivers no data, so the session reports it as a
    /// disconnect and retries with backoff instead of waiting in silence.
    fn subscription_error(&self, _payload: &[u8]) -> Option<String> {
        None
    }

    /// Whether one bad stream makes the exchange refuse the whole request.
    /// Otherwise a refusal in a session with several streams is only logged,
    /// so it cannot stop the streams that do work.
    fn refusal_covers_all_streams(&self) -> bool {
        false
    }

    /// Called when a text message is received.
    ///
    /// Adapters parse incoming data and return resulting `Event`s.
    /// The session loop sends them to the output channel.
    /// If the output channel is full, events are silently dropped
    ///
    /// **Flush model**: non-trade adapters return events here directly.
    /// Trade adapters only buffer into [`TradeBuffer`] here and return
    /// events later in [`on_tick`](Self::on_tick).
    fn on_text(
        &mut self,
        payload: &[u8],
    ) -> impl std::future::Future<Output = Result<Vec<Event>, String>> + Send;

    /// Called when the connection is closed or a fatal error occurs.
    fn on_disconnected(
        &mut self,
        reason: &str,
    ) -> impl std::future::Future<Output = Vec<Event>> + Send;
}

impl WsSession {
    pub(super) fn new(streams: Arc<[StreamKind]>) -> Self {
        Self { streams }
    }

    pub(super) fn run<A: WsAdapter + Send + 'static>(self, mut adapter: A) -> ChannelStream<Event> {
        let (mut event_tx, event_rx) = channel(512);

        let streams = Arc::clone(&self.streams);

        let task = tokio::spawn(async move {
            if streams.is_empty() {
                let _ = event_tx.send(Event::Disconnected(
                    streams,
                    "Empty stream payload".to_string(),
                ));
                return;
            }

            let stream_count = streams.len();
            let mut backoff = ReconnectBackoff::new();

            loop {
                let transport = match adapter.connect().await {
                    Ok(t) => t,
                    Err(reason) => {
                        let _ = event_tx.send(Event::Disconnected(Arc::clone(&streams), reason));
                        tokio::time::sleep(backoff.delay()).await;
                        backoff.record_failure();
                        continue;
                    }
                };

                let heartbeat_policy = adapter.heartbeat_policy();

                let (frame_tx, mut frame_rx) = {
                    let (tx, rx) = futures::channel::mpsc::unbounded();
                    (AnySender::Unbounded(tx), AnyReceiver::Unbounded(rx))
                };
                let session = WsSessionInfo::new(transport.host.as_str(), Arc::clone(&streams));
                let io_handle =
                    tokio::spawn(transport.read_frame(session, heartbeat_policy, frame_tx));

                for event in adapter.on_connected().await {
                    let _ = event_tx.send(event);
                }
                let _ = event_tx.send(Event::Connected(Arc::clone(&streams)));

                let tick_interval = adapter.tick_interval();
                let tick_sleep = tokio::time::sleep(tick_interval);
                tokio::pin!(tick_sleep);

                let disconnect_reason = loop {
                    tokio::select! {
                        biased;
                        frame = frame_rx.next() => {
                            let mut disconnect_reason: Option<String> = None;

                            match frame {
                                Some(Ok(payload)) => {
                                    if !payload.is_empty() {
                                        match handle_text(&mut adapter, &payload, stream_count).await {
                                            Ok(events) => {
                                                // Only delivered data proves that the
                                                // subscription works; acknowledgements
                                                // must not reset the backoff.
                                                if !events.is_empty() {
                                                    backoff.record_success();
                                                }
                                                for event in events {
                                                    let _ = event_tx.send(event);
                                                }
                                            }
                                            Err(reason) => {
                                                disconnect_reason = Some(reason);
                                            }
                                        }
                                    }

                                    if disconnect_reason.is_none() {
                                       let mut drained = 0;
                                        while drained < MAX_DRAIN_PER_TICK {
                                            let Some(drain) = frame_rx.try_recv() else { break };
                                            drained += 1;
                                            match drain {
                                                Ok(payload) => {
                                                    match handle_text(&mut adapter, &payload, stream_count).await {
                                                        Ok(events) => {
                                                            for event in events {
                                                                let _ = event_tx.send(event);
                                                            }
                                                        }
                                                        Err(reason) => {
                                                            disconnect_reason = Some(reason);
                                                            break;
                                                        }
                                                    }
                                                }
                                                Err(reason) => {
                                                    disconnect_reason = Some(reason);
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                                Some(Err(reason)) => {
                                    disconnect_reason = Some(reason);
                                }
                                None => {
                                    disconnect_reason = Some(
                                        "I/O task exited".to_string(),
                                    );
                                }
                            }

                            if let Some(reason) = disconnect_reason {
                                break Some(reason);
                            }
                        }
                        _ = &mut tick_sleep => {
                            let events = adapter.on_tick().await;
                            if !events.is_empty() {
                                backoff.record_success();
                            }
                            for event in events {
                                let _ = event_tx.send(event);
                            }
                            tick_sleep
                                .as_mut()
                                .reset(tokio::time::Instant::now() + tick_interval);
                        }
                    }
                };

                if io_handle.is_finished() {
                    if let Err(e) = io_handle.await {
                        log::error!("WebSocket I/O task panicked (reconnecting): {e}");
                    }
                } else {
                    io_handle.abort();
                }

                if let Some(reason) = disconnect_reason {
                    for event in adapter.on_disconnected(&reason).await {
                        let _ = event_tx.send(event);
                    }
                    let _ = event_tx.send(Event::Disconnected(Arc::clone(&streams), reason));
                }

                tokio::time::sleep(backoff.delay()).await;
                backoff.record_failure();
            }
        });

        ChannelStream {
            receiver: event_rx,
            task,
        }
    }
}

async fn handle_text<A: WsAdapter>(
    adapter: &mut A,
    payload: &[u8],
    stream_count: usize,
) -> Result<Vec<Event>, String> {
    if let Some(reason) = adapter.subscription_error(payload) {
        if stream_count <= 1 || adapter.refusal_covers_all_streams() {
            return Err(format!("Subscription refused: {reason}"));
        }
        log::error!("Subscription refused for one of {stream_count} streams: {reason}");
        return Ok(Vec::new());
    }
    adapter.on_text(payload).await
}

/// Control replies are short, so market data skips the JSON parse.
const MAX_CONTROL_MESSAGE_LEN: usize = 1024;

/// Parses a short control message, such as a subscription reply.
pub(super) fn control_message(payload: &[u8]) -> Option<serde_json::Value> {
    (payload.len() <= MAX_CONTROL_MESSAGE_LEN)
        .then(|| serde_json::from_slice(payload).ok())
        .flatten()
}

/// Wire representation for an outbound heartbeat payload.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PingPayload {
    /// An application-level text message.
    Text(&'static [u8]),
    /// A WebSocket control Ping frame.
    OpCode(&'static [u8]),
}

/// Transport-level keepalive strategy for a WebSocket adapter.
///
/// Activity is recorded for every complete inbound frame, including control
/// frames. The policy determines when the connection sends a heartbeat and
/// when a lack of inbound activity is treated as a dead connection.
#[derive(Clone, Copy, Debug)]
pub(super) enum HeartbeatPolicy {
    /// Send an application or control ping at a fixed cadence.
    ///
    /// The next ping is scheduled after the previous write succeeds. The
    /// connection is closed when no complete inbound frame arrives within
    /// `silence_timeout`.
    PeriodicClientPing {
        ping: PingPayload,
        every: Duration,
        silence_timeout: Duration,
    },
    /// Send one application-level ping after inbound traffic has been idle.
    ///
    /// A complete inbound frame returns the policy to idle monitoring. After
    /// a ping is written, the connection waits `response_timeout` for any
    /// complete inbound frame before closing.
    PingAfterIdle {
        ping: PingPayload,
        idle_for: Duration,
        response_timeout: Duration,
    },
    /// Rely on protocol-level pings sent by the server.
    ///
    /// The transport still replies to incoming WebSocket Ping frames, but it
    /// never sends a proactive heartbeat.
    ServerDriven { silence_timeout: Duration },
}

impl HeartbeatPolicy {
    /// Creates a [`PeriodicClientPing`](HeartbeatPolicy::PeriodicClientPing) policy
    /// that sends an application-level text ping.
    pub(super) const fn periodic_text(
        payload: &'static [u8],
        every: Duration,
        silence_timeout: Duration,
    ) -> Self {
        Self::PeriodicClientPing {
            ping: PingPayload::Text(payload),
            every,
            silence_timeout,
        }
    }

    /// Creates a [`PeriodicClientPing`](HeartbeatPolicy::PeriodicClientPing) policy
    /// that sends a WebSocket control Ping frame.
    #[allow(dead_code)]
    pub(crate) const fn periodic_opcode(
        payload: &'static [u8],
        every: Duration,
        silence_timeout: Duration,
    ) -> Self {
        Self::PeriodicClientPing {
            ping: PingPayload::OpCode(payload),
            every,
            silence_timeout,
        }
    }

    /// Creates a [`PingAfterIdle`](HeartbeatPolicy::PingAfterIdle) policy
    /// that sends an application-level text ping.
    pub(super) const fn ping_after_idle_text(
        payload: &'static [u8],
        idle_for: Duration,
        response_timeout: Duration,
    ) -> Self {
        Self::PingAfterIdle {
            ping: PingPayload::Text(payload),
            idle_for,
            response_timeout,
        }
    }

    /// Creates a [`ServerDriven`](HeartbeatPolicy::ServerDriven) policy
    /// that only observes server-driven activity.
    pub(super) const fn server_driven(silence_timeout: Duration) -> Self {
        Self::ServerDriven { silence_timeout }
    }
}

enum HeartbeatState {
    Periodic { next_ping: Instant },
    IdleMonitoring,
    IdleAwaitingResponse { deadline: Instant },
    ServerDriven,
}

enum HeartbeatAction {
    SendPing(PingPayload),
    Timeout,
    Wait,
}

struct WsHeartbeat {
    policy: HeartbeatPolicy,
    last_activity: Instant,
    state: HeartbeatState,
}

impl WsHeartbeat {
    fn new(policy: HeartbeatPolicy, now: Instant) -> Self {
        let state = match policy {
            HeartbeatPolicy::PeriodicClientPing { every, .. } => HeartbeatState::Periodic {
                next_ping: now + every,
            },
            HeartbeatPolicy::PingAfterIdle { .. } => HeartbeatState::IdleMonitoring,
            HeartbeatPolicy::ServerDriven { .. } => HeartbeatState::ServerDriven,
        };

        Self {
            policy,
            last_activity: now,
            state,
        }
    }

    fn next_deadline(&self) -> Instant {
        match (self.policy, &self.state) {
            (
                HeartbeatPolicy::PeriodicClientPing {
                    silence_timeout, ..
                },
                HeartbeatState::Periodic { next_ping },
            ) => (self.last_activity + silence_timeout).min(*next_ping),
            (HeartbeatPolicy::PingAfterIdle { idle_for, .. }, HeartbeatState::IdleMonitoring) => {
                self.last_activity + idle_for
            }
            (
                HeartbeatPolicy::PingAfterIdle { .. },
                HeartbeatState::IdleAwaitingResponse { deadline },
            ) => *deadline,
            (HeartbeatPolicy::ServerDriven { silence_timeout }, HeartbeatState::ServerDriven) => {
                self.last_activity + silence_timeout
            }
            (
                HeartbeatPolicy::PeriodicClientPing {
                    silence_timeout, ..
                },
                _,
            ) => self.last_activity + silence_timeout,
            (HeartbeatPolicy::PingAfterIdle { idle_for, .. }, _) => self.last_activity + idle_for,
            (HeartbeatPolicy::ServerDriven { silence_timeout }, _) => {
                self.last_activity + silence_timeout
            }
        }
    }

    fn deadline_action(&self, now: Instant) -> HeartbeatAction {
        match (self.policy, &self.state) {
            (
                HeartbeatPolicy::PeriodicClientPing {
                    ping,
                    silence_timeout,
                    ..
                },
                HeartbeatState::Periodic { next_ping },
            ) => {
                if now >= self.last_activity + silence_timeout {
                    HeartbeatAction::Timeout
                } else if now >= *next_ping {
                    HeartbeatAction::SendPing(ping)
                } else {
                    HeartbeatAction::Wait
                }
            }
            (
                HeartbeatPolicy::PingAfterIdle { ping, idle_for, .. },
                HeartbeatState::IdleMonitoring,
            ) => {
                if now >= self.last_activity + idle_for {
                    HeartbeatAction::SendPing(ping)
                } else {
                    HeartbeatAction::Wait
                }
            }
            (
                HeartbeatPolicy::PingAfterIdle { .. },
                HeartbeatState::IdleAwaitingResponse { deadline },
            ) => {
                if now >= *deadline {
                    HeartbeatAction::Timeout
                } else {
                    HeartbeatAction::Wait
                }
            }
            (HeartbeatPolicy::ServerDriven { silence_timeout }, HeartbeatState::ServerDriven) => {
                if now >= self.last_activity + silence_timeout {
                    HeartbeatAction::Timeout
                } else {
                    HeartbeatAction::Wait
                }
            }
            _ => HeartbeatAction::Wait,
        }
    }

    fn mark_activity(&mut self, now: Instant) {
        self.last_activity = now;
        if matches!(self.state, HeartbeatState::IdleAwaitingResponse { .. }) {
            self.state = HeartbeatState::IdleMonitoring;
        }
    }

    fn record_ping_sent(&mut self, now: Instant) {
        match (self.policy, &self.state) {
            (
                HeartbeatPolicy::PeriodicClientPing { every, .. },
                HeartbeatState::Periodic { .. },
            ) => {
                self.state = HeartbeatState::Periodic {
                    next_ping: now + every,
                };
            }
            (
                HeartbeatPolicy::PingAfterIdle {
                    response_timeout, ..
                },
                HeartbeatState::IdleMonitoring,
            ) => {
                self.state = HeartbeatState::IdleAwaitingResponse {
                    deadline: now + response_timeout,
                };
            }
            _ => {}
        }
    }
}

struct WsConnection<R, W> {
    reader: FragmentCollectorRead<R>,
    writer: WebSocketWrite<W>,
    heartbeat: WsHeartbeat,
    frame_tx: AnySender<Result<Vec<u8>, String>>,
    session: Arc<WsSessionInfo>,
}

impl<R, W> WsConnection<R, W>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    fn new(
        reader: FragmentCollectorRead<R>,
        writer: WebSocketWrite<W>,
        heartbeat_policy: HeartbeatPolicy,
        frame_tx: AnySender<Result<Vec<u8>, String>>,
        session: Arc<WsSessionInfo>,
    ) -> Self {
        Self {
            session,
            reader,
            writer,
            heartbeat: WsHeartbeat::new(heartbeat_policy, Instant::now()),
            frame_tx,
        }
    }

    async fn run(self) {
        let Self {
            mut reader,
            mut writer,
            mut heartbeat,
            mut frame_tx,
            session,
        } = self;

        loop {
            let mut no_control_send =
                |_frame: Frame<'_>| std::future::ready(Ok::<(), std::io::Error>(()));
            let mut read_future = Box::pin(reader.read_frame(&mut no_control_send));

            let outcome = loop {
                let deadline = heartbeat.next_deadline();

                tokio::select! {
                    biased;
                    result = &mut read_future => break Ok(result),
                    _ = tokio::time::sleep_until(deadline) => {
                        if let Err(reason) = apply_heartbeat_action(&mut heartbeat, &mut writer).await {
                            break Err(reason);
                        }
                    }
                }
            };

            drop(read_future);

            let message = match outcome {
                Ok(Ok(message)) => message,
                Ok(Err(error)) => {
                    let _ = frame_tx.send(Err(format!("Error reading frame: {error}")));
                    break;
                }
                Err(reason) => {
                    let _ = frame_tx.send(Err(reason.to_string()));
                    break;
                }
            };

            heartbeat.mark_activity(Instant::now());

            let keep_connection = match message.opcode {
                OpCode::Text => {
                    tap::offer(&session, &message.payload);
                    let payload = Vec::from(&message.payload[..]);
                    frame_tx.send(Ok(payload)).is_ok()
                }
                OpCode::Ping => {
                    let payload = Vec::from(message.payload);
                    if writer
                        .write_frame(Frame::pong(Payload::Owned(payload)))
                        .await
                        .is_err()
                    {
                        let _ = frame_tx.send(Err(HEARTBEAT_PONG_FAILED_REASON.into()));
                        false
                    } else {
                        frame_tx.send(Ok(Vec::new())).is_ok()
                    }
                }
                OpCode::Close => {
                    let payload = Vec::from(message.payload);
                    let close_reason = format_close_frame_reason(&payload);
                    let _ = writer
                        .write_frame(Frame::close_raw(Payload::Owned(payload)))
                        .await;
                    let _ = frame_tx.send(Err(close_reason));
                    false
                }
                _ => true,
            };

            if !keep_connection {
                break;
            }

            if let Err(reason) = apply_heartbeat_action(&mut heartbeat, &mut writer).await {
                let _ = frame_tx.send(Err(reason.to_string()));
                break;
            }
        }
    }
}

async fn apply_heartbeat_action<W>(
    heartbeat: &mut WsHeartbeat,
    writer: &mut WebSocketWrite<W>,
) -> Result<(), &'static str>
where
    W: AsyncWrite + Unpin,
{
    match heartbeat.deadline_action(Instant::now()) {
        HeartbeatAction::SendPing(ping) => {
            write_heartbeat_ping(writer, ping)
                .await
                .map_err(|_| HEARTBEAT_SEND_FAILED_REASON)?;
            heartbeat.record_ping_sent(Instant::now());
            Ok(())
        }
        HeartbeatAction::Timeout => Err(HEARTBEAT_TIMEOUT_REASON),
        HeartbeatAction::Wait => Ok(()),
    }
}

async fn write_heartbeat_ping<W>(
    writer: &mut WebSocketWrite<W>,
    ping_payload: PingPayload,
) -> Result<(), WebSocketError>
where
    W: AsyncWrite + Unpin,
{
    let frame = match ping_payload {
        PingPayload::Text(payload) => Frame::text(Payload::Borrowed(payload)),
        PingPayload::OpCode(payload) => {
            Frame::new(true, OpCode::Ping, None, Payload::Borrowed(payload))
        }
    };

    writer.write_frame(frame).await
}

fn format_close_frame_reason(payload: &[u8]) -> String {
    const MAX_CLOSE_REASON_CHARS: usize = 512;
    match payload {
        [] => "Connection closed by peer: no status code or reason".to_string(),
        [_] => "Connection closed by peer: invalid close payload (one byte)".to_string(),
        [code_high, code_low, reason @ ..] => {
            let code = u16::from_be_bytes([*code_high, *code_low]);
            let close_code = fastwebsockets::CloseCode::from(code);
            let reason = match std::str::from_utf8(reason) {
                Ok("") => "no reason".to_string(),
                Ok(reason) => {
                    let mut chars = reason.chars();
                    let preview: String = chars.by_ref().take(MAX_CLOSE_REASON_CHARS).collect();
                    let suffix = if chars.next().is_some() {
                        " (truncated)"
                    } else {
                        ""
                    };
                    format!("reason={preview:?}{suffix}")
                }
                Err(_) => format!("reason=<invalid UTF-8, {} bytes>", reason.len()),
            };

            format!("Connection closed by peer: code={code} ({close_code:?}), {reason}")
        }
    }
}

pub(super) struct WsTransport {
    socket: WebSocket<TokioIo<Upgraded>>,
    pub(super) host: String,
}

impl WsTransport {
    /// Reads frames, handles heartbeat and Ping/Pong at transport level,
    /// forwards text frames to the processor task.
    pub(super) async fn read_frame(
        self,
        session: Arc<WsSessionInfo>,
        heartbeat_policy: HeartbeatPolicy,
        frame_tx: AnySender<Result<Vec<u8>, String>>,
    ) {
        let (mut reader, writer) = self.socket.split(tokio::io::split);
        reader.set_auto_pong(false);
        reader.set_auto_close(false);

        let reader = FragmentCollectorRead::new(reader);
        WsConnection::new(reader, writer, heartbeat_policy, frame_tx, session)
            .run()
            .await;
    }

    pub(super) async fn write_frame(&mut self, frame: Frame<'_>) -> Result<(), WebSocketError> {
        self.socket.write_frame(frame).await
    }

    pub(super) async fn establish(
        domain: &str,
        url: &str,
        proxy_cfg: Option<&Proxy>,
    ) -> Result<Self, AdapterError> {
        let parsed = Url::parse(url).map_err(|e| AdapterError::InvalidRequest(e.to_string()))?;

        let url_host = parsed.host_str().ok_or_else(|| {
            AdapterError::InvalidRequest("Missing host in websocket URL".to_string())
        })?;

        if !url_host.eq_ignore_ascii_case(domain) {
            return Err(AdapterError::InvalidRequest(format!(
                "WebSocket URL host mismatch: url_host={url_host}, domain_arg={domain}"
            )));
        }

        let target_port = parsed.port_or_known_default().ok_or_else(|| {
            AdapterError::InvalidRequest("Missing port for websocket URL".to_string())
        })?;

        let tcp_stream = ProxyStream::connect_tcp(domain, target_port, proxy_cfg).await?;

        match parsed.scheme() {
            "wss" => {
                let tls_stream = tokio::time::timeout(
                    TLS_HANDSHAKE_TIMEOUT,
                    Self::upgrade_to_tls(tcp_stream, domain),
                )
                .await
                .map_err(|_| {
                    AdapterError::WebsocketError("TLS handshake to target timed out".to_string())
                })??;

                tokio::time::timeout(
                    WS_HANDSHAKE_TIMEOUT,
                    Self::handshake_tls(tls_stream, domain, &parsed),
                )
                .await
                .map_err(|_| {
                    AdapterError::WebsocketError("WebSocket handshake timed out".to_string())
                })?
            }
            "ws" => tokio::time::timeout(
                WS_HANDSHAKE_TIMEOUT,
                Self::handshake_tcp(tcp_stream, domain, &parsed),
            )
            .await
            .map_err(|_| {
                AdapterError::WebsocketError("WebSocket handshake timed out".to_string())
            })?,
            _ => Err(AdapterError::InvalidRequest(
                "Invalid scheme for websocket URL".to_string(),
            )),
        }
    }

    async fn upgrade_to_tls(
        stream: ProxyStream,
        domain: &str,
    ) -> Result<Box<tokio_rustls::client::TlsStream<ProxyStream>>, AdapterError> {
        let server_name = ServerName::try_from(domain.to_owned())
            .map_err(|_| AdapterError::ParseError("invalid dnsname".to_string()))?;

        let tls_stream = TLS_CONNECTOR
            .connect(server_name, stream)
            .await
            .map_err(|e| AdapterError::WebsocketError(e.to_string()))?;

        Ok(Box::new(tls_stream))
    }

    async fn handshake_tcp(
        stream: ProxyStream,
        domain: &str,
        parsed: &Url,
    ) -> Result<Self, AdapterError> {
        let req = Self::build_ws_request(domain, parsed)?;
        let exec = TokioExecutor::new();
        let (ws, _http_resp) = fastwebsockets::handshake::client(&exec, req, stream)
            .await
            .map_err(|e| AdapterError::WebsocketError(e.to_string()))?;
        Ok(Self {
            socket: ws,
            host: domain.to_string(),
        })
    }

    async fn handshake_tls(
        tls: Box<tokio_rustls::client::TlsStream<ProxyStream>>,
        domain: &str,
        parsed: &Url,
    ) -> Result<Self, AdapterError> {
        let req = Self::build_ws_request(domain, parsed)?;
        let exec = TokioExecutor::new();
        let (ws, _http_resp) = fastwebsockets::handshake::client(&exec, req, tls)
            .await
            .map_err(|e| AdapterError::WebsocketError(e.to_string()))?;
        Ok(Self {
            socket: ws,
            host: domain.to_string(),
        })
    }

    fn build_ws_request(domain: &str, parsed: &Url) -> Result<Request<Empty<Bytes>>, AdapterError> {
        let mut path_and_query = parsed.path().to_string();
        if let Some(q) = parsed.query() {
            path_and_query.push('?');
            path_and_query.push_str(q);
        }
        if path_and_query.is_empty() {
            path_and_query.push('/');
        }

        let host_header = match parsed.port() {
            Some(explicit_port) => {
                let default_port = parsed.port_or_known_default().unwrap_or(explicit_port);
                if explicit_port != default_port {
                    format!("{domain}:{explicit_port}")
                } else {
                    domain.to_string()
                }
            }
            None => domain.to_string(),
        };

        Request::builder()
            .method("GET")
            .uri(path_and_query)
            .header("Host", host_header)
            .header(UPGRADE, "websocket")
            .header(CONNECTION, "upgrade")
            .header(
                "Sec-WebSocket-Key",
                fastwebsockets::handshake::generate_key(),
            )
            .header("Sec-WebSocket-Version", "13")
            .body(Empty::<Bytes>::new())
            .map_err(|e| AdapterError::WebsocketError(e.to_string()))
    }
}

/// Exponential backoff for WebSocket reconnection attempts.
///
/// Delay doubles on each failure, resets to the initial 500ms on success.
/// Capped at 30s with ±25% multiplicative jitter to spread reconnections
/// across streams when multiple disconnect at once.
pub(super) struct ReconnectBackoff {
    current: Duration,
}

impl ReconnectBackoff {
    const INITIAL: Duration = Duration::from_millis(500);
    const MAX: Duration = Duration::from_secs(30);
    const JITTER: f32 = 0.25;

    pub(super) fn new() -> Self {
        Self {
            current: Self::INITIAL,
        }
    }

    /// Returns the delay before the next reconnect attempt, with ±jitter applied.
    pub(super) fn delay(&self) -> Duration {
        let factor = 1.0 + (rand::random::<f32>() * 2.0 - 1.0) * Self::JITTER;
        let secs = self.current.as_secs_f32() * factor;
        Duration::from_secs_f32(secs.max(0.0)).min(Self::MAX)
    }

    /// Doubles the delay (capped) after a failed attempt.
    pub(super) fn record_failure(&mut self) {
        self.current = (self.current.mul_f32(2.0)).min(Self::MAX);
    }

    /// Resets the delay to the initial value after genuine success
    /// (real market-data events were produced by the connection).
    pub(super) fn record_success(&mut self) {
        self.current = Self::INITIAL;
    }
}

/// Sequence numbers of the trades buffered since the last flush.
struct PendingSeq {
    source: u64,
    prev: Option<u64>,
    /// Trades skipped since the last flush that have not arrived yet.
    missing: u64,
}

pub(super) struct TradeBuffer {
    buffer_map: FxHashMap<Ticker, Vec<Trade>>,
    ticker_info_map: FxHashMap<Ticker, (TickerInfo, QtyNormalization)>,
    pending_seq: FxHashMap<Ticker, PendingSeq>,
    last_seq: FxHashMap<Ticker, u64>,
    /// Skipped sequence ranges (inclusive), oldest first.
    skipped: FxHashMap<Ticker, VecDeque<(u64, u64)>>,
    /// Tickers with forgotten missing sequences; recovery can no longer be verified.
    forgotten_gaps: FxHashMap<Ticker, ()>,
}

impl TradeBuffer {
    const MAX_SKIPPED_RANGES: usize = 64;

    pub(super) fn new(ticker_info_map: FxHashMap<Ticker, (TickerInfo, QtyNormalization)>) -> Self {
        Self {
            buffer_map: FxHashMap::default(),
            ticker_info_map,
            pending_seq: FxHashMap::default(),
            last_seq: FxHashMap::default(),
            skipped: FxHashMap::default(),
            forgotten_gaps: FxHashMap::default(),
        }
    }

    pub(super) fn ticker_info(&self, ticker: &Ticker) -> Option<&(TickerInfo, QtyNormalization)> {
        self.ticker_info_map.get(ticker)
    }

    pub(super) fn push(&mut self, ticker: Ticker, trade: Trade) {
        self.push_with_seq(ticker, trade, None);
    }

    /// Buffers a trade. A trade whose sequence was already seen is a repeated
    /// delivery and is dropped, so it cannot count twice in volume or delta. A
    /// late trade that fills a skipped sequence is kept, in time order.
    pub(super) fn push_with_seq(&mut self, ticker: Ticker, trade: Trade, seq: Option<u64>) {
        let last = self.last_seq.get(&ticker).copied();
        if let (Some(seq), Some(last)) = (seq, last)
            && seq <= last
        {
            if self.take_skipped(ticker, seq) {
                let trades = self.buffer_map.entry(ticker).or_default();
                let at = trades.partition_point(|buffered| buffered.time <= trade.time);
                trades.insert(at, trade);
            }
            return;
        }

        self.buffer_map.entry(ticker).or_default().push(trade);
        let Some(seq) = seq else {
            return;
        };

        let pending = self.pending_seq.entry(ticker).or_insert(PendingSeq {
            source: seq,
            prev: last,
            missing: 0,
        });
        pending.source = seq;
        if let Some(last) = last
            && seq - last > 1
        {
            pending.missing += seq - last - 1;
            let skipped = self.skipped.entry(ticker).or_default();
            skipped.push_back((last + 1, seq - 1));
            if Self::trim_skipped(skipped) {
                self.forgotten_gaps.insert(ticker, ());
            }
        }
        self.last_seq.insert(ticker, seq);
    }

    /// Removes `seq` from the skipped sequences. Returns whether it was one.
    fn take_skipped(&mut self, ticker: Ticker, seq: u64) -> bool {
        let Some(skipped) = self.skipped.get_mut(&ticker) else {
            return false;
        };
        let Some(index) = skipped
            .iter()
            .position(|&(first, last)| (first..=last).contains(&seq))
        else {
            return false;
        };
        let Some((first, last)) = skipped.remove(index) else {
            return false;
        };
        if seq < last {
            skipped.insert(index, (seq + 1, last));
        }
        if first < seq {
            skipped.insert(index, (first, seq - 1));
        }

        if Self::trim_skipped(skipped) {
            self.forgotten_gaps.insert(ticker, ());
        }

        // A gap from before the last flush was already reported.
        if let Some(pending) = self.pending_seq.get_mut(&ticker)
            && pending.prev.is_none_or(|prev| seq > prev)
        {
            pending.missing = pending.missing.saturating_sub(1);
        }
        true
    }

    /// Forget the smallest range first to preserve as many late trades as possible.
    fn trim_skipped(skipped: &mut VecDeque<(u64, u64)>) -> bool {
        let mut forgotten = false;
        while skipped.len() > Self::MAX_SKIPPED_RANGES {
            let index = skipped
                .iter()
                .enumerate()
                .min_by_key(|&(_, &(first, last))| last - first)
                .map(|(index, _)| index)
                .unwrap();
            skipped.remove(index);
            forgotten = true;
        }
        forgotten
    }

    /// Drain all buffered trades, clearing internal buffers.
    ///
    /// Each ticker's trades are collapsed into a single [`Event::TradesReceived`]
    /// keyed by the most recent trade's time rounded down to the nearest
    /// [`ADAPTER_TICK_INTERVAL`] bucket.
    pub(super) fn flush(&mut self) -> Vec<Event> {
        let interval_ms = ADAPTER_TICK_INTERVAL.as_millis() as u64;
        let arrival_time = UnixMs::now();
        let mut events = Vec::new();

        for (ticker, trades_buffer) in self.buffer_map.iter_mut() {
            if trades_buffer.is_empty() {
                continue;
            }

            let max_trade_t = trades_buffer
                .iter()
                .map(|t| t.time)
                .max()
                .unwrap_or(UnixMs::ZERO);
            let bucket_update_t = UnixMs::new((max_trade_t.as_u64() / interval_ms) * interval_ms);
            let pending = self.pending_seq.remove(ticker);
            let source_seq = pending.as_ref().map(|pending| pending.source);
            let prev_seq = pending.as_ref().and_then(|pending| pending.prev);
            let coverage = if pending.is_some_and(|pending| pending.missing > 0)
                || self
                    .skipped
                    .get(ticker)
                    .is_some_and(|ranges| !ranges.is_empty())
                || self.forgotten_gaps.contains_key(ticker)
            {
                UpdateCoverage::Gapped
            } else {
                UpdateCoverage::Complete
            };

            if let Some((ticker_info, _)) = self.ticker_info_map.get(ticker) {
                let meta = UpdateMeta::new(
                    1,
                    *ticker_info,
                    max_trade_t,
                    arrival_time,
                    source_seq,
                    prev_seq,
                    coverage,
                );
                events.push(Event::TradesReceived(
                    StreamKind::Trades {
                        ticker_info: *ticker_info,
                    },
                    bucket_update_t,
                    std::mem::take(trades_buffer).into_boxed_slice(),
                    meta,
                ));
            }
        }

        events
    }
}

#[cfg(test)]
mod trade_buffer_tests {
    use super::*;
    use crate::{
        adapter::Exchange,
        unit::{Price, Qty, RawQtyUnit},
    };

    fn ticker() -> Ticker {
        Ticker::new("BTCUSDT", Exchange::BinanceLinear)
    }

    fn buffer() -> TradeBuffer {
        let info = TickerInfo::new(ticker(), 0.1, 0.001, None);
        let mut map = FxHashMap::default();
        map.insert(
            ticker(),
            (
                info,
                QtyNormalization::with_raw_qty_unit(false, info, RawQtyUnit::Base),
            ),
        );
        TradeBuffer::new(map)
    }

    /// Pushes trades whose time equals their sequence.
    fn push(buffer: &mut TradeBuffer, seqs: &[u64]) {
        for &seq in seqs {
            let trade = Trade::native(
                UnixMs::new(seq),
                false,
                Price::from_f64(100.0),
                Qty::from_f64(1.0),
            );
            buffer.push_with_seq(ticker(), trade, Some(seq));
        }
    }

    /// The flushed trade times and the metadata that came with them.
    fn flush(buffer: &mut TradeBuffer) -> (Vec<u64>, UpdateMeta) {
        let mut events = buffer.flush();
        assert_eq!(events.len(), 1);
        let Event::TradesReceived(_, _, trades, meta) = events.remove(0) else {
            panic!("expected trades");
        };
        (trades.iter().map(|t| t.time.as_u64()).collect(), meta)
    }

    #[test]
    fn repeated_trades_are_buffered_once() {
        let mut buffer = buffer();
        push(&mut buffer, &[5, 6, 6, 5, 7]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, [5, 6, 7]);
        assert_eq!(meta.coverage, UpdateCoverage::Complete);
    }

    #[test]
    fn late_trades_before_the_flush_close_the_gap() {
        let mut buffer = buffer();
        push(&mut buffer, &[5, 9, 7, 7, 6, 8, 8]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, [5, 6, 7, 8, 9]);
        assert_eq!(meta.coverage, UpdateCoverage::Complete);
        assert_eq!(meta.source_sequence, Some(9));
    }

    #[test]
    fn a_gap_that_is_only_partly_filled_stays_gapped() {
        let mut buffer = buffer();
        push(&mut buffer, &[5, 8, 7]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, [5, 7, 8]);
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn a_late_trade_after_the_flush_is_kept_once_and_leaves_the_chain_alone() {
        let mut buffer = buffer();
        push(&mut buffer, &[5, 7]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Gapped);

        push(&mut buffer, &[6, 6]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, [6]);
        assert_eq!(meta.source_sequence, None);

        push(&mut buffer, &[8]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, [8]);
        assert_eq!(meta.coverage, UpdateCoverage::Complete);
        assert_eq!(meta.prev_source_sequence, Some(7));
    }

    #[test]
    fn an_old_late_trade_does_not_hide_a_new_gap() {
        let mut buffer = buffer();
        push(&mut buffer, &[5, 7]);
        flush(&mut buffer);
        push(&mut buffer, &[9, 6]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, [6, 9]);
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn remembered_gaps_are_bounded() {
        let mut buffer = buffer();
        let seqs: Vec<u64> = (0..200).map(|n| n * 2 + 1).collect();
        push(&mut buffer, &seqs);
        assert_eq!(
            buffer.skipped[&ticker()].len(),
            TradeBuffer::MAX_SKIPPED_RANGES
        );
        push(&mut buffer, &[2]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, seqs);
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn repeated_interior_splits_are_bounded_and_eviction_stays_gapped() {
        let mut buffer = buffer();
        push(&mut buffer, &[1, 1000]);
        // Repeatedly split the remaining right-hand range, including after
        // the limit is reached, without creating another forward gap.
        let fills: Vec<u64> = (1..=100).map(|n| n * 2 + 1).collect();
        for &seq in &fills {
            push(&mut buffer, &[seq, seq]);
            assert!(buffer.skipped[&ticker()].len() <= TradeBuffer::MAX_SKIPPED_RANGES);
        }
        // Sequence 2 was evicted; it cannot be reliably distinguished from
        // a duplicate, and must not make the outstanding gap disappear.
        push(&mut buffer, &[2, 2, 74, 74, 76, 76]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades.len(), fills.len() + 3);
        assert!(!trades.contains(&2));
        assert!(!trades.contains(&74));
        assert_eq!(trades.iter().filter(|&&seq| seq == 76).count(), 1);
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn evicted_missing_ranges_cannot_be_reported_as_recovered() {
        let mut buffer = buffer();
        let forward: Vec<u64> = (0..=TradeBuffer::MAX_SKIPPED_RANGES as u64 + 1)
            .map(|n| n * 2 + 1)
            .collect();
        push(&mut buffer, &forward);
        // Fill every retained gap, then try the evicted one twice.
        let retained: Vec<u64> = (2..=TradeBuffer::MAX_SKIPPED_RANGES as u64 + 1)
            .map(|n| n * 2)
            .collect();
        push(&mut buffer, &retained);
        push(&mut buffer, &[2, 2]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades.len(), forward.len() + retained.len());
        assert!(!trades.contains(&2));
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn retained_splits_can_all_be_filled_before_flush() {
        let mut buffer = buffer();
        push(&mut buffer, &[1, 10, 5, 7, 3, 5, 2, 4, 6, 8, 9]);
        let (trades, meta) = flush(&mut buffer);
        assert_eq!(trades, (1..=10).collect::<Vec<_>>());
        assert_eq!(meta.coverage, UpdateCoverage::Complete);
    }
    #[test]
    fn split_eviction_remains_gapped_after_all_retained_ranges_are_filled() {
        let mut buffer = buffer();
        push(&mut buffer, &[1, 132]);
        let splits: Vec<_> = (1..=64).map(|n| 2 * n + 1).collect();
        push(&mut buffer, &splits);
        assert_eq!(
            buffer.skipped[&ticker()].len(),
            TradeBuffer::MAX_SKIPPED_RANGES
        );
        assert_eq!(buffer.skipped[&ticker()].front(), Some(&(4, 4)));
        let retained: Vec<_> = (4..=130).step_by(2).chain(std::iter::once(131)).collect();
        push(&mut buffer, &retained);
        assert!(buffer.skipped[&ticker()].is_empty());
        push(&mut buffer, &[2, 2]);
        let (trades, meta) = flush(&mut buffer);
        assert!(!trades.contains(&2));
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
        push(&mut buffer, &[133]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn splitting_front_at_capacity_preserves_wide_ranges() {
        let mut buffer = buffer();
        push(&mut buffer, &[1, 100]);
        let forward: Vec<_> = (0..63).map(|n| 102 + n * 2).collect();
        push(&mut buffer, &forward);
        push(&mut buffer, &[50, 49, 51, 101, 101]);
        assert_eq!(
            buffer.skipped[&ticker()].len(),
            TradeBuffer::MAX_SKIPPED_RANGES
        );
        let (trades, meta) = flush(&mut buffer);
        assert!(trades.contains(&50) && trades.contains(&49) && trades.contains(&51));
        assert!(!trades.contains(&101));
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn gaps_across_flushes_remain_gapped_until_recovered() {
        let mut buffer = buffer();
        push(&mut buffer, &[1, 200]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Gapped);
        let splits: Vec<_> = (1..=64).map(|n| 2 * n + 1).collect();
        push(&mut buffer, &splits);
        assert_eq!(
            buffer.skipped[&ticker()].len(),
            TradeBuffer::MAX_SKIPPED_RANGES
        );
        push(&mut buffer, &[2, 2, 4, 4, 202]);
        let (trades, meta) = flush(&mut buffer);
        assert!(!trades.contains(&2));
        assert_eq!(trades.iter().filter(|&&seq| seq == 4).count(), 1);
        assert_eq!(meta.coverage, UpdateCoverage::Gapped);
        push(&mut buffer, &[201, 203]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Gapped);
    }

    #[test]
    fn unresolved_retained_gap_does_not_become_complete_on_next_flush() {
        let mut buffer = buffer();
        push(&mut buffer, &[5, 7]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Gapped);
        push(&mut buffer, &[8]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Gapped);
        push(&mut buffer, &[6]);
        assert_eq!(flush(&mut buffer).1.coverage, UpdateCoverage::Complete);
    }
}
