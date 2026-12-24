//! Saves the workspace while the app runs, so a crash or power cut costs at
//! most one interval of layout changes instead of everything since start.

use std::{
    thread::JoinHandle,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub struct Autosave {
    last_check: Option<Instant>,
    last_written: Option<String>,
    /// The disk sync can take tens of milliseconds, so it runs off the UI
    /// thread. The thread returns the state only if it reached the disk.
    in_flight: Option<JoinHandle<Option<String>>>,
}

impl Autosave {
    /// True once per interval. The first call only starts the clock.
    pub fn is_due(&mut self, now: Instant) -> bool {
        match self.last_check {
            None => {
                self.last_check = Some(now);
                false
            }
            Some(last) if now.saturating_duration_since(last) >= INTERVAL => {
                self.last_check = Some(now);
                true
            }
            Some(_) => false,
        }
    }

    pub fn write_if_changed(&mut self, json: String) {
        self.write_with(json, |json| {
            data::write_json_to_file(json, data::SAVED_STATE_PATH)
        });
    }

    fn write_with(
        &mut self,
        json: String,
        write: impl FnOnce(&str) -> std::io::Result<()> + Send + 'static,
    ) {
        if self.in_flight.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        self.finish();
        if self.last_written.as_deref() == Some(json.as_str()) {
            return;
        }

        let spawned = std::thread::Builder::new()
            .name("autosave".to_string())
            .spawn(move || match write(&json) {
                Ok(()) => Some(json),
                Err(err) => {
                    log::error!("Autosave failed: {err}");
                    None
                }
            });
        match spawned {
            Ok(handle) => self.in_flight = Some(handle),
            Err(err) => log::error!("Autosave thread could not start: {err}"),
        }
    }

    /// Waits for a running autosave. Call before writing the same file, or an
    /// older autosave could land on top of the newer state.
    pub fn finish(&mut self) {
        if let Some(handle) = self.in_flight.take()
            && let Ok(Some(json)) = handle.join()
        {
            self.last_written = Some(json);
        }
    }

    pub fn note_saved(&mut self, json: String) {
        self.last_written = Some(json);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn is_due_once_per_interval() {
        let mut autosave = Autosave::default();
        let start = Instant::now();
        assert!(!autosave.is_due(start));
        assert!(!autosave.is_due(start + INTERVAL / 2));
        assert!(autosave.is_due(start + INTERVAL));
        assert!(!autosave.is_due(start + INTERVAL));
    }

    #[test]
    fn unchanged_state_is_not_written_again() {
        let writes = Arc::new(AtomicUsize::new(0));
        let mut autosave = Autosave::default();
        for json in ["a", "a", "b"] {
            let writes = Arc::clone(&writes);
            autosave.write_with(json.to_string(), move |_| {
                writes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            autosave.finish();
        }
        assert_eq!(writes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failed_write_is_retried() {
        let mut autosave = Autosave::default();
        autosave.write_with("a".into(), |_| Err(std::io::Error::other("disk full")));
        autosave.finish();
        assert_eq!(autosave.last_written, None);
        autosave.write_with("a".into(), |_| Ok(()));
        autosave.finish();
        assert_eq!(autosave.last_written.as_deref(), Some("a"));
    }
}
