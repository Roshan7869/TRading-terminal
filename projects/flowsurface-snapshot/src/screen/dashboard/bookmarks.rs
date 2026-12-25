//! Bookmarks in the Replay drawer: a label on a recorded event, kept in the
//! sidecar file of the recording that holds the event.
//!
//! Saves run on a blocking worker, one batch at a time. A batch carries the
//! full bookmark list of each file as it was when the change was made. A newer
//! change replaces the queued list for its file, so the last change is the last
//! one written, even when an add and a delete arrive during one save.

use super::{Dashboard, Message};
use crate::style;

use data::replay::{
    ReplayPlayer, SegmentHeader,
    bookmarks::{MAX_BOOKMARKS_PER_FILE, ReplayBookmark, load_bookmarks, save_bookmarks},
};
use iced::{
    Alignment, Element, Length, Task,
    widget::{button, column, container, row, scrollable, text, text_input},
};
use std::collections::BTreeMap;
use std::path::PathBuf;

const LIST_HEIGHT: f32 = 120.0;

/// Bookmarks of the recordings in one import, read when the import runs.
#[derive(Debug, Clone, Default)]
pub struct BookmarkImport {
    entries: Vec<ReplayBookmark>,
    /// The file that holds each segment. Empty for the demo fixture.
    files: BTreeMap<u64, PathBuf>,
    /// Files that are never overwritten, with the reason: their sidecar could
    /// not be read, or it holds bookmarks of other segments.
    locked: BTreeMap<PathBuf, String>,
    /// Imported files whose first line is not a segment header.
    unmapped: usize,
    errors: Vec<String>,
}

/// Full bookmark list of each file to write.
pub(super) type WriteJob = Vec<(PathBuf, Vec<ReplayBookmark>)>;

#[derive(Debug, Clone)]
pub struct SaveOutcome {
    path: PathBuf,
    error: Option<String>,
}

#[derive(Default)]
pub(super) struct BookmarkState {
    pub(super) entries: Vec<ReplayBookmark>,
    pub(super) label_input: String,
    /// Error from the last add, delete or import.
    error: Option<String>,
    /// Last save error per file; cleared once that file saves.
    save_errors: BTreeMap<PathBuf, String>,
    files: BTreeMap<u64, PathBuf>,
    locked: BTreeMap<PathBuf, String>,
    unmapped: usize,
    write_in_flight: bool,
    pending: BTreeMap<PathBuf, Vec<ReplayBookmark>>,
}

fn sort_key(bookmark: &ReplayBookmark) -> (exchange::UnixMs, u64, u64) {
    (bookmark.time, bookmark.segment_id, bookmark.sequence)
}

impl BookmarkState {
    /// The state that outlives one loaded recording: saves still queued or
    /// running, and their errors. Everything else belongs to the recording.
    pub(super) fn carry_over(&mut self) -> Self {
        Self {
            save_errors: std::mem::take(&mut self.save_errors),
            write_in_flight: std::mem::take(&mut self.write_in_flight),
            pending: std::mem::take(&mut self.pending),
            ..Self::default()
        }
    }

    pub(super) fn attach(&mut self, import: BookmarkImport) {
        self.entries = import.entries;
        self.files = import.files;
        self.locked = import.locked;
        self.unmapped = import.unmapped;
        self.label_input.clear();
        if !import.errors.is_empty() {
            self.error = Some(import.errors.join("; "));
        }
    }

    pub(super) fn target_at(&self, index: usize) -> Option<(u64, u64)> {
        self.entries
            .get(index)
            .map(|bookmark| (bookmark.segment_id, bookmark.sequence))
    }

    /// Adds `bookmark` in time order. Returns the save to start, if any.
    pub(super) fn add_bookmark(&mut self, bookmark: ReplayBookmark) -> Option<WriteJob> {
        if self.entries.len() >= MAX_BOOKMARKS_PER_FILE {
            self.error = Some(format!(
                "Not added: the limit is {MAX_BOOKMARKS_PER_FILE} bookmarks"
            ));
            return None;
        }
        if self.entries.contains(&bookmark) {
            self.error = Some("Not added: this event already has that bookmark".to_string());
            return None;
        }
        let segment_id = bookmark.segment_id;
        let key = sort_key(&bookmark);
        let at = self.entries.partition_point(|b| sort_key(b) <= key);
        self.entries.insert(at, bookmark);
        self.label_input.clear();
        self.error = None;
        self.queue_change(segment_id)
    }

    /// Removes the bookmark at `index`. Returns the save to start, if any.
    pub(super) fn delete_bookmark(&mut self, index: usize) -> Option<WriteJob> {
        if index >= self.entries.len() {
            return None;
        }
        let removed = self.entries.remove(index);
        self.error = None;
        self.queue_change(removed.segment_id)
    }

    /// Records a finished batch and starts the next queued one, if any.
    pub(super) fn finish_save(&mut self, outcomes: Vec<SaveOutcome>) -> Option<WriteJob> {
        self.write_in_flight = false;
        for outcome in outcomes {
            match outcome.error {
                Some(error) => {
                    self.save_errors.insert(outcome.path, error);
                }
                None => {
                    self.save_errors.remove(&outcome.path);
                }
            }
        }
        self.next_job()
    }

    fn queue_change(&mut self, segment_id: u64) -> Option<WriteJob> {
        if let Some(path) = self.files.get(&segment_id).cloned() {
            if let Some(reason) = self.locked.get(&path) {
                self.error = Some(format!("Not saved: {reason}"));
            } else {
                let snapshot = self
                    .entries
                    .iter()
                    .filter(|b| self.files.get(&b.segment_id) == Some(&path))
                    .cloned()
                    .collect();
                self.pending.insert(path, snapshot);
            }
        }
        self.next_job()
    }

    fn next_job(&mut self) -> Option<WriteJob> {
        if self.write_in_flight || self.pending.is_empty() {
            return None;
        }
        self.write_in_flight = true;
        Some(std::mem::take(&mut self.pending).into_iter().collect())
    }
}

/// Reads the bookmark files of the recordings in one import. Each file's
/// segment is read from its first line, so `texts[i]` must be the content of
/// `paths[i]`. Runs off the UI thread with the import.
pub(super) fn import_recording_bookmarks(paths: &[PathBuf], texts: &[String]) -> BookmarkImport {
    let mut import = BookmarkImport::default();
    for (path, text) in paths.iter().zip(texts) {
        let header = text
            .lines()
            .find(|line| !line.trim().is_empty())
            .and_then(SegmentHeader::from_jsonl_line);
        let Some(segment_id) = header.map(|h| h.segment_id) else {
            import.unmapped += 1;
            import
                .errors
                .push(format!("{} has no readable segment header", path.display()));
            continue;
        };
        if import.files.contains_key(&segment_id) {
            import.errors.push(format!(
                "Segment {segment_id} is in more than one file: its bookmarks are not saved"
            ));
            continue;
        }
        import.files.insert(segment_id, path.clone());

        match load_bookmarks(path) {
            Ok(bookmarks) => {
                let (mine, others): (Vec<_>, Vec<_>) = bookmarks
                    .into_iter()
                    .partition(|b| b.segment_id == segment_id);
                if !others.is_empty() {
                    let reason = format!(
                        "{} holds {} bookmark(s) for other segments and is not overwritten",
                        path.display(),
                        others.len()
                    );
                    import.errors.push(reason.clone());
                    import.locked.insert(path.clone(), reason);
                }
                import.entries.extend(mine);
            }
            Err(err) => {
                let reason = format!(
                    "bookmark file of {} could not be read ({err})",
                    path.display()
                );
                import
                    .errors
                    .push(format!("Bookmarks not loaded: {reason}"));
                import.locked.insert(path.clone(), reason);
            }
        }
    }
    import.entries.sort_by_key(sort_key);
    import
}

fn write_job(job: WriteJob) -> Vec<SaveOutcome> {
    job.into_iter()
        .map(|(path, bookmarks)| {
            let error = save_bookmarks(&path, &bookmarks)
                .err()
                .map(|err| format!("Not saved to {}: {err}", path.display()));
            SaveOutcome { path, error }
        })
        .collect()
}

/// Runs a save batch on the blocking worker and reports each file's outcome.
pub(super) fn write_task(job: Option<WriteJob>) -> Task<Message> {
    let Some(job) = job else {
        return Task::none();
    };
    let paths: Vec<PathBuf> = job.iter().map(|(path, _)| path.clone()).collect();
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || write_job(job))
                .await
                .unwrap_or_else(|err| {
                    paths
                        .into_iter()
                        .map(|path| SaveOutcome {
                            error: Some(format!(
                                "Not saved to {}: save worker failed ({err})",
                                path.display()
                            )),
                            path,
                        })
                        .collect()
                })
        },
        Message::ReplayBookmarksSaved,
    )
}

/// Note shown when the loaded recording has no file to save bookmarks to.
pub(super) fn unsaved_note(state: &BookmarkState) -> Option<&'static str> {
    if !state.files.is_empty() {
        return None;
    }
    if state.unmapped > 0 {
        return Some("Not saved: the file has no readable segment header");
    }
    Some("Not saved: demo recording")
}

impl Dashboard {
    /// Adds a bookmark at the player's position with the typed label.
    pub(super) fn replay_bookmark_add(&mut self) -> Option<WriteJob> {
        let Some((segment_id, sequence, time)) =
            self.replay.player().and_then(ReplayPlayer::position)
        else {
            self.replay.bookmarks.error =
                Some("Nothing to bookmark yet: no recorded event has been applied".to_string());
            return None;
        };
        let label = self.replay.bookmarks.label_input.clone();
        let bookmark = ReplayBookmark::new(segment_id, sequence, time, &label);
        self.replay.bookmarks.add_bookmark(bookmark)
    }

    /// Jumps to a bookmark through the same seek path as the seek input.
    pub(super) fn replay_bookmark_go_to(&mut self, index: usize) {
        if let Some((segment_id, sequence)) = self.replay.bookmarks.target_at(index) {
            self.replay_seek_to_event(segment_id, sequence);
        }
    }
}

pub(super) fn bookmark_panel(state: &BookmarkState, can_add: bool) -> Element<'_, Message> {
    let label_input = text_input("Bookmark label (optional)...", &state.label_input)
        .on_input(Message::ReplayBookmarkLabelChanged)
        .on_submit(Message::ReplayBookmarkAdd)
        .style(|theme, status| style::validated_text_input(theme, status, true))
        .size(style::text_size::SMALL)
        .width(Length::Fixed(240.0));
    let add_btn = button(text("Add bookmark").size(style::text_size::SMALL))
        .on_press_maybe(can_add.then_some(Message::ReplayBookmarkAdd));

    let mut panel = column![
        row![label_input, add_btn]
            .align_y(Alignment::Center)
            .spacing(6)
    ]
    .spacing(4);

    if let Some(note) = unsaved_note(state) {
        panel = panel.push(text(note).size(style::text_size::TINY));
    }

    if !state.entries.is_empty() {
        let mut rows = column![].spacing(2);
        for (index, bookmark) in state.entries.iter().enumerate() {
            let label = if bookmark.label.is_empty() {
                "(no label)"
            } else {
                bookmark.label.as_str()
            };
            rows = rows.push(
                row![
                    text(super::recording::format_local_start(Some(bookmark.time)))
                        .size(style::text_size::SMALL)
                        .width(Length::FillPortion(2)),
                    text(label)
                        .size(style::text_size::SMALL)
                        .width(Length::FillPortion(4)),
                    button(text("Go to").size(style::text_size::SMALL))
                        .on_press(Message::ReplayBookmarkGoTo(index)),
                    button(text("Delete").size(style::text_size::SMALL))
                        .on_press(Message::ReplayBookmarkDelete(index)),
                ]
                .align_y(Alignment::Center)
                .spacing(6),
            );
        }
        panel = panel.push(
            container(scrollable(rows.padding(iced::Padding::ZERO.right(14))))
                .max_height(LIST_HEIGHT),
        );
    }

    if let Some(error) = &state.error {
        panel = panel.push(text(error.as_str()).size(style::text_size::SMALL));
    }
    for error in state.save_errors.values() {
        panel = panel.push(text(error.as_str()).size(style::text_size::SMALL));
    }
    panel.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::test_support::TempDir;
    use crate::screen::dashboard::replay;
    use crate::window;
    use data::replay::{
        HistoryKind, NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplaySegment,
        bookmark_path, bookmarks::ReplayBookmark,
    };
    use exchange::{
        Ticker, TickerInfo, Trade, UnixMs, UpdateCoverage, UpdateMeta,
        adapter::Exchange,
        unit::{Price, Qty},
    };
    use std::fs;

    const T0: u64 = 1_700_000_040_000;

    fn ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn record_trade(recorder: &mut ReplayRecorder, t_ms: u64) {
        let ticker = ticker();
        let at = UnixMs::from_millis(t_ms);
        let meta = UpdateMeta::new(
            1,
            ticker,
            at,
            at,
            Some(t_ms),
            None,
            UpdateCoverage::Complete,
        );
        recorder
            .record(NormalizedEvent::trade(
                ticker.instrument_id(),
                meta,
                Trade::native(at, false, Price::from_f64(64_000.0), Qty::from_f64(0.5)),
                Some(at),
            ))
            .expect("record trade");
    }

    /// File A holds segment 1 with sequences 1..=3 (sequences 2 and 3 share a
    /// timestamp). File B holds segment 2 with sequences 4..=5, contiguous with A.
    fn write_two_files(dirs: &TempDir) -> (PathBuf, PathBuf) {
        let instrument = ticker().instrument_id();
        let mut first = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder a");
        record_trade(&mut first, T0 + 1_000);
        record_trade(&mut first, T0 + 2_000);
        record_trade(&mut first, T0 + 2_000);
        let mut second = ReplayRecorder::new(
            ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
                .with_first_sequence(4),
        )
        .expect("recorder b");
        record_trade(&mut second, T0 + 3_000);
        record_trade(&mut second, T0 + 4_000);

        let a = dirs.0.join("a").join("BTCUSDT-a.jsonl");
        let b = dirs.0.join("b").join("BTCUSDT-b.jsonl");
        for (path, segment) in [(&a, first.finish_segment()), (&b, second.finish_segment())] {
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            write_segment(path, &segment);
        }
        (a, b)
    }

    fn write_segment(path: &PathBuf, segment: &ReplaySegment) {
        fs::write(path, segment.to_jsonl().expect("jsonl")).expect("write recording");
    }

    fn load_files(dash: &mut Dashboard, main: window::Id, paths: &[PathBuf]) {
        let bundle = replay::import_jsonl_files_blocking(paths).expect("import");
        dash.load_imported_replay_bundle(main, bundle)
            .expect("load replay");
    }

    /// Runs save batches synchronously, the way the worker would, until none is queued.
    fn flush(dash: &mut Dashboard, mut job: Option<WriteJob>) {
        while let Some(current) = job {
            job = dash.replay.bookmarks.finish_save(write_job(current));
        }
    }

    fn add_labelled(dash: &mut Dashboard, label: &str) {
        dash.replay.bookmarks.label_input = label.to_string();
        let job = dash.replay_bookmark_add();
        flush(dash, job);
    }

    fn position(dash: &Dashboard) -> Option<(u64, u64, u64)> {
        dash.replay
            .player()
            .and_then(ReplayPlayer::position)
            .map(|(seg, seq, t)| (seg, seq, t.as_u64()))
    }

    #[test]
    fn add_go_to_and_delete_work_across_two_files() {
        let dirs = TempDir::new("bookmarks-two-files");
        let (a, b) = write_two_files(&dirs);
        let main = window::Id::unique();
        let mut dash = Dashboard::orderflow();
        load_files(&mut dash, main, &[a.clone(), b.clone()]);

        assert_eq!(dash.replay.bookmarks.files.get(&1), Some(&a));
        assert_eq!(dash.replay.bookmarks.files.get(&2), Some(&b));
        assert!(!dash.replay.bookmarks.files.is_empty());
        assert!(dash.replay.bookmarks.entries.is_empty());

        dash.replay_seek(UnixMs::from_millis(T0 + 2_000));
        assert_eq!(position(&dash), Some((1, 3, T0 + 2_000)));
        add_labelled(&mut dash, "  first\u{7}  ");

        dash.replay_seek(UnixMs::from_millis(T0 + 4_000));
        assert_eq!(position(&dash), Some((2, 5, T0 + 4_000)));
        add_labelled(&mut dash, "late");

        assert_eq!(load_bookmarks(&a).expect("a").len(), 1);
        assert_eq!(load_bookmarks(&b).expect("b")[0].label, "late");

        dash.replay_bookmark_go_to(0);
        assert_eq!(position(&dash), Some((1, 3, T0 + 2_000)));
        assert!(dash.replay.error.is_none());

        dash.replay_bookmark_go_to(1);
        assert_eq!(position(&dash), Some((2, 5, T0 + 4_000)));

        let job = dash.replay.bookmarks.delete_bookmark(1);
        flush(&mut dash, job);
        assert!(load_bookmarks(&b).expect("b after delete").is_empty());
        assert!(
            !bookmark_path(&b).exists(),
            "an empty list removes the sidecar"
        );
        assert_eq!(load_bookmarks(&a).expect("a after delete").len(), 1);
        assert_eq!(dash.replay.bookmarks.entries.len(), 1);
    }

    #[test]
    fn go_to_same_timestamp_events_lands_on_each_bookmarked_event() {
        let dirs = TempDir::new("bookmarks-same-time");
        let (a, _b) = write_two_files(&dirs);
        let main = window::Id::unique();
        let mut dash = Dashboard::orderflow();
        load_files(&mut dash, main, std::slice::from_ref(&a));

        let t = T0 + 2_000;
        let second = ReplayBookmark::new(1, 2, UnixMs::from_millis(t), "second");
        let third = ReplayBookmark::new(1, 3, UnixMs::from_millis(t), "third");
        let job = dash.replay.bookmarks.add_bookmark(third);
        flush(&mut dash, job);
        let job = dash.replay.bookmarks.add_bookmark(second);
        flush(&mut dash, job);
        assert_eq!(
            dash.replay.bookmarks.entries[0].sequence, 2,
            "time, then sequence"
        );

        dash.replay_bookmark_go_to(0);
        assert_eq!(position(&dash), Some((1, 2, t)));
        assert_eq!(dash.replay.player().map(ReplayPlayer::cursor), Some(2));

        dash.replay_bookmark_go_to(1);
        assert_eq!(position(&dash), Some((1, 3, t)));
        assert_eq!(dash.replay.player().map(ReplayPlayer::cursor), Some(3));
    }

    #[test]
    fn an_unreadable_header_is_not_reported_as_a_demo_recording() {
        let import = import_recording_bookmarks(
            &[PathBuf::from("/tmp/not-a-segment.jsonl")],
            &["not a segment header".to_string()],
        );
        let mut state = BookmarkState::default();
        state.attach(import);
        assert_eq!(
            unsaved_note(&state),
            Some("Not saved: the file has no readable segment header")
        );
    }

    #[test]
    fn demo_recording_keeps_bookmarks_in_memory() {
        let main = window::Id::unique();
        let mut dash = Dashboard::orderflow();
        dash.load_demo_replay_fixture(main).expect("demo fixture");
        dash.replay_seek(UnixMs::from_millis(T0 + 65_000));
        let before = position(&dash);

        add_labelled(&mut dash, "demo mark");
        assert_eq!(dash.replay.bookmarks.entries.len(), 1);
        assert!(dash.replay.bookmarks.pending.is_empty());
        assert!(dash.replay.bookmarks.error.is_none());
        assert_eq!(
            unsaved_note(&dash.replay.bookmarks),
            Some("Not saved: demo recording")
        );

        dash.replay_seek(UnixMs::from_millis(T0 + 90_000));
        dash.replay_bookmark_go_to(0);
        assert_eq!(position(&dash), before);
    }

    #[test]
    fn save_error_is_reported_and_keeps_the_list() {
        let dirs = TempDir::new("bookmarks-save-error");
        let (a, b) = write_two_files(&dirs);
        let main = window::Id::unique();
        let mut dash = Dashboard::orderflow();
        load_files(&mut dash, main, &[a.clone(), b.clone()]);

        // Removing B's folder makes its save fail while the recording stays loaded.
        fs::remove_dir_all(b.parent().expect("parent")).expect("remove folder");
        dash.replay_seek(UnixMs::from_millis(T0 + 4_000));
        add_labelled(&mut dash, "lost on disk");

        assert_eq!(
            dash.replay.bookmarks.entries.len(),
            1,
            "in-memory list is kept"
        );
        let error = dash
            .replay
            .bookmarks
            .save_errors
            .get(&b)
            .expect("save error recorded");
        assert!(error.starts_with("Not saved to "), "{error}");
        assert!(!dash.replay.bookmarks.save_errors.contains_key(&a));
    }

    #[test]
    fn unreadable_sidecar_is_reported_and_never_overwritten() {
        let dirs = TempDir::new("bookmarks-unreadable");
        let (a, _b) = write_two_files(&dirs);
        // A folder where the sidecar should be cannot be read as a file.
        fs::create_dir_all(bookmark_path(&a)).expect("sidecar as folder");
        let main = window::Id::unique();
        let mut dash = Dashboard::orderflow();
        load_files(&mut dash, main, std::slice::from_ref(&a));

        let error = dash
            .replay
            .bookmarks
            .error
            .clone()
            .expect("import error shown");
        assert!(error.contains("could not be read"), "{error}");

        dash.replay_seek(UnixMs::from_millis(T0 + 2_000));
        add_labelled(&mut dash, "kept");
        assert_eq!(dash.replay.bookmarks.entries.len(), 1);
        assert!(
            dash.replay
                .bookmarks
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Not saved"))
        );
        assert!(
            bookmark_path(&a).is_dir(),
            "the unreadable sidecar is left alone"
        );
    }

    #[test]
    fn quick_add_then_delete_finishes_with_the_latest_list_on_disk() {
        let dirs = TempDir::new("bookmarks-ordering");
        let (a, _b) = write_two_files(&dirs);
        let main = window::Id::unique();
        let mut dash = Dashboard::orderflow();
        load_files(&mut dash, main, std::slice::from_ref(&a));
        dash.replay_seek(UnixMs::from_millis(T0 + 2_000));

        // The first save is in flight while the next change arrives.
        dash.replay.bookmarks.label_input = "one".to_string();
        let first_job = dash.replay_bookmark_add().expect("first save starts");
        assert!(
            dash.replay.bookmarks.delete_bookmark(0).is_none(),
            "queued behind the first save"
        );
        dash.replay.bookmarks.label_input = "two".to_string();
        assert!(
            dash.replay_bookmark_add().is_none(),
            "queued behind the first save"
        );

        let next = dash.replay.bookmarks.finish_save(write_job(first_job));
        flush(&mut dash, next);

        let on_disk = load_bookmarks(&a).expect("sidecar");
        assert_eq!(on_disk, dash.replay.bookmarks.entries);
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[0].label, "two");
    }
}
