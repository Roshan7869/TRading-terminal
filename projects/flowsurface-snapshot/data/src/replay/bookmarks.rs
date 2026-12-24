//! Bookmarks on recorded events, kept in a sidecar file beside the recording,
//! and jumps to a bookmarked event by its `(segment_id, sequence)` identity.

use super::{ReplayError, ReplayPlayer};
use exchange::UnixMs;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const BOOKMARK_FILE_VERSION: u32 = 1;
pub const MAX_BOOKMARKS_PER_FILE: usize = 1000;
pub const MAX_BOOKMARK_LABEL_CHARS: usize = 80;

/// A mark on one recorded event. `time` is that event's availability time,
/// which is the clock value a jump to the bookmark lands on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayBookmark {
    pub segment_id: u64,
    pub sequence: u64,
    pub time: UnixMs,
    pub label: String,
}

impl ReplayBookmark {
    pub fn new(segment_id: u64, sequence: u64, time: UnixMs, label: &str) -> Self {
        Self {
            segment_id,
            sequence,
            time,
            label: clean_label(label),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkFile {
    pub version: u32,
    pub bookmarks: Vec<ReplayBookmark>,
}

/// Reads only the version, so an unknown version is reported as such even when
/// the rest of the file uses a layout this build does not know.
#[derive(Deserialize)]
struct VersionProbe {
    version: u32,
}

/// Removes control characters, trims the ends and limits the label to
/// [`MAX_BOOKMARK_LABEL_CHARS`] characters. An empty label is allowed.
pub fn clean_label(raw: &str) -> String {
    let visible: String = raw.chars().filter(|c| !c.is_control()).collect();
    let limited: String = visible
        .trim()
        .chars()
        .take(MAX_BOOKMARK_LABEL_CHARS)
        .collect();
    limited.trim_end().to_string()
}

/// Bookmarks of the recording at `recording`. A missing sidecar gives an empty
/// list. A corrupt sidecar or an unknown version is an error, and the file is
/// left untouched.
pub fn load_bookmarks(recording: &Path) -> io::Result<Vec<ReplayBookmark>> {
    let path = super::bookmark_path(recording);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    parse_bookmark_file(&text).map_err(|detail| {
        io::Error::new(
            ErrorKind::InvalidData,
            format!("{}: {detail}", path.display()),
        )
    })
}

fn parse_bookmark_file(text: &str) -> Result<Vec<ReplayBookmark>, String> {
    let probe: VersionProbe =
        serde_json::from_str(text).map_err(|err| format!("corrupt bookmark file ({err})"))?;
    if probe.version != BOOKMARK_FILE_VERSION {
        return Err(format!(
            "unsupported bookmark file version {} (expected {BOOKMARK_FILE_VERSION})",
            probe.version
        ));
    }
    let file: BookmarkFile =
        serde_json::from_str(text).map_err(|err| format!("corrupt bookmark file ({err})"))?;
    if file.bookmarks.len() > MAX_BOOKMARKS_PER_FILE {
        return Err(format!(
            "{} bookmarks exceed the limit of {MAX_BOOKMARKS_PER_FILE}",
            file.bookmarks.len()
        ));
    }
    Ok(file
        .bookmarks
        .into_iter()
        .map(|b| ReplayBookmark {
            label: clean_label(&b.label),
            ..b
        })
        .collect())
}

/// Replaces the bookmarks of the recording at `recording`. The result is sorted
/// by `(time, segment_id, sequence)` with exact duplicates merged. An empty list
/// removes the sidecar. An existing sidecar that cannot be read is an error and
/// is not replaced.
pub fn save_bookmarks(recording: &Path, bookmarks: &[ReplayBookmark]) -> io::Result<()> {
    let path = super::bookmark_path(recording);
    load_bookmarks(recording)?;

    let normalized = normalize(bookmarks);
    if normalized.len() > MAX_BOOKMARKS_PER_FILE {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!(
                "{} bookmarks exceed the limit of {MAX_BOOKMARKS_PER_FILE}",
                normalized.len()
            ),
        ));
    }
    if normalized.is_empty() {
        return match fs::remove_file(&path) {
            Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        };
    }

    let file = BookmarkFile {
        version: BOOKMARK_FILE_VERSION,
        bookmarks: normalized,
    };
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    write_atomic(&path, &bytes)
}

fn normalize(bookmarks: &[ReplayBookmark]) -> Vec<ReplayBookmark> {
    let mut out: Vec<ReplayBookmark> = bookmarks
        .iter()
        .map(|b| ReplayBookmark {
            segment_id: b.segment_id,
            sequence: b.sequence,
            time: b.time,
            label: clean_label(&b.label),
        })
        .collect();
    // The label is the last key so identical records end up adjacent for `dedup`.
    out.sort_by(|a, b| {
        (a.time, a.segment_id, a.sequence, a.label.as_str()).cmp(&(
            b.time,
            b.segment_id,
            b.sequence,
            b.label.as_str(),
        ))
    });
    out.dedup();
    out
}

/// Writes `bytes` to a temporary file beside `path`, syncs it and renames it
/// over `path`, so readers see either the old or the new file.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let stem = path.file_name().map_or_else(
        || "bookmarks".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp = dir.join(format!(".{stem}.{}.{nanos}.tmp", std::process::id()));

    let result = write_and_rename(&tmp, path, bytes);
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result?;

    // Persist the rename where the platform allows syncing a directory.
    if let Ok(dir_handle) = File::open(dir) {
        let _ = dir_handle.sync_all();
    }
    Ok(())
}

fn write_and_rename(tmp: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create_new(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)
}

impl ReplayPlayer {
    /// Identity and availability time of the last applied recorded event, or
    /// `None` before the first one. Damage-gap placeholders are skipped: their
    /// sequence is synthetic and can equal a real sequence.
    pub fn position(&self) -> Option<(u64, u64, UnixMs)> {
        self.timeline[..self.cursor]
            .iter()
            .rev()
            .find(|entry| !entry.is_damage_gap)
            .map(|entry| {
                (
                    entry.event.segment_id,
                    entry.event.sequence,
                    entry.event.event.availability_time,
                )
            })
    }

    /// Jump to just after the recorded event `(segment_id, sequence)`, applying
    /// every event up to and including it. Returns the number of applied entries.
    ///
    /// The clock becomes that event's availability time, the value sequential
    /// `step_event` leaves there. Later events with the same timestamp are not
    /// applied yet. The next `step_event`, `tick` or `advance_to` applies them.
    /// Cancellation, completed/paused handling and checkpointed rebuilding are
    /// the same as [`ReplayPlayer::seek`]. An unknown event returns an error and
    /// leaves the player unchanged.
    pub fn seek_to_event(&mut self, segment_id: u64, sequence: u64) -> Result<usize, ReplayError> {
        let index = self
            .timeline
            .iter()
            .position(|entry| {
                !entry.is_damage_gap
                    && entry.event.segment_id == segment_id
                    && entry.event.sequence == sequence
            })
            .ok_or(ReplayError::UnknownEvent {
                segment_id,
                sequence,
            })?;
        let as_of = self.timeline[index].event.event.availability_time;
        self.jump_to(as_of, index + 1)
    }
}

#[cfg(test)]
mod tests;
