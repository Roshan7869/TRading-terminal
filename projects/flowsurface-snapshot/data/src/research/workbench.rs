//! One complete research run on real data: load candles and funding, judge the
//! built-in candidates and any exported Python strategies on the same untouched
//! holdout, and collect the evidence in one report.

use super::dataset_io::{CandleFile, DataQuality, DatasetIoError};
use super::lab::{LabReport, WalkForwardReport};
use super::signals::{ExitModel, LookaheadStatus, SignalError, SignalHoldoutReport};
use super::{CostModel, ResearchError, ResearchReport};
use exchange::UnixMs;
use serde::Serialize;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct LabJob {
    pub candles: CandleFile,
    /// Folder of files written by `scripts/algotrading/export_signals.py`.
    pub signals_dir: Option<PathBuf>,
    pub costs: CostModel,
    pub seed: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkbenchError {
    #[error(transparent)]
    Data(#[from] DatasetIoError),
    #[error(transparent)]
    Research(#[from] ResearchError),
    #[error(transparent)]
    Signals(#[from] SignalError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RowSource {
    BuiltIn,
    Python,
}

/// Conclusion shown for one strategy. Ordered from worst to best evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RowVerdict {
    /// The strategy file reads future candles, so its numbers prove nothing.
    LooksAhead,
    /// The look-ahead check did not run.
    Unchecked,
    TooFewTrades,
    NoEdge,
    /// Every gate passed. Still only evidence from past data.
    Passed,
}

/// One line of the results table. All figures are holdout only, after costs.
#[derive(Debug, Clone, Serialize)]
pub struct ResultRow {
    pub label: String,
    pub source: RowSource,
    pub lookahead: Option<LookaheadStatus>,
    pub trades: usize,
    pub net_bps_per_trade: Option<f64>,
    /// Lower bound of the 95% interval of `net_bps_per_trade`.
    pub ci_lower_bps: Option<f64>,
    pub total_net_pnl: f64,
    pub max_drawdown_pct: f64,
    pub random_p: f64,
    /// Holm-corrected over every row of this run.
    pub corrected_p: f64,
    pub verdict: RowVerdict,
}

#[derive(Debug, Clone, Serialize)]
pub struct SignalRun {
    pub file: String,
    pub exit_model: ExitModel,
    pub holdout: SignalHoldoutReport,
    pub lab: LabReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedFile {
    pub file: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LabRun {
    pub pair: String,
    pub timeframe: String,
    pub source: String,
    pub source_sha256: String,
    pub quality: DataQuality,
    pub first_bar: UnixMs,
    pub last_bar: UnixMs,
    pub funding_events: usize,
    pub rows: Vec<ResultRow>,
    /// Built-in candidate search, unchanged and auditable.
    pub report: ResearchReport,
    /// Full evidence for the built-in candidate picked on in-sample data.
    pub picked: LabReport,
    pub walk_forward: Option<WalkForwardReport>,
    pub python: Vec<SignalRun>,
    pub skipped: Vec<SkippedFile>,
}
