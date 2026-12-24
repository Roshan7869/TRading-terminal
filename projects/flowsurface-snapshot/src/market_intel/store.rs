//! Persistence of alert rules and history.

use data::alerts::{MetricAlertEngine, MetricAlertStore};
use exchange::UnixMs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

pub const ALERTS_FILE: &str = "metric_alerts.json";
const DEBOUNCE_MS: u64 = 2_000;
const RETRY_MS: u64 = 30_000;

/// Serialises writes and drops any that are older than what is on disk.
#[derive(Clone)]
pub struct Writer {
    path: PathBuf,
    written: Arc<Mutex<u64>>,
}

impl Writer {
    pub fn write(&self, seq: u64, json: &str) -> Result<(), String> {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if seq <= *written {
            return Ok(());
        }
        // An absolute path is kept as is; a bare name lands in the data dir.
        data::write_json_to_file(json, &self.path.to_string_lossy())
            .map_err(|error| error.to_string())?;
        *written = seq;
        Ok(())
    }
}

pub struct Store {
    writer: Writer,
    seq: u64,
    dirty_since: Option<u64>,
    in_flight: Option<u64>,
    /// The file could not be read or moved aside, so it is never replaced.
    blocked: bool,
    load_error: Option<String>,
    pub save_error: Option<String>,
}

/// Moves (or copies) `path` to a backup name that is not yet taken.
fn backup(path: &Path, now: UnixMs, keep_original: bool) -> Result<PathBuf, String> {
    let mut target = path.with_extension("backup.json");
    if target.exists() {
        target = path.with_extension(format!("backup-{}.json", now.as_u64()));
    }
    let result = if keep_original {
        std::fs::copy(path, &target).map(|_| ())
    } else {
        std::fs::rename(path, &target)
    };
    result.map_err(|error| error.to_string())?;
    Ok(target)
}

impl Store {
    pub fn load(file: PathBuf, now: UnixMs) -> (Self, MetricAlertEngine) {
        let path = data::data_path(Some(&file.to_string_lossy()));
        let mut store = Self {
            writer: Writer {
                path: file,
                written: Arc::default(),
            },
            seq: 0,
            dirty_since: None,
            in_flight: None,
            blocked: false,
            load_error: None,
            save_error: None,
        };

        let parsed = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<MetricAlertStore>(&bytes)
                .map_err(|error| error.to_string())
                .and_then(|saved| {
                    MetricAlertEngine::from_store(saved).map_err(|error| error.to_string())
                }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (store, MetricAlertEngine::new());
            }
            Err(error) => {
                store.blocked = true;
                store.load_error = Some(format!(
                    "Alerts file could not be read ({error}); alert changes will not be saved"
                ));
                return (store, MetricAlertEngine::new());
            }
        };

        match parsed {
            Ok((engine, 0)) => (store, engine),
            Ok((engine, dropped)) => {
                store.load_error = Some(match backup(&path, now, true) {
                    Ok(copy) => format!(
                        "{dropped} invalid alert rules were not loaded; original copied to {}",
                        copy.display()
                    ),
                    Err(error) => {
                        store.blocked = true;
                        format!(
                            "{dropped} invalid alert rules were not loaded and no backup could be \
                             made ({error}); alert changes will not be saved"
                        )
                    }
                });
                (store, engine)
            }
            Err(reason) => {
                store.load_error = Some(match backup(&path, now, false) {
                    Ok(moved) => format!(
                        "Alerts file is unreadable ({reason}); it was kept as {}",
                        moved.display()
                    ),
                    Err(error) => {
                        store.blocked = true;
                        format!(
                            "Alerts file is unreadable ({reason}) and could not be renamed \
                             ({error}); alert changes will not be saved"
                        )
                    }
                });
                (store, MetricAlertEngine::new())
            }
        }
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn writer(&self) -> Writer {
        self.writer.clone()
    }

    pub fn mark_dirty(&mut self, now: u64) {
        self.dirty_since.get_or_insert(now);
    }

    fn serialize(&self, engine: &MetricAlertEngine) -> Option<String> {
        serde_json::to_string(&engine.to_store())
            .map_err(|error| log::error!("Failed to serialize alerts: {error}"))
            .ok()
    }

    /// The next write, once the debounce has run from the first unsaved change
    /// and no write is in flight.
    pub fn due_save(&mut self, engine: &MetricAlertEngine, now: u64) -> Option<(u64, String)> {
        let since = self.dirty_since?;
        if self.blocked || self.in_flight.is_some() || now < since + DEBOUNCE_MS {
            return None;
        }
        let json = self.serialize(engine)?;
        self.dirty_since = None;
        self.seq += 1;
        self.in_flight = Some(self.seq);
        Some((self.seq, json))
    }

    pub fn saved(&mut self, seq: u64, result: Result<(), String>, now: u64) {
        if self.in_flight == Some(seq) {
            self.in_flight = None;
        }
        match result {
            Ok(()) => self.save_error = None,
            Err(error) => {
                log::error!("Failed to save alerts: {error}");
                self.save_error = Some(error);
                self.dirty_since = Some(now + RETRY_MS);
            }
        }
    }

    pub fn flush(&mut self, engine: &MetricAlertEngine) {
        if self.blocked || (self.dirty_since.is_none() && self.in_flight.is_none()) {
            return;
        }
        let Some(json) = self.serialize(engine) else {
            return;
        };
        self.seq += 1;
        match self.writer.write(self.seq, &json) {
            Ok(()) => {
                self.dirty_since = None;
                self.in_flight = None;
            }
            Err(error) => log::error!("Failed to save alerts: {error}"),
        }
    }
}
