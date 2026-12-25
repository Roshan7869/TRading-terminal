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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use data::assistant::claude::{self, Answer, LiveContext, MAX_QUESTION_CHARS, Question};
use data::assistant::knowledge::{self, Knowledge, Passage, SourceKind};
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
const SHORT_SECTION_LINES: usize = 12;
/// Report sections the verdict depends on. They stay when the report is cut.
const KEEP_SECTIONS: [&str; 8] = [
    "## Data",
    "## Costs and sizing",
    "## Holdout",
    "## Picked strategy",
    "## Combination",
    "## Factor analysis",
    "## Parameter stability",
    "## Notes and warnings",
];
/// Long per-strategy sections. They are shortened first when the report is cut.
const SHORTEN_SECTIONS: [&str; 2] = ["## Python strategies", "## Results"];
const FOLDER_MISSING_TEXT: &str =
    "The strategy folder does not exist. Check the path under Settings.";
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
    /// Text the app writes about the chart and the paper journal.
    pub items: Vec<LiveContext>,
    /// Bars of the focused chart, when there are enough of them to compare.
    pub similar: Option<SimilarInput>,
    /// The latest finished research run. It is turned into text off the UI thread.
    pub research: Option<Arc<LabRun>>,
    /// When the app collected the items above.
    pub collected_at: Option<UnixMs>,
    /// Things the app could not add, shown under the search.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SimilarInput {
    /// Chart name used in the similarity text, for example "BTCUSDT 1h".
    pub label: String,
    /// Where the bars come from, with the same wording as the chart text.
    pub source: &'static str,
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
    collected_at: Option<UnixMs>,
}

#[derive(Debug, Clone)]
pub struct Indexed {
    knowledge: Arc<Knowledge>,
    folder: String,
    /// The files the index was built from, to tell when they changed.
    stamp: knowledge::Stamp,
}

/// An answer, with the question and source list it was made from. Its
/// citation numbers refer to `sources`, whatever the panel shows now.
#[derive(Debug, Clone)]
struct ShownAnswer {
    question: String,
    sources: Vec<SourceRow>,
    answer: Answer,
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
    KeysLoaded((KeyState, Option<String>)),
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
    folder_error: Option<String>,
    settings_open: bool,
    key_input: SecretText,
    keys: Option<KeyState>,
    key_error: Option<String>,
    /// The index and the strategy folder it was built from.
    index: Option<Indexed>,
    index_error: Option<String>,
    generation: u64,
    work: Option<Work>,
    cancel: Option<Arc<AtomicBool>>,
    handle: Option<Handle>,
    /// The question and documents of the last finished search.
    found: Option<Question>,
    /// Documents waiting for the second press. Cleared by any edit and by sending.
    preview: Option<Question>,
    /// When the live app data in the preview was collected.
    preview_at: Option<UnixMs>,
    /// The question that was sent and whose answer has not come back yet.
    asking: Option<Question>,
    sources: Vec<SourceRow>,
    expanded: BTreeSet<usize>,
    notes: Vec<String>,
    answer: Option<ShownAnswer>,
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
/// `bars` must be closed bars only, oldest first. A gap between consecutive
/// bars makes the stretches on either side incomparable, so only the bars
/// after the last gap are used. A gap that leaves too few bars is an error,
/// so the panel can say why the check was skipped.
pub fn similar_input(
    label: String,
    source: &'static str,
    instrument: InstrumentId,
    timeframe: Timeframe,
    bars: &[ChartBar],
) -> Result<Option<SimilarInput>, String> {
    let step = timeframe.to_milliseconds();
    let after_gap = bars
        .windows(2)
        .rposition(|pair| pair[1].time.as_u64().saturating_sub(pair[0].time.as_u64()) > step)
        .map_or(0, |index| index + 1);
    let bars = &bars[after_gap..];
    if bars.len() < SIMILAR_MIN_BARS {
        if after_gap > 0 {
            return Err(format!(
                "the saved bars have a gap, and only {} bars come after the last one, {SIMILAR_MIN_BARS} are needed",
                bars.len()
            ));
        }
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
        source,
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
            "Net P&L after fees and funding: {}. Expectancy per trade: {}.",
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

/// Text for the latest finished research run. Cut with [`fit_research`].
pub fn research_context(run: &LabRun) -> LiveContext {
    LiveContext {
        title: format!("Latest research run: {} {}", run.pair, run.timeframe),
        text: fit_research(&workbench::render_markdown(run), RESEARCH_CHARS),
    }
}

/// Keeps the research text within `max_chars`. The top of the report and the
/// verdict sections stay whole. Long per-strategy sections are shortened first,
/// then the other sections are left out with a note that names them.
pub fn fit_research(markdown: &str, max_chars: usize) -> String {
    if markdown.chars().count() <= max_chars {
        return markdown.to_owned();
    }
    let sections = report_sections(markdown);
    let is_shortened = |section: &ReportSection| {
        section.heading.is_some_and(|heading| {
            SHORTEN_SECTIONS
                .iter()
                .any(|name| heading.starts_with(name))
        })
    };
    let is_kept = |section: &ReportSection| {
        section
            .heading
            .is_none_or(|heading| KEEP_SECTIONS.iter().any(|name| heading.starts_with(name)))
    };

    let shortened: String = sections
        .iter()
        .map(|section| {
            if is_shortened(section) {
                section.shortened()
            } else {
                section.full()
            }
        })
        .collect();
    if shortened.chars().count() <= max_chars {
        return shortened;
    }

    let mut kept = String::new();
    let mut left_out = Vec::new();
    for section in &sections {
        if is_kept(section) {
            kept.push_str(&section.full());
        } else if is_shortened(section) {
            kept.push_str(&section.shortened());
        } else {
            left_out.push(
                section
                    .heading
                    .unwrap_or_default()
                    .trim_start_matches("## "),
            );
        }
    }
    if !left_out.is_empty() {
        kept.push_str(&format!(
            "\n[Sections left out to fit {max_chars} characters: {}.]\n",
            left_out.join(", ")
        ));
    }
    if kept.chars().count() <= max_chars {
        return kept;
    }
    // Last resort. The reserve leaves room for the note that cut_on_lines adds.
    cut_on_lines(&kept, max_chars.saturating_sub(200))
}

struct ReportSection<'a> {
    /// The `## ` line. `None` for the text before the first section.
    heading: Option<&'a str>,
    lines: Vec<&'a str>,
}

impl ReportSection<'_> {
    fn full(&self) -> String {
        self.lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn shortened(&self) -> String {
        let shown = self.lines.len().min(SHORT_SECTION_LINES);
        let mut out: String = self.lines[..shown]
            .iter()
            .map(|line| format!("{line}\n"))
            .collect();
        let hidden = self.lines.len() - shown;
        if hidden > 0 {
            out.push_str(&format!(
                "[{hidden} more lines of this section are not included.]\n"
            ));
        }
        out
    }
}

fn report_sections(markdown: &str) -> Vec<ReportSection<'_>> {
    let mut sections = vec![ReportSection {
        heading: None,
        lines: Vec::new(),
    }];
    for line in markdown.lines() {
        if line.starts_with("## ") {
            sections.push(ReportSection {
                heading: Some(line),
                lines: Vec::new(),
            });
        }
        if let Some(section) = sections.last_mut() {
            section.lines.push(line);
        }
    }
    sections
}

/// Text for the similarity check. The data layer returns one summary string
/// and no separate warning list, so the caveats are written here.
pub fn similar_context(
    label: &str,
    source: &str,
    spec: SimilarSpec,
    report: &SimilarReport,
) -> LiveContext {
    let place = format!("{label}, {source}");
    let mut lines = vec![
        format!(
            "Similar past setups on {place}: the last closed {}-bar stretch compared with past stretches of the same length, and what the next {} bars did after each.",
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
        title: format!("Similar past setups on {place}"),
        text: lines.join("\n"),
    }
}

/// The knowledge roots: the reports folder research writes to, and the
/// optional strategy folder.
fn knowledge_roots(strategy_folder: &str) -> Vec<(PathBuf, SourceKind)> {
    let mut roots = vec![(data::data_path(Some(REPORT_DIR)), SourceKind::Report)];
    if !strategy_folder.is_empty() {
        let home = std::env::home_dir();
        roots.push((
            expand_home(strategy_folder, home.as_deref()),
            SourceKind::Strategy,
        ));
    }
    roots
}

/// A leading `~/` means the home folder. Other paths are used as typed.
fn expand_home(folder: &str, home: Option<&Path>) -> PathBuf {
    match (folder.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(folder),
    }
}

/// True when a strategy folder was typed but does not exist.
fn folder_missing(folder: &str) -> bool {
    let folder = folder.trim();
    let home = std::env::home_dir();
    !folder.is_empty() && !expand_home(folder, home.as_deref()).exists()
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

fn stamp_blocking(
    roots: &[(PathBuf, SourceKind)],
    cancel: &AtomicBool,
) -> Result<knowledge::Stamp, String> {
    knowledge::stamp(roots, || cancel.load(Ordering::Acquire)).map_err(index_error_text)
}

fn build_index_blocking(
    roots: &[(PathBuf, SourceKind)],
    folder: String,
    stamp: knowledge::Stamp,
    cancel: &AtomicBool,
) -> Result<Indexed, String> {
    let knowledge = Knowledge::build(roots, || cancel.load(Ordering::Acquire))
        .map(Arc::new)
        .map_err(index_error_text)?;
    Ok(Indexed {
        knowledge,
        folder,
        stamp,
    })
}

struct SearchJob {
    text: String,
    folder: String,
    roots: Vec<(PathBuf, SourceKind)>,
    existing: Option<Indexed>,
    live: Live,
}

fn search_blocking(job: SearchJob, cancel: &AtomicBool) -> Result<Search, String> {
    // The stamp comes from a walk of the files, not their contents. If it
    // changed, the index is rebuilt, so edited or deleted files are not used.
    let stamp = stamp_blocking(&job.roots, cancel)?;
    let (knowledge, index) = match job.existing {
        Some(existing) if existing.stamp == stamp => (existing.knowledge, None),
        _ => {
            let indexed = build_index_blocking(&job.roots, job.folder, stamp, cancel)?;
            (Arc::clone(&indexed.knowledge), Some(indexed))
        }
    };
    let passages: Vec<Passage> = knowledge
        .search(&job.text, SEARCH_LIMIT)
        .into_iter()
        .map(|hit| hit.passage)
        .collect();

    let collected_at = job.live.collected_at;
    let mut live = job.live.items;
    let mut notes = job.live.notes;
    if let Some(run) = job.live.research {
        live.push(research_context(&run));
    }
    if let Some(input) = job.live.similar
        && let Some(end) = input.dataset.bars.len().checked_sub(1)
    {
        let spec = SimilarSpec::default();
        match similar::find_similar(&input.dataset, end, spec, RUN_SEED, || {
            cancel.load(Ordering::Acquire)
        }) {
            Ok(report) => live.push(similar_context(&input.label, input.source, spec, &report)),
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
        collected_at,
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
    tokio::task::spawn_blocking(move || {
        let stamp = stamp_blocking(&roots, &cancel)?;
        build_index_blocking(&roots, folder, stamp, &cancel)
    })
    .await
    .map_err(|_| "Indexing stopped unexpectedly. Try again.".to_owned())?
}

async fn ask_claude(question: Question) -> Result<Answer, String> {
    let saved = tokio::task::spawn_blocking(claude::load_key)
        .await
        .map_err(|_| "Reading the saved key stopped unexpectedly. Try again.".to_owned())?;
    // An unreadable keychain is shown in the panel when it opens; the key from
    // the environment still works then.
    let client = claude::client(saved.unwrap_or_default()).map_err(|error| error.to_string())?;
    claude::ask(&client, &question)
        .await
        .map_err(|error| error.to_string())
}

async fn load_keys() -> (KeyState, Option<String>) {
    tokio::task::spawn_blocking(|| {
        let saved = claude::load_key();
        let keys = KeyState {
            saved: matches!(saved, Ok(Some(_))),
            sdk: claude::client(None).is_ok(),
        };
        (keys, saved.err())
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

/// The error to show under the strategy folder field, if the folder is missing.
fn folder_error_for(folder: &str) -> Option<String> {
    folder_missing(folder).then(|| FOLDER_MISSING_TEXT.to_owned())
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
        self.folder_error = folder_error_for(&self.strategy_folder);
        Task::perform(load_keys(), Message::KeysLoaded)
    }

    pub fn update(&mut self, message: Message, live: Live) -> Task<Message> {
        match message {
            Message::QuestionChanged(value) => {
                self.question = value;
                self.clear_preview();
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
                self.folder_error = folder_error_for(&value);
                self.strategy_folder = value;
                // Found documents and the preview came from the old folder.
                self.found = None;
                self.clear_preview();
                self.sources.clear();
                self.expanded.clear();
                Task::none()
            }
            Message::KeyChanged(value) => {
                self.key_input = value;
                Task::none()
            }
            Message::SaveKey => self.save_key(),
            Message::RemoveKey => self.remove_key(),
            Message::KeysLoaded((state, problem)) => {
                self.keys = Some(state);
                self.key_error = problem;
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

    /// What Enter does in the question field. Once a preview is shown, Enter
    /// does nothing, so only the Send button sends.
    fn submit_message(&self) -> Option<Message> {
        match self.preview {
            Some(_) => None,
            None => Some(Message::AskPressed),
        }
    }

    fn clear_preview(&mut self) {
        self.preview = None;
        self.preview_at = None;
    }

    fn index_is_current(&self) -> bool {
        self.index
            .as_ref()
            .is_some_and(|index| index.folder == self.strategy_folder.trim())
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
        let folder = self.strategy_folder.trim().to_owned();
        if let Some(error) = folder_error_for(&folder) {
            self.folder_error = Some(error.clone());
            self.error = Some(error);
            return Task::none();
        }
        if !cfg!(test) {
            remember_folder(&folder);
        }
        self.clear_preview();
        let job = SearchJob {
            text,
            roots: knowledge_roots(&folder),
            existing: if self.index_is_current() {
                self.index.clone()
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
        // Always a fresh search with the live data passed in now, so the
        // preview shows exactly the documents that Send will send.
        self.search(Purpose::Preview, live)
    }

    fn send(&mut self) -> Task<Message> {
        if !self.can_send() {
            return Task::none();
        }
        let Some(question) = self.preview.take() else {
            return Task::none();
        };
        self.preview_at = None;
        self.answer = None;
        self.asking = Some(question.clone());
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
        self.asking = None;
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
        if let Some(error) = folder_error_for(&folder) {
            self.folder_error = Some(error.clone());
            self.error = Some(error);
            return Task::none();
        }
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
        // was built from the folders, not from the question. A rebuilt index
        // makes the earlier documents out of date.
        if let Some(indexed) = search.index {
            self.index = Some(indexed);
            self.index_error = None;
            self.found = None;
            self.clear_preview();
            self.sources.clear();
            self.expanded.clear();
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
            self.preview_at = search.collected_at;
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
                self.index = Some(indexed);
                self.index_error = None;
                // Documents from the old index may be gone or changed.
                self.found = None;
                self.clear_preview();
                self.sources.clear();
                self.expanded.clear();
            }
            Err(message) => self.index_error = Some(message),
        }
    }

    fn apply_answer(&mut self, generation: u64, result: Result<Answer, String>) {
        if generation != self.generation || self.work != Some(Work::Asking) {
            return;
        }
        self.finish_work();
        let asked = self.asking.take();
        match result {
            Ok(answer) => {
                if let Some(question) = asked {
                    self.answer = Some(ShownAnswer {
                        question: question.text.clone(),
                        sources: source_rows(&question),
                        answer,
                    });
                }
            }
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
        match (&self.index, self.index_is_current()) {
            (None, _) => "Not built yet. It is built the first time you search.".to_owned(),
            (Some(_), false) => "The index is out of date. Press Rebuild index.".to_owned(),
            (Some(index), true) => {
                let summary = index.knowledge.summary();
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
                .on_submit_maybe(self.submit_message())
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
            if let Some(at) = self.preview_at {
                body = body.push(small(format!(
                    "The live app data in this list was collected at {}.",
                    utc_time(at)
                )));
            }
        }

        if let Some(shown) = &self.answer {
            body = body.push(small(format!("Question: {}", shown.question)));
            let answer = &shown.answer;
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
            if !shown.sources.is_empty() {
                body = body.push(label("Sources for this answer"));
                for (index, source) in shown.sources.iter().enumerate() {
                    body = body.push(small(format!("[{}] {}", index + 1, source.title)));
                    body = body.push(label(&format!(
                        "{} · {} characters",
                        source.kind,
                        source.text.chars().count()
                    )));
                }
            }
        }

        if !self.sources.is_empty() {
            body = body.push(label("Sources found by the last search"));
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

        let mut section = column![label("Strategy folder (optional)"), folder_input]
            .spacing(6)
            .width(Length::Fill);
        if let Some(error) = &self.folder_error {
            section = section.push(danger(error.clone()));
        }
        section = section
            .push(small(self.index_summary()))
            .push(rebuild)
            .push(label("Claude API key"))
            .push(small(self.key_status()))
            .push(row![key_input, save_key].spacing(6))
            .push(remove_key);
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
            collected_at: None,
        })
    }

    fn empty_index() -> Indexed {
        Indexed {
            knowledge: Arc::new(Knowledge::from_texts(Vec::new())),
            folder: String::new(),
            stamp: knowledge::Stamp {
                files: 0,
                newest: None,
            },
        }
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
    fn ask_always_searches_again_so_the_preview_is_fresh() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        panel.index = Some(empty_index());
        panel.found = Some(fixture_question("edge"));
        panel.preview = Some(fixture_question("edge"));
        let _ = panel.update(Message::AskPressed, Live::default());
        assert!(
            matches!(panel.work, Some(Work::Searching(Purpose::Preview))),
            "Ask Claude runs a new search even when the question is the same"
        );
        assert!(panel.preview.is_none(), "the old preview is gone");

        let mut fresh = fixture_question("edge");
        fresh.live = vec![live_item("Chart: BTCUSDT 1h, live data", "Close 200")];
        let generation = panel.generation;
        let collected = UnixMs::new(1_700_000_000_000);
        let _ = panel.update(
            Message::SearchFinished {
                generation,
                result: Ok(Search {
                    question: fresh,
                    index: None,
                    notes: Vec::new(),
                    collected_at: Some(collected),
                }),
            },
            Live::default(),
        );
        let preview = panel.preview.clone().expect("preview");
        assert_eq!(preview.live[0].text, "Close 200");
        assert_eq!(panel.preview_at, Some(collected));
    }

    #[test]
    fn send_sends_exactly_the_previewed_question() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        panel.preview = Some(fixture_question("edge"));
        let previewed = panel.preview.clone();
        let _ = panel.update(Message::SendPressed, Live::default());
        assert_eq!(panel.asking, previewed);
        assert!(panel.preview.is_none());
    }

    #[test]
    fn enter_in_the_question_never_sends_a_previewed_question() {
        let mut panel = panel_with_key();
        assert!(matches!(panel.submit_message(), Some(Message::AskPressed)));
        panel.preview = Some(fixture_question("edge"));
        assert!(
            panel.submit_message().is_none(),
            "only the Send button sends"
        );
    }

    #[test]
    fn an_answer_keeps_its_own_question_and_sources() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        panel.preview = Some(fixture_question("edge"));
        let asked = fixture_question("edge");
        let _ = panel.update(Message::SendPressed, Live::default());
        let generation = panel.generation;
        let answer = Answer {
            parts: vec![data::assistant::claude::AnswerPart {
                text: "No edge.".to_owned(),
                sources: vec![0],
            }],
            model: "m".to_owned(),
            input_tokens: 1,
            output_tokens: 1,
            cut_off: false,
        };
        let _ = panel.update(
            Message::AskFinished {
                generation,
                result: Ok(answer),
            },
            Live::default(),
        );
        let shown = panel.answer.clone().expect("answer");
        assert_eq!(shown.question, "edge");
        assert_eq!(shown.sources, source_rows(&asked));

        // A later question and search change the panel, not the answer.
        let _ = panel.update(
            Message::QuestionChanged("another question".to_owned()),
            Live::default(),
        );
        let _ = panel.update(Message::FindSources, Live::default());
        let generation = panel.generation;
        let mut other = fixture_question("another question");
        other.passages.clear();
        other.live = vec![live_item("Other", "Something else")];
        let _ = panel.update(
            Message::SearchFinished {
                generation,
                result: search_result(other),
            },
            Live::default(),
        );
        let still = panel.answer.clone().expect("answer kept");
        assert_eq!(still.question, "edge");
        assert_eq!(still.sources, shown.sources);
        assert!(!panel.sources.is_empty());
    }

    #[test]
    fn folder_change_and_index_rebuild_drop_old_documents() {
        let mut panel = panel_with_key();
        panel.found = Some(fixture_question("edge"));
        panel.preview = Some(fixture_question("edge"));
        let _ = panel.update(
            Message::StrategyFolderChanged(String::new()),
            Live::default(),
        );
        assert!(panel.found.is_none() && panel.preview.is_none());

        panel.found = Some(fixture_question("edge"));
        panel.preview = Some(fixture_question("edge"));
        let _ = panel.update(Message::RebuildIndex, Live::default());
        let generation = panel.generation;
        let _ = panel.update(
            Message::IndexFinished {
                generation,
                result: Ok(empty_index()),
            },
            Live::default(),
        );
        assert!(panel.found.is_none() && panel.preview.is_none());
        assert!(panel.index.is_some());
    }

    #[test]
    fn a_missing_strategy_folder_is_an_error_next_to_the_field() {
        let mut panel = panel_with_key();
        panel.question = "edge".to_owned();
        let missing =
            std::env::temp_dir().join(format!("assistant-no-such-folder-{}", std::process::id()));
        let _ = panel.update(
            Message::StrategyFolderChanged(missing.display().to_string()),
            Live::default(),
        );
        assert_eq!(panel.folder_error.as_deref(), Some(FOLDER_MISSING_TEXT));

        let _ = panel.update(Message::FindSources, Live::default());
        assert!(panel.work.is_none(), "nothing is searched");
        assert_eq!(panel.error.as_deref(), Some(FOLDER_MISSING_TEXT));

        let _ = panel.update(
            Message::StrategyFolderChanged(std::env::temp_dir().display().to_string()),
            Live::default(),
        );
        assert!(panel.folder_error.is_none());
    }

    #[test]
    fn a_leading_tilde_means_the_home_folder() {
        let home = Path::new("/home/someone");
        assert_eq!(
            expand_home("~/strategies", Some(home)),
            PathBuf::from("/home/someone/strategies")
        );
        assert_eq!(
            expand_home("/data/strategies", Some(home)),
            PathBuf::from("/data/strategies")
        );
        assert_eq!(
            expand_home("~/strategies", None),
            PathBuf::from("~/strategies")
        );
    }

    #[test]
    fn research_cut_shortens_strategy_sections_first() {
        let mut md = String::from(
            "# Research run: BTCUSDT 1h\n\nIntro line.\n\n## Data\n- Pair: BTCUSDT\n\n",
        );
        md.push_str("## Results\n| Strategy |\n|---|\n");
        for i in 0..400 {
            md.push_str(&format!("| row {i} {} |\n", "x".repeat(40)));
        }
        md.push_str("\n## Python strategies\n");
        for i in 0..300 {
            md.push_str(&format!("line {i} {}\n", "y".repeat(60)));
        }
        md.push_str("\n## Walk-forward\nWindows: 3\n");
        md.push_str("\n## Combination (holdout, equal weight)\nKEEP-COMBINATION\n");
        md.push_str("\n## Factor analysis (holdout, daily)\nKEEP-FACTORS\n");
        md.push_str("\n## Parameter stability (settings tested, in-sample)\nKEEP-STABILITY\n");
        md.push_str("\n## Notes and warnings\nKEEP-WARNINGS\n");
        md.push_str("\nPast results do not predict future ones.\n");
        assert!(md.chars().count() > RESEARCH_CHARS);

        let cut = fit_research(&md, RESEARCH_CHARS);
        assert!(cut.chars().count() <= RESEARCH_CHARS);
        assert!(cut.starts_with("# Research run: BTCUSDT 1h"));
        for kept in [
            "Intro line.",
            "KEEP-COMBINATION",
            "KEEP-FACTORS",
            "KEEP-STABILITY",
            "KEEP-WARNINGS",
            "Windows: 3",
            "## Results",
            "## Python strategies",
        ] {
            assert!(cut.contains(kept), "missing {kept}");
        }
        assert!(!cut.contains("row 399"), "long results table is shortened");
        assert!(
            !cut.contains("line 299"),
            "long strategy section is shortened"
        );
        assert!(cut.contains("more lines of this section are not included"));
    }

    #[test]
    fn research_cut_keeps_verdict_sections_and_leaves_out_the_rest() {
        let mut md = String::from("# Research run\n\n## Data\n- Pair\n\n");
        md.push_str("## Walk-forward\n");
        for i in 0..2_000 {
            md.push_str(&format!("window {i} {}\n", "w".repeat(30)));
        }
        md.push_str("\n## Combination (holdout, equal weight)\nKEEP-COMBINATION\n");
        md.push_str("\n## Factor analysis (holdout, daily)\nKEEP-FACTORS\n");
        md.push_str("\n## Parameter stability (settings tested, in-sample)\nKEEP-STABILITY\n");
        md.push_str("\n## Notes and warnings\nKEEP-WARNINGS\n");
        assert!(md.chars().count() > RESEARCH_CHARS);

        let cut = fit_research(&md, RESEARCH_CHARS);
        assert!(cut.chars().count() <= RESEARCH_CHARS);
        for kept in [
            "KEEP-COMBINATION",
            "KEEP-FACTORS",
            "KEEP-STABILITY",
            "KEEP-WARNINGS",
        ] {
            assert!(cut.contains(kept), "missing {kept}");
        }
        assert!(!cut.contains("window 1999"));
        assert!(cut.contains("Sections left out to fit"));
        assert!(cut.contains("Walk-forward"));
    }

    #[test]
    fn similar_setups_say_demo_replay_or_live_in_title_and_body() {
        let bars: Vec<ChartBar> = (0..600)
            .map(|i| {
                bar(
                    i,
                    100.0 + ((i as f64) * 0.37).sin() * 5.0 + (i % 7) as f64,
                    None,
                )
            })
            .collect();
        for source in [
            "DEMO data (generated, not real prices)",
            "REPLAY data (built-in demo fixture, generated, not real prices)",
            "live data",
        ] {
            let input = similar_input(
                "BTCUSDT 1h".to_owned(),
                source,
                test_instrument(),
                Timeframe::H1,
                &bars,
            )
            .expect("ok")
            .expect("enough bars");
            let end = input.dataset.bars.len() - 1;
            let report = similar::find_similar(
                &input.dataset,
                end,
                SimilarSpec::default(),
                RUN_SEED,
                || false,
            )
            .expect("report");
            let context =
                similar_context(&input.label, input.source, SimilarSpec::default(), &report);
            assert_eq!(
                context.title,
                format!("Similar past setups on BTCUSDT 1h, {source}")
            );
            let first_line = context.text.lines().next().expect("first line");
            assert!(first_line.contains(source), "body: {first_line}");
        }
    }

    #[test]
    fn similar_setups_use_only_the_bars_after_the_last_gap() {
        let step = Timeframe::H1.to_milliseconds();
        let gapped = |count: usize, gap_at: usize| -> Vec<ChartBar> {
            let mut bars: Vec<ChartBar> = (0..count).map(|i| bar(i as i64, 100.0, None)).collect();
            for item in bars.iter_mut().skip(gap_at) {
                item.time = UnixMs::new(item.time.as_u64() + step);
            }
            bars
        };
        let source = "DEMO data (generated, not real prices)";

        let after = similar_input(
            "BTCUSDT 1h".to_owned(),
            source,
            test_instrument(),
            Timeframe::H1,
            &gapped(600, 50),
        )
        .expect("ok")
        .expect("550 bars after the gap");
        assert_eq!(after.dataset.bars.len(), 550);
        assert_eq!(
            after.dataset.bars[0].time,
            UnixMs::new(1_700_000_000_000 + 50 * step + step)
        );

        let error = similar_input(
            "BTCUSDT 1h".to_owned(),
            source,
            test_instrument(),
            Timeframe::H1,
            &gapped(600, 200),
        )
        .expect_err("400 bars after the gap is not enough");
        assert!(error.contains("gap"), "{error}");
        assert!(error.contains("400 bars"), "{error}");

        let no_gap = similar_input(
            "BTCUSDT 1h".to_owned(),
            source,
            test_instrument(),
            Timeframe::H1,
            &gapped(600, 600),
        )
        .expect("ok")
        .expect("all bars");
        assert_eq!(no_gap.dataset.bars.len(), 600);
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
            similar_input(
                "BTCUSDT 1h".to_owned(),
                "live data",
                instrument,
                Timeframe::H1,
                &bars
            )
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
            funding_cents: 0,
            net_pnl_cents: net,
            fill_count: 2,
            setup: setup.map(str::to_owned),
            ambiguity_flags: Vec::new(),
            strategy: None,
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
        assert!(
            context
                .text
                .contains("Net P&L after fees and funding: $3.00.")
        );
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
        panel.answer = Some(ShownAnswer {
            question: "edge".to_owned(),
            sources: source_rows(&fixture_question("edge")),
            answer: Answer {
                parts: vec![data::assistant::claude::AnswerPart {
                    text: "No edge.".to_owned(),
                    sources: vec![0],
                }],
                model: "m".to_owned(),
                input_tokens: 1,
                output_tokens: 2,
                cut_off: true,
            },
        });
        panel.sources = source_rows(&fixture_question("edge"));
        let _ = panel.view();
    }
}
