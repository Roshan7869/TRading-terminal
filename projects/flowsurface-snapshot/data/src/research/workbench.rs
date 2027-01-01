//! One complete research run on real data: load candles and funding, judge the
//! built-in candidates and any exported Python strategies on the same untouched
//! holdout, and collect the evidence in one report.

use super::chart_signals::{SignalStudy, measure_chart_signals};
use super::dataset_io::{
    CandleFile, DataMarket, DataQuality, DatasetIoError, FundingPoint, default_run_config,
    expectancy_bps, load_candles, load_funding, scanner_price_step, strategy_label,
};
use super::flow::{FlowReport, FlowSeries, find_flow, flow_report, load_flow};
use super::grid::{GridError, GridSpec};
use super::lab::{
    Combination, CombinationCandidate, FactorAnalysis, FamilyStability, LabConfig, LabInput,
    LabReport, MAX_MEMBERS, TableRow, Verdict, WalkForwardReport, WalkForwardSpec,
    build_combination, build_lab_report, factors_of, family_stability, net_bps_per_trade,
    walk_forward, with_actual_funding,
};
use super::signals::{
    ExitModel, LookaheadStatus, SignalError, SignalHeader, SignalHoldoutReport, SignalSet,
    evaluate_signals, evaluate_signals_holdout,
};
use super::signals_walk::{SignalWalkForward, walk_forward_signals};
use super::stats::{
    BootstrapKind, ConfidenceInterval, StatsError, bootstrap_mean_ci, default_mean_block,
};
use super::{
    CandidateReport, CostModel, MultipleTestCorrectionMethod, PerformanceMetrics, ResearchDataset,
    ResearchError, ResearchReport, ResearchRunConfig, SimulatedTrade, StrategyParams,
    apply_multiple_test_correction, run_research_interruptible, summarize_trades,
};
use exchange::{Timeframe, UnixMs};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct LabJob {
    pub candles: CandleFile,
    /// Folder of files written by `scripts/algotrading/export_signals.py`.
    pub signals_dir: Option<PathBuf>,
    pub costs: CostModel,
    pub seed: u64,
    /// Which strategy settings to test.
    pub grid: GridSpec,
    /// Order-flow file or folder. `None` looks for the algotrading CVD file
    /// that belongs to the candles.
    pub flow: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkbenchError {
    #[error(transparent)]
    Data(#[from] DatasetIoError),
    #[error(transparent)]
    Grid(#[from] GridError),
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

impl RowVerdict {
    /// Plain-English label for tables and reports.
    pub fn label(self) -> &'static str {
        match self {
            Self::LooksAhead => "Uses future data",
            Self::Unchecked => "Not checked for future data",
            Self::TooFewTrades => "Too few trades",
            Self::NoEdge => "No edge shown",
            Self::Passed => "Passed every check",
        }
    }
}

/// One line of the results table. All figures are holdout only, after costs.
#[derive(Debug, Clone, Serialize)]
pub struct ResultRow {
    pub label: String,
    /// Other strategies that made exactly the same trades. They are one idea,
    /// so they share this row and count as one test.
    pub same_trades: Vec<String>,
    pub source: RowSource,
    pub lookahead: Option<LookaheadStatus>,
    pub trades: usize,
    pub net_bps_per_trade: Option<f64>,
    /// Lower bound of the 95% interval of `net_bps_per_trade`.
    pub ci_lower_bps: Option<f64>,
    pub total_net_pnl: f64,
    /// Fraction of capital, so 0.05 is 5%.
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
    /// Walk-forward over the Python exports: first the choice among all clean
    /// files, then the choice among the settings of each strategy.
    pub python_walk_forward: Vec<SignalWalkForward>,
    /// Entries confirmed by order flow against those it contradicts.
    pub flow: Option<FlowReport>,
    /// The flow result in one sentence, or why there is none.
    pub flow_note: String,
    /// The chart's order-flow signals traded over every loaded candle.
    pub chart_signals: SignalStudy,
    /// Equal-weight combination of up to eight strategies picked in sample.
    pub combination: Option<Combination>,
    /// Why there is no combination, or how the one above was made.
    pub combination_note: String,
    /// Factor analysis of the picked built-in strategy, holdout only.
    pub picked_factors: FactorAnalysis,
    /// One entry per built-in strategy family, in-sample only.
    pub parameter_stability: Vec<FamilyStability>,
    /// Best in-sample settings per family that varies two or more parameters.
    pub rankings: Vec<FamilyRanking>,
    /// Holdout trades of every row with actual funding, as the rows count them.
    #[serde(skip)]
    pub row_trades: Vec<Vec<SimulatedTrade>>,
    /// Changed Python parameters that altered no signal, so nothing was learned.
    pub setting_notes: Vec<String>,
    /// The grid the run was asked to test.
    pub grid: GridSpec,
    /// Settings actually tested, after drops and duplicates removed.
    pub settings_tested: usize,
    pub python: Vec<SignalRun>,
    pub skipped: Vec<SkippedFile>,
}

/// Name of the walk-forward that chooses among every clean Python file.
const ALL_PYTHON: &str = "All Python strategies";

impl LabRun {
    /// Label and holdout trades of one row, on the same costs as the row.
    pub fn holdout_trades(&self, row: usize) -> Option<(&str, &[SimulatedTrade])> {
        let label = self.rows.get(row)?.label.as_str();
        Some((label, self.row_trades.get(row)?))
    }
}

/// Most rows shown per family in the in-sample ranking.
const RANKING_ROWS: usize = 10;

/// Random comparisons per chart signal.
const CHART_SIGNAL_TRIALS: usize = 1_000;
/// Significance level for the corrected p-value.
const ALPHA: f64 = 0.05;
/// Random baselines per tested strategy. The smallest reachable p-value is
/// `1 / (trials + 1)`, so trials must grow with the number of strategies or
/// nothing could survive the correction, however strong.
const BASELINE_TRIALS_PER_STRATEGY: usize = 40;
/// Signal files for the chosen market read per run; more are listed as skipped.
const MAX_SIGNAL_FILES: usize = 500;
/// Above this many bars walk-forward is skipped (for example 5m data of two years).
const WALK_FORWARD_MAX_BARS: usize = 500_000;
const WALK_FORWARD_TRAIN_DAYS: usize = 365;
const WALK_FORWARD_TEST_DAYS: usize = 30;

/// Runs the whole lab on one candle file: built-in search, Python exports,
/// walk-forward, and one verdict per row after a common multiple-test correction.
///
/// `progress` receives short plain-English steps. `should_cancel` is checked
/// between steps and inside every long computation.
pub fn run_lab(
    job: &LabJob,
    mut progress: impl FnMut(&str),
    mut should_cancel: impl FnMut() -> bool,
) -> Result<LabRun, WorkbenchError> {
    let mut skipped = Vec::new();
    let lab_defaults = LabConfig::default();
    let min_trades = lab_defaults.min_trades;

    progress("Reading candles");
    checkpoint(&mut should_cancel)?;
    let loaded = load_candles(&job.candles.path, None)?;
    let dataset = &loaded.dataset;
    let bars = &dataset.bars;

    let funding: Vec<FundingPoint> = match &job.candles.funding_path {
        None => Vec::new(),
        Some(path) => {
            progress("Reading funding");
            load_funding(path).unwrap_or_else(|error| {
                skipped.push(SkippedFile {
                    file: file_label(path),
                    reason: error.to_string(),
                });
                Vec::new()
            })
        }
    };
    let funding_pairs: Vec<(UnixMs, f64)> = funding.iter().map(|p| (p.time, p.rate)).collect();

    let mut config = default_run_config(dataset, job.seed);
    config.costs = job.costs;
    config.candidate_grid = job.grid.settings(scanner_price_step(dataset))?;
    let settings_tested = config.candidate_grid.len();
    let mut sets = Vec::new();
    if let Some(dir) = &job.signals_dir {
        progress("Reading signal files");
        let (paths, listing) = list_signal_files(dir)?;
        skipped.extend(listing);
        let mut other = 0usize;
        let mut beyond = 0usize;
        for path in paths {
            checkpoint(&mut should_cancel)?;
            // The first line names the market, so exports for other pairs are
            // set aside without reading them. An unreadable first line goes to
            // the full loader, which reports the reason.
            if let Some((pair, timeframe)) = SignalSet::peek_market(&path)
                && !same_market(&pair, &timeframe, &job.candles, dataset.timeframe)
            {
                other += 1;
                continue;
            }
            if sets.len() == MAX_SIGNAL_FILES {
                beyond += 1;
                continue;
            }
            let file = file_label(&path);
            match SignalSet::load(&path) {
                Ok(set) => {
                    let header = set.header();
                    if same_market(
                        &header.pair,
                        &header.timeframe,
                        &job.candles,
                        dataset.timeframe,
                    ) {
                        sets.push((file, set));
                    } else {
                        other += 1;
                    }
                }
                Err(error) => skipped.push(SkippedFile {
                    file,
                    reason: error.to_string(),
                }),
            }
        }
        if beyond > 0 {
            skipped.push(SkippedFile {
                file: "signals folder".to_owned(),
                reason: format!(
                    "{beyond} more files beyond the limit of {MAX_SIGNAL_FILES} were not read"
                ),
            });
        }
        if other > 0 {
            skipped.push(SkippedFile {
                file: "other pairs or timeframes".to_owned(),
                reason: format!(
                    "{other} {} for other pairs or timeframes",
                    if other == 1 { "file is" } else { "files are" }
                ),
            });
        }
    }

    config.random_baseline_trials = config
        .random_baseline_trials
        .max(BASELINE_TRIALS_PER_STRATEGY * (config.candidate_grid.len() + sets.len()));

    progress(&format!(
        "Testing {} built-in strategies",
        config.candidate_grid.len()
    ));
    let report = run_research_interruptible(dataset, &config, &mut should_cancel)?.report;
    let picked_candidate = report.selected_candidate().ok_or_else(|| {
        ResearchError::ReportIntegrityViolation("no in-sample selected candidate".to_owned())
    })?;
    let picked_index = report.selected_candidate_index;
    let notional = config.position_notional;

    // Built-in candidates first, then each Python file on its own. Members are
    // chosen from this pool, so a file is never hidden by a twin it shares
    // holdout trades with.
    let funded = |trades: &[SimulatedTrade]| {
        with_actual_funding(dataset, trades, config.costs, notional, &funding_pairs)
    };
    let mut pool: Vec<CombinationCandidate> = report
        .candidates
        .iter()
        .map(|c| CombinationCandidate {
            label: strategy_label(&c.params),
            eligible: true,
            in_sample: c
                .in_sample_metrics
                .as_ref()
                .map_or_else(Vec::new, |m| funded(&m.trades)),
            holdout: funded(&c.holdout_metrics.trades),
        })
        .collect();

    let names: Vec<String> = sets.iter().map(|(_, set)| set_name(set)).collect();
    let mut python: Vec<Replayed> = Vec::new();
    let mut clean: Vec<CleanSet> = Vec::new();
    for (file, set) in sets {
        checkpoint(&mut should_cancel)?;
        progress(&format!("Replaying {}", set.header().strategy));
        let result = evaluate_signals_holdout(
            dataset,
            &set,
            config.costs,
            config.initial_capital,
            config.position_notional,
            &config.holdout,
            &config.calendar,
            ExitModel::StrategyRules,
            job.seed,
            config.random_baseline_trials,
            &mut should_cancel,
        );
        match result {
            Ok(holdout) => {
                // The file name is only needed when two files hold one strategy.
                let name = set_name(&set);
                let label = if names.iter().filter(|n| **n == name).count() > 1 {
                    format!("{name} ({file})")
                } else {
                    name
                };
                // Only a clean file can be judged on its in-sample trades.
                let in_sample = if holdout.lookahead == LookaheadStatus::Clean {
                    match evaluate_signals(
                        dataset,
                        &set,
                        config.costs,
                        config.initial_capital,
                        config.position_notional,
                        report.in_sample_window,
                        ExitModel::StrategyRules,
                        &mut should_cancel,
                    ) {
                        Ok(trades) => Some(trades),
                        Err(SignalError::Research(ResearchError::Cancelled)) => {
                            return Err(ResearchError::Cancelled.into());
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                };
                let entry = CombinationCandidate {
                    label: label.clone(),
                    eligible: in_sample.is_some(),
                    in_sample: in_sample.as_deref().map_or_else(Vec::new, funded),
                    holdout: funded(&holdout.holdout.trades),
                };
                if holdout.lookahead == LookaheadStatus::Clean {
                    clean.push(CleanSet {
                        label: label.clone(),
                        in_sample_bps: in_sample_bps(&entry, notional, min_trades),
                        set,
                    });
                }
                pool.push(entry);
                let twin = python.iter_mut().find(|run| {
                    !holdout.holdout.trades.is_empty()
                        && run.holdout.lookahead == holdout.lookahead
                        && run.holdout.holdout.trades == holdout.holdout.trades
                });
                match twin {
                    Some(run) => run.same_trades.push(label),
                    None => python.push(Replayed {
                        label,
                        file,
                        holdout,
                        same_trades: Vec::new(),
                    }),
                }
            }
            Err(SignalError::Research(ResearchError::Cancelled)) => {
                return Err(ResearchError::Cancelled.into());
            }
            Err(error) => skipped.push(SkippedFile {
                file,
                reason: error.to_string(),
            }),
        }
    }

    // One common trial list: every row's holdout trades, so DSR, PBO and SPA
    // count every strategy tried.
    let builtin_trades: Vec<Vec<SimulatedTrade>> = report
        .candidates
        .iter()
        .map(|c| c.holdout_metrics.trades.clone())
        .collect();
    let mut trials = builtin_trades.clone();
    // A strategy that sees the future is no trial: it would win every split and
    // distort DSR, PBO and SPA for the honest ones.
    trials.extend(
        python
            .iter()
            .filter(|run| run.holdout.lookahead == LookaheadStatus::Clean)
            .map(|run| run.holdout.holdout.trades.clone()),
    );

    // Holm over the raw random-entry p-values of every row.
    let raw: Vec<f64> = report
        .candidates
        .iter()
        .map(|c| c.random_entry_baseline.empirical_p_value)
        .chain(
            python
                .iter()
                .map(|run| run.holdout.baseline.empirical_p_value),
        )
        .collect();
    let corrected =
        apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::HolmBonferroni);

    let window = report.holdout_window;
    let lab_config = LabConfig {
        window_start: Some(window.start),
        window_end: Some(window.end),
        ..lab_defaults
    };
    let judge = Judge {
        dataset,
        costs: job.costs,
        notional,
        capital: config.initial_capital,
        seed: job.seed,
        trials: &trials,
        funding: &funding_pairs,
        config: lab_config,
    };

    // Walk-forward first, so the long run is not interrupted by a skip message.
    let candles_name = file_label(&job.candles.path);
    let (walk_forward_report, python_walk_forward) = if bars.len() > WALK_FORWARD_MAX_BARS {
        skipped.push(SkippedFile {
            file: candles_name,
            reason: format!(
                "walk-forward skipped: {} bars is more than the {WALK_FORWARD_MAX_BARS} bar limit",
                bars.len()
            ),
        });
        (None, Vec::new())
    } else {
        progress("Walk-forward test");
        let built_in = run_walk_forward(dataset, &config, &mut should_cancel)?;
        progress("Walk-forward test of the Python strategies");
        let python = walk_python(dataset, &config, &clean, &mut skipped, &mut should_cancel)?;
        (built_in, python)
    };

    progress(&format!(
        "Judging {}",
        strategy_label(&picked_candidate.params)
    ));
    let picked = judge.run(&picked_candidate.holdout_metrics.trades, &mut should_cancel)?;

    let mut rows = Vec::with_capacity(raw.len());
    let mut row_trades = Vec::with_capacity(raw.len());
    for (index, candidate) in report.candidates.iter().enumerate() {
        checkpoint(&mut should_cancel)?;
        let metrics = &judge.funded(&candidate.holdout_metrics);
        row_trades.push(metrics.trades.clone());
        let p = corrected[index];
        let label = strategy_label(&candidate.params);
        let trades = &candidate.holdout_metrics.trades;
        let mut lab = (index == picked_index).then(|| picked.clone());
        let mut ci = match &lab {
            Some(l) => ci_from_lab(l),
            None => bootstrap_lower(
                &trade_returns_bps(&metrics.trades, notional),
                job.seed,
                &mut should_cancel,
            )?,
        };
        // Only rows that could pass are worth a full report.
        let quick = p < ALPHA
            && metrics.net_expectancy > 0.0
            && ci.is_some_and(|v| v > 0.0)
            && metrics.trade_count >= min_trades;
        if lab.is_none() && quick {
            progress(&format!("Judging {label}"));
            let built = judge.run(trades, &mut should_cancel)?;
            ci = ci_from_lab(&built);
            lab = Some(built);
        }
        let passed = p < ALPHA
            && metrics.net_expectancy > 0.0
            && ci.is_some_and(|v| v > 0.0)
            && lab
                .as_ref()
                .is_some_and(|l| l.verdict.verdict == Verdict::Pass);
        let verdict = if metrics.trade_count < min_trades {
            RowVerdict::TooFewTrades
        } else if passed {
            RowVerdict::Passed
        } else {
            RowVerdict::NoEdge
        };
        rows.push(ResultRow {
            label,
            same_trades: Vec::new(),
            source: RowSource::BuiltIn,
            lookahead: None,
            trades: metrics.trade_count,
            net_bps_per_trade: (metrics.trade_count > 0)
                .then(|| expectancy_bps(metrics.net_expectancy, notional)),
            ci_lower_bps: ci,
            total_net_pnl: metrics.total_net_pnl,
            max_drawdown_pct: metrics.max_drawdown_pct,
            random_p: candidate.random_entry_baseline.empirical_p_value,
            corrected_p: p,
            verdict,
        });
    }

    let mut python_runs = Vec::with_capacity(python.len());
    for (offset, run) in python.into_iter().enumerate() {
        let Replayed {
            label,
            file,
            holdout,
            same_trades,
        } = run;
        checkpoint(&mut should_cancel)?;
        progress(&format!("Judging {}", holdout.strategy));
        let lab = judge.run(&holdout.holdout.trades, &mut should_cancel)?;
        let p = corrected[report.candidates.len() + offset];
        let ci = ci_from_lab(&lab);
        let metrics = &judge.funded(&holdout.holdout);
        row_trades.push(metrics.trades.clone());
        let passed = p < ALPHA
            && metrics.net_expectancy > 0.0
            && ci.is_some_and(|v| v > 0.0)
            && lab.verdict.verdict == Verdict::Pass;
        let verdict = match holdout.lookahead {
            LookaheadStatus::Biased => RowVerdict::LooksAhead,
            LookaheadStatus::Unchecked => RowVerdict::Unchecked,
            LookaheadStatus::Clean if metrics.trade_count < min_trades => RowVerdict::TooFewTrades,
            LookaheadStatus::Clean if passed => RowVerdict::Passed,
            LookaheadStatus::Clean => RowVerdict::NoEdge,
        };
        rows.push(ResultRow {
            label,
            same_trades,
            source: RowSource::Python,
            lookahead: Some(holdout.lookahead),
            trades: metrics.trade_count,
            net_bps_per_trade: (metrics.trade_count > 0)
                .then(|| expectancy_bps(metrics.net_expectancy, notional)),
            ci_lower_bps: ci,
            total_net_pnl: metrics.total_net_pnl,
            max_drawdown_pct: metrics.max_drawdown_pct,
            random_p: holdout.baseline.empirical_p_value,
            corrected_p: p,
            verdict,
        });
        python_runs.push(SignalRun {
            file,
            exit_model: holdout.exit_model,
            holdout,
            lab,
        });
    }

    checkpoint(&mut should_cancel)?;
    progress("Building the combination");
    let (combination, combination_note) = match build_combination(
        dataset,
        report.holdout_window,
        notional,
        config.initial_capital,
        min_trades,
        &pool,
    ) {
        Ok(built) => {
            let note = format!(
                "Built from {} strategies picked on in-sample results.",
                built.members.len()
            );
            (Some(built), note)
        }
        Err(reason) => (None, reason),
    };

    checkpoint(&mut should_cancel)?;
    progress("Factor analysis of the picked strategy");
    let picked_factors = factors_of(
        dataset,
        report.holdout_window,
        notional,
        &pool[picked_index].holdout,
    );

    checkpoint(&mut should_cancel)?;
    progress("Checking parameter stability");
    let mut parameter_stability = stability_by_family(
        &report.candidates,
        &pool[..report.candidates.len()],
        notional,
        min_trades,
    );
    let mut rankings = rankings_by_family(
        &report.candidates,
        &pool[..report.candidates.len()],
        notional,
        min_trades,
    );
    let mut setting_notes = Vec::new();
    for (family, members) in setting_families(&clean) {
        setting_notes.extend(ineffective_parameters(&family, &members));
        let settings: FamilySettings = members
            .iter()
            .map(|m| (m.label.clone(), m.in_sample_bps))
            .collect();
        parameter_stability.push(family_stability(&family, &settings));
        rankings.extend(rank_python(&family, &members));
    }

    checkpoint(&mut should_cancel)?;
    progress("Checking order flow");
    let flow_series = flow_for(job, dataset);
    let (flow, flow_note) = judge_flow(
        flow_series.as_ref().map_err(Clone::clone),
        job.seed,
        &rows,
        report.candidates.len(),
        &pool,
        notional,
        &mut should_cancel,
    )?;

    checkpoint(&mut should_cancel)?;
    progress("Measuring the chart signals");
    let chart_signals = measure_chart_signals(
        dataset,
        flow_series.as_ref().ok(),
        job.costs,
        min_trades,
        CHART_SIGNAL_TRIALS,
        job.seed,
        &mut should_cancel,
    )?;

    let first_bar = bars[0].time;
    let last_bar = bars[bars.len() - 1].time;
    Ok(LabRun {
        pair: job.candles.pair.clone(),
        timeframe: dataset.timeframe.to_string(),
        source: loaded.source.clone(),
        source_sha256: loaded.source_sha256.clone(),
        quality: loaded.quality.clone(),
        first_bar,
        last_bar,
        funding_events: funding.len(),
        rows,
        report,
        picked,
        walk_forward: walk_forward_report,
        python_walk_forward,
        flow,
        flow_note,
        chart_signals,
        combination,
        combination_note,
        picked_factors,
        parameter_stability,
        rankings,
        setting_notes,
        row_trades,
        grid: job.grid.clone(),
        settings_tested,
        python: python_runs,
        skipped,
    })
}

/// One export that passed the look-ahead check.
struct CleanSet {
    label: String,
    in_sample_bps: Option<f64>,
    set: SignalSet,
}

/// Strategy name, with the changed parameters when the file is a variant.
fn set_name(set: &SignalSet) -> String {
    let header = set.header();
    match header.variant_label() {
        Some(variant) => format!("{} [{variant}]", header.strategy),
        None => header.strategy.clone(),
    }
}

/// Strategies exported with two or more settings. The code, its helpers and every
/// parameter that no variant changes must be the same.
fn setting_families(clean: &[CleanSet]) -> Vec<(String, Vec<&CleanSet>)> {
    let changed: std::collections::BTreeSet<(&str, &str)> = clean
        .iter()
        .flat_map(|item| {
            let header = item.set.header();
            header
                .variant
                .keys()
                .map(|name| (header.strategy.as_str(), name.as_str()))
        })
        .collect();
    let same_base = |a: &SignalHeader, b: &SignalHeader| {
        let kept = |header: &SignalHeader| {
            let mut params = header.params.clone();
            params.retain(|name, _| !changed.contains(&(a.strategy.as_str(), name.as_str())));
            params
        };
        a.strategy == b.strategy
            && a.strategy_sha256 == b.strategy_sha256
            && a.helper_sha256 == b.helper_sha256
            && kept(a) == kept(b)
    };
    let mut families: Vec<Vec<&CleanSet>> = Vec::new();
    for item in clean {
        match families
            .iter_mut()
            .find(|members| same_base(members[0].set.header(), item.set.header()))
        {
            Some(members) => members.push(item),
            None => families.push(vec![item]),
        }
    }
    families
        .into_iter()
        .filter(|members| {
            members.len() > 1 && members.iter().any(|m| !m.set.header().variant.is_empty())
        })
        .map(|members| (members[0].set.header().strategy.clone(), members))
        .collect()
}

fn walk_python(
    dataset: &ResearchDataset,
    config: &ResearchRunConfig,
    clean: &[CleanSet],
    skipped: &mut Vec<SkippedFile>,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Vec<SignalWalkForward>, WorkbenchError> {
    // Every slice closes its own position, so no train trade reaches the test.
    let Some(spec) = walk_forward_spec(dataset, 0) else {
        return Ok(Vec::new());
    };
    let mut groups: Vec<(String, Vec<&CleanSet>)> = Vec::new();
    if clean.len() > 1 {
        groups.push((ALL_PYTHON.to_owned(), clean.iter().collect()));
    }
    groups.extend(
        setting_families(clean)
            .into_iter()
            .map(|(name, members)| (format!("Settings of {name}"), members)),
    );
    let mut reports = Vec::with_capacity(groups.len());
    for (family, members) in groups {
        checkpoint(should_cancel)?;
        let candidates: Vec<(String, &SignalSet)> =
            members.iter().map(|m| (m.label.clone(), &m.set)).collect();
        match walk_forward_signals(
            dataset,
            &candidates,
            &family,
            config.costs,
            config.position_notional,
            ExitModel::StrategyRules,
            &config.calendar,
            &spec,
            should_cancel,
        ) {
            Ok(report) => reports.push(report),
            Err(SignalError::Research(ResearchError::Cancelled)) => {
                return Err(ResearchError::Cancelled.into());
            }
            Err(error) => skipped.push(SkippedFile {
                file: format!("walk-forward: {family}"),
                reason: error.to_string(),
            }),
        }
    }
    Ok(reports)
}

/// Parameters whose value never changed a signal or an exit rule. Often they
/// feed a custom stoploss, which the export leaves out.
fn ineffective_parameters(family: &str, members: &[&CleanSet]) -> Vec<String> {
    let variants: Vec<&SignalSet> = members
        .iter()
        .map(|m| &m.set)
        .filter(|set| !set.header().variant.is_empty())
        .collect();
    let names: std::collections::BTreeSet<&String> = variants
        .iter()
        .flat_map(|set| set.header().variant.keys())
        .collect();
    let others = |set: &SignalSet, name: &str| {
        let mut variant = set.header().variant.clone();
        variant.remove(name);
        variant
    };
    // The header holds every exit rule; blank what differs by definition.
    let rules = |set: &SignalSet| SignalHeader {
        variant: Default::default(),
        params: Default::default(),
        lookahead: members[0].set.header().lookahead.clone(),
        ..set.header().clone()
    };
    let mut notes = Vec::new();
    for name in names {
        let mut compared = 0;
        let mut changed = false;
        for (index, a) in variants.iter().enumerate() {
            // One partner per file is enough: equality carries over.
            let partner = variants[index + 1..].iter().find(|b| {
                a.header().variant.get(name) != b.header().variant.get(name)
                    && others(a, name) == others(b, name)
            });
            if let Some(b) = partner {
                compared += 1;
                changed |= a.signals() != b.signals() || rules(a) != rules(b);
            }
        }
        if compared > 0 && !changed {
            notes.push(format!(
                "{family}: changing {name} altered no signal. It may only feed a custom stoploss or another part that the export leaves out, so this run says nothing about it."
            ));
        }
    }
    notes
}

/// Best in-sample settings of one Python strategy whose variants change two or
/// more parameters.
fn rank_python(family: &str, members: &[&CleanSet]) -> Option<FamilyRanking> {
    let names: std::collections::BTreeSet<&String> = members
        .iter()
        .flat_map(|m| m.set.header().variant.keys())
        .collect();
    if names.len() < 2 {
        return None;
    }
    let mut rows: Vec<RankedSetting> = members
        .iter()
        .filter_map(|m| {
            m.in_sample_bps.map(|bps| RankedSetting {
                label: m.label.clone(),
                in_sample_bps: bps,
            })
        })
        .collect();
    rows.sort_by(|a, b| b.in_sample_bps.total_cmp(&a.in_sample_bps));
    rows.truncate(RANKING_ROWS);
    Some(FamilyRanking {
        family: family.to_owned(),
        varying_parameters: names.len(),
        rows,
    })
}

/// Order flow for the candles, or a sentence that says why there is none.
/// Binance kline CSVs carry their own taker volume, so they need no second file.
fn flow_for(job: &LabJob, dataset: &ResearchDataset) -> Result<FlowSeries, String> {
    let load = |path: &Path| load_flow(path, &job.candles.symbol, dataset.timeframe);
    match job.flow.clone().or_else(|| find_flow(&job.candles)) {
        Some(path) => {
            load(&path).map_err(|error| format!("The order-flow data could not be used: {error}"))
        }
        None => load(&job.candles.path).map_err(|_| {
            "No order-flow file was given or found, so entries were not checked against it."
                .to_owned()
        }),
    }
}

/// Splits each row's holdout trades by order flow. Rows that use future data or
/// were not checked are left out.
fn judge_flow(
    series: Result<&FlowSeries, String>,
    seed: u64,
    rows: &[ResultRow],
    built_in: usize,
    pool: &[CombinationCandidate],
    notional: f64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<(Option<FlowReport>, String), WorkbenchError> {
    let series = match series {
        Ok(series) => series,
        Err(reason) => return Ok((None, reason)),
    };
    let strategies: Vec<(String, &[SimulatedTrade])> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.trades > 0
                && row
                    .lookahead
                    .is_none_or(|status| status == LookaheadStatus::Clean)
        })
        .filter_map(|(index, row)| {
            let entry = if index < built_in {
                pool.get(index)
            } else {
                pool.iter()
                    .skip(built_in)
                    .find(|entry| entry.label == row.label)
            };
            entry.map(|entry| (row.label.clone(), entry.holdout.as_slice()))
        })
        .collect();
    let report = flow_report(series, &strategies, notional, seed, should_cancel)?;
    let note = report.summary();
    Ok((Some(report), note))
}

/// Family name for the parameter-stability table.
fn family_name(params: &StrategyParams) -> &'static str {
    match params {
        StrategyParams::MovingAverageCrossover { .. } => "Average crossover",
        StrategyParams::MomentumBreakout { .. } => "Momentum breakout",
        StrategyParams::MeanReversionZScore { .. } => "Mean reversion",
        StrategyParams::OrderBlockSignal { .. } => "Order block",
    }
}

/// Each setting's label and in-sample net bps per trade.
type FamilySettings = Vec<(String, Option<f64>)>;

/// In-sample net bps per trade of one setting. Fewer than `min_trades`
/// in-sample trades count as no value.
fn in_sample_bps(entry: &CombinationCandidate, notional: f64, min_trades: usize) -> Option<f64> {
    (entry.in_sample.len() >= min_trades)
        .then(|| net_bps_per_trade(&entry.in_sample, notional))
        .flatten()
}

/// Groups the built-in grid by family, keeping the order of first appearance.
/// Settings with fewer than `min_trades` in-sample trades count as not positive.
fn stability_by_family(
    candidates: &[CandidateReport],
    pool: &[CombinationCandidate],
    notional: f64,
    min_trades: usize,
) -> Vec<FamilyStability> {
    let mut families: Vec<(&'static str, FamilySettings)> = Vec::new();
    for (candidate, entry) in candidates.iter().zip(pool) {
        let family = family_name(&candidate.params);
        let setting = (
            entry.label.clone(),
            in_sample_bps(entry, notional, min_trades),
        );
        match families.iter_mut().find(|(name, _)| *name == family) {
            Some((_, settings)) => settings.push(setting),
            None => families.push((family, vec![setting])),
        }
    }
    families
        .iter()
        .map(|(family, settings)| family_stability(family, settings))
        .collect()
}

/// Numbers that define a setting, for counting how many a family varies.
fn parameter_values(params: &StrategyParams) -> Vec<f64> {
    match *params {
        StrategyParams::MovingAverageCrossover {
            fast_period,
            slow_period,
            hold_bars,
        } => vec![fast_period as f64, slow_period as f64, hold_bars as f64],
        StrategyParams::MomentumBreakout {
            lookback,
            threshold_bps,
            hold_bars,
        } => vec![lookback as f64, threshold_bps, hold_bars as f64],
        StrategyParams::MeanReversionZScore {
            lookback,
            entry_z,
            hold_bars,
        } => vec![lookback as f64, entry_z, hold_bars as f64],
        StrategyParams::OrderBlockSignal {
            config, hold_bars, ..
        } => vec![config.prior_range_bars as f64, hold_bars as f64],
    }
}

/// Best in-sample settings of each family that varies two or more parameters,
/// best first, at most `RANKING_ROWS` each. In sample only.
fn rankings_by_family(
    candidates: &[CandidateReport],
    pool: &[CombinationCandidate],
    notional: f64,
    min_trades: usize,
) -> Vec<FamilyRanking> {
    let mut families: Vec<(&'static str, Vec<(&CandidateReport, &CombinationCandidate)>)> =
        Vec::new();
    for (candidate, entry) in candidates.iter().zip(pool) {
        let family = family_name(&candidate.params);
        match families.iter_mut().find(|(name, _)| *name == family) {
            Some((_, members)) => members.push((candidate, entry)),
            None => families.push((family, vec![(candidate, entry)])),
        }
    }
    families
        .iter()
        .filter_map(|(family, members)| {
            let values: Vec<Vec<f64>> = members
                .iter()
                .map(|(candidate, _)| parameter_values(&candidate.params))
                .collect();
            let width = values.first().map_or(0, Vec::len);
            let varying = (0..width)
                .filter(|&column| {
                    let first = values[0][column];
                    values.iter().any(|row| row[column] != first)
                })
                .count();
            if varying < 2 {
                return None;
            }
            let mut rows: Vec<RankedSetting> = members
                .iter()
                .filter_map(|(_, entry)| {
                    in_sample_bps(entry, notional, min_trades).map(|bps| RankedSetting {
                        label: entry.label.clone(),
                        in_sample_bps: bps,
                    })
                })
                .collect();
            rows.sort_by(|a, b| b.in_sample_bps.total_cmp(&a.in_sample_bps));
            rows.truncate(RANKING_ROWS);
            Some(FamilyRanking {
                family: (*family).to_owned(),
                varying_parameters: varying,
                rows,
            })
        })
        .collect()
}

/// One Python strategy after its holdout replay.
struct Replayed {
    label: String,
    file: String,
    holdout: SignalHoldoutReport,
    same_trades: Vec<String>,
}

impl ResultRow {
    /// Name for tables, with the number of strategies that share its trades.
    pub fn title(&self) -> String {
        match self.same_trades.len() {
            0 => self.label.clone(),
            n => format!("{} +{n} same", self.label),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RankedSetting {
    pub label: String,
    pub in_sample_bps: f64,
}

/// In-sample ranking of one family's best settings.
#[derive(Debug, Clone, Serialize)]
pub struct FamilyRanking {
    pub family: String,
    /// How many parameters differ between the family's settings.
    pub varying_parameters: usize,
    pub rows: Vec<RankedSetting>,
}

/// Shared settings for every full [`LabReport`] of one run.
struct Judge<'a> {
    dataset: &'a ResearchDataset,
    costs: CostModel,
    notional: f64,
    capital: f64,
    seed: u64,
    trials: &'a [Vec<SimulatedTrade>],
    funding: &'a [(UnixMs, f64)],
    config: LabConfig,
}

impl Judge<'_> {
    /// The same trades with actual funding, so that a row's totals, interval
    /// and verdict share one cost model. The random-entry p-value stays on the
    /// flat rate: both sides hold the same long/short mix for the same time.
    fn funded(&self, metrics: &PerformanceMetrics) -> PerformanceMetrics {
        let trades = with_actual_funding(
            self.dataset,
            &metrics.trades,
            self.costs,
            self.notional,
            self.funding,
        );
        summarize_trades(metrics.scope, metrics.window, self.capital, trades)
    }

    fn run(
        &self,
        trades: &[SimulatedTrade],
        should_cancel: &mut impl FnMut() -> bool,
    ) -> Result<LabReport, WorkbenchError> {
        let input = LabInput {
            dataset: self.dataset,
            trades,
            candidate_trades: self.trials,
            costs: self.costs,
            position_notional: self.notional,
            initial_capital: self.capital,
            funding: self.funding,
            seed: self.seed,
        };
        Ok(build_lab_report(&input, &self.config, should_cancel)?)
    }
}

fn checkpoint(should_cancel: &mut impl FnMut() -> bool) -> Result<(), WorkbenchError> {
    if should_cancel() {
        Err(ResearchError::Cancelled.into())
    } else {
        Ok(())
    }
}

fn file_label(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// Every `*.jsonl` directly in `dir`, sorted. Symlinks are listed as skipped.
fn list_signal_files(dir: &Path) -> Result<(Vec<PathBuf>, Vec<SkippedFile>), WorkbenchError> {
    let io = |error: std::io::Error| DatasetIoError::Io {
        path: dir.to_path_buf(),
        reason: error.to_string(),
    };
    let mut paths = Vec::new();
    let mut skipped = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let file = file_label(&path);
        match entry.file_type() {
            Ok(kind) if kind.is_symlink() => skipped.push(SkippedFile {
                file,
                reason: "symbolic links are not read".to_owned(),
            }),
            Ok(kind) if kind.is_file() => paths.push(path),
            Ok(_) => {}
            Err(error) => skipped.push(SkippedFile {
                file,
                reason: error.to_string(),
            }),
        }
    }
    paths.sort();
    Ok((paths, skipped))
}

/// Pair, market and timeframe must match the candles. `BTC/USDT:USDT` matches
/// the `BTCUSDT` perpetual, `BTC/USDT` the spot pair.
pub(super) fn same_market(
    pair: &str,
    signal_timeframe: &str,
    candles: &CandleFile,
    timeframe: Timeframe,
) -> bool {
    let key = |text: &str| {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .collect::<String>()
            .to_ascii_uppercase()
    };
    pair.contains(':') == (candles.market == DataMarket::LinearPerp)
        && key(pair.split(':').next().unwrap_or_default()) == key(&candles.symbol)
        && signal_timeframe.eq_ignore_ascii_case(&timeframe.to_string())
}

fn hold_length(params: &StrategyParams) -> usize {
    match *params {
        StrategyParams::MovingAverageCrossover { hold_bars, .. }
        | StrategyParams::MomentumBreakout { hold_bars, .. }
        | StrategyParams::MeanReversionZScore { hold_bars, .. }
        | StrategyParams::OrderBlockSignal { hold_bars, .. } => hold_bars,
    }
}

/// Train about a year, test and step one month. `None` when the data is too
/// short for one window.
fn walk_forward_spec(dataset: &ResearchDataset, purge_bars: usize) -> Option<WalkForwardSpec> {
    let bar_ms = dataset.timeframe.to_milliseconds().max(1);
    let per_day = usize::try_from(86_400_000 / bar_ms).unwrap_or(1).max(1);
    let spec = WalkForwardSpec {
        train_bars: per_day * WALK_FORWARD_TRAIN_DAYS,
        test_bars: per_day * WALK_FORWARD_TEST_DAYS,
        step_bars: per_day * WALK_FORWARD_TEST_DAYS,
        purge_bars,
        anchored: false,
    };
    (dataset.bars.len() >= spec.train_bars + purge_bars + spec.test_bars).then_some(spec)
}

/// Walk-forward over the built-in settings, purging the longest hold.
fn run_walk_forward(
    dataset: &ResearchDataset,
    config: &ResearchRunConfig,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Option<WalkForwardReport>, WorkbenchError> {
    let purge_bars = config
        .candidate_grid
        .iter()
        .map(hold_length)
        .max()
        .unwrap_or(0);
    let Some(spec) = walk_forward_spec(dataset, purge_bars) else {
        return Ok(None);
    };
    Ok(Some(walk_forward(dataset, config, &spec, should_cancel)?))
}

fn trade_returns_bps(trades: &[SimulatedTrade], notional: f64) -> Vec<f64> {
    trades
        .iter()
        .map(|t| t.net_pnl / notional * 10_000.0)
        .collect()
}

fn ci_from_lab(lab: &LabReport) -> Option<f64> {
    lab.expectancy_ci.as_ref().map(|ci| ci.lower_bps)
}

fn interval_lower(
    result: Result<ConfidenceInterval, StatsError>,
) -> Result<Option<f64>, WorkbenchError> {
    match result {
        Ok(ci) => Ok(Some(ci.lower)),
        Err(StatsError::Cancelled) => Err(ResearchError::Cancelled.into()),
        Err(_) => Ok(None),
    }
}

/// Lower bound of net expectancy in bps: the smaller of the iid and the
/// stationary bootstrap bounds, as `build_lab_report` does.
fn bootstrap_lower(
    bps: &[f64],
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<Option<f64>, WorkbenchError> {
    let defaults = LabConfig::default();
    let mean_block = default_mean_block(bps.len());
    let iid = interval_lower(bootstrap_mean_ci(
        bps,
        BootstrapKind::Iid,
        defaults.bootstrap_resamples,
        defaults.ci_level,
        seed,
        should_cancel,
    ))?;
    let stationary = interval_lower(bootstrap_mean_ci(
        bps,
        BootstrapKind::Stationary { mean_block },
        defaults.bootstrap_resamples,
        defaults.ci_level,
        seed,
        should_cancel,
    ))?;
    Ok(iid.zip(stationary).map(|(a, b)| a.min(b)))
}

/// Writes the run as plain English Markdown. Undefined values print as "n/a".
pub fn render_markdown(run: &LabRun) -> String {
    let mut md = String::new();
    macro_rules! line {
        () => {
            md.push('\n')
        };
        ($($arg:tt)*) => {{
            md.push_str(&format!($($arg)*));
            md.push('\n');
        }};
    }

    let report = &run.report;
    let config = &report.run_config;
    let quality = &run.quality;
    let notional = config.position_notional;
    let picked_row = run
        .rows
        .iter()
        .filter(|r| r.source == RowSource::BuiltIn)
        .nth(report.selected_candidate_index);
    let python_rows: Vec<&ResultRow> = run
        .rows
        .iter()
        .filter(|r| r.source == RowSource::Python)
        .collect();

    line!(
        "# Research run: {} {}",
        cell(&run.pair),
        cell(&run.timeframe)
    );
    line!();
    line!(
        "Results use the chronological holdout only, after costs. A pass is evidence from past data, not a promise."
    );
    line!();

    line!("## Data");
    line!("- Pair: {}", cell(&run.pair));
    line!("- Timeframe: {}", cell(&run.timeframe));
    line!("- File: {}", cell(&run.source));
    line!("- SHA-256 of the file: {}", cell(&run.source_sha256));
    line!("- Dataset hash: {}", cell(report.dataset_hash.as_str()));
    line!(
        "- Period: {} to {}",
        when(run.first_bar),
        when(run.last_bar)
    );
    line!(
        "- Bars kept: {} of {} rows read",
        quality.bars_kept,
        quality.rows_read
    );
    line!(
        "- Gaps: {} ({} bars missing)",
        quality.gaps.len(),
        quality.missing_bars
    );
    line!(
        "- Dropped or changed: {} duplicates, {} conflicting duplicates, {} invalid, {} out of order, {} off grid, {} zero volume, {} with capped volume",
        quality.duplicates_dropped,
        quality.conflicting_duplicates,
        quality.invalid_dropped,
        quality.out_of_order,
        quality.off_grid,
        quality.zero_volume_bars,
        quality.volume_capped
    );
    line!(
        "- Unfinished last bar dropped: {}",
        if quality.incomplete_last_dropped {
            "yes"
        } else {
            "no"
        }
    );
    line!("- Funding events loaded: {}", run.funding_events);
    line!();

    line!("## Costs and sizing");
    line!(
        "- Fee: {} bps per side",
        num(Some(report.costs.fee_bps_per_side), 2)
    );
    line!(
        "- Slippage: {} bps per side",
        num(Some(report.costs.slippage_bps_per_side), 2)
    );
    line!(
        "- Funding placeholder: {} bps per day",
        num(Some(report.costs.funding_bps_per_day), 2)
    );
    line!(
        "- Fixed fee: {} per trade",
        num(Some(report.costs.fixed_fee_per_trade), 2)
    );
    line!("- Position notional: {}", num(Some(notional), 2));
    line!(
        "- Initial capital: {}",
        num(Some(config.initial_capital), 2)
    );
    line!("- Trading calendar: {}", cell(&report.calendar.id));
    line!(
        "- Seed: {}",
        report.seed.map_or("n/a".to_owned(), |s| s.to_string())
    );
    line!();

    line!("## Holdout");
    line!(
        "- In-sample (used to pick): {} to {}, {} bars",
        when(report.in_sample_window.start),
        when(report.in_sample_window.end),
        report.in_sample_window.bar_count
    );
    line!(
        "- Holdout (judged here): {} to {}, {} bars",
        when(report.holdout_window.start),
        when(report.holdout_window.end),
        report.holdout_window.bar_count
    );
    line!();

    line!("## Results");
    line!(
        "Holm correction over all {} rows. Sorted as in the run: built-in strategies first, then Python.",
        run.rows.len()
    );
    line!();
    line!(
        "| Strategy | Source | Trades | Net bps per trade | 95% CI lower (bps) | Total net PnL | Max drawdown | Random p | Corrected p | Verdict |"
    );
    line!("|---|---|---:|---:|---:|---:|---:|---:|---:|---|");
    for (index, row) in run.rows.iter().enumerate() {
        let mark = if row.source == RowSource::BuiltIn && index == report.selected_candidate_index {
            " (picked in sample)"
        } else {
            ""
        };
        let source = match row.source {
            RowSource::BuiltIn => "Built-in",
            RowSource::Python => "Python",
        };
        line!(
            "| {}{} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            cell(&row.title()),
            mark,
            source,
            row.trades,
            num(row.net_bps_per_trade, 2),
            num(row.ci_lower_bps, 2),
            num(Some(row.total_net_pnl), 2),
            pct(row.max_drawdown_pct),
            num(Some(row.random_p), 4),
            num(Some(row.corrected_p), 4),
            row.verdict.label()
        );
    }
    line!();

    line!("## Picked strategy");
    line!("Chosen on in-sample data by the built-in search, then judged on the holdout.");
    line!();
    if let Some(row) = picked_row {
        line!("- Strategy: {}", cell(&row.title()));
        line!("- Verdict: {}", row.verdict.label());
        line!("- Holdout trades: {}", row.trades);
    } else {
        line!("- No picked strategy.");
    }
    line!("- Reasons:");
    push_items(&mut md, &run.picked.verdict.reasons);
    line!();

    line!("## Python strategies");
    if run.python.is_empty() {
        line!("None were loaded for this pair and timeframe.");
    }
    for (signal, row) in run.python.iter().zip(python_rows.iter()) {
        let holdout = &signal.holdout;
        line!();
        line!("### {} ({})", cell(&holdout.strategy), cell(&signal.file));
        if !row.same_trades.is_empty() {
            line!(
                "- Same trades as: {}. They count as one test.",
                cell(&row.same_trades.join(", "))
            );
        }
        line!("- Verdict: {}", row.verdict.label());
        line!(
            "- Look-ahead check: {}",
            match holdout.lookahead {
                LookaheadStatus::Clean => "clean",
                LookaheadStatus::Biased => "biased, the strategy reads future candles",
                LookaheadStatus::Unchecked => "not checked",
            }
        );
        line!(
            "- Holdout trades: {} ({} long, {} short)",
            holdout.holdout.trade_count,
            holdout.long_trades,
            holdout.short_trades
        );
        line!("- Net bps per trade: {}", num(row.net_bps_per_trade, 2));
        line!("- Reasons:");
        push_items(&mut md, &signal.lab.verdict.reasons);
    }
    line!();

    line!("## Cost sensitivity (picked strategy)");
    match &run.picked.costs {
        Some(costs) => {
            line!(
                "- Break-even: {} bps per side (fee plus slippage, funding and fixed fees held). n/a means the trades lose before execution costs.",
                num(costs.break_even_bps_per_side, 2)
            );
            line!();
            line!("| Cost multiplier | Net bps per trade | Total net PnL |");
            line!("|---:|---:|---:|");
            for point in &costs.points {
                line!(
                    "| {} | {} | {} |",
                    num(Some(point.multiplier), 2),
                    num(Some(point.net_expectancy_bps), 2),
                    num(Some(point.total_net_pnl), 2)
                );
            }
        }
        None => line!("- n/a, no trades to test."),
    }
    line!();

    line!("## Actual funding effect (picked strategy)");
    match &run.picked.funding {
        None => line!("No funding series was loaded, so the constant funding model was used."),
        Some(funding) => {
            line!(
                "- Funding events in the series: {}",
                funding.events_in_series
            );
            line!("- Events charged to the trades: {}", funding.events_used);
            line!(
                "- Net bps per trade with the constant model: {}",
                num(funding.constant_model_expectancy_bps, 2)
            );
            line!(
                "- Net bps per trade with actual funding: {}",
                num(funding.actual_expectancy_bps, 2)
            );
            line!(
                "- Total actual funding (positive means paid): {}",
                num(Some(funding.total_actual_funding), 2)
            );
            line!(
                "- Funding series covers the window: {}",
                if funding.covers_window { "yes" } else { "no" }
            );
        }
    }
    line!();

    line!("## Regimes (picked strategy)");
    line!("Labels use only bars before each entry.");
    line!();
    let mut regimes = String::new();
    regime_table(&mut regimes, "Trend", &run.picked.trend_table);
    regime_table(&mut regimes, "Volatility", &run.picked.volatility_table);
    regime_table(&mut regimes, "Session", &run.picked.session_table);
    regime_table(&mut regimes, "Direction", &run.picked.direction_table);
    md.push_str(&regimes);

    line!("## Benchmark: buy and hold");
    match &run.picked.benchmark {
        Some(b) => {
            line!(
                "- Buy and hold net PnL over the window: {}",
                num(Some(b.buy_and_hold_net_pnl), 2)
            );
            line!(
                "- Strategy minus buy and hold: {}",
                num(Some(b.strategy_minus_benchmark), 2)
            );
            line!("- Correlation of daily returns: {}", num(b.correlation, 3));
        }
        None => line!("n/a"),
    }
    line!();

    line!("## Walk-forward");
    match &run.walk_forward {
        Some(w) => {
            line!("- Windows: {}", w.windows.len());
            line!(
                "- Out-of-sample expectancy: {} bps per trade",
                num(w.oos_expectancy_bps, 2)
            );
            line!(
                "- Share of test windows with a profit: {}",
                pct_opt(w.positive_window_share)
            );
            line!(
                "- Choice changes between windows: {}",
                pct_opt(w.choice_change_rate)
            );
            line!(
                "- Out-of-sample over in-sample efficiency: {}",
                num(w.efficiency, 3)
            );
        }
        None => line!("Not run. See the skipped files, or the data was too short for one window."),
    }
    line!();

    line!("## Walk-forward of the Python strategies");
    line!(
        "Each month the best performer of the year before is picked and traded for that month. Only files with a clean look-ahead check take part. The test months overlap the holdout, so this is a second view of the same data, not extra proof. Walk-forward uses the flat funding rate, not the actual one."
    );
    line!();
    if run.python_walk_forward.is_empty() {
        line!("Not run. It needs two or more clean exports and enough data for one window.");
    } else {
        line!(
            "| Choice among | Files | Windows | Trades | Out-of-sample bps per trade | Months with a profit | Choice changes |"
        );
        line!("|---|---:|---:|---:|---:|---:|---:|");
        for walk in &run.python_walk_forward {
            line!(
                "| {} | {} | {} | {} | {} | {} | {} |",
                cell(&walk.family),
                walk.settings.len(),
                walk.report.windows.len(),
                walk.report.oos_trades.len(),
                num(walk.report.oos_expectancy_bps, 2),
                pct_opt(walk.report.positive_window_share),
                pct_opt(walk.report.choice_change_rate)
            );
        }
    }
    line!();

    line!("## Chart signals (all candles)");
    line!("{}", cell(&run.chart_signals.summary()));
    line!();
    line!(
        "| Signal | Signals | Trades | Win rate | Random win rate | Net bps | Random net bps | 95% low | Chance p | Corrected p | Result |"
    );
    line!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|");
    for row in &run.chart_signals.rows {
        line!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            row.label,
            row.signals,
            row.trades,
            pct_opt(row.win_rate),
            pct_opt(row.random_win_rate),
            num(row.net_bps, 2),
            num(row.random_net_bps, 2),
            num(row.ci_lower_bps, 2),
            num(row.random_p, 4),
            num(row.corrected_p, 4),
            row.verdict.label()
        );
    }
    line!();

    line!("## Order-flow confirmation (holdout)");
    line!("{}", cell(&run.flow_note));
    line!();
    if let Some(flow) = &run.flow {
        line!(
            "Entries are split by whether aggressive buying or selling agreed with them, using only bars closed before the entry. Skipping an entry would free the strategy for a later one, so this measures what the filter knows, not the result of trading with it. The difference compares longs with longs and shorts with shorts. The test treats trades as independent; close entries share flow, so read a p-value just below 0.05 as weak."
        );
        line!();
        line!("- Data: {}", cell(&flow.source));
        line!("- {}", cell(&flow.market_note));
        line!();
        line!(
            "| Strategy | Rule | Confirmed | Against | No data | Confirmed bps | Against bps | Difference | Corrected p |"
        );
        line!("|---|---|---:|---:|---:|---:|---:|---:|---:|");
        for row in &flow.rows {
            for split in row.splits.iter().filter(|s| s.confirmed + s.against > 0) {
                line!(
                    "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                    cell(&row.label),
                    split.rule.label(),
                    split.confirmed,
                    split.against,
                    split.unknown,
                    num(split.confirmed_bps, 2),
                    num(split.against_bps, 2),
                    num(split.difference_bps, 2),
                    split
                        .corrected_p
                        .map_or("too few trades".to_owned(), |p| num(Some(p), 4))
                );
            }
        }
        line!();
    }

    line!("## Combination (holdout, equal weight)");
    line!(
        "Members are picked on in-sample results only: a clean look-ahead check, enough in-sample trades, one per identical trade list, at most {MAX_MEMBERS}. Figures below are holdout only, after costs and funding."
    );
    line!();
    line!("{}", cell(&run.combination_note));
    line!();
    if let Some(combination) = &run.combination {
        line!("| Strategy | In-sample net bps per trade | Holdout trades |");
        line!("|---|---:|---:|");
        for member in &combination.members {
            line!(
                "| {} | {} | {} |",
                cell(&member.label),
                num(member.in_sample_bps, 2),
                member.holdout_trades
            );
        }
        line!();
        line!(
            "Correlation of daily net PnL (1 means the same days move together, below 0 means they offset):"
        );
        line!();
        let header: Vec<String> = (1..=combination.members.len())
            .map(|n| n.to_string())
            .collect();
        line!("| Strategy | {} |", header.join(" | "));
        line!("|---|{}|", vec!["---:"; header.len()].join("|"));
        for (index, (member, row)) in combination
            .members
            .iter()
            .zip(&combination.correlation.values)
            .enumerate()
        {
            let cells: Vec<String> = row.iter().map(|v| num(*v, 2)).collect();
            line!(
                "| {} {} | {} |",
                index + 1,
                cell(&member.label),
                cells.join(" | ")
            );
        }
        line!();
        match &combination.highest_pair {
            Some(pair) => line!(
                "- Highest correlation: {} and {} at {}",
                cell(&pair.first),
                cell(&pair.second),
                num(Some(pair.correlation), 2)
            ),
            None => line!("- Highest correlation: n/a"),
        }
        line!(
            "- Equal-weight portfolio net PnL over the holdout: {}",
            num(Some(combination.portfolio.total_net_pnl), 2)
        );
        line!(
            "- Equal-weight portfolio maximum drawdown: {} of starting capital",
            pct(combination.portfolio.max_drawdown_pct)
        );
        line!(
            "- Days in the portfolio: {}",
            combination.portfolio.points.len()
        );
    }
    line!();

    line!("## Factor analysis (holdout, daily)");
    line!(
        "Daily net return on the market's daily return and on the change in realised volatility, using only the day before for volatility. Alpha is the return left after those factors, in bps per day. An alpha t-value below 2 in absolute size is weak evidence of a real excess return. Needs 60 days."
    );
    line!();
    line!(
        "| Strategy | Days | Alpha (bps per day) | Alpha t | Market beta | Volatility change (per bp) | R squared |"
    );
    line!("|---|---:|---:|---:|---:|---:|---:|");
    let mut factor_rows: Vec<(String, &FactorAnalysis)> =
        vec![("Picked built-in strategy".to_owned(), &run.picked_factors)];
    if let Some(combination) = &run.combination {
        factor_rows.extend(
            combination
                .members
                .iter()
                .map(|m| (m.label.clone(), &m.factors)),
        );
    }
    for (label, factors) in factor_rows {
        line!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            cell(&label),
            factors.days,
            num(factors.alpha_bps_per_day, 2),
            num(factors.alpha_t, 2),
            num(factors.market_beta, 3),
            num(factors.volatility_change_coefficient, 4),
            num(factors.r_squared, 3)
        );
    }
    line!();

    line!("## Settings tested");
    line!(
        "{} built-in settings were tested. Every one counts in the multiple-testing correction.",
        run.settings_tested
    );
    line!();
    for text in run.grid.describe() {
        line!("- {}", cell(&text));
    }
    line!();

    line!("## Parameter stability (settings tested, in-sample)");
    line!(
        "A plateau means the family's median setting is positive and at least 60% of its settings are positive. An isolated peak means one setting is positive without that. No positive settings means none is. Judged in sample only."
    );
    line!();
    line!(
        "| Family | Settings | Best setting | Best bps per trade | Median bps per trade | Positive share | Reading |"
    );
    line!("|---|---:|---|---:|---:|---:|---|");
    for family in &run.parameter_stability {
        line!(
            "| {} | {} | {} | {} | {} | {} | {} |",
            cell(&family.family),
            family.settings,
            cell(family.best_label.as_deref().unwrap_or("n/a")),
            num(family.best_in_sample_bps, 2),
            num(family.median_in_sample_bps, 2),
            pct_opt(family.positive_share),
            family.verdict.label()
        );
    }
    line!();
    for note in &run.setting_notes {
        line!("- {}", cell(note));
    }
    line!();

    line!("## Not modelled");
    let mut not_modelled = std::collections::BTreeSet::new();
    for signal in &run.python {
        for item in &signal.holdout.not_modelled {
            not_modelled.insert(format!(
                "{}: {}",
                cell(&signal.holdout.strategy),
                cell(item)
            ));
        }
    }
    if not_modelled.is_empty() {
        line!("Nothing was listed by the exported strategies.");
    }
    for item in &not_modelled {
        line!("- {item}");
    }
    line!();

    line!("## Notes and warnings");
    push_items(&mut md, &run.picked.notes);
    push_items(&mut md, &run.picked.warnings);
    line!();

    line!("## Skipped files");
    if run.skipped.is_empty() {
        line!("None.");
    } else {
        line!("| File | Reason |");
        line!("|---|---|");
        for item in &run.skipped {
            line!("| {} | {} |", cell(&item.file), cell(&item.reason));
        }
    }
    line!();

    line!("Past results do not predict future ones.");
    md
}

fn push_items(md: &mut String, items: &[String]) {
    if items.is_empty() {
        md.push_str("- None\n");
    }
    for item in items {
        md.push_str(&format!("- {}\n", cell(item)));
    }
}

fn regime_table(out: &mut String, title: &str, rows: &[TableRow]) {
    out.push_str(&format!("### {title}\n\n"));
    out.push_str("| Label | Trades | Net bps per trade | Win rate | Total net PnL |\n");
    out.push_str("|---|---:|---:|---:|---:|\n");
    for row in rows {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            cell(&row.label),
            row.trades,
            num(row.net_expectancy_bps, 2),
            pct_opt(row.win_rate),
            num(Some(row.total_net_pnl), 2)
        ));
    }
    out.push('\n');
}

/// Escapes table separators and line breaks in text that came from files.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\r', '\n'], " ")
}

fn num(value: Option<f64>, decimals: usize) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.decimals$}"),
        _ => "n/a".to_owned(),
    }
}

fn pct(value: f64) -> String {
    if value.is_finite() {
        format!("{:.1}%", value * 100.0)
    } else {
        "n/a".to_owned()
    }
}

fn pct_opt(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), pct)
}

fn when(time: UnixMs) -> String {
    time.format_utc("%Y-%m-%d %H:%M UTC")
        .unwrap_or_else(|| "n/a".to_owned())
}

/// Writes `<pair>-<timeframe>-<hash12>-<seed>.md` and `.json` into `dir`,
/// through a temporary file and a rename so a crash never leaves a half file.
pub fn save_run(run: &LabRun, dir: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    let symbol: String = run
        .pair
        .split(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let symbol = if symbol.is_empty() {
        "unknown".to_owned()
    } else {
        symbol
    };
    let hash = run.report.dataset_hash.as_str();
    let short = &hash[..hash.len().min(12)];
    let stem = format!(
        "{symbol}-{}-{short}-{}",
        run.timeframe,
        run.report.seed.unwrap_or_default()
    );
    let markdown = dir.join(format!("{stem}.md"));
    let json = dir.join(format!("{stem}.json"));
    let json_text = serde_json::to_string_pretty(run)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    write_atomic(&markdown, render_markdown(run).as_bytes())?;
    write_atomic(&json, json_text.as_bytes())?;
    Ok((markdown, json))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let temp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::research::dataset_io::DataMarket;
    use crate::research::signals::SIGNAL_SCHEMA;
    use std::sync::OnceLock;

    const START_MS: i64 = 1_704_067_200_000;
    const HOUR_MS: i64 = 3_600_000;
    const BARS: usize = 6_000;
    /// A planted entry every 6 bars. The price jumps 1% on the bar right after
    /// each entry, so the trade (held 4 bars) captures the jump. Trend-following
    /// rows mostly miss a single jump, which keeps the deflated Sharpe honest.
    const SPACING: usize = 6;
    const HOLD: usize = 4;
    const JUMP: f64 = 0.01;

    struct Rng(u64);

    impl Rng {
        fn uniform(&mut self) -> f64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as f64 / (1u64 << 53) as f64
        }

        fn gauss(&mut self) -> f64 {
            let u = self.uniform().max(1e-12);
            let v = self.uniform();
            (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * v).cos()
        }
    }

    fn planted(index: usize) -> bool {
        index >= 100 && index.is_multiple_of(SPACING) && index + HOLD + 1 < BARS
    }

    /// Hourly random walk in CSV form. With `edge`, each planted entry is followed
    /// by a 1% jump, so the signals genuinely precede moves.
    fn candle_csv(edge: bool) -> String {
        let mut rng = Rng(7);
        let mut text = String::from("date,open,high,low,close,volume\n");
        let mut open = 1000.0_f64;
        for k in 0..BARS {
            // The jumps alone would be an uptrend of several percent a day, which
            // trend-following rows would profit from. Offset them on the two bars of
            // each cycle that no trade holds (the signal bar and the exit bar), so the
            // series has no net drift and each trade keeps the full jump.
            let jump = edge && k >= 1 && planted(k - 1);
            let outside_trades = k % SPACING == 0 || k % SPACING == SPACING - 1;
            let offset = if edge && outside_trades {
                -JUMP / 2.0
            } else {
                0.0
            };
            let ret = 0.004 * rng.gauss() + offset + if jump { JUMP } else { 0.0 };
            let close = round2(open * ret.exp());
            let high = round2(open.max(close) * 1.001);
            let low = round2(open.min(close) * 0.999);
            text.push_str(&format!(
                "{},{open:.2},{high:.2},{low:.2},{close:.2},10\n",
                START_MS + k as i64 * HOUR_MS
            ));
            open = close;
        }
        text
    }

    fn round2(value: f64) -> f64 {
        (value * 100.0).round() / 100.0
    }

    fn header(strategy: &str, pair: &str, status: &str) -> String {
        serde_json::json!({
            "schema": SIGNAL_SCHEMA,
            "strategy": strategy,
            "strategy_sha256": "0".repeat(64),
            "algotrading_revision": "test",
            "pair": pair,
            "timeframe": "1h",
            "stoploss": -0.99,
            "lookahead": {"status": status},
            "not_modelled": ["order book depth"]
        })
        .to_string()
    }

    #[test]
    fn exports_for_other_markets_are_set_aside_from_their_first_line() {
        let path = std::env::temp_dir().join(format!("peek-{}.jsonl", std::process::id()));
        // Only the header is valid: a full load would report the second line.
        std::fs::write(
            &path,
            "{\"pair\": \"ETH/USDT:USDT\", \"timeframe\": \"1h\"}\nnot json\n",
        )
        .unwrap();
        assert_eq!(
            SignalSet::peek_market(&path),
            Some(("ETH/USDT:USDT".to_owned(), "1h".to_owned()))
        );
        std::fs::write(&path, "not json\n").unwrap();
        assert_eq!(SignalSet::peek_market(&path), None);
        std::fs::remove_file(&path).unwrap();
    }

    /// Entry on each planted bar, exit `HOLD` bars later: the trade enters on the
    /// next open and rides the drift.
    fn planted_signals(strategy: &str, pair: &str, status: &str) -> String {
        let mut text = header(strategy, pair, status);
        text.push('\n');
        for index in (100..BARS).filter(|&i| planted(i)) {
            let entry = START_MS + index as i64 * HOUR_MS;
            let exit = START_MS + (index as i64 + HOLD as i64) * HOUR_MS;
            text.push_str(&format!(
                "{{\"t\":{entry},\"side\":\"long\",\"kind\":\"entry\",\"tag\":\"planted\"}}\n"
            ));
            text.push_str(&format!(
                "{{\"t\":{exit},\"side\":\"long\",\"kind\":\"exit\",\"tag\":\"\"}}\n"
            ));
        }
        text
    }

    fn fixture(label: &str) -> LabJob {
        let dir = std::env::temp_dir().join(format!("workbench-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let signals = dir.join("signals");
        std::fs::create_dir_all(&signals).unwrap();
        let csv = dir.join("BTC_USDT_USDT-1h-futures.csv");
        std::fs::write(&csv, candle_csv(true)).unwrap();
        std::fs::write(
            signals.join("clean.jsonl"),
            planted_signals("Planted|Edge", "BTC/USDT:USDT", "clean"),
        )
        .unwrap();
        std::fs::write(
            signals.join("clean_copy.jsonl"),
            planted_signals("PlantedCopy", "BTC/USDT:USDT", "clean"),
        )
        .unwrap();
        std::fs::write(
            signals.join("biased.jsonl"),
            planted_signals("PlantedLeaky", "BTC/USDT:USDT", "biased"),
        )
        .unwrap();
        std::fs::write(
            signals.join("sol.jsonl"),
            planted_signals("SolEdge", "SOL/USDT:USDT", "clean"),
        )
        .unwrap();
        std::fs::write(signals.join("broken.jsonl"), "this is not json\n").unwrap();
        LabJob {
            candles: CandleFile {
                path: csv,
                pair: "BTC/USDT:USDT".to_owned(),
                symbol: "BTCUSDT".to_owned(),
                timeframe: Timeframe::H1,
                market: DataMarket::LinearPerp,
                size_bytes: 0,
                funding_path: None,
            },
            signals_dir: Some(signals),
            costs: CostModel::new(5.0, 5.0, 1.0, 0.0).unwrap(),
            seed: 42,
            grid: GridSpec::default(),
            flow: None,
        }
    }

    fn run_once(job: &LabJob) -> LabRun {
        run_lab(job, |_| {}, || false).unwrap()
    }

    pub(crate) fn shared() -> &'static (LabRun, LabJob) {
        static RUN: OnceLock<(LabRun, LabJob)> = OnceLock::new();
        RUN.get_or_init(|| {
            let job = fixture("shared");
            let run = run_once(&job);
            (run, job)
        })
    }

    fn row<'a>(run: &'a LabRun, needle: &str) -> &'a ResultRow {
        run.rows
            .iter()
            .find(|r| r.label.contains(needle))
            .unwrap_or_else(|| panic!("no row containing {needle}"))
    }

    #[test]
    fn setting_variants_get_their_own_rows_walk_and_stability() {
        let job = fixture("variants");
        let dir = job.signals_dir.clone().unwrap();
        for (value, status) in [("7", "clean"), ("9", "biased")] {
            let plain = planted_signals("Planted|Edge", "BTC/USDT:USDT", status);
            let (header, rest) = plain.split_once('\n').unwrap();
            let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
            header["variant"] = serde_json::json!({ "fast": value.parse::<u32>().unwrap() });
            // Every other signal, so that the trades differ from the plain file.
            let half: Vec<&str> = rest.lines().step_by(2).collect();
            std::fs::write(
                dir.join(format!("v{value}.jsonl")),
                format!("{header}\n{}\n", half.join("\n")),
            )
            .unwrap();
        }
        let run = run_once(&job);
        assert_eq!(
            row(&run, "[fast=7]").lookahead,
            Some(LookaheadStatus::Clean)
        );
        assert_eq!(row(&run, "[fast=9]").verdict, RowVerdict::LooksAhead);
        let family = run
            .parameter_stability
            .iter()
            .find(|f| f.family == "Planted|Edge")
            .unwrap();
        assert!(run.setting_notes.is_empty());
        // The biased variant takes no part.
        assert_eq!(family.settings, 2);
        for walk in &run.python_walk_forward {
            assert!(walk.settings.iter().all(|s| !s.contains("fast=9")));
        }
        let markdown = render_markdown(&run);
        assert!(markdown.contains("## Walk-forward of the Python strategies"));
        assert!(markdown.contains("No order-flow file was given or found"));
        assert!(markdown.contains("## Chart signals (all candles)"));
        assert!(markdown.contains("the signals that need it were not measured"));
        assert!(markdown.contains("| Liquidity sweep |"));
    }

    #[test]
    fn a_parameter_that_changes_nothing_is_named() {
        let plain = planted_signals("S", "BTC/USDT:USDT", "clean");
        let (header, rest) = plain.split_once('\n').unwrap();
        let set = |fast: u32, atr: f64, step: usize| {
            let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
            header["variant"] = serde_json::json!({ "atr": atr, "fast": fast });
            let lines: Vec<&str> = rest.lines().step_by(step).collect();
            let text = format!("{header}\n{}\n", lines.join("\n"));
            CleanSet {
                label: format!("{fast} {atr}"),
                in_sample_bps: None,
                set: SignalSet::from_reader(text.as_bytes()).unwrap(),
            }
        };
        let sets = [
            set(7, 1.5, 1),
            set(7, 2.0, 1),
            set(9, 1.5, 2),
            set(9, 2.0, 2),
        ];
        let notes = ineffective_parameters("S", &sets.iter().collect::<Vec<_>>());
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("changing atr altered no signal"));
    }

    #[test]
    fn strategies_with_the_same_trades_share_one_row_and_one_test() {
        let (run, _) = shared();
        let planted = row(run, "Planted|Edge");
        assert_eq!(planted.same_trades, ["PlantedCopy"]);
        assert_eq!(planted.title(), "Planted|Edge +1 same");
        // The biased twin has the same trades but must keep its own verdict.
        assert_eq!(row(run, "PlantedLeaky").verdict, RowVerdict::LooksAhead);
        assert!(run.rows.iter().all(|r| r.label != "PlantedCopy"));
    }

    #[test]
    fn grid_sets_the_settings_tested_and_the_correction() {
        use super::super::grid::{CrossoverGrid, MomentumGrid, OrderBlockGrid, ReversionGrid};
        let mut job = fixture("grid-count");
        job.grid = GridSpec {
            use_default_settings: false,
            average_crossover: CrossoverGrid {
                enabled: false,
                ..CrossoverGrid::default()
            },
            momentum_breakout: MomentumGrid {
                enabled: false,
                ..MomentumGrid::default()
            },
            mean_reversion: ReversionGrid {
                enabled: false,
                ..ReversionGrid::default()
            },
            order_block: OrderBlockGrid {
                enabled: true,
                hold: vec![12.0, 24.0],
            },
        };
        let run = run_once(&job);
        assert_eq!(run.settings_tested, 2);
        assert_eq!(run.report.candidates.len(), 2);
        assert_eq!(run.report.run_config.candidate_grid.len(), 2);
        for candidate in &run.report.candidates {
            assert_eq!(candidate.multiple_test.num_hypotheses, 2);
        }
        assert!(render_markdown(&run).contains("2 built-in settings were tested"));
        let json = serde_json::to_value(&run).unwrap();
        assert_eq!(json["settings_tested"], 2);
        assert_eq!(json["grid"]["use_default_settings"], false);
    }

    #[test]
    fn combination_and_stability_leave_out_the_leaky_file() {
        let (run, _) = shared();
        let combination = run
            .combination
            .as_ref()
            .unwrap_or_else(|| panic!("no combination: {}", run.combination_note));
        let labels: Vec<&str> = combination
            .members
            .iter()
            .map(|m| m.label.as_str())
            .collect();
        assert!(labels.len() >= 2, "{labels:?}");
        assert!(
            !labels.iter().any(|l| l.contains("PlantedLeaky")),
            "{labels:?}"
        );
        assert!(
            run.parameter_stability
                .iter()
                .any(|f| f.family == "Average crossover")
        );
        let json = serde_json::to_string(run).unwrap();
        assert!(!json.contains("NaN") && !json.contains("Infinity"));
        let text = render_markdown(run);
        assert!(text.contains("## Combination") && text.contains("## Parameter stability"));
        assert!(!text.contains("NaN"));
    }

    #[test]
    fn verdict_labels_are_plain_english() {
        assert_eq!(RowVerdict::LooksAhead.label(), "Uses future data");
        assert_eq!(RowVerdict::Unchecked.label(), "Not checked for future data");
        assert_eq!(RowVerdict::TooFewTrades.label(), "Too few trades");
        assert_eq!(RowVerdict::NoEdge.label(), "No edge shown");
        assert_eq!(RowVerdict::Passed.label(), "Passed every check");
    }

    #[test]
    fn biased_strategy_is_never_passed_however_good_its_numbers() {
        let (run, _) = shared();
        let biased = row(run, "PlantedLeaky");
        assert_eq!(biased.verdict, RowVerdict::LooksAhead);
        assert_eq!(biased.lookahead, Some(LookaheadStatus::Biased));
        assert!(
            biased.net_bps_per_trade.unwrap_or(0.0) > 0.0,
            "the fixture should give the biased file excellent numbers"
        );
    }

    #[test]
    fn a_biased_file_does_not_change_the_evidence_for_the_others() {
        let (with, _) = shared();
        let job = fixture("no-biased");
        std::fs::remove_file(job.signals_dir.as_ref().unwrap().join("biased.jsonl")).unwrap();
        let without = run_once(&job);
        assert_eq!(with.picked, without.picked);
        assert_eq!(with.python.len(), without.python.len() + 1);
    }

    #[test]
    fn corrected_p_uses_every_row_and_never_drops_below_raw() {
        let (run, _) = shared();
        assert_eq!(
            run.rows.len(),
            run.report.candidates.len() + run.python.len()
        );
        let raw: Vec<f64> = run.rows.iter().map(|r| r.random_p).collect();
        let expected =
            apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::HolmBonferroni);
        for (index, r) in run.rows.iter().enumerate() {
            assert!(
                r.corrected_p >= r.random_p,
                "{} corrected below raw",
                r.label
            );
            assert!(
                (r.corrected_p - expected[index]).abs() < 1e-12,
                "{}",
                r.label
            );
        }
    }

    #[test]
    fn other_pair_and_malformed_files_are_skipped() {
        let (run, _) = shared();
        assert!(
            run.skipped
                .iter()
                .any(|s| s.reason == "1 file is for other pairs or timeframes"),
            "{:?}",
            run.skipped
        );
        assert!(run.skipped.iter().any(|s| s.file == "broken.jsonl"));
        assert!(run.python.iter().all(|p| p.file != "sol.jsonl"));
        assert_eq!(run.python.len(), 2);
    }

    #[test]
    fn cancel_stops_the_run() {
        let job = fixture("cancel");
        let at_once = run_lab(&job, |_| {}, || true);
        assert!(matches!(
            at_once,
            Err(WorkbenchError::Research(ResearchError::Cancelled))
        ));
        let mut calls = 0usize;
        let midway = run_lab(
            &job,
            |_| {},
            || {
                calls += 1;
                calls > 40
            },
        );
        assert!(matches!(
            midway,
            Err(WorkbenchError::Research(ResearchError::Cancelled))
        ));
    }

    #[test]
    fn same_seed_gives_the_same_run() {
        let (run, job) = shared();
        let again = run_once(job);
        assert_eq!(
            serde_json::to_string(run).unwrap(),
            serde_json::to_string(&again).unwrap()
        );
    }

    #[test]
    fn planted_edge_in_clean_signals_can_pass() {
        let (run, _) = shared();
        let clean = run
            .python
            .iter()
            .find(|p| p.file == "clean.jsonl")
            .expect("clean file loaded");
        assert!(clean.holdout.holdout.trade_count >= 30);
        assert_eq!(
            row(run, "Planted|Edge").verdict,
            RowVerdict::Passed,
            "{:?}",
            clean.lab.verdict.reasons
        );
        assert_eq!(clean.lab.verdict.verdict, Verdict::Pass);
    }

    #[test]
    fn markdown_has_no_nan_and_escapes_pipes() {
        let (run, _) = shared();
        let md = render_markdown(run);
        assert!(!md.contains("NaN"));
        assert!(md.contains("Planted\\|Edge"));
        assert!(md.contains("Past results do not predict future ones."));
        assert!(!md.contains('\u{2014}'));
    }

    #[test]
    fn save_run_writes_both_files_with_the_expected_names() {
        let (run, _) = shared();
        let dir = std::env::temp_dir().join(format!("workbench-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (md, json) = save_run(run, &dir).unwrap();
        let hash = run.report.dataset_hash.as_str();
        let stem = format!("BTCUSDT-1h-{}-42", &hash[..12]);
        assert_eq!(
            md.file_name().unwrap().to_str().unwrap(),
            format!("{stem}.md")
        );
        assert_eq!(
            json.file_name().unwrap().to_str().unwrap(),
            format!("{stem}.json")
        );
        assert!(std::fs::read_to_string(&json).unwrap().contains("\"rows\""));
    }
}
