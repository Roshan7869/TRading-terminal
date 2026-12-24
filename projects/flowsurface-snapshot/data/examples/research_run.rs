//! Run the offline research lab on a candle file or folder and print the results.
//!
//! `research_run <folder-or-file> [--pair BTCUSDT] [--tf 1h] [--seed N] [--out report.json]`

use flowsurface_data::research::dataset_io::{
    CandleFile, DataMarket, LoadedCandles, default_run_config, expectancy_bps, load_candles,
    scan_candle_dir, strategy_label, verdict,
};
use flowsurface_data::research::{ResearchReport, run_research};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "usage: research_run <folder-or-file> [--pair BTCUSDT] [--tf 1h] [--seed N] [--out report.json]";

struct Args {
    path: PathBuf,
    pair: Option<String>,
    timeframe: String,
    seed: u64,
    out: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    let mut pair = None;
    let mut timeframe = "1h".to_owned();
    let mut seed = 42;
    let mut out = None;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--pair" => pair = Some(value()?.to_ascii_uppercase()),
            "--tf" => timeframe = value()?.to_ascii_lowercase(),
            "--seed" => seed = value()?.parse().map_err(|_| "--seed needs a number")?,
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

fn date(time: exchange::UnixMs) -> String {
    time.format_utc("%Y-%m-%d %H:%M UTC")
        .map_or_else(|| time.as_u64().to_string(), |d| d.to_string())
}

fn print_quality(loaded: &LoadedCandles) {
    let q = &loaded.quality;
    let bars = &loaded.dataset.bars;
    println!("File: {}", loaded.source);
    println!("SHA-256: {}", loaded.source_sha256);
    println!(
        "Bars kept: {} of {} rows, {} to {}",
        q.bars_kept,
        q.rows_read,
        date(bars[0].time),
        date(bars[bars.len() - 1].time)
    );
    println!(
        "Gaps: {} ({} bars missing). Duplicates dropped: {}, conflicting: {}.",
        q.gaps.len(),
        q.missing_bars,
        q.duplicates_dropped,
        q.conflicting_duplicates
    );
    println!(
        "Invalid dropped: {}, out of order: {}, off grid: {}, zero volume: {}, volume capped: {}, unfinished last bar dropped: {}.",
        q.invalid_dropped,
        q.out_of_order,
        q.off_grid,
        q.zero_volume_bars,
        q.volume_capped,
        if q.incomplete_last_dropped {
            "yes"
        } else {
            "no"
        }
    );
}

fn print_results(report: &ResearchReport) {
    let notional = report.run_config.position_notional;
    println!(
        "Costs per side: {} bps fee and {} bps slippage, plus {} bps a day funding placeholder. Position size {notional}.",
        report.costs.fee_bps_per_side,
        report.costs.slippage_bps_per_side,
        report.costs.funding_bps_per_day,
    );
    println!(
        "Holdout: {} to {} ({} bars). * marks the in-sample pick.",
        date(report.holdout_window.start),
        date(report.holdout_window.end),
        report.holdout_window.bar_count
    );
    println!(
        "  {:<48} {:>7} {:>9} {:>11} {:>8} {:>9} {:>11}  Verdict",
        "Strategy", "Trades", "Net bps", "Total PnL", "Max DD", "Random p", "Corrected p"
    );
    for c in &report.candidates {
        let m = &c.holdout_metrics;
        println!(
            "{} {:<48} {:>7} {:>9.2} {:>11.2} {:>7.1}% {:>9.4} {:>11.4}  {}",
            if c.candidate_index == report.selected_candidate_index {
                '*'
            } else {
                ' '
            },
            strategy_label(&c.params),
            m.trade_count,
            expectancy_bps(m.net_expectancy, notional),
            m.total_net_pnl,
            m.max_drawdown_pct * 100.0,
            c.random_entry_baseline.empirical_p_value,
            c.multiple_test.adjusted_p_value,
            verdict(c)
        );
    }
    println!("Past results do not predict future ones.");
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let path = if args.path.is_dir() {
        let files = scan_candle_dir(&args.path).map_err(|e| e.to_string())?;
        choose(files, &args)?.path
    } else {
        args.path.clone()
    };
    let started = std::time::Instant::now();
    let loaded = load_candles(&path, None).map_err(|e| e.to_string())?;
    let load_time = started.elapsed();
    print_quality(&loaded);
    let started = std::time::Instant::now();
    let config = default_run_config(&loaded.dataset, args.seed);
    let report = run_research(&loaded.dataset, &config).map_err(|e| e.to_string())?;
    print_results(&report);
    println!(
        "Loaded in {:.2} s, researched in {:.2} s.",
        load_time.as_secs_f64(),
        started.elapsed().as_secs_f64()
    );
    if let Some(out) = &args.out {
        let json = report.to_json_pretty().map_err(|e| e.to_string())?;
        std::fs::write(out, json).map_err(|e| format!("could not write {}: {e}", out.display()))?;
        println!("Report written to {}", out.display());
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
