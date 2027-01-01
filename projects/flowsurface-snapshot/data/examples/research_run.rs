//! Run the offline research lab on one candle file and print the common table.
//!
//! `research_run <folder-or-file> [--pair BTCUSDT] [--tf 1h] [--seed N]
//!   [--signals DIR] [--grid file.json] [--flow FILE_OR_DIR] [--report-dir DIR]
//!   [--out run.json]`
//!
//! Progress steps go to stderr; the table and verdicts go to stdout.

use flowsurface_data::research::CostModel;
use flowsurface_data::research::dataset_io::{CandleFile, DataMarket, scan_candle_dir};
use flowsurface_data::research::grid::GridSpec;
use flowsurface_data::research::workbench::{LabJob, LabRun, RowSource, run_lab, save_run};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "usage: research_run <folder-or-file> [--pair BTCUSDT] [--tf 1h] [--seed N] [--signals DIR] [--grid file.json] [--flow FILE_OR_DIR] [--report-dir DIR] [--out run.json]";

struct Args {
    path: PathBuf,
    pair: Option<String>,
    timeframe: String,
    seed: u64,
    signals: Option<PathBuf>,
    grid: Option<PathBuf>,
    flow: Option<PathBuf>,
    report_dir: Option<PathBuf>,
    out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    let mut pair = None;
    let mut timeframe = "1h".to_owned();
    let mut seed = 42;
    let mut signals = None;
    let mut grid = None;
    let mut flow = None;
    let mut report_dir = None;
    let mut out = None;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--pair" => pair = Some(value()?.to_ascii_uppercase()),
            "--tf" => timeframe = value()?.to_ascii_lowercase(),
            "--seed" => seed = value()?.parse().map_err(|_| "--seed needs a number")?,
            "--signals" => signals = Some(PathBuf::from(value()?)),
            "--grid" => grid = Some(PathBuf::from(value()?)),
            "--flow" => flow = Some(PathBuf::from(value()?)),
            "--report-dir" => report_dir = Some(PathBuf::from(value()?)),
            "--out" => out = Some(PathBuf::from(value()?)),
            _ if path.is_none() && !arg.starts_with("--") => path = Some(PathBuf::from(&arg)),
            _ => return Err(format!("unknown argument '{arg}'\n{USAGE}")),
        }
    }
    Ok(Args {
        path: path.ok_or(USAGE)?,
        pair,
        timeframe,
        seed,
        signals,
        grid,
        flow,
        report_dir,
        out,
    })
}

/// Pick one file from a folder, preferring the futures market over spot.
fn choose(files: Vec<CandleFile>, args: &Args) -> Result<CandleFile, String> {
    let matches: Vec<CandleFile> = files
        .into_iter()
        .filter(|f| {
            f.timeframe
                .to_string()
                .eq_ignore_ascii_case(&args.timeframe)
        })
        .filter(|f| {
            args.pair
                .as_ref()
                .is_none_or(|p| f.symbol.eq_ignore_ascii_case(p))
        })
        .collect();
    let perps: Vec<&CandleFile> = matches
        .iter()
        .filter(|f| f.market == DataMarket::LinearPerp)
        .collect();
    let pool = if perps.is_empty() {
        matches.iter().collect()
    } else {
        perps
    };
    match pool.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!(
            "no {} candle file matches; try another --pair or --tf",
            args.timeframe
        )),
        many => Err(format!(
            "several files match, add --pair: {}",
            many.iter()
                .map(|f| f.symbol.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        )),
    }
}

/// A single file is looked up in its own folder, so it gets the same metadata
/// (pair, timeframe, funding file) as a folder scan.
fn resolve(args: &Args) -> Result<CandleFile, String> {
    if args.path.is_dir() {
        let files = scan_candle_dir(&args.path).map_err(|e| e.to_string())?;
        return choose(files, args);
    }
    let folder = args
        .path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let wanted = folder.join(args.path.file_name().unwrap_or_default());
    scan_candle_dir(folder)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|f| f.path == wanted)
        .ok_or_else(|| {
            format!(
                "{} is not a candle file the lab can read",
                args.path.display()
            )
        })
}

fn num(value: Option<f64>, decimals: usize) -> String {
    match value {
        Some(v) if v.is_finite() => format!("{v:.decimals$}"),
        _ => "n/a".to_owned(),
    }
}

fn print_run(run: &LabRun) {
    let report = &run.report;
    let q = &run.quality;
    println!("File: {}", run.source);
    println!("SHA-256: {}", run.source_sha256);
    println!(
        "Bars kept: {} of {} rows, {} to {}",
        q.bars_kept,
        q.rows_read,
        run.first_bar
            .format_utc("%Y-%m-%d %H:%M UTC")
            .unwrap_or_default(),
        run.last_bar
            .format_utc("%Y-%m-%d %H:%M UTC")
            .unwrap_or_default()
    );
    println!(
        "Gaps: {} ({} bars missing). Duplicates dropped: {}, conflicting: {}. Funding events: {}.",
        q.gaps.len(),
        q.missing_bars,
        q.duplicates_dropped,
        q.conflicting_duplicates,
        run.funding_events
    );
    println!(
        "Costs per side: {} bps fee, {} bps slippage. Position {}. Holdout {} to {} ({} bars). * marks the in-sample pick.",
        report.costs.fee_bps_per_side,
        report.costs.slippage_bps_per_side,
        report.run_config.position_notional,
        report
            .holdout_window
            .start
            .format_utc("%Y-%m-%d")
            .unwrap_or_default(),
        report
            .holdout_window
            .end
            .format_utc("%Y-%m-%d")
            .unwrap_or_default(),
        report.holdout_window.bar_count
    );
    println!(
        "  {:<46} {:<8} {:>6} {:>9} {:>9} {:>11} {:>7} {:>8} {:>10}  Verdict",
        "Strategy",
        "Source",
        "Trades",
        "Net bps",
        "CI low",
        "Total PnL",
        "Max DD",
        "Random p",
        "Corr. p"
    );
    let picked_at = report.selected_candidate_index;
    let mut builtin = 0usize;
    for row in &run.rows {
        let star = if row.source == RowSource::BuiltIn {
            let mark = if builtin == picked_at { '*' } else { ' ' };
            builtin += 1;
            mark
        } else {
            ' '
        };
        let source = match row.source {
            RowSource::BuiltIn => "built-in",
            RowSource::Python => "python",
        };
        println!(
            "{star} {:<46} {:<8} {:>6} {:>9} {:>9} {:>11.2} {:>6.1}% {:>8.4} {:>10.4}  {}",
            row.title(),
            source,
            row.trades,
            num(row.net_bps_per_trade, 2),
            num(row.ci_lower_bps, 2),
            row.total_net_pnl,
            row.max_drawdown_pct * 100.0,
            row.random_p,
            row.corrected_p,
            row.verdict.label()
        );
    }
    println!();
    println!(
        "Picked in sample: {}",
        run.rows
            .iter()
            .filter(|r| r.source == RowSource::BuiltIn)
            .nth(picked_at)
            .map_or("n/a", |r| r.label.as_str())
    );
    println!(
        "Picked verdict: {}",
        run.rows
            .iter()
            .filter(|r| r.source == RowSource::BuiltIn)
            .nth(picked_at)
            .map_or("n/a", |r| r.verdict.label())
    );
    for reason in &run.picked.verdict.reasons {
        println!("  - {reason}");
    }
    match &run.walk_forward {
        Some(w) => println!(
            "Walk-forward: {} windows, out-of-sample {} bps per trade, positive windows {}.",
            w.windows.len(),
            num(w.oos_expectancy_bps, 2),
            num(w.positive_window_share.map(|s| s * 100.0), 1)
        ),
        None => println!("Walk-forward: not run."),
    }
    for walk in &run.python_walk_forward {
        println!(
            "Walk-forward, {} ({} files): out-of-sample {} bps per trade over {} trades.",
            walk.family,
            walk.settings.len(),
            num(walk.report.oos_expectancy_bps, 2),
            walk.report.oos_trades.len()
        );
    }
    println!("Chart signals: {}", run.chart_signals.summary());
    for row in &run.chart_signals.rows {
        println!(
            "  {:<28} {:>6} signals {:>6} trades  win {:>5}% (random {:>5}%)  net {:>8} bps (random {:>8})  corr. p {:>6}  {}",
            row.label,
            row.signals,
            row.trades,
            num(row.win_rate.map(|w| w * 100.0), 1),
            num(row.random_win_rate.map(|w| w * 100.0), 1),
            num(row.net_bps, 2),
            num(row.random_net_bps, 2),
            num(row.corrected_p, 3),
            row.verdict.label()
        );
    }
    println!("Order flow: {}", run.flow_note);
    for item in &run.skipped {
        println!("Skipped: {} ({})", item.file, item.reason);
    }
    println!("Past results do not predict future ones.");
}

/// A grid file names the families it wants tested; the others stay off.
fn grid_from_file(text: &str) -> Result<GridSpec, serde_json::Error> {
    let file: serde_json::Value = serde_json::from_str(text)?;
    let mut grid: GridSpec = serde_json::from_value(file.clone())?;
    let listed = |family: &str| file.get(family).is_some();
    if !listed("use_default_settings") {
        grid.use_default_settings = false;
    }
    grid.average_crossover.enabled &= listed("average_crossover");
    grid.momentum_breakout.enabled &= listed("momentum_breakout");
    grid.mean_reversion.enabled &= listed("mean_reversion");
    grid.order_block.enabled &= listed("order_block");
    Ok(grid)
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let candles = resolve(&args)?;
    let grid = match &args.grid {
        None => GridSpec::default(),
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            grid_from_file(&text)
                .map_err(|e| format!("{} is not a valid grid: {e}", path.display()))?
        }
    };
    let job = LabJob {
        candles,
        signals_dir: args.signals.clone(),
        // Same fee, slippage and funding placeholder as the default research run.
        costs: CostModel::new(5.0, 5.0, 1.0, 0.0).map_err(|e| e.to_string())?,
        seed: args.seed,
        grid,
        flow: args.flow.clone(),
    };
    let started = Instant::now();
    let run = run_lab(&job, |step| eprintln!("  {step}"), || false).map_err(|e| e.to_string())?;
    let elapsed = started.elapsed();
    print_run(&run);
    println!("Researched in {:.2} s.", elapsed.as_secs_f64());
    if let Some(dir) = &args.report_dir {
        let (markdown, json) = save_run(&run, dir).map_err(|e| e.to_string())?;
        println!("Report written to {}", markdown.display());
        println!("JSON written to {}", json.display());
    }
    if let Some(out) = &args.out {
        let text = serde_json::to_string_pretty(&run).map_err(|e| e.to_string())?;
        std::fs::write(out, text).map_err(|e| format!("could not write {}: {e}", out.display()))?;
        println!("Run JSON written to {}", out.display());
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
