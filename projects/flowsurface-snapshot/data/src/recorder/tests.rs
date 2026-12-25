use super::*;
use crate::replay::{ReplayPlayer, ReplayPlayerConfig, ReplayPlayerSnapshot, ReplayStream};
use crate::scanner::BarStatus;
use exchange::{Ticker, TickerInfo, Trade, adapter::Exchange};
use std::sync::atomic::AtomicUsize;

const T0: u64 = 1_700_000_040_000;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "flowsurface-recorder-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn files(&self, suffix: &str) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_str().unwrap().ends_with(suffix))
            .collect();
        files.sort();
        files
    }

    fn sealed(&self) -> Vec<String> {
        self.files(SEALED_SUFFIX)
            .iter()
            .map(|p| fs::read_to_string(p).unwrap())
            .collect()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ticker() -> TickerInfo {
    TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        0.1,
        0.001,
        None,
    )
}

fn at(offset: u64) -> UnixMs {
    UnixMs::new(T0 + offset)
}

fn meta(offset: u64, coverage: UpdateCoverage) -> UpdateMeta {
    UpdateMeta::new(
        1,
        ticker(),
        at(offset),
        at(offset),
        Some(offset),
        None,
        coverage,
    )
}

fn depth_stream() -> StreamKind {
    StreamKind::Depth {
        ticker_info: ticker(),
        depth_aggr: StreamTicksize::Client,
        push_freq: PushFrequency::ServerDefault,
    }
}

fn price(value: f64) -> Price {
    Price::from_f64(value)
}

fn book(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Depth {
    let side = |levels: &[(f64, f64)]| {
        levels
            .iter()
            .map(|&(p, q)| (price(p), Qty::from_f64(q)))
            .collect()
    };
    Depth {
        bids: side(bids),
        asks: side(asks),
    }
}

fn depth_on(stream: StreamKind, offset: u64, depth: &Depth, coverage: UpdateCoverage) -> Event {
    Event::DepthReceived(
        stream,
        at(offset),
        Arc::new(depth.clone()),
        meta(offset, coverage),
    )
}

fn depth_event(offset: u64, depth: &Depth) -> Event {
    depth_on(depth_stream(), offset, depth, UpdateCoverage::Complete)
}

fn trade_event(offset: u64, value: f64) -> Event {
    Event::TradesReceived(
        StreamKind::Trades {
            ticker_info: ticker(),
        },
        at(offset),
        vec![Trade::native(
            at(offset),
            false,
            price(value),
            Qty::from_f64(0.5),
        )]
        .into_boxed_slice(),
        meta(offset, UpdateCoverage::Complete),
    )
}

fn kline_stream() -> StreamKind {
    StreamKind::Kline {
        ticker_info: ticker(),
        timeframe: Timeframe::M1,
    }
}

/// `open` and `arrival` are offsets from `T0`, itself a minute boundary.
fn kline_event(open: u64, arrival: u64, close: f64) -> Event {
    let kline = Kline::new(
        at(open),
        100.0,
        110.0,
        90.0,
        close,
        exchange::Volume::TotalOnly(Qty::from_f64(2.0)),
        ticker().min_ticksize,
    );
    Event::KlineReceived(
        kline_stream(),
        kline,
        meta(arrival, UpdateCoverage::Complete),
    )
}

fn config(dir: &TempDir) -> RecorderConfig {
    RecorderConfig::new(&dir.0)
}

fn core(config: RecorderConfig) -> RecorderCore {
    RecorderCore::new(config, at(0))
}

fn feed(core: &mut RecorderCore, events: &[(u64, Event)]) {
    for (offset, event) in events {
        core.handle_event(event, at(*offset));
    }
}

fn segments(dir: &TempDir) -> Vec<ReplaySegment> {
    dir.sealed()
        .iter()
        .map(|text| ReplaySegment::from_jsonl_checked(text).expect("sealed segment loads"))
        .collect()
}

fn play(dir: &TempDir) -> (ReplayPlayer, ReplayPlayerSnapshot) {
    let stream = ReplayStream::load_jsonl_segments(dir.sealed()).expect("stream loads");
    let mut player = ReplayPlayer::new(stream, ReplayPlayerConfig::new(ticker())).expect("player");
    player.seek(UnixMs::new(u64::MAX / 2)).expect("seek");
    let snapshot = player.snapshot();
    (player, snapshot)
}

fn replayed_book(player: &ReplayPlayer) -> Depth {
    player.raw_depth().cloned().expect("book available")
}

fn assert_book(player: &ReplayPlayer, expected: &Depth) {
    let actual = replayed_book(player);
    assert_eq!(actual.bids, expected.bids);
    assert_eq!(actual.asks, expected.asks);
}

fn payloads(segments: &[ReplaySegment]) -> Vec<&'static str> {
    segments
        .iter()
        .flat_map(|s| &s.events)
        .map(|e| match e.event.payload {
            NormalizedEventPayload::DepthSnapshot { .. } => "snapshot",
            NormalizedEventPayload::DepthDelta { .. } => "delta",
            NormalizedEventPayload::Trade { .. } => "trade",
            NormalizedEventPayload::Bar {
                status: BarStatus::Forming,
                ..
            } => "forming",
            NormalizedEventPayload::Bar { .. } => "completed",
            NormalizedEventPayload::Gap { .. } => "gap",
        })
        .collect()
}

#[test]
fn record_then_replay_reproduces_book_trades_and_bars() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let first = book(&[(99.0, 1.0), (98.0, 2.0)], &[(101.0, 1.0), (102.0, 4.0)]);
    let second = book(&[(99.0, 3.0), (97.0, 1.0)], &[(102.0, 4.0), (103.0, 2.0)]);
    feed(
        &mut core,
        &[
            (100, depth_event(100, &first)),
            (200, trade_event(200, 101.0)),
            (300, kline_event(0, 300, 101.0)),
            (400, depth_event(400, &first)),
            (500, depth_event(500, &second)),
            (600, trade_event(600, 102.0)),
            (60_200, kline_event(60_000, 60_200, 104.0)),
        ],
    );
    core.seal_all(at(61_000));

    let segments = segments(&dir);
    assert_eq!(
        payloads(&segments),
        [
            "snapshot",
            "trade",
            "forming",
            "delta",
            "trade",
            "completed",
            "forming"
        ]
    );
    let (player, snapshot) = play(&dir);
    assert_book(&player, &second);
    assert_eq!(
        snapshot.trades.iter().map(|t| t.price).collect::<Vec<_>>(),
        [price(101.0), price(102.0)]
    );
    assert_eq!(snapshot.confirmed_bars.len(), 1);
    let bar = &snapshot.confirmed_bars[0];
    assert_eq!(bar.kline.time, at(0));
    assert_eq!(bar.kline.close, price(101.0));
    assert!(bar.availability_time >= at(60_000));
    assert!(snapshot.gap_markers.is_empty());
    assert_eq!(core.stats().events_written, 7);
    assert_eq!(core.stats().gaps, 0);
}

#[test]
fn bars_complete_with_a_slow_local_clock_and_without_a_successor() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    // The successor "arrives" 5 s before the first bar closes on this clock.
    feed(
        &mut core,
        &[
            (50_000, kline_event(0, 50_000, 101.0)),
            (55_000, kline_event(60_000, 55_000, 102.0)),
            (118_000, kline_event(60_000, 118_000, 103.0)),
        ],
    );
    core.tick(at(129_999));
    assert_eq!(core.stats().events_written, 4);
    core.tick(at(130_000));
    // A late repeat of a completed bar is ignored.
    core.handle_event(&kline_event(60_000, 130_100, 103.0), at(130_100));
    core.seal_all(at(131_000));

    assert_eq!(
        payloads(&segments(&dir)),
        ["forming", "completed", "forming", "forming", "completed"]
    );
    let (_, snapshot) = play(&dir);
    let closes: Vec<Price> = snapshot
        .confirmed_bars
        .iter()
        .map(|b| b.kline.close)
        .collect();
    assert_eq!(closes, [price(101.0), price(103.0)]);
}

#[test]
fn a_bar_whose_updates_stopped_early_is_not_completed() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    feed(&mut core, &[(10_000, kline_event(0, 10_000, 101.0))]);
    core.tick(at(600_000));
    core.seal_all(at(600_000));
    assert_eq!(payloads(&segments(&dir)), ["forming"]);
}

#[test]
fn disconnects_gapped_coverage_and_drops_become_gaps_followed_by_a_snapshot() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let first = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    let second = book(&[(99.0, 2.0)], &[(101.0, 1.0)]);
    let disconnected = Event::Disconnected(vec![depth_stream()].into(), "bye".into());

    // A disconnect before anything was recorded leaves nothing behind.
    core.handle_event(&disconnected, at(10));
    feed(&mut core, &[(100, depth_event(100, &first))]);
    core.handle_event(&disconnected, at(200));
    core.handle_event(&disconnected, at(201));
    feed(
        &mut core,
        &[
            (300, depth_event(300, &second)),
            (
                400,
                depth_on(depth_stream(), 400, &first, UpdateCoverage::Gapped),
            ),
            (500, depth_event(500, &first)),
        ],
    );
    core.record_drop(3, at(600));
    feed(&mut core, &[(700, depth_event(700, &second))]);

    core.seal_all(at(800));
    assert_eq!(
        payloads(&segments(&dir)),
        [
            "snapshot", "gap", "snapshot", "gap", "snapshot", "gap", "snapshot"
        ]
    );
    assert_eq!(core.stats().gaps, 3);
    let (player, snapshot) = play(&dir);
    assert_book(&player, &second);
    assert_eq!(snapshot.gap_markers.len(), 3);
}

#[test]
fn a_silent_depth_stream_is_recorded_as_a_gap() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let book_a = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    feed(
        &mut core,
        &[
            (0, depth_event(0, &book_a)),
            (40_000, depth_event(40_000, &book_a)),
        ],
    );
    core.seal_all(at(41_000));
    assert_eq!(payloads(&segments(&dir)), ["snapshot", "gap", "snapshot"]);
}

#[test]
fn one_depth_stream_is_recorded_per_instrument() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let coarse = StreamKind::Depth {
        ticker_info: ticker(),
        depth_aggr: StreamTicksize::ServerSide(exchange::TickMultiplier(10)),
        push_freq: PushFrequency::ServerDefault,
    };
    let fine_book = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    let coarse_book = book(&[(90.0, 5.0)], &[(110.0, 5.0)]);
    let other = |offset| depth_on(coarse, offset, &coarse_book, UpdateCoverage::Complete);
    feed(
        &mut core,
        &[
            (0, other(0)),
            // The finer stream takes over at once, and the coarse one is skipped.
            (100, depth_event(100, &fine_book)),
            (200, other(200)),
            // Once the finer one is quiet, the coarse one is taken again.
            (6_000, other(6_000)),
        ],
    );
    assert_eq!(core.stats().skipped_streams, 1);
    // A disconnect releases the pin immediately.
    feed(&mut core, &[(7_000, depth_event(7_000, &fine_book))]);
    core.handle_event(
        &Event::Disconnected(vec![depth_stream()].into(), String::new()),
        at(7_100),
    );
    feed(&mut core, &[(7_200, other(7_200))]);
    core.seal_all(at(8_000));
    assert_eq!(
        payloads(&segments(&dir)),
        [
            "snapshot", "snapshot", "snapshot", "snapshot", "gap", "snapshot"
        ]
    );
}

#[test]
fn ties_on_availability_keep_written_order() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let first = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    let second = book(&[(99.0, 2.0)], &[(101.0, 1.0)]);
    // A trade far ahead of the local clock, then depth with older exchange
    // times: all are clamped to one availability time.
    core.handle_event(&trade_event(5_000, 101.0), at(100));
    core.handle_event(&depth_event(100, &first), at(100));
    core.record_drop(1, at(150));
    core.handle_event(&depth_event(200, &second), at(200));
    core.seal_all(at(300));

    let segments = segments(&dir);
    let mut keys: Vec<(UnixMs, UnixMs, u64)> = segments[0]
        .events
        .iter()
        .map(|e| (e.event.availability_time, e.event.exchange_time, e.sequence))
        .collect();
    let written = keys.clone();
    keys.sort();
    assert_eq!(keys, written, "replay order equals written order");
    let (player, _) = play(&dir);
    assert_book(&player, &second);
}

#[test]
fn delta_encoding_round_trips_removed_and_added_levels() {
    let old = book(&[(1.0, 1.0), (2.0, 2.0), (3.0, 3.0), (5.0, 5.0)], &[]);
    let new = book(&[(0.5, 1.0), (2.0, 2.0), (3.0, 9.0), (4.0, 4.0)], &[]);
    let changes = diff_levels(&old.bids, &new.bids);
    assert_eq!(changes.len(), 5);
    assert_eq!(changes.iter().filter(|c| c.qty.is_zero()).count(), 2);
    let mut rebuilt = old.bids.clone();
    apply_levels(&mut rebuilt, &changes);
    assert_eq!(rebuilt, new.bids);
    assert!(diff_levels(&new.bids, &new.bids).is_empty());
}

/// Deterministic pseudo-random books: every state must replay exactly.
#[test]
fn every_replayed_delta_matches_the_source_book() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let mut seed = 7u64;
    let mut random = move |bound: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) % bound
    };
    let mut current = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    let mut states = Vec::new();
    for step in 1..=400u64 {
        for _ in 0..random(4) {
            let bid = price(90.0 + random(10) as f64);
            let ask = price(101.0 + random(10) as f64);
            let qty = Qty::from_f64(random(3) as f64);
            if qty.is_zero() {
                current.bids.remove(&bid);
                current.asks.remove(&ask);
            } else {
                current.bids.insert(bid, qty);
                current.asks.insert(ask, qty);
            }
        }
        core.handle_event(&depth_event(step * 500, &current), at(step * 500));
        states.push((step * 500, current.clone()));
    }
    core.seal_all(at(300_000));
    assert!(
        payloads(&segments(&dir))
            .iter()
            .filter(|p| **p == "snapshot")
            .count()
            >= 3
    );

    let stream = ReplayStream::load_jsonl_segments(dir.sealed()).unwrap();
    let mut player = ReplayPlayer::new(stream, ReplayPlayerConfig::new(ticker())).unwrap();
    for (offset, expected) in states {
        player.seek(at(offset)).unwrap();
        assert_book(&player, &expected);
    }
}

#[test]
fn segments_rotate_by_events_bytes_and_age_and_stay_contiguous() {
    for limit in ["events", "bytes", "age"] {
        let dir = TempDir::new();
        let mut settings = config(&dir);
        match limit {
            "events" => settings.max_segment_events = 3,
            "bytes" => settings.max_segment_bytes = 1_200,
            _ => settings.max_segment_age_ms = 250,
        }
        let mut core = core(settings);
        for step in 1..=10u64 {
            let quantity = step as f64;
            let current = book(&[(99.0, quantity)], &[(101.0, 1.0)]);
            core.handle_event(&depth_event(step * 100, &current), at(step * 100));
        }
        core.seal_all(at(2_000));

        let segments = segments(&dir);
        assert!(segments.len() > 2, "{limit}: {}", segments.len());
        for segment in &segments {
            assert!(
                matches!(
                    segment.events[0].event.payload,
                    NormalizedEventPayload::DepthSnapshot { .. }
                ),
                "{limit}: each segment starts with a full book"
            );
            // The incrementally computed footer equals the existing one.
            let resealed = ReplaySegment::seal(segment.header.clone(), segment.events.clone());
            assert_eq!(resealed.footer, segment.footer, "{limit}");
        }
        let (player, snapshot) = play(&dir);
        assert_book(&player, &book(&[(99.0, 10.0)], &[(101.0, 1.0)]));
        assert_eq!(snapshot.applied_event_count, 10, "{limit}");

        let listed = list_recordings(&dir.0).unwrap();
        assert_eq!(listed.len(), segments.len());
        assert_eq!(listed.iter().map(|r| r.events).sum::<u64>(), 10);
        assert_eq!(listed[0].instrument, ticker().instrument_id());
        assert_eq!(listed[0].start, Some(at(100)));
        assert_eq!(listed.last().unwrap().end, Some(at(1_000)));
    }
}

#[test]
fn a_crash_at_any_byte_offset_recovers() {
    let source = TempDir::new();
    let mut core_ = core(config(&source));
    for step in 1..=4u64 {
        let current = book(&[(99.0, step as f64)], &[(101.0, 1.0)]);
        core_.handle_event(&depth_event(step * 100, &current), at(step * 100));
    }
    core_.seal_all(at(1_000));
    let sealed = fs::read(&source.files(SEALED_SUFFIX)[0]).unwrap();
    let lines: Vec<usize> = sealed
        .iter()
        .enumerate()
        .filter_map(|(i, b)| (*b == b'\n').then_some(i))
        .collect();
    let name = file_stem(ticker().instrument_id(), at(0), 1);

    let dir = TempDir::new();
    for length in 1..=sealed.len() {
        for file in dir.files("") {
            fs::remove_file(file).unwrap();
        }
        fs::write(
            dir.0.join(format!("{name}{PARTIAL_SUFFIX}")),
            &sealed[..length],
        )
        .unwrap();
        let recovered = core(config(&dir));
        assert_eq!(recovered.stats().io_errors, 0, "offset {length}");
        assert!(dir.files(PARTIAL_SUFFIX).is_empty(), "offset {length}");

        // Events whose line is complete (the newline itself is not needed).
        let complete = lines
            .iter()
            .skip(1)
            .take(4)
            .filter(|&&n| length >= n)
            .count();
        if complete == 0 {
            assert_eq!(dir.files(CORRUPT_SUFFIX).len(), 1, "offset {length}");
            assert!(dir.files(SEALED_SUFFIX).is_empty(), "offset {length}");
            continue;
        }
        let segments = segments(&dir);
        let kinds = payloads(&segments);
        let footer_complete = length + 1 >= sealed.len();
        assert_eq!(
            kinds.len(),
            complete + usize::from(!footer_complete),
            "offset {length}: {kinds:?}"
        );
        assert_eq!(
            kinds.last() == Some(&"gap"),
            !footer_complete,
            "offset {length}"
        );
    }
}

#[test]
fn recovery_leaves_a_live_recorders_file_alone() {
    let dir = TempDir::new();
    let mut live = core(config(&dir));
    live.handle_event(&trade_event(100, 101.0), at(100));
    live.tick(at(200));
    let other = core(config(&dir));
    assert_eq!(other.stats().io_errors, 0);
    assert_eq!(dir.files(PARTIAL_SUFFIX).len(), 1);
    live.seal_all(at(300));
    assert_eq!(payloads(&segments(&dir)), ["trade"]);
}

#[test]
fn retention_removes_the_oldest_sealed_files_only() {
    let dir = TempDir::new();
    let mut settings = config(&dir);
    settings.max_segment_events = 1;
    let mut core = core(settings);
    for step in 1..=5u64 {
        core.handle_event(&trade_event(step * 100, 101.0), at(step * 100));
    }
    let foreign = dir.0.join("notes.jsonl");
    fs::write(&foreign, vec![b'x'; 100_000]).unwrap();
    let before = dir.files(SEALED_SUFFIX).len() - 1;
    assert_eq!(before, 4, "the fifth segment is still open");
    let oldest = list_recordings(&dir.0).unwrap()[0].path.clone();
    let sidecar = crate::replay::bookmark_path(&oldest);
    fs::write(&sidecar, "[]").unwrap();

    let size = list_recordings(&dir.0).unwrap()[0].size;
    core.config.retention.max_total_bytes = size * 3;
    core.apply_retention(at(1_000));
    let left = list_recordings(&dir.0).unwrap();
    assert!(left.len() < 3 && !left.is_empty(), "{}", left.len());
    assert!(!oldest.exists() && !sidecar.exists());
    assert_eq!(left.last().unwrap().start, Some(at(400)));
    assert!(foreign.exists());
    assert_eq!(dir.files(PARTIAL_SUFFIX).len(), 1);

    core.config.retention = RetentionLimits {
        max_total_bytes: u64::MAX,
        max_age_ms: 1_000,
    };
    core.apply_retention(at(10_000));
    assert!(list_recordings(&dir.0).unwrap().is_empty());
    assert!(foreign.exists());
    assert_eq!(dir.files(PARTIAL_SUFFIX).len(), 1);
}

#[test]
fn an_unwritable_folder_is_counted_and_never_panics() {
    let dir = TempDir::new();
    let blocker = dir.0.join("file");
    fs::write(&blocker, "x").unwrap();
    let mut core = core(RecorderConfig::new(blocker.join("recordings")));
    for step in 1..=3u64 {
        core.handle_event(&trade_event(step, 101.0), at(step));
    }
    core.tick(at(10));
    core.seal_all(at(10));
    let stats = core.stats();
    assert_eq!(stats.events_written, 0);
    assert_eq!(stats.rejected, 3);
    // One failure to create the folder and one to open; then backing off.
    assert_eq!(stats.io_errors, 2);
    assert_eq!(stats.state, RecorderState::BackingOff);
    assert!(stats.last_error.is_some());
}

#[test]
fn a_write_error_keeps_the_partial_and_resumes_with_contiguous_sequences() {
    let dir = TempDir::new();
    let mut core = core(config(&dir));
    core.handle_event(&trade_event(100, 101.0), at(100));
    core.tick(at(200));
    core.fail_segment(
        ticker().instrument_id(),
        &io::Error::other("disk full"),
        at(300),
    );
    core.handle_event(&trade_event(400, 101.0), at(400));
    assert_eq!(core.stats().rejected, 1);
    assert_eq!(dir.files(PARTIAL_SUFFIX).len(), 1);
    core.handle_event(&trade_event(9_000, 102.0), at(9_000));
    core.seal_all(at(9_100));

    assert_eq!(payloads(&segments(&dir)), ["trade", "gap", "gap", "trade"]);
    let (_, snapshot) = play(&dir);
    assert_eq!(snapshot.trades.len(), 2);
    assert!(dir.files(PARTIAL_SUFFIX).is_empty());
}

#[test]
fn queue_overflow_leaves_a_visible_gap() {
    let dir = TempDir::new();
    let mut settings = config(&dir);
    settings.queue_capacity = 2;
    let (sender, receiver) = sync_channel(settings.queue_capacity);
    let shared = Arc::new(Shared::default());
    let recorder = Recorder {
        sender: Some(sender),
        shared: Arc::clone(&shared),
        writer: None,
    };
    let now = UnixMs::now().as_u64() - T0;
    for _ in 0..5 {
        recorder.submit(&trade_event(now, 101.0));
    }
    assert_eq!(recorder.stats().dropped, 3);
    drop(recorder);
    run_writer(settings, &receiver, &shared);

    assert_eq!(payloads(&segments(&dir)), ["trade", "trade", "gap"]);
    assert_eq!(shared.stats().state, RecorderState::Stopped);
}

#[test]
fn the_threaded_handle_records_and_seals_on_shutdown() {
    let dir = TempDir::new();
    let recorder = Recorder::start(config(&dir));
    let now = UnixMs::now().as_u64() - T0;
    recorder.submit(&trade_event(now, 101.0));
    recorder.shutdown();
    assert_eq!(payloads(&segments(&dir)), ["trade"]);
}

/// Size of a synthetic 1000-level-per-side book at 10 updates/s. Run with
/// `cargo test -p flowsurface-data --release recorder_size -- --nocapture`.
#[test]
fn recorder_size_of_delta_and_snapshot_encoding() {
    let measure = |checkpoint_interval_ms: u64| {
        let dir = TempDir::new();
        let mut settings = config(&dir);
        settings.checkpoint_interval_ms = checkpoint_interval_ms;
        settings.max_segment_bytes = u64::MAX;
        let mut core = core(settings);
        let mut current = Depth::default();
        for level in 0..1000 {
            let quantity = Qty::from_f64(1.0 + f64::from(level % 17) * 0.125);
            current
                .bids
                .insert(price(64_000.0 - f64::from(level) * 0.1), quantity);
            current
                .asks
                .insert(price(64_000.1 + f64::from(level) * 0.1), quantity);
        }
        let updates = 1_200u64;
        let started = Instant::now();
        for step in 0..updates {
            // 40 changed levels a side per update, one in eight a removal.
            for change in 0..40u64 {
                let level = (step * 31 + change * 97) % 1000;
                let quantity = if change % 8 == 0 {
                    Qty::ZERO
                } else {
                    Qty::from_f64(1.0 + ((step + change) % 23) as f64 * 0.25)
                };
                let bid = price(64_000.0 - level as f64 * 0.1);
                let ask = price(64_000.1 + level as f64 * 0.1);
                if quantity.is_zero() {
                    current.bids.remove(&bid);
                    current.asks.remove(&ask);
                } else {
                    current.bids.insert(bid, quantity);
                    current.asks.insert(ask, quantity);
                }
            }
            core.handle_event(&depth_event(step * 100, &current), at(step * 100));
        }
        let elapsed = started.elapsed();
        core.seal_all(at(updates * 100));
        let stats = core.stats();
        (
            stats.bytes_written / stats.events_written,
            elapsed / updates as u32,
        )
    };
    let (full, full_time) = measure(0);
    let (delta, delta_time) = measure(60_000);
    println!(
        "bytes per event: full snapshots {full}, deltas with 60 s checkpoints {delta}; \
         time per update: {full_time:?} vs {delta_time:?}"
    );
    assert!(delta * 5 < full);
}

fn kline_event_in(open: u64, exchange: u64, arrival: u64, close: f64, generation: u64) -> Event {
    let kline = Kline::new(
        at(open),
        100.0,
        110.0,
        90.0,
        close,
        exchange::Volume::TotalOnly(Qty::from_f64(2.0)),
        ticker().min_ticksize,
    );
    let meta = UpdateMeta::new(
        generation,
        ticker(),
        at(exchange),
        at(arrival),
        Some(arrival),
        None,
        UpdateCoverage::Complete,
    );
    Event::KlineReceived(kline_stream(), kline, meta)
}

fn trade_batch(offset: u64, coverage: UpdateCoverage, generation: u64) -> Event {
    let meta = UpdateMeta::new(
        generation,
        ticker(),
        at(offset),
        at(offset),
        Some(offset),
        None,
        coverage,
    );
    Event::TradesReceived(
        StreamKind::Trades {
            ticker_info: ticker(),
        },
        at(offset),
        vec![Trade::native(
            at(offset),
            false,
            price(101.0),
            Qty::from_f64(0.5),
        )]
        .into_boxed_slice(),
        meta,
    )
}

#[test]
fn a_successor_completes_a_bar_only_when_adjacent_and_of_the_same_generation() {
    // A bar whose updates stopped early, then a bar two periods later.
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    feed(
        &mut core,
        &[
            (10_000, kline_event_in(0, 10_000, 10_000, 101.0, 1)),
            (180_000, kline_event_in(120_000, 180_000, 180_000, 102.0, 1)),
        ],
    );
    core.seal_all(at(181_000));
    assert_eq!(payloads(&segments(&dir)), ["forming", "gap", "forming"]);

    // The adjacent bar, but from another generation.
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    feed(
        &mut core,
        &[
            (10_000, kline_event_in(0, 10_000, 10_000, 101.0, 1)),
            (20_000, kline_event_in(60_000, 20_000, 20_000, 102.0, 2)),
        ],
    );
    core.seal_all(at(21_000));
    assert_eq!(payloads(&segments(&dir)), ["forming", "gap", "forming"]);
    let (_, snapshot) = play(&dir);
    assert!(snapshot.confirmed_bars.is_empty());
}

#[test]
fn a_fast_local_clock_does_not_complete_a_bar_early() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    // The exchange saw this update at 40 s; the local clock reads 18 s ahead.
    feed(
        &mut core,
        &[(58_000, kline_event_in(0, 40_000, 58_000, 101.0, 1))],
    );
    // Close at 60 s plus the 10 s grace is 70 s on the exchange clock, which
    // is 88 s locally.
    core.tick(at(70_000));
    assert_eq!(core.stats().events_written, 1);
    core.tick(at(88_000));
    core.seal_all(at(89_000));
    assert_eq!(payloads(&segments(&dir)), ["forming", "completed"]);
}

#[test]
fn a_silent_depth_stream_is_marked_once_by_tick_and_the_next_depth_is_a_snapshot() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    let book_a = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    feed(&mut core, &[(0, depth_event(0, &book_a))]);
    core.tick(at(10_000));
    assert_eq!(core.stats().gaps, 0);
    core.tick(at(40_000));
    core.tick(at(50_000));
    core.tick(at(60_000));
    assert_eq!(core.stats().gaps, 1);
    core.seal_all(at(61_000));
    assert_eq!(payloads(&segments(&dir)), ["snapshot", "gap"]);
    let (player, _) = play(&dir);
    assert!(player.raw_depth().is_none());

    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    feed(
        &mut core,
        &[
            (0, depth_event(0, &book_a)),
            (40_000, depth_event(40_000, &book_a)),
        ],
    );
    core.tick(at(50_000));
    feed(&mut core, &[(60_000, depth_event(60_000, &book_a))]);
    core.seal_all(at(61_000));
    assert_eq!(payloads(&segments(&dir)), ["snapshot", "gap", "snapshot"]);
    assert_eq!(core.stats().gaps, 1);
}

#[test]
fn a_gapped_trade_batch_writes_a_gap_and_the_next_depth_is_a_snapshot() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    let first = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    let second = book(&[(99.0, 2.0)], &[(101.0, 1.0)]);
    feed(
        &mut core,
        &[
            (100, depth_event(100, &first)),
            (200, depth_event(200, &second)),
            (300, trade_batch(300, UpdateCoverage::Gapped, 1)),
            (400, depth_event(400, &second)),
        ],
    );
    core.seal_all(at(500));
    assert_eq!(
        payloads(&segments(&dir)),
        ["snapshot", "delta", "gap", "trade", "snapshot"]
    );
    let (player, snapshot) = play(&dir);
    assert_book(&player, &second);
    assert_eq!(snapshot.gap_markers.len(), 1);
    assert!(player.ladder_trades().has_gap());
}

#[test]
fn trade_batches_from_a_new_generation_and_consecutive_gapped_batches_are_each_a_gap() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    feed(
        &mut core,
        &[
            (100, trade_batch(100, UpdateCoverage::Complete, 1)),
            (200, trade_batch(200, UpdateCoverage::Complete, 2)),
            (300, trade_batch(300, UpdateCoverage::Gapped, 2)),
            (400, trade_batch(400, UpdateCoverage::Gapped, 2)),
        ],
    );
    core.seal_all(at(500));
    assert_eq!(
        payloads(&segments(&dir)),
        ["trade", "gap", "trade", "gap", "trade", "gap", "trade"]
    );
    assert_eq!(core.stats().gaps, 3);
}

#[test]
fn trade_gaps_match_between_sequential_playback_and_a_checkpointed_seek() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    let first = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    feed(
        &mut core,
        &[
            (100, depth_event(100, &first)),
            (200, trade_batch(200, UpdateCoverage::Complete, 1)),
            (300, trade_batch(300, UpdateCoverage::Gapped, 1)),
            (400, trade_batch(400, UpdateCoverage::Complete, 1)),
            (60_200, kline_event(60_000, 60_200, 104.0)),
            (61_000, trade_batch(61_000, UpdateCoverage::Gapped, 1)),
            (62_000, trade_batch(62_000, UpdateCoverage::Complete, 1)),
        ],
    );
    core.seal_all(at(63_000));

    let stream = ReplayStream::load_jsonl_segments(dir.sealed()).expect("stream loads");
    let end = UnixMs::new(u64::MAX / 2);
    let mut sequential =
        ReplayPlayer::new(stream.clone(), ReplayPlayerConfig::new(ticker())).expect("player");
    sequential.play();
    let mut clock = 0;
    while sequential.clock() < end {
        clock += 1_000;
        sequential.tick(1_000).expect("tick");
        if clock > 120_000 {
            break;
        }
    }
    sequential.pump_until_idle();
    let mut seeking = ReplayPlayer::new(stream, ReplayPlayerConfig::new(ticker())).expect("player");
    seeking.seek(at(250)).expect("seek");
    seeking.seek(at(65_000)).expect("seek");
    seeking.pump_until_idle();
    sequential.seek(at(65_000)).expect("seek");
    sequential.pump_until_idle();
    assert!(sequential.ladder_trades().has_gap());
    assert_eq!(sequential.snapshot(), seeking.snapshot());
}

#[test]
fn a_snapshot_after_complete_depth_is_a_resync_gap_but_snapshot_only_streams_are_not() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    let first = book(&[(99.0, 1.0)], &[(101.0, 1.0)]);
    let second = book(&[(99.0, 2.0)], &[(101.0, 1.0)]);
    feed(
        &mut core,
        &[
            (100, depth_event(100, &first)),
            (200, depth_event(200, &second)),
            (
                300,
                depth_on(depth_stream(), 300, &first, UpdateCoverage::Snapshot),
            ),
        ],
    );
    core.seal_all(at(400));
    assert_eq!(
        payloads(&segments(&dir)),
        ["snapshot", "delta", "gap", "snapshot"]
    );

    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    feed(
        &mut core,
        &[
            (
                100,
                depth_on(depth_stream(), 100, &first, UpdateCoverage::Snapshot),
            ),
            (
                200,
                depth_on(depth_stream(), 200, &second, UpdateCoverage::Snapshot),
            ),
            (
                300,
                depth_on(depth_stream(), 300, &first, UpdateCoverage::Snapshot),
            ),
        ],
    );
    core.seal_all(at(400));
    assert_eq!(core.stats().gaps, 0);
    assert!(!payloads(&segments(&dir)).contains(&"gap"));
}

#[test]
fn a_leftover_partial_whose_recovery_fails_leaves_no_tmp_file() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    core.handle_event(&trade_event(100, 101.0), at(100));
    drop(core);
    let partial = dir.files(PARTIAL_SUFFIX).remove(0);
    // Make the sealed name unusable so the final rename fails.
    fs::create_dir(with_suffix(&partial, SEALED_SUFFIX)).unwrap();

    let core = RecorderCore::new(config(&dir), at(0));
    assert!(core.stats().io_errors >= 1);
    assert!(dir.files(".jsonl.tmp").is_empty());
    assert!(partial.exists());
}

#[test]
fn retention_expires_corrupt_and_stale_tmp_files_and_drops_them_before_good_recordings() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    core.handle_event(&trade_event(100, 101.0), at(100));
    core.seal_all(at(200));
    let good = dir.files(SEALED_SUFFIX).remove(0);
    let good_size = fs::metadata(&good).unwrap().len();
    let id = ticker().instrument_id();
    let junk = |start: u64, suffix: &str| {
        let path = dir
            .0
            .join(format!("{}{suffix}", file_stem(id, at(start), 7)));
        fs::write(&path, vec![b'x'; 1_000]).unwrap();
        path
    };
    let fresh_corrupt = junk(60_000, ".jsonl.corrupt");
    let stale_tmp = junk(0, ".jsonl.tmp");

    // Over the byte limit: junk goes first, the good recording stays.
    let mut settings = config(&dir);
    settings.retention.max_total_bytes = good_size;
    let _ = RecorderCore::new(settings.clone(), at(120_000));
    assert!(!fresh_corrupt.exists() && !stale_tmp.exists());
    assert!(good.exists());

    // Within limits, a young corrupt file is kept; an expired one is not.
    let fresh_corrupt = junk(60_000, ".jsonl.corrupt");
    let old_corrupt = junk(0, ".jsonl.corrupt");
    settings.retention = RetentionLimits {
        max_total_bytes: u64::MAX,
        max_age_ms: DAY_MS,
    };
    let _ = RecorderCore::new(settings.clone(), at(DAY_MS / 2));
    assert!(fresh_corrupt.exists());
    let _ = RecorderCore::new(settings, at(DAY_MS + 30_000));
    assert!(!old_corrupt.exists());
    assert!(fresh_corrupt.exists());
}

#[test]
fn listing_reports_the_segment_and_its_sequence_range() {
    let dir = TempDir::new();
    let mut core = RecorderCore::new(config(&dir), at(0));
    feed(
        &mut core,
        &[
            (100, trade_event(100, 101.0)),
            (200, trade_event(200, 101.0)),
            (300, trade_event(300, 101.0)),
        ],
    );
    core.seal_all(at(400));
    let segment = &segments(&dir)[0];
    let listed = list_recordings(&dir.0).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].segment_id, segment.header.segment_id);
    assert_eq!(listed[0].first_sequence, Some(1));
    assert_eq!(listed[0].last_sequence, Some(3));
    assert_eq!(listed[0].events, 3);
}

/// Best bid, first trade and first completed bar volume, read in `unit`.
fn sizes_in(jsonl: &str, unit: exchange::SizeUnit) -> [f64; 3] {
    let mut config = ReplayPlayerConfig::new(ticker());
    config.size_unit = unit;
    let mut player =
        ReplayPlayer::from_jsonl_segments_allow_damaged([jsonl], config).expect("player");
    player.seek(at(60_500)).expect("seek");
    let snapshot = player.snapshot();
    let crate::replay::ReplayVolume::TotalOnly(volume) = snapshot.confirmed_bars[0].kline.volume
    else {
        panic!("total volume");
    };
    [
        replayed_book(&player).bids[&price(100.0)].to_f64(),
        snapshot.trades[0].qty.to_f64(),
        volume.to_f64(),
    ]
}

#[test]
fn recorded_sizes_follow_the_current_size_setting() {
    use exchange::SizeUnit::{Base, Quote};

    let dir = TempDir::new();
    let mut core = core(config(&dir));
    feed(
        &mut core,
        &[
            (
                100,
                depth_event(100, &book(&[(100.0, 4.0)], &[(101.0, 1.0)])),
            ),
            (200, trade_event(200, 101.0)),
            (300, kline_event(0, 300, 104.0)),
            (60_200, kline_event(60_000, 60_200, 104.0)),
        ],
    );
    core.seal_all(at(61_000));
    let recorded = segments(&dir).remove(0);
    // Tests never change the process-wide setting from its default.
    assert_eq!(recorded.header.size_unit, Some(Quote));

    let with_unit = |unit| {
        let mut header = recorded.header.clone();
        header.size_unit = unit;
        ReplaySegment::seal(header, recorded.events.clone())
            .to_jsonl()
            .expect("jsonl")
    };
    let raw = [4.0, 0.5, 2.0];
    let quote = with_unit(Some(Quote));
    assert_eq!(sizes_in(&quote, Quote), raw);
    for (size, expected) in
        sizes_in(&quote, Base)
            .into_iter()
            .zip([4.0 / 100.0, 0.5 / 101.0, 2.0 / 104.0])
    {
        assert!((size - expected).abs() < 1e-7, "{size} {expected}");
    }

    let base = with_unit(Some(Base));
    let in_quote = [400.0, 50.5, 208.0];
    assert_eq!(sizes_in(&base, Base), raw);
    assert_eq!(sizes_in(&base, Quote), in_quote);
    // A segment that lost its footer is still converted.
    let damaged = base.trim_end().rsplit_once('\n').expect("footer").0;
    let mut config = ReplayPlayerConfig::new(ticker());
    config.size_unit = Quote;
    let mut player =
        ReplayPlayer::from_jsonl_segments_allow_damaged([damaged], config).expect("player");
    player.seek(at(250)).expect("seek");
    assert_eq!(replayed_book(&player).bids[&price(100.0)].to_f64(), 400.0);
    assert_eq!(player.snapshot().trades[0].qty.to_f64(), 50.5);

    // Recordings made before the unit was stored are read as they are.
    let unknown = with_unit(None);
    assert!(!unknown.contains("size_unit"));
    assert_eq!(sizes_in(&unknown, Base), raw);
    assert_eq!(sizes_in(&unknown, Quote), raw);

    // The unit is covered by the segment checksum.
    let edited = base.replace("\"size_unit\":\"Base\"", "\"size_unit\":\"Quote\"");
    assert_ne!(edited, base);
    assert!(ReplaySegment::from_jsonl_checked(&edited).is_err());
}

#[test]
fn a_tiny_level_does_not_convert_to_a_removed_one() {
    use exchange::SizeUnit;

    let dir = TempDir::new();
    let mut core = core(config(&dir));
    let tiny = book(&[(90_000.0, 0.0001)], &[(90_001.0, 1.0)]);
    feed(&mut core, &[(100, depth_event(100, &tiny))]);
    core.seal_all(at(1_000));
    let mut config = ReplayPlayerConfig::new(ticker());
    config.size_unit = SizeUnit::Base;
    let mut player =
        ReplayPlayer::from_jsonl_segments_allow_damaged(dir.sealed(), config).expect("player");
    player.seek(at(500)).expect("seek");
    assert_eq!(
        replayed_book(&player).bids.get(&price(90_000.0)),
        Some(&Qty::from_units(1))
    );
}
