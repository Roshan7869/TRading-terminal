//! Due times, backoff and supersede tracking for one polled source.

/// A request older than this is treated as lost and may be superseded.
const LOST_AFTER_MS: u64 = 90_000;
const MAX_BACKOFF_MS: u64 = 10 * 60_000;

#[derive(Debug, Default)]
pub struct Schedule {
    /// `(request id, start time)`.
    in_flight: Option<(u64, u64)>,
    last_start: Option<u64>,
    interval_ms: u64,
    retry_at: Option<u64>,
    failures: u32,
    pub last_success: Option<u64>,
    pub last_error: Option<String>,
}

impl Schedule {
    pub fn is_busy(&self, now: u64) -> bool {
        self.in_flight
            .is_some_and(|(_, started)| now < started + LOST_AFTER_MS)
    }

    pub fn due(&self, now: u64) -> bool {
        self.due_within(now, self.interval_ms)
    }

    /// Like [`Self::due`] with a different success interval.
    pub fn due_within(&self, now: u64, interval_ms: u64) -> bool {
        if self.is_busy(now) {
            return false;
        }
        match (self.retry_at, self.last_start) {
            (Some(retry), _) => now >= retry,
            (None, Some(start)) => now >= start + interval_ms,
            (None, None) => true,
        }
    }

    pub fn start(&mut self, id: u64, now: u64, interval_ms: u64) {
        self.in_flight = Some((id, now));
        self.last_start = Some(now);
        self.interval_ms = interval_ms;
        self.retry_at = None;
    }

    /// Returns `false` for a superseded request, which must be ignored.
    pub fn finish(&mut self, id: u64, now: u64, result: Result<(), &str>) -> bool {
        if self.in_flight.is_none_or(|(current, _)| current != id) {
            return false;
        }
        self.in_flight = None;
        match result {
            Ok(()) => {
                self.failures = 0;
                self.last_success = Some(now);
                self.last_error = None;
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                let delay = self
                    .interval_ms
                    .saturating_mul(1 << self.failures.min(10))
                    .min(MAX_BACKOFF_MS.max(self.interval_ms));
                self.retry_at = Some(now + delay);
                self.last_error = Some(error.chars().take(160).collect());
            }
        }
        true
    }

    /// Makes the source due at once, keeping any request in flight.
    pub fn reset(&mut self) {
        self.last_start = None;
        self.retry_at = None;
        self.failures = 0;
    }

    /// Supersedes the request in flight.
    pub fn cancel(&mut self) {
        self.in_flight = None;
        self.reset();
    }
}
