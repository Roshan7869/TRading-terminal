//! Recording controls and the recordings list, shown above the Replay transport.

use super::Message;
use super::replay::{
    MAX_REPLAY_IMPORT_FILE_BYTES, MAX_REPLAY_IMPORT_FILES, MAX_REPLAY_IMPORT_TOTAL_BYTES,
};
use crate::recording::{self, RecordingView};
use crate::style;

use data::recorder::RecordingInfo;
use exchange::UnixMs;
use iced::{
    Alignment, Element, Length,
    widget::{button, column, container, row, scrollable, text},
};
use std::path::PathBuf;

/// Recordings shown at once; the rest are reachable by scrolling past the newest.
const MAX_VISIBLE: usize = 20;
const LIST_HEIGHT: f32 = 160.0;
/// Largest pause between one recording's end and the next one's start that
/// still counts as the same session.
const SESSION_GAP_MS: u64 = 10_000;

/// `replay_loaded` hides the list, which would leave no room for the charts.
pub(super) fn recording_panel(view: &RecordingView, replay_loaded: bool) -> Element<'_, Message> {
    let record_label = if view.recording {
        "Stop recording"
    } else {
        "Record live data"
    };
    let status = text(status_line(view)).size(style::text_size::SMALL);
    let mut controls = row![
        button(text(record_label).size(style::text_size::SMALL))
            .style(move |theme, status| style::button::menu_body(theme, status, view.recording))
            .on_press(Message::Recording(recording::Message::ToggleRecording)),
        button(text("Raw frames").size(style::text_size::SMALL))
            .style(move |theme, status| style::button::menu_body(theme, status, view.raw_frames))
            .on_press(Message::Recording(recording::Message::ToggleRawFrames)),
    ]
    .align_y(Alignment::Center)
    .spacing(6);
    if replay_loaded {
        return controls.push(status).into();
    }

    controls = controls
        .push(
            button(text("Refresh").size(style::text_size::SMALL))
                .on_press(Message::Recording(recording::Message::Refresh)),
        )
        .push(status);
    column![controls, recordings_list(view)].spacing(4).into()
}

fn recordings_list(view: &RecordingView) -> Element<'_, Message> {
    if let Some(note) = list_note(view) {
        return text(note).size(style::text_size::SMALL).into();
    }

    let mut rows = column![].spacing(2);
    // The visible rows are the newest ones, so they are the first of the list.
    for (index, info) in visible_recordings(view).iter().enumerate() {
        rows = rows.push(recording_row(info, session_paths(&view.recordings, index)));
    }
    let list =
        scrollable(rows.padding(iced::Padding::ZERO.right(14))).height(Length::Fixed(LIST_HEIGHT));
    if view.recordings.len() > MAX_VISIBLE {
        column![
            list,
            text(format!(
                "Showing the newest {MAX_VISIBLE} of {} recordings",
                view.recordings.len()
            ))
            .size(style::text_size::TINY),
        ]
        .spacing(4)
        .into()
    } else {
        list.into()
    }
}

/// The recordings that get a row: the newest [`MAX_VISIBLE`].
fn visible_recordings(view: &RecordingView) -> &[RecordingInfo] {
    &view.recordings[..view.recordings.len().min(MAX_VISIBLE)]
}

/// Text shown in place of the list: an error, or the empty state.
fn list_note(view: &RecordingView) -> Option<String> {
    if let Some(error) = &view.list_error {
        return Some(format!("Could not read recordings: {error}"));
    }
    if view.recordings.is_empty() {
        return Some("No recordings yet".to_string());
    }
    None
}

/// The recording at `index` followed by the recordings that continue it: same
/// instrument, the next sequence, and a start close to the previous end. Stops
/// at the import limits. One entry means there is nothing to add.
fn session_paths(recordings: &[RecordingInfo], index: usize) -> Vec<PathBuf> {
    let Some(first) = recordings.get(index) else {
        return Vec::new();
    };
    let mut session = vec![first];
    let mut bytes = first.size;
    while session.len() < MAX_REPLAY_IMPORT_FILES {
        let last = session[session.len() - 1];
        let Some(next) = recordings.iter().find(|next| continues(last, next)) else {
            break;
        };
        if next.size > MAX_REPLAY_IMPORT_FILE_BYTES
            || bytes.saturating_add(next.size) > MAX_REPLAY_IMPORT_TOTAL_BYTES
        {
            break;
        }
        bytes += next.size;
        session.push(next);
    }
    session.iter().map(|info| info.path.clone()).collect()
}

fn continues(previous: &RecordingInfo, next: &RecordingInfo) -> bool {
    let next_sequence = matches!(
        (previous.last_sequence, next.first_sequence),
        (Some(last), Some(first)) if first == last.saturating_add(1)
    );
    let close = matches!(
        (previous.end, next.start),
        (Some(end), Some(start)) if start.as_u64().abs_diff(end.as_u64()) <= SESSION_GAP_MS
    );
    next.instrument == previous.instrument && next_sequence && close
}

fn recording_row(info: &RecordingInfo, session: Vec<PathBuf>) -> Element<'_, Message> {
    let duration = match (info.start, info.end) {
        (Some(start), Some(end)) => format_duration_ms(end.as_u64().saturating_sub(start.as_u64())),
        _ => "unknown".to_string(),
    };
    row![
        text(info.instrument.to_string())
            .size(style::text_size::SMALL)
            .width(Length::FillPortion(3)),
        text(format_local_start(info.start))
            .size(style::text_size::SMALL)
            .width(Length::FillPortion(3)),
        text(duration)
            .size(style::text_size::SMALL)
            .width(Length::FillPortion(2)),
        text(format_bytes(info.size))
            .size(style::text_size::SMALL)
            .width(Length::FillPortion(2)),
        container(load_buttons(info, session)).width(Length::Fixed(160.0)),
    ]
    .align_y(Alignment::Center)
    .spacing(6)
    .into()
}

fn load_buttons(info: &RecordingInfo, session: Vec<PathBuf>) -> Element<'_, Message> {
    let load = button(text("Load").size(style::text_size::SMALL))
        .on_press(Message::RecordingLoad(vec![info.path.clone()]));
    let mut buttons = row![load].spacing(6);
    if session.len() > 1 {
        buttons = buttons.push(
            button(text("Load session").size(style::text_size::SMALL))
                .on_press(Message::RecordingLoad(session)),
        );
    }
    buttons.into()
}

/// One line in plain words describing what recording is doing.
pub fn status_line(view: &RecordingView) -> String {
    let mut parts = Vec::new();
    if view.recording {
        let stats = &view.recorder;
        if stats.open_instruments == 0 && stats.events_written == 0 {
            parts.push("Waiting for live data".to_string());
        } else {
            parts.push(format!(
                "Recording {} · {}",
                plural(stats.open_instruments as u64, "instrument", "instruments"),
                format_bytes(stats.bytes_written)
            ));
        }
    } else {
        parts.push("Not recording".to_string());
    }

    if view.raw_frames && view.raw_start_error.is_none() {
        parts.push(format!(
            "Raw {} · {}",
            plural(view.raw.frames_written, "frame", "frames"),
            format_bytes(view.raw.bytes_written)
        ));
    }
    if view.recorder.dropped > 0 {
        parts.push(format!(
            "{} dropped",
            plural(view.recorder.dropped, "event", "events")
        ));
    }
    if let Some(error) = &view.recorder.last_error {
        parts.push(format!("Error: {error}"));
    }
    if let Some(error) = &view.raw_start_error {
        parts.push(error.clone());
    }
    parts.join(" · ")
}

fn plural(count: u64, singular: &str, plural: &str) -> String {
    let word = if count == 1 { singular } else { plural };
    format!("{count} {word}")
}

/// Binary units, one decimal place from kilobytes up.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

pub fn format_duration_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let (hours, minutes, seconds) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

pub(super) fn format_local_start(start: Option<UnixMs>) -> String {
    start
        .and_then(|start| i64::try_from(start.as_u64()).ok())
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|utc| {
            utc.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "unknown start".to_string())
}

#[cfg(test)]
mod tests {
    use super::super::{Dashboard, DrawerKind, replay};
    use super::*;
    use crate::recording::test_support::{TempDir, trade_event};
    use data::recorder::{Recorder, RecorderConfig, RecorderState, RecorderStats};
    use exchange::{Ticker, TickerInfo, adapter::Exchange};
    use std::fs;
    use std::path::PathBuf;

    fn recording_view(open: usize, bytes: u64) -> RecordingView {
        RecordingView {
            recording: true,
            recorder: RecorderStats {
                state: RecorderState::Recording,
                open_instruments: open,
                bytes_written: bytes,
                events_written: 1,
                ..RecorderStats::default()
            },
            ..RecordingView::default()
        }
    }

    #[test]
    fn status_line_reports_instruments_and_size() {
        let view = recording_view(3, 12_994_662); // about 12.4 MB
        assert_eq!(status_line(&view), "Recording 3 instruments · 12.4 MB");
    }

    #[test]
    fn status_line_singular_instrument() {
        let view = recording_view(1, 2048);
        assert_eq!(status_line(&view), "Recording 1 instrument · 2.0 KB");
    }

    #[test]
    fn status_line_adds_dropped_events_only_when_non_zero() {
        let mut view = recording_view(2, 0);
        assert!(!status_line(&view).contains("dropped"));

        view.recorder.dropped = 5;
        assert!(status_line(&view).ends_with("· 5 events dropped"));

        view.recorder.dropped = 1;
        assert!(status_line(&view).ends_with("· 1 event dropped"));
    }

    #[test]
    fn status_line_shows_last_error_when_there_is_one() {
        let mut view = recording_view(2, 0);
        view.recorder.last_error = Some("disk full".to_string());
        assert!(status_line(&view).ends_with("· Error: disk full"));
    }

    #[test]
    fn status_line_is_waiting_when_recording_has_no_data_yet() {
        let view = RecordingView {
            recording: true,
            ..RecordingView::default()
        };
        assert_eq!(status_line(&view), "Waiting for live data");
    }

    #[test]
    fn status_line_when_off_says_not_recording() {
        assert_eq!(status_line(&RecordingView::default()), "Not recording");
    }

    #[test]
    fn status_line_includes_raw_frames_while_capturing() {
        let mut view = RecordingView {
            raw_frames: true,
            ..RecordingView::default()
        };
        view.raw.frames_written = 1;
        view.raw.bytes_written = 1024 * 1024;
        assert_eq!(status_line(&view), "Not recording · Raw 1 frame · 1.0 MB");
    }

    #[test]
    fn byte_and_duration_formatting() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_duration_ms(45_000), "45s");
        assert_eq!(format_duration_ms(3 * 60_000 + 7_000), "3m 07s");
        assert_eq!(format_duration_ms(2 * 3_600_000 + 5 * 60_000), "2h 05m");
    }

    fn part(
        name: &str,
        symbol: &str,
        sequences: (u64, u64),
        times: (u64, u64),
        size: u64,
    ) -> RecordingInfo {
        let ticker = TickerInfo::new(
            Ticker::new(symbol, Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        RecordingInfo {
            path: PathBuf::from(name),
            instrument: ticker.instrument_id(),
            segment_id: 0,
            start: Some(UnixMs::new(times.0)),
            end: Some(UnixMs::new(times.1)),
            size,
            events: 10,
            first_sequence: Some(sequences.0),
            last_sequence: Some(sequences.1),
        }
    }

    fn numbered_recordings(count: u64) -> Vec<RecordingInfo> {
        let ticker = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        (0..count)
            .map(|i| RecordingInfo {
                path: PathBuf::from(format!("rec-{i}.jsonl")),
                instrument: ticker.instrument_id(),
                segment_id: i,
                start: Some(UnixMs::new(1_700_000_000_000 + i)),
                end: Some(UnixMs::new(1_700_000_060_000 + i)),
                size: 1024,
                events: 10,
                first_sequence: Some(1),
                last_sequence: Some(10),
            })
            .collect()
    }

    #[test]
    fn list_shows_at_most_twenty_rows() {
        let view = RecordingView {
            recordings: numbered_recordings(25),
            ..RecordingView::default()
        };
        let visible = visible_recordings(&view);
        assert_eq!(visible.len(), MAX_VISIBLE);
        assert_eq!(visible[0].path, PathBuf::from("rec-0.jsonl"));
        assert_eq!(list_note(&view), None);
    }

    #[test]
    fn empty_and_error_states_are_explicit() {
        let empty = RecordingView::default();
        assert_eq!(list_note(&empty).as_deref(), Some("No recordings yet"));

        let failed = RecordingView {
            list_error: Some("permission denied".to_string()),
            ..RecordingView::default()
        };
        assert_eq!(
            list_note(&failed).as_deref(),
            Some("Could not read recordings: permission denied")
        );
    }

    #[test]
    fn local_start_formats_a_timestamp() {
        assert_eq!(format_local_start(None), "unknown start");
        let formatted = format_local_start(Some(UnixMs::new(1_700_000_000_000)));
        assert_eq!(formatted.len(), "2023-11-14 22:13:20".len());
    }

    #[test]
    fn recorded_file_imports_through_the_replay_loader() {
        let temp = TempDir::new("import");
        let recorder = Recorder::start(RecorderConfig::new(temp.0.clone()));
        for offset in 0..20 {
            recorder.submit(&trade_event(offset));
        }
        recorder.shutdown();

        let recordings = data::recorder::list_recordings(&temp.0).unwrap();
        assert_eq!(recordings.len(), 1);
        replay::import_jsonl_files_blocking(&[recordings[0].path.clone()])
            .expect("a recording from the recorder must load through the Load button path");
    }

    #[test]
    fn load_passes_the_path_on_without_text_parsing() {
        let temp = TempDir::new("odd-path");
        let folder = temp.0.join("a \"quoted\", semi;colon");
        fs::create_dir_all(&folder).unwrap();
        let recorder = Recorder::start(RecorderConfig::new(folder.clone()));
        for offset in 0..20 {
            recorder.submit(&trade_event(offset));
        }
        recorder.shutdown();
        let recordings = data::recorder::list_recordings(&folder).unwrap();

        let main = crate::window::Id::unique();
        let mut dash = Dashboard::orderflow();
        let _ = dash.start_recording_import(vec![recordings[0].path.clone()]);
        let request_id = dash
            .replay_session()
            .pending_import_id()
            .expect("the import started");
        let result = replay::import_jsonl_files_blocking(&[recordings[0].path.clone()]);
        dash.complete_replay_jsonl_import(main, request_id, result);
        assert!(dash.replay_session().error.is_none());
        assert!(dash.replay_is_active());
    }

    #[test]
    fn load_session_names_the_following_recordings_of_the_same_instrument() {
        let a = part("a.jsonl", "BTCUSDT", (1, 10), (0, 60_000), 1);
        let b = part("b.jsonl", "BTCUSDT", (11, 20), (62_000, 120_000), 1);
        let recordings = vec![
            // Sequence continues, but the start is 80 s after b ends.
            part("c.jsonl", "BTCUSDT", (21, 30), (200_000, 260_000), 1),
            // Right place in the sequence, but another instrument.
            part("other.jsonl", "ETHUSDT", (21, 30), (121_000, 130_000), 1),
            b.clone(),
            a.clone(),
        ];
        assert_eq!(
            session_paths(&recordings, 3),
            [a.path.clone(), b.path.clone()]
        );
        assert_eq!(session_paths(&recordings, 2), std::slice::from_ref(&b.path));
        assert_eq!(session_paths(&recordings, 0), [PathBuf::from("c.jsonl")]);
    }

    #[test]
    fn load_session_stops_at_the_total_size_limit() {
        let a = part("a.jsonl", "BTCUSDT", (1, 10), (0, 60_000), 1);
        let b = part(
            "b.jsonl",
            "BTCUSDT",
            (11, 20),
            (62_000, 120_000),
            MAX_REPLAY_IMPORT_TOTAL_BYTES,
        );
        let recordings = vec![b, a];
        assert_eq!(session_paths(&recordings, 1), [PathBuf::from("a.jsonl")]);
    }

    #[test]
    fn replay_drawer_header_points_at_recording_not_this_build() {
        let dash = Dashboard::orderflow();
        let surface = dash
            .drawer_surfaces()
            .into_iter()
            .find(|surface| surface.kind == DrawerKind::Replay)
            .expect("replay surface");
        assert!(surface.availability.contains("Unavailable"));
        assert!(surface.availability.contains("record live data"));
        assert!(!surface.availability.contains("this build"));
    }

    #[test]
    fn recording_panel_renders_with_and_without_a_loaded_replay() {
        let mut dash = Dashboard::orderflow();
        dash.toggle_drawer(DrawerKind::Replay);
        let view = RecordingView::default();
        let main_window = crate::window::Id::unique();
        let alerts_file = std::env::temp_dir().join(format!("{}.json", uuid::Uuid::new_v4()));
        let intel = crate::market_intel::MarketIntel::new(reqwest::Client::new(), alerts_file);
        let _ = dash.workspace_drawer(main_window, &intel, &view);

        dash.load_demo_replay_fixture(main_window)
            .expect("demo fixture");
        let _ = dash.workspace_drawer(main_window, &intel, &view);
    }
}
