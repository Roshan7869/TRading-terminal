//! Local, offline BM25 index over the user's own reports, journals, strategies and documents.

use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use thiserror::Error;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 5_000;
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DEPTH: usize = 12;
const PASSAGE_CHARS: usize = 1_800;
const HITS_PER_FILE: usize = 3;
const TITLE_WEIGHT: u32 = 3;
const K1: f64 = 1.2;
const B: f64 = 0.75;
const REDACTED: &str = "[redacted]";
const SKIPPED_DIRS: [&str; 5] = ["node_modules", "target", "__pycache__", "venv", ".git"];
const SECRET_NAME_PARTS: [&str; 7] = [
    "secret",
    "credential",
    "password",
    "token",
    "api_key",
    "apikey",
    ".env",
];
/// Key names whose value is redacted when they appear inside a longer key too.
const SECRET_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "secret",
    "password",
    "token",
    "passphrase",
    "private_key",
    "privatekey",
    "passwd",
    "mnemonic",
    "seed_phrase",
    "chat_id",
    "access_key",
];
/// Short key names that count only as a whole word, so `author` is not `auth`.
const SECRET_WORDS: &[&str] = &["auth", "pwd"];
const STOP_WORDS: &[&str] = &[
    "a", "am", "an", "and", "are", "as", "at", "be", "by", "for", "from", "i", "in", "is", "it",
    "me", "my", "of", "on", "or", "our", "the", "this", "to", "was", "we", "with", "you", "your",
    "aur", "ek", "hai", "hain", "ho", "hota", "hoti", "ka", "ke", "ki", "ko", "kya", "kyu", "kyun",
    "kaise", "mein", "mera", "meri", "mere", "nahi", "nhi", "par", "se", "tha", "thi", "wo", "woh",
    "ye", "yeh",
];
const LIMITS: Limits = Limits {
    file_bytes: MAX_FILE_BYTES,
    files: MAX_FILES,
    total_bytes: MAX_TOTAL_BYTES,
    depth: MAX_DEPTH,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SourceKind {
    Report,
    Journal,
    Strategy,
    Document,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Passage {
    pub id: usize,
    pub kind: SourceKind,
    pub title: String,
    pub path: PathBuf,
    pub first_line: usize,
    pub last_line: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub passage: Passage,
    pub score: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct IndexSummary {
    pub files: usize,
    pub passages: usize,
    pub skipped: Vec<(PathBuf, String)>,
}

#[derive(Debug, Error)]
pub enum KnowledgeError {
    #[error("indexing was cancelled")]
    Cancelled,
    #[error("could not read {}: {reason}", path.display())]
    Io { path: PathBuf, reason: String },
}

#[derive(Debug)]
pub struct Knowledge {
    passages: Vec<Passage>,
    postings: HashMap<String, Vec<(usize, u32)>>,
    lengths: Vec<f64>,
    avg_len: f64,
    summary: IndexSummary,
}

#[derive(Debug, Clone, Copy)]
struct Limits {
    file_bytes: u64,
    files: usize,
    total_bytes: u64,
    depth: usize,
}

impl Knowledge {
    pub fn build(
        roots: &[(PathBuf, SourceKind)],
        should_cancel: impl FnMut() -> bool,
    ) -> Result<Self, KnowledgeError> {
        build_with_limits(roots, LIMITS, should_cancel)
    }

    pub fn from_texts(texts: Vec<(SourceKind, String, String)>) -> Self {
        let files = texts.len();
        let mut passages = Vec::new();
        for (kind, title, text) in texts {
            let path = PathBuf::from(&title);
            passages.extend(passages_of(&path, kind, &title, Format::Plain, &text));
        }
        Self::index(
            passages,
            IndexSummary {
                files,
                passages: 0,
                skipped: Vec::new(),
            },
        )
    }

    pub fn summary(&self) -> &IndexSummary {
        &self.summary
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<Hit> {
        let mut terms = tokens(query);
        terms.sort_unstable();
        terms.dedup();
        if terms.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut ranked: Vec<(usize, f64)> = self
            .scores(&terms)
            .into_iter()
            .filter(|&(_, score)| score > 0.0)
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        self.capped_hits(&ranked, limit)
    }

    fn index(mut passages: Vec<Passage>, mut summary: IndexSummary) -> Self {
        let mut postings: HashMap<String, Vec<(usize, u32)>> = HashMap::new();
        let mut lengths = Vec::with_capacity(passages.len());
        for (id, passage) in passages.iter_mut().enumerate() {
            passage.id = id;
            let mut counts: HashMap<String, u32> = HashMap::new();
            for token in tokens(&passage.title) {
                *counts.entry(token).or_default() += TITLE_WEIGHT;
            }
            for token in tokens(&passage.text) {
                *counts.entry(token).or_default() += 1;
            }
            let length: f64 = counts.values().map(|&tf| f64::from(tf)).sum();
            lengths.push(length);
            for (token, tf) in counts {
                postings.entry(token).or_default().push((id, tf));
            }
        }
        let total: f64 = lengths.iter().sum();
        let avg_len = if total > 0.0 {
            total / lengths.len() as f64
        } else {
            1.0
        };
        summary.passages = passages.len();
        Self {
            passages,
            postings,
            lengths,
            avg_len,
            summary,
        }
    }

    fn scores(&self, terms: &[String]) -> HashMap<usize, f64> {
        let n = self.passages.len() as f64;
        let mut scores = HashMap::new();
        for term in terms {
            let Some(list) = self.postings.get(term.as_str()) else {
                continue;
            };
            let df = list.len() as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for &(id, tf) in list {
                let tf = f64::from(tf);
                let norm = 1.0 - B + B * self.lengths[id] / self.avg_len;
                let score = idf * tf * (K1 + 1.0) / (tf + K1 * norm);
                *scores.entry(id).or_insert(0.0) += score;
            }
        }
        scores
    }

    fn capped_hits(&self, ranked: &[(usize, f64)], limit: usize) -> Vec<Hit> {
        let mut per_file: HashMap<&Path, usize> = HashMap::new();
        let mut hits = Vec::new();
        for &(id, score) in ranked {
            if hits.len() == limit {
                break;
            }
            let passage = &self.passages[id];
            let count = per_file.entry(passage.path.as_path()).or_default();
            if *count < HITS_PER_FILE {
                *count += 1;
                hits.push(Hit {
                    passage: passage.clone(),
                    score,
                });
            }
        }
        hits
    }
}

struct Source {
    path: PathBuf,
    kind: SourceKind,
    text: String,
}

struct Scan<F> {
    limits: Limits,
    cancel: F,
    found: BTreeMap<PathBuf, SourceKind>,
    skipped: Vec<(PathBuf, String)>,
}

impl<F: FnMut() -> bool> Scan<F> {
    fn new(limits: Limits, cancel: F) -> Self {
        Self {
            limits,
            cancel,
            found: BTreeMap::new(),
            skipped: Vec::new(),
        }
    }

    fn check(&mut self) -> Result<(), KnowledgeError> {
        if (self.cancel)() {
            Err(KnowledgeError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn skip(&mut self, path: &Path, reason: impl Into<String>) {
        self.skipped.push((path.to_path_buf(), reason.into()));
    }

    fn collect(&mut self, roots: &[(PathBuf, SourceKind)]) -> Result<(), KnowledgeError> {
        for (root, kind) in roots {
            self.check()?;
            self.root(root, *kind)?;
        }
        Ok(())
    }

    fn root(&mut self, root: &Path, kind: SourceKind) -> Result<(), KnowledgeError> {
        let meta = match fs::symlink_metadata(root) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.skip(root, "does not exist");
                return Ok(());
            }
            Err(e) => {
                self.skip(root, format!("could not be read: {e}"));
                return Ok(());
            }
        };
        if meta.file_type().is_symlink() {
            self.skip(root, "is a symbolic link, which is not followed");
        } else if meta.is_dir() {
            self.dir(root, 0, kind)?;
        } else if meta.is_file() {
            self.file(root, kind);
        } else {
            self.skip(root, "is neither a file nor a folder");
        }
        Ok(())
    }

    fn dir(&mut self, dir: &Path, depth: usize, kind: SourceKind) -> Result<(), KnowledgeError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if depth == 0 => {
                return Err(KnowledgeError::Io {
                    path: dir.to_path_buf(),
                    reason: e.to_string(),
                });
            }
            Err(e) => {
                self.skip(dir, format!("could not be read: {e}"));
                return Ok(());
            }
        };
        let mut entries: Vec<fs::DirEntry> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.path());
        for entry in entries {
            self.check()?;
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            } else if file_type.is_dir() {
                if is_skipped_dir(&path) {
                    continue;
                }
                if depth + 1 > self.limits.depth {
                    let reason = format!(
                        "not indexed: nested more than {} folders deep",
                        self.limits.depth
                    );
                    self.skip(&path, reason);
                    continue;
                }
                self.dir(&path, depth + 1, kind)?;
            } else if file_type.is_file() {
                self.file(&path, kind);
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &Path, kind: SourceKind) {
        if !is_indexable(path) {
            return;
        }
        let kind = if extension(path) == "py" {
            SourceKind::Strategy
        } else {
            kind
        };
        self.found.entry(path.to_path_buf()).or_insert(kind);
    }

    fn read_sources(&mut self) -> Result<Vec<Source>, KnowledgeError> {
        let found = std::mem::take(&mut self.found);
        let mut sources: Vec<Source> = Vec::new();
        let mut total: u64 = 0;
        for (path, kind) in found {
            self.check()?;
            if sources.len() >= self.limits.files {
                let reason = format!(
                    "not indexed: more than {} files already indexed",
                    self.limits.files
                );
                self.skip(&path, reason);
                continue;
            }
            let size = match fs::metadata(&path) {
                Ok(meta) => meta.len(),
                Err(e) => {
                    self.skip(&path, format!("could not be read: {e}"));
                    continue;
                }
            };
            if size > self.limits.file_bytes {
                let reason = format!(
                    "not indexed: larger than the {} byte limit per file",
                    self.limits.file_bytes
                );
                self.skip(&path, reason);
                continue;
            }
            if total + size > self.limits.total_bytes {
                let reason = format!(
                    "not indexed: would pass the {} byte limit on indexed text",
                    self.limits.total_bytes
                );
                self.skip(&path, reason);
                continue;
            }
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    self.skip(&path, format!("could not be read: {e}"));
                    continue;
                }
            };
            total += bytes.len() as u64;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            sources.push(Source { path, kind, text });
        }
        Ok(sources)
    }
}

fn build_with_limits(
    roots: &[(PathBuf, SourceKind)],
    limits: Limits,
    should_cancel: impl FnMut() -> bool,
) -> Result<Knowledge, KnowledgeError> {
    let mut scan = Scan::new(limits, should_cancel);
    scan.collect(roots)?;
    let sources = scan.read_sources()?;
    let mut passages = Vec::new();
    for source in &sources {
        scan.check()?;
        let stem = stem_of(&source.path);
        let format = format_of(&source.path);
        passages.extend(passages_of(
            &source.path,
            source.kind,
            &stem,
            format,
            &source.text,
        ));
    }
    let summary = IndexSummary {
        files: sources.len(),
        passages: 0,
        skipped: scan.skipped,
    };
    Ok(Knowledge::index(passages, summary))
}

/// Cheap summary of the files that [`Knowledge::build`] would read: how many,
/// and the newest modification time. No file content is read. Same walk and
/// limits as the build, so a change here means the index is out of date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub files: usize,
    pub newest: Option<SystemTime>,
}

pub fn stamp(
    roots: &[(PathBuf, SourceKind)],
    should_cancel: impl FnMut() -> bool,
) -> Result<Stamp, KnowledgeError> {
    let mut scan = Scan::new(LIMITS, should_cancel);
    scan.collect(roots)?;
    let found = std::mem::take(&mut scan.found);
    let mut stamp = Stamp {
        files: found.len(),
        newest: None,
    };
    for path in found.keys() {
        scan.check()?;
        let modified = fs::metadata(path).and_then(|meta| meta.modified()).ok();
        stamp.newest = stamp.newest.max(modified);
    }
    Ok(stamp)
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn file_name_lower(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn is_skipped_dir(path: &Path) -> bool {
    let name = file_name_lower(path);
    name.starts_with('.') || SKIPPED_DIRS.contains(&name.as_str())
}

fn is_indexable(path: &Path) -> bool {
    let name = file_name_lower(path);
    matches!(extension(path).as_str(), "md" | "txt" | "py")
        && !name.starts_with('.')
        && !name.starts_with("config")
        && !SECRET_NAME_PARTS.iter().any(|part| name.contains(*part))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Markdown,
    Python,
    Plain,
}

fn format_of(path: &Path) -> Format {
    match extension(path).as_str() {
        "md" => Format::Markdown,
        "py" => Format::Python,
        _ => Format::Plain,
    }
}

fn passages_of(
    path: &Path,
    kind: SourceKind,
    stem: &str,
    format: Format,
    text: &str,
) -> Vec<Passage> {
    // The stem and the file name end up in titles and paths, which are shown and
    // sent, so they are redacted like the body.
    let path = redacted_file_name(path);
    chunk(&redact(stem), format, &redact(text))
        .into_iter()
        .map(|c| Passage {
            id: 0,
            kind,
            title: c.title,
            path: path.clone(),
            first_line: c.first_line,
            last_line: c.last_line,
            text: c.text,
        })
        .collect()
}

fn redacted_file_name(path: &Path) -> PathBuf {
    match path.file_name() {
        Some(name) => path.with_file_name(redact(&name.to_string_lossy())),
        None => path.to_path_buf(),
    }
}

struct Section {
    title: String,
    start: usize,
    end: usize,
}

struct Chunk {
    title: String,
    first_line: usize,
    last_line: usize,
    text: String,
}

fn chunk(stem: &str, format: Format, text: &str) -> Vec<Chunk> {
    let lines: Vec<&str> = text.lines().collect();
    let mut chunks = Vec::new();
    for section in sections(stem, format, &lines) {
        pack_section(&lines, &section, &mut chunks);
    }
    chunks
}

fn sections(stem: &str, format: Format, lines: &[&str]) -> Vec<Section> {
    let heads = headings(format, lines);
    let first = heads.first().map_or(lines.len(), |head| head.0);
    let mut out = Vec::new();
    if first > 0 {
        out.push(Section {
            title: stem.to_string(),
            start: 0,
            end: first,
        });
    }
    for (i, (start, name)) in heads.iter().enumerate() {
        let end = heads.get(i + 1).map_or(lines.len(), |next| next.0);
        out.push(Section {
            title: section_title(stem, name),
            start: *start,
            end,
        });
    }
    out
}

fn section_title(stem: &str, name: &str) -> String {
    if name.is_empty() {
        stem.to_string()
    } else {
        format!("{stem} > {name}")
    }
}

fn headings(format: Format, lines: &[&str]) -> Vec<(usize, String)> {
    let mut heads = Vec::new();
    let mut in_fence = false;
    for (i, line) in lines.iter().enumerate() {
        let name = match format {
            Format::Markdown => {
                if line.trim_start().starts_with("```") {
                    in_fence = !in_fence;
                    continue;
                }
                if in_fence {
                    continue;
                }
                heading_name(line)
            }
            Format::Python => def_name(line),
            Format::Plain => None,
        };
        if let Some(name) = name {
            heads.push((i, name.to_string()));
        }
    }
    heads
}

fn heading_name(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    let rest = &line[hashes..];
    ((1..=6).contains(&hashes) && (rest.is_empty() || rest.starts_with(' '))).then_some(rest.trim())
}

fn def_name(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("async def ")
        .or_else(|| line.strip_prefix("def "))
        .or_else(|| line.strip_prefix("class "))?;
    rest.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .filter(|name| !name.is_empty())
}

fn paragraphs(lines: &[&str], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = start;
    while i < end {
        if lines[i].trim().is_empty() {
            i += 1;
            continue;
        }
        let begin = i;
        while i < end && !lines[i].trim().is_empty() {
            i += 1;
        }
        out.push((begin, i));
    }
    out
}

fn pack_section(lines: &[&str], section: &Section, out: &mut Vec<Chunk>) {
    let title = section.title.as_str();
    let mut open: Option<(usize, usize, usize)> = None;
    for (start, end) in paragraphs(lines, section.start, section.end) {
        let unit = chars_of(&lines[start..end]);
        if unit > PASSAGE_CHARS {
            if let Some((a, b, _)) = open.take() {
                emit(out, title, &[], &lines[a..b], a);
            }
            split_unit(lines, start, end, title, out);
            continue;
        }
        open = Some(match open {
            Some((a, b, chars)) => {
                let grown = chars + chars_of(&lines[b..end]);
                if grown <= PASSAGE_CHARS {
                    (a, end, grown)
                } else {
                    emit(out, title, &[], &lines[a..b], a);
                    (start, end, unit)
                }
            }
            None => (start, end, unit),
        });
    }
    if let Some((a, b, _)) = open {
        emit(out, title, &[], &lines[a..b], a);
    }
}

fn split_unit(lines: &[&str], a: usize, b: usize, title: &str, out: &mut Vec<Chunk>) {
    let tables = tables(lines, a, b);
    let mut start = a;
    while start < b {
        if line_chars(lines[start]) > PASSAGE_CHARS {
            for piece in char_pieces(lines[start]) {
                emit(out, title, &[], &[piece.as_str()], start);
            }
            start += 1;
            continue;
        }
        let prefix: &[&str] = match continuation_header(&tables, start) {
            Some(header) => &lines[header..header + 2],
            None => &[],
        };
        let mut size = chars_of(prefix);
        let mut end = start;
        while end < b && (end == start || size + line_chars(lines[end]) <= PASSAGE_CHARS) {
            size += line_chars(lines[end]);
            end += 1;
        }
        emit(out, title, prefix, &lines[start..end], start);
        start = end;
    }
}

fn emit(out: &mut Vec<Chunk>, title: &str, prefix: &[&str], body: &[&str], first_index: usize) {
    let text = prefix
        .iter()
        .chain(body.iter())
        .copied()
        .collect::<Vec<&str>>()
        .join("\n");
    out.push(Chunk {
        title: title.to_string(),
        first_line: first_index + 1,
        last_line: first_index + body.len(),
        text,
    });
}

fn char_pieces(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    chars
        .chunks(PASSAGE_CHARS)
        .map(|piece| piece.iter().collect())
        .collect()
}

fn line_chars(line: &str) -> usize {
    line.chars().count() + 1
}

fn chars_of(lines: &[&str]) -> usize {
    lines.iter().map(|line| line_chars(line)).sum()
}

fn is_table_row(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

fn is_table_separator(line: &str) -> bool {
    is_table_row(line)
        && line.contains("---")
        && line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

/// Table spans as `(header_row, end)` absolute line indices, rows after the header included.
fn tables(lines: &[&str], a: usize, b: usize) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut i = a;
    while i + 1 < b {
        if is_table_row(lines[i]) && is_table_separator(lines[i + 1]) {
            let mut end = i + 2;
            while end < b && is_table_row(lines[end]) {
                end += 1;
            }
            found.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    found
}

fn continuation_header(tables: &[(usize, usize)], start: usize) -> Option<usize> {
    tables
        .iter()
        .find(|(header, end)| (header + 2..*end).contains(&start))
        .map(|(header, _)| *header)
}

fn redact(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut spans = telegram_spans(bytes);
    spans.extend(long_token_spans(bytes));
    spans.extend(key_value_spans(bytes));
    replace_spans(text, merge_spans(spans))
}

fn merge_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn replace_spans(text: &str, spans: Vec<(usize, usize)>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (start, end) in spans {
        out.push_str(&text[pos..start]);
        out.push_str(REDACTED);
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn run_end(bytes: &[u8], from: usize, keep: impl Fn(u8) -> bool) -> usize {
    from + bytes[from..].iter().take_while(|&&b| keep(b)).count()
}

fn telegram_spans(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() || (i > 0 && bytes[i - 1].is_ascii_digit()) {
            i += 1;
            continue;
        }
        let digits = run_end(bytes, i, |b| b.is_ascii_digit()) - i;
        let colon = i + digits;
        if (8..=10).contains(&digits) && bytes.get(colon) == Some(&b':') {
            let token_end = run_end(bytes, colon + 1, is_token_byte);
            if token_end - (colon + 1) >= 30 {
                spans.push((i, token_end));
                i = token_end;
                continue;
            }
        }
        i = colon;
    }
    spans
}

fn long_token_spans(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !is_token_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let end = run_end(bytes, i, is_token_byte);
        if end - i >= 32 && looks_like_secret(&bytes[i..end]) {
            spans.push((i, end));
        }
        i = end;
    }
    spans
}

fn looks_like_secret(run: &[u8]) -> bool {
    let has_letter = run.iter().any(u8::is_ascii_alphabetic);
    let has_digit = run.iter().any(u8::is_ascii_digit);
    let is_hash = run.iter().all(u8::is_ascii_hexdigit) && matches!(run.len(), 40 | 64);
    has_letter && has_digit && !is_hash
}

fn key_value_spans(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !is_token_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let end = run_end(bytes, i, is_token_byte);
        let key = String::from_utf8_lossy(&bytes[i..end]).to_ascii_lowercase();
        match is_secret_key(&key)
            .then(|| value_span(bytes, end))
            .flatten()
        {
            Some(span) => {
                spans.push(span);
                i = span.1;
            }
            None => i = end,
        }
    }
    spans
}

fn is_secret_key(key: &str) -> bool {
    SECRET_KEYS.iter().any(|name| key.contains(name))
        || SECRET_WORDS.iter().any(|word| has_word(key, word))
}

/// `word` occurs in `key` and is not part of a longer run of letters.
fn has_word(key: &str, word: &str) -> bool {
    key.match_indices(word).any(|(at, _)| {
        let before = key[..at].chars().next_back();
        let after = key[at + word.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphabetic())
            && !after.is_some_and(|c| c.is_ascii_alphabetic())
    })
}

fn is_value_delim(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'"' | b'\'' | b'`')
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t')
}

/// Value after `key =`, `key:`, `"key":`, or a default argument `"key", "value"`.
/// Returns the byte range of the value alone.
fn value_span(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let pos = run_end(bytes, from, |b| {
        matches!(b, b'"' | b'\'' | b']' | b'*' | b' ' | b'\t')
    });
    match *bytes.get(pos)? {
        b',' => {
            // Only a quoted default counts, so a bare variable name is kept.
            let pos = run_end(bytes, pos + 1, is_blank);
            quote_at(bytes, pos).and_then(|quote| quoted_span(bytes, quote))
        }
        sep @ (b'=' | b':') => {
            if bytes.get(pos + 1) == Some(&b'=') {
                return None;
            }
            let mut pos = pos + 1;
            if sep == b':'
                && let Some(end) = annotation_end(bytes, pos)
            {
                pos = end;
            }
            let pos = run_end(bytes, pos, |b| matches!(b, b'*' | b' ' | b'\t'));
            match quote_at(bytes, pos) {
                Some(quote) => quoted_span(bytes, quote),
                None => {
                    let end = run_end(bytes, pos, |b| !is_value_delim(b));
                    (pos < end).then_some((pos, end))
                }
            }
        }
        _ => None,
    }
}

/// Skips a type annotation such as ` str` or ` dict[str, int]` before `=`.
fn annotation_end(bytes: &[u8], from: usize) -> Option<usize> {
    let start = run_end(bytes, from, is_blank);
    let mut i = start;
    let mut depth = 0usize;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'[' => depth += 1,
            b']' => depth = depth.checked_sub(1)?,
            b',' | b' ' | b'\t' | b'|' if depth > 0 => {}
            b if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.') => {}
            b' ' | b'\t' | b'=' if depth == 0 => break,
            _ => return None,
        }
        i += 1;
    }
    if depth != 0 || i == start || !bytes[start].is_ascii_alphabetic() {
        return None;
    }
    let eq = run_end(bytes, i, is_blank);
    (bytes.get(eq) == Some(&b'=') && bytes.get(eq + 1) != Some(&b'=')).then_some(eq + 1)
}

/// Index of the opening quote of a string literal at `pos`, after an optional
/// prefix of up to two letters from b, r, f and u.
fn quote_at(bytes: &[u8], pos: usize) -> Option<usize> {
    let after = run_end(bytes, pos, |b| {
        matches!(b.to_ascii_lowercase(), b'b' | b'r' | b'f' | b'u')
    });
    (after - pos <= 2 && matches!(bytes.get(after), Some(b'"' | b'\''))).then_some(after)
}

/// Byte range inside a quoted literal (single, double or triple quotes) that
/// starts at `pos`. `None` for an empty literal.
fn quoted_span(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    let &quote @ (b'"' | b'\'') = bytes.get(pos)? else {
        return None;
    };
    let triple = [quote; 3];
    let (start, end) = if bytes.get(pos..pos + 3) == Some(triple.as_slice()) {
        let start = pos + 3;
        let end = bytes[start..]
            .windows(3)
            .position(|window| window == triple.as_slice())
            .map_or(bytes.len(), |offset| start + offset);
        (start, end)
    } else {
        let start = pos + 1;
        let end = bytes[start..]
            .iter()
            .position(|&b| b == quote || b == b'\n')
            .map_or(bytes.len(), |offset| start + offset);
        (start, end)
    };
    (start < end).then_some((start, end))
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let segments = text.split(|c: char| !(is_word_char(c) || c == '_'));
    for segment in segments.filter(|s| !s.is_empty()) {
        let pieces: Vec<String> = segment
            .split('_')
            .filter(|piece| !piece.is_empty())
            .flat_map(camel_parts)
            .collect();
        if pieces.len() > 1 {
            out.push(pieces.concat());
        }
        out.extend(pieces);
    }
    out.retain(|token| !STOP_WORDS.contains(&token.as_str()));
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || ('\u{0900}'..='\u{097F}').contains(&c)
}

fn camel_parts(word: &str) -> Vec<String> {
    if !word.chars().any(char::is_uppercase) {
        return vec![word.to_lowercase()];
    }
    let chars: Vec<char> = word.chars().collect();
    let mut parts = Vec::new();
    let mut start = 0;
    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let c = chars[i];
        let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
        let lower_to_upper = (prev.is_lowercase() || prev.is_ascii_digit()) && c.is_uppercase();
        let acronym_end = prev.is_uppercase() && c.is_uppercase() && next_is_lower;
        if lower_to_upper || acronym_end {
            parts.push(chars[start..i].iter().collect::<String>());
            start = i;
        }
    }
    parts.push(chars[start..].iter().collect::<String>());
    parts.into_iter().map(|p| p.to_lowercase()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let path = std::env::temp_dir()
                .join(format!("knowledge-{name}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, rel: &str, contents: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap_or(&self.0)).expect("create parent");
            fs::write(&path, contents).expect("write file");
            path
        }

        fn root(&self) -> [(PathBuf, SourceKind); 1] {
            [(self.0.clone(), SourceKind::Document)]
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn file_names(knowledge: &Knowledge) -> Vec<String> {
        let mut names: Vec<String> = knowledge
            .passages
            .iter()
            .map(|p| p.path.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn check_text_matches_lines(text: &str, chunks: &[Chunk]) {
        let lines: Vec<&str> = text.lines().collect();
        for c in chunks {
            assert_eq!(c.text, lines[c.first_line - 1..c.last_line].join("\n"));
        }
    }

    #[test]
    fn chunks_markdown_by_heading_with_line_numbers() {
        let text = "# Intro\nHello there.\n\n## Results\nline a\nline b";
        let chunks = chunk("notes", Format::Markdown, text);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].title, "notes > Intro");
        assert_eq!((chunks[0].first_line, chunks[0].last_line), (1, 2));
        assert_eq!(chunks[1].title, "notes > Results");
        assert_eq!((chunks[1].first_line, chunks[1].last_line), (4, 6));
        assert_eq!(chunks[1].text, "## Results\nline a\nline b");
        check_text_matches_lines(text, &chunks);
    }

    #[test]
    fn markdown_ignores_headings_inside_code_fences() {
        let text = "# Real\nbody\n```\n# not a heading\n```\n";
        let chunks = chunk("doc", Format::Markdown, text);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].title, "doc > Real");
        assert_eq!((chunks[0].first_line, chunks[0].last_line), (1, 5));
    }

    #[test]
    fn chunks_python_by_top_level_definitions() {
        let text = "import os\n\ndef alpha():\n    return 1\n\nclass Beta:\n    pass\n";
        let chunks = chunk("mod", Format::Python, text);
        let got: Vec<(&str, usize, usize)> = chunks
            .iter()
            .map(|c| (c.title.as_str(), c.first_line, c.last_line))
            .collect();
        assert_eq!(
            got,
            vec![("mod", 1, 1), ("mod > alpha", 3, 4), ("mod > Beta", 6, 7)]
        );
    }

    #[test]
    fn plain_text_packs_paragraphs_and_splits_long_ones() {
        let long: Vec<String> = (0..40)
            .map(|i| format!("{i:02}{}", "y".repeat(57)))
            .collect();
        let text = format!("para one\nmore\n\npara two\n\n{}", long.join("\n"));
        let chunks = chunk("plain", Format::Plain, &text);
        let spans: Vec<(usize, usize)> =
            chunks.iter().map(|c| (c.first_line, c.last_line)).collect();
        assert_eq!(spans, vec![(1, 4), (6, 35), (36, 45)]);
        assert_eq!(chunks[0].text, "para one\nmore\n\npara two");
        assert!(chunks.iter().all(|c| c.title == "plain"));
        check_text_matches_lines(&text, &chunks);
    }

    #[test]
    fn oversized_single_line_is_cut_at_char_boundaries() {
        let line = "é".repeat(PASSAGE_CHARS * 2 + 5);
        let chunks = chunk("wide", Format::Plain, &line);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.first_line == 1 && c.last_line == 1));
        assert_eq!(chunks[2].text.chars().count(), 5);
    }

    #[test]
    fn split_table_repeats_header_rows_in_later_parts() {
        let mut text = String::from("## Table\n| a | b |\n|---|---|\n");
        for i in 0..30 {
            text.push_str(&format!("| {i:02} | {} |\n", "x".repeat(90)));
        }
        let chunks = chunk("notes", Format::Markdown, &text);
        assert!(chunks.len() > 1);
        assert_eq!(chunks[0].first_line, 1);
        for later in &chunks[1..] {
            assert!(later.text.starts_with("| a | b |\n|---|---|\n"));
            assert!(later.first_line > 3);
        }
        assert_eq!(chunks.last().map(|c| c.last_line), Some(33));
    }

    #[test]
    fn redacts_long_mixed_tokens() {
        let secret = "Ab3".repeat(12);
        let out = redact(&format!("key {secret} end"));
        assert!(!out.contains(&secret));
        assert_eq!(out, "key [redacted] end");
    }

    #[test]
    fn keeps_git_and_sha256_hashes_but_not_other_hex() {
        let git = "3f786850e387550fdab836ed7e6dc881de23001b";
        let sha: String = Sha256::digest(b"flowsurface")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(redact(&format!("commit {git}")), format!("commit {git}"));
        assert_eq!(redact(&format!("hash {sha}")), format!("hash {sha}"));
        let hex32 = "0123456789abcdef0123456789abcdef";
        assert!(!redact(hex32).contains(hex32));
    }

    #[test]
    fn keeps_runs_that_are_not_mixed() {
        let letters = "a".repeat(40);
        let digits = "1".repeat(40);
        assert_eq!(redact(&letters), letters);
        assert_eq!(redact(&digits), digits);
    }

    #[test]
    fn redacts_telegram_bot_tokens() {
        let token = "123456789:AAEhBOweik6ad9ttQXUIZLqhLBfT5KYC5kI";
        assert_eq!(token.len(), 45);
        assert_eq!(redact(&format!("bot {token} ok")), "bot [redacted] ok");
    }

    #[test]
    fn redacts_secret_key_values_and_keeps_keys() {
        let cases = [
            ("api_key = \"sk-live-123\"", "api_key = \"[redacted]\""),
            ("password: hunter2", "password: [redacted]"),
            ("\"token\": \"abc123\"", "\"token\": \"[redacted]\""),
            ("SECRET=bare-value", "SECRET=[redacted]"),
            ("token: none here", "token: [redacted] here"),
            ("the token is fine", "the token is fine"),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(input), expected, "input: {input}");
        }
    }

    #[test]
    fn titles_and_file_names_are_redacted_too() {
        let secret = "Ab3".repeat(12);
        let path = PathBuf::from(format!("/notes/{secret}.md"));
        let passages = passages_of(
            &path,
            SourceKind::Document,
            &secret,
            Format::Markdown,
            "# Plan\nbody here\n",
        );
        assert_eq!(passages.len(), 1);
        assert_eq!(passages[0].title, "[redacted] > Plan");
        assert!(!passages[0].path.to_string_lossy().contains(&secret));
        assert!(
            passages[0]
                .path
                .to_string_lossy()
                .ends_with("[redacted].md")
        );

        let heading = passages_of(
            Path::new("/notes/plan.md"),
            SourceKind::Document,
            "plan",
            Format::Markdown,
            "# api_key = fake-key-123\nbody\n",
        );
        assert_eq!(heading[0].title, "plan > api_key = [redacted]");
        assert!(!heading[0].text.contains("fake-key-123"));
    }

    #[test]
    fn annotated_assignments_redact_the_value_not_the_type() {
        assert_eq!(
            redact("API_KEY: str = \"fake-key-123\""),
            "API_KEY: str = \"[redacted]\""
        );
        assert_eq!(
            redact("token: Optional[str] = fake-token"),
            "token: Optional[str] = [redacted]"
        );
    }

    #[test]
    fn string_prefixes_redact_the_literal() {
        let cases = [
            ("secret = b\"fake-abc\"", "secret = b\"[redacted]\""),
            ("token = rb'fake-xyz'", "token = rb'[redacted]'"),
            ("password = F\"fake-f\"", "password = F\"[redacted]\""),
            ("api_key = u'fake-u'", "api_key = u'[redacted]'"),
            ("secret = Br\"fake-mixed\"", "secret = Br\"[redacted]\""),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(input), expected, "input: {input}");
        }
    }

    #[test]
    fn default_arguments_of_secret_names_are_redacted() {
        assert_eq!(
            redact("os.getenv(\"API_SECRET\", \"fake-default\")"),
            "os.getenv(\"API_SECRET\", \"[redacted]\")"
        );
        assert_eq!(
            redact("os.environ.get(\"API_KEY\", \"x\")"),
            "os.environ.get(\"API_KEY\", \"[redacted]\")"
        );
        assert_eq!(
            redact("os.getenv(\"API_KEY\", fallback)"),
            "os.getenv(\"API_KEY\", fallback)"
        );
    }

    #[test]
    fn triple_quoted_values_are_redacted() {
        assert_eq!(
            redact("password = \"\"\"fake-triple\"\"\""),
            "password = \"\"\"[redacted]\"\"\""
        );
        assert_eq!(
            redact("api_key = '''fake-single'''"),
            "api_key = '''[redacted]'''"
        );
    }

    #[test]
    fn dict_entries_with_secret_names_are_redacted() {
        assert_eq!(
            redact("{\"api_secret\": \"fake-dict\"}"),
            "{\"api_secret\": \"[redacted]\"}"
        );
    }

    #[test]
    fn more_secret_key_names_are_redacted() {
        let names = [
            "passphrase",
            "private_key",
            "privatekey",
            "passwd",
            "pwd",
            "mnemonic",
            "seed_phrase",
            "chat_id",
            "bot_token",
            "access_key",
            "auth",
        ];
        for name in names {
            let input = format!("{name} = fake-value-1");
            assert_eq!(redact(&input), format!("{name} = [redacted]"), "{name}");
        }
    }

    #[test]
    fn ordinary_words_that_contain_key_names_are_kept() {
        for line in [
            "author: Jane Doe",
            "key_level = 3",
            "oauth_flow = fake",
            "pwdir = fake",
        ] {
            assert_eq!(redact(line), line);
        }
    }

    #[test]
    fn zero_x_hex_is_redacted_and_file_hashes_stay() {
        let sha: String = Sha256::digest(b"flowsurface")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(redact(&format!("0x{sha}")), REDACTED);
        assert_eq!(redact(&sha), sha);
    }

    #[test]
    fn stamp_changes_when_files_are_added_edited_or_removed() {
        let dir = TempDir::new("stamp");
        let note = dir.write("note.md", "# Note\nfirst");
        let before = stamp(&dir.root(), || false).expect("stamp");
        assert_eq!(before.files, 1);
        assert_eq!(stamp(&dir.root(), || false).expect("stamp"), before);

        dir.write("more.md", "# More\nsecond");
        let added = stamp(&dir.root(), || false).expect("stamp");
        assert_eq!(added.files, 2);
        assert_ne!(added, before);

        let file = fs::File::options().write(true).open(&note).expect("open");
        file.set_modified(SystemTime::now() + std::time::Duration::from_secs(60))
            .expect("set time");
        let edited = stamp(&dir.root(), || false).expect("stamp");
        assert_eq!(edited.files, 2);
        assert!(edited.newest > added.newest);

        fs::remove_file(&note).expect("remove");
        assert_eq!(stamp(&dir.root(), || false).expect("stamp").files, 1);
    }

    #[test]
    fn skips_secret_hidden_and_vendored_names_and_symlinks() {
        let dir = TempDir::new("skips");
        dir.write("ok.md", "# Ok\nkeep me");
        dir.write("real/nested.md", "# Nested\nkeep too");
        for name in [
            "secret_plan.md",
            "my_credentials.txt",
            "password.txt",
            "api_key_notes.md",
            "APIKEY.md",
            "token.md",
            "config.md",
            "config-dev.txt",
            ".hidden.md",
            "prod.env",
            "data.json",
        ] {
            dir.write(name, "# Hidden\nnope");
        }
        for sub in [
            "node_modules",
            "target",
            "__pycache__",
            "venv",
            ".git",
            ".cache",
        ] {
            dir.write(&format!("{sub}/inner.md"), "# Inner\nnope");
        }
        dir.write("latin.txt", b"caf\xe9 menu");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("ok.md"), dir.path().join("link.md"))
                .expect("file symlink");
            std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("alias"))
                .expect("dir symlink");
        }
        let knowledge = Knowledge::build(&dir.root(), || false).expect("build");
        let names = file_names(&knowledge);
        let real = dir
            .path()
            .join("real/nested.md")
            .to_string_lossy()
            .into_owned();
        let ok = dir.path().join("ok.md").to_string_lossy().into_owned();
        let latin = dir.path().join("latin.txt").to_string_lossy().into_owned();
        let mut expected = vec![ok, real, latin];
        expected.sort();
        assert_eq!(names, expected);
        assert!(
            knowledge
                .passages
                .iter()
                .any(|p| p.text.contains("menu") && p.text.contains('\u{fffd}'))
        );
    }

    #[test]
    fn missing_root_is_recorded_and_single_file_root_works() {
        let dir = TempDir::new("roots");
        let file = dir.write("notes.txt", "single file root");
        let roots = [
            (dir.path().join("nope"), SourceKind::Journal),
            (file, SourceKind::Report),
        ];
        let knowledge = Knowledge::build(&roots, || false).expect("build");
        let summary = knowledge.summary();
        assert_eq!(summary.files, 1);
        assert_eq!(summary.skipped.len(), 1);
        assert_eq!(summary.skipped[0].1, "does not exist");
        assert_eq!(knowledge.passages[0].kind, SourceKind::Report);
    }

    #[test]
    fn python_files_are_strategies_whatever_the_root_says() {
        let dir = TempDir::new("kinds");
        dir.write("ema.py", "def ema():\n    return 1\n");
        let knowledge = Knowledge::build(&dir.root(), || false).expect("build");
        assert_eq!(knowledge.passages[0].kind, SourceKind::Strategy);
        assert_eq!(knowledge.passages[0].title, "ema > ema");
    }

    #[test]
    fn enforces_file_count_size_depth_and_total_limits() {
        let dir = TempDir::new("limits");
        dir.write("a_big.md", "# Big\n".repeat(20));
        dir.write("b.md", "# B\nbravo");
        dir.write("c.md", "# C\ncharlie");
        dir.write("d.md", "# D\ndelta");
        dir.write("deep/er/x.md", "# X\nxray");
        let roots = dir.root();
        let limits = Limits {
            file_bytes: 100,
            files: 2,
            total_bytes: 1_000,
            depth: 1,
        };
        let knowledge = build_with_limits(&roots, limits, || false).expect("build");
        let skipped = &knowledge.summary().skipped;
        let reason_for = |name: &str| {
            skipped
                .iter()
                .find(|(p, _)| p.ends_with(name))
                .map(|(_, r)| r.clone())
                .unwrap_or_default()
        };
        assert!(reason_for("a_big.md").contains("larger than"));
        assert!(reason_for("d.md").contains("more than 2 files"));
        assert!(reason_for("er").contains("nested more than 1"));
        assert_eq!(knowledge.summary().files, 2);
        assert_eq!(file_names(&knowledge).len(), 2);

        let tight = Limits {
            file_bytes: 100,
            files: 10,
            total_bytes: 10,
            depth: 12,
        };
        let knowledge = build_with_limits(&roots, tight, || false).expect("build");
        assert_eq!(knowledge.summary().files, 1);
        assert!(
            knowledge
                .summary()
                .skipped
                .iter()
                .any(|(_, r)| r.contains("limit on indexed text"))
        );
    }

    #[test]
    fn cancel_stops_indexing() {
        let dir = TempDir::new("cancel");
        dir.write("a.md", "# A\nalpha");
        let result = Knowledge::build(&dir.root(), || true);
        assert!(matches!(result, Err(KnowledgeError::Cancelled)));
    }

    #[test]
    fn repeated_builds_are_identical() {
        let dir = TempDir::new("determinism");
        for i in 0..20 {
            dir.write(
                &format!("n{i:02}.md"),
                format!("# Note {i}\nbody with alpha {i} and beta\n"),
            );
        }
        let a = Knowledge::build(&dir.root(), || false).expect("build");
        let b = Knowledge::build(&dir.root(), || false).expect("build");
        assert_eq!(a.passages, b.passages);
        assert_eq!(a.summary(), b.summary());
        assert_eq!(a.search("alpha beta", 10), b.search("alpha beta", 10));
    }

    #[test]
    fn camel_case_names_match_their_words() {
        let kb = Knowledge::from_texts(vec![
            (
                SourceKind::Strategy,
                "ema".to_string(),
                "class EmaTrendFollowing:\n    pass".to_string(),
            ),
            (
                SourceKind::Document,
                "misc".to_string(),
                "lunch menu".to_string(),
            ),
        ]);
        let by_words = kb.search("trend following", 5);
        assert_eq!(by_words[0].passage.title, "ema");
        let joined = kb.search("ematrendfollowing", 5);
        assert_eq!(joined[0].passage.title, "ema");
        assert_eq!(kb.search("ema_trend", 5)[0].passage.title, "ema");
    }

    #[test]
    fn hinglish_question_ranks_the_right_passage() {
        let kb = Knowledge::from_texts(vec![
            (
                SourceKind::Journal,
                "d1".to_string(),
                "Stop loss ko entry se 2% par set karo, yeh rule hai.".to_string(),
            ),
            (
                SourceKind::Journal,
                "d2".to_string(),
                "Position size ka formula balance ke hisaab se hota hai.".to_string(),
            ),
            (
                SourceKind::Journal,
                "d3".to_string(),
                "Daily loss limit 5% hai.".to_string(),
            ),
        ]);
        let hits = kb.search("stop loss kya hai", 5);
        let titles: Vec<&str> = hits.iter().map(|h| h.passage.title.as_str()).collect();
        assert_eq!(titles, vec!["d1", "d3"]);
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn devanagari_terms_are_matched() {
        let kb = Knowledge::from_texts(vec![
            (
                SourceKind::Report,
                "r1".to_string(),
                "स्टॉप लॉस का नियम है।".to_string(),
            ),
            (SourceKind::Report, "r2".to_string(), "बैलेंस शीट".to_string()),
        ]);
        let hits = kb.search("स्टॉप लॉस", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].passage.title, "r1");
    }

    #[test]
    fn query_without_usable_words_returns_nothing() {
        let kb = Knowledge::from_texts(vec![(
            SourceKind::Document,
            "doc".to_string(),
            "the is a of".to_string(),
        )]);
        assert!(kb.search("the is a", 5).is_empty());
        assert!(kb.search("", 5).is_empty());
        assert!(kb.search("the", 0).is_empty());
    }

    #[test]
    fn at_most_three_hits_per_file() {
        let text: String = (0..6)
            .map(|i| format!("alpha {i} {}\n\n", "filler ".repeat(200)))
            .collect();
        let kb = Knowledge::from_texts(vec![
            (SourceKind::Document, "cap".to_string(), text),
            (
                SourceKind::Document,
                "other".to_string(),
                "alpha once".to_string(),
            ),
        ]);
        let hits = kb.search("alpha", 10);
        let capped = hits.iter().filter(|h| h.passage.title == "cap").count();
        assert_eq!(capped, HITS_PER_FILE);
        assert_eq!(hits.len(), HITS_PER_FILE + 1);
    }
}
