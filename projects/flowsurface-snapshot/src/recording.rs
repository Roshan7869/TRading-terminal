//! Live market recording and raw frame capture, driven from the UI.
//!
//! [`RecordingControl`] owns the writer handles. Starting is cheap and runs
//! on the UI thread. Stopping waits for the writer to seal its files, so that
//! wait happens on a background thread. Listing the recordings directory runs
//! as a [`Task`], never inside `update` or `view`.

use data::RecordingSettings;
use data::raw_frames::{self, RawRecorder};
use data::recorder::{self, Recorder, RecorderConfig, RecorderStats, RecordingInfo};
use exchange::adapter::tap;

use iced::Task;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// The view is refreshed at most this often, however fast frames arrive.
const REFRESH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub enum Message {
    ToggleRecording,
    ToggleRawFrames,
    /// Re-read the recordings directory.
    Refresh,
    Listed(Result<Vec<RecordingInfo>, String>),
}

/// Everything the Replay drawer shows, copied out of the control.
#[derive(Debug, Clone, Default)]
pub struct RecordingView {
    pub recording: bool,
    pub raw_frames: bool,
    pub recorder: RecorderStats,
    pub raw: raw_frames::Stats,
    /// Why raw capture did not start, if it did not.
    pub raw_start_error: Option<String>,
    /// Sealed recordings, newest first.
    pub recordings: Vec<RecordingInfo>,
    pub list_error: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Dirs {
    recordings: PathBuf,
    raw: PathBuf,
}

pub struct RecordingControl {
    settings: RecordingSettings,
    dirs: Dirs,
    recorder: Option<Recorder>,
    raw: Option<RawRecorder>,
    /// A raw capture being created off the UI thread (creating it prunes old files).
    pending_raw: Option<Receiver<io::Result<RawRecorder>>>,
    view: RecordingView,
    refreshed_at: Option<Instant>,
    /// Sealed-segment count at the last listing, to notice a new segment.
    listed_sealed: Option<u64>,
}

impl RecordingControl {
    pub fn new(settings: RecordingSettings) -> Self {
        let dirs = Dirs {
            recordings: data::data_path(Some("recordings")),
            raw: data::data_path(Some("raw_frames")),
        };
        Self::with_dirs(settings, dirs)
    }

    fn with_dirs(settings: RecordingSettings, dirs: Dirs) -> Self {
        let mut control = Self {
            settings,
            dirs,
            recorder: None,
            raw: None,
            pending_raw: None,
            view: RecordingView::default(),
            refreshed_at: None,
            listed_sealed: None,
        };
        if settings.enabled {
            control.set_recording(true);
        }
        if settings.raw_frames {
            control.set_raw_frames(true);
        }
        control
    }

    pub fn settings(&self) -> &RecordingSettings {
        &self.settings
    }

    pub fn view(&self) -> &RecordingView {
        &self.view
    }

    /// Hands a live event to the recorder. Does nothing while recording is off.
    pub fn submit(&self, event: &exchange::Event) {
        if let Some(recorder) = &self.recorder {
            recorder.submit(event);
        }
    }

    /// Called every frame; does real work at most once per [`REFRESH_INTERVAL`].
    pub fn tick(&mut self, now: Instant) -> Task<Message> {
        self.poll_pending_raw();
        let due = self
            .refreshed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= REFRESH_INTERVAL);
        if !due {
            return Task::none();
        }
        self.refreshed_at = Some(now);
        self.view.recorder = self
            .recorder
            .as_ref()
            .map(Recorder::stats)
            .unwrap_or_default();
        self.view.raw = self
            .raw
            .as_ref()
            .map(RawRecorder::stats)
            .unwrap_or_default();

        let sealed = self.view.recorder.segments_sealed;
        if self.listed_sealed != Some(sealed) {
            self.listed_sealed = Some(sealed);
            return self.list();
        }
        Task::none()
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ToggleRecording => match self.set_recording(!self.settings.enabled) {
                // The file being sealed is missing from a listing taken now.
                Some(sealed) => Task::perform(wait_until_sealed(sealed), |()| Message::Refresh),
                None => self.list(),
            },
            Message::ToggleRawFrames => {
                self.set_raw_frames(!self.settings.raw_frames);
                Task::none()
            }
            Message::Refresh => self.list(),
            Message::Listed(result) => {
                self.accept_listing(result);
                Task::none()
            }
        }
    }

    /// Stops both writers and waits until their files are sealed. Used on exit,
    /// where waiting is the point.
    pub fn shutdown(&mut self) {
        if let Some(recorder) = self.recorder.take() {
            recorder.shutdown();
        }
        self.pending_raw = None;
        if let Some(raw) = self.raw.take() {
            tap::set_raw_frame_sink(None);
            raw.finish();
        }
    }

    /// Returns a receiver that gets a signal once a stopped recorder has
    /// sealed its files.
    fn set_recording(&mut self, enabled: bool) -> Option<Receiver<()>> {
        self.settings.enabled = enabled;
        self.view.recording = enabled;
        if enabled {
            if self.recorder.is_none() {
                let mut config = RecorderConfig::new(self.dirs.recordings.clone());
                config.retention = self.settings.retention;
                self.recorder = Some(Recorder::start(config));
            }
            None
        } else if let Some(recorder) = self.recorder.take() {
            self.view.recorder = RecorderStats::default();
            let (sealed, done) = mpsc::channel();
            retire(move || {
                recorder.shutdown();
                let _ = sealed.send(());
            });
            Some(done)
        } else {
            None
        }
    }

    fn set_raw_frames(&mut self, enabled: bool) {
        self.settings.raw_frames = enabled;
        self.view.raw_frames = enabled;
        self.pending_raw = None;
        self.view.raw_start_error = None;
        if let Some(raw) = self.raw.take() {
            tap::set_raw_frame_sink(None);
            self.view.raw = raw_frames::Stats::default();
            retire(move || {
                raw.finish();
            });
        }
        if enabled {
            self.start_raw_in_background();
        }
    }

    /// Creating a raw capture prunes old files, so it runs on a thread. The
    /// result is installed by [`Self::poll_pending_raw`] on a later tick.
    fn start_raw_in_background(&mut self) {
        let (sender, receiver) = mpsc::channel();
        let dir = self.dirs.raw.clone();
        let limits = self.settings.raw_limits.to_limits();
        let spawned = std::thread::Builder::new()
            .name("raw-frames-start".to_string())
            .spawn(move || {
                // If recording was switched off meanwhile nobody waits for the
                // result; the capture is then dropped (and sealed) here.
                let _ = sender.send(RawRecorder::spawn(&dir, limits));
            });
        match spawned {
            Ok(_) => self.pending_raw = Some(receiver),
            Err(error) => {
                self.view.raw_start_error = Some(format!("Raw frames did not start: {error}"));
            }
        }
    }

    fn poll_pending_raw(&mut self) {
        let Some(receiver) = &self.pending_raw else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("the starter thread stopped")),
        };
        self.pending_raw = None;
        match result {
            Ok(raw) => {
                tap::set_raw_frame_sink(Some(raw.sink()));
                self.raw = Some(raw);
                self.view.raw_start_error = None;
            }
            Err(error) => {
                self.view.raw_start_error = Some(format!("Raw frames did not start: {error}"));
            }
        }
    }

    fn list(&self) -> Task<Message> {
        Task::perform(
            list_off_thread(self.dirs.recordings.clone()),
            Message::Listed,
        )
    }

    fn accept_listing(&mut self, result: Result<Vec<RecordingInfo>, String>) {
        match result {
            Ok(mut recordings) => {
                sort_newest_first(&mut recordings);
                self.view.recordings = recordings;
                self.view.list_error = None;
            }
            Err(error) => self.view.list_error = Some(error),
        }
    }
}

/// Runs `work` on its own thread. If the thread cannot be created, `work` is
/// dropped here, which still lets the writer seal its files in the background.
fn retire(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new()
        .name("recording-retire".to_string())
        .spawn(work)
    {
        log::error!("Could not stop recording in the background: {error}");
    }
}

/// Resolves when the background shutdown has finished, or has been abandoned.
async fn wait_until_sealed(done: Receiver<()>) {
    let _ = tokio::task::spawn_blocking(move || done.recv()).await;
}

async fn list_off_thread(dir: PathBuf) -> Result<Vec<RecordingInfo>, String> {
    tokio::task::spawn_blocking(move || recorder::list_recordings(&dir).map_err(|e| e.to_string()))
        .await
        .map_err(|e| format!("Listing recordings failed: {e}"))?
}

/// Newest recording first. Recordings without a start time sort last.
pub fn sort_newest_first(recordings: &mut [RecordingInfo]) {
    recordings.sort_by(|a, b| b.start.cmp(&a.start).then_with(|| b.path.cmp(&a.path)));
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use exchange::adapter::{Exchange, StreamKind};
    use exchange::unit::{Price, Qty};
    use exchange::{Ticker, TickerInfo, Trade, UnixMs, UpdateCoverage, UpdateMeta};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) struct TempDir(pub(crate) PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "flowsurface-recording-{name}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub(crate) fn dirs(&self) -> Dirs {
            Dirs {
                recordings: self.0.join("recordings"),
                raw: self.0.join("raw_frames"),
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn ticker_info() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    pub(crate) fn trade_event(offset_ms: u64) -> exchange::Event {
        let at = UnixMs::new(1_700_000_040_000 + offset_ms);
        let meta = UpdateMeta::new(
            1,
            ticker_info(),
            at,
            at,
            Some(offset_ms),
            None,
            UpdateCoverage::Complete,
        );
        exchange::Event::TradesReceived(
            StreamKind::Trades {
                ticker_info: ticker_info(),
            },
            at,
            vec![Trade::native(
                at,
                false,
                Price::from_f64(100.0),
                Qty::from_f64(0.5),
            )]
            .into_boxed_slice(),
            meta,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{TempDir, ticker_info, trade_event};
    use super::*;
    use exchange::UnixMs;

    fn info(instrument_path: &str, start: Option<u64>) -> RecordingInfo {
        RecordingInfo {
            path: PathBuf::from(instrument_path),
            instrument: ticker_info().instrument_id(),
            segment_id: 0,
            start: start.map(UnixMs::new),
            end: None,
            size: 0,
            events: 0,
            first_sequence: None,
            last_sequence: None,
        }
    }

    fn enabled_settings() -> RecordingSettings {
        RecordingSettings {
            enabled: true,
            ..RecordingSettings::default()
        }
    }

    #[test]
    fn toggle_changes_settings_and_view_and_back() {
        let temp = TempDir::new("toggle");
        let mut control = RecordingControl::with_dirs(RecordingSettings::default(), temp.dirs());
        assert!(!control.settings().enabled);
        assert!(!control.view().recording);

        let _ = control.update(Message::ToggleRecording);
        assert!(control.settings().enabled);
        assert!(control.view().recording);

        let _ = control.update(Message::ToggleRecording);
        assert!(!control.settings().enabled);
        assert!(!control.view().recording);
        control.shutdown();
    }

    #[test]
    fn raw_toggle_changes_settings_and_view_and_back() {
        let temp = TempDir::new("raw-toggle");
        let mut control = RecordingControl::with_dirs(RecordingSettings::default(), temp.dirs());

        let _ = control.update(Message::ToggleRawFrames);
        assert!(control.settings().raw_frames);
        assert!(control.view().raw_frames);
        assert!(control.view().raw_start_error.is_none());

        let deadline = Instant::now() + Duration::from_secs(5);
        while control.raw.is_none() && Instant::now() < deadline {
            let _ = control.tick(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            control.raw.is_some(),
            "raw capture starts in the background"
        );

        let _ = control.update(Message::ToggleRawFrames);
        assert!(!control.settings().raw_frames);
        assert!(!control.view().raw_frames);
        control.shutdown();
    }

    #[test]
    fn the_stop_signal_comes_once_the_recording_is_sealed() {
        let temp = TempDir::new("stop-sealed");
        let dirs = temp.dirs();
        let mut control = RecordingControl::with_dirs(enabled_settings(), dirs.clone());
        for offset in 0..50 {
            control.submit(&trade_event(offset));
        }
        let sealed = control
            .set_recording(false)
            .expect("a running recorder was stopped");
        sealed.recv().expect("the shutdown signal");
        let recordings = recorder::list_recordings(&dirs.recordings).unwrap();
        assert_eq!(recordings.len(), 1);
        assert!(recordings[0].events >= 50);
    }

    #[test]
    fn events_reach_a_recording_file_in_the_temporary_directory() {
        let temp = TempDir::new("stream");
        let dirs = temp.dirs();
        let control_settings = enabled_settings();
        let mut control = RecordingControl::with_dirs(control_settings, dirs.clone());

        for offset in 0..50 {
            control.submit(&trade_event(offset));
        }
        control.shutdown();

        let recordings = recorder::list_recordings(&dirs.recordings).unwrap();
        assert_eq!(recordings.len(), 1, "one instrument, one sealed segment");
        let recording = &recordings[0];
        assert_eq!(recording.instrument, ticker_info().instrument_id());
        assert!(recording.events >= 50, "got {} events", recording.events);
        assert!(recording.size > 0);
        assert!(recording.start.is_some());
    }

    #[test]
    fn submit_does_nothing_while_recording_is_off() {
        let temp = TempDir::new("off");
        let dirs = temp.dirs();
        let mut control = RecordingControl::with_dirs(RecordingSettings::default(), dirs.clone());
        control.submit(&trade_event(0));
        control.shutdown();
        let recordings = recorder::list_recordings(&dirs.recordings).unwrap();
        assert!(recordings.is_empty());
    }

    #[test]
    fn listing_is_newest_first_and_unknown_starts_last() {
        let mut recordings = vec![
            info("rec-a.jsonl", Some(1_000)),
            info("rec-none.jsonl", None),
            info("rec-c.jsonl", Some(3_000)),
            info("rec-b.jsonl", Some(2_000)),
        ];
        sort_newest_first(&mut recordings);
        let order: Vec<_> = recordings
            .iter()
            .map(|r| r.path.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            order,
            vec![
                "rec-c.jsonl",
                "rec-b.jsonl",
                "rec-a.jsonl",
                "rec-none.jsonl"
            ]
        );
    }

    #[test]
    fn accepted_listing_is_stored_newest_first() {
        let temp = TempDir::new("accept");
        let mut control = RecordingControl::with_dirs(RecordingSettings::default(), temp.dirs());
        let _ = control.update(Message::Listed(Ok(vec![
            info("old.jsonl", Some(10)),
            info("new.jsonl", Some(20)),
        ])));
        let paths: Vec<_> = control
            .view()
            .recordings
            .iter()
            .map(|r| r.path.clone())
            .collect();
        assert_eq!(
            paths,
            vec![PathBuf::from("new.jsonl"), PathBuf::from("old.jsonl")]
        );
        assert!(control.view().list_error.is_none());

        let _ = control.update(Message::Listed(Err("disk gone".to_string())));
        assert_eq!(control.view().list_error.as_deref(), Some("disk gone"));
    }

    #[test]
    fn tick_refreshes_at_most_once_per_interval() {
        let temp = TempDir::new("tick");
        let mut control = RecordingControl::with_dirs(RecordingSettings::default(), temp.dirs());
        let start = Instant::now();
        let _ = control.tick(start);
        let first = control.refreshed_at;
        let _ = control.tick(start + Duration::from_millis(400));
        assert_eq!(
            control.refreshed_at, first,
            "no refresh inside the interval"
        );
        let _ = control.tick(start + REFRESH_INTERVAL);
        assert_ne!(control.refreshed_at, first);
    }
}
