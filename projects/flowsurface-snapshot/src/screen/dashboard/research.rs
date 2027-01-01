//! Research drawer: find candle files, run the research lab in the background
//! and show one verdict row per strategy.
//!
//! Heavy work never runs on the UI thread. A scan runs on a blocking thread
//! with `Task::perform`; a research run runs through `Task::sip`, so progress
//! steps and the final result arrive as messages without any mouse movement.
//! Every run and scan carries a generation number, and results from an older
//! generation are dropped, so a cancelled or superseded run cannot overwrite
//! the current one.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use data::research::CostModel;
use data::research::chart_signals::{SignalStudy, SignalVerdict};
use data::research::dataset_io::{self, CandleFile, DataMarket, DatasetIoError};
use data::research::flow::FlowReport;
use data::research::grid::{self, Field, GridSpec};
use data::research::lab::{Combination, FactorAnalysis, FamilyStability, WalkForwardReport};
use data::research::manual::{ManualTrade, compare_with_manual, manual_trades};
use data::research::signals::LookaheadStatus;
use data::research::signals_walk::SignalWalkForward;
use data::research::trade_marks::TradeMarks;
use data::research::workbench::{
    self, LabJob, LabRun, ResultRow, RowSource, RowVerdict, SkippedFile, WorkbenchError,
};
use exchange::Timeframe;
use exchange::adapter::MarketKind;
use iced::task::{Handle, Straw, sipper};
use iced::widget::text::Wrapping;
use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, text, text_input,
};
use iced::{Element, Length, Task, Theme};
use serde::{Deserialize, Serialize};

use super::demo::FeedSource;
use super::research_export;
use super::{Dashboard, pane};
use crate::style::text_size;

/// Seed for the built-in candidate search. Fixed so that the same data and
/// settings always give the same report.
const RUN_SEED: u64 = 42;
const MAX_COST_BPS: f64 = 100.0;
/// Height of the drawer body. The body scrolls inside this box so the drawer
/// stays usable on a 1366x768 screen.
const BODY_HEIGHT: f32 = 340.0;
const NO_CANDLES_TEXT: &str =
    "No candle files found in this folder. Choose the folder that contains user_data.";
const FOLDERS_FILE: &str = "research/folders.json";
/// Same funding assumption as the standard research run.
const FUNDING_BPS_PER_DAY: f64 = 1.0;
const COST_RANGE_TEXT: &str = "Enter a number from 0 to 100.";
const GRID_CORRECTION_TEXT: &str = "More settings make a lucky result more likely, so the correction gets stricter. It covers this run only: trying many lists until one passes is luck too.";
/// Flow splits shown in the drawer; the saved report lists all of them.
const MAX_FLOW_LINES: usize = 12;
pub(super) const REPORT_DIR: &str = "research";

/// A candle file as shown in the dataset pick list, for example
/// "BTCUSDT perp, 1h".
#[derive(Debug, Clone, PartialEq)]
pub struct DatasetChoice(pub CandleFile);

impl DatasetChoice {
    fn is_default(&self) -> bool {
        self.0.symbol == "BTCUSDT"
            && self.0.market == DataMarket::LinearPerp
            && self.0.timeframe == Timeframe::H1
    }

    fn label(&self) -> String {
        let market = match self.0.market {
            DataMarket::Spot => "spot",
            DataMarket::LinearPerp => "perp",
        };
        format!("{} {market}, {}", self.0.symbol, self.0.timeframe)
    }
}

impl fmt::Display for DatasetChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    FolderChanged(String),
    SignalsFolderChanged(String),
    FlowPathChanged(String),
    FeeChanged(String),
    SlippageChanged(String),
    FindData,
    DataFound {
        generation: u64,
        result: Result<Vec<CandleFile>, String>,
    },
    DatasetPicked(DatasetChoice),
    RunPressed,
    CancelPressed,
    RunProgress {
        generation: u64,
        step: String,
    },
    RunFinished {
        generation: u64,
        result: Result<Arc<LabRun>, String>,
    },
    SaveReport,
    ReportSaved(Result<(PathBuf, PathBuf), String>),
    TradeMarksPicked(MarkChoice),
    /// Compare the picked row with the paper trades of the same market.
    ManualPicked(MarkChoice),
    SettingsToggled,
    GridModePicked(GridMode),
    GridFamilyToggled(GridFamily, bool),
    GridFieldChanged(GridField, String),
    Export(research_export::Message),
}

/// Built-in settings, or the family lists the user typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridMode {
    Default,
    Own,
}

impl fmt::Display for GridMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Default => "Default settings",
            Self::Own => "My own settings",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridFamily {
    Crossover,
    Momentum,
    Reversion,
    OrderBlock,
}

impl GridFamily {
    fn name(self) -> &'static str {
        match self {
            Self::Crossover => "Average crossover",
            Self::Momentum => "Momentum breakout",
            Self::Reversion => "Mean reversion",
            Self::OrderBlock => "Order block",
        }
    }

    fn enabled(self, spec: &GridSpec) -> bool {
        match self {
            Self::Crossover => spec.average_crossover.enabled,
            Self::Momentum => spec.momentum_breakout.enabled,
            Self::Reversion => spec.mean_reversion.enabled,
            Self::OrderBlock => spec.order_block.enabled,
        }
    }

    fn set_enabled(self, spec: &mut GridSpec, on: bool) {
        match self {
            Self::Crossover => spec.average_crossover.enabled = on,
            Self::Momentum => spec.momentum_breakout.enabled = on,
            Self::Reversion => spec.mean_reversion.enabled = on,
            Self::OrderBlock => spec.order_block.enabled = on,
        }
    }
}

/// Every parameter list the drawer shows as a text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GridField {
    CrossoverFast,
    CrossoverSlow,
    CrossoverHold,
    MomentumLookback,
    MomentumThreshold,
    MomentumHold,
    ReversionLookback,
    ReversionEntryZ,
    ReversionHold,
    OrderBlockHold,
}

impl GridField {
    const ALL: [Self; 10] = [
        Self::CrossoverFast,
        Self::CrossoverSlow,
        Self::CrossoverHold,
        Self::MomentumLookback,
        Self::MomentumThreshold,
        Self::MomentumHold,
        Self::ReversionLookback,
        Self::ReversionEntryZ,
        Self::ReversionHold,
        Self::OrderBlockHold,
    ];

    fn family(self) -> GridFamily {
        match self {
            Self::CrossoverFast | Self::CrossoverSlow | Self::CrossoverHold => {
                GridFamily::Crossover
            }
            Self::MomentumLookback | Self::MomentumThreshold | Self::MomentumHold => {
                GridFamily::Momentum
            }
            Self::ReversionLookback | Self::ReversionEntryZ | Self::ReversionHold => {
                GridFamily::Reversion
            }
            Self::OrderBlockHold => GridFamily::OrderBlock,
        }
    }

    fn rules(self) -> Field {
        match self {
            Self::CrossoverFast => grid::CROSSOVER_FAST,
            Self::CrossoverSlow => grid::CROSSOVER_SLOW,
            Self::CrossoverHold => grid::CROSSOVER_HOLD,
            Self::MomentumLookback => grid::MOMENTUM_LOOKBACK,
            Self::MomentumThreshold => grid::MOMENTUM_THRESHOLD,
            Self::MomentumHold => grid::MOMENTUM_HOLD,
            Self::ReversionLookback => grid::REVERSION_LOOKBACK,
            Self::ReversionEntryZ => grid::REVERSION_ENTRY_Z,
            Self::ReversionHold => grid::REVERSION_HOLD,
            Self::OrderBlockHold => grid::ORDER_BLOCK_HOLD,
        }
    }

    fn values(self, spec: &GridSpec) -> &[f64] {
        match self {
            Self::CrossoverFast => &spec.average_crossover.fast,
            Self::CrossoverSlow => &spec.average_crossover.slow,
            Self::CrossoverHold => &spec.average_crossover.hold,
            Self::MomentumLookback => &spec.momentum_breakout.lookback,
            Self::MomentumThreshold => &spec.momentum_breakout.threshold_bps,
            Self::MomentumHold => &spec.momentum_breakout.hold,
            Self::ReversionLookback => &spec.mean_reversion.lookback,
            Self::ReversionEntryZ => &spec.mean_reversion.entry_z,
            Self::ReversionHold => &spec.mean_reversion.hold,
            Self::OrderBlockHold => &spec.order_block.hold,
        }
    }

    fn set_values(self, spec: &mut GridSpec, values: Vec<f64>) {
        match self {
            Self::CrossoverFast => spec.average_crossover.fast = values,
            Self::CrossoverSlow => spec.average_crossover.slow = values,
            Self::CrossoverHold => spec.average_crossover.hold = values,
            Self::MomentumLookback => spec.momentum_breakout.lookback = values,
            Self::MomentumThreshold => spec.momentum_breakout.threshold_bps = values,
            Self::MomentumHold => spec.momentum_breakout.hold = values,
            Self::ReversionLookback => spec.mean_reversion.lookback = values,
            Self::ReversionEntryZ => spec.mean_reversion.entry_z = values,
            Self::ReversionHold => spec.mean_reversion.hold = values,
            Self::OrderBlockHold => spec.order_block.hold = values,
        }
    }
}

fn texts_for(spec: &GridSpec) -> [String; 10] {
    GridField::ALL.map(|field| grid::format_list(field.values(spec)))
}

/// One entry of the "Show trades on chart" pick list. `row` is the index into
/// the run's rows; `None` shows nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct MarkChoice {
    row: Option<usize>,
    label: String,
}

impl fmt::Display for MarkChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// What the open charts show of the picked trades, reported by the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MarkTargets {
    /// Open charts of the same symbol, market and timeframe that show the trades.
    pub charts: usize,
    /// A matching chart's loaded history starts after one of the trades.
    pub short_history: bool,
    /// The candles come from a different venue than a matching chart.
    pub other_venue: bool,
}

/// The part of a finished run that the drawer shows. Built once from the
/// [`LabRun`], so the table and the reasons never recompute anything.
#[derive(Debug, Clone)]
pub struct ResultsView {
    pub pair: String,
    pub timeframe: String,
    pub period: String,
    pub bars: u64,
    pub gaps: usize,
    pub missing_bars: u64,
    pub source: String,
    pub rows: Vec<ResultRow>,
    /// Verdict reasons for the built-in candidate picked on in-sample data.
    pub reasons: Vec<String>,
    pub skipped: Vec<SkippedFile>,
    pub combination_note: String,
    /// One line per combined strategy.
    pub combination_members: Vec<String>,
    /// Highest pair correlation and the portfolio result.
    pub combination_summary: Vec<String>,
    pub factor_lines: Vec<String>,
    pub stability_lines: Vec<String>,
    /// Walk-forward results, built-in first.
    pub walk_lines: Vec<String>,
    pub chart_signals: SignalStudy,
    pub flow_note: String,
    /// Only splits with trades on both sides.
    pub flow_lines: Vec<String>,
    /// The settings tested and how the grid was set.
    pub settings_lines: Vec<String>,
    /// In-sample best settings per family that varies two or more parameters.
    pub rankings: Vec<RankingView>,
}

/// One family's best in-sample settings, shown as text rows.
#[derive(Debug, Clone)]
pub struct RankingView {
    pub heading: String,
    pub rows: Vec<String>,
}

impl ResultsView {
    fn from_run(run: &LabRun) -> Self {
        let period = match (
            run.first_bar.format_utc("%Y-%m-%d"),
            run.last_bar.format_utc("%Y-%m-%d"),
        ) {
            (Some(first), Some(last)) => format!("{first} to {last}"),
            _ => "dates unknown".to_owned(),
        };
        Self {
            pair: run.pair.clone(),
            timeframe: run.timeframe.clone(),
            period,
            bars: run.quality.bars_kept,
            gaps: run.quality.gaps.len(),
            missing_bars: run.quality.missing_bars,
            source: run.source.clone(),
            rows: run.rows.clone(),
            reasons: run.picked.verdict.reasons.clone(),
            skipped: run.skipped.clone(),
            combination_note: run.combination_note.clone(),
            combination_members: run.combination.as_ref().map_or_else(Vec::new, |c| {
                c.members
                    .iter()
                    .map(|m| {
                        format!(
                            "{} · in sample {} bps per trade · {} holdout trades",
                            m.label,
                            fmt_num(m.in_sample_bps, 2),
                            m.holdout_trades
                        )
                    })
                    .collect()
            }),
            combination_summary: run
                .combination
                .as_ref()
                .map_or_else(Vec::new, combination_summary_lines),
            factor_lines: std::iter::once(factor_line("Picked strategy", &run.picked_factors))
                .chain(
                    run.combination
                        .iter()
                        .flat_map(|c| c.members.iter().map(|m| factor_line(&m.label, &m.factors))),
                )
                .collect(),
            stability_lines: run
                .parameter_stability
                .iter()
                .map(stability_line)
                .chain(run.setting_notes.iter().cloned())
                .collect(),
            walk_lines: run
                .walk_forward
                .iter()
                .map(|w| walk_line("Built-in settings", w))
                .chain(run.python_walk_forward.iter().map(python_walk_line))
                .collect(),
            chart_signals: run.chart_signals.clone(),
            flow_note: run.flow_note.clone(),
            flow_lines: run.flow.as_ref().map_or_else(Vec::new, flow_lines),
            settings_lines: std::iter::once(format!(
                "{} built-in settings were tested.",
                run.settings_tested
            ))
            .chain(run.grid.describe())
            .collect(),
            rankings: run
                .rankings
                .iter()
                .map(|ranking| RankingView {
                    heading: format!(
                        "{} · {} · {} parameters vary",
                        ranking.family,
                        run.parameter_stability
                            .iter()
                            .find(|f| f.family == ranking.family)
                            .map_or("n/a", |f| f.verdict.label()),
                        ranking.varying_parameters
                    ),
                    rows: ranking
                        .rows
                        .iter()
                        .enumerate()
                        .map(|(index, row)| {
                            format!(
                                "{}. {} · {} bps per trade in sample",
                                index + 1,
                                row.label,
                                fmt_num(Some(row.in_sample_bps), 2)
                            )
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

fn combination_summary_lines(combination: &Combination) -> Vec<String> {
    let pair = match &combination.highest_pair {
        Some(pair) => format!(
            "Highest correlation: {} and {} at {}",
            pair.first,
            pair.second,
            fmt_num(Some(pair.correlation), 2)
        ),
        None => "Highest correlation: n/a".to_owned(),
    };
    let portfolio = format!(
        "Equal-weight portfolio: net PnL {}, worst drawdown {}% of starting capital",
        fmt_num(Some(combination.portfolio.total_net_pnl), 2),
        fmt_num(Some(combination.portfolio.max_drawdown_pct * 100.0), 1)
    );
    vec![pair, portfolio]
}

fn factor_line(label: &str, factors: &FactorAnalysis) -> String {
    format!(
        "{label} · alpha {} bps a day (t {}) · market beta {} · R² {} · {} days",
        fmt_num(factors.alpha_bps_per_day, 2),
        fmt_num(factors.alpha_t, 2),
        fmt_num(factors.market_beta, 2),
        fmt_num(factors.r_squared, 2),
        factors.days
    )
}

fn walk_line(name: &str, walk: &WalkForwardReport) -> String {
    format!(
        "{name} · {} bps per trade out of sample · {} trades · {}% of {} months in profit",
        fmt_num(walk.oos_expectancy_bps, 2),
        walk.oos_trades.len(),
        fmt_num(walk.positive_window_share.map(|s| s * 100.0), 0),
        walk.windows.len()
    )
}

fn python_walk_line(walk: &SignalWalkForward) -> String {
    walk_line(
        &format!("{} ({} files)", walk.family, walk.settings.len()),
        &walk.report,
    )
}

fn flow_lines(flow: &FlowReport) -> Vec<String> {
    let splits = flow.rows.iter().flat_map(|row| {
        row.splits
            .iter()
            .filter(|s| s.confirmed > 0 && s.against > 0)
            .map(move |s| (row, s))
    });
    splits
        .map(|(row, s)| {
            format!(
                "{} · {} · confirmed {} bps ({} trades) · against {} bps ({} trades) · {}",
                row.label,
                s.rule.label(),
                fmt_num(s.confirmed_bps, 2),
                s.confirmed,
                fmt_num(s.against_bps, 2),
                s.against,
                s.corrected_p.map_or_else(
                    || "too few trades to test".to_owned(),
                    |p| format!("corrected p {}", fmt_num(Some(p), 3))
                )
            )
        })
        .take(MAX_FLOW_LINES)
        .collect()
}

fn stability_line(family: &FamilyStability) -> String {
    format!(
        "{} · {} · best {} at {} bps · median {} bps · {}% of settings positive",
        family.family,
        family.verdict.label(),
        family.best_label.as_deref().unwrap_or("n/a"),
        fmt_num(family.best_in_sample_bps, 2),
        fmt_num(family.median_in_sample_bps, 2),
        fmt_num(family.positive_share.map(|s| s * 100.0), 0)
    )
}

#[derive(Debug, Clone)]
pub struct FinishedRun {
    pub results: ResultsView,
    /// The full run, needed to save the report. `None` only for a results
    /// view built without a run, which the save button then refuses.
    pub run: Option<Arc<LabRun>>,
}

#[derive(Debug, Clone)]
enum RunState {
    Idle,
    Running { step: String },
    Finished(Box<FinishedRun>),
    Failed(String),
    Cancelled,
}

pub struct ResearchLab {
    folder: String,
    signals_folder: String,
    /// Optional order-flow file or folder. Empty looks beside the candles.
    flow_path: String,
    fee: String,
    slippage: String,
    scan_generation: u64,
    scanning: bool,
    scan_error: Option<String>,
    datasets: Vec<DatasetChoice>,
    selected: Option<DatasetChoice>,
    run_generation: u64,
    run: RunState,
    cancel: Option<Arc<AtomicBool>>,
    run_handle: Option<Handle>,
    saving: bool,
    save_status: Option<Result<(PathBuf, PathBuf), String>>,
    /// The row picked under "Show trades on chart". A new run clears it.
    mark_pick: Option<MarkChoice>,
    /// The picked row's holdout trades, built when it is picked.
    trade_marks: Option<Arc<TradeMarks>>,
    /// The row compared with the paper trades, and the result in plain text.
    manual_pick: Option<MarkChoice>,
    manual_lines: Vec<String>,
    /// What the open charts show of `trade_marks`, set by the dashboard.
    mark_targets: Option<MarkTargets>,
    settings_open: bool,
    grid: GridSpec,
    /// What the user typed per list, kept even while it does not parse.
    grid_text: [String; 10],
    /// Saved settings are read once per session, so unsaved edits survive.
    restored: bool,
    export: research_export::ExportPanel,
}

/// Folders and strategy settings as remembered on disk. An older file holds
/// only the two folders, as a list.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SavedSettings {
    folder: String,
    signals_folder: String,
    flow_path: String,
    grid: GridSpec,
    export: research_export::SavedPaths,
}

fn parse_saved(bytes: &[u8]) -> Option<SavedSettings> {
    serde_json::from_slice::<SavedSettings>(bytes)
        .ok()
        .or_else(|| {
            serde_json::from_slice::<[String; 2]>(bytes)
                .ok()
                .map(|[folder, signals_folder]| SavedSettings {
                    folder,
                    signals_folder,
                    flow_path: String::new(),
                    grid: GridSpec::default(),
                    ..SavedSettings::default()
                })
        })
}

impl Default for ResearchLab {
    fn default() -> Self {
        let grid = GridSpec::default();
        Self {
            export: research_export::ExportPanel::default(),
            settings_open: false,
            grid_text: texts_for(&grid),
            grid,
            restored: false,
            run: RunState::Idle,
            folder: String::new(),
            signals_folder: String::new(),
            flow_path: String::new(),
            fee: "5".to_owned(),
            slippage: "5".to_owned(),
            scan_generation: 0,
            scanning: false,
            scan_error: None,
            datasets: Vec::new(),
            selected: None,
            run_generation: 0,
            cancel: None,
            run_handle: None,
            saving: false,
            save_status: None,
            mark_pick: None,
            trade_marks: None,
            manual_pick: None,
            manual_lines: Vec::new(),
            mark_targets: None,
        }
    }
}

/// Parse one cost field. Only finite values from 0 to 100 basis points pass.
fn parse_bps(input: &str) -> Result<f64, String> {
    match input.trim().parse::<f64>() {
        Ok(value) if value.is_finite() && (0.0..=MAX_COST_BPS).contains(&value) => Ok(value),
        _ => Err(COST_RANGE_TEXT.to_owned()),
    }
}

fn default_choice(datasets: &[DatasetChoice]) -> Option<DatasetChoice> {
    datasets
        .iter()
        .find(|choice| choice.is_default())
        .or_else(|| datasets.first())
        .cloned()
}

fn scan_error_text(err: &DatasetIoError) -> String {
    match err {
        DatasetIoError::Io { .. } => {
            "This folder could not be opened. Check the path, and that the app is allowed to read it."
                .to_owned()
        }
        DatasetIoError::TooLarge(_) => {
            "This folder holds too many files. Choose the user_data folder inside your algotrading checkout."
                .to_owned()
        }
        _ => "This folder could not be searched. Choose the folder that contains user_data."
            .to_owned(),
    }
}

fn run_error_text(err: &WorkbenchError) -> String {
    match err {
        WorkbenchError::Data(DatasetIoError::NoData(_)) => {
            "The candle file has no usable bars. Choose another dataset, or download the data again."
                .to_owned()
        }
        WorkbenchError::Data(_) => {
            "The candle file could not be read. Check that it is complete, or choose another dataset."
                .to_owned()
        }
        WorkbenchError::Grid(error) => error.to_string(),
        WorkbenchError::Signals(_) => {
            "The exported strategy signals could not be read. Check that the signals folder holds the files from export_signals.py, or leave it empty."
                .to_owned()
        }
        WorkbenchError::Research(_) => {
            "The research run failed with these settings. Check the fee and slippage values, then try again."
                .to_owned()
        }
    }
}

async fn scan_folder(folder: PathBuf) -> Result<Vec<CandleFile>, String> {
    tokio::task::spawn_blocking(move || dataset_io::scan_candle_dir(&folder))
        .await
        .map_err(|_| {
            "Looking for candle files stopped unexpectedly. Try Find data again.".to_owned()
        })?
        .map_err(|err| scan_error_text(&err))
}

async fn save_to_data_dir(run: Arc<LabRun>) -> Result<(PathBuf, PathBuf), String> {
    tokio::task::spawn_blocking(move || {
        let dir = data::data_path(Some(REPORT_DIR));
        workbench::save_run(&run, &dir).map_err(|_| {
            format!(
                "The report could not be saved to {}. Check that the folder is writable, then try again.",
                dir.display()
            )
        })
    })
    .await
    .map_err(|_| "Saving the report stopped unexpectedly. Try again.".to_owned())?
}

/// Run the lab on a blocking thread. Progress steps stream out as they are
/// reported; the cancel flag is checked by the lab between its steps.
fn run_sipper(job: LabJob, cancel: Arc<AtomicBool>) -> impl Straw<LabRun, String, String> {
    sipper(async move |mut progress| {
        let (step_tx, mut step_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let worker = tokio::task::spawn_blocking(move || {
            workbench::run_lab(
                &job,
                |step| {
                    let _ = step_tx.send(step.to_owned());
                },
                || cancel.load(Ordering::Acquire),
            )
        });
        while let Some(step) = step_rx.recv().await {
            progress.send(step).await;
        }
        match worker.await {
            Ok(Ok(run)) => Ok(run),
            Ok(Err(err)) => {
                log::warn!("Research run failed: {err}");
                Err(run_error_text(&err))
            }
            Err(_) => Err("The research run stopped unexpectedly. Try again.".to_owned()),
        }
    })
}

fn plain(_: &Theme) -> text::Style {
    text::Style { color: None }
}

fn success_text(theme: &Theme) -> text::Style {
    text::Style {
        color: Some(theme.extended_palette().success.base.color),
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

fn fmt_num(value: Option<f64>, digits: usize) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.digits$}"),
        _ => "n/a".to_owned(),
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

fn source_name(source: &str) -> String {
    Path::new(source).file_name().map_or_else(
        || source.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn verdict_style(verdict: RowVerdict) -> fn(&Theme) -> text::Style {
    match verdict {
        RowVerdict::Passed => success_text,
        RowVerdict::LooksAhead | RowVerdict::NoEdge => danger_text,
        RowVerdict::TooFewTrades | RowVerdict::Unchecked => crate::style::text_color::body,
    }
}

/// Column headers and their fill portions. The widths sum to 34 units, so the
/// table always fits the drawer width and never scrolls sideways.
const COLUMNS: [(&str, u16); 10] = [
    ("Strategy", 7),
    ("Source", 3),
    ("Trades", 2),
    ("Net per trade (bps)", 3),
    ("95% low (bps)", 3),
    ("Total PnL", 3),
    ("Max drawdown", 3),
    ("Chance p", 2),
    ("Corrected p", 3),
    ("Verdict", 4),
];

const SIGNAL_COLUMNS: [(&str, u16); 9] = [
    ("Signal", 5),
    ("Signals", 2),
    ("Trades", 2),
    ("Win rate", 2),
    ("Random win rate", 2),
    ("Net bps/trade", 2),
    ("Random bps/trade", 2),
    ("Corrected p", 2),
    ("Result", 5),
];

fn cell<'a>(
    value: String,
    portion: u16,
    style: fn(&Theme) -> text::Style,
    wrapping: Wrapping,
) -> Element<'a, Message> {
    container(
        text(value)
            .size(text_size::SMALL)
            .wrapping(wrapping)
            .style(style),
    )
    .width(Length::FillPortion(portion))
    .clip(true)
    .into()
}

fn table_row<'a>(cells: Vec<Element<'a, Message>>) -> Element<'a, Message> {
    row(cells).spacing(6).width(Length::Fill).into()
}

fn results_table<'a>(results: &ResultsView) -> Element<'a, Message> {
    let header = table_row(
        COLUMNS
            .iter()
            .map(|(name, portion)| {
                cell(
                    (*name).to_owned(),
                    *portion,
                    crate::style::text_color::muted,
                    Wrapping::Word,
                )
            })
            .collect(),
    );

    let mut body = column![header].spacing(4);
    for row_data in &results.rows {
        let dimmed = row_data.verdict == RowVerdict::LooksAhead
            || row_data.lookahead == Some(LookaheadStatus::Biased);
        let number_style: fn(&Theme) -> text::Style = if dimmed {
            crate::style::text_color::muted
        } else {
            plain
        };
        let source = match row_data.source {
            RowSource::BuiltIn => "Built-in",
            RowSource::Python => "Python",
        };
        let values = [
            ellipsize(&row_data.title(), 30),
            source.to_owned(),
            row_data.trades.to_string(),
            fmt_num(row_data.net_bps_per_trade, 1),
            fmt_num(row_data.ci_lower_bps, 1),
            fmt_num(Some(row_data.total_net_pnl), 2),
            format!("{}%", fmt_num(Some(row_data.max_drawdown_pct * 100.0), 1)),
            fmt_num(Some(row_data.random_p), 3),
            fmt_num(Some(row_data.corrected_p), 3),
        ];
        let mut cells: Vec<Element<'_, Message>> = values
            .into_iter()
            .enumerate()
            .map(|(index, value)| cell(value, COLUMNS[index].1, number_style, Wrapping::None))
            .collect();
        cells.push(cell(
            row_data.verdict.label().to_owned(),
            COLUMNS[9].1,
            verdict_style(row_data.verdict),
            Wrapping::None,
        ));
        body = body.push(table_row(cells));
    }
    body.into()
}

impl ResearchLab {
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::FolderChanged(value) => {
                self.folder = value;
                Task::none()
            }
            Message::SignalsFolderChanged(value) => {
                self.signals_folder = value;
                Task::none()
            }
            Message::FlowPathChanged(value) => {
                self.flow_path = value;
                Task::none()
            }
            // The dashboard answers this one, because it holds the paper trades.
            Message::ManualPicked(_) => Task::none(),
            Message::FeeChanged(value) => {
                self.fee = value;
                Task::none()
            }
            Message::SlippageChanged(value) => {
                self.slippage = value;
                Task::none()
            }
            Message::FindData => self.find_data(),
            Message::DataFound { generation, result } => {
                self.apply_scan(generation, result);
                Task::none()
            }
            Message::DatasetPicked(choice) => {
                self.selected = Some(choice);
                Task::none()
            }
            Message::RunPressed => {
                if !cfg!(test) {
                    self.remember_folders();
                }
                self.start_run()
            }
            Message::CancelPressed => {
                self.cancel_run();
                Task::none()
            }
            Message::RunProgress { generation, step } => {
                if self.is_current_run(generation)
                    && let RunState::Running { step: current } = &mut self.run
                {
                    *current = step;
                }
                Task::none()
            }
            Message::RunFinished { generation, result } => {
                self.apply_run(generation, result);
                Task::none()
            }
            Message::SaveReport => self.save_report(),
            Message::ReportSaved(result) => {
                self.saving = false;
                self.save_status = Some(result);
                Task::none()
            }
            Message::TradeMarksPicked(choice) => {
                self.pick_trade_marks(choice);
                Task::none()
            }
            Message::SettingsToggled => {
                self.settings_open = !self.settings_open;
                Task::none()
            }
            Message::GridModePicked(mode) => {
                self.grid.use_default_settings = mode == GridMode::Default;
                Task::none()
            }
            Message::GridFamilyToggled(family, on) => {
                family.set_enabled(&mut self.grid, on);
                Task::none()
            }
            Message::Export(message) => {
                if matches!(message, research_export::Message::ExportPressed) && !cfg!(test) {
                    self.remember_folders();
                }
                let context = self.export_context();
                self.export.update(message, &context).map(Message::Export)
            }
            Message::GridFieldChanged(field, text) => {
                // Text that does not parse stays in the box with its error; the
                // last valid lists stay in the grid.
                if let Ok(values) = grid::parse_list(field.rules(), &text) {
                    field.set_values(&mut self.grid, values);
                }
                self.grid_text[field as usize] = text;
                Task::none()
            }
        }
    }

    /// Fill empty folder fields and the strategy settings with the ones used
    /// last time. Runs once per session.
    pub fn restore_folders(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        let saved = std::fs::read(data::data_path(Some(FOLDERS_FILE)))
            .ok()
            .and_then(|bytes| parse_saved(&bytes));
        let Some(saved) = saved else {
            return;
        };
        if self.folder.is_empty() && self.signals_folder.is_empty() {
            self.folder = saved.folder;
            self.signals_folder = saved.signals_folder;
        }
        if self.flow_path.is_empty() {
            self.flow_path = saved.flow_path;
        }
        self.grid_text = texts_for(&saved.grid);
        self.grid = saved.grid;
        self.export.restore_paths(saved.export);
    }

    /// Losing this file only means typing the folders and settings again.
    fn remember_folders(&self) {
        let path = data::data_path(Some(FOLDERS_FILE));
        let saved = SavedSettings {
            folder: self.folder.trim().to_owned(),
            signals_folder: self.signals_folder.trim().to_owned(),
            flow_path: self.flow_path.trim().to_owned(),
            grid: self.grid.clone(),
            export: self.export.saved_paths(),
        };
        let written = serde_json::to_vec(&saved)
            .map_err(std::io::Error::from)
            .and_then(|bytes| {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&path, bytes)
            });
        if let Err(error) = written {
            log::warn!("Could not remember the research folders: {error}");
        }
    }

    /// What the Python parameter section works on: the signals folder and the
    /// chosen dataset.
    fn export_context(&self) -> research_export::Context {
        research_export::Context {
            signals_dir: self.signals_path().ok().flatten(),
            dataset: self.selected.as_ref().map(|choice| choice.0.clone()),
        }
    }

    /// Stops the run and the export. The app waits for its worker threads when it
    /// closes, so they must be told first.
    pub fn shut_down(&mut self) {
        self.cancel_run();
        self.export.stop();
    }

    /// Stops a Python export that is running. Called when the drawer closes.
    pub fn stop_export(&mut self) {
        self.export.stop();
    }

    fn find_data(&mut self) -> Task<Message> {
        let folder = self.folder.trim().to_owned();
        if folder.is_empty() {
            self.scan_error =
                Some("Type or paste the folder that holds your candle files first.".to_owned());
            return Task::none();
        }
        self.scan_generation = self.scan_generation.wrapping_add(1);
        let generation = self.scan_generation;
        self.scanning = true;
        self.scan_error = None;
        Task::perform(scan_folder(PathBuf::from(folder)), move |result| {
            Message::DataFound { generation, result }
        })
    }

    fn apply_scan(&mut self, generation: u64, result: Result<Vec<CandleFile>, String>) {
        if generation != self.scan_generation {
            return;
        }
        self.scanning = false;
        self.datasets.clear();
        self.selected = None;
        match result {
            Ok(files) if files.is_empty() => self.scan_error = Some(NO_CANDLES_TEXT.to_owned()),
            Ok(files) => {
                let mut datasets: Vec<DatasetChoice> =
                    files.into_iter().map(DatasetChoice).collect();
                datasets.sort_by_key(DatasetChoice::label);
                self.selected = default_choice(&datasets);
                self.datasets = datasets;
                self.scan_error = None;
            }
            Err(message) => self.scan_error = Some(message),
        }
    }

    /// Cost fields as a validated model. Any invalid field blocks the run.
    fn cost_model(&self) -> Result<CostModel, String> {
        let fee = parse_bps(&self.fee)?;
        let slippage = parse_bps(&self.slippage)?;
        CostModel::new(fee, slippage, FUNDING_BPS_PER_DAY, 0.0)
            .map_err(|_| COST_RANGE_TEXT.to_owned())
    }

    fn signals_path(&self) -> Result<Option<PathBuf>, String> {
        let trimmed = self.signals_folder.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let path = PathBuf::from(trimmed);
        if path.is_dir() {
            Ok(Some(path))
        } else {
            Err("The exported signals folder does not exist. Check the path, or leave that field empty to run only the built-in strategies.".to_owned())
        }
    }

    fn start_run(&mut self) -> Task<Message> {
        let Some(choice) = self.selected.clone() else {
            self.run = RunState::Failed(
                "Find your data and choose a dataset before running research.".to_owned(),
            );
            return Task::none();
        };
        // Invalid cost fields show their own message beside the field.
        let Ok(costs) = self.cost_model() else {
            return Task::none();
        };
        // Likewise an invalid settings field blocks the run.
        if self.grid_error().is_some() {
            return Task::none();
        }
        let signals_dir = match self.signals_path() {
            Ok(dir) => dir,
            Err(message) => {
                self.run = RunState::Failed(message);
                return Task::none();
            }
        };

        // A new run supersedes any run still in flight.
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        self.run_generation = self.run_generation.wrapping_add(1);
        let generation = self.run_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(Arc::clone(&cancel));

        let job = LabJob {
            candles: choice.0,
            signals_dir,
            costs,
            seed: RUN_SEED,
            grid: self.grid.clone(),
            flow: (!self.flow_path.trim().is_empty()).then(|| PathBuf::from(self.flow_path.trim())),
        };
        let (task, handle) = Task::sip(
            run_sipper(job, cancel),
            move |step| Message::RunProgress { generation, step },
            move |result| Message::RunFinished {
                generation,
                result: result.map(Arc::new),
            },
        )
        .abortable();
        // Replacing the old handle aborts the superseded task.
        self.run_handle = Some(handle.abort_on_drop());
        self.run = RunState::Running {
            step: "Starting".to_owned(),
        };
        self.save_status = None;
        self.mark_pick = None;
        self.trade_marks = None;
        self.mark_targets = None;
        self.manual_pick = None;
        self.manual_lines.clear();
        task
    }

    fn is_current_run(&self, generation: u64) -> bool {
        generation == self.run_generation && matches!(self.run, RunState::Running { .. })
    }

    fn cancel_run(&mut self) {
        if !matches!(self.run, RunState::Running { .. }) {
            return;
        }
        if let Some(flag) = self.cancel.take() {
            flag.store(true, Ordering::Release);
        }
        // Dropping the handle aborts the task; the bumped generation makes any
        // result that is already on its way stale.
        self.run_handle = None;
        self.run_generation = self.run_generation.wrapping_add(1);
        self.run = RunState::Cancelled;
    }

    fn apply_run(&mut self, generation: u64, result: Result<Arc<LabRun>, String>) {
        if !self.is_current_run(generation) {
            return;
        }
        self.cancel = None;
        self.run_handle = None;
        self.run = match result {
            Ok(run) => RunState::Finished(Box::new(FinishedRun {
                results: ResultsView::from_run(&run),
                run: Some(run),
            })),
            Err(message) => RunState::Failed(message),
        };
    }

    fn save_report(&mut self) -> Task<Message> {
        let RunState::Finished(finished) = &self.run else {
            return Task::none();
        };
        let Some(run) = finished.run.clone() else {
            self.save_status = Some(Err("There is no run to save yet.".to_owned()));
            return Task::none();
        };
        self.saving = true;
        self.save_status = None;
        Task::perform(save_to_data_dir(run), Message::ReportSaved)
    }

    /// The trades of the picked row, if one is picked.
    pub fn trade_marks(&self) -> Option<Arc<TradeMarks>> {
        self.trade_marks.clone()
    }

    /// What the open charts show of the picked trades. The dashboard calls this
    /// after every change that can move a chart.
    pub fn set_mark_targets(&mut self, targets: Option<MarkTargets>) {
        self.mark_targets = targets;
    }

    /// Sets the picked trades directly, for tests of what the charts show.
    #[cfg(test)]
    pub(crate) fn set_trade_marks_for_test(&mut self, marks: Option<Arc<TradeMarks>>) {
        self.mark_pick = marks.as_ref().map(|marks| MarkChoice {
            row: Some(0),
            label: marks.strategy.clone(),
        });
        self.trade_marks = marks;
    }

    fn pick_trade_marks(&mut self, choice: MarkChoice) {
        let marks = choice.row.and_then(|row| {
            let run = self.latest_run()?;
            TradeMarks::from_row(&run, row)
        });
        self.trade_marks = marks.map(Arc::new);
        self.mark_pick = Some(choice);
        self.mark_targets = None;
    }

    /// Instrument of the results on screen, for picking the paper trades.
    pub fn compared_ticker(&self) -> Option<exchange::Ticker> {
        self.latest_run()
            .map(|run| run.report.run_config.instrument.ticker)
    }

    /// Compares one row with the closed paper trades of its market.
    pub fn compare_manual(&mut self, choice: MarkChoice, trades: Result<Vec<ManualTrade>, String>) {
        self.manual_lines = match (choice.row, self.latest_run()) {
            (Some(row), Some(run)) => match trades {
                Ok(trades) => manual_lines(&run, row, &trades),
                Err(reason) => vec![reason],
            },
            _ => Vec::new(),
        };
        self.manual_pick = Some(choice);
    }

    /// The run behind the results on screen, if a run has finished. The
    /// assistant reads it to answer questions about the latest report.
    pub fn latest_run(&self) -> Option<Arc<LabRun>> {
        match &self.run {
            RunState::Finished(finished) => finished.run.clone(),
            _ => None,
        }
    }

    fn folder_error(&self) -> Option<&str> {
        self.scan_error.as_deref()
    }

    fn fee_error(&self) -> Option<String> {
        parse_bps(&self.fee).err()
    }

    fn slippage_error(&self) -> Option<String> {
        parse_bps(&self.slippage).err()
    }

    /// The text of the first list that does not parse, among the families
    /// that are on. In default settings no list is read.
    fn grid_field_error(&self, field: GridField) -> Option<String> {
        if self.grid.use_default_settings || !field.family().enabled(&self.grid) {
            return None;
        }
        grid::parse_list(field.rules(), &self.grid_text[field as usize])
            .err()
            .map(|error| error.to_string())
    }

    /// Why the settings cannot run, if they cannot.
    fn grid_error(&self) -> Option<String> {
        GridField::ALL
            .iter()
            .find_map(|&field| self.grid_field_error(field))
            .or_else(|| self.grid.count().err().map(|error| error.to_string()))
    }

    pub fn view(&self) -> Element<'_, Message> {
        let running = matches!(self.run, RunState::Running { .. });

        let folder_input = row![
            text_input("/home/you/Algotrading", &self.folder)
                .on_input(Message::FolderChanged)
                .on_submit(Message::FindData)
                .size(text_size::SMALL)
                .width(Length::Fill),
            button(text("Find data").size(text_size::SMALL)).on_press(Message::FindData),
        ]
        .spacing(6);

        let signals_input = text_input(
            "Optional: the folder written by export_signals.py",
            &self.signals_folder,
        )
        .on_input(Message::SignalsFolderChanged)
        .size(text_size::SMALL)
        .width(Length::Fill);

        let flow_input = text_input(
            "Optional: order-flow file or folder; empty looks beside the candles",
            &self.flow_path,
        )
        .on_input(Message::FlowPathChanged)
        .size(text_size::SMALL)
        .width(Length::Fill);

        let scan_status: Element<'_, Message> = if self.scanning {
            small("Looking for candle files...")
        } else if let Some(message) = self.folder_error() {
            text(message.to_owned())
                .size(text_size::SMALL)
                .style(danger_text)
                .into()
        } else if self.datasets.is_empty() {
            small("No dataset found yet. Enter the folder and press Find data.")
        } else {
            small(format!("Found {} dataset(s).", self.datasets.len()))
        };

        let dataset_pick = pick_list(
            self.datasets.clone(),
            self.selected.clone(),
            Message::DatasetPicked,
        )
        .placeholder("Find data first")
        .text_size(text_size::SMALL)
        .width(Length::Fill);

        let cost_field = |name: &'static str,
                          value: &'_ str,
                          on_input: fn(String) -> Message,
                          error: Option<String>| {
            let mut field_row = row![
                container(label(name)).width(Length::Fixed(180.0)),
                text_input("5", value)
                    .on_input(on_input)
                    .size(text_size::SMALL)
                    .width(Length::Fixed(90.0)),
            ]
            .spacing(8);
            if let Some(message) = error {
                field_row = field_row.push(text(message).size(text_size::SMALL).style(danger_text));
            }
            field_row
        };
        let costs = column![
            cost_field(
                "Fee per side (bps)",
                &self.fee,
                Message::FeeChanged,
                self.fee_error(),
            ),
            cost_field(
                "Slippage per side (bps)",
                &self.slippage,
                Message::SlippageChanged,
                self.slippage_error(),
            ),
        ]
        .spacing(4);

        let run_ready = self.selected.is_some() && self.grid_error().is_none();
        let run_button = button(text("Run research").size(text_size::SMALL))
            .on_press_maybe(run_ready.then_some(Message::RunPressed));
        let cancel_button = button(text("Cancel").size(text_size::SMALL))
            .on_press_maybe(running.then_some(Message::CancelPressed));
        let can_save =
            matches!(&self.run, RunState::Finished(f) if f.run.is_some()) && !self.saving;
        let save_button = button(text("Save report").size(text_size::SMALL))
            .on_press_maybe(can_save.then_some(Message::SaveReport));
        let actions = row![run_button, cancel_button, save_button].spacing(8);
        let settings = self.settings_view();
        let export = self
            .export
            .view(&self.export_context())
            .map(Message::Export);

        let mut body = column![
            small(
                "Choose the folder that holds your candle files, for example the user_data folder of your algotrading checkout. Strategy results use the holdout period only, chart signals use every candle. Both are after costs.",
            ),
            label("Data folder"),
            folder_input,
            label("Exported strategy signals folder (optional)"),
            signals_input,
            label("Order-flow data (optional)"),
            flow_input,
            scan_status,
            label("Dataset"),
            dataset_pick,
            costs,
            settings,
            export,
            actions,
        ]
        .spacing(6)
        .width(Length::Fill);

        if let Some(status) = &self.save_status {
            body = body.push(match status {
                Ok((first, second)) => text(format!(
                    "Report saved: {} and {}",
                    first.display(),
                    second.display()
                ))
                .size(text_size::SMALL)
                .style(success_text),
                Err(message) => text(message.clone())
                    .size(text_size::SMALL)
                    .style(danger_text),
            });
        }

        body = body.push(match &self.run {
            RunState::Idle => small("Results appear here after a run."),
            RunState::Running { step } => small(format!("Working: {step}")),
            RunState::Cancelled => small("Run cancelled. Nothing from it was kept."),
            RunState::Failed(message) => text(message.clone())
                .size(text_size::SMALL)
                .style(danger_text)
                .into(),
            RunState::Finished(finished) => {
                let marks = self.trade_marks_section(&finished.results.rows);
                finished_view(&finished.results, marks)
            }
        });

        scrollable(body.padding([0, 14]))
            .width(Length::Fill)
            .height(Length::Fixed(BODY_HEIGHT))
            .into()
    }
}

/// Pick list choices: "None", then every row that has trades.
fn mark_choices(rows: &[ResultRow]) -> Vec<MarkChoice> {
    let none = MarkChoice {
        row: None,
        label: "None".to_owned(),
    };
    std::iter::once(none)
        .chain(
            rows.iter()
                .enumerate()
                .filter(|(_, row)| row.trades > 0)
                .map(|(index, row)| MarkChoice {
                    row: Some(index),
                    label: format!("{} · {} trades", ellipsize(&row.title(), 40), row.trades),
                }),
        )
        .collect()
}

fn manual_lines(run: &LabRun, row: usize, manual: &[ManualTrade]) -> Vec<String> {
    let Some((label, trades)) = run.holdout_trades(row) else {
        return vec!["This strategy has no trades to compare.".to_owned()];
    };
    let config = &run.report.run_config;
    match compare_with_manual(
        label,
        trades,
        config.timeframe.to_milliseconds(),
        config.position_notional,
        run.report.holdout_window,
        manual,
        RUN_SEED,
        || false,
    ) {
        Ok(comparison) => comparison.lines(),
        Err(error) => vec![error.to_string()],
    }
}

fn trade_marks_line(marks: &TradeMarks) -> String {
    let period = marks
        .date_range()
        .and_then(|(first, last)| {
            Some(format!(
                "{} to {}",
                first.format_utc("%Y-%m-%d")?,
                last.format_utc("%Y-%m-%d")?
            ))
        })
        .unwrap_or_else(|| "dates unknown".to_owned());
    let future = if marks.looks_ahead {
        " This strategy uses future data."
    } else {
        ""
    };
    let count = marks.marks.len();
    let noun = if count == 1 { "trade" } else { "trades" };
    format!(
        "Showing {}: {count} {noun}, {period}. Simulated on past data, not real trades. Colours show the result after fees and slippage, before funding.{future}",
        marks.strategy,
    )
}

/// What the open charts do with the picked trades, one line each.
fn trade_marks_status(marks: &TradeMarks, targets: Option<MarkTargets>) -> Vec<String> {
    let targets = targets.unwrap_or_default();
    let mut lines = Vec::new();
    if targets.charts == 0 {
        let market = if marks.market == MarketKind::Spot {
            "spot"
        } else {
            "perp"
        };
        lines.push(format!(
            "No live chart matches. Open a {} {market} {} candlestick chart to see these trades.",
            marks.symbol, marks.timeframe,
        ));
        return lines;
    }
    let plural = if targets.charts == 1 { "" } else { "s" };
    lines.push(format!("Shown on {} open chart{plural}.", targets.charts));
    if targets.short_history {
        lines.push(
            "The history of a matching chart does not reach every trade. Scroll back or load more history."
                .to_owned(),
        );
    }
    if targets.other_venue {
        lines.push(format!(
            "The candles behind these trades come from {}, not from this chart's exchange.",
            marks.venue,
        ));
    }
    lines
}

impl ResearchLab {
    /// The "Show trades on chart" pick list and what it shows, under the results table.
    fn trade_marks_section<'a>(&self, rows: &[ResultRow]) -> Element<'a, Message> {
        let selected = self.mark_pick.clone().unwrap_or_else(|| MarkChoice {
            row: None,
            label: "None".to_owned(),
        });
        let mut section = column![
            label("Show trades on chart"),
            pick_list(
                mark_choices(rows),
                Some(selected),
                Message::TradeMarksPicked
            )
            .text_size(text_size::SMALL)
            .width(Length::Fill),
        ]
        .spacing(4)
        .width(Length::Fill);
        if let Some(marks) = &self.trade_marks {
            section = section.push(small(trade_marks_line(marks)));
            for line in trade_marks_status(marks, self.mark_targets) {
                section = section.push(small(line));
            }
        }
        let compared = self.manual_pick.clone().unwrap_or_else(|| MarkChoice {
            row: None,
            label: "None".to_owned(),
        });
        section = section.push(label("Compare with your paper trades")).push(
            pick_list(mark_choices(rows), Some(compared), Message::ManualPicked)
                .text_size(text_size::SMALL)
                .width(Length::Fill),
        );
        for line in &self.manual_lines {
            section = section.push(small(line.clone()));
        }
        section.into()
    }
}

impl ResearchLab {
    /// Collapsed by default. Opened, it shows the mode, the family switches,
    /// the lists and the count.
    fn settings_view(&self) -> Element<'_, Message> {
        let toggle = button(
            text(if self.settings_open {
                "Strategy settings: hide"
            } else {
                "Strategy settings: show"
            })
            .size(text_size::SMALL),
        )
        .on_press(Message::SettingsToggled);
        let mut section = column![toggle].spacing(6).width(Length::Fill);
        if !self.settings_open {
            return section.into();
        }

        let mode = self.grid.use_default_settings;
        section = section.push(
            pick_list(
                vec![GridMode::Default, GridMode::Own],
                Some(if mode {
                    GridMode::Default
                } else {
                    GridMode::Own
                }),
                Message::GridModePicked,
            )
            .text_size(text_size::SMALL)
            .width(Length::Fill),
        );

        if !mode {
            for family in [
                GridFamily::Crossover,
                GridFamily::Momentum,
                GridFamily::Reversion,
                GridFamily::OrderBlock,
            ] {
                section = section.push(
                    checkbox(family.enabled(&self.grid))
                        .label(family.name())
                        .on_toggle(move |on| Message::GridFamilyToggled(family, on))
                        .size(text_size::SMALL),
                );
                for field in GridField::ALL.into_iter().filter(|f| f.family() == family) {
                    if !family.enabled(&self.grid) {
                        continue;
                    }
                    let mut field_row = row![
                        container(label(field.rules().name)).width(Length::Fixed(200.0)),
                        text_input("12, 24, 48", &self.grid_text[field as usize])
                            .on_input(move |text| Message::GridFieldChanged(field, text))
                            .size(text_size::SMALL)
                            .width(Length::Fixed(150.0)),
                    ]
                    .spacing(8);
                    if let Some(message) = self.grid_field_error(field) {
                        field_row =
                            field_row.push(text(message).size(text_size::SMALL).style(danger_text));
                    }
                    section = section.push(field_row);
                }
            }
        }

        let count_line: Element<'_, Message> = if self.grid_field_error_any() {
            text("Fix the field marked in red before running.")
                .size(text_size::SMALL)
                .style(danger_text)
                .into()
        } else {
            match self.grid.count() {
                Ok(count) => small(format!(
                    "{count} {} will be tested",
                    if count == 1 { "setting" } else { "settings" }
                )),
                Err(error) => text(error.to_string())
                    .size(text_size::SMALL)
                    .style(danger_text)
                    .into(),
            }
        };
        section
            .push(count_line)
            .push(small(GRID_CORRECTION_TEXT))
            .into()
    }

    fn grid_field_error_any(&self) -> bool {
        GridField::ALL
            .iter()
            .any(|&field| self.grid_field_error(field).is_some())
    }
}

fn signals_table<'a>(study: &SignalStudy) -> Element<'a, Message> {
    let percent = |value: Option<f64>| match value {
        Some(value) => format!("{}%", fmt_num(Some(value * 100.0), 1)),
        None => "n/a".to_owned(),
    };
    let header = table_row(
        SIGNAL_COLUMNS
            .iter()
            .map(|(name, portion)| {
                cell(
                    (*name).to_owned(),
                    *portion,
                    crate::style::text_color::muted,
                    Wrapping::Word,
                )
            })
            .collect(),
    );
    let mut body = column![header].spacing(4);
    for signal in &study.rows {
        let measured = !matches!(
            signal.verdict,
            SignalVerdict::NeedsTrades | SignalVerdict::NeedsFlow
        );
        let count = |value: usize| {
            if measured {
                value.to_string()
            } else {
                "n/a".to_owned()
            }
        };
        let style: fn(&Theme) -> text::Style = match signal.verdict {
            SignalVerdict::BeatsRandom => success_text,
            SignalVerdict::NoEdge => plain,
            _ => crate::style::text_color::muted,
        };
        let values = [
            signal.label.clone(),
            count(signal.signals),
            count(signal.trades),
            percent(signal.win_rate),
            percent(signal.random_win_rate),
            fmt_num(signal.net_bps, 1),
            fmt_num(signal.random_net_bps, 1),
            fmt_num(signal.corrected_p, 3),
            signal.verdict.label().to_owned(),
        ];
        body = body.push(table_row(
            values
                .into_iter()
                .zip(SIGNAL_COLUMNS)
                .map(|(value, (_, portion))| cell(value, portion, style, Wrapping::None))
                .collect(),
        ));
    }
    body.into()
}

fn finished_view<'a>(results: &ResultsView, marks: Element<'a, Message>) -> Element<'a, Message> {
    let gaps = format!(
        "{} gaps ({} missing bars)",
        results.gaps, results.missing_bars
    );
    let mut section = column![
        small(format!(
            "{}, {} · {} · {} bars · {} · source: {}",
            results.pair,
            results.timeframe,
            results.period,
            results.bars,
            gaps,
            source_name(&results.source),
        )),
        label("Chart signals (all candles)"),
        small(results.chart_signals.summary()),
        signals_table(&results.chart_signals),
        label("Strategies (holdout)"),
        results_table(results),
        marks,
    ]
    .spacing(6)
    .width(Length::Fill);

    section = section.push(label(
        "Walk-forward (picked on the past year, traded the next month)",
    ));
    if results.walk_lines.is_empty() {
        section = section.push(small("Not run. The data may be too short or too large."));
    }
    for line in &results.walk_lines {
        section = section.push(small(line.clone()));
    }

    section = section.push(label("Order-flow confirmation (holdout)"));
    section = section.push(small(results.flow_note.clone()));
    for line in &results.flow_lines {
        section = section.push(small(line.clone()));
    }

    section = section.push(label("Combination of strategies (holdout, equal weight)"));
    section = section.push(small(results.combination_note.clone()));
    for line in results
        .combination_members
        .iter()
        .chain(&results.combination_summary)
    {
        section = section.push(small(line.clone()));
    }
    section = section.push(small(
        "Strategies that move together add little. Low correlation means one loses on days the other gains.",
    ));

    section = section.push(label("Factor analysis (holdout, daily)"));
    for line in &results.factor_lines {
        section = section.push(small(line.clone()));
    }
    section = section.push(small(
        "Alpha is the return left after the market move and volatility changes. A t-value above 2 would be the interesting case.",
    ));

    section = section.push(label("Parameter stability (in sample)"));
    for line in &results.stability_lines {
        section = section.push(small(line.clone()));
    }
    section = section.push(small(
        "A plateau means nearby settings work too, so the result does not hinge on one lucky setting. An isolated peak suggests it does.",
    ));

    section = section.push(label("Strategy settings tested"));
    for line in &results.settings_lines {
        section = section.push(small(line.clone()));
    }

    section = section.push(label("Best settings by family (in sample only)"));
    if results.rankings.is_empty() {
        section = section.push(small(
            "No family varies two or more parameters, so there is no ranking.",
        ));
    }
    for ranking in &results.rankings {
        section = section.push(small(ranking.heading.clone()));
        for row in &ranking.rows {
            section = section.push(small(format!("   {row}")));
        }
    }
    section = section.push(small(
        "These are in-sample results only. Holdout numbers are not shown here.",
    ));

    section = section.push(label("Why the picked strategy got its verdict"));
    if results.reasons.is_empty() {
        section = section.push(small("No reasons were recorded."));
    }
    for reason in &results.reasons {
        section = section.push(small(format!("• {reason}")));
    }

    if !results.skipped.is_empty() {
        section = section.push(label("Skipped files"));
        for skipped in &results.skipped {
            section = section.push(small(format!("{}: {}", skipped.file, skipped.reason)));
        }
    }

    section
        .push(small(
            "Results are after costs. Past results do not predict future ones.",
        ))
        .into()
}

impl Dashboard {
    pub fn shut_down_research(&mut self) {
        self.research_lab.shut_down();
    }

    /// Closed paper trades in the market of the research results. Only the
    /// account that trades live prices counts, never a practice account.
    pub(super) fn manual_trades(&self) -> Result<Vec<ManualTrade>, String> {
        let ticker = self
            .research_lab
            .compared_ticker()
            .ok_or("Run research first.")?;
        if !self.paper.is_live_account() {
            return Err(
                "Demo or replay data is on screen, so a practice account is in use. Switch to live data to compare your paper trades."
                    .to_owned(),
            );
        }
        let journal = self
            .desk_journal()
            .map_err(|_| "Paper trading has not started, so there are no trades to compare.")?;
        Ok(manual_trades(&journal.episodes, ticker))
    }

    /// Gives every open kline chart on a live feed the picked trades, and
    /// reports to the drawer how many charts show them. Demo and replay panes
    /// never get trade marks.
    pub(super) fn sync_research_trade_marks(&mut self) {
        let marks = self.research_lab.trade_marks();
        let first_entry = marks
            .as_deref()
            .and_then(|marks| marks.marks.first())
            .map(|mark| mark.entry_time);
        let mut targets = MarkTargets::default();

        for state in self.panes.iter_mut().map(|(_, state)| state).chain(
            self.popout
                .values_mut()
                .flat_map(|(panes, _)| panes.iter_mut().map(|(_, state)| state)),
        ) {
            let live = matches!(state.feed_source(), FeedSource::Live { .. });
            let pane::Content::Kline {
                chart: Some(chart), ..
            } = &mut state.content
            else {
                continue;
            };
            let request = if live { marks.clone() } else { None };
            chart.set_research_trade_marks(request);

            let Some(marks) = marks
                .as_deref()
                .filter(|marks| live && chart.accepts_research_trade_marks(marks))
            else {
                continue;
            };
            targets.charts += 1;
            let loaded = chart.first_loaded_time();
            if let Some(first) = first_entry
                && loaded.is_none_or(|time| time > first)
            {
                targets.short_history = true;
            }
            if chart.base_ticker_info().exchange().venue() != marks.venue {
                targets.other_venue = true;
            }
        }

        self.research_lab
            .set_mark_targets(marks.is_some().then_some(targets));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::research::TradeDirection;
    use data::research::trade_marks::TradeMark;
    use exchange::UnixMs;
    use exchange::adapter::{MarketKind, Venue};

    fn candle(symbol: &str, market: DataMarket, timeframe: Timeframe) -> CandleFile {
        CandleFile {
            path: PathBuf::from(format!("/data/{symbol}-{timeframe}.json")),
            pair: format!("{symbol}/USDT"),
            symbol: symbol.to_owned(),
            timeframe,
            market,
            size_bytes: 1,
            funding_path: None,
        }
    }

    fn found(lab: &mut ResearchLab, files: Vec<CandleFile>) {
        let generation = lab.scan_generation;
        let _ = lab.update(Message::DataFound {
            generation,
            result: Ok(files),
        });
    }

    fn result_row(
        label: &str,
        verdict: RowVerdict,
        lookahead: Option<LookaheadStatus>,
    ) -> ResultRow {
        ResultRow {
            label: label.to_owned(),
            source: RowSource::BuiltIn,
            lookahead,
            trades: 42,
            net_bps_per_trade: Some(3.25),
            ci_lower_bps: None,
            total_net_pnl: 120.5,
            max_drawdown_pct: f64::NAN,
            random_p: 0.04,
            corrected_p: 0.12,
            verdict,
            same_trades: Vec::new(),
        }
    }

    fn finished_fixture() -> FinishedRun {
        FinishedRun {
            results: ResultsView {
                walk_lines: Vec::new(),
                chart_signals: SignalStudy {
                    hold_bars: 10,
                    bars: 17_520,
                    flow_bars: 0,
                    rows: Vec::new(),
                },
                flow_note: String::new(),
                flow_lines: Vec::new(),
                pair: "BTCUSDT perp".to_owned(),
                timeframe: "1h".to_owned(),
                period: "2023-01-01 to 2024-12-31".to_owned(),
                bars: 17_520,
                gaps: 2,
                missing_bars: 5,
                source: "/data/user_data/BTCUSDT_USDT_USDT-1h-futures.json".to_owned(),
                rows: vec![
                    result_row(
                        "ema_cross_fast",
                        RowVerdict::Passed,
                        Some(LookaheadStatus::Clean),
                    ),
                    result_row(
                        "future_peek",
                        RowVerdict::LooksAhead,
                        Some(LookaheadStatus::Biased),
                    ),
                    result_row("rsi_reversion", RowVerdict::NoEdge, None),
                ],
                reasons: vec!["Corrected p is above the threshold.".to_owned()],
                skipped: vec![SkippedFile {
                    file: "broken_strategy.py".to_owned(),
                    reason: "no signal columns".to_owned(),
                }],
                combination_note: "Built from 2 strategies picked on in-sample results.".to_owned(),
                combination_members: vec!["ema_cross_fast · in sample 12.00 bps per trade · 40 holdout trades".to_owned()],
                combination_summary: vec!["Highest correlation: n/a".to_owned()],
                factor_lines: vec!["Picked strategy · alpha n/a bps a day (t n/a) · market beta n/a · R² n/a · 0 days".to_owned()],
                stability_lines: vec!["Average crossover · plateau · best ema_cross_fast at 12.00 bps · median 4.00 bps · 67% of settings positive".to_owned()],
                settings_lines: vec!["12 settings were tested.".to_owned()],
                rankings: Vec::new(),
            },
            run: None,
        }
    }

    #[test]
    fn scan_result_fills_datasets_and_counts_them() {
        let mut lab = ResearchLab {
            folder: "/data/user_data".to_owned(),
            ..Default::default()
        };
        let _ = lab.update(Message::FindData);
        assert!(lab.scanning);
        found(
            &mut lab,
            vec![
                candle("ETHUSDT", DataMarket::LinearPerp, Timeframe::H1),
                candle("BTCUSDT", DataMarket::Spot, Timeframe::H4),
            ],
        );
        assert!(!lab.scanning);
        assert_eq!(lab.datasets.len(), 2);
        assert!(lab.scan_error.is_none());
    }

    #[test]
    fn empty_scan_reports_plain_english_error() {
        let mut lab = ResearchLab {
            folder: "/data/empty".to_owned(),
            ..Default::default()
        };
        let _ = lab.update(Message::FindData);
        found(&mut lab, Vec::new());
        assert_eq!(lab.scan_error.as_deref(), Some(NO_CANDLES_TEXT));
        assert!(lab.selected.is_none());
    }

    #[test]
    fn stale_scan_result_is_ignored() {
        let mut lab = ResearchLab {
            folder: "/data/one".to_owned(),
            ..Default::default()
        };
        let _ = lab.update(Message::FindData);
        let old = lab.scan_generation;
        let _ = lab.update(Message::FindData);
        let _ = lab.update(Message::DataFound {
            generation: old,
            result: Ok(vec![candle(
                "BTCUSDT",
                DataMarket::LinearPerp,
                Timeframe::H1,
            )]),
        });
        assert!(lab.datasets.is_empty());
        assert!(lab.scanning);
    }

    #[test]
    fn default_selection_prefers_btcusdt_perp_hourly() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![
                candle("ETHUSDT", DataMarket::LinearPerp, Timeframe::H1),
                candle("BTCUSDT", DataMarket::Spot, Timeframe::H1),
                candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H4),
                candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1),
            ],
        );
        let selected = lab.selected.expect("default selection");
        assert_eq!(selected.label(), "BTCUSDT perp, 1h");
    }

    #[test]
    fn default_selection_falls_back_to_first_dataset() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("ETHUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let selected = lab.selected.expect("fallback selection");
        assert_eq!(selected.label(), "ETHUSDT perp, 1h");
    }

    #[test]
    fn invalid_costs_block_a_run() {
        for bad in ["abc", "", "-1", "100.5", "NaN", "inf"] {
            let mut lab = ResearchLab::default();
            found(
                &mut lab,
                vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
            );
            let _ = lab.update(Message::FeeChanged(bad.to_owned()));
            assert!(lab.fee_error().is_some(), "fee {bad:?} should be rejected");
            let generation_before = lab.run_generation;
            let _ = lab.update(Message::RunPressed);
            assert_eq!(lab.run_generation, generation_before, "fee {bad:?}");
            assert!(matches!(lab.run, RunState::Idle), "fee {bad:?}");
        }

        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::SlippageChanged("250".to_owned()));
        assert_eq!(lab.slippage_error().as_deref(), Some(COST_RANGE_TEXT));
        let _ = lab.update(Message::RunPressed);
        assert!(matches!(lab.run, RunState::Idle));
    }

    #[test]
    fn old_folders_file_still_loads() {
        let saved = parse_saved(br#"["/data/user_data", "/data/signals"]"#).unwrap();
        assert_eq!(saved.folder, "/data/user_data");
        assert_eq!(saved.signals_folder, "/data/signals");
        assert_eq!(saved.grid, GridSpec::default());
    }

    #[test]
    fn saved_settings_round_trip_with_the_grid() {
        let mut grid = GridSpec {
            use_default_settings: false,
            ..GridSpec::default()
        };
        grid.momentum_breakout.enabled = false;
        grid.order_block.hold = vec![6.0, 9.0];
        let saved = SavedSettings {
            flow_path: "/data/flow".to_owned(),
            folder: "/data".to_owned(),
            signals_folder: String::new(),
            grid: grid.clone(),
            export: research_export::SavedPaths::default(),
        };
        let bytes = serde_json::to_vec(&saved).unwrap();
        let loaded = parse_saved(&bytes).unwrap();
        assert_eq!(loaded.grid, grid);
        assert_eq!(loaded.folder, "/data");
    }

    #[test]
    fn settings_saved_before_the_python_section_still_load() {
        let old = br#"{"folder":"/data","signals_folder":"/signals","grid":{"use_default_settings":true}}"#;
        let loaded = parse_saved(old).expect("an older settings file loads");
        assert_eq!(loaded.folder, "/data");
        assert_eq!(loaded.export, research_export::SavedPaths::default());
    }

    #[test]
    fn invalid_settings_field_blocks_the_run() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::GridModePicked(GridMode::Own));
        let _ = lab.update(Message::GridFieldChanged(
            GridField::CrossoverFast,
            "12, abc".to_owned(),
        ));
        assert!(lab.grid_field_error(GridField::CrossoverFast).is_some());
        assert!(lab.grid_error().is_some());
        let generation_before = lab.run_generation;
        let _ = lab.update(Message::RunPressed);
        assert_eq!(lab.run_generation, generation_before);
        assert!(matches!(lab.run, RunState::Idle));

        let _ = lab.update(Message::GridFieldChanged(
            GridField::CrossoverFast,
            "12, 24".to_owned(),
        ));
        assert!(lab.grid_error().is_none());
        let _ = lab.update(Message::RunPressed);
        assert!(matches!(lab.run, RunState::Running { .. }));
    }

    #[test]
    fn grid_over_the_cap_blocks_the_run() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::GridModePicked(GridMode::Own));
        let _ = lab.update(Message::GridFamilyToggled(GridFamily::Crossover, false));
        let _ = lab.update(Message::GridFamilyToggled(GridFamily::Momentum, false));
        let _ = lab.update(Message::GridFamilyToggled(GridFamily::Reversion, false));
        let _ = lab.update(Message::GridFieldChanged(
            GridField::OrderBlockHold,
            "1-201".to_owned(),
        ));
        let error = lab.grid_error().unwrap();
        assert!(error.contains("200"), "{error}");
        let _ = lab.update(Message::RunPressed);
        assert!(matches!(lab.run, RunState::Idle));
    }

    #[test]
    fn valid_costs_start_a_run() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        assert!(lab.fee_error().is_none());
        assert!(lab.slippage_error().is_none());
        let _ = lab.update(Message::RunPressed);
        assert!(matches!(lab.run, RunState::Running { .. }));
        assert_eq!(lab.run_generation, 1);
    }

    #[test]
    fn cancelled_run_discards_its_late_result() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::RunPressed);
        let first = lab.run_generation;
        let _ = lab.update(Message::CancelPressed);
        assert!(matches!(lab.run, RunState::Cancelled));
        let _ = lab.update(Message::RunFinished {
            generation: first,
            result: Err("late failure".to_owned()),
        });
        assert!(matches!(lab.run, RunState::Cancelled));
    }

    #[test]
    fn newer_run_discards_the_superseded_result() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::RunPressed);
        let old = lab.run_generation;
        let _ = lab.update(Message::RunPressed);
        let new = lab.run_generation;
        assert_ne!(old, new);

        let _ = lab.update(Message::RunFinished {
            generation: old,
            result: Err("superseded".to_owned()),
        });
        assert!(matches!(lab.run, RunState::Running { .. }));

        let _ = lab.update(Message::RunFinished {
            generation: new,
            result: Err("current".to_owned()),
        });
        match &lab.run {
            RunState::Failed(message) => assert_eq!(message, "current"),
            other => panic!("expected the current failure, got {other:?}"),
        }
    }

    #[test]
    fn progress_from_a_stale_run_is_ignored() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::RunPressed);
        let _ = lab.update(Message::RunProgress {
            generation: 0,
            step: "old step".to_owned(),
        });
        match &lab.run {
            RunState::Running { step } => assert_eq!(step, "Starting"),
            other => panic!("expected running, got {other:?}"),
        }
    }

    #[test]
    fn failed_run_shows_its_error_and_keeps_inputs() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        let _ = lab.update(Message::RunPressed);
        let generation = lab.run_generation;
        let _ = lab.update(Message::RunFinished {
            generation,
            result: Err(run_error_text(&WorkbenchError::Data(
                DatasetIoError::NoData("empty".to_owned()),
            ))),
        });
        assert!(matches!(lab.run, RunState::Failed(_)));
        assert!(lab.selected.is_some());
        let _ = lab.view();
    }

    #[test]
    fn view_renders_empty_running_finished_and_error_states() {
        let mut lab = ResearchLab::default();
        let _ = lab.view();

        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        lab.run = RunState::Running {
            step: "Judging built-in candidates".to_owned(),
        };
        let _ = lab.view();

        lab.run = RunState::Finished(Box::new(finished_fixture()));
        let _ = lab.view();

        lab.run = RunState::Failed("The candle file could not be read.".to_owned());
        let _ = lab.view();

        lab.run = RunState::Cancelled;
        let _ = lab.view();

        lab.scan_error = Some(NO_CANDLES_TEXT.to_owned());
        let _ = lab.view();
    }

    #[test]
    fn results_view_rendering_handles_undefined_numbers() {
        assert_eq!(fmt_num(None, 1), "n/a");
        assert_eq!(fmt_num(Some(f64::NAN), 3), "n/a");
        assert_eq!(fmt_num(Some(f64::INFINITY), 2), "n/a");
        assert_eq!(fmt_num(Some(1.25), 1), "1.2");
        let fixture = finished_fixture();
        let _ = results_table(&fixture.results);
    }

    #[test]
    fn cost_parsing_accepts_the_full_range_only() {
        assert_eq!(parse_bps("0"), Ok(0.0));
        assert_eq!(parse_bps(" 100 "), Ok(100.0));
        assert!(parse_bps("100.01").is_err());
        assert!(parse_bps("-0.5").is_err());
        assert!(parse_bps("1e400").is_err());
    }

    #[test]
    fn long_strategy_names_are_shortened_with_an_ellipsis() {
        assert_eq!(ellipsize("short", 10), "short");
        let shortened = ellipsize("a_very_long_strategy_name_indeed", 10);
        assert_eq!(shortened.chars().count(), 10);
        assert!(shortened.ends_with('…'));
    }

    #[test]
    fn dataset_label_matches_the_drawer_copy() {
        let choice = DatasetChoice(candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1));
        assert_eq!(choice.to_string(), "BTCUSDT perp, 1h");
    }

    fn sample_marks(looks_ahead: bool) -> TradeMarks {
        let mark = TradeMark {
            entry_time: UnixMs::new(3_600_000),
            entry_price: 100.0,
            exit_time: UnixMs::new(7_200_000),
            exit_price: 101.0,
            exit_at_open: false,
            direction: TradeDirection::Long,
            net_bps: 4.0,
        };
        TradeMarks::new(
            "ema_cross_fast".to_owned(),
            "BTCUSDT",
            MarketKind::LinearPerps,
            Venue::Binance,
            Timeframe::H1,
            looks_ahead,
            vec![mark],
        )
    }

    #[test]
    fn trade_pick_lists_none_and_only_rows_with_trades() {
        let with_trades = result_row("ema_cross_fast", RowVerdict::Passed, None);
        let mut without = result_row("rsi_reversion", RowVerdict::NoEdge, None);
        without.trades = 0;
        let labels: Vec<String> = mark_choices(&[with_trades, without])
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(labels, ["None", "ema_cross_fast · 42 trades"]);
    }

    #[test]
    fn trade_status_says_what_is_shown_and_which_chart_to_open() {
        let marks = sample_marks(true);
        let line = trade_marks_line(&marks);
        assert!(line.contains("Showing ema_cross_fast: 1 trade, "), "{line}");
        assert!(line.contains("Simulated on past data, not real trades."));
        assert!(line.ends_with("This strategy uses future data."), "{line}");
        assert!(!trade_marks_line(&sample_marks(false)).contains("future"));

        let none = trade_marks_status(&marks, None);
        assert_eq!(
            none,
            [
                "No live chart matches. Open a BTCUSDT perp 1h candlestick chart to see these trades."
            ]
        );

        let targets = MarkTargets {
            charts: 2,
            short_history: true,
            other_venue: true,
        };
        let shown = trade_marks_status(&marks, Some(targets)).join("\n");
        assert!(shown.contains("Shown on 2 open charts."), "{shown}");
        assert!(shown.contains("does not reach every trade"), "{shown}");
        assert!(shown.contains("come from Binance"), "{shown}");
    }

    #[test]
    fn a_new_run_clears_the_trade_pick() {
        let mut lab = ResearchLab::default();
        found(
            &mut lab,
            vec![candle("BTCUSDT", DataMarket::LinearPerp, Timeframe::H1)],
        );
        lab.set_trade_marks_for_test(Some(Arc::new(sample_marks(false))));
        assert!(lab.trade_marks().is_some());

        let _ = lab.update(Message::RunPressed);
        assert!(lab.trade_marks().is_none());
        assert!(lab.mark_pick.is_none());
    }
}
