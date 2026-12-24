//! Find past stretches of one candle file that look like the stretch ending at a chosen bar.
//!
//! `similar_setups <candle file> [--window N] [--horizon N] [--matches N]
//!   [--end YYYY-MM-DDTHH:MM] [--seed N]`
//!
//! The query ends at the given bar (default: the last bar). Prints the matches,
//! what followed them and the random-stretch baseline.

use exchange::UnixMs;
use flowsurface_data::research::dataset_io::load_candles;
use flowsurface_data::research::similar::{SimilarReport, SimilarSpec, find_similar};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

const USAGE: &str = "usage: similar_setups <candle file> [--window N] [--horizon N] [--matches N] [--end YYYY-MM-DDTHH:MM] [--seed N]";

struct Args {
    path: PathBuf,
    spec: SimilarSpec,
    end: Option<String>,
    seed: u64,
}

fn number(text: &str, flag: &str) -> Result<usize, String> {
    text.parse()
        .map_err(|_| format!("{flag} needs a whole number, got '{text}'"))
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut path = None;
    let mut spec = SimilarSpec::default();
    let mut end = None;
    let mut seed = 42;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--window" => spec.window = number(&value()?, &arg)?,
            "--horizon" => spec.horizon = number(&value()?, &arg)?,
            "--matches" => spec.matches = number(&value()?, &arg)?,
            "--end" => end = Some(value()?),
            "--seed" => seed = value()?.parse().map_err(|_| "--seed needs a number")?,
            _ if path.is_none() && !arg.starts_with("--") => path = Some(PathBuf::from(&arg)),
            _ => return Err(format!("unknown argument '{arg}'\n{USAGE}")),
        }
    }
    Ok(Args {
        path: path.ok_or(USAGE)?,
        spec,
        end,
        seed,
    })
}

fn parse_time(text: &str) -> Result<UnixMs, String> {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M")
        .map(|dt| UnixMs::new(dt.and_utc().timestamp_millis() as u64))
        .map_err(|_| format!("--end needs YYYY-MM-DDTHH:MM, got '{text}'"))
}

fn stamp(time: UnixMs) -> String {
    time.format_utc("%Y-%m-%d %H:%M").unwrap_or_default()
}

fn print_report(report: &SimilarReport, spec: SimilarSpec, source: &str) {
    println!("File: {source}");
    println!(
        "Query: {} to {} ({} bars), outcome over the next {} bars",
        stamp(report.query_start),
        stamp(report.query_end),
        spec.window,
        spec.horizon
    );
    println!("Past windows compared: {}", report.candidates);
    println!();
    println!(
        "  {:>3}  {:<16}  {:<16}  {:>9}  {:>10}",
        "#", "Start", "End", "Distance", "Fwd bps"
    );
    for (i, m) in report.matches.iter().enumerate() {
        println!(
            "  {:>3}  {:<16}  {:<16}  {:>9.4}  {:>+10.1}",
            i + 1,
            stamp(m.start),
            stamp(m.end),
            m.distance,
            m.forward_bps
        );
    }
    println!();
    println!(
        "Matches: mean {:+.1} bps, median {:+.1} bps, rises {:.0}%",
        report.mean_forward_bps,
        report.median_forward_bps,
        report.up_share * 100.0
    );
    println!(
        "All past windows: mean {:+.1} bps, rises {:.0}%",
        report.base_mean_forward_bps,
        report.base_up_share * 100.0
    );
    println!(
        "p-value (two-sided, 2000 random draws): {:.4}",
        report.p_value
    );
    println!();
    println!("{}", report.summary);
    println!("Past results do not predict future ones.");
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    let loaded = load_candles(&args.path, None).map_err(|e| e.to_string())?;
    let dataset = &loaded.dataset;
    let end_index = match &args.end {
        Some(text) => {
            let time = parse_time(text)?;
            dataset
                .bars
                .partition_point(|bar| bar.time <= time)
                .checked_sub(1)
                .ok_or_else(|| format!("--end {text} is before the first bar"))?
        }
        None => dataset.bars.len().saturating_sub(1),
    };

    let started = Instant::now();
    let report = find_similar(dataset, end_index, args.spec, args.seed, || false)
        .map_err(|e| e.to_string())?;
    let elapsed = started.elapsed();

    print_report(&report, args.spec, &loaded.source);
    eprintln!("Search took {:.1} ms", elapsed.as_secs_f64() * 1_000.0);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}
