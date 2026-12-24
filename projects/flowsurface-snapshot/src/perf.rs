//! Connects the application loop to [`data::perf`].
//!
//! Input-to-paint ends at the start of the frame after the one that shows the
//! input, which is when that frame is known to be presented. The window system
//! does not say when an input happened, and one that arrives while a frame is
//! being drawn is only seen afterwards. So the time counts from the start of
//! that earlier frame: the result can be up to one frame too long, and leaves
//! out only the input device, the window system and the display itself.

use data::perf::{Outcome, PerfMonitor, Report, resident_memory_bytes};
use iced::{Event, Subscription, event, keyboard, mouse, window};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

const LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Caches and history fill up at the start; that is not a leak.
const WARM_UP: Duration = Duration::from_secs(120);
const MEMORY_INTERVAL: Duration = Duration::from_secs(10);

pub const SOAK_ENV: &str = "FLOWSURFACE_SOAK_SECS";
pub const SOAK_REPORT_FILE: &str = "perf-report.json";

/// Shared with the subscription filter instead of using messages: a message
/// per mouse move would rebuild the whole view and slow down what is measured.
static TRACKER: Mutex<LatencyTracker> = Mutex::new(LatencyTracker {
    waiting: None,
    painting: None,
    last_frame: None,
    finished: Vec::new(),
});

struct LatencyTracker {
    /// Oldest input that no frame has picked up yet.
    waiting: Option<(window::Id, Instant)>,
    /// Input shown by the frame that is being drawn and presented now.
    painting: Option<(window::Id, Instant)>,
    last_frame: Option<Instant>,
    finished: Vec<Duration>,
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
            self.finished.push(at.saturating_duration_since(input));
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
        }
    }

    pub fn is_soak(&self) -> bool {
        self.soak.is_some()
    }

    pub fn record_update(&mut self, duration: Duration) {
        self.monitor.record_update(duration);
    }

    /// Call once per frame with the time the frame started.
    pub fn on_frame(&mut self, frame_start: Instant) -> TickOutcome {
        let now = Instant::now();

        if let Ok(mut tracker) = TRACKER.lock() {
            for latency in tracker.finished.drain(..) {
                self.monitor.record_input_to_paint(latency);
            }
        }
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
                TickOutcome::SoakFinished(self.monitor.report(elapsed))
            }
            _ => TickOutcome::Continue,
        }
    }
}

fn log_report(report: &Report) {
    match serde_json::to_string(report) {
        Ok(json) => log::info!("perf {json}"),
        Err(err) => log::warn!("perf report failed: {err}"),
    }
}

/// Length of the requested soak run, if `FLOWSURFACE_SOAK_SECS` is set.
pub fn soak_from_env() -> Option<Duration> {
    let raw = std::env::var(SOAK_ENV).ok()?;
    match raw.trim().parse::<u64>() {
        Ok(secs) if secs > 0 => Some(Duration::from_secs(secs)),
        _ => {
            log::warn!("{SOAK_ENV}={raw} ignored: expected a number of seconds above 0");
            None
        }
    }
}

/// Writes the report next to the other app data and returns the exit code.
pub fn finish_soak(report: &Report) -> i32 {
    let written = serde_json::to_string_pretty(report)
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
    }
}
