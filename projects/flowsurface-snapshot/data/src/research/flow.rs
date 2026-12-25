//! Order flow as a filter on entries: does the aggressive buy or sell volume on
//! the signal candle lean with each simulated trade?

use super::dataset_io::{
    CandleFile, DatasetIoError, FLOW_COLUMNS, MAX_ROWS, RawRow, expectancy_bps, extension,
    io_error, read_bounded, read_rows_with,
};
use super::{
    MultipleTestCorrectionMethod, ResearchError, SimulatedTrade, SplitMix64, TradeDirection,
    apply_multiple_test_correction,
};
use exchange::{Timeframe, UnixMs};
use std::path::{Path, PathBuf};

const MAX_FLOW_FILES: usize = 400;
const PERMUTATIONS: usize = 5_000;
/// Smallest group size at which a permutation p-value is reported.
const MIN_GROUP_TRADES: usize = 30;
const DAY_MS: u64 = 86_400_000;
const ALPHA: f64 = 0.05;
const MARKET_NOTE_SPOT_CVD: &str = "Taker volumes come from Binance spot trades (the algotrading CVD script). If the candles are perpetual futures, the flow is from a different market.";

/// Aggressive buy and sell volume of one bar, in base coin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlowBar {
    pub time: UnixMs,
    pub buy: f64,
    pub sell: f64,
}

/// Order flow bars on one timeframe grid, sorted by time with unique times.
#[derive(Debug, Clone, PartialEq)]
pub struct FlowSeries {
    bars: Vec<FlowBar>,
    pub source: String,
    pub market_note: String,
    pub timeframe: Timeframe,
    /// Rows that were unreadable, off the grid, negative, non-finite or repeated.
    pub dropped_rows: u64,
}

impl FlowSeries {
    pub fn bars(&self) -> &[FlowBar] {
        &self.bars
    }

    pub fn first(&self) -> Option<UnixMs> {
        self.bars.first().map(|b| b.time)
    }

    pub fn last(&self) -> Option<UnixMs> {
        self.bars.last().map(|b| b.time)
    }

    fn step(&self) -> u64 {
        self.timeframe.to_milliseconds()
    }

    fn bar_at(&self, time: u64) -> Option<&FlowBar> {
        self.bars
            .binary_search_by_key(&time, |b| b.time.as_u64())
            .ok()
            .and_then(|i| self.bars.get(i))
    }
}

/// Which bars count as the signal for a trade. Both are read from the bars
/// before the entry, never the entry bar itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
pub enum FlowRule {
    /// The signal candle alone: buy above sell for a long, sell above buy for a short.
    CandleDelta,
    /// The 24 hours ending with the signal candle, every bar of which must be present.
    DayDelta,
}

impl FlowRule {
    pub fn label(self) -> &'static str {
        match self {
            Self::CandleDelta => "signal candle",
            Self::DayDelta => "last 24 hours",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Confirmed,
    Against,
    Unknown,
}

/// Result of splitting one strategy's trades by one flow rule. Means are in
/// net basis points of the position size.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct FlowSplit {
    pub rule: FlowRule,
    pub confirmed: usize,
    pub against: usize,
    pub unknown: usize,
    pub confirmed_bps: Option<f64>,
    pub against_bps: Option<f64>,
    /// Confirmed minus against among trades of the same direction, averaged over
    /// both directions. Not the plain difference of the two means above.
    pub difference_bps: Option<f64>,
    pub p_value: Option<f64>,
    pub corrected_p: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FlowRow {
    pub label: String,
    pub splits: Vec<FlowSplit>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FlowReport {
    pub source: String,
    pub market_note: String,
    pub first: Option<UnixMs>,
    pub last: Option<UnixMs>,
    pub bars: usize,
    pub rows: Vec<FlowRow>,
    /// Number of p-values that were corrected together.
    pub tested: usize,
}

impl FlowReport {
    /// One plain sentence on what the flow test found.
    pub fn summary(&self) -> String {
        let days = match (self.first, self.last) {
            (Some(a), Some(b)) => b.as_u64().saturating_sub(a.as_u64()) as f64 / DAY_MS as f64,
            _ => 0.0,
        };
        if self.tested == 0 {
            return format!(
                "The flow data covers only {days:.0} days, and no strategy has at least {MIN_GROUP_TRADES} trades in both the confirmed and the against group, so nothing could be tested."
            );
        }
        let benefit = self
            .rows
            .iter()
            .flat_map(|row| row.splits.iter())
            .filter(|s| {
                s.corrected_p.is_some_and(|p| p < ALPHA)
                    && s.difference_bps.is_some_and(|d| d > 0.0)
            })
            .count();
        format!(
            "Of {} flow splits that could be tested, {benefit} show a benefit for entries confirmed by order flow at 0.05 after Holm correction; the flow data covers {days:.0} days.",
            self.tested
        )
    }
}

fn is_cvd_name(path: &Path, symbol: &str, timeframe: Timeframe) -> bool {
    path.file_stem().and_then(|s| s.to_str()) == Some(format!("{symbol}_cvd_{timeframe}").as_str())
}

/// Binance kline dumps: `BTCUSDT-1h.csv`, `BTCUSDT-1h-2026-05.csv`.
fn is_kline_name(path: &Path, symbol: &str, timeframe: Timeframe) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let mut parts = stem.split('-');
    parts.next() == Some(symbol)
        && parts.next() == Some(timeframe.to_string().as_str())
        && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn flow_file_matches(path: &Path, symbol: &str, timeframe: Timeframe) -> bool {
    match extension(path).as_str() {
        "feather" if is_cvd_name(path, symbol, timeframe) => true,
        "csv" | "feather" => is_kline_name(path, symbol, timeframe),
        _ => false,
    }
}

fn market_note(path: &Path) -> String {
    if path
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.contains("_cvd_"))
    {
        return MARKET_NOTE_SPOT_CVD.to_owned();
    }
    let parts: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    if parts.iter().any(|p| p == "futures") {
        "Taker volumes come from a Binance futures kline dump.".to_owned()
    } else if parts.iter().any(|p| p == "spot") {
        "Taker volumes come from a Binance spot kline dump.".to_owned()
    } else {
        "Taker volumes come from a Binance kline dump; its path does not say whether it is spot or futures.".to_owned()
    }
}

/// Files in a folder that hold flow for `symbol` and `timeframe`, sorted.
fn matching_files(
    folder: &Path,
    symbol: &str,
    timeframe: Timeframe,
) -> Result<Vec<PathBuf>, DatasetIoError> {
    let entries = std::fs::read_dir(folder).map_err(|e| io_error(folder, e))?;
    let mut files = Vec::new();
    for entry in entries.flatten() {
        // `file_type` does not follow symlinks.
        if entry.file_type().is_ok_and(|k| k.is_file()) {
            let path = entry.path();
            if flow_file_matches(&path, symbol, timeframe) {
                files.push(path);
            }
        }
    }
    if files.len() > MAX_FLOW_FILES {
        return Err(DatasetIoError::TooLarge(format!(
            "more than {MAX_FLOW_FILES} flow files for {symbol}; pick a narrower folder"
        )));
    }
    files.sort();
    if files.is_empty() {
        return Err(DatasetIoError::NoData(format!(
            "no {symbol} {timeframe} flow files in {}",
            folder.display()
        )));
    }
    Ok(files)
}

/// A row becomes a bar only if its time is on the grid and both volumes are
/// finite and not negative. Sell volume is the CVD file's taker sell column
/// when present, otherwise total volume minus taker buy volume.
fn flow_bar(row: &RawRow, step: u64) -> Option<FlowBar> {
    let time = u64::try_from(row.time_ms?).ok()?;
    if time % step != 0 {
        return None;
    }
    let valid = |v: f64| (v.is_finite() && v >= 0.0).then_some(v);
    let volume = row.values[0].and_then(valid)?;
    let buy = row.values[1].and_then(valid)?;
    let sell = match row.values[2] {
        Some(sell) => valid(sell)?,
        None => valid(volume - buy)?,
    };
    Some(FlowBar {
        time: UnixMs::new(time),
        buy,
        sell,
    })
}

/// Load order flow for `symbol` on `timeframe` from one file, or from a folder
/// of files for that symbol and timeframe. Accepts the algotrading CVD feather
/// (`BTCUSDT_cvd_1h.feather`) and Binance kline CSVs with or without a header.
pub fn load_flow(
    path: &Path,
    symbol: &str,
    timeframe: Timeframe,
) -> Result<FlowSeries, DatasetIoError> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| io_error(path, e))?;
    let files = if meta.is_dir() {
        matching_files(path, symbol, timeframe)?
    } else if meta.is_file() {
        if !flow_file_matches(path, symbol, timeframe) {
            return Err(DatasetIoError::Unsupported(format!(
                "{} is not flow data for {symbol} {timeframe}",
                path.display()
            )));
        }
        vec![path.to_path_buf()]
    } else {
        return Err(DatasetIoError::Unsupported(format!(
            "{} is not a regular file or folder",
            path.display()
        )));
    };

    let step = timeframe.to_milliseconds();
    if step == 0 {
        return Err(DatasetIoError::Unsupported(format!(
            "timeframe {timeframe} has no length"
        )));
    }
    let mut rows_read = 0usize;
    let mut bars = Vec::new();
    let mut dropped_rows = 0u64;
    for file in &files {
        let bytes = read_bounded(file)?;
        let rows = read_rows_with(file, &bytes, &FLOW_COLUMNS)?;
        rows_read = rows_read.saturating_add(rows.len());
        if rows_read > MAX_ROWS {
            return Err(DatasetIoError::TooLarge(format!("over {MAX_ROWS} rows")));
        }
        for row in &rows {
            match flow_bar(row, step) {
                Some(bar) => bars.push(bar),
                None => dropped_rows += 1,
            }
        }
    }

    // Keep the first bar of each time, after sorting by time.
    bars.sort_by_key(|b| b.time);
    let mut unique: Vec<FlowBar> = Vec::with_capacity(bars.len());
    for bar in bars {
        if unique.last().is_some_and(|last| last.time == bar.time) {
            dropped_rows += 1;
        } else {
            unique.push(bar);
        }
    }
    let source = path.display().to_string();
    if unique.is_empty() {
        return Err(DatasetIoError::NoData(format!(
            "no usable flow bars in {source}"
        )));
    }
    let note = files.first().map_or_else(String::new, |f| market_note(f));
    Ok(FlowSeries {
        bars: unique,
        source,
        market_note: note,
        timeframe,
        dropped_rows,
    })
}

/// The CVD feather that `candles` would use: `<exchange>/cvd/{SYMBOL}_cvd_{tf}.feather`,
/// where the exchange folder is the parent of the candle file's `futures` or `spot` folder.
pub fn find_flow(candles: &CandleFile) -> Option<PathBuf> {
    let exchange = candles.path.parent()?.parent()?;
    let path = exchange.join("cvd").join(format!(
        "{}_cvd_{}.feather",
        candles.symbol, candles.timeframe
    ));
    std::fs::symlink_metadata(&path)
        .is_ok_and(|m| m.is_file())
        .then_some(path)
}

fn verdict(flow: &FlowSeries, trade: &SimulatedTrade, rule: FlowRule) -> Verdict {
    let step = flow.step();
    let Some(signal) = trade.entry_time.as_u64().checked_sub(step) else {
        return Verdict::Unknown;
    };
    let (buy, sell) = match rule {
        FlowRule::CandleDelta => match flow.bar_at(signal) {
            Some(bar) => (bar.buy, bar.sell),
            None => return Verdict::Unknown,
        },
        FlowRule::DayDelta => {
            let count = (DAY_MS / step).max(1);
            let (mut buy, mut sell) = (0.0, 0.0);
            for k in 0..count {
                let Some(time) = signal.checked_sub(k * step) else {
                    return Verdict::Unknown;
                };
                match flow.bar_at(time) {
                    Some(bar) => {
                        buy += bar.buy;
                        sell += bar.sell;
                    }
                    None => return Verdict::Unknown,
                }
            }
            (buy, sell)
        }
    };
    if buy == sell {
        return Verdict::Unknown;
    }
    let leans_buy = buy > sell;
    match (trade.direction, leans_buy) {
        (TradeDirection::Long, true) | (TradeDirection::Short, false) => Verdict::Confirmed,
        _ => Verdict::Against,
    }
}

fn mean_of(values: &[f64]) -> Option<f64> {
    (!values.is_empty()).then(|| values.iter().sum::<f64>() / values.len() as f64)
}

/// Net bps of confirmed and against trades of one direction.
#[derive(Default)]
struct Side {
    confirmed: Vec<f64>,
    against: Vec<f64>,
}

impl Side {
    /// Weight of this side in the pooled difference: the usual harmonic size,
    /// zero unless both groups have trades.
    fn weight(&self) -> f64 {
        let (c, a) = (self.confirmed.len() as f64, self.against.len() as f64);
        if c > 0.0 && a > 0.0 {
            c * a / (c + a)
        } else {
            0.0
        }
    }
}

/// Confirmed minus against, compared within longs and within shorts and then
/// averaged. Without this, flow that leans one way all year would only compare
/// longs with shorts.
fn stratified_difference(sides: &[Side]) -> Option<f64> {
    let total: f64 = sides.iter().map(Side::weight).sum();
    (total > 0.0).then(|| {
        sides
            .iter()
            .filter_map(|side| {
                let gap = mean_of(&side.confirmed)? - mean_of(&side.against)?;
                Some(gap * side.weight())
            })
            .sum::<f64>()
            / total
    })
}

/// One-sided permutation p-value that confirmed trades earn more than against
/// trades of the same direction. Labels are shuffled 5000 times within each
/// direction; the result is `(1 + hits) / (1 + n)`.
fn permutation_p<F>(sides: &[Side], seed: u64, should_cancel: &mut F) -> Result<f64, ResearchError>
where
    F: FnMut() -> bool,
{
    let observed = stratified_difference(sides).unwrap_or(0.0);
    let weights: f64 = sides.iter().map(Side::weight).sum();
    // Pooled returns, number confirmed, sum and weight of each usable side.
    let mut pools: Vec<(Vec<f64>, usize, f64, f64)> = sides
        .iter()
        .filter(|side| side.weight() > 0.0)
        .map(|side| {
            let pooled: Vec<f64> = side
                .confirmed
                .iter()
                .chain(&side.against)
                .copied()
                .collect();
            let sum = pooled.iter().sum();
            (pooled, side.confirmed.len(), sum, side.weight())
        })
        .collect();
    let mut rng = SplitMix64::new(seed);
    let mut hits = 0usize;
    for _ in 0..PERMUTATIONS {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        let mut weighted = 0.0;
        for (pooled, n_confirmed, total, weight) in &mut pools {
            for i in (1..pooled.len()).rev() {
                let j = rng.gen_range_usize(i + 1);
                pooled.swap(i, j);
            }
            let first: f64 = pooled.iter().take(*n_confirmed).sum();
            let n_against = pooled.len() - *n_confirmed;
            weighted +=
                *weight * (first / *n_confirmed as f64 - (*total - first) / n_against as f64);
        }
        if weighted / weights >= observed - 1e-12 {
            hits += 1;
        }
    }
    Ok((1 + hits) as f64 / (1 + PERMUTATIONS) as f64)
}

/// Split `trades` into those whose signal leaned with the trade, those that
/// leaned against it, and those with no flow data (missing bars or a tie).
/// Means are net basis points per trade. A p-value is computed only when both
/// groups have at least 30 trades.
pub fn split_by_flow<F>(
    trades: &[SimulatedTrade],
    notional: f64,
    flow: &FlowSeries,
    rule: FlowRule,
    seed: u64,
    mut should_cancel: F,
) -> Result<FlowSplit, ResearchError>
where
    F: FnMut() -> bool,
{
    if !(notional.is_finite() && notional > 0.0) {
        return Err(ResearchError::InvalidDataset(format!(
            "flow test needs a positive position size, got {notional}"
        )));
    }
    let mut sides = [Side::default(), Side::default()];
    let mut unknown = 0usize;
    for trade in trades {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        let bps = expectancy_bps(trade.net_pnl, notional);
        if !bps.is_finite() {
            return Err(ResearchError::InvalidDataset(
                "a trade has a non-finite net PnL".to_owned(),
            ));
        }
        let [long, short] = &mut sides;
        let side = match trade.direction {
            TradeDirection::Long => long,
            TradeDirection::Short => short,
        };
        match verdict(flow, trade, rule) {
            Verdict::Confirmed => side.confirmed.push(bps),
            Verdict::Against => side.against.push(bps),
            Verdict::Unknown => unknown += 1,
        }
    }
    let confirmed: Vec<f64> = sides
        .iter()
        .flat_map(|s| s.confirmed.iter().copied())
        .collect();
    let against: Vec<f64> = sides
        .iter()
        .flat_map(|s| s.against.iter().copied())
        .collect();
    // Only a direction with trades in both groups can be compared.
    let usable = |count: fn(&Side) -> usize| -> usize {
        sides
            .iter()
            .filter(|side| side.weight() > 0.0)
            .map(count)
            .sum()
    };
    let enough = usable(|s| s.confirmed.len()) >= MIN_GROUP_TRADES
        && usable(|s| s.against.len()) >= MIN_GROUP_TRADES;
    let confirmed_bps = mean_of(&confirmed);
    let against_bps = mean_of(&against);
    let difference_bps = stratified_difference(&sides);
    let p_value = if enough {
        Some(permutation_p(&sides, seed, &mut should_cancel)?)
    } else {
        None
    };
    Ok(FlowSplit {
        rule,
        confirmed: confirmed.len(),
        against: against.len(),
        unknown,
        confirmed_bps,
        against_bps,
        difference_bps,
        p_value,
        corrected_p: None,
    })
}

/// Holm-correct every p-value in the report together, in place.
fn correct_p_values(rows: &mut [FlowRow]) {
    let mut positions = Vec::new();
    let mut raw = Vec::new();
    for (r, row) in rows.iter().enumerate() {
        for (s, split) in row.splits.iter().enumerate() {
            if let Some(p) = split.p_value {
                positions.push((r, s));
                raw.push(p);
            }
        }
    }
    let adjusted =
        apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::HolmBonferroni);
    for ((r, s), p) in positions.into_iter().zip(adjusted) {
        if let Some(split) = rows.get_mut(r).and_then(|row| row.splits.get_mut(s)) {
            split.corrected_p = Some(p);
        }
    }
}

/// Split every strategy by both flow rules and correct all p-values together
/// with Holm. Each strategy is given as a label and its simulated trades.
pub fn flow_report<F>(
    flow: &FlowSeries,
    strategies: &[(String, &[SimulatedTrade])],
    notional: f64,
    seed: u64,
    mut should_cancel: F,
) -> Result<FlowReport, ResearchError>
where
    F: FnMut() -> bool,
{
    let mut rows = Vec::with_capacity(strategies.len());
    for (label, trades) in strategies {
        let mut splits = Vec::with_capacity(2);
        for rule in [FlowRule::CandleDelta, FlowRule::DayDelta] {
            splits.push(split_by_flow(
                trades,
                notional,
                flow,
                rule,
                seed,
                &mut should_cancel,
            )?);
        }
        rows.push(FlowRow {
            label: label.clone(),
            splits,
        });
    }
    correct_p_values(&mut rows);
    let tested = rows
        .iter()
        .flat_map(|row| row.splits.iter())
        .filter(|s| s.p_value.is_some())
        .count();
    Ok(FlowReport {
        source: flow.source.clone(),
        market_note: flow.market_note.clone(),
        first: flow.first(),
        last: flow.last(),
        bars: flow.bars.len(),
        rows,
        tested,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{ArrayRef, Float64Array, RecordBatch, TimestampMicrosecondArray};
    use arrow_ipc::writer::FileWriter;
    use arrow_schema::{DataType, Field, Schema, TimeUnit};
    use std::sync::Arc;

    const T0: u64 = 1_767_225_600_000;
    const HOUR: u64 = 3_600_000;

    struct Temp(PathBuf);

    impl Temp {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "flow-{label}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn at(hour: u64) -> UnixMs {
        UnixMs::new(T0 + hour * HOUR)
    }

    fn bar(hour: u64, buy: f64, sell: f64) -> FlowBar {
        FlowBar {
            time: at(hour),
            buy,
            sell,
        }
    }

    fn series(bars: Vec<FlowBar>) -> FlowSeries {
        FlowSeries {
            bars,
            source: "test".to_owned(),
            market_note: String::new(),
            timeframe: Timeframe::H1,
            dropped_rows: 0,
        }
    }

    fn trade(direction: TradeDirection, entry_hour: u64, net_pnl: f64) -> SimulatedTrade {
        SimulatedTrade {
            entry_time: at(entry_hour),
            exit_time: at(entry_hour + 1),
            direction,
            entry_price: 100.0,
            exit_price: 100.0,
            gross_pnl: net_pnl,
            cost: 0.0,
            net_pnl,
            hold_bars: 1,
        }
    }

    /// Flow that always leans to buyers says nothing, even when longs win.
    #[test]
    fn one_sided_flow_is_not_a_benefit() {
        let bars = (0..200)
            .map(|h| FlowBar {
                time: at(h),
                buy: 2.0,
                sell: 1.0,
            })
            .collect();
        let trades: Vec<SimulatedTrade> = (0..80)
            .map(|i| {
                let (side, pnl) = if i % 2 == 0 {
                    (TradeDirection::Long, 1.0)
                } else {
                    (TradeDirection::Short, -1.0)
                };
                trade(side, 30 + i * 2, pnl)
            })
            .collect();
        let split = split_by_flow(
            &trades,
            1_000.0,
            &series(bars),
            FlowRule::CandleDelta,
            1,
            never,
        )
        .unwrap();
        assert_eq!((split.confirmed, split.against), (40, 40));
        assert_eq!(split.difference_bps, None);
        assert_eq!(split.p_value, None);
    }

    fn never() -> bool {
        false
    }

    /// Signal bars for hours 0..=4.
    fn hand_flow() -> FlowSeries {
        series(vec![
            bar(0, 3.0, 1.0),
            bar(1, 1.0, 2.0),
            bar(2, 1.0, 5.0),
            bar(3, 2.0, 2.0),
            bar(4, 4.0, 1.0),
        ])
    }

    #[test]
    fn hand_computed_split_counts_both_sides_and_unknowns() {
        // Notional 1000, so 1.0 of net PnL is 10 bps.
        let trades = [
            trade(TradeDirection::Long, 1, 2.0), // signal hour 0: buy 3 > sell 1, confirmed, +20
            trade(TradeDirection::Long, 2, -1.0), // signal hour 1: sell 2 > buy 1, against, -10
            trade(TradeDirection::Short, 3, 4.0), // signal hour 2: sell 5 > buy 1, confirmed, +40
            trade(TradeDirection::Short, 4, -2.0), // signal hour 3: tie, unknown
            trade(TradeDirection::Long, 10, 1.0), // signal hour 9: no bar, unknown
            trade(TradeDirection::Short, 5, 1.0), // signal hour 4: buy 4 > sell 1, against, +10
        ];
        let split = split_by_flow(
            &trades,
            1_000.0,
            &hand_flow(),
            FlowRule::CandleDelta,
            7,
            never,
        )
        .unwrap();
        assert_eq!(split.confirmed, 2);
        assert_eq!(split.against, 2);
        assert_eq!(split.unknown, 2);
        assert_eq!(split.confirmed_bps, Some(30.0));
        assert_eq!(split.against_bps, Some(0.0));
        assert_eq!(split.difference_bps, Some(30.0));
        // Fewer than 30 trades per group: no p-value, not a small-sample one.
        assert_eq!(split.p_value, None);
        assert_eq!(split.corrected_p, None);
    }

    #[test]
    fn short_trades_are_confirmed_by_sell_pressure_only() {
        let flow = series(vec![bar(0, 1.0, 4.0)]);
        let short = [trade(TradeDirection::Short, 1, 1.0)];
        let long = [trade(TradeDirection::Long, 1, 1.0)];
        let s = split_by_flow(&short, 1_000.0, &flow, FlowRule::CandleDelta, 1, never).unwrap();
        let l = split_by_flow(&long, 1_000.0, &flow, FlowRule::CandleDelta, 1, never).unwrap();
        assert_eq!((s.confirmed, s.against), (1, 0));
        assert_eq!((l.confirmed, l.against), (0, 1));
    }

    #[test]
    fn day_rule_needs_all_24_bars_and_sums_them() {
        // Trade enters at hour 25; the 24 bars ending at hour 24 are hours 1..=24.
        let trades = [trade(TradeDirection::Long, 25, 1.0)];
        let mut bars: Vec<FlowBar> = (1..=24).map(|h| bar(h, 1.0, 0.5)).collect();
        // Sums: buy 23, sell 14.5, so the long is confirmed although hour 24 leans sell.
        bars[23] = bar(24, 0.0, 3.0);
        let full = series(bars.clone());
        let split = split_by_flow(&trades, 1_000.0, &full, FlowRule::DayDelta, 1, never).unwrap();
        assert_eq!((split.confirmed, split.unknown), (1, 0));

        let missing = series(bars[1..].to_vec());
        let split =
            split_by_flow(&trades, 1_000.0, &missing, FlowRule::DayDelta, 1, never).unwrap();
        assert_eq!((split.confirmed, split.unknown), (0, 1));
    }

    #[test]
    fn entry_bar_is_never_read() {
        let base: Vec<FlowBar> = (0..=50)
            .map(|h| bar(h, 2.0, 1.0 + (h % 3) as f64 * 0.1))
            .collect();
        // Each trade is checked alone, so no other trade's window contains its entry bar.
        for (direction, entry) in [(TradeDirection::Long, 30), (TradeDirection::Short, 40)] {
            let trades = [trade(direction, entry, 1.0)];
            let mut changed = base.clone();
            for b in changed.iter_mut().filter(|b| b.time == at(entry)) {
                b.buy = 0.0;
                b.sell = 100.0;
            }
            for rule in [FlowRule::CandleDelta, FlowRule::DayDelta] {
                let a =
                    split_by_flow(&trades, 1_000.0, &series(base.clone()), rule, 3, never).unwrap();
                let b = split_by_flow(&trades, 1_000.0, &series(changed.clone()), rule, 3, never)
                    .unwrap();
                assert_eq!(a, b, "{rule:?} read the entry bar at hour {entry}");
                assert_eq!(a.unknown, 0, "{rule:?} should have its signal bars");
            }
        }
    }

    #[test]
    fn bad_notional_and_cancel_are_errors() {
        let trades = [trade(TradeDirection::Long, 1, 1.0)];
        let flow = hand_flow();
        assert!(matches!(
            split_by_flow(&trades, 0.0, &flow, FlowRule::CandleDelta, 1, never),
            Err(ResearchError::InvalidDataset(_))
        ));
        assert_eq!(
            split_by_flow(&trades, 1_000.0, &flow, FlowRule::CandleDelta, 1, || true),
            Err(ResearchError::Cancelled)
        );
    }

    fn planted_trades(n: u64, effect: bool) -> (Vec<SimulatedTrade>, FlowSeries) {
        let mut bars = Vec::new();
        let mut trades = Vec::new();
        for h in 1..=n {
            // Hours with h % 4 in {0, 1} lean buy; the rest lean sell.
            let leans_buy = h % 4 < 2;
            bars.push(bar(
                h - 1,
                if leans_buy { 3.0 } else { 1.0 },
                if leans_buy { 1.0 } else { 3.0 },
            ));
            // With the planted effect, buy-leaning longs earn +50 bps and the rest -50.
            let pnl = if effect == leans_buy { 50.0 } else { -50.0 };
            trades.push(trade(TradeDirection::Long, h, pnl / 10_000.0 * 1_000.0));
        }
        (trades, series(bars))
    }

    #[test]
    fn planted_effect_is_found_and_no_effect_is_not() {
        let (trades, flow) = planted_trades(80, true);
        let split =
            split_by_flow(&trades, 1_000.0, &flow, FlowRule::CandleDelta, 11, never).unwrap();
        assert_eq!((split.confirmed, split.against), (40, 40));
        assert!(split.difference_bps.is_some_and(|d| d > 90.0));
        assert!(split.p_value.is_some_and(|p| p < 0.01), "{split:?}");

        // Same flow, but every trade earns the same: no difference, no evidence.
        let flat: Vec<SimulatedTrade> = (1..=80)
            .map(|h| trade(TradeDirection::Long, h, 0.5))
            .collect();
        let none = split_by_flow(&flat, 1_000.0, &flow, FlowRule::CandleDelta, 11, never).unwrap();
        assert!(none.p_value.is_some_and(|p| p > 0.99), "{none:?}");
    }

    #[test]
    fn holm_correction_covers_every_p_value_in_the_report() {
        let split = |p: Option<f64>| FlowSplit {
            rule: FlowRule::CandleDelta,
            confirmed: 30,
            against: 30,
            unknown: 0,
            confirmed_bps: Some(0.0),
            against_bps: Some(0.0),
            difference_bps: Some(0.0),
            p_value: p,
            corrected_p: None,
        };
        // Holm on [0.01, 0.02, 0.03]: 0.03, then max(0.04, 0.02*2), then max(0.04, 0.03)
        let mut rows = vec![
            FlowRow {
                label: "a".into(),
                splits: vec![split(Some(0.01)), split(None)],
            },
            FlowRow {
                label: "b".into(),
                splits: vec![split(Some(0.02))],
            },
            FlowRow {
                label: "c".into(),
                splits: vec![split(Some(0.03))],
            },
        ];
        correct_p_values(&mut rows);
        let corrected: Vec<Option<f64>> = rows
            .iter()
            .flat_map(|r| r.splits.iter().map(|s| s.corrected_p))
            .collect();
        assert_eq!(corrected.len(), 4);
        assert!((corrected[0].unwrap() - 0.03).abs() < 1e-12);
        assert_eq!(corrected[1], None);
        assert!((corrected[2].unwrap() - 0.04).abs() < 1e-12);
        assert!((corrected[3].unwrap() - 0.04).abs() < 1e-12);
    }

    #[test]
    fn report_counts_only_tested_p_values() {
        let (trades, flow) = planted_trades(80, true);
        let few = trades[..10].to_vec();
        let strategies = vec![
            ("many".to_owned(), trades.as_slice()),
            ("few".to_owned(), few.as_slice()),
        ];
        let report = flow_report(&flow, &strategies, 1_000.0, 5, never).unwrap();
        assert!(report.tested <= 2);
        assert_eq!(report.rows.len(), 2);
        assert!(report.tested >= 1);
        assert!(report.summary().starts_with("Of "));

        let none = flow_report(
            &flow,
            &[("few".to_owned(), few.as_slice())],
            1_000.0,
            5,
            never,
        )
        .unwrap();
        assert_eq!(none.tested, 0);
        assert!(none.summary().contains("covers only"));
    }

    fn cvd_feather(rows: &[(u64, f64, f64, f64)]) -> Vec<u8> {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                "date",
                DataType::Timestamp(TimeUnit::Microsecond, None),
                true,
            ),
            Field::new("volume", DataType::Float64, true),
            Field::new("taker_buy_vol", DataType::Float64, true),
            Field::new("taker_sell_vol", DataType::Float64, true),
            Field::new("trades", DataType::Float64, true),
        ]));
        let date =
            TimestampMicrosecondArray::from_iter_values(rows.iter().map(|r| r.0 as i64 * 1_000));
        let column = |f: fn(&(u64, f64, f64, f64)) -> f64| -> ArrayRef {
            Arc::new(Float64Array::from(rows.iter().map(f).collect::<Vec<f64>>()))
        };
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(date),
                column(|r| r.1),
                column(|r| r.2),
                column(|r| r.3),
                column(|_| 1.0),
            ],
        )
        .unwrap();
        let mut out = Vec::new();
        let mut writer = FileWriter::try_new(&mut out, &schema).unwrap();
        writer.write(&batch).unwrap();
        writer.finish().unwrap();
        out
    }

    #[test]
    fn loads_cvd_feather_in_microseconds_and_drops_bad_rows() {
        let temp = Temp::new("cvd");
        let rows = vec![
            (T0, 10.0, 6.0, 4.0),
            (T0 + HOUR, 8.0, 2.0, 6.0),
            (T0 + 2 * HOUR, f64::NAN, 1.0, 1.0),
            (T0 + 3 * HOUR, 5.0, -1.0, 6.0),
            (T0 + 4 * HOUR + 60_000, 5.0, 2.0, 3.0),
            (T0 + 5 * HOUR, 5.0, 2.0, 3.0),
            (T0 + 5 * HOUR, 5.0, 2.0, 3.0),
        ];
        let path = temp.write("binance/cvd/BTCUSDT_cvd_1h.feather", &cvd_feather(&rows));
        let flow = load_flow(&path, "BTCUSDT", Timeframe::H1).unwrap();
        assert_eq!(flow.bars().len(), 3);
        assert_eq!(flow.dropped_rows, 4);
        assert_eq!(flow.first(), Some(at(0)));
        assert_eq!(flow.bars()[1], bar(1, 2.0, 6.0));
        assert!(flow.market_note.contains("spot"));
        assert!(load_flow(&path, "ETHUSDT", Timeframe::H1).is_err());
    }

    #[test]
    fn loads_binance_csv_with_and_without_header_and_micro_times() {
        let temp = Temp::new("kline");
        let no_header = format!(
            "{},1,1,1,1,10,{},1,1,4,1,0\n{},1,1,1,1,NaN,{},1,1,4,1,0\n{},1,1,1,1,9,{},1,1,5,1,0\n{},1,1,1,1,10,{},1,1,12,1,0\n",
            T0 * 1_000,
            T0 * 1_000 + 1,
            (T0 + HOUR) * 1_000,
            (T0 + HOUR) * 1_000 + 1,
            (T0 + 2 * HOUR) * 1_000,
            (T0 + 2 * HOUR) * 1_000 + 1,
            (T0 + 3 * HOUR) * 1_000,
            (T0 + 3 * HOUR) * 1_000 + 1,
        );
        let path = temp.write("futures/BTCUSDT-1h-2026-05.csv", no_header.as_bytes());
        let flow = load_flow(&path, "BTCUSDT", Timeframe::H1).unwrap();
        // Row 2 has a NaN volume and row 4 a taker buy above the volume.
        assert_eq!(flow.bars(), &[bar(0, 4.0, 6.0), bar(2, 5.0, 4.0)]);
        assert_eq!(flow.dropped_rows, 2);
        assert!(flow.market_note.contains("futures"));

        let header = format!(
            "open_time,open,high,low,close,volume,close_time,quote_volume,count,taker_buy_volume,taker_buy_quote_volume,ignore\n{},1,1,1,1,10,0,1,1,4,1,0\n",
            T0
        );
        let path = temp.write("dumps/BTCUSDT-1h.csv", header.as_bytes());
        let flow = load_flow(&path, "BTCUSDT", Timeframe::H1).unwrap();
        assert_eq!(flow.bars(), &[bar(0, 4.0, 6.0)]);
    }

    #[test]
    fn folder_joins_monthly_files_for_one_symbol() {
        let temp = Temp::new("folder");
        let april = format!("{},1,1,1,1,10,0,1,1,4,1,0\n", T0);
        let may = format!("{},1,1,1,1,8,0,1,1,2,1,0\n", T0 + HOUR);
        temp.write("BTCUSDT-1h-2026-04.csv", april.as_bytes());
        temp.write("BTCUSDT-1h-2026-05.csv", may.as_bytes());
        temp.write("ETHUSDT-1h-2026-05.csv", may.as_bytes());
        let flow = load_flow(&temp.0, "BTCUSDT", Timeframe::H1).unwrap();
        assert_eq!(flow.bars(), &[bar(0, 4.0, 6.0), bar(1, 2.0, 6.0)]);
        assert!(load_flow(&temp.0, "BTCUSDT", Timeframe::H4).is_err());
    }

    #[test]
    fn wrong_file_name_is_refused() {
        let temp = Temp::new("name");
        let path = temp.write("ETHUSDT-1h.csv", b"0,1,1,1,1,1,0,1,1,1,1,0\n");
        assert!(matches!(
            load_flow(&path, "BTCUSDT", Timeframe::H1),
            Err(DatasetIoError::Unsupported(_))
        ));
    }

    #[test]
    fn finds_the_cvd_file_next_to_the_candles() {
        let temp = Temp::new("find");
        let futures = temp.write("binance/futures/BTC_USDT_USDT-1h-futures.feather", b"x");
        let cvd = temp.write("binance/cvd/BTCUSDT_cvd_1h.feather", b"x");
        let candles = CandleFile {
            path: futures,
            pair: "BTC/USDT:USDT".into(),
            symbol: "BTCUSDT".into(),
            timeframe: Timeframe::H1,
            market: crate::research::dataset_io::DataMarket::LinearPerp,
            size_bytes: 1,
            funding_path: None,
        };
        assert_eq!(find_flow(&candles), Some(cvd.clone()));
        std::fs::remove_file(&cvd).unwrap();
        assert_eq!(find_flow(&candles), None);
    }
}
