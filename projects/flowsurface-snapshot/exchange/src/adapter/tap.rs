//! Optional tap on the text frames received from public market-data websockets.
//!
//! Only inbound frames are offered. Outbound requests, URLs, headers and proxy
//! credentials never reach a sink, and no adapter here opens an authenticated
//! stream, so frames carry public market data only.

use super::StreamKind;
use crate::UnixMs;

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// One websocket connection. A reconnect starts a new session.
#[derive(Debug)]
pub struct WsSessionInfo {
    pub id: u64,
    pub host: String,
    pub streams: Arc<[StreamKind]>,
}

impl WsSessionInfo {
    pub fn new(host: impl Into<String>, streams: Arc<[StreamKind]>) -> Arc<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            host: host.into(),
            streams,
        })
    }
}

/// Receives raw frames on the websocket read task.
///
/// Implementations must return quickly and never block: copy what they keep
/// and drop it when they cannot keep up.
pub trait RawFrameSink: Send + Sync + 'static {
    fn on_frame(&self, session: &Arc<WsSessionInfo>, arrival: UnixMs, payload: &[u8]);
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static SINK: RwLock<Option<Arc<dyn RawFrameSink>>> = RwLock::new(None);

/// Installs `sink`, or removes the current one with `None`.
pub fn set_raw_frame_sink(sink: Option<Arc<dyn RawFrameSink>>) {
    let mut slot = SINK
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    ENABLED.store(sink.is_some(), Ordering::Release);
    *slot = sink;
}

/// Offers one frame to the sink. Without a sink this is one atomic load.
#[inline]
pub(crate) fn offer(session: &Arc<WsSessionInfo>, payload: &[u8]) {
    if ENABLED.load(Ordering::Relaxed) {
        deliver(session, payload);
    }
}

#[cold]
fn deliver(session: &Arc<WsSessionInfo>, payload: &[u8]) {
    // `try_read` only fails while the sink is being swapped.
    let Ok(slot) = SINK.try_read() else {
        return;
    };
    if let Some(sink) = slot.as_ref() {
        let arrival = UnixMs::now();
        if catch_unwind(AssertUnwindSafe(|| {
            sink.on_frame(session, arrival, payload)
        }))
        .is_err()
        {
            ENABLED.store(false, Ordering::Release);
            log::error!("Raw frame sink panicked; the tap is now off");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Collect(Mutex<Vec<(u64, Vec<u8>)>>);

    impl RawFrameSink for Collect {
        fn on_frame(&self, session: &Arc<WsSessionInfo>, _: UnixMs, payload: &[u8]) {
            assert!(payload != b"boom", "sink failure");
            self.0
                .lock()
                .expect("collector")
                .push((session.id, payload.to_vec()));
        }
    }

    #[test]
    fn frames_reach_only_an_installed_sink_and_a_panic_turns_the_tap_off() {
        let session = WsSessionInfo::new("example.test", Arc::from(Vec::new()));
        let other = WsSessionInfo::new("example.test", Arc::from(Vec::new()));
        assert_ne!(session.id, other.id);

        // No sink installed.
        assert!(!ENABLED.load(Ordering::Relaxed));
        offer(&session, b"before");

        let sink = Arc::new(Collect::default());
        set_raw_frame_sink(Some(sink.clone()));
        offer(&session, b"{\"a\":1}");
        offer(&session, b"boom");
        offer(&session, b"after panic");
        set_raw_frame_sink(None);
        offer(&session, b"after removal");

        let seen = sink.0.lock().expect("collector");
        assert_eq!(*seen, vec![(session.id, b"{\"a\":1}".to_vec())]);
    }
}
