//! Connects the application loop to [`data::perf`].
//!
//! Input-to-paint runs from the moment an input event reaches the application
//! to the moment control returns after the first later frame was presented.
//! It covers message handling, layout, drawing and the present call. It does
//! not cover the time before the window system delivers the event, or the time
//! the display takes to show the frame.

use data::perf::{Outcome, PerfMonitor, Report, resident_memory_bytes};
use iced::{Event, Subscription, event, keyboard, mouse, window};
use std::{
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Caches and history fill up at the start; that is not a leak.
const WARM_UP: Duration = Duration::from_secs(120);
const MEMORY_INTERVAL: Duration = Duration::from_secs(10);

pub const SOAK_ENV: &str = "FLOWSURFACE_SOAK_SECS";
pub const SOAK_REPORT_FILE: &str = "perf-report.json";

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
/// Oldest input not painted yet, in microseconds since [`EPOCH`]. 0 is none.
/// An atomic instead of a message: a message per mouse move would rebuild the
/// whole view and slow down what is being measured.
static PENDING_INPUT_US: AtomicU64 = AtomicU64::new(0);

fn micros_since_epoch(at: Instant) -> u64 {
    (at.saturating_duration_since(*EPOCH).as_micros() as u64).max(1)
}

fn note_input(at: Instant) {
    let _ = PENDING_INPUT_US.compare_exchange(
        0,
        micros_since_epoch(at),
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
}

/// Takes the pending input if the frame that started at `frame_start` could
/// already show it.
fn take_input_painted_by(frame_start: Instant) -> Option<u64> {
    let pending = PENDING_INPUT_US.load(Ordering::Relaxed);
    if pending == 0 || pending > micros_since_epoch(frame_start) {
        return None;
    }
    PENDING_INPUT_US.store(0, Ordering::Relaxed);
    Some(pending)
}

/// Watches input without ever producing a message.
pub fn input_subscription<M: Send + 'static>() -> Subscription<M> {
    event::listen_with(|event, _status, _window: window::Id| {
        if matches!(
            event,
            Event::Mouse(
                mouse::Event::CursorMoved { .. }
                    | mouse::Event::ButtonPressed(_)
                    | mouse::Event::WheelScrolled { .. }
            ) | Event::Keyboard(keyboard::Event::KeyPressed { .. })
        ) {
            note_input(Instant::now());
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
        LazyLock::force(&EPOCH);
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

    /// Call when the frame that started at `frame_start` has been presented.
    pub fn on_frame(&mut self, frame_start: Instant) -> TickOutcome {
        let now = Instant::now();

        if let Some(input_us) = take_input_painted_by(frame_start) {
            self.monitor.record_input_to_paint(Duration::from_micros(
                micros_since_epoch(now).saturating_sub(input_us),
            ));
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
    fn input_is_matched_to_the_first_frame_that_can_show_it() {
        LazyLock::force(&EPOCH);
        std::thread::sleep(Duration::from_millis(2));
        let frame_before = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        let first = Instant::now();
        note_input(first);
        note_input(first + Duration::from_millis(1));

        assert_eq!(take_input_painted_by(frame_before), None);
        // The oldest waiting input is kept, so a burst is not under-reported.
        let frame_after = first + Duration::from_millis(5);
        assert_eq!(
            take_input_painted_by(frame_after),
            Some(micros_since_epoch(first))
        );
        assert_eq!(take_input_painted_by(frame_after), None);
    }
}
