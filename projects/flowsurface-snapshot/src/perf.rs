//! Connects the application loop to [`data::perf`].
//!
//! Input-to-paint ends at the start of the frame after the one that shows the
//! input, which is when that frame is known to be presented. The window system
//! does not say when an input happened, and one that arrives while a frame is
//! being drawn is only seen afterwards. So the time counts from the start of
//! that earlier frame: the result can be up to one frame too long, and leaves
//! out only the input device, the window system and the display itself.

use data::perf::{Outcome, PerfMonitor, Report, RunContext, resident_memory_bytes};
use iced::{Event, Subscription, event, keyboard, mouse, window};
use std::{
    fmt,
    sync::Mutex,
    time::{Duration, Instant},
};

const LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Caches and history fill up at the start; that is not a leak.
const WARM_UP: Duration = Duration::from_secs(120);
const MEMORY_INTERVAL: Duration = Duration::from_secs(10);
/// Bounded capacity for pending input-to-paint samples between frames.
pub const LATENCY_QUEUE_CAPACITY: usize = 4096;

pub const SOAK_ENV: &str = "FLOWSURFACE_SOAK_SECS";
pub const SOAK_MODE_ENV: &str = "FLOWSURFACE_SOAK_MODE";
pub const SOAK_REPORT_FILE: &str = "perf-report.json";

/// Shared with the subscription filter instead of using messages: a message
/// per mouse move would rebuild the whole view and slow down what is measured.
static TRACKER: Mutex<LatencyTracker> = Mutex::new(LatencyTracker {
    waiting: None,
    painting: None,
    last_frame: None,
    finished: Vec::new(),
    dropped: 0,
});

struct LatencyTracker {
    /// Oldest input that no frame has picked up yet.
    waiting: Option<(window::Id, Instant)>,
    /// Input shown by the frame that is being drawn and presented now.
    painting: Option<(window::Id, Instant)>,
    last_frame: Option<Instant>,
    finished: Vec<Duration>,
    dropped: u64,
}

impl LatencyTracker {
    fn input(&mut self, window: window::Id, at: Instant) {
        // Any window's frame blocks the loop, so any of them may have hidden it.
        let earliest = self.last_frame.map_or(at, |frame| frame.min(at));
        self.waiting.get_or_insert((window, earliest));
    }

    /// Frames are drawn one after another on one thread, so the start of a
    /// window's next frame proves that its previous one was presented.
    fn frame_started(&mut self, window: window::Id, at: Instant) {
        if let Some((_, input)) = self.painting.take_if(|(id, _)| *id == window) {
            if self.finished.len() < LATENCY_QUEUE_CAPACITY {
                self.finished.push(at.saturating_duration_since(input));
            } else {
                self.dropped = self.dropped.saturating_add(1);
            }
        }
        self.last_frame = Some(at);
        if self.painting.is_none() {
            self.painting = self
                .waiting
                .take_if(|(id, input)| *id == window && *input <= at);
        }
    }
}

/// Watches input and frames without ever producing a message.
pub fn input_subscription<M: Send + 'static>() -> Subscription<M> {
    event::listen_raw(|event, _status, window| {
        let Ok(mut tracker) = TRACKER.lock() else {
            return None;
        };
        match event {
            Event::Window(window::Event::RedrawRequested(at)) => tracker.frame_started(window, at),
            Event::Mouse(
                mouse::Event::CursorMoved { .. }
                | mouse::Event::ButtonPressed(_)
                | mouse::Event::WheelScrolled { .. },
            )
            | Event::Keyboard(keyboard::Event::KeyPressed { .. }) => {
                tracker.input(window, Instant::now());
            }
            // A closed window paints nothing any more.
            Event::Window(window::Event::Closed) => {
                tracker.waiting.take_if(|(id, _)| *id == window);
                tracker.painting.take_if(|(id, _)| *id == window);
            }
            _ => {}
        }
        None
    })
}

#[allow(clippy::large_enum_variant)]
pub enum TickOutcome {
    Continue,
    /// The soak run reached its requested length.
    SoakFinished(Report),
}

pub struct Perf {
    monitor: PerfMonitor,
    started: Instant,
    last_frame: Option<Instant>,
    last_log: Instant,
    last_memory: Option<Instant>,
    soak: Option<Duration>,
    /// Feed counters as last read, and when they were read.
    feed_last: (u64, u64),
    feed_read_at: Option<Instant>,
}

impl Perf {
    pub fn new(soak: Option<Duration>) -> Self {
        let now = Instant::now();
        Self {
            monitor: PerfMonitor::default(),
            started: now,
            last_frame: None,
            last_log: now,
            last_memory: None,
            soak,
            feed_last: (0, 0),
            feed_read_at: None,
        }
    }

    pub fn is_soak(&self) -> bool {
        self.soak.is_some()
    }

    pub fn record_update(&mut self, duration: Duration) {
        self.monitor.record_update(duration);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn record_feed_counts(&mut self, delivered: u64, dropped: u64) {
        self.monitor.record_feed_counts(delivered, dropped);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn record_queue_depth(&mut self, name: impl Into<String>, depth: u64, capacity: u64) {
        self.monitor.record_queue_depth(name, depth, capacity);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn report(&self, elapsed: Duration) -> Report {
        self.monitor.report(elapsed)
    }

    /// Call once per frame with the time the frame started.
    pub fn on_frame(&mut self, frame_start: Instant) -> TickOutcome {
        let now = Instant::now();

        if let Ok(mut tracker) = TRACKER.lock() {
            let drained = tracker.finished.len() as u64;
            let dropped = std::mem::take(&mut tracker.dropped);
            for latency in tracker.finished.drain(..) {
                self.monitor.record_input_to_paint(latency);
            }
            self.monitor.record_queue_depth(
                "input_latency_drained_per_frame",
                drained,
                LATENCY_QUEUE_CAPACITY as u64,
            );
            if dropped > 0 {
                self.monitor.record_input_latency_dropped(dropped);
            }
        }
        self.read_feed(now);
        if let Some(previous) = self.last_frame.replace(frame_start)
            && frame_start > previous
        {
            self.monitor.record_frame_interval(frame_start - previous);
        }

        let elapsed = now.duration_since(self.started);
        if elapsed >= WARM_UP
            && self
                .last_memory
                .is_none_or(|last| now.duration_since(last) >= MEMORY_INTERVAL)
        {
            self.last_memory = Some(now);
            if let Some(bytes) = resident_memory_bytes() {
                self.monitor.record_memory(elapsed, bytes);
            }
        }

        if now.duration_since(self.last_log) >= LOG_INTERVAL {
            self.last_log = now;
            log_report(&self.monitor.report(elapsed));
        }

        match self.soak {
            Some(length) if elapsed >= length => {
                self.soak = None;
                self.take_feed_counts(now);
                TickOutcome::SoakFinished(self.monitor.report(elapsed))
            }
            _ => TickOutcome::Continue,
        }
    }

    /// Reads the feed counters at most once per second.
    fn read_feed(&mut self, now: Instant) {
        if feed_read_due(self.feed_read_at, now) {
            self.take_feed_counts(now);
        }
    }

    fn take_feed_counts(&mut self, now: Instant) {
        let (delivered, dropped) = exchange::feed_counters();
        self.monitor.record_feed_counts(
            delivered.saturating_sub(self.feed_last.0),
            dropped.saturating_sub(self.feed_last.1),
        );
        self.feed_last = (delivered, dropped);
        self.feed_read_at = Some(now);
    }
}

fn feed_read_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(1))
}

fn log_report(report: &Report) {
    match serde_json::to_string(report) {
        Ok(json) => log::info!("perf {json}"),
        Err(err) => log::warn!("perf report failed: {err}"),
    }
}

/// The soak settings the app was started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoakPlan {
    pub secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoakPlanError {
    InvalidSecs(String),
    UnsupportedMode(String),
}

impl fmt::Display for SoakPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSecs(raw) => {
                write!(f, "{SOAK_ENV}={raw}: expected a number of seconds above 0")
            }
            Self::UnsupportedMode(mode) => write!(
                f,
                "{SOAK_MODE_ENV}={mode}: not wired to the app yet; only the demo workspace can run"
            ),
        }
    }
}

/// Reads the soak settings. `Ok(None)` when no soak run is requested.
pub fn soak_plan_from_env(
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<SoakPlan>, SoakPlanError> {
    let Some(raw) = lookup(SOAK_ENV).filter(|raw| !raw.trim().is_empty()) else {
        return Ok(None);
    };
    let secs = match raw.trim().parse::<u64>() {
        Ok(secs) if secs > 0 => secs,
        _ => return Err(SoakPlanError::InvalidSecs(raw)),
    };
    let mode = lookup(SOAK_MODE_ENV).unwrap_or_default();
    match mode.trim() {
        "" | "demo" => Ok(Some(SoakPlan { secs })),
        other => Err(SoakPlanError::UnsupportedMode(other.to_string())),
    }
}

/// Writes the report next to the other app data and returns the exit code.
pub fn finish_soak(report: &Report, context: &RunContext) -> i32 {
    let mut report = report.clone();
    report.run_context = Some(context.clone());
    let written = serde_json::to_string_pretty(&report)
        .map_err(std::io::Error::other)
        .and_then(|json| data::write_json_to_file(&json, SOAK_REPORT_FILE));
    if let Err(err) = written {
        crate::logger::report_stderr(&format!("Failed to write soak report: {err}"));
        return 2;
    }
    println!(
        "Soak run finished ({:?}). Report: {}",
        report.outcome(),
        data::data_path(Some(SOAK_REPORT_FILE)).display()
    );
    match report.outcome() {
        Outcome::Pass => 0,
        Outcome::Fail => 1,
        Outcome::NotMeasured => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_ends_when_the_frame_showing_the_input_was_presented() {
        let mut tracker = LatencyTracker {
            waiting: None,
            painting: None,
            last_frame: None,
            finished: Vec::new(),
            dropped: 0,
        };
        let (window, other) = (window::Id::unique(), window::Id::unique());
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);

        tracker.frame_started(window, at(4));
        // Seen at 10, but it may have waited since the frame at 4 began.
        tracker.input(window, at(10));
        // The oldest waiting input counts, so a burst is not under-reported.
        tracker.input(window, at(12));
        // Another window's frames say nothing about this one.
        tracker.frame_started(other, at(15));
        tracker.frame_started(window, at(20));
        assert!(tracker.finished.is_empty());

        tracker.frame_started(window, at(36));
        assert_eq!(tracker.finished, [Duration::from_millis(32)]);

        tracker.frame_started(window, at(52));
        assert_eq!(tracker.finished.len(), 1);
        assert_eq!(tracker.dropped, 0);
    }

    #[test]
    fn latency_queue_overflow_is_counted_as_dropped() {
        let mut tracker = LatencyTracker {
            waiting: None,
            painting: None,
            last_frame: None,
            finished: vec![Duration::from_millis(1); LATENCY_QUEUE_CAPACITY],
            dropped: 0,
        };
        let window = window::Id::unique();
        let start = Instant::now();

        tracker.frame_started(window, start);
        tracker.input(window, start + Duration::from_millis(1));
        tracker.frame_started(window, start + Duration::from_millis(5));
        tracker.frame_started(window, start + Duration::from_millis(10));

        assert_eq!(tracker.finished.len(), LATENCY_QUEUE_CAPACITY);
        assert_eq!(tracker.dropped, 1);
    }

    #[test]
    fn perf_forwards_queue_and_drop_metrics_to_report() {
        let mut perf = Perf::new(None);
        perf.record_queue_depth("ws_ingest", 4, 64);
        perf.record_feed_counts(1, 2);

        let report = perf.report(Duration::from_secs(1));
        assert_eq!(report.silent_dropped_events, Some(2));
        assert_eq!(report.silent_drops_outcome, Outcome::Fail);
        assert_eq!(report.queue_high_water_outcome, Outcome::Pass);
        assert_eq!(report.outcome(), Outcome::Fail);
    }

    #[test]
    fn feed_is_read_once_per_second() {
        let start = Instant::now();
        assert!(feed_read_due(None, start));
        assert!(!feed_read_due(
            Some(start),
            start + Duration::from_millis(999)
        ));
        assert!(feed_read_due(Some(start), start + Duration::from_secs(1)));
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn unset_or_empty_secs_is_no_soak_run() {
        assert_eq!(soak_plan_from_env(env(&[])), Ok(None));
        assert_eq!(soak_plan_from_env(env(&[(SOAK_ENV, "  ")])), Ok(None));
    }

    #[test]
    fn zero_or_non_numeric_secs_is_refused() {
        assert!(matches!(
            soak_plan_from_env(env(&[(SOAK_ENV, "0")])),
            Err(SoakPlanError::InvalidSecs(_))
        ));
        assert!(matches!(
            soak_plan_from_env(env(&[(SOAK_ENV, "ten")])),
            Err(SoakPlanError::InvalidSecs(_))
        ));
    }

    #[test]
    fn demo_or_missing_mode_is_accepted() {
        let plan = Ok(Some(SoakPlan { secs: 60 }));
        assert_eq!(soak_plan_from_env(env(&[(SOAK_ENV, "60")])), plan);
        assert_eq!(
            soak_plan_from_env(env(&[(SOAK_ENV, "60"), (SOAK_MODE_ENV, "demo")])),
            plan
        );
    }

    #[test]
    fn other_modes_are_refused_with_the_demo_only_message() {
        let result = soak_plan_from_env(env(&[(SOAK_ENV, "60"), (SOAK_MODE_ENV, "replay")]));
        let Err(error) = result else {
            panic!("replay must be refused");
        };
        assert!(matches!(error, SoakPlanError::UnsupportedMode(_)));
        assert!(
            error
                .to_string()
                .contains("only the demo workspace can run")
        );
    }
}
