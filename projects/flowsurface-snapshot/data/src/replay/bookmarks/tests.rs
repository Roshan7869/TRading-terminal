use super::*;
use crate::replay::{
    HistoryKind, NormalizedEvent, PlaybackState, ReplayPlayerConfig, ReplayRecorder,
    ReplayRecorderConfig, ReplaySegment, ReplayStream,
};
use exchange::{
    Ticker, TickerInfo, Trade, UpdateCoverage, UpdateMeta,
    adapter::Exchange,
    depth::Depth,
    unit::{Price, Qty},
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Temporary directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "flowsurface-bookmarks-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn recording(&self) -> PathBuf {
        self.0.join("recording.jsonl")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ms(v: u64) -> UnixMs {
    UnixMs::from_millis(v)
}

fn test_ticker() -> TickerInfo {
    TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        0.1,
        0.001,
        None,
    )
}

fn player_config(ticker: TickerInfo) -> ReplayPlayerConfig {
    ReplayPlayerConfig::new(ticker)
}

fn meta(ticker: TickerInfo, time: u64, seq: u64, prev: Option<u64>) -> UpdateMeta {
    UpdateMeta::new(
        1,
        ticker,
        ms(time),
        ms(time),
        Some(seq),
        prev,
        UpdateCoverage::Complete,
    )
}

fn depth(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Depth {
    Depth {
        bids: bids
            .iter()
            .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
            .collect(),
        asks: asks
            .iter()
            .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
            .collect(),
    }
}

fn trade(ticker: TickerInfo, time: u64, seq: u64, price: f64) -> NormalizedEvent {
    let prev = seq.checked_sub(1).filter(|p| *p > 0);
    NormalizedEvent::trade(
        ticker.instrument_id(),
        meta(ticker, time, seq, prev),
        Trade::native(
            ms(time),
            seq.is_multiple_of(2),
            Price::from_f64(price),
            Qty::from_f64(0.5),
        ),
        Some(ms(time)),
    )
}

/// Two segments where events 2..=6 all share availability time 2_000ms.
/// Segment 1 holds seqs 1..=4 and segment 2 holds seqs 5..=7.
fn record_same_timestamp_segments() -> (TickerInfo, String, String) {
    let ticker = test_ticker();
    let instrument = ticker.instrument_id();

    let mut seg1 = ReplayRecorder::new(ReplayRecorderConfig::new(
        1,
        instrument,
        HistoryKind::FullDepthAndTrades,
    ))
    .expect("segment 1 recorder");
    seg1.record(NormalizedEvent::depth_snapshot(
        instrument,
        meta(ticker, 1_000, 1, None),
        &depth(&[(64000.0, 2.0)], &[(64001.0, 1.5)]),
        Some(ms(1_000)),
    ))
    .expect("snapshot");
    seg1.record(trade(ticker, 2_000, 2, 64001.0)).expect("t2");
    seg1.record(trade(ticker, 2_000, 3, 64001.5)).expect("t3");
    seg1.record(NormalizedEvent::depth_delta(
        instrument,
        meta(ticker, 2_000, 4, Some(3)),
        [(Price::from_f64(64000.0), Qty::from_f64(4.0))],
        [(Price::from_f64(64001.0), Qty::from_f64(1.0))],
        Some(ms(2_000)),
    ))
    .expect("delta4");
    let seg1_jsonl = seg1.finish_segment().to_jsonl().expect("serialize seg1");

    let mut seg2 = ReplayRecorder::new(
        ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
            .with_first_sequence(5),
    )
    .expect("segment 2 recorder");
    seg2.record(trade(ticker, 2_000, 5, 64002.0)).expect("t5");
    seg2.record(NormalizedEvent::depth_delta(
        instrument,
        meta(ticker, 2_000, 6, Some(5)),
        [(Price::from_f64(64000.0), Qty::from_f64(0.0))],
        [(Price::from_f64(64002.0), Qty::from_f64(2.5))],
        Some(ms(2_000)),
    ))
    .expect("delta6");
    seg2.record(trade(ticker, 3_000, 7, 64003.0)).expect("t7");
    let seg2_jsonl = seg2.finish_segment().to_jsonl().expect("serialize seg2");

    (ticker, seg1_jsonl, seg2_jsonl)
}

fn intact_player(ticker: TickerInfo, seg1: &str, seg2: &str) -> ReplayPlayer {
    let stream = ReplayStream::load_jsonl_segments([seg1, seg2]).expect("load stream");
    ReplayPlayer::new(stream, player_config(ticker)).expect("player")
}

fn bytes(player: &ReplayPlayer) -> Vec<u8> {
    player
        .snapshot()
        .to_canonical_bytes()
        .expect("canonical bytes")
}

/// `(segment_id, sequence)` of every recorded event in playback order.
const SAME_TS_EVENTS: [(u64, u64); 7] = [(1, 1), (1, 2), (1, 3), (1, 4), (2, 5), (2, 6), (2, 7)];

#[test]
fn every_event_is_reachable_and_matches_sequential_stepping() {
    let (ticker, seg1, seg2) = record_same_timestamp_segments();
    let mut reference = intact_player(ticker, &seg1, &seg2);

    assert_eq!(reference.position(), None);

    let mut same_timestamp = 0;
    for (index, (segment_id, sequence)) in SAME_TS_EVENTS.iter().enumerate() {
        reference.step_event().expect("step");
        let expected = reference.position().expect("position after step");
        assert_eq!((expected.0, expected.1), (*segment_id, *sequence));
        if expected.2 == ms(2_000) {
            same_timestamp += 1;
        }

        let mut jumped = intact_player(ticker, &seg1, &seg2);
        let applied = jumped
            .seek_to_event(*segment_id, *sequence)
            .expect("seek_to_event");
        assert_eq!(applied, index + 1);
        assert_eq!(jumped.cursor(), index + 1);
        assert_eq!(jumped.position(), Some(expected));
        assert_eq!(jumped.clock(), expected.2);
        assert_eq!(
            bytes(&jumped),
            bytes(&reference),
            "state after event {segment_id}/{sequence} differs from sequential stepping"
        );
    }
    // Five events share 2_000ms, so the jumps above land inside a group.
    assert_eq!(same_timestamp, 5);
}

#[test]
fn jump_inside_same_timestamp_group_then_step_and_advance_continue_correctly() {
    let (ticker, seg1, seg2) = record_same_timestamp_segments();

    // Reference: sequential stepping through seq 1 and 2 only.
    let mut reference = intact_player(ticker, &seg1, &seg2);
    reference.step_event().expect("step 1");
    reference.step_event().expect("step 2");

    let mut jumped = intact_player(ticker, &seg1, &seg2);
    jumped.seek_to_event(1, 2).expect("jump to seq 2");
    assert_eq!(bytes(&jumped), bytes(&reference));
    assert_eq!(jumped.clock(), ms(2_000));

    // Stepping continues through the rest of the 2_000ms group in order.
    for _ in 0..2 {
        jumped.step_event().expect("jumped step");
        reference.step_event().expect("reference step");
        assert_eq!(bytes(&jumped), bytes(&reference));
        assert_eq!(jumped.clock(), ms(2_000));
    }

    // Playing with a zero tick applies the rest of the group, as sequential playback would.
    jumped.play();
    reference.play();
    jumped.tick(0).expect("tick 0");
    reference.advance_to(ms(2_000)).expect("advance same time");
    assert_eq!(bytes(&jumped), bytes(&reference));

    // Advancing past the group continues to the next timestamp.
    jumped.advance_to(ms(3_000)).expect("advance jumped");
    reference.advance_to(ms(3_000)).expect("advance reference");
    assert_eq!(bytes(&jumped), bytes(&reference));
    assert_eq!(jumped.position(), Some((2, 7, ms(3_000))));
    assert_eq!(jumped.state(), PlaybackState::Completed);
}

#[test]
fn jump_while_paused_keeps_paused_and_jump_after_completion_pauses() {
    let (ticker, seg1, seg2) = record_same_timestamp_segments();
    let mut player = intact_player(ticker, &seg1, &seg2);

    player.seek_to_event(2, 7).expect("jump to last");
    player.play();
    player.advance_to(ms(3_000)).expect("play to end");
    assert_eq!(player.state(), PlaybackState::Completed);

    player.seek_to_event(1, 2).expect("jump back");
    assert_eq!(player.state(), PlaybackState::Paused);
    assert_eq!(player.clock(), ms(2_000));
    assert_eq!(player.position(), Some((1, 2, ms(2_000))));
}

#[test]
fn unknown_event_errors_and_leaves_player_unchanged() {
    let (ticker, seg1, seg2) = record_same_timestamp_segments();
    let mut player = intact_player(ticker, &seg1, &seg2);
    player.step_event().expect("step");
    player.step_event().expect("step");

    let before_bytes = bytes(&player);
    let before_cursor = player.cursor();
    let before_clock = player.clock();
    let before_position = player.position();

    // Unknown sequence, and a sequence that exists but in another segment.
    for (segment_id, sequence) in [(1, 99), (2, 2), (9, 1)] {
        let err = player
            .seek_to_event(segment_id, sequence)
            .expect_err("unknown event must fail");
        assert_eq!(
            err,
            ReplayError::UnknownEvent {
                segment_id,
                sequence
            }
        );
        assert_eq!(bytes(&player), before_bytes);
        assert_eq!(player.cursor(), before_cursor);
        assert_eq!(player.clock(), before_clock);
        assert_eq!(player.position(), before_position);
    }
}

#[test]
fn position_is_none_before_first_event_and_tracks_steps() {
    let (ticker, seg1, seg2) = record_same_timestamp_segments();
    let mut player = intact_player(ticker, &seg1, &seg2);
    assert_eq!(player.position(), None);
    player.step_event().expect("step");
    assert_eq!(player.position(), Some((1, 1, ms(1_000))));
}

/// Segment 2 is corrupted at its second event (seq 6), so only seq 5 survives
/// as a real event and a damage-gap placeholder sits after it.
fn damaged_player(ticker: TickerInfo, seg1: &str, seg2: &str) -> ReplayPlayer {
    let mut corrupt = ReplaySegment::from_jsonl_checked(seg2).expect("parse seg2");
    corrupt.events[1].checksum ^= 0x00ff_00ff;
    let corrupt_jsonl = corrupt.to_jsonl().expect("serialize corrupt seg2");
    ReplayPlayer::from_jsonl_segments_allow_damaged(
        [seg1, corrupt_jsonl.as_str()],
        player_config(ticker),
    )
    .expect("damaged stream loads")
}

#[test]
fn damage_gap_placeholder_is_not_addressable_and_position_skips_it() {
    let (ticker, seg1, seg2) = record_same_timestamp_segments();
    let mut reference = damaged_player(ticker, &seg1, &seg2);
    assert!(reference.has_stream_damage());

    // Stepping through the placeholder leaves position on the last real event.
    let total = reference.total_events();
    for _ in 0..total {
        reference.step_event().expect("step");
    }
    assert_eq!(reference.cursor(), total);
    assert_eq!(reference.position(), Some((2, 5, ms(2_000))));

    // The placeholder carries a synthetic sequence that must not resolve.
    let mut player = damaged_player(ticker, &seg1, &seg2);
    let err = player.seek_to_event(2, 6).expect_err("gap is not an event");
    assert!(matches!(err, ReplayError::UnknownEvent { .. }));

    // Jumping to the last real event after the gap matches sequential stepping.
    player.seek_to_event(2, 5).expect("jump to seq 5");
    let mut stepped = damaged_player(ticker, &seg1, &seg2);
    for _ in 0..5 {
        stepped.step_event().expect("step");
    }
    assert_eq!(stepped.position(), Some((2, 5, ms(2_000))));
    assert_eq!(bytes(&player), bytes(&stepped));
}

/// Trades-only recording with 2_100 events, grouped three to a timestamp, so
/// the reducers and at least two playback checkpoints (cursor 1_000, 2_000) exist.
fn record_long_trade_segment() -> (TickerInfo, String) {
    let ticker = test_ticker();
    let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
        1,
        ticker.instrument_id(),
        HistoryKind::FullDepthAndTrades,
    ))
    .expect("recorder");
    for i in 0..2_100u64 {
        let time = 1_000 + (i / 3) * 10;
        rec.record(trade(ticker, time, i + 1, 64000.0 + (i % 7) as f64))
            .expect("record trade");
    }
    let jsonl = rec.finish_segment().to_jsonl().expect("serialize");
    (ticker, jsonl)
}

#[test]
fn jump_through_checkpointed_rebuild_matches_sequential_stepping() {
    let (ticker, jsonl) = record_long_trade_segment();
    let load = || {
        let stream = ReplayStream::load_jsonl_segments([jsonl.as_str()]).expect("load");
        ReplayPlayer::new(stream, player_config(ticker)).expect("player")
    };

    // Playing to the end creates the checkpoints a later jump can start from.
    let mut player = load();
    player.play();
    player
        .advance_to(ms(1_000 + (2_099 / 3) * 10))
        .expect("play to end");
    assert!(
        player
            .checkpoints
            .nearest(1_499, HistoryKind::FullDepthAndTrades)
            .is_some_and(|c| c.cursor == 1_000),
        "checkpoint at cursor 1000 must exist for the jump to use"
    );

    // Target is the middle of a same-timestamp group: index 1498, cursor 1499.
    let mut reference = load();
    for _ in 0..1_499 {
        reference.step_event().expect("reference step");
    }
    player.seek_to_event(1, 1_499).expect("jump");
    assert_eq!(player.cursor(), 1_499);
    assert_eq!(bytes(&player), bytes(&reference));
    assert_eq!(player.position(), Some((1, 1_499, reference.clock())));

    player.step_event().expect("step after jump");
    reference.step_event().expect("reference step after");
    assert_eq!(bytes(&player), bytes(&reference));
}

#[test]
fn sidecar_round_trip_sorts_merges_and_empty_save_removes_file() {
    let dir = TempDir::new();
    let rec = dir.recording();
    let sidecar = super::super::bookmark_path(&rec);

    assert!(load_bookmarks(&rec).expect("missing is empty").is_empty());

    let input = vec![
        ReplayBookmark::new(2, 7, ms(3_000), "late"),
        ReplayBookmark::new(1, 2, ms(2_000), "same time b"),
        ReplayBookmark::new(1, 1, ms(2_000), "first"),
        ReplayBookmark::new(1, 2, ms(2_000), "same time b"),
        ReplayBookmark::new(1, 3, ms(2_000), ""),
    ];
    save_bookmarks(&rec, &input).expect("save");
    assert!(sidecar.exists());

    let loaded = load_bookmarks(&rec).expect("load");
    assert_eq!(
        loaded,
        vec![
            ReplayBookmark::new(1, 1, ms(2_000), "first"),
            ReplayBookmark::new(1, 2, ms(2_000), "same time b"),
            ReplayBookmark::new(1, 3, ms(2_000), ""),
            ReplayBookmark::new(2, 7, ms(3_000), "late"),
        ]
    );

    save_bookmarks(&rec, &[]).expect("empty save");
    assert!(!sidecar.exists());
    assert!(load_bookmarks(&rec).expect("load after clear").is_empty());
}

#[test]
fn corrupt_sidecar_is_an_error_and_is_kept_intact() {
    let dir = TempDir::new();
    let rec = dir.recording();
    let sidecar = super::super::bookmark_path(&rec);
    let garbage = b"{ this is not json".to_vec();
    fs::write(&sidecar, &garbage).expect("write garbage");

    assert_eq!(
        load_bookmarks(&rec).expect_err("corrupt").kind(),
        ErrorKind::InvalidData
    );
    let replacement = vec![ReplayBookmark::new(1, 1, ms(1), "x")];
    assert!(save_bookmarks(&rec, &replacement).is_err());
    assert!(save_bookmarks(&rec, &[]).is_err());
    assert_eq!(fs::read(&sidecar).expect("read back"), garbage);
}

#[test]
fn unknown_version_is_an_error_and_is_kept_intact() {
    let dir = TempDir::new();
    let rec = dir.recording();
    let sidecar = super::super::bookmark_path(&rec);
    let future = br#"{"version":2,"bookmarks":[],"extra":true}"#.to_vec();
    fs::write(&sidecar, &future).expect("write future");

    let err = load_bookmarks(&rec).expect_err("unknown version");
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(err.to_string().contains("version 2"), "{err}");
    assert!(save_bookmarks(&rec, &[ReplayBookmark::new(1, 1, ms(1), "x")]).is_err());
    assert_eq!(fs::read(&sidecar).expect("read back"), future);
}

#[test]
fn label_cleaning_trims_strips_control_characters_and_limits_length() {
    assert_eq!(clean_label("  a\tb\u{7}c\n  "), "abc");
    assert_eq!(clean_label("\u{0}\n   "), "");
    assert_eq!(clean_label(""), "");

    let long = "x".repeat(MAX_BOOKMARK_LABEL_CHARS + 25);
    assert_eq!(clean_label(&long).chars().count(), MAX_BOOKMARK_LABEL_CHARS);

    // Trailing spaces exposed by the cut are removed too.
    let spaced = format!("{} tail", "y".repeat(MAX_BOOKMARK_LABEL_CHARS - 1));
    assert!(!clean_label(&spaced).ends_with(' '));

    // Labels are cleaned on save and on load, not just by the constructor.
    let dir = TempDir::new();
    let rec = dir.recording();
    let raw = ReplayBookmark {
        segment_id: 1,
        sequence: 1,
        time: ms(1),
        label: format!("  hi\u{1b}there {long}  "),
    };
    save_bookmarks(&rec, &[raw]).expect("save");
    let loaded = load_bookmarks(&rec).expect("load");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].label.chars().count(), MAX_BOOKMARK_LABEL_CHARS);
    assert!(loaded[0].label.starts_with("hithere xxx"));
}

#[test]
fn save_enforces_the_per_file_limit_and_leaves_no_temporary_files() {
    let dir = TempDir::new();
    let rec = dir.recording();
    let many: Vec<ReplayBookmark> = (0..=MAX_BOOKMARKS_PER_FILE as u64)
        .map(|i| ReplayBookmark::new(1, i, ms(i), ""))
        .collect();
    let err = save_bookmarks(&rec, &many).expect_err("over limit");
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(!super::super::bookmark_path(&rec).exists());

    save_bookmarks(&rec, &many[..MAX_BOOKMARKS_PER_FILE]).expect("at limit");
    assert_eq!(
        load_bookmarks(&rec).expect("load").len(),
        MAX_BOOKMARKS_PER_FILE
    );

    let names: Vec<String> = fs::read_dir(&dir.0)
        .expect("list")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1, "only the sidecar must remain: {names:?}");
}
