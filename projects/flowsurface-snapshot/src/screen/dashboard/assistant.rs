//! Assistant drawer: answers questions from the user's own research reports,
//! strategy notes, paper journal and the chart on screen.
//!
//! Find sources runs on this computer only. Ask Claude takes two presses: the
//! first shows every document that would be sent, the second sends exactly
//! that list. The approval covers that one list and no other question.
//!
//! Searching, indexing and the similarity check run on blocking threads, and
//! Claude is called through a task that can be aborted. Every job carries a
//! generation number, and a result from an older generation is dropped.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use data::assistant::claude::{self, Answer, LiveContext, MAX_QUESTION_CHARS, Question};
use data::assistant::knowledge::{Knowledge, Passage, SourceKind};
use data::journal::{self, EpisodeExcursion, JournalAnnotations, TradeEpisode};
use data::paper::PaperPositionSide;
use data::research::similar::{self, SimilarReport, SimilarSpec};
use data::research::workbench::{self, LabRun};
use data::research::{ResearchBar, ResearchDataset};
use exchange::{InstrumentId, Timeframe, UnixMs, Volume};
use iced::task::Handle;
use iced::widget::text::Wrapping;
use iced::widget::{button, column, container, row, scrollable, text, text_input};
use iced::{Element, Length, Task, Theme};

use super::paper_desk::format_dollars;
use super::research::REPORT_DIR;
use crate::style::text_size;

const SEARCH_LIMIT: usize = 8;
const SNIPPET_CHARS: usize = 200;
const RESEARCH_CHARS: usize = 24_000;
const JOURNAL_ROWS: usize = 40;
const CHART_ROWS: usize = 30;
const CHART_SHORT: usize = 24;
const CHART_LONG: usize = 100;
const SIMILAR_MIN_BARS: usize = 500;
/// Same fixed seed as the research drawer, so the same chart gives the same
/// similarity result.
const RUN_SEED: u64 = 42;
const SIMILAR_MATCH_ROWS: usize = 20;
const FOLDERS_FILE: &str = "assistant/folders.json";
const BODY_HEIGHT: f32 = 340.0;
const SEND_NOTE: &str = "Ask Claude sends your question and the sources listed below to Anthropic. Nothing is sent by Find sources.";
const EMPTY_QUESTION: &str = "Type a question first.";
const NO_KEY_TEXT: &str = "Save a Claude API key under Settings to ask Claude.";
const CHECKING_KEY_TEXT: &str = "Checking for a Claude API key...";
const BUSY_TEXT: &str = "Wait for the current step to finish, or press Cancel.";
const NO_SOURCES_TEXT: &str =
    "No sources matched this question. Try other words, or add a strategy folder under Settings.";
const ORDERS_TEXT: &str = "The assistant cannot place orders.";

/// What the dashboard collects from the app for one search or ask.
#[derive(Debug, Clone, Default)]
pub struct Live {
    /// Text the app writes about the chart, the paper journal and the latest research run.
    pub items: Vec<LiveContext>,
    /// Bars of the focused chart, when there are enough of them to compare.
    pub similar: Option<SimilarInput>,
    /// Things the app could not add, shown under the search.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SimilarInput {
    /// Chart name used in the similarity text, for example "BTCUSDT 1h".
    pub label: String,
    pub dataset: Arc<ResearchDataset>,
}

/// One closed bar of the chart, as the assistant text needs it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChartBar {
    pub time: UnixMs,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    /// Buy and sell volume the feed reported itself, `None` when it did not.
    pub native: Option<(f64, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChartInfo {
    pub ticker: String,
    pub timeframe: String,
    /// Where the bars come from, for example "DEMO data (generated, not real prices)".
    pub source: &'static str,
}

/// A document shown in the sources list. Same order and filter as
/// [`Question::documents`], so the numbers match the citations in an answer.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceRow {
    pub title: String,
    pub kind: &'static str,
    pub text: String,
}

/// A key typed into the panel. Its Debug output never shows the text.
#[derive(Clone, Default)]
pub struct SecretText(String);

impl SecretText {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretText(<redacted>)")
    }
}

/// Whether a key is saved in the keychain, and whether the SDK finds one in
/// the environment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyState {
    pub saved: bool,
    pub sdk: bool,
}

#[derive(Debug, Clone)]
pub struct Search {
    pub question: Question,
    /// Set when this search built the index.
    index: Option<Indexed>,
    notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Indexed {
    knowledge: Arc<Knowledge>,
    folder: String,
}

#[derive(Debug, Clone)]
pub enum Message {
    QuestionChanged(String),
    FindSources,
    AskPressed,
    SendPressed,
    CancelPressed,
    RebuildIndex,
    ToggleSettings,
    StrategyFolderChanged(String),
    KeyChanged(SecretText),
    SaveKey,
    RemoveKey,
    KeysLoaded(KeyState),
    KeySaved(Result<(), String>),
    KeyRemoved(Result<(), String>),
    ToggleSource(usize),
    SearchFinished {
        generation: u64,
        result: Result<Search, String>,
    },
    IndexFinished {
        generation: u64,
        result: Result<Indexed, String>,
    },
    AskFinished {
        generation: u64,
        result: Result<Answer, String>,
    },
}

impl Message {
    /// True for the messages that need the app's current state. The dashboard
    /// collects that state only for these.
    pub fn needs_context(&self) -> bool {
        matches!(self, Self::FindSources | Self::AskPressed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Find,
    Preview,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    Searching(Purpose),
    Indexing,
    Asking,
}

#[derive(Default)]
pub struct AssistantPanel {
    question: String,
    strategy_folder: String,
    settings_open: bool,
    key_input: SecretText,
    keys: Option<KeyState>,
    key_error: Option<String>,
    knowledge: Option<Arc<Knowledge>>,
    /// The strategy folder the current index was built from.
    indexed_folder: Option<String>,
    index_error: Option<String>,
    generation: u64,
    work: Option<Work>,
    cancel: Option<Arc<AtomicBool>>,
    handle: Option<Handle>,
    /// The question and documents of the last finished search.
    found: Option<Question>,
    /// Documents waiting for the second press. Cleared by any edit and by sending.
    preview: Option<Question>,
    sources: Vec<SourceRow>,
    expanded: BTreeSet<usize>,
    notes: Vec<String>,
    answer: Option<Answer>,
    error: Option<String>,
}

fn kind_label(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Report => "Research report",
        SourceKind::Journal => "Journal",
        SourceKind::Strategy => "Strategy code",
        SourceKind::Document => "Note or document",
    }
}

/// Every document that would be sent, in the order [`Question::documents`]
/// uses, with the kind and full text kept for the sources list.
pub fn source_rows(question: &Question) -> Vec<SourceRow> {
    let live = question
        .live
        .iter()
        .filter(|item| !item.text.trim().is_empty())
        .map(|item| SourceRow {
            title: item.title.clone(),
            kind: "Live app data",
            text: item.text.clone(),
        });
    let passages = question
        .passages
        .iter()
        .filter(|passage| !passage.text.trim().is_empty())
        .map(|passage| SourceRow {
            title: format!(
                "{} (lines {}-{})",
                passage.title, passage.first_line, passage.last_line
            ),
            kind: kind_label(passage.kind),
            text: passage.text.clone(),
        });
    live.chain(passages).collect()
}

/// Shortens text on a line boundary. Adds a note when it cut anything.
pub fn cut_on_lines(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for line in text.lines() {
        let cost = line.chars().count() + 1;
        if used + cost > max_chars {
            break;
        }
        out.push_str(line);
        out.push('\n');
        used += cost;
    }
    out.push_str(&format!(
        "\n[The report was cut here at {max_chars} characters. The rest is not included.]"
    ));
    out
}

/// Buy and sell volume the feed reported itself. Inferred or unknown volume
/// does not count, so the delta is never a guess.
pub fn native_buy_sell(volume: Volume) -> Option<(f64, f64)> {
    match volume {
        Volume::BuySell(buy, sell) => Some((buy.to_f64(), sell.to_f64())),
        Volume::Classified {
            native_buy,
            native_sell,
            ..
        } if native_buy.to_f64() + native_sell.to_f64() > 0.0 => {
            Some((native_buy.to_f64(), native_sell.to_f64()))
        }
        Volume::Classified { .. } | Volume::TotalOnly(_) => None,
    }
}

fn utc_time(time: UnixMs) -> String {
    time.format_utc("%Y-%m-%d %H:%M UTC")
        .unwrap_or_else(|| "unknown time".to_owned())
}

fn num(value: f64) -> String {
    format!("{value}")
}

fn signed(value: f64) -> String {
    format!("{value:+}")
}

fn delta_text(bar: &ChartBar) -> String {
    bar.native
        .map_or_else(|| "n/a".to_owned(), |(buy, sell)| signed(buy - sell))
}

fn change_text(bars: &[ChartBar], lookback: usize) -> String {
    let Some(last) = bars.last() else {
        return "not available".to_owned();
    };
    let Some(base_index) = bars.len().checked_sub(lookback + 1) else {
        return "not enough closed bars".to_owned();
    };
    let base = bars[base_index].close;
    if base == 0.0 || !base.is_finite() {
        return "not available".to_owned();
    }
    format!(
        "{:+.2}% (close {} now, close {} {lookback} bars earlier)",
        (last.close - base) / base * 100.0,
        num(last.close),
        num(base),
    )
}

/// Text for the chart on screen: the last closed bar, the changes over the
/// last 24 and 100 bars, the 100-bar range and the last 30 bars. Returns
/// `None` when there are no closed bars.
pub fn chart_context(info: &ChartInfo, bars: &[ChartBar]) -> Option<LiveContext> {
    let last = *bars.last()?;
    let window = &bars[bars.len().saturating_sub(CHART_LONG)..];
    let high = window
        .iter()
        .map(|bar| bar.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let low = window
        .iter()
        .map(|bar| bar.low)
        .fold(f64::INFINITY, f64::min);
    let delta = match last.native {
        Some((buy, sell)) => format!(
            "Delta of the last closed bar (buy minus sell, from the feed's own volume): {}",
            signed(buy - sell)
        ),
        None => "Delta of the last closed bar: not available, this feed does not report buy and sell volume".to_owned(),
    };
    let mut lines = vec![
        format!("Ticker: {}", info.ticker),
        format!("Timeframe: {}", info.timeframe),
        format!("Data: {}", info.source),
        format!("Closed bars on the chart: {}", bars.len()),
        format!("Last closed bar: {}", utc_time(last.time)),
        format!(
            "Last closed bar OHLCV: open {}, high {}, low {}, close {}, volume {}",
            num(last.open),
            num(last.high),
            num(last.low),
            num(last.close),
            num(last.volume),
        ),
        format!(
            "Change over the last {CHART_SHORT} bars: {}",
            change_text(bars, CHART_SHORT)
        ),
        format!(
            "Change over the last {CHART_LONG} bars: {}",
            change_text(bars, CHART_LONG)
        ),
        format!(
            "High and low of the last {} bars: high {}, low {}",
            window.len(),
            num(high),
            num(low)
        ),
        delta,
        format!(
            "Last {} closed bars, oldest first (time, open, high, low, close, volume, delta):",
            CHART_ROWS.min(bars.len())
        ),
    ];
    for bar in &bars[bars.len().saturating_sub(CHART_ROWS)..] {
        lines.push(format!(
            "{} {} {} {} {} {} {}",
            utc_time(bar.time),
            num(bar.open),
            num(bar.high),
            num(bar.low),
            num(bar.close),
            num(bar.volume),
            delta_text(bar),
        ));
    }
    Some(LiveContext {
        title: format!("Chart: {} {}, {}", info.ticker, info.timeframe, info.source),
        text: lines.join("\n"),
    })
}

/// Similarity input for the chart, when the chart has enough closed bars.
/// `bars` must be closed bars only, oldest first.
pub fn similar_input(
    label: String,
    instrument: InstrumentId,
    timeframe: Timeframe,
    bars: &[ChartBar],
) -> Result<Option<SimilarInput>, String> {
    if bars.len() < SIMILAR_MIN_BARS {
        return Ok(None);
    }
    let research: Vec<ResearchBar> = bars
        .iter()
        .map(|bar| ResearchBar::new(bar.time, bar.open, bar.high, bar.low, bar.close, bar.volume))
        .collect();
    let dataset =
        ResearchDataset::new(instrument, timeframe, research).map_err(|error| error.to_string())?;
    Ok(Some(SimilarInput {
        label,
        dataset: Arc::new(dataset),
    }))
}

/// Text for the closed paper trades: totals, stats by setup and the newest
/// closed trades with their reasons and mistake tags. `None` when no trade
/// has closed.
pub fn journal_context(
    mut episodes: Vec<TradeEpisode>,
    annotations: &JournalAnnotations,
    excursions: &BTreeMap<u64, EpisodeExcursion>,
    max_drawdown_cents: i64,
) -> Option<LiveContext> {
    annotations.apply_setup_overrides(&mut episodes);
    if !episodes.iter().any(TradeEpisode::is_closed) {
        return None;
    }
    let overall = journal::stats(&episodes);
    let profit_factor = overall.profit_factor_milli.map_or_else(
        || "none, there are no losing trades".to_owned(),
        |milli| format!("{:.3}", milli as f64 / 1000.0),
    );
    let mut lines = vec![
        "PAPER journal: simulated trades only, with no broker and no real money.".to_owned(),
        format!(
            "Closed trades: {}. Wins: {}. Losses: {}. Win rate: {:.1}%.",
            overall.trade_count,
            overall.win_count,
            overall.loss_count,
            overall.win_rate_bps as f64 / 100.0,
        ),
        format!(
            "Net P&L after fees: {}. Expectancy per trade: {}.",
            format_dollars(overall.net_pnl),
            format_dollars(overall.expectancy_cents),
        ),
        format!(
            "Average win: {}. Average loss: {}. Best trade: {}. Worst trade: {}.",
            format_dollars(overall.avg_win),
            format_dollars(overall.avg_loss),
            format_dollars(overall.best),
            format_dollars(overall.worst),
        ),
        format!(
            "Profit factor: {profit_factor}. Longest run of losing trades: {}. Max drawdown: {}.",
            overall.max_consecutive_losses,
            format_dollars(max_drawdown_cents),
        ),
        "By setup:".to_owned(),
    ];
    for (setup, stats) in journal::stats_by_setup(&episodes) {
        lines.push(format!(
            "  {setup}: {} trades, win rate {:.1}%, net {}, expectancy {}",
            stats.trade_count,
            stats.win_rate_bps as f64 / 100.0,
            format_dollars(stats.net_pnl),
            format_dollars(stats.expectancy_cents),
        ));
    }

    let mut closed: Vec<&TradeEpisode> = episodes.iter().filter(|e| e.is_closed()).collect();
    closed.sort_by(|a, b| {
        b.open_time
            .as_u64()
            .cmp(&a.open_time.as_u64())
            .then(b.open_ledger_index.cmp(&a.open_ledger_index))
    });
    lines.push(format!(
        "Newest {} closed trades, newest first:",
        JOURNAL_ROWS.min(closed.len())
    ));
    for episode in closed.into_iter().take(JOURNAL_ROWS) {
        lines.push(trade_row(episode, annotations, excursions));
    }
    Some(LiveContext {
        title: "PAPER journal (simulated, no broker)".to_owned(),
        text: lines.join("\n"),
    })
}

fn trade_row(
    episode: &TradeEpisode,
    annotations: &JournalAnnotations,
    excursions: &BTreeMap<u64, EpisodeExcursion>,
) -> String {
    let index = episode.open_ledger_index;
    let side = match episode.side {
        PaperPositionSide::Short => "short",
        PaperPositionSide::Long | PaperPositionSide::Flat => "long",
    };
    let exit = episode
        .avg_exit_price
        .map_or_else(|| "open".to_owned(), |price| price.to_f64().to_string());
    let (mae, mfe) = match excursions.get(&index) {
        Some(range) => {
            let excursion = journal::excursion_for(episode, range);
            (
                format_dollars(excursion.mae_cents),
                format_dollars(excursion.mfe_cents),
            )
        }
        None => ("n/a".to_owned(), "n/a".to_owned()),
    };
    let notes = annotations.get(index);
    let mistakes = notes
        .map(|n| n.mistake_tags.join(", "))
        .filter(|tags| !tags.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    let entry_reason = notes
        .and_then(|n| n.entry_reason.as_deref())
        .unwrap_or("none written");
    let exit_reason = notes
        .and_then(|n| n.exit_reason.as_deref())
        .unwrap_or("none written");
    let setup = episode.setup.as_deref().unwrap_or(journal::UNTAGGED_SETUP);
    format!(
        "{} {} {side} qty {} in {} out {exit} net {} MAE {mae} MFE {mfe} setup {setup} mistakes {mistakes} | entry reason: {entry_reason} | exit reason: {exit_reason}",
        episode
            .open_time
            .format_utc("%Y-%m-%d %H:%M")
            .unwrap_or_else(|| "?".to_owned()),
        episode.instrument,
        episode.entry_qty.to_f64(),
        episode.avg_entry_price.to_f64(),
        format_dollars(episode.net_pnl_cents),
    )
}

/// Text for the latest finished research run, cut at [`RESEARCH_CHARS`].
pub fn research_context(run: &LabRun) -> LiveContext {
    LiveContext {
        title: format!("Latest research run: {} {}", run.pair, run.timeframe),
        text: cut_on_lines(&workbench::render_markdown(run), RESEARCH_CHARS),
    }
}

/// Text for the similarity check. The data layer returns one summary string
/// and no separate warning list, so the caveats are written here.
pub fn similar_context(label: &str, spec: SimilarSpec, report: &SimilarReport) -> LiveContext {
    let mut lines = vec![
        format!(
            "Similar past setups on {label}: the last closed {}-bar stretch compared with past stretches of the same length, and what the next {} bars did after each.",
            spec.window, spec.horizon
        ),
        report.summary.clone(),
        format!(
            "p-value: {:.4}. This is one comparison and it is not corrected for the other stretches, charts or strategies that could have been compared.",
            report.p_value
        ),
        "Warnings: this describes past data only and is not a forecast. Forward moves are close to close, before fees and slippage.".to_owned(),
        "Matches (start to end, then the move over the next bars):".to_owned(),
    ];
    for matched in report.matches.iter().take(SIMILAR_MATCH_ROWS) {
        lines.push(format!(
            "{} to {}: {:+.1} bps",
            utc_time(matched.start),
            utc_time(matched.end),
            matched.forward_bps,
        ));
    }
    LiveContext {
        title: format!("Similar past setups on {label}"),
        text: lines.join("\n"),
    }
}

/// The knowledge roots: the reports folder research writes to, and the
/// optional strategy folder.
fn knowledge_roots(strategy_folder: &str) -> Vec<(PathBuf, SourceKind)> {
    let mut roots = vec![(data::data_path(Some(REPORT_DIR)), SourceKind::Report)];
    if !strategy_folder.is_empty() {
        roots.push((PathBuf::from(strategy_folder), SourceKind::Strategy));
    }
    roots
}

fn index_error_text(error: data::assistant::knowledge::KnowledgeError) -> String {
    use data::assistant::knowledge::KnowledgeError;
    match error {
        KnowledgeError::Cancelled => "Indexing was stopped.".to_owned(),
        KnowledgeError::Io { .. } => {
            "A folder you chose could not be read. Check the path, then try again.".to_owned()
        }
    }
}

fn build_index_blocking(
    roots: &[(PathBuf, SourceKind)],
    cancel: &AtomicBool,
) -> Result<Arc<Knowledge>, String> {
    Knowledge::build(roots, || cancel.load(Ordering::Acquire))
        .map(Arc::new)
        .map_err(index_error_text)
}

struct SearchJob {
    text: String,
    folder: String,
    roots: Vec<(PathBuf, SourceKind)>,
    existing: Option<Arc<Knowledge>>,
    live: Live,
}

fn search_blocking(job: SearchJob, cancel: &AtomicBool) -> Result<Search, String> {
    let (knowledge, index) = match job.existing {
        Some(knowledge) => (knowledge, None),
        None => {
            let knowledge = build_index_blocking(&job.roots, cancel)?;
            let indexed = Indexed {
                knowledge: Arc::clone(&knowledge),
                folder: job.folder,
            };
            (knowledge, Some(indexed))
        }
    };
    let passages: Vec<Passage> = knowledge
        .search(&job.text, SEARCH_LIMIT)
        .into_iter()
        .map(|hit| hit.passage)
        .collect();

    let mut live = job.live.items;
    let mut notes = job.live.notes;
    if let Some(input) = job.live.similar
        && let Some(end) = input.dataset.bars.len().checked_sub(1)
    {
        let spec = SimilarSpec::default();
        match similar::find_similar(&input.dataset, end, spec, RUN_SEED, || {
            cancel.load(Ordering::Acquire)
        }) {
            Ok(report) => live.push(similar_context(&input.label, spec, &report)),
            Err(error) => notes.push(format!("Similar setups were not checked: {error}.")),
        }
    }

    Ok(Search {
        question: Question {
            text: job.text,
            live,
            passages,
        },
        index,
        notes,
    })
}

async fn run_search(job: SearchJob, cancel: Arc<AtomicBool>) -> Result<Search, String> {
    tokio::task::spawn_blocking(move || search_blocking(job, &cancel))
        .await
        .map_err(|_| "Searching stopped unexpectedly. Try again.".to_owned())?
}

async fn run_index(
    roots: Vec<(PathBuf, SourceKind)>,
    folder: String,
    cancel: Arc<AtomicBool>,
) -> Result<Indexed, String> {
    let knowledge = tokio::task::spawn_blocking(move || build_index_blocking(&roots, &cancel))
        .await
        .map_err(|_| "Indexing stopped unexpectedly. Try again.".to_owned())??;
    Ok(Indexed { knowledge, folder })
}

async fn ask_claude(question: Question) -> Result<Answer, String> {
    let saved = tokio::task::spawn_blocking(claude::load_key)
        .await
        .map_err(|_| "Reading the saved key stopped unexpectedly. Try again.".to_owned())?;
    let client = claude::client(saved).map_err(|error| error.to_string())?;
    claude::ask(&client, &question)
        .await
        .map_err(|error| error.to_string())
}

async fn load_keys() -> KeyState {
    tokio::task::spawn_blocking(|| KeyState {
        saved: claude::load_key().is_some(),
        sdk: claude::client(None).is_ok(),
    })
    .await
    .unwrap_or_default()
}

async fn save_key_blocking(key: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || claude::save_key(&key))
        .await
        .map_err(|_| "Saving the key stopped unexpectedly. Try again.".to_owned())?
}

async fn remove_key_blocking() -> Result<(), String> {
    tokio::task::spawn_blocking(claude::delete_key)
        .await
        .map_err(|_| "Removing the key stopped unexpectedly. Try again.".to_owned())?
}

fn restore_folder() -> Option<String> {
    let bytes = std::fs::read(data::data_path(Some(FOLDERS_FILE))).ok()?;
    serde_json::from_slice::<String>(&bytes).ok()
}

/// Losing this file only means typing the folder again.
fn remember_folder(folder: &str) {
    let path = data::data_path(Some(FOLDERS_FILE));
    let written = serde_json::to_vec(folder)
        .map_err(std::io::Error::from)
        .and_then(|bytes| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, bytes)
        });
    if let Err(error) = written {
        log::warn!("Could not remember the assistant folder: {error}");
    }
}

fn ellipsize(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_owned()
    } else {
        let mut out: String = value.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn danger_text(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(theme.extended_palette().danger.base.color),
    }
}

fn label<'a>(value: &str) -> Element<'a, Message> {
    text(value.to_owned())
        .size(text_size::SMALL)
        .style(crate::style::text_color::muted)
        .into()
}

fn small<'a>(value: impl Into<String>) -> Element<'a, Message> {
    text(value.into()).size(text_size::SMALL).into()
}

fn danger<'a>(value: impl Into<String>) -> Element<'a, Message> {
    text(value.into())
        .size(text_size::SMALL)
        .style(danger_text)
        .into()
}

impl AssistantPanel {
    /// Called when the drawer opens: restores the saved folder and checks
    /// which keys exist. Nothing is searched or sent here.
    pub fn open(&mut self) -> Task<Message> {
        if cfg!(test) {
            return Task::none();
        }
        if self.strategy_folder.is_empty()
            && let Some(folder) = restore_folder()
        {
            self.strategy_folder = folder;
        }
        Task::perform(load_keys(), Message::KeysLoaded)
    }

    pub fn update(&mut self, message: Message, live: Live) -> Task<Message> {
        match message {
            Message::QuestionChanged(value) => {
                self.question = value;
                self.preview = None;
                self.answer = None;
                self.error = None;
                Task::none()
            }
            Message::FindSources => self.search(Purpose::Find, live),
            Message::AskPressed => self.ask_pressed(live),
            Message::SendPressed => self.send(),
            Message::CancelPressed => {
                self.cancel();
                Task::none()
            }
            Message::RebuildIndex => self.rebuild_index(),
            Message::ToggleSettings => {
                self.settings_open = !self.settings_open;
                Task::none()
            }
            Message::StrategyFolderChanged(value) => {
                self.strategy_folder = value;
                Task::none()
            }
            Message::KeyChanged(value) => {
                self.key_input = value;
                Task::none()
            }
            Message::SaveKey => self.save_key(),
            Message::RemoveKey => self.remove_key(),
            Message::KeysLoaded(state) => {
                self.keys = Some(state);
                Task::none()
            }
            Message::KeySaved(result) => {
                match result {
                    Ok(()) => {
                        let sdk = self.keys.is_some_and(|keys| keys.sdk);
                        self.keys = Some(KeyState { saved: true, sdk });
                        self.key_error = None;
                    }
                    Err(message) => self.key_error = Some(message),
                }
                Task::none()
            }
            Message::KeyRemoved(result) => {
                match result {
                    Ok(()) => {
                        let sdk = self.keys.is_some_and(|keys| keys.sdk);
                        self.keys = Some(KeyState { saved: false, sdk });
                        self.key_error = None;
                    }
                    Err(message) => self.key_error = Some(message),
                }
                Task::none()
            }
            Message::ToggleSource(index) => {
                if !self.expanded.remove(&index) {
                    self.expanded.insert(index);
                }
                Task::none()
            }
            Message::SearchFinished { generation, result } => {
                self.apply_search(generation, result);
                Task::none()
            }
            Message::IndexFinished { generation, result } => {
                self.apply_index(generation, result);
                Task::none()
            }
            Message::AskFinished { generation, result } => {
                self.apply_answer(generation, result);
                Task::none()
            }
        }
    }

    /// Why Ask Claude cannot run right now, in plain words. `None` means it can.
    pub fn ask_block_reason(&self) -> Option<&'static str> {
        if self.work.is_some() {
            return Some(BUSY_TEXT);
        }
        match self.keys {
            None => Some(CHECKING_KEY_TEXT),
            Some(KeyState {
                saved: false,
                sdk: false,
            }) => Some(NO_KEY_TEXT),
            Some(_) => None,
        }
    }

    fn can_send(&self) -> bool {
        self.preview.is_some() && self.ask_block_reason().is_none()
    }

    fn index_is_current(&self) -> bool {
        self.knowledge.is_some()
            && self.indexed_folder.as_deref() == Some(self.strategy_folder.trim())
    }

    /// Starts a job and returns its cancel flag and generation. Any older
    /// job's result is dropped from now on.
    fn begin(&mut self, work: Work) -> (Arc<AtomicBool>, u64) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.generation = self.generation.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));
        self.work = Some(work);
        self.error = None;
        (cancel, self.generation)
    }

    fn finish_work(&mut self) {
        self.work = None;
        self.cancel = None;
        self.handle = None;
    }

    fn search(&mut self, purpose: Purpose, live: Live) -> Task<Message> {
        let text = self.question.trim().to_owned();
        if text.is_empty() {
            self.error = Some(EMPTY_QUESTION.to_owned());
            return Task::none();
        }
        if self.work.is_some() {
            return Task::none();
        }
        if !cfg!(test) {
            remember_folder(self.strategy_folder.trim());
        }
        self.preview = None;
        let folder = self.strategy_folder.trim().to_owned();
        let job = SearchJob {
            text,
            roots: knowledge_roots(&folder),
            existing: if self.index_is_current() {
                self.knowledge.clone()
            } else {
                None
            },
            folder,
            live,
        };
        let (cancel, generation) = self.begin(Work::Searching(purpose));
        let (task, handle) = Task::perform(run_search(job, cancel), move |result| {
            Message::SearchFinished { generation, result }
        })
        .abortable();
        self.handle = Some(handle.abort_on_drop());
        task
    }

    fn ask_pressed(&mut self, live: Live) -> Task<Message> {
        if self.work.is_some() {
            return Task::none();
        }
        let text = self.question.trim().to_owned();
        if text.is_empty() {
            self.error = Some(EMPTY_QUESTION.to_owned());
            return Task::none();
        }
        if let Some(reason) = self.ask_block_reason() {
            self.error = Some(reason.to_owned());
            return Task::none();
        }
        if text.chars().count() > MAX_QUESTION_CHARS {
            self.error = Some(format!(
                "The question is longer than {MAX_QUESTION_CHARS} characters."
            ));
            return Task::none();
        }
        // Same question and the index is current: show the documents from the
        // last search instead of searching again.
        if let Some(found) = self.found.as_ref()
            && found.text == text
            && self.index_is_current()
        {
            self.sources = source_rows(found);
            self.expanded.clear();
            self.preview = Some(found.clone());
            return Task::none();
        }
        self.search(Purpose::Preview, live)
    }

    fn send(&mut self) -> Task<Message> {
        if !self.can_send() {
            return Task::none();
        }
        let Some(question) = self.preview.take() else {
            return Task::none();
        };
        self.answer = None;
        let (_, generation) = self.begin(Work::Asking);
        let (task, handle) = Task::perform(ask_claude(question), move |result| {
            Message::AskFinished { generation, result }
        })
        .abortable();
        self.handle = Some(handle.abort_on_drop());
        task
    }

    fn cancel(&mut self) {
        let Some(work) = self.work else {
            return;
        };
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        // Dropping the handle aborts the async part. A blocking part stops at
        // its next check of the flag, and the bumped generation drops its result.
        self.handle = None;
        self.generation = self.generation.wrapping_add(1);
        self.work = None;
        self.error = Some(match work {
            Work::Asking => "Stopped here. The answer will not be shown. Claude may already have received the question.".to_owned(),
            Work::Searching(_) | Work::Indexing => "Stopped. Nothing was kept.".to_owned(),
        });
    }

    fn rebuild_index(&mut self) -> Task<Message> {
        if self.work.is_some() {
            return Task::none();
        }
        let folder = self.strategy_folder.trim().to_owned();
        if !cfg!(test) {
            remember_folder(&folder);
        }
        self.index_error = None;
        let roots = knowledge_roots(&folder);
        let (cancel, generation) = self.begin(Work::Indexing);
        let (task, handle) = Task::perform(run_index(roots, folder, cancel), move |result| {
            Message::IndexFinished { generation, result }
        })
        .abortable();
        self.handle = Some(handle.abort_on_drop());
        task
    }

    fn apply_search(&mut self, generation: u64, result: Result<Search, String>) {
        let Some(Work::Searching(purpose)) = self.work else {
            return;
        };
        if generation != self.generation {
            return;
        }
        self.finish_work();
        let search = match result {
            Ok(search) => search,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };
        // The index is kept even if the question changed meanwhile, since it
        // was built from the folders, not from the question.
        if let Some(indexed) = search.index {
            self.knowledge = Some(indexed.knowledge);
            self.indexed_folder = Some(indexed.folder);
            self.index_error = None;
        }
        self.notes = search.notes;
        if self.question.trim() != search.question.text {
            self.error = Some(
                "The question changed while searching, so these results were dropped. Search again."
                    .to_owned(),
            );
            return;
        }
        self.sources = source_rows(&search.question);
        self.expanded.clear();
        if purpose == Purpose::Preview {
            self.preview = Some(search.question.clone());
        }
        self.found = Some(search.question);
    }

    fn apply_index(&mut self, generation: u64, result: Result<Indexed, String>) {
        if generation != self.generation || self.work != Some(Work::Indexing) {
            return;
        }
        self.finish_work();
        match result {
            Ok(indexed) => {
                self.knowledge = Some(indexed.knowledge);
                self.indexed_folder = Some(indexed.folder);
                self.index_error = None;
            }
            Err(message) => self.index_error = Some(message),
        }
    }

    fn apply_answer(&mut self, generation: u64, result: Result<Answer, String>) {
        if generation != self.generation || self.work != Some(Work::Asking) {
            return;
        }
        self.finish_work();
        match result {
            Ok(answer) => self.answer = Some(answer),
            Err(message) => self.error = Some(message),
        }
    }

    fn save_key(&mut self) -> Task<Message> {
        let key = std::mem::take(&mut self.key_input.0);
        if key.trim().is_empty() {
            self.key_error = Some("Paste your Claude API key first.".to_owned());
            return Task::none();
        }
        if cfg!(test) {
            return Task::none();
        }
        self.key_error = None;
        Task::perform(save_key_blocking(key), Message::KeySaved)
    }

    fn remove_key(&mut self) -> Task<Message> {
        if cfg!(test) {
            return Task::none();
        }
        self.key_error = None;
        Task::perform(remove_key_blocking(), Message::KeyRemoved)
    }

    fn work_text(&self) -> Option<&'static str> {
        match self.work? {
            Work::Searching(Purpose::Find) => Some("Searching your files..."),
            Work::Searching(Purpose::Preview) => Some("Finding the documents for your question..."),
            Work::Indexing => Some("Reading your report, strategy and note folders..."),
            Work::Asking => Some("Asking Claude..."),
        }
    }

    fn index_summary(&self) -> String {
        match (&self.knowledge, self.index_is_current()) {
            (None, _) => "Not built yet. It is built the first time you search.".to_owned(),
            (Some(_), false) => "The index is out of date. Press Rebuild index.".to_owned(),
            (Some(knowledge), true) => {
                let summary = knowledge.summary();
                format!(
                    "Index: {} files, {} passages, {} skipped.",
                    summary.files,
                    summary.passages,
                    summary.skipped.len()
                )
            }
        }
    }

    fn key_status(&self) -> &'static str {
        match self.keys {
            None => "Checking for a saved key...",
            Some(KeyState { saved: true, .. }) => "A Claude API key is saved on this computer.",
            Some(KeyState {
                saved: false,
                sdk: true,
            }) => {
                "Claude will use the key from your environment (ANTHROPIC_API_KEY or ant auth login)."
            }
            Some(KeyState {
                saved: false,
                sdk: false,
            }) => "No Claude API key is set. Find sources still works without one.",
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let working = self.work.is_some();
        let question_empty = self.question.trim().is_empty();

        let question_input =
            text_input("Ask about your research, journal or chart", &self.question)
                .on_input(Message::QuestionChanged)
                .on_submit(if self.preview.is_some() {
                    Message::SendPressed
                } else {
                    Message::AskPressed
                })
                .size(text_size::SMALL)
                .width(Length::Fill);

        let find_button = button(text("Find sources").size(text_size::SMALL))
            .on_press_maybe((!working && !question_empty).then_some(Message::FindSources));
        let ask_button = match self.preview.as_ref() {
            Some(question) => button(
                text(format!(
                    "Send {} documents to Claude",
                    question.documents().len()
                ))
                .size(text_size::SMALL),
            )
            .on_press_maybe(self.can_send().then_some(Message::SendPressed)),
            None => button(text("Ask Claude").size(text_size::SMALL)).on_press_maybe(
                (!working && !question_empty && self.ask_block_reason().is_none())
                    .then_some(Message::AskPressed),
            ),
        };
        let cancel_button = button(text("Cancel").size(text_size::SMALL))
            .on_press_maybe(working.then_some(Message::CancelPressed));
        let actions = row![find_button, ask_button, cancel_button].spacing(8);

        let mut body = column![question_input, actions, small(SEND_NOTE)]
            .spacing(6)
            .width(Length::Fill);

        if let Some(work) = self.work_text() {
            body = body.push(small(work));
        } else if let Some(error) = &self.error {
            body = body.push(danger(error.clone()));
        } else if let Some(reason) = self.ask_block_reason() {
            body = body.push(small(reason));
        }
        for note in &self.notes {
            body = body.push(small(note.clone()));
        }

        if let Some(question) = &self.preview {
            let chars: usize = source_rows(question)
                .iter()
                .map(|row| row.text.chars().count())
                .sum();
            body = body.push(label("Ready to send"));
            body = body.push(small(format!(
                "These {} documents, {chars} characters in all, go to Anthropic with your question. The list is below.",
                question.documents().len()
            )));
        }

        if let Some(answer) = &self.answer {
            body = body.push(label("Answer"));
            for part in &answer.parts {
                body = body.push(small(part.text.trim().to_owned()));
                if !part.sources.is_empty() {
                    let cites: String = part
                        .sources
                        .iter()
                        .map(|index| format!("[{}]", index + 1))
                        .collect();
                    body = body.push(label(&cites));
                }
            }
            body = body.push(label(&format!(
                "Model {} · {} input tokens · {} output tokens",
                answer.model, answer.input_tokens, answer.output_tokens
            )));
            if answer.cut_off {
                body = body.push(small(
                    "The answer was cut short. Ask a narrower question for the rest.",
                ));
            }
            if !answer.has_sources() {
                body = body.push(danger("This answer cites none of your sources."));
            }
        }

        if !self.sources.is_empty() {
            body = body.push(label("Sources"));
            for (index, source) in self.sources.iter().enumerate() {
                let expanded = self.expanded.contains(&index);
                body = body.push(small(format!("[{}] {}", index + 1, source.title)));
                body = body.push(label(&format!(
                    "{} · {} characters",
                    source.kind,
                    source.text.chars().count()
                )));
                let shown = if expanded {
                    source.text.clone()
                } else {
                    ellipsize(&source.text, SNIPPET_CHARS)
                };
                body = body.push(
                    container(text(shown).size(text_size::SMALL).wrapping(Wrapping::Word))
                        .width(Length::Fill),
                );
                body = body.push(
                    button(
                        text(if expanded {
                            "Hide full text"
                        } else {
                            "Show full text"
                        })
                        .size(text_size::SMALL),
                    )
                    .on_press(Message::ToggleSource(index)),
                );
            }
        } else if self.found.is_some() && !working {
            body = body.push(small(NO_SOURCES_TEXT));
        }

        body = body.push(
            button(
                text(if self.settings_open {
                    "Hide settings"
                } else {
                    "Settings"
                })
                .size(text_size::SMALL),
            )
            .on_press(Message::ToggleSettings),
        );
        if self.settings_open {
            body = body.push(self.settings_view(working));
        }

        body = body.push(label(ORDERS_TEXT));

        scrollable(body.padding([0, 14]))
            .width(Length::Fill)
            .height(Length::Fixed(BODY_HEIGHT))
            .into()
    }

    fn settings_view(&self, working: bool) -> Element<'_, Message> {
        let folder_input = text_input(
            "Optional: a folder with your strategy code and notes",
            &self.strategy_folder,
        )
        .on_input(Message::StrategyFolderChanged)
        .size(text_size::SMALL)
        .width(Length::Fill);

        let rebuild = button(text("Rebuild index").size(text_size::SMALL))
            .on_press_maybe((!working).then_some(Message::RebuildIndex));

        let key_input = text_input("Paste your Claude API key", self.key_input.as_str())
            .on_input(|value| Message::KeyChanged(SecretText(value)))
            .on_submit(Message::SaveKey)
            .secure(true)
            .size(text_size::SMALL)
            .width(Length::Fill);
        let save_key = button(text("Save key").size(text_size::SMALL))
            .on_press_maybe((!working).then_some(Message::SaveKey));
        let remove_key = button(text("Remove key").size(text_size::SMALL)).on_press_maybe(
            (!working && self.keys.is_some_and(|keys| keys.saved)).then_some(Message::RemoveKey),
        );

        let mut section = column![
            label("Strategy folder (optional)"),
            folder_input,
            small(self.index_summary()),
            rebuild,
            label("Claude API key"),
            small(self.key_status()),
            row![key_input, save_key].spacing(6),
            remove_key,
        ]
        .spacing(6)
        .width(Length::Fill);
        if let Some(error) = &self.index_error {
            section = section.push(danger(error.clone()));
        }
        if let Some(error) = &self.key_error {
            section = section.push(danger(error.clone()));
        }
        section.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::Ticker;
    use exchange::adapter::Exchange;
    use exchange::unit::{Price, Qty};

    fn test_instrument() -> InstrumentId {
        InstrumentId::from_ticker_info(exchange::TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ))
    }

    fn live_item(title: &str, text: &str) -> LiveContext {
        LiveContext {
            title: title.to_owned(),
            text: text.to_owned(),
        }
    }

    fn fixture_question(text: &str) -> Question {
        let knowledge = Knowledge::from_texts(vec![(
            SourceKind::Report,
            "BTC report".to_owned(),
            "# Result\nEmaTrendFollowing shows no edge on the holdout.\n".to_owned(),
        )]);
        Question {
            text: text.to_owned(),
            live: vec![live_item("Chart: BTCUSDT 1h, live data", "Close 100")],
            passages: knowledge
                .search("EmaTrendFollowing edge", SEARCH_LIMIT)
                .into_iter()
                .map(|hit| hit.passage)
                .collect(),
        }
    }

    fn panel_with_key() -> AssistantPanel {
        AssistantPanel {
            keys: Some(KeyState {
                saved: true,
                sdk: false,
            }),
            ..Default::default()
        }
    }

    fn search_result(question: Question) -> Result<Search, String> {
        Ok(Search {
            question,
            index: None,
            notes: Vec::new(),
        })
    }

    #[test]
    fn stale_search_result_is_ignored() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        let _ = panel.update(Message::FindSources, Live::default());
        let first = panel.generation;
        let _ = panel.update(Message::CancelPressed, Live::default());
        let _ = panel.update(Message::FindSources, Live::default());
        assert!(matches!(panel.work, Some(Work::Searching(Purpose::Find))));

        let _ = panel.update(
            Message::SearchFinished {
                generation: first,
                result: search_result(fixture_question("edge")),
            },
            Live::default(),
        );
        assert!(
            panel.work.is_some(),
            "old result must not finish the new search"
        );
        assert!(panel.sources.is_empty());

        let current = panel.generation;
        let _ = panel.update(
            Message::SearchFinished {
                generation: current,
                result: search_result(fixture_question("edge")),
            },
            Live::default(),
        );
        assert!(panel.work.is_none());
        assert!(!panel.sources.is_empty());
    }

    #[test]
    fn stale_answer_is_ignored() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        let _ = panel.update(Message::FindSources, Live::default());
        let _ = panel.update(
            Message::AskFinished {
                generation: 0,
                result: Err("late".to_owned()),
            },
            Live::default(),
        );
        assert!(panel.work.is_some());
        assert!(panel.error.is_none());
    }

    #[test]
    fn ask_without_key_is_disabled_with_a_reason() {
        let mut panel = AssistantPanel {
            keys: Some(KeyState::default()),
            question: "Is there an edge?".to_owned(),
            ..Default::default()
        };
        assert_eq!(panel.ask_block_reason(), Some(NO_KEY_TEXT));
        let _ = panel.update(Message::AskPressed, Live::default());
        assert!(panel.preview.is_none());
        assert!(panel.work.is_none());
        assert_eq!(panel.error.as_deref(), Some(NO_KEY_TEXT));
    }

    #[test]
    fn editing_the_question_after_preview_needs_a_new_preview() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        let _ = panel.update(Message::AskPressed, Live::default());
        let generation = panel.generation;
        let _ = panel.update(
            Message::SearchFinished {
                generation,
                result: search_result(fixture_question("edge")),
            },
            Live::default(),
        );
        assert!(panel.can_send(), "preview is ready to send");

        let _ = panel.update(
            Message::QuestionChanged("edge, again".to_owned()),
            Live::default(),
        );
        assert!(panel.preview.is_none());
        let _ = panel.update(Message::SendPressed, Live::default());
        assert!(
            panel.work.is_none(),
            "nothing is sent without a fresh preview"
        );
    }

    #[test]
    fn a_sent_preview_does_not_carry_over() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        panel.preview = Some(fixture_question("edge"));
        let _ = panel.update(Message::SendPressed, Live::default());
        assert!(matches!(panel.work, Some(Work::Asking)));
        assert!(panel.preview.is_none());
        // A second send without a new preview does nothing.
        panel.finish_work();
        let _ = panel.update(Message::SendPressed, Live::default());
        assert!(panel.work.is_none());
    }

    #[test]
    fn a_question_matching_the_last_search_reuses_its_documents() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        panel.knowledge = Some(Arc::new(Knowledge::from_texts(Vec::new())));
        panel.indexed_folder = Some(String::new());
        panel.found = Some(fixture_question("edge"));
        let _ = panel.update(Message::AskPressed, Live::default());
        assert!(panel.work.is_none(), "no new search for the same question");
        assert_eq!(panel.preview, panel.found);
    }

    #[test]
    fn key_is_never_in_debug_output() {
        let secret = "sk-ant-fake-0000";
        let message = Message::KeyChanged(SecretText(secret.to_owned()));
        assert!(!format!("{message:?}").contains(secret));
        assert!(!format!("{:?}", SecretText(secret.to_owned())).contains(secret));
        assert_eq!(
            format!("{:?}", SecretText(secret.to_owned())),
            "SecretText(<redacted>)"
        );
    }

    #[test]
    fn source_rows_match_the_documents_sent() {
        let question = fixture_question("edge");
        let rows = source_rows(&question);
        let documents = question.documents();
        assert_eq!(rows.len(), documents.len());
        for (row, (title, text)) in rows.iter().zip(&documents) {
            assert_eq!(&row.title, title);
            assert_eq!(row.text, *text);
        }
    }

    #[test]
    fn long_research_reports_are_cut_on_a_line_with_a_note() {
        let text = "line one\nline two\nline three\n";
        assert_eq!(cut_on_lines(text, 100), text);
        let cut = cut_on_lines(text, 20);
        assert!(cut.starts_with("line one\nline two\n"));
        assert!(!cut.contains("line three\n"));
        assert!(cut.contains("was cut here at 20 characters"));
    }

    #[test]
    fn native_delta_needs_native_volume() {
        assert_eq!(native_buy_sell(Volume::TotalOnly(Qty::ZERO)), None);
        assert_eq!(
            native_buy_sell(Volume::BuySell(Qty::from_f64(3.0), Qty::from_f64(1.0))),
            Some((3.0, 1.0))
        );
    }

    fn bar(index: i64, close: f64, native: Option<(f64, f64)>) -> ChartBar {
        ChartBar {
            time: UnixMs::new(1_700_000_000_000 + index as u64 * 3_600_000),
            open: close - 0.5,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 10.0,
            native,
        }
    }

    fn chart_info() -> ChartInfo {
        ChartInfo {
            ticker: "BTCUSDT".to_owned(),
            timeframe: "1h".to_owned(),
            source: "DEMO data (generated, not real prices)",
        }
    }

    #[test]
    fn chart_text_reports_changes_and_a_missing_delta() {
        let bars: Vec<ChartBar> = (0..30).map(|i| bar(i, 100.0 + i as f64, None)).collect();
        let context = chart_context(&chart_info(), &bars).expect("context");
        assert_eq!(
            context.title,
            "Chart: BTCUSDT 1h, DEMO data (generated, not real prices)"
        );
        assert!(
            context
                .text
                .contains("Last closed bar OHLCV: open 128.5, high 130, low 128, close 129")
        );
        // The close 24 bars before close 129 is close 105: +22.86%.
        assert!(
            context
                .text
                .contains("Change over the last 24 bars: +22.86%")
        );
        assert!(
            context
                .text
                .contains("Change over the last 100 bars: not enough closed bars")
        );
        assert!(
            context
                .text
                .contains("Delta of the last closed bar: not available")
        );
        assert!(
            context
                .text
                .lines()
                .last()
                .is_some_and(|line| line.ends_with(" n/a"))
        );
    }

    #[test]
    fn chart_text_shows_native_delta_when_the_feed_reports_it() {
        let mut bars: Vec<ChartBar> = (0..3).map(|i| bar(i, 100.0, None)).collect();
        bars.push(bar(3, 101.0, Some((7.0, 2.5))));
        let context = chart_context(&chart_info(), &bars).expect("context");
        assert!(
            context
                .text
                .contains("buy minus sell, from the feed's own volume): +4.5")
        );
        assert!(
            context
                .text
                .lines()
                .last()
                .is_some_and(|line| line.ends_with(" +4.5"))
        );
    }

    #[test]
    fn chart_text_needs_closed_bars() {
        assert_eq!(chart_context(&chart_info(), &[]), None);
    }

    #[test]
    fn similar_input_waits_for_enough_bars() {
        let bars: Vec<ChartBar> = (0..499).map(|i| bar(i, 100.0, None)).collect();
        let instrument = test_instrument();
        assert!(
            similar_input("BTCUSDT 1h".to_owned(), instrument, Timeframe::H1, &bars)
                .expect("ok")
                .is_none()
        );
    }

    fn episode(index: u64, net: i64, setup: Option<&str>, hour: u64) -> TradeEpisode {
        let instrument = test_instrument();
        TradeEpisode {
            instrument,
            side: PaperPositionSide::Long,
            open_ledger_index: index,
            open_time: UnixMs::new(1_700_000_000_000 + hour * 3_600_000),
            close_time: Some(UnixMs::new(1_700_000_600_000 + hour * 3_600_000)),
            entry_qty: Qty::from_f64(2.0),
            avg_entry_price: Price::from_f64(100.0),
            avg_exit_price: Some(Price::from_f64(101.0)),
            gross_pnl_cents: net,
            fees_cents: 0,
            net_pnl_cents: net,
            fill_count: 2,
            setup: setup.map(str::to_owned),
            ambiguity_flags: Vec::new(),
        }
    }

    #[test]
    fn journal_text_lists_closed_trades_with_reasons_and_tags() {
        let episodes = vec![
            episode(1, 500, Some("breakout"), 1),
            episode(2, -200, None, 2),
        ];
        let mut annotations = JournalAnnotations::default();
        annotations.set_entry_reason(2, "Chased the move");
        annotations.add_mistake_tag(2, "chased");
        let context =
            journal_context(episodes, &annotations, &BTreeMap::new(), -200).expect("journal");
        assert_eq!(context.title, "PAPER journal (simulated, no broker)");
        assert!(
            context
                .text
                .contains("Closed trades: 2. Wins: 1. Losses: 1. Win rate: 50.0%.")
        );
        assert!(context.text.contains("Net P&L after fees: $3.00."));
        assert!(context.text.contains("Max drawdown: -$2.00."));
        assert!(context.text.contains("breakout: 1 trades"));
        assert!(context.text.contains("untagged: 1 trades"));
        assert!(context.text.contains(
            "mistakes chased | entry reason: Chased the move | exit reason: none written"
        ));
        assert!(
            context
                .text
                .contains("mistakes none | entry reason: none written")
        );
    }

    #[test]
    fn journal_text_is_omitted_without_closed_trades() {
        let mut open_only = episode(3, 0, None, 1);
        open_only.close_time = None;
        open_only.avg_exit_price = None;
        assert_eq!(
            journal_context(
                vec![open_only],
                &JournalAnnotations::default(),
                &BTreeMap::new(),
                0
            ),
            None
        );
        assert_eq!(
            journal_context(
                Vec::new(),
                &JournalAnnotations::default(),
                &BTreeMap::new(),
                0
            ),
            None
        );
    }

    #[test]
    fn assistant_is_the_ninth_drawer() {
        use super::super::{Dashboard, DrawerKind};
        assert_eq!(DrawerKind::ALL.len(), 9);
        let mut dash = Dashboard::orderflow();
        let surface = dash
            .drawer_surfaces()
            .into_iter()
            .find(|surface| surface.kind == DrawerKind::Assistant)
            .expect("assistant surface");
        assert_eq!(surface.title, "Assistant");
        assert_eq!(dash.drawer_surfaces().len(), 9);
        dash.toggle_drawer(DrawerKind::Assistant);
        assert_eq!(dash.drawer_open_kind(), Some(DrawerKind::Assistant));
    }

    #[test]
    fn panel_view_builds_in_each_state() {
        let mut panel = AssistantPanel::default();
        let _ = panel.view();
        panel.keys = Some(KeyState {
            saved: true,
            sdk: false,
        });
        panel.question = "edge".to_owned();
        panel.settings_open = true;
        let _ = panel.view();
        panel.preview = Some(fixture_question("edge"));
        let _ = panel.view();
        panel.answer = Some(Answer {
            parts: vec![data::assistant::claude::AnswerPart {
                text: "No edge.".to_owned(),
                sources: vec![0],
            }],
            model: "m".to_owned(),
            input_tokens: 1,
            output_tokens: 2,
            cut_off: true,
        });
        panel.sources = source_rows(&fixture_question("edge"));
        let _ = panel.view();
    }
}
