pub mod aggr;
pub mod alerts;
pub mod assistant;
pub mod audio;
pub mod chart;
pub mod config;
pub mod journal;
pub mod layout;
pub mod live_signals;
pub mod log;
pub mod market_scan;
pub mod metadata;
pub mod options;
pub mod panel;
pub mod paper;
pub mod perf;
pub mod raw_frames;
pub mod recorder;
pub mod replay;
pub mod research;
pub mod risk;
pub mod scanner;
pub mod session;
pub mod snapshot;
pub mod stream;
pub mod tickers_table;
pub mod trade_snapshot;
pub mod util;

use chrono::NaiveDate;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub use audio::AudioStream;
pub use chart::kline::indicators::{
    IndicatorCatalogPaths, initialize_indicator_catalog, initialize_indicator_catalog_with_paths,
};
pub use config::ScaleFactor;
pub use config::network::{Network, TradeFetchMode};
pub use config::recording::RecordingSettings;
pub use config::sidebar::{self, Sidebar};
pub use config::state::{BootSettings, Layouts, State};
pub use config::theme::Theme;
pub use config::timezone::UserTimezone;

#[doc(hidden)]
pub use ::exchange;
use ::log::{error, info, warn};
#[doc(hidden)]
pub use ::serde;
pub use layout::{Dashboard, Layout, Pane};
pub use metadata::{MarketMetadata, MetadataSource};

use crate::layout::pane::VisualConfig;

pub const SAVED_STATE_PATH: &str = "saved-state.json";
/// Copy of the last saved state that parsed at boot, used for rollback.
pub const LAST_GOOD_STATE_PATH: &str = "saved-state.last-good.json";

#[derive(Debug, Clone)]
pub enum PaneSettingsSnapshot {
    Heatmap(chart::heatmap::SettingsSnapshot),
    Kline(Box<chart::kline::SettingsSnapshot>),
    TimeAndSales(Option<panel::timesales::Config>),
    Ladder(Option<panel::ladder::Config>),
}

impl PaneSettingsSnapshot {
    pub fn visual_config(&self) -> Option<VisualConfig> {
        match self {
            Self::Heatmap(snapshot) => snapshot.config.map(VisualConfig::Heatmap),
            Self::TimeAndSales(config) => config.map(VisualConfig::TimeAndSales),
            Self::Ladder(config) => config.map(VisualConfig::Ladder),
            Self::Kline(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum PaneSettingsTransfer {
    Visual(Option<VisualConfig>),
    Kline,
}

#[derive(thiserror::Error, Debug, Clone)]
pub enum InternalError {
    #[error("Fetch error: {0}")]
    Fetch(String),
    #[error("Layout error: {0}")]
    Layout(String),
}

pub fn write_json_to_file(json: &str, file_name: &str) -> std::io::Result<()> {
    let path = data_path(Some(file_name));

    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid state file path")
    })?;

    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
    }

    // Write to a temp file and rename so the previous good state survives a
    // crash or partial write.
    let tmp_path = path.with_extension("tmp");

    let write_result = File::create(&tmp_path).and_then(|mut file| {
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp_path, &path)
    });

    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(())
}

/// Copy the saved state, byte for byte, to [`LAST_GOOD_STATE_PATH`]. Call
/// after it parsed at boot. A file that does not parse or has no layouts
/// never replaces the previous copy. Failures are only logged.
pub fn store_last_good_saved_state() {
    if let Err(e) = try_store_last_good_saved_state() {
        warn!("Could not store last good saved state: {e}");
    }
}

fn try_store_last_good_saved_state() -> std::io::Result<()> {
    let contents = std::fs::read_to_string(data_path(Some(SAVED_STATE_PATH)))?;
    let state: State = serde_json::from_str(&contents)?;

    if state.layout_manager.layouts.is_empty()
        || std::fs::read(data_path(Some(LAST_GOOD_STATE_PATH)))
            .is_ok_and(|existing| existing == contents.as_bytes())
    {
        return Ok(());
    }

    write_json_to_file(&contents, LAST_GOOD_STATE_PATH)
}

/// Non-destructive read: a parse failure leaves the file in place. Callers
/// that need a preserved copy must use [`preserve_corrupt_saved_state`],
/// which verifies the copy, instead of assuming a rename happened here.
pub fn read_from_file(file_name: &str) -> Result<State, Box<dyn std::error::Error>> {
    let path = data_path(Some(file_name));

    let file_open_result = File::open(&path);
    let mut file = match file_open_result {
        Ok(file) => file,
        Err(e) => return Err(Box::new(e)),
    };

    let mut contents = String::new();
    if let Err(e) = file.read_to_string(&mut contents) {
        return Err(Box::new(e));
    }

    match serde_json::from_str(&contents) {
        Ok(state) => Ok(state),
        Err(e) => Err(Box::new(e)),
    }
}

pub fn open_data_folder() -> Result<(), InternalError> {
    let pathbuf = data_path(None);

    if pathbuf.exists() {
        if let Err(err) = open::that(&pathbuf) {
            Err(InternalError::Layout(format!(
                "Failed to open data folder: {:?}, error: {}",
                pathbuf, err
            )))
        } else {
            info!("Opened data folder: {:?}", pathbuf);
            Ok(())
        }
    } else {
        Err(InternalError::Layout(format!(
            "Data folder does not exist: {:?}",
            pathbuf
        )))
    }
}

pub fn open_url(url: &str) -> Result<(), InternalError> {
    if let Err(err) = open::that(url) {
        Err(InternalError::Layout(format!(
            "Failed to open URL '{}': {}",
            url, err
        )))
    } else {
        info!("Opened URL: {url}");
        Ok(())
    }
}

pub fn data_path(path_name: Option<&str>) -> PathBuf {
    if let Ok(path) = std::env::var("FLOWSURFACE_DATA_PATH") {
        let root = PathBuf::from(path);
        match path_name {
            Some(name) => root.join(name),
            None => root,
        }
    } else {
        let data_dir = dirs_next::data_dir().unwrap_or_else(|| PathBuf::from("."));
        if let Some(path_name) = path_name {
            data_dir.join("flowsurface").join(path_name)
        } else {
            data_dir.join("flowsurface")
        }
    }
}

/// Deletes files under the symbol folders of `data_path` whose file name
/// matches `name_pattern` and whose day, taken from the first capture group,
/// is more than four days before `today`. Only regular files are removed.
fn cleanup_directory(data_path: &Path, name_pattern: &regex::Regex, today: NaiveDate) -> usize {
    if !data_path.exists() {
        warn!("Data path {:?} does not exist, skipping cleanup", data_path);
        return 0;
    }

    let mut deleted_files = Vec::new();

    let entries = match std::fs::read_dir(data_path) {
        Ok(entries) => entries,
        Err(e) => {
            error!("Failed to read data directory {:?}: {}", data_path, e);
            return 0;
        }
    };

    for entry in entries.filter_map(Result::ok) {
        let symbol_dir = match std::fs::read_dir(entry.path()) {
            Ok(dir) => dir,
            Err(e) => {
                error!("Failed to read symbol directory {:?}: {}", entry.path(), e);
                continue;
            }
        };

        for file in symbol_dir.filter_map(Result::ok) {
            let path = file.path();
            let Some(file_name) = file.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }

            if let Some(cap) = name_pattern.captures(&file_name)
                && let Ok(file_date) = NaiveDate::parse_from_str(&cap[1], "%Y-%m-%d")
            {
                let days_old = today.signed_duration_since(file_date).num_days();
                if days_old > 4 {
                    if let Err(e) = std::fs::remove_file(&path) {
                        error!("Failed to remove old file {}: {}", file_name, e);
                    } else {
                        deleted_files.push(file_name.clone());
                        info!("Removed old file: {}", file_name);
                    }
                }
            }
        }
    }

    deleted_files.len()
}

fn backup_file_name(file_name: &str) -> String {
    if let Some(pos) = file_name.rfind('.') {
        format!("{}_old{}", &file_name[..pos], &file_name[pos..])
    } else {
        format!("{}_old", file_name)
    }
}

/// Path a corrupt saved-state file is preserved at (see
/// [`preserve_corrupt_saved_state`]).
pub fn saved_state_backup_path() -> PathBuf {
    data_path(Some(&backup_file_name(SAVED_STATE_PATH)))
}

/// Preserve a copy of the corrupt saved-state file for rollback/manual
/// restore, verifying the copy byte-for-byte before reporting success.
///
/// Returns the backup path only when a verified copy exists at
/// [`saved_state_backup_path`]: either it was just written with
/// `create_new` (so a prior backup is never overwritten) or a prior backup
/// already holds identical bytes. Any read/copy/verify failure — including
/// an unreadable source or a differing prior backup — is an `Err` and no
/// claim of preservation may be made; the original file is left in place.
pub fn preserve_corrupt_saved_state() -> Result<PathBuf, String> {
    let source = data_path(Some(SAVED_STATE_PATH));
    let backup = saved_state_backup_path();

    let bytes = std::fs::read(&source).map_err(|e| {
        format!(
            "could not read saved-state file {} to back it up: {e}",
            source.display()
        )
    })?;

    if backup.symlink_metadata().is_ok() {
        return match std::fs::read(&backup) {
            Ok(existing) if existing == bytes => Ok(backup),
            Ok(_) => Err(format!(
                "a prior backup already exists at {}; refusing to overwrite it",
                backup.display()
            )),
            Err(e) => Err(format!(
                "a prior backup exists at {} but could not be verified: {e}",
                backup.display()
            )),
        };
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)
        .map_err(|e| format!("could not create backup copy at {}: {e}", backup.display()))?;

    if let Err(e) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&backup);
        return Err(format!(
            "could not write backup copy at {}: {e}",
            backup.display()
        ));
    }
    drop(file);

    match std::fs::read(&backup) {
        Ok(existing) if existing == bytes => Ok(backup),
        Ok(_) => {
            let _ = std::fs::remove_file(&backup);
            Err(format!(
                "backup verification failed: copy at {} differs from the original",
                backup.display()
            ))
        }
        Err(e) => Err(format!(
            "backup verification failed: could not re-read backup at {}: {e}",
            backup.display()
        )),
    }
}

/// Non-destructive classification of the saved-state file.
///
/// Unlike [`read_from_file`] this never renames the file, so callers can
/// distinguish a first boot (no file) from a corrupt file before any backup
/// step runs. Corrupt state must never be reported as missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedStateProbe {
    Missing,
    Present,
    Corrupt(String),
    Unreadable(String),
}

pub fn probe_saved_state() -> SavedStateProbe {
    let path = data_path(Some(SAVED_STATE_PATH));
    match std::fs::read_to_string(&path) {
        Ok(contents) => match serde_json::from_str::<State>(&contents) {
            Ok(_) => SavedStateProbe::Present,
            Err(e) => SavedStateProbe::Corrupt(e.to_string()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => SavedStateProbe::Missing,
        Err(e) => SavedStateProbe::Unreadable(e.to_string()),
    }
}

pub fn load_boot_settings() -> BootSettings {
    // Non-destructive on purpose: reading boot settings happens before the
    // layout loader classifies the file, and a corrupt file must stay in
    // place for that classification (and its preserved backup copy).
    match probe_saved_state() {
        SavedStateProbe::Missing => BootSettings::default(),
        SavedStateProbe::Present => {
            read_from_file(SAVED_STATE_PATH).map_or_else(|_| BootSettings::default(), |s| s.boot)
        }
        // The layout loader rolls back to the same copy.
        SavedStateProbe::Corrupt(_) | SavedStateProbe::Unreadable(_) => {
            read_from_file(LAST_GOOD_STATE_PATH)
                .map_or_else(|_| BootSettings::default(), |s| s.boot)
        }
    }
}

/// Name of a Binance futures daily aggTrades zip, `{name}-{YYYY-MM-DD}.zip`.
fn binance_zip_pattern() -> regex::Regex {
    regex::Regex::new(r"^.*-(\d{4}-\d{2}-\d{2})\.zip$").expect("Binance zip pattern is valid")
}

/// Name of a finished Bybit daily trade file: perpetuals `{SYMBOL}{YYYY-MM-DD}.csv.gz`,
/// spot `{SYMBOL}_{YYYY-MM-DD}.csv.gz`. Download leftovers end in `.part` and do not
/// match, so a download in progress is never deleted.
fn bybit_csv_pattern() -> regex::Regex {
    regex::Regex::new(r"^[A-Z0-9]+_?(\d{4}-\d{2}-\d{2})\.csv\.gz$")
        .expect("Bybit trade file pattern is valid")
}

/// Cleans the cached market data under `market_data` (the `market_data`
/// folder of the data path) as of `today`.
fn cleanup_market_data_at(market_data: &Path, today: NaiveDate) -> usize {
    let binance_pattern = binance_zip_pattern();
    let bybit_pattern = bybit_csv_pattern();

    let binance_roots = ["um", "cm"].map(|market_type| {
        market_data.join(format!(
            "binance/data/futures/{market_type}/daily/aggTrades"
        ))
    });
    let bybit_roots = ["trading", "spot"].map(|layout| market_data.join(format!("bybit/{layout}")));

    let binance_deleted: usize = binance_roots
        .iter()
        .map(|root| cleanup_directory(root, &binance_pattern, today))
        .sum();
    let bybit_deleted: usize = bybit_roots
        .iter()
        .map(|root| cleanup_directory(root, &bybit_pattern, today))
        .sum();
    binance_deleted + bybit_deleted
}

pub fn cleanup_old_market_data() -> usize {
    let today = chrono::Local::now().date_naive();
    let total_deleted = cleanup_market_data_at(&data_path(Some("market_data")), today);

    info!("File cleanup completed. Deleted {} files", total_deleted);
    total_deleted
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use std::fs;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "flowsurface-data-cleanup-{name}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        fs::write(path, b"x").expect("write file");
    }

    #[test]
    fn cleanup_removes_only_old_cache_files_of_both_exchanges() {
        let temp = TempRoot::new("ages");
        let market = temp.0.join("market_data");
        let today = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");

        let binance = market.join("binance/data/futures/um/daily/aggTrades/BTCUSDT");
        let old_zip = binance.join("BTCUSDT-aggTrades-2020-01-01.zip");
        let fresh_zip = binance.join("BTCUSDT-aggTrades-2026-12-22.zip");
        touch(&old_zip);
        touch(&fresh_zip);

        let perp = market.join("bybit/trading/BTCUSDT");
        let old_perp = perp.join("BTCUSDT2020-01-01.csv.gz");
        let old_perp_part = perp.join("BTCUSDT2020-01-01.csv.gz.part");
        let fresh_perp = perp.join("BTCUSDT2026-12-22.csv.gz");
        touch(&old_perp);
        touch(&old_perp_part);
        touch(&fresh_perp);
        touch(&perp.join("notes-2020-01-01.txt"));
        touch(&perp.join("BTCUSDT2020-13-45.csv.gz"));
        fs::create_dir_all(perp.join("BTCUSDT2019-01-01.csv.gz")).expect("dir named like a file");

        let spot = market.join("bybit/spot/ETHUSDT");
        let old_spot = spot.join("ETHUSDT_2020-01-01.csv.gz");
        let fresh_spot = spot.join("ETHUSDT_2026-12-22.csv.gz");
        touch(&old_spot);
        touch(&fresh_spot);

        let deleted = cleanup_market_data_at(&market, today);

        assert_eq!(deleted, 3, "old zip, old perp file and old spot file");
        assert!(!old_zip.exists());
        assert!(!old_perp.exists());
        assert!(!old_spot.exists());
        assert!(fresh_zip.exists());
        assert!(fresh_perp.exists());
        assert!(fresh_spot.exists());
        assert!(
            old_perp_part.exists(),
            "download leftovers are not cache files"
        );
        assert!(perp.join("notes-2020-01-01.txt").exists());
        assert!(perp.join("BTCUSDT2020-13-45.csv.gz").exists());
        assert!(perp.join("BTCUSDT2019-01-01.csv.gz").is_dir());
    }

    #[test]
    fn missing_market_data_folder_deletes_nothing() {
        let temp = TempRoot::new("missing");
        let today = NaiveDate::from_ymd_opt(2026, 12, 24).expect("date");
        assert_eq!(
            cleanup_market_data_at(&temp.0.join("market_data"), today),
            0
        );
    }
}
