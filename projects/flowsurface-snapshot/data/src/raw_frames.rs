//! Durable capture of raw exchange websocket frames.
//!
//! [`start`] installs a sink on [`exchange::adapter::tap`] that hands every
//! frame to a writer thread through a bounded queue, so network tasks never
//! wait for the disk. Frames that do not fit are dropped, counted, and recorded
//! in the capture as a [`Entry::Dropped`] marker. [`Reader`] returns payloads
//! byte for byte.
//!
//! A file is [`FILE_MAGIC`] followed by independently checksummed, usually
//! compressed blocks of records; each record has its own checksum. A crash can
//! only cost the block being written, which the reader reports as a truncated
//! tail.

use exchange::UnixMs;
use exchange::adapter::tap::{self, RawFrameSink, WsSessionInfo};

use flate2::{Compression, Crc, read::DeflateDecoder, write::DeflateEncoder};

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

pub const FILE_MAGIC: &[u8; 8] = b"FSRAW\x001\n";
const FILE_PREFIX: &str = "raw-";
const FILE_SUFFIX: &str = ".fsraw";

const BLOCK_MAGIC: [u8; 4] = *b"FSBK";
/// magic, flags, stored length, raw length, header checksum, data checksum.
const BLOCK_HEADER_LEN: usize = 4 + 1 + 4 + 4 + 4 + 4;
const FLAG_DEFLATE: u8 = 1;

const KIND_SESSION: u8 = 1;
const KIND_FRAME: u8 = 2;
const KIND_DROPPED: u8 = 3;
/// kind, body length, then after the body a checksum.
const RECORD_OVERHEAD: usize = 1 + 4 + 4;
/// Limits on one session record, so a damaged or hostile file cannot make a
/// reader hold an unbounded description.
const MAX_SESSION_STREAMS: usize = 4096;
const MAX_SESSION_STREAM_BYTES: usize = 256 * 1024;

/// Larger frames are counted as dropped.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
const BLOCK_TARGET: usize = 128 * 1024;
const MAX_BLOCK_LEN: usize = MAX_FRAME_LEN + BLOCK_TARGET + 64 * 1024;
/// How long a frame may stay in memory before it is written out.
const FLUSH_EVERY: Duration = Duration::from_millis(500);

/// Disk and memory bounds of a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// A file is closed once it reaches this size.
    pub max_file_bytes: u64,
    /// Oldest files are deleted to keep the capture within this size.
    pub max_total_bytes: u64,
    /// Files older than this are deleted.
    pub max_age: Duration,
    /// Frames waiting for the writer.
    pub queue_frames: usize,
    /// Payload bytes waiting for the writer.
    pub queue_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_file_bytes: 64 * 1024 * 1024,
            max_total_bytes: 2 * 1024 * 1024 * 1024,
            max_age: Duration::from_secs(24 * 60 * 60),
            queue_frames: 8192,
            queue_bytes: 32 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub active: bool,
    pub frames_written: u64,
    pub frames_dropped: u64,
    /// Bytes put on disk, after compression.
    pub bytes_written: u64,
    pub files_created: u64,
    pub write_errors: u64,
}

#[derive(Default)]
struct Counters {
    frames_written: AtomicU64,
    frames_dropped: AtomicU64,
    bytes_written: AtomicU64,
    files_created: AtomicU64,
    write_errors: AtomicU64,
}

struct Queued {
    session: Arc<WsSessionInfo>,
    arrival: UnixMs,
    payload: Box<[u8]>,
    /// Frames lost immediately before this one.
    dropped_before: u64,
}

struct Shared {
    queued_bytes: AtomicUsize,
    /// Drops not yet recorded in the capture.
    pending_drops: AtomicU64,
    stop: AtomicBool,
    counters: Counters,
}

struct Sink {
    sender: SyncSender<Queued>,
    queue_bytes: usize,
    shared: Arc<Shared>,
}

impl Sink {
    fn record_drop(&self, count: u64) {
        self.shared
            .pending_drops
            .fetch_add(count, Ordering::Relaxed);
    }
}

impl RawFrameSink for Sink {
    fn on_frame(&self, session: &Arc<WsSessionInfo>, arrival: UnixMs, payload: &[u8]) {
        let len = payload.len();
        let fits = len <= MAX_FRAME_LEN
            && self.shared.queued_bytes.fetch_add(len, Ordering::Relaxed) + len <= self.queue_bytes;
        if !fits {
            if len <= MAX_FRAME_LEN {
                self.shared.queued_bytes.fetch_sub(len, Ordering::Relaxed);
            }
            self.shared
                .counters
                .frames_dropped
                .fetch_add(1, Ordering::Relaxed);
            self.record_drop(1);
            return;
        }
        let dropped_before = self.shared.pending_drops.swap(0, Ordering::Relaxed);
        let item = Queued {
            session: Arc::clone(session),
            arrival,
            payload: payload.into(),
            dropped_before,
        };
        if self.sender.try_send(item).is_err() {
            self.shared.queued_bytes.fetch_sub(len, Ordering::Relaxed);
            self.shared
                .counters
                .frames_dropped
                .fetch_add(1, Ordering::Relaxed);
            self.record_drop(dropped_before + 1);
        }
    }
}

/// A running capture. Dropping it flushes and closes the current file.
pub struct RawRecorder {
    sink: Arc<Sink>,
    shared: Arc<Shared>,
    writer: Option<JoinHandle<()>>,
}

impl RawRecorder {
    pub fn spawn(dir: &Path, limits: Limits) -> io::Result<Self> {
        let (sink, writer) = pipeline(dir, limits)?;
        let shared = Arc::clone(&sink.shared);
        let handle = std::thread::Builder::new()
            .name("raw-frames".to_string())
            .spawn(move || writer.run())?;
        Ok(Self {
            sink,
            shared,
            writer: Some(handle),
        })
    }

    pub fn sink(&self) -> Arc<dyn RawFrameSink> {
        self.sink.clone()
    }

    pub fn stats(&self) -> Stats {
        let c = &self.shared.counters;
        Stats {
            active: !self.shared.stop.load(Ordering::Relaxed),
            frames_written: c.frames_written.load(Ordering::Relaxed),
            frames_dropped: c.frames_dropped.load(Ordering::Relaxed),
            bytes_written: c.bytes_written.load(Ordering::Relaxed),
            files_created: c.files_created.load(Ordering::Relaxed),
            write_errors: c.write_errors.load(Ordering::Relaxed),
        }
    }

    /// Writes everything queued, closes the file and returns the final counts.
    pub fn finish(mut self) -> Stats {
        self.shutdown();
        self.stats()
    }

    fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(handle) = self.writer.take()
            && handle.join().is_err()
        {
            log::error!("Raw frame writer panicked");
        }
    }
}

impl Drop for RawRecorder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static ACTIVE: Mutex<Option<RawRecorder>> = Mutex::new(None);
static LAST_STATS: Mutex<Option<Stats>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Starts capturing every public websocket frame into `dir`, replacing any
/// capture already running.
pub fn start(dir: &Path, limits: Limits) -> io::Result<()> {
    let mut active = lock(&ACTIVE);
    tap::set_raw_frame_sink(None);
    active.take();
    let recorder = RawRecorder::spawn(dir, limits)?;
    tap::set_raw_frame_sink(Some(recorder.sink()));
    *active = Some(recorder);
    Ok(())
}

/// Stops the capture and waits until queued frames are on disk.
pub fn stop() {
    let mut active = lock(&ACTIVE);
    tap::set_raw_frame_sink(None);
    if let Some(recorder) = active.take() {
        *lock(&LAST_STATS) = Some(recorder.finish());
    }
}

/// Counts of the running capture, or of the last one once stopped.
pub fn stats() -> Stats {
    match lock(&ACTIVE).as_ref() {
        Some(recorder) => recorder.stats(),
        None => lock(&LAST_STATS).unwrap_or_default(),
    }
}

fn pipeline(dir: &Path, limits: Limits) -> io::Result<(Arc<Sink>, Writer)> {
    fs::create_dir_all(dir)?;
    // Two files must fit, or pruning could never keep within the total.
    let max_file_bytes = limits
        .max_file_bytes
        .min(limits.max_total_bytes / 2)
        .max(FILE_MAGIC.len() as u64 + 1);
    let shared = Arc::new(Shared {
        queued_bytes: AtomicUsize::new(0),
        pending_drops: AtomicU64::new(0),
        stop: AtomicBool::new(false),
        counters: Counters::default(),
    });
    let (sender, receiver) = sync_channel(limits.queue_frames.max(1));
    let sink = Arc::new(Sink {
        sender,
        queue_bytes: limits.queue_bytes,
        shared: Arc::clone(&shared),
    });
    let mut writer = Writer {
        dir: dir.to_path_buf(),
        limits: Limits {
            max_file_bytes,
            ..limits
        },
        receiver,
        shared,
        file: None,
        sequence: 0,
        block: Vec::with_capacity(BLOCK_TARGET * 2),
        block_frames: 0,
        block_since: None,
        sessions: HashSet::new(),
    };
    // Fails here, not on the writer thread, if the directory is unusable.
    writer.open_file()?;
    writer.prune();
    Ok((sink, writer))
}

struct OpenFile {
    file: File,
    path: PathBuf,
    bytes: u64,
    opened: Instant,
}

struct Writer {
    dir: PathBuf,
    limits: Limits,
    receiver: Receiver<Queued>,
    shared: Arc<Shared>,
    file: Option<OpenFile>,
    sequence: u64,
    /// Records waiting to be written as one block.
    block: Vec<u8>,
    block_frames: u64,
    block_since: Option<Instant>,
    /// Sessions already described in the current file.
    sessions: HashSet<u64>,
}

impl Writer {
    fn run(mut self) {
        loop {
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(item) => self.accept(item),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.block_since.is_some_and(|t| t.elapsed() >= FLUSH_EVERY) {
                self.flush();
            }
            self.rotate_if_due();
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }
        }
        self.finish();
    }

    fn finish(&mut self) {
        // Bounded: the queue cannot refill once the sink is uninstalled.
        for _ in 0..self.limits.queue_frames {
            let Ok(item) = self.receiver.try_recv() else {
                break;
            };
            self.accept(item);
        }
        let dropped = self.shared.pending_drops.swap(0, Ordering::Relaxed);
        self.push_dropped(dropped, UnixMs::now());
        self.flush();
        if let Some(open) = &self.file
            && let Err(error) = open.file.sync_all()
        {
            log::warn!("Could not sync {}: {error}", open.path.display());
        }
    }

    fn accept(&mut self, item: Queued) {
        self.shared
            .queued_bytes
            .fetch_sub(item.payload.len(), Ordering::Relaxed);
        self.push_dropped(item.dropped_before, item.arrival);

        if self.sessions.insert(item.session.id) {
            let body = session_body(&item.session);
            self.push_record(KIND_SESSION, &[&body]);
        }
        self.push_record(
            KIND_FRAME,
            &[
                &item.session.id.to_le_bytes(),
                &item.arrival.as_u64().to_le_bytes(),
                &item.payload,
            ],
        );
        self.block_frames += 1;
        if self.block.len() >= BLOCK_TARGET {
            self.flush();
            self.rotate_if_due();
        }
    }

    fn push_dropped(&mut self, count: u64, at: UnixMs) {
        if count > 0 {
            self.push_record(
                KIND_DROPPED,
                &[&count.to_le_bytes(), &at.as_u64().to_le_bytes()],
            );
        }
    }

    fn push_record(&mut self, kind: u8, parts: &[&[u8]]) {
        let start = self.block.len();
        let len: usize = parts.iter().map(|part| part.len()).sum();
        self.block.push(kind);
        self.block.extend_from_slice(&(len as u32).to_le_bytes());
        for part in parts {
            self.block.extend_from_slice(part);
        }
        let crc = checksum(&self.block[start..]);
        self.block.extend_from_slice(&crc.to_le_bytes());
        self.block_since.get_or_insert_with(Instant::now);
    }

    fn flush(&mut self) {
        if self.block.is_empty() {
            return;
        }
        let result = self.write_block();
        let frames = std::mem::take(&mut self.block_frames);
        let counters = &self.shared.counters;
        match result {
            Ok(written) => {
                counters.frames_written.fetch_add(frames, Ordering::Relaxed);
                counters.bytes_written.fetch_add(written, Ordering::Relaxed);
            }
            Err(error) => {
                if counters.write_errors.fetch_add(1, Ordering::Relaxed) == 0 {
                    log::error!("Raw frame capture cannot write: {error}");
                }
                counters.frames_dropped.fetch_add(frames, Ordering::Relaxed);
                self.shared
                    .pending_drops
                    .fetch_add(frames, Ordering::Relaxed);
                // The file may end in a partial block; start a new one.
                self.file = None;
                self.sessions.clear();
            }
        }
        self.block.clear();
        self.block.shrink_to(BLOCK_TARGET * 2);
        self.block_since = None;
    }

    fn write_block(&mut self) -> io::Result<u64> {
        if self.file.is_none() {
            // The block may refer to sessions described only in the old file,
            // which the reader reports as unknown. Pruning may free the space
            // that a failed open could not get.
            if let Err(error) = self.open_file() {
                self.prune();
                return Err(error);
            }
        }
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&self.block)?;
        let compressed = encoder.finish()?;
        let (flags, stored) = if compressed.len() < self.block.len() {
            (FLAG_DEFLATE, compressed.as_slice())
        } else {
            (0, self.block.as_slice())
        };

        let mut header = Vec::with_capacity(BLOCK_HEADER_LEN);
        header.extend_from_slice(&BLOCK_MAGIC);
        header.push(flags);
        header.extend_from_slice(&(stored.len() as u32).to_le_bytes());
        header.extend_from_slice(&(self.block.len() as u32).to_le_bytes());
        let header_crc = checksum(&header);
        header.extend_from_slice(&header_crc.to_le_bytes());
        header.extend_from_slice(&checksum(stored).to_le_bytes());

        let Some(open) = self.file.as_mut() else {
            return Err(io::Error::other("no capture file"));
        };
        open.file.write_all(&header)?;
        open.file.write_all(stored)?;
        let written = (header.len() + stored.len()) as u64;
        open.bytes += written;
        Ok(written)
    }

    fn open_file(&mut self) -> io::Result<()> {
        loop {
            self.sequence += 1;
            let name = format!(
                "{FILE_PREFIX}{:013}-{:06}{FILE_SUFFIX}",
                UnixMs::now().as_u64(),
                self.sequence
            );
            let path = self.dir.join(name);
            let file = match File::options().write(true).create_new(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let file = start_file(&path, file)?;
            self.shared
                .counters
                .files_created
                .fetch_add(1, Ordering::Relaxed);
            self.shared
                .counters
                .bytes_written
                .fetch_add(FILE_MAGIC.len() as u64, Ordering::Relaxed);
            self.file = Some(OpenFile {
                file,
                path,
                bytes: FILE_MAGIC.len() as u64,
                opened: Instant::now(),
            });
            return Ok(());
        }
    }

    /// Starts a new file when the current one is full, or old enough that
    /// keeping it open would hold data past the age limit.
    fn rotate_if_due(&mut self) {
        let span = (self.limits.max_age / 4).max(Duration::from_secs(1));
        let due = self.file.as_ref().is_some_and(|open| {
            open.bytes >= self.limits.max_file_bytes || open.opened.elapsed() >= span
        });
        if !due {
            return;
        }
        self.flush();
        self.file = None;
        self.sessions.clear();
        if let Err(error) = self.open_file() {
            self.shared
                .counters
                .write_errors
                .fetch_add(1, Ordering::Relaxed);
            log::warn!("Could not rotate the raw frame capture: {error}");
        }
        self.prune();
    }

    /// Deletes capture files past the age limit, then the oldest ones until
    /// the rest and a full current file fit the size limit. Other files in the
    /// directory are never touched.
    fn prune(&self) {
        let current = self.file.as_ref().map(|open| open.path.as_path());
        let Ok(files) = capture_files(&self.dir) else {
            return;
        };
        let mut older: VecDeque<(PathBuf, u64, SystemTime)> = files
            .into_iter()
            .filter(|path| Some(path.as_path()) != current)
            .filter_map(|path| {
                let meta = fs::symlink_metadata(&path).ok()?;
                Some((path, meta.len(), meta.modified().ok()?))
            })
            .collect();
        older.retain(|(path, _, modified)| {
            let expired = modified
                .elapsed()
                .is_ok_and(|age| age > self.limits.max_age);
            !(expired && remove(path))
        });
        let budget = self
            .limits
            .max_total_bytes
            .saturating_sub(self.limits.max_file_bytes);
        let mut total: u64 = older.iter().map(|(_, len, _)| len).sum();
        while total > budget {
            let Some((path, len, _)) = older.pop_front() else {
                break;
            };
            if remove(&path) {
                total -= len;
            }
        }
    }
}

/// Writes the file magic. A file whose header cannot be written, as on a full
/// disk, is removed so that retries do not leave empty files behind.
fn start_file(path: &Path, mut file: File) -> io::Result<File> {
    if let Err(error) = file.write_all(FILE_MAGIC) {
        drop(file);
        remove(path);
        return Err(error);
    }
    Ok(file)
}

fn remove(path: &Path) -> bool {
    fs::remove_file(path)
        .inspect_err(|error| log::warn!("Could not delete {}: {error}", path.display()))
        .is_ok()
}

/// Capture files in `dir`, oldest first.
pub fn capture_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .is_some_and(|n| n.starts_with(FILE_PREFIX) && n.ends_with(FILE_SUFFIX));
        if ours && entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn checksum(bytes: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(bytes);
    crc.sum()
}

fn session_body(session: &WsSessionInfo) -> Vec<u8> {
    let mut streams = String::new();
    for stream in session.streams.iter() {
        let info = stream.ticker_info();
        let kind = match stream {
            exchange::adapter::StreamKind::Kline { timeframe, .. } => format!("kline:{timeframe}"),
            exchange::adapter::StreamKind::Depth { .. } => "depth".to_string(),
            exchange::adapter::StreamKind::Trades { .. } => "trades".to_string(),
        };
        let _ = writeln!(streams, "{} {kind}", info.instrument_id());
    }
    let mut body = Vec::new();
    body.extend_from_slice(&session.id.to_le_bytes());
    body.extend_from_slice(&(session.host.len() as u32).to_le_bytes());
    body.extend_from_slice(session.host.as_bytes());
    body.extend_from_slice(streams.as_bytes());
    body
}

/// The connection a frame arrived on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: u64,
    /// Venue websocket host.
    pub host: String,
    /// One `instrument kind` line per subscribed stream.
    pub streams: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Frame {
        /// `None` if the description was lost with a damaged block.
        session: Option<Arc<Session>>,
        session_id: u64,
        arrival: UnixMs,
        payload: Vec<u8>,
    },
    /// This many frames were lost here.
    Dropped { count: u64, at: UnixMs },
    /// A damaged stretch was skipped.
    Corrupt,
    /// The file ends inside a block, as after a crash. Always the last entry.
    TruncatedTail,
}

/// Reads one capture file, skipping damaged blocks.
pub struct Reader {
    input: BufReader<File>,
    /// Bytes already read while looking for the next block.
    carry: Vec<u8>,
    pending: VecDeque<Entry>,
    sessions: HashMap<u64, Arc<Session>>,
    done: bool,
    resyncing: bool,
}

impl Reader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut input = BufReader::new(File::open(path)?);
        let mut magic = [0; FILE_MAGIC.len()];
        let read = read_full(&mut input, &mut magic)?;
        if magic[..read] != FILE_MAGIC[..read] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a raw frame capture",
            ));
        }
        Ok(Self {
            input,
            carry: Vec::new(),
            pending: VecDeque::new(),
            sessions: HashMap::new(),
            done: false,
            resyncing: false,
        })
    }

    fn fill(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let from_carry = buf.len().min(self.carry.len());
        buf[..from_carry].copy_from_slice(&self.carry[..from_carry]);
        self.carry.drain(..from_carry);
        Ok(from_carry + read_full(&mut self.input, &mut buf[from_carry..])?)
    }

    fn read_block(&mut self) -> io::Result<()> {
        let mut header = [0; BLOCK_HEADER_LEN];
        let read = self.fill(&mut header)?;
        if read == 0 {
            self.done = true;
            return Ok(());
        }
        if read < BLOCK_HEADER_LEN {
            self.truncated();
            return Ok(());
        }
        let stored_len = le_u32(&header[5..9]) as usize;
        let raw_len = le_u32(&header[9..13]) as usize;
        let valid = header[..4] == BLOCK_MAGIC
            && le_u32(&header[13..17]) == checksum(&header[..13])
            && stored_len <= MAX_BLOCK_LEN
            && raw_len <= MAX_BLOCK_LEN;
        if !valid {
            // Lengths cannot be trusted: search byte by byte for a header.
            if !self.resyncing {
                self.pending.push_back(Entry::Corrupt);
                self.resyncing = true;
            }
            let next = header[1..]
                .iter()
                .position(|&byte| byte == BLOCK_MAGIC[0])
                .map_or(BLOCK_HEADER_LEN, |at| at + 1);
            let mut carry = header[next..].to_vec();
            carry.append(&mut self.carry);
            self.carry = carry;
            return Ok(());
        }
        self.resyncing = false;

        let mut stored = vec![0; stored_len];
        if self.fill(&mut stored)? < stored_len {
            self.truncated();
            return Ok(());
        }
        if le_u32(&header[17..21]) != checksum(&stored) {
            self.pending.push_back(Entry::Corrupt);
            return Ok(());
        }
        let raw = if header[4] & FLAG_DEFLATE != 0 {
            let mut raw = Vec::with_capacity(raw_len);
            let decoded = DeflateDecoder::new(stored.as_slice())
                .take(raw_len as u64 + 1)
                .read_to_end(&mut raw);
            if decoded.is_err() || raw.len() != raw_len {
                self.pending.push_back(Entry::Corrupt);
                return Ok(());
            }
            raw
        } else {
            stored
        };
        if self.parse_records(&raw).is_none() {
            self.pending.push_back(Entry::Corrupt);
        }
        Ok(())
    }

    fn parse_records(&mut self, mut raw: &[u8]) -> Option<()> {
        while !raw.is_empty() {
            let len = le_u32(raw.get(1..5)?) as usize;
            let end = len.checked_add(5)?;
            let record = raw.get(..end)?;
            let crc = le_u32(raw.get(end..end + 4)?);
            raw = &raw[len + RECORD_OVERHEAD..];
            if crc != checksum(record) {
                self.pending.push_back(Entry::Corrupt);
                continue;
            }
            let body = &record[5..];
            match record[0] {
                KIND_SESSION => {
                    let id = le_u64(body.get(..8)?);
                    let host_len = le_u32(body.get(8..12)?) as usize;
                    let rest = body.get(12..)?;
                    let host = String::from_utf8_lossy(rest.get(..host_len)?).into_owned();
                    let stream_bytes = &rest[host_len..];
                    let streams: Vec<String> = String::from_utf8_lossy(stream_bytes)
                        .lines()
                        .map(str::to_string)
                        .collect();
                    if streams.len() > MAX_SESSION_STREAMS
                        || stream_bytes.len() > MAX_SESSION_STREAM_BYTES
                    {
                        self.pending.push_back(Entry::Corrupt);
                        continue;
                    }
                    self.sessions
                        .insert(id, Arc::new(Session { id, host, streams }));
                }
                KIND_FRAME => {
                    let session_id = le_u64(body.get(..8)?);
                    self.pending.push_back(Entry::Frame {
                        session: self.sessions.get(&session_id).cloned(),
                        session_id,
                        arrival: UnixMs::new(le_u64(body.get(8..16)?)),
                        payload: body[16..].to_vec(),
                    });
                }
                KIND_DROPPED => self.pending.push_back(Entry::Dropped {
                    count: le_u64(body.get(..8)?),
                    at: UnixMs::new(le_u64(body.get(8..16)?)),
                }),
                // Unknown kinds are skipped.
                _ => {}
            }
        }
        Some(())
    }

    fn truncated(&mut self) {
        self.pending.push_back(Entry::TruncatedTail);
        self.done = true;
    }
}

impl Iterator for Reader {
    type Item = io::Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(entry) = self.pending.pop_front() {
                return Some(Ok(entry));
            }
            if self.done {
                return None;
            }
            if let Err(error) = self.read_block() {
                self.done = true;
                return Some(Err(error));
            }
        }
    }
}

fn read_full(input: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match input.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Callers pass slices of exactly four bytes.
fn le_u32(bytes: &[u8]) -> u32 {
    let mut array = [0; 4];
    array.copy_from_slice(bytes);
    u32::from_le_bytes(array)
}

/// Callers pass slices of exactly eight bytes.
fn le_u64(bytes: &[u8]) -> u64 {
    let mut array = [0; 8];
    array.copy_from_slice(bytes);
    u64::from_le_bytes(array)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "fs-raw-{name}-{}-{}",
                std::process::id(),
                UnixMs::now().as_u64()
            ));
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn session() -> Arc<WsSessionInfo> {
        WsSessionInfo::new("stream.example.test", Arc::from(Vec::new()))
    }

    fn entries(dir: &Path) -> Vec<Entry> {
        capture_files(dir)
            .expect("list")
            .iter()
            .flat_map(|path| Reader::open(path).expect("open"))
            .map(|entry| entry.expect("read"))
            .collect()
    }

    fn payloads(entries: &[Entry]) -> Vec<Vec<u8>> {
        entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Frame { payload, .. } => Some(payload.clone()),
                _ => None,
            })
            .collect()
    }

    /// Pseudo-random bytes, which do not compress.
    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    /// Writes `blocks` as one block each without a writer thread.
    fn write_blocks(dir: &Path, blocks: &[&[u8]]) -> PathBuf {
        let (sink, mut writer) = pipeline(dir, Limits::default()).expect("pipeline");
        let session = session();
        for payload in blocks {
            sink.on_frame(&session, UnixMs::new(7), payload);
            let item = writer.receiver.try_recv().expect("queued");
            writer.accept(item);
            writer.flush();
        }
        writer.file.as_ref().expect("file").path.clone()
    }

    #[test]
    fn round_trip_is_byte_exact_with_arrival_and_session() {
        let dir = TempDir::new("roundtrip");
        let recorder = RawRecorder::spawn(&dir.0, Limits::default()).expect("spawn");
        let sink = recorder.sink();
        let session = session();
        let frames = [
            br#"{"e":"aggTrade","p":"0.00100000"}"#.to_vec(),
            vec![0, 255, 10, 13, 0],
            noise(300_000, 3),
            vec![b'a'; 200_000],
        ];
        for (index, frame) in frames.iter().enumerate() {
            sink.on_frame(&session, UnixMs::new(1_000 + index as u64), frame);
        }
        let stats = recorder.finish();
        assert_eq!(stats.frames_written, 4);
        assert_eq!(stats.frames_dropped, 0);
        assert!(!stats.active);

        let entries = entries(&dir.0);
        assert_eq!(payloads(&entries), frames);
        let Entry::Frame {
            session: Some(read),
            arrival,
            ..
        } = &entries[1]
        else {
            panic!("expected a described frame, got {:?}", entries[1]);
        };
        assert_eq!(*arrival, UnixMs::new(1_001));
        assert_eq!(read.id, session.id);
        assert_eq!(read.host, "stream.example.test");
    }

    /// One session record exactly as `parse_records` reads it.
    fn session_record(id: u64, host: &str, streams: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&id.to_le_bytes());
        body.extend_from_slice(&(host.len() as u32).to_le_bytes());
        body.extend_from_slice(host.as_bytes());
        body.extend_from_slice(streams.as_bytes());
        let mut record = vec![KIND_SESSION];
        record.extend_from_slice(&(body.len() as u32).to_le_bytes());
        record.extend_from_slice(&body);
        let crc = checksum(&record);
        record.extend_from_slice(&crc.to_le_bytes());
        record
    }

    #[test]
    fn oversized_session_record_is_rejected_not_registered() {
        let dir = TempDir::new("session-limits");
        let path = write_blocks(&dir.0, &[b"frame"]);
        let mut reader = Reader::open(&path).expect("open");
        let host = "stream.example.test";
        let many = "BTCUSDT trades\n".repeat(MAX_SESSION_STREAMS + 1);
        let huge = "x".repeat(MAX_SESSION_STREAM_BYTES + 1);

        reader
            .parse_records(&session_record(1, host, "BTCUSDT trades\n"))
            .expect("parses");
        reader
            .parse_records(&session_record(2, host, &many))
            .expect("parses");
        reader
            .parse_records(&session_record(3, host, &huge))
            .expect("parses");

        assert_eq!(reader.sessions.get(&1).map(|s| s.streams.len()), Some(1));
        assert!(!reader.sessions.contains_key(&2));
        assert!(!reader.sessions.contains_key(&3));
        let corrupt = reader
            .pending
            .iter()
            .filter(|entry| **entry == Entry::Corrupt)
            .count();
        assert_eq!(corrupt, 2);
    }

    #[test]
    fn failed_header_write_removes_the_new_file() {
        let dir = TempDir::new("header-fail");
        let path = dir.0.join("raw-0000000000001-000001.fsraw");
        fs::write(&path, b"").expect("create");
        // A handle that cannot be written, standing in for a full disk.
        let read_only = File::open(&path).expect("open");

        assert!(start_file(&path, read_only).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn truncated_tail_keeps_earlier_blocks() {
        let dir = TempDir::new("truncated");
        let path = write_blocks(&dir.0, &[b"first", b"second"]);
        let bytes = fs::read(&path).expect("read");
        for cut in [1, 6] {
            fs::write(&path, &bytes[..bytes.len() - cut]).expect("truncate");
            let entries = entries(&dir.0);
            assert_eq!(payloads(&entries), vec![b"first".to_vec()]);
            assert_eq!(entries.last(), Some(&Entry::TruncatedTail));
        }
    }

    #[test]
    fn corrupt_block_is_reported_and_skipped() {
        let dir = TempDir::new("corrupt");
        let path = write_blocks(&dir.0, &[b"first", b"second", b"third"]);
        let clean = fs::read(&path).expect("read");
        let second = clean[FILE_MAGIC.len() + 1..]
            .windows(BLOCK_MAGIC.len())
            .position(|window| window == BLOCK_MAGIC)
            .expect("second block")
            + FILE_MAGIC.len()
            + 1;

        // Damage the stored data, then the header's stored length.
        for offset in [second + BLOCK_HEADER_LEN + 2, second + 6] {
            let mut damaged = clean.clone();
            damaged[offset] ^= 0x40;
            fs::write(&path, &damaged).expect("corrupt");
            let entries = entries(&dir.0);
            assert_eq!(
                payloads(&entries),
                vec![b"first".to_vec(), b"third".to_vec()]
            );
            assert_eq!(entries.iter().filter(|e| **e == Entry::Corrupt).count(), 1);
        }
    }

    #[test]
    fn overflow_is_counted_and_marked_where_it_happened() {
        let dir = TempDir::new("overflow");
        let limits = Limits {
            queue_frames: 2,
            ..Limits::default()
        };
        // No writer thread yet, so the queue fills deterministically.
        let (sink, mut writer) = pipeline(&dir.0, limits).expect("pipeline");
        let session = session();
        for frame in [&b"a"[..], b"b", b"lost", b"lost too"] {
            sink.on_frame(&session, UnixMs::new(1), frame);
        }
        while let Ok(item) = writer.receiver.try_recv() {
            writer.accept(item);
        }
        sink.on_frame(&session, UnixMs::new(9), b"c");
        sink.on_frame(&session, UnixMs::new(9), &vec![0; MAX_FRAME_LEN + 1]);
        writer.finish();

        assert_eq!(
            sink.shared.counters.frames_dropped.load(Ordering::Relaxed),
            3
        );
        let entries = entries(&dir.0);
        assert_eq!(
            payloads(&entries),
            vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]
        );
        assert!(matches!(entries[2], Entry::Dropped { count: 2, .. }));
        assert!(matches!(entries[4], Entry::Dropped { count: 1, .. }));
    }

    #[test]
    fn retention_bounds_size_and_age_without_touching_other_files() {
        let dir = TempDir::new("retention");
        let foreign = dir.0.join("notes.txt");
        fs::write(&foreign, vec![0; 100_000]).expect("foreign");
        let limits = Limits {
            max_file_bytes: 200_000,
            max_total_bytes: 600_000,
            ..Limits::default()
        };
        let recorder = RawRecorder::spawn(&dir.0, limits).expect("spawn");
        let sink = recorder.sink();
        let session = session();
        for seed in 0..40 {
            sink.on_frame(&session, UnixMs::new(seed), &noise(100_000, seed));
        }
        let stats = recorder.finish();
        assert!(stats.files_created >= 10, "{stats:?}");
        let total: u64 = capture_files(&dir.0)
            .expect("list")
            .iter()
            .map(|path| fs::metadata(path).expect("meta").len())
            .sum();
        assert!(total <= 600_000, "{total}");
        assert!(foreign.exists());
        // Every retained file is self-describing.
        assert!(entries(&dir.0).iter().all(|e| matches!(
            e,
            Entry::Frame {
                session: Some(_),
                ..
            }
        )));

        std::thread::sleep(Duration::from_millis(30));
        let aged = Limits {
            max_age: Duration::from_millis(1),
            ..limits
        };
        RawRecorder::spawn(&dir.0, aged).expect("spawn").finish();
        assert_eq!(capture_files(&dir.0).expect("list").len(), 1);
        assert!(foreign.exists());
    }

    #[test]
    fn start_and_stop_report_stats() {
        let dir = TempDir::new("global");
        start(&dir.0, Limits::default()).expect("start");
        assert!(stats().active);
        stop();
        assert!(!stats().active);
        assert_eq!(stats().files_created, 1);
    }
}
