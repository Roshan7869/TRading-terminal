//! Signals exported from external (Python/Freqtrade) strategies, judged by this
//! research engine, plus import of finished Freqtrade backtests.
//!
//! A signal file is JSONL: one header line ([`SignalHeader`]) and one line per
//! signal ([`SignalLine`]). `scripts/algotrading/export_signals.py` writes it.
//!
//! # Fill rules
//! * A signal stamped `t` belongs to the candle opening at `t` and is known only
//!   when that candle has closed. It fills at the next bar's open.
//! * As in Freqtrade, an entry is ignored if the same candle also carries an
//!   exit for that side or an entry for the other side.
//! * One position at a time. An exit signal fills at the next bar's open.
//! * With [`ExitModel::StrategyRules`], inside each bar: a gap through the stop
//!   or target fills at the open; otherwise the stop is checked before the
//!   target, so a bar touching both is a stop. A trailing stop is first moved
//!   using the bar's favourable extreme and then tested against the same bar.
//! * A position still open at the end of the window closes at the last close.
//! * Stop, ROI and trailing distances are read at 1x (no leverage). ROI is net
//!   of the cost model's per-side fee, as Freqtrade's is net of fees.

use super::{
    CostModel, DatasetHash, HoldoutSpec, MetricScope, PerformanceMetrics, RandomEntryBaseline,
    ResearchBar, ResearchDataset, ResearchError, SimulatedTrade, SplitMix64, TimeWindow,
    TradeDirection, TradingCalendar, execute_trade, mean, median, split_dataset_chronological,
    std_dev, summarize_trades,
};
use exchange::{Timeframe, UnixMs};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub const SIGNAL_SCHEMA: &str = "flowsurface-signals-v1";

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_SIGNALS: usize = 1_000_000;
const MAX_BACKTEST_BYTES: u64 = 256 * 1024 * 1024;
const MS_PER_MINUTE: u64 = 60_000;

/// Header, its timeframe and its ROI table sorted by minute.
type ParsedHeader = (SignalHeader, Timeframe, Vec<(u64, f64)>);

#[derive(Debug, thiserror::Error)]
pub enum SignalError {
    #[error("cannot read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("file is larger than the {limit} byte limit")]
    TooLarge { limit: u64 },
    #[error("line {line}: {reason}")]
    Malformed { line: usize, reason: String },
    #[error("unsupported schema {0:?}, expected {SIGNAL_SCHEMA:?}")]
    Version(String),
    #[error("line {line}: signals are not in chronological order")]
    OutOfOrder { line: usize },
    #[error("signals do not belong to this dataset: {0}")]
    DatasetMismatch(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("unsupported backtest file: {0}")]
    Backtest(String),
    #[error(transparent)]
    Research(#[from] ResearchError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LookaheadStatus {
    Clean,
    Biased,
    Unchecked,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lookahead {
    pub status: LookaheadStatus,
    #[serde(default)]
    pub points: usize,
    #[serde(default)]
    pub mismatches: usize,
    #[serde(default)]
    pub signal_mismatches: usize,
    #[serde(default)]
    pub columns: Vec<String>,
}

/// Open times of the first and last exported candle, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalRange {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalHeader {
    pub schema: String,
    pub strategy: String,
    pub strategy_sha256: String,
    /// Hash of each helper module the strategy imports.
    #[serde(default)]
    pub helper_sha256: serde_json::Value,
    pub algotrading_revision: String,
    pub pair: String,
    pub timeframe: String,
    pub stoploss: f64,
    /// Minutes since entry to the profit ratio that closes the trade.
    #[serde(default)]
    pub minimal_roi: BTreeMap<String, f64>,
    #[serde(default)]
    pub trailing_stop: bool,
    #[serde(default)]
    pub trailing_stop_positive: Option<f64>,
    #[serde(default)]
    pub trailing_stop_positive_offset: f64,
    #[serde(default)]
    pub trailing_only_offset_is_reached: bool,
    #[serde(default = "yes")]
    pub use_exit_signal: bool,
    #[serde(default)]
    pub exit_profit_only: bool,
    /// Profit ratio a signal exit must exceed when `exit_profit_only` is set.
    #[serde(default)]
    pub exit_profit_offset: f64,
    #[serde(default)]
    pub ignore_roi_if_entry_signal: bool,
    #[serde(default)]
    pub can_short: bool,
    /// First and last candle the export looked at. Absent in hand-made files.
    #[serde(default)]
    pub range: Option<SignalRange>,
    /// Pairs or files the strategy asked for that did not exist at export time.
    #[serde(default)]
    pub missing_data: Vec<String>,
    pub lookahead: Lookahead,
    #[serde(default)]
    pub not_modelled: Vec<String>,
    /// The Python file the strategy was read from. Absent in older exports.
    #[serde(default)]
    pub strategy_file: Option<String>,
    /// The parameter values the strategy ran with.
    #[serde(default)]
    pub params: BTreeMap<String, serde_json::Value>,
    /// Values changed from the strategy's own. Empty for a plain export.
    #[serde(default, deserialize_with = "lenient_variant")]
    pub variant: BTreeMap<String, serde_json::Value>,
    /// Every tunable parameter with its type and range. A malformed table is
    /// read as empty, so the file itself still loads.
    #[serde(default, deserialize_with = "lenient_param_space")]
    pub param_space: BTreeMap<String, ParamSpace>,
}

/// One tunable parameter as the exporter describes it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ParamSpace {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub low: Option<f64>,
    #[serde(default)]
    pub high: Option<f64>,
    #[serde(default)]
    pub options: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    pub default: serde_json::Value,
}

impl SignalHeader {
    /// "ema_fast=7, atr_multiplier=1.5" for a variant export, `None` for a
    /// plain one.
    pub fn variant_label(&self) -> Option<String> {
        if self.variant.is_empty() {
            return None;
        }
        Some(
            self.variant
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

fn lenient_variant<'de, D>(deserializer: D) -> Result<BTreeMap<String, serde_json::Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(
        Option::<BTreeMap<String, serde_json::Value>>::deserialize(deserializer)?
            .unwrap_or_default(),
    )
}

fn lenient_param_space<'de, D>(deserializer: D) -> Result<BTreeMap<String, ParamSpace>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalSide {
    Long,
    Short,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SignalKind {
    Entry,
    Exit,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct SignalLine {
    /// Open time of the signal candle in milliseconds.
    pub t: u64,
    pub side: SignalSide,
    pub kind: SignalKind,
    #[serde(default)]
    pub tag: String,
}

/// A loaded signal file. Fields are private so that a set can only come from the
/// validating loader and its look-ahead status cannot be edited away.
#[derive(Debug, Clone)]
pub struct SignalSet {
    header: SignalHeader,
    signals: Vec<SignalLine>,
    timeframe: Timeframe,
    roi: Vec<(u64, f64)>,
}

impl SignalSet {
    pub fn load(path: &Path) -> Result<Self, SignalError> {
        let file = open_bounded(path, MAX_FILE_BYTES)?;
        Self::from_reader(BufReader::new(file))
    }

    /// Pair and timeframe from the first line alone. `None` when that line cannot
    /// be read; use [`SignalSet::load`] to learn why.
    pub fn peek_market(path: &Path) -> Option<(String, String)> {
        #[derive(Deserialize)]
        struct Market {
            pair: String,
            timeframe: String,
        }
        let file = open_bounded(path, MAX_FILE_BYTES).ok()?;
        let mut line = Vec::new();
        BufReader::new(file)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .ok()?;
        let market: Market = serde_json::from_slice(&line).ok()?;
        Some((market.pair, market.timeframe))
    }

    /// The header line alone, without reading the signals. `None` when the
    /// line is unreadable or is not this schema.
    pub fn peek_header(path: &Path) -> Option<SignalHeader> {
        let file = open_bounded(path, MAX_FILE_BYTES).ok()?;
        let mut line = Vec::new();
        BufReader::new(file)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .ok()?;
        if line.len() > MAX_LINE_BYTES {
            return None;
        }
        let header: SignalHeader = serde_json::from_slice(&line).ok()?;
        (header.schema == SIGNAL_SCHEMA).then_some(header)
    }

    pub fn from_reader(reader: impl BufRead) -> Result<Self, SignalError> {
        let mut reader = reader.take(MAX_FILE_BYTES + 1);
        let mut header: Option<ParsedHeader> = None;
        let mut signals: Vec<SignalLine> = Vec::new();
        let mut buffer = Vec::new();
        let mut line = 0;
        let mut total = 0u64;
        loop {
            buffer.clear();
            let read = (&mut reader)
                .take(MAX_LINE_BYTES as u64 + 1)
                .read_until(b'\n', &mut buffer)
                .map_err(|source| SignalError::Io {
                    path: "signal stream".to_owned(),
                    source,
                })?;
            if read == 0 {
                break;
            }
            line += 1;
            total += read as u64;
            if total > MAX_FILE_BYTES {
                return Err(SignalError::TooLarge {
                    limit: MAX_FILE_BYTES,
                });
            }
            let bad = |reason: String| SignalError::Malformed { line, reason };
            if buffer.len() > MAX_LINE_BYTES {
                return Err(bad("line too long".to_owned()));
            }
            if buffer.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if header.is_none() {
                let value: serde_json::Value =
                    serde_json::from_slice(&buffer).map_err(|e| bad(e.to_string()))?;
                let schema = value["schema"].as_str().unwrap_or_default();
                if schema != SIGNAL_SCHEMA {
                    return Err(SignalError::Version(schema.to_owned()));
                }
                let parsed: SignalHeader =
                    serde_json::from_value(value).map_err(|e| bad(e.to_string()))?;
                let timeframe = parse_timeframe(&parsed.timeframe)
                    .ok_or_else(|| bad(format!("unsupported timeframe {:?}", parsed.timeframe)))?;
                let roi = validate_rules(&parsed).map_err(bad)?;
                header = Some((parsed, timeframe, roi));
                continue;
            }
            let signal: SignalLine =
                serde_json::from_slice(&buffer).map_err(|e| bad(e.to_string()))?;
            if signals.last().is_some_and(|last| signal.t < last.t) {
                return Err(SignalError::OutOfOrder { line });
            }
            if signals.len() >= MAX_SIGNALS {
                return Err(bad("too many signals".to_owned()));
            }
            signals.push(signal);
        }
        let (header, timeframe, roi) = header.ok_or_else(|| SignalError::Malformed {
            line: 1,
            reason: "missing header".to_owned(),
        })?;
        Ok(Self {
            header,
            signals,
            timeframe,
            roi,
        })
    }

    pub fn header(&self) -> &SignalHeader {
        &self.header
    }

    pub fn signals(&self) -> &[SignalLine] {
        &self.signals
    }

    /// Only a file whose look-ahead check ran and found nothing is trusted.
    pub fn is_trusted(&self) -> bool {
        self.header.lookahead.status == LookaheadStatus::Clean
    }

    pub(super) fn check_dataset(&self, dataset: &ResearchDataset) -> Result<(), SignalError> {
        if dataset.timeframe != self.timeframe {
            return Err(SignalError::DatasetMismatch(format!(
                "signals are {}, dataset is {:?}",
                self.header.timeframe, dataset.timeframe
            )));
        }
        // "BTC/USDT:USDT" must be the dataset's BTCUSDT.
        let wanted: String = self
            .header
            .pair
            .split(':')
            .next()
            .unwrap_or_default()
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        let (symbol, _) = dataset.instrument.ticker.display_symbol_and_type();
        let symbol: String = symbol.chars().filter(char::is_ascii_alphanumeric).collect();
        if wanted.is_empty() || !symbol.to_ascii_uppercase().starts_with(&wanted) {
            return Err(SignalError::DatasetMismatch(format!(
                "signals are for {}, dataset is {symbol}",
                self.header.pair
            )));
        }
        Ok(())
    }

    /// The export must span `bars`, and every signal inside them must sit on a
    /// candle. Otherwise missing signals would look like a quiet strategy.
    fn check_coverage(&self, bars: &[ResearchBar]) -> Result<(), SignalError> {
        let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
            return Ok(());
        };
        let (first, last) = (first.time.as_u64(), last.time.as_u64());
        if let Some(range) = self.header.range
            && (range.start > first || range.end < last)
        {
            return Err(SignalError::DatasetMismatch(
                "the export does not cover the whole test period; export it again".to_owned(),
            ));
        }
        self.check_signal_candles(bars)
    }

    /// Every signal inside the span of `bars` must sit on one of their candles.
    pub(super) fn check_signal_candles(&self, bars: &[ResearchBar]) -> Result<(), SignalError> {
        let (Some(first), Some(last)) = (bars.first(), bars.last()) else {
            return Ok(());
        };
        let (first, last) = (first.time.as_u64(), last.time.as_u64());
        let unmatched = self
            .signals
            .iter()
            .filter(|s| s.t >= first && s.t <= last)
            .filter(|s| {
                bars.binary_search_by_key(&s.t, |b| b.time.as_u64())
                    .is_err()
            })
            .count();
        if unmatched > 0 {
            return Err(SignalError::DatasetMismatch(format!(
                "{unmatched} signals fall on no candle; the candles changed since the export"
            )));
        }
        Ok(())
    }
}

fn open_bounded(path: &Path, limit: u64) -> Result<std::fs::File, SignalError> {
    let io = |source| SignalError::Io {
        path: path.display().to_string(),
        source,
    };
    let file = std::fs::File::open(path).map_err(io)?;
    if file.metadata().map_err(io)?.len() > limit {
        return Err(SignalError::TooLarge { limit });
    }
    Ok(file)
}

fn parse_timeframe(text: &str) -> Option<Timeframe> {
    Some(match text {
        "1m" => Timeframe::M1,
        "3m" => Timeframe::M3,
        "5m" => Timeframe::M5,
        "15m" => Timeframe::M15,
        "30m" => Timeframe::M30,
        "1h" => Timeframe::H1,
        "2h" => Timeframe::H2,
        "4h" => Timeframe::H4,
        "12h" => Timeframe::H12,
        "1d" => Timeframe::D1,
        _ => return None,
    })
}

fn validate_rules(header: &SignalHeader) -> Result<Vec<(u64, f64)>, String> {
    check_exit_rules(
        header.stoploss,
        header.trailing_stop_positive,
        header.trailing_stop_positive_offset,
        &header.minimal_roi,
    )
}

/// The stoploss, trailing and ROI settings of a strategy, checked and with the
/// ROI levels sorted by minutes. Shared with the live link's session line.
pub(crate) fn check_exit_rules(
    stoploss: f64,
    trailing_stop_positive: Option<f64>,
    trailing_stop_positive_offset: f64,
    minimal_roi: &BTreeMap<String, f64>,
) -> Result<Vec<(u64, f64)>, String> {
    // Freqtrade stoploss is a negative ratio; leveraged strategies may go to -1.
    if !(-1.0..0.0).contains(&stoploss) {
        return Err(format!("stoploss {stoploss} is outside [-1, 0)"));
    }
    let positive = trailing_stop_positive.unwrap_or(0.01);
    if !(positive > 0.0 && positive < 1.0 && trailing_stop_positive_offset >= 0.0) {
        return Err("invalid trailing stop settings".to_owned());
    }
    let mut roi = Vec::with_capacity(minimal_roi.len());
    for (minutes, ratio) in minimal_roi {
        let minutes: u64 = minutes
            .parse()
            .map_err(|_| format!("minimal_roi key {minutes:?} is not a minute count"))?;
        if !ratio.is_finite() {
            return Err("minimal_roi value is not finite".to_owned());
        }
        roi.push((minutes, *ratio));
    }
    roi.sort_unstable_by_key(|(minutes, _)| *minutes);
    Ok(roi)
}

/// How positions are closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExitModel {
    /// Only exit signals (and the end of the window).
    SignalOnly,
    /// Exit signals plus the header's stoploss, minimal ROI and trailing stop.
    StrategyRules,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct BarFlags {
    enter_long: bool,
    enter_short: bool,
    exit_long: bool,
    exit_short: bool,
}

impl BarFlags {
    fn entry(self) -> Option<TradeDirection> {
        let long = self.enter_long && !self.exit_long && !self.enter_short;
        let short = self.enter_short && !self.exit_short && !self.enter_long;
        match (long, short) {
            (true, _) => Some(TradeDirection::Long),
            (_, true) => Some(TradeDirection::Short),
            _ => None,
        }
    }

    fn enters(self, direction: TradeDirection) -> bool {
        match direction {
            TradeDirection::Long => self.enter_long,
            TradeDirection::Short => self.enter_short,
        }
    }

    fn exits(self, direction: TradeDirection) -> bool {
        match direction {
            TradeDirection::Long => self.exit_long,
            TradeDirection::Short => self.exit_short,
        }
    }
}

pub(super) fn flags_per_bar(bars: &[ResearchBar], set: &SignalSet) -> Vec<BarFlags> {
    let mut flags = vec![BarFlags::default(); bars.len()];
    for signal in &set.signals {
        let Ok(index) = bars.binary_search_by_key(&signal.t, |bar| bar.time.as_u64()) else {
            continue;
        };
        let bar = &mut flags[index];
        match (signal.side, signal.kind) {
            (SignalSide::Long, SignalKind::Entry) => bar.enter_long = true,
            (SignalSide::Short, SignalKind::Entry) => bar.enter_short = set.header.can_short,
            (SignalSide::Long, SignalKind::Exit) => bar.exit_long = true,
            (SignalSide::Short, SignalKind::Exit) => bar.exit_short = true,
        }
    }
    flags
}

/// Fee-adjusted profit ratio of a position entered at `entry` when it could be
/// closed at `price`. `sign` is 1 for a long and -1 for a short.
pub(crate) fn profit_ratio_at(sign: f64, entry: f64, price: f64, fee: f64) -> f64 {
    sign * (price * (1.0 - sign * fee) - entry * (1.0 + sign * fee)) / (entry * (1.0 + sign * fee))
}

/// The price at which [`profit_ratio_at`] equals `ratio`.
pub(crate) fn target_price_at(sign: f64, entry: f64, ratio: f64, fee: f64) -> f64 {
    entry * (1.0 + sign * fee) * (1.0 + sign * ratio) / (1.0 - sign * fee)
}

/// The part of a header that [`Position::trail`] reads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TrailRule {
    /// Freqtrade stoploss, a negative ratio.
    pub stoploss: f64,
    pub positive: Option<f64>,
    pub offset: f64,
    pub only_offset_reached: bool,
}

/// Where the trailing stop of [`Position::trail`] stands once the best price
/// since entry is `best`, in closed form and without the original stop. `None`
/// when trailing has not started. Before the offset the best price is the offset
/// price itself, which a path that moves in small steps reaches to within a step.
pub(crate) fn trailing_stop_at_best(
    rule: TrailRule,
    sign: f64,
    entry: f64,
    best: f64,
    fee: f64,
) -> Option<f64> {
    let reached = |price: f64| profit_ratio_at(sign, entry, price, fee) >= rule.offset;
    let candidate = |price: f64, distance: f64| price * (1.0 - sign * distance);
    let after_offset =
        reached(best).then(|| candidate(best, rule.positive.unwrap_or(-rule.stoploss)));
    if rule.only_offset_reached {
        return after_offset;
    }
    let before_offset_best = if reached(best) {
        target_price_at(sign, entry, rule.offset, fee)
    } else {
        best
    };
    let before = candidate(before_offset_best, -rule.stoploss);
    Some(match after_offset {
        Some(after) if sign * (after - before) > 0.0 => after,
        _ => before,
    })
}

/// State of the open position. Prices are handled in "favourable" terms so that
/// long and short share one code path.
struct Position {
    direction: TradeDirection,
    entry_index: usize,
    entry_price: f64,
    stop: f64,
}

impl Position {
    fn sign(&self) -> f64 {
        match self.direction {
            TradeDirection::Long => 1.0,
            TradeDirection::Short => -1.0,
        }
    }

    /// Whether `price` is at or beyond `level` on the losing side.
    fn at_or_worse(&self, price: f64, level: f64) -> bool {
        self.sign() * (price - level) <= 0.0
    }

    fn profit_ratio(&self, price: f64, fee: f64) -> f64 {
        profit_ratio_at(self.sign(), self.entry_price, price, fee)
    }

    fn target_price(&self, ratio: f64, fee: f64) -> f64 {
        target_price_at(self.sign(), self.entry_price, ratio, fee)
    }

    /// Ratchet the trailing stop using the best price of a bar. When it moved,
    /// returns the fill Freqtrade assumes if the stop is hit on the entry bar:
    /// price moves just far enough to arm the stop, then falls to it.
    fn trail(&mut self, header: &SignalHeader, best: f64, fee: f64) -> Option<f64> {
        if !header.trailing_stop {
            return None;
        }
        let reached = self.profit_ratio(best, fee) >= header.trailing_stop_positive_offset;
        if header.trailing_only_offset_is_reached && !reached {
            return None;
        }
        let distance = match header.trailing_stop_positive {
            Some(positive) if reached => positive,
            _ => -header.stoploss,
        };
        let candidate = best * (1.0 - self.sign() * distance);
        if self.sign() * (candidate - self.stop) <= 0.0 {
            return None;
        }
        self.stop = candidate;
        let armed_at = if header.trailing_only_offset_is_reached {
            header.trailing_stop_positive_offset
        } else {
            0.0
        };
        Some(self.entry_price * (1.0 + self.sign() * (armed_at - distance)))
    }
}

/// Price at which the stop or ROI rules close the position within `bar`, and
/// whether that is already at the open. `previous` holds the last closed bar's
/// signals, the only ones known while `bar` trades.
fn rule_exit(
    set: &SignalSet,
    position: &mut Position,
    bar: &ResearchBar,
    index: usize,
    previous: BarFlags,
    fee: f64,
    entry_time: u64,
) -> Option<(f64, bool)> {
    let (open, high, low) = (bar.open.to_f64(), bar.high.to_f64(), bar.low.to_f64());
    let (best, worst) = match position.direction {
        TradeDirection::Long => (high, low),
        TradeDirection::Short => (low, high),
    };
    let minutes = bar.time.as_u64().saturating_sub(entry_time) / MS_PER_MINUTE;
    let skip_roi = set.header.ignore_roi_if_entry_signal && previous.enters(position.direction);
    let target = set
        .roi
        .iter()
        .rev()
        .find(|(from, _)| *from <= minutes)
        .filter(|_| !skip_roi)
        .map(|(_, ratio)| position.target_price(*ratio, fee));
    let sign = position.sign();
    let reached = move |price: f64, target: f64| sign * (price - target) >= 0.0;

    if index > position.entry_index {
        if position.at_or_worse(open, position.stop) {
            return Some((open, true));
        }
        if target.is_some_and(|t| reached(open, t)) {
            return Some((open, true));
        }
    }
    // A bar that breaks the stop it opened with is out there; its other extreme
    // may have come later and must not raise the stop first.
    if position.at_or_worse(worst, position.stop) {
        return Some((position.stop, false));
    }
    let entry_bar_fill = position.trail(&set.header, best, fee);
    if position.at_or_worse(worst, position.stop) {
        let stop = match entry_bar_fill {
            Some(fill) if index == position.entry_index => {
                // Never a price the bar did not trade.
                if position.at_or_worse(fill, worst) {
                    worst
                } else {
                    fill
                }
            }
            _ => position.stop,
        };
        // With a trailing stop raised above the target, keep the worse price.
        let price = match target {
            Some(t) if position.at_or_worse(t, stop) && reached(best, t) => t,
            _ => stop,
        };
        return Some((price, false));
    }
    target.filter(|t| reached(best, *t)).map(|t| (t, false))
}

fn make_trade(
    bars: &[ResearchBar],
    position: &Position,
    exit_index: usize,
    exit_price: f64,
    hold_bars: usize,
    costs: CostModel,
    notional: f64,
) -> SimulatedTrade {
    let entry_time = bars[position.entry_index].time;
    let exit_time = bars[exit_index].time;
    let units = notional / position.entry_price;
    let gross_pnl = position.sign() * (exit_price - position.entry_price) * units;
    let cost = costs.round_trip_cost(
        notional,
        exit_price * units,
        exit_time.as_u64().saturating_sub(entry_time.as_u64()),
    );
    SimulatedTrade {
        entry_time,
        exit_time,
        direction: position.direction,
        entry_price: position.entry_price,
        exit_price,
        gross_pnl,
        cost,
        net_pnl: gross_pnl - cost,
        hold_bars,
    }
}

/// Simulate over `bars`, where `flags` are the signals of those same bars.
#[allow(clippy::too_many_arguments)]
pub(super) fn simulate<F: FnMut() -> bool>(
    bars: &[ResearchBar],
    flags: &[BarFlags],
    set: &SignalSet,
    costs: CostModel,
    notional: f64,
    exit_model: ExitModel,
    should_cancel: &mut F,
) -> Result<Vec<SimulatedTrade>, SignalError> {
    let fee = costs.fee_bps_per_side / 10_000.0;
    let rules = exit_model == ExitModel::StrategyRules;
    let mut trades = Vec::new();
    let mut position: Option<Position> = None;

    // Bar `index` acts on the signals of the bar before it.
    for index in 1..bars.len() {
        if index & 255 == 0 && should_cancel() {
            return Err(ResearchError::Cancelled.into());
        }
        let bar = &bars[index];
        let previous = flags[index - 1];
        let open = bar.open.to_f64();

        if let Some(held) = &position
            && set.header.use_exit_signal
            && index > held.entry_index
            && previous.exits(held.direction)
            && !previous.enters(held.direction)
            && (!set.header.exit_profit_only
                || held.profit_ratio(open, fee) > set.header.exit_profit_offset)
        {
            trades.push(make_trade(
                bars,
                held,
                index,
                open,
                index - held.entry_index,
                costs,
                notional,
            ));
            position = None;
        }

        if position.is_none()
            && let Some(direction) = previous.entry()
        {
            let mut opened = Position {
                direction,
                entry_index: index,
                entry_price: open,
                stop: 0.0,
            };
            opened.stop = open * (1.0 + opened.sign() * set.header.stoploss);
            position = Some(opened);
        }

        if rules
            && let Some(held) = &mut position
            && let entry_time = bars[held.entry_index].time.as_u64()
            && let Some((price, at_open)) =
                rule_exit(set, held, bar, index, previous, fee, entry_time)
        {
            // A bar that was left at its open was not held.
            let hold = index - held.entry_index + usize::from(!at_open);
            trades.push(make_trade(bars, held, index, price, hold, costs, notional));
            position = None;
        }
    }

    if let Some(held) = &position {
        let last = bars.len() - 1;
        let price = bars[last].close.to_f64();
        let hold = last - held.entry_index + 1;
        trades.push(make_trade(bars, held, last, price, hold, costs, notional));
    }
    Ok(trades)
}

fn check_money(costs: CostModel, capital: f64, notional: f64) -> Result<(), SignalError> {
    costs.validate()?;
    if !(capital.is_finite() && capital > 0.0 && notional.is_finite() && notional > 0.0) {
        return Err(SignalError::InvalidArgument(
            "capital and position notional must be positive".to_owned(),
        ));
    }
    Ok(())
}

/// Trades taken inside `window` by following `set`'s signals on `dataset`.
///
/// Check [`SignalSet::is_trusted`] before presenting the result as evidence, or
/// use [`evaluate_signals_holdout`], which carries the flag with the numbers.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_signals<F: FnMut() -> bool>(
    dataset: &ResearchDataset,
    set: &SignalSet,
    costs: CostModel,
    capital: f64,
    notional: f64,
    window: TimeWindow,
    exit_model: ExitModel,
    mut should_cancel: F,
) -> Result<Vec<SimulatedTrade>, SignalError> {
    check_money(costs, capital, notional)?;
    dataset.validate()?;
    set.check_dataset(dataset)?;
    let start = dataset.bars.partition_point(|b| b.time < window.start);
    let end = dataset.bars.partition_point(|b| b.time <= window.end);
    let bars = &dataset.bars[start..end.max(start)];
    set.check_coverage(bars)?;
    let flags = flags_per_bar(bars, set);
    simulate(
        bars,
        &flags,
        set,
        costs,
        notional,
        exit_model,
        &mut should_cancel,
    )
}

/// Holdout result of a signal set next to matched random entries.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SignalHoldoutReport {
    /// False when the look-ahead check failed or did not run. The numbers below
    /// are then not evidence of anything and must not be shown as valid.
    pub trusted: bool,
    pub lookahead: LookaheadStatus,
    pub strategy: String,
    pub strategy_sha256: String,
    pub dataset_hash: DatasetHash,
    pub exit_model: ExitModel,
    pub not_modelled: Vec<String>,
    pub long_trades: usize,
    pub short_trades: usize,
    pub holdout: PerformanceMetrics,
    pub baseline: RandomEntryBaseline,
}

impl SignalHoldoutReport {
    /// True only for a trusted file with trades that beat random entry at
    /// `alpha`. Not corrected for testing several strategies or pairs.
    pub fn beats_random(&self, alpha: f64) -> bool {
        self.trusted
            && self.holdout.trade_count > 0
            && self.holdout.total_net_pnl > 0.0
            && self.baseline.empirical_p_value <= alpha
    }
}

/// Evaluate on the chronological holdout only.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_signals_holdout<F: FnMut() -> bool>(
    dataset: &ResearchDataset,
    set: &SignalSet,
    costs: CostModel,
    capital: f64,
    notional: f64,
    holdout: &HoldoutSpec,
    calendar: &TradingCalendar,
    exit_model: ExitModel,
    seed: u64,
    iterations: usize,
    mut should_cancel: F,
) -> Result<SignalHoldoutReport, SignalError> {
    check_money(costs, capital, notional)?;
    holdout.validate()?;
    if iterations == 0 || iterations > 100_000 {
        return Err(SignalError::InvalidArgument(
            "iterations must be between 1 and 100000".to_owned(),
        ));
    }
    dataset.validate()?;
    set.check_dataset(dataset)?;
    let split = split_dataset_chronological(dataset, holdout, calendar)?;
    let bars = &split.active_bars[split.holdout_start_idx..];
    set.check_coverage(bars)?;
    let flags = flags_per_bar(bars, set);
    let trades = simulate(
        bars,
        &flags,
        set,
        costs,
        notional,
        exit_model,
        &mut should_cancel,
    )?;
    let long_trades = trades
        .iter()
        .filter(|t| t.direction == TradeDirection::Long)
        .count();
    let short_trades = trades.len() - long_trades;
    let metrics = summarize_trades(
        MetricScope::HoldoutOnly,
        split.holdout_window,
        capital,
        trades,
    );
    let baseline = matched_baseline(
        bars,
        &metrics,
        seed,
        iterations,
        costs,
        capital,
        notional,
        &mut should_cancel,
    )?;
    Ok(SignalHoldoutReport {
        trusted: set.is_trusted(),
        lookahead: set.header.lookahead.status,
        strategy: set.header.strategy.clone(),
        strategy_sha256: set.header.strategy_sha256.clone(),
        dataset_hash: dataset.dataset_hash(),
        exit_model,
        not_modelled: set
            .header
            .not_modelled
            .iter()
            .cloned()
            .chain(
                set.header
                    .missing_data
                    .iter()
                    .map(|name| format!("missing data: {name}")),
            )
            .collect(),
        long_trades,
        short_trades,
        holdout: metrics,
        baseline,
    })
}

fn shuffle<T>(values: &mut [T], rng: &mut SplitMix64) {
    for i in (1..values.len()).rev() {
        values.swap(i, rng.gen_range_usize(i + 1));
    }
}

/// Random entries with exactly the strategy's trade count, hold lengths and
/// long/short mix, placed without overlap and filled open-to-close.
#[allow(clippy::too_many_arguments)]
fn matched_baseline<F: FnMut() -> bool>(
    bars: &[ResearchBar],
    strategy: &PerformanceMetrics,
    seed: u64,
    iterations: usize,
    costs: CostModel,
    capital: f64,
    notional: f64,
    should_cancel: &mut F,
) -> Result<RandomEntryBaseline, SignalError> {
    let count = strategy.trade_count;
    let mut holds: Vec<usize> = strategy.trades.iter().map(|t| t.hold_bars.max(1)).collect();
    let mut sides: Vec<TradeDirection> = strategy.trades.iter().map(|t| t.direction).collect();
    // The first bar cannot be entered: there is no signal candle before it.
    let used: usize = holds.iter().sum();
    let free = bars.len().saturating_sub(1).checked_sub(used);
    let (Some(free), true) = (free, count > 0) else {
        return Ok(RandomEntryBaseline {
            iterations: 0,
            seed,
            mean_net_expectancy: 0.0,
            median_net_expectancy: 0.0,
            std_net_expectancy: 0.0,
            mean_max_drawdown_pct: 0.0,
            mean_total_net_pnl: 0.0,
            mean_trade_count: 0.0,
            empirical_p_value: 1.0,
            excess_net_expectancy: 0.0,
        });
    };

    let mut rng = SplitMix64::new(seed);
    let mut expectancies = Vec::with_capacity(iterations);
    let mut drawdowns = Vec::with_capacity(iterations);
    let mut totals = Vec::with_capacity(iterations);
    let mut exceed = 0usize;
    for _ in 0..iterations {
        if should_cancel() {
            return Err(ResearchError::Cancelled.into());
        }
        shuffle(&mut holds, &mut rng);
        shuffle(&mut sides, &mut rng);
        let mut gaps: Vec<usize> = (0..count).map(|_| rng.gen_range_usize(free + 1)).collect();
        gaps.sort_unstable();
        let mut taken = 1;
        let trades = gaps
            .iter()
            .zip(holds.iter().zip(&sides))
            .map(|(&gap, (&hold, &side))| {
                let entry = taken + gap;
                taken += hold;
                execute_trade(
                    &bars[entry],
                    &bars[entry + hold - 1],
                    side,
                    hold,
                    costs,
                    notional,
                )
            })
            .collect();
        let summary = summarize_trades(MetricScope::HoldoutOnly, strategy.window, capital, trades);
        if summary.net_expectancy >= strategy.net_expectancy {
            exceed += 1;
        }
        expectancies.push(summary.net_expectancy);
        drawdowns.push(summary.max_drawdown_pct);
        totals.push(summary.total_net_pnl);
    }
    let average = mean(&expectancies);
    let deviation = std_dev(&expectancies, average);
    Ok(RandomEntryBaseline {
        iterations,
        seed,
        mean_net_expectancy: average,
        std_net_expectancy: deviation,
        median_net_expectancy: median(&mut expectancies),
        mean_max_drawdown_pct: mean(&drawdowns),
        mean_total_net_pnl: mean(&totals),
        mean_trade_count: count as f64,
        empirical_p_value: (exceed + 1) as f64 / (iterations + 1) as f64,
        excess_net_expectancy: strategy.net_expectancy - average,
    })
}

/// One trade as Freqtrade reported it. `profit_ratio` is relative to the stake
/// and includes leverage and fees; it is not comparable with our figures.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct FreqtradeTrade {
    pub pair: String,
    pub open_timestamp: u64,
    pub close_timestamp: u64,
    pub open_rate: f64,
    pub close_rate: f64,
    pub is_short: bool,
    pub profit_ratio: f64,
    pub profit_abs: f64,
    #[serde(default)]
    pub leverage: Option<f64>,
    #[serde(default)]
    pub stake_amount: f64,
    #[serde(default)]
    pub fee_open: f64,
    #[serde(default)]
    pub fee_close: f64,
    #[serde(default)]
    pub funding_fees: Option<f64>,
    #[serde(default)]
    pub exit_reason: String,
    #[serde(default)]
    pub enter_tag: Option<String>,
}

impl FreqtradeTrade {
    /// The same fills costed by this engine at a fixed unleveraged notional.
    pub fn to_simulated(
        &self,
        timeframe: Timeframe,
        costs: CostModel,
        notional: f64,
    ) -> SimulatedTrade {
        let direction = if self.is_short {
            TradeDirection::Short
        } else {
            TradeDirection::Long
        };
        let held = self.close_timestamp.saturating_sub(self.open_timestamp);
        let candles = (held / timeframe.to_milliseconds().max(1)) as usize;
        // Signal exits fill at the close candle's open, so that candle was not
        // held; stop, ROI and other exits happen inside it.
        let at_open = matches!(self.exit_reason.as_str(), "exit_signal");
        let hold_bars = if at_open { candles } else { candles + 1 }.max(1);
        let sign = if self.is_short { -1.0 } else { 1.0 };
        let units = notional / self.open_rate;
        let gross_pnl = sign * (self.close_rate - self.open_rate) * units;
        let cost = costs.round_trip_cost(notional, self.close_rate * units, held);
        SimulatedTrade {
            entry_time: UnixMs::from_millis(self.open_timestamp),
            exit_time: UnixMs::from_millis(self.close_timestamp),
            direction,
            entry_price: self.open_rate,
            exit_price: self.close_rate,
            gross_pnl,
            cost,
            net_pnl: gross_pnl - cost,
            hold_bars,
        }
    }
}

/// One strategy's result from a Freqtrade backtest file, with its own totals.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct FreqtradeBacktest {
    #[serde(default)]
    pub strategy_name: String,
    pub timeframe: String,
    #[serde(default)]
    pub trading_mode: String,
    #[serde(default)]
    pub stoploss: f64,
    #[serde(default)]
    pub starting_balance: f64,
    #[serde(default)]
    pub profit_total: f64,
    #[serde(default)]
    pub profit_total_abs: f64,
    pub trades: Vec<FreqtradeTrade>,
}

impl FreqtradeBacktest {
    pub fn timeframe(&self) -> Option<Timeframe> {
        parse_timeframe(&self.timeframe)
    }
}

#[derive(Deserialize)]
struct FreqtradeFile {
    strategy: BTreeMap<String, FreqtradeBacktest>,
}

/// Load a Freqtrade `backtest-result-*.json`, one entry per strategy in it.
///
/// Zipped results are not read; unzip them first (no zip dependency here).
pub fn load_freqtrade_backtest(path: &Path) -> Result<Vec<FreqtradeBacktest>, SignalError> {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        return Err(SignalError::Backtest(
            "zip archives are not read; extract the .json result first".to_owned(),
        ));
    }
    let file = open_bounded(path, MAX_BACKTEST_BYTES)?;
    parse_freqtrade_backtest(BufReader::new(file))
}

fn parse_freqtrade_backtest(reader: impl Read) -> Result<Vec<FreqtradeBacktest>, SignalError> {
    let parsed: FreqtradeFile =
        serde_json::from_reader(reader).map_err(|e| SignalError::Backtest(e.to_string()))?;
    let mut results = Vec::with_capacity(parsed.strategy.len());
    for (name, mut result) in parsed.strategy {
        result.strategy_name = name;
        let valid = result.trades.iter().all(|t| {
            t.open_rate.is_finite()
                && t.open_rate > 0.0
                && t.close_rate.is_finite()
                && t.close_rate > 0.0
                && t.close_timestamp >= t.open_timestamp
                && t.profit_abs.is_finite()
        });
        if !valid {
            return Err(SignalError::Backtest(format!(
                "{}: a trade has invalid prices or times",
                result.strategy_name
            )));
        }
        results.push(result);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{InstrumentId, Ticker, TickerInfo, adapter::Exchange};

    const HOUR: u64 = 3_600_000;
    const T0: u64 = 1_704_067_200_000;

    fn dataset(ohlc: &[[f64; 4]]) -> ResearchDataset {
        let instrument = InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ));
        let bars = ohlc
            .iter()
            .enumerate()
            .map(|(i, [o, h, l, c])| {
                ResearchBar::new(
                    UnixMs::from_millis(T0 + i as u64 * HOUR),
                    *o,
                    *h,
                    *l,
                    *c,
                    1.0,
                )
            })
            .collect();
        ResearchDataset::new(instrument, Timeframe::H1, bars).expect("valid")
    }

    fn header(extra: &str, status: &str) -> String {
        format!(
            r#"{{"schema":"flowsurface-signals-v1","strategy":"Toy","strategy_sha256":"x","algotrading_revision":"r","pair":"BTC/USDT:USDT","timeframe":"1h","can_short":true,"lookahead":{{"status":"{status}"}},"unknown_field":1{extra}}}"#
        )
    }

    fn signal(bar: u64, side: &str, kind: &str) -> String {
        format!(
            r#"{{"t":{},"side":"{side}","kind":"{kind}","tag":"a"}}"#,
            T0 + bar * HOUR
        )
    }

    fn set(extra: &str, status: &str, lines: &[String]) -> SignalSet {
        let text = format!("{}\n{}\n", header(extra, status), lines.join("\n"));
        SignalSet::from_reader(text.as_bytes()).expect("loads")
    }

    fn free() -> CostModel {
        CostModel::new(0.0, 0.0, 0.0, 0.0).expect("valid")
    }

    fn run(data: &ResearchDataset, set: &SignalSet, model: ExitModel) -> Vec<SimulatedTrade> {
        let window = TimeWindow {
            start: data.bars[0].time,
            end: data.bars[data.bars.len() - 1].time,
            bar_count: data.bars.len(),
        };
        evaluate_signals(data, set, free(), 10_000.0, 1_000.0, window, model, || {
            false
        })
        .expect("evaluates")
    }

    const FLAT: [f64; 4] = [100.0, 101.0, 99.0, 100.0];

    #[test]
    fn entry_and_exit_fill_at_the_next_open() {
        let data = dataset(&[
            FLAT,
            [102.0, 103.0, 101.0, 102.0],
            FLAT,
            [105.0, 106.0, 104.0, 105.0],
        ]);
        let s = set(
            r#","stoploss":-0.5"#,
            "clean",
            &[signal(0, "long", "entry"), signal(2, "long", "exit")],
        );
        let trades = run(&data, &s, ExitModel::SignalOnly);
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].entry_price, 102.0);
        assert_eq!(trades[0].exit_price, 105.0);
        assert_eq!(trades[0].entry_time, data.bars[1].time);
        assert_eq!(trades[0].hold_bars, 2);
    }

    #[test]
    fn a_bar_touching_stop_and_target_is_a_stop() {
        let data = dataset(&[FLAT, [100.0, 120.0, 80.0, 100.0], FLAT]);
        let s = set(
            r#","stoploss":-0.1,"minimal_roi":{"0":0.1}"#,
            "clean",
            &[signal(0, "long", "entry")],
        );
        let trades = run(&data, &s, ExitModel::StrategyRules);
        assert_eq!(trades[0].exit_price, 90.0);
        assert_eq!(trades[0].hold_bars, 1);

        let short = set(
            r#","stoploss":-0.1,"minimal_roi":{"0":0.1}"#,
            "clean",
            &[signal(0, "short", "entry")],
        );
        let trades = run(&data, &short, ExitModel::StrategyRules);
        assert!((trades[0].exit_price - 110.0).abs() < 1e-9);
        assert!(trades[0].gross_pnl < 0.0);
    }

    #[test]
    fn gaps_fill_at_the_open_and_roi_steps_down_with_time() {
        let data = dataset(&[FLAT, FLAT, [70.0, 71.0, 69.0, 70.0], FLAT]);
        let s = set(
            r#","stoploss":-0.1"#,
            "clean",
            &[signal(0, "long", "entry")],
        );
        assert_eq!(run(&data, &s, ExitModel::StrategyRules)[0].exit_price, 70.0);

        let data = dataset(&[
            FLAT,
            [100.0, 103.0, 99.0, 100.0],
            [100.0, 103.0, 99.0, 100.0],
        ]);
        let s = set(
            r#","stoploss":-0.1,"minimal_roi":{"0":0.05,"60":0.02}"#,
            "clean",
            &[signal(0, "long", "entry")],
        );
        let trades = run(&data, &s, ExitModel::StrategyRules);
        assert!((trades[0].exit_price - 102.0).abs() < 1e-9);
        assert_eq!(trades[0].hold_bars, 2);
    }

    #[test]
    fn trailing_stop_ratchets_from_the_high() {
        let data = dataset(&[
            FLAT,
            [100.0, 110.0, 100.0, 109.0],
            [109.0, 109.0, 105.0, 106.0],
        ]);
        let s = set(
            r#","stoploss":-0.1,"trailing_stop":true,"trailing_stop_positive":0.02,"trailing_stop_positive_offset":0.05,"trailing_only_offset_is_reached":true"#,
            "clean",
            &[signal(0, "long", "entry")],
        );
        let trades = run(&data, &s, ExitModel::StrategyRules);
        // Entry bar: price reaches the 105 offset, then falls 2% of the entry.
        assert!((trades[0].exit_price - 103.0).abs() < 1e-9);

        // Without the offset rule the worst path starts falling at once.
        let s = set(
            r#","stoploss":-0.1,"trailing_stop":true,"trailing_stop_positive":0.02"#,
            "clean",
            &[signal(0, "long", "entry")],
        );
        let trades = run(&data, &s, ExitModel::StrategyRules);
        assert!(
            (trades[0].exit_price - 100.0).abs() < 1e-9,
            "bar low caps it"
        );
    }

    #[test]
    fn a_later_bar_trails_but_cannot_rescue_a_broken_stop() {
        let rules = r#","stoploss":-0.1,"trailing_stop":true,"trailing_stop_positive":0.02,"trailing_stop_positive_offset":0.05,"trailing_only_offset_is_reached":true"#;
        let exit = |side: &str, bar: [f64; 4]| {
            let data = dataset(&[FLAT, FLAT, bar, FLAT]);
            let s = set(rules, "clean", &[signal(0, side, "entry")]);
            run(&data, &s, ExitModel::StrategyRules)[0].exit_price
        };
        // The low stays above the old stop, so the high moves it to 107.8.
        assert!((exit("long", [100.0, 110.0, 95.0, 100.0]) - 107.8).abs() < 1e-9);
        // The low breaks the old stop at 90: the high cannot help any more.
        assert!((exit("long", [100.0, 110.0, 85.0, 100.0]) - 90.0).abs() < 1e-9);
        assert!((exit("short", [100.0, 115.0, 90.0, 100.0]) - 110.0).abs() < 1e-9);
    }

    #[test]
    fn closed_form_trailing_stop_matches_the_ratchet_at_every_step() {
        let fee = 0.0005;
        let rules = [
            r#","stoploss":-0.05,"trailing_stop":true,"trailing_stop_positive":0.02,"trailing_stop_positive_offset":0.04,"trailing_only_offset_is_reached":true"#,
            r#","stoploss":-0.05,"trailing_stop":true,"trailing_stop_positive":0.08,"trailing_stop_positive_offset":0.03"#,
            r#","stoploss":-0.05,"trailing_stop":true,"trailing_stop_positive_offset":0.03,"trailing_only_offset_is_reached":true"#,
            r#","stoploss":-0.02,"trailing_stop":true,"trailing_stop_positive":0.05,"trailing_stop_positive_offset":0.01"#,
        ];
        for extra in rules {
            for (direction, sign, side) in [
                (TradeDirection::Long, 1.0, "long"),
                (TradeDirection::Short, -1.0, "short"),
            ] {
                let s = set(extra, "clean", &[signal(0, side, "entry")]);
                let header = s.header();
                let rule = TrailRule {
                    stoploss: header.stoploss,
                    positive: header.trailing_stop_positive,
                    offset: header.trailing_stop_positive_offset,
                    only_offset_reached: header.trailing_only_offset_is_reached,
                };
                // Before the offset the stop moves with the best price; after it, the
                // closed form uses the offset price. Only a step-wise path can differ
                // from that by about one price step, when the positive distance is
                // wider than the stoploss.
                let tolerance = if rule.positive.is_some() && !rule.only_offset_reached {
                    0.05
                } else {
                    1e-9
                };
                let mut position = Position {
                    direction,
                    entry_index: 0,
                    entry_price: 100.0,
                    stop: 100.0 * (1.0 + sign * header.stoploss),
                };
                let original = position.stop;
                let mut peak: f64 = 100.0;
                for k in 0..600 {
                    let k = f64::from(k);
                    // Up and down, with a slow trend: the best price keeps its peak.
                    let best = 100.0 * (1.0 + sign * (0.0002 * k + 0.03 * (k / 300.0).sin()));
                    peak = if sign > 0.0 {
                        peak.max(best)
                    } else {
                        peak.min(best)
                    };
                    let before = position.stop;
                    position.trail(header, best, fee);
                    assert!(sign * (position.stop - before) >= 0.0, "stop moved back");
                    let closed = trailing_stop_at_best(rule, sign, 100.0, peak, fee);
                    let expected = match closed {
                        Some(stop) if sign * (stop - original) > 0.0 => stop,
                        _ => original,
                    };
                    assert!(
                        (position.stop - expected).abs() <= tolerance,
                        "{side} {extra}: step {k}: ratchet {} closed form {expected}",
                        position.stop
                    );
                }
            }
        }
    }

    #[test]
    fn roi_is_held_back_only_by_a_signal_already_known() {
        let data = dataset(&[FLAT, FLAT, [100.0, 106.0, 99.5, 100.0], FLAT, FLAT]);
        let exits = |signal_bar: u64| {
            let s = set(
                r#","stoploss":-0.5,"minimal_roi":{"0":0.05},"ignore_roi_if_entry_signal":true"#,
                "clean",
                &[
                    signal(0, "long", "entry"),
                    signal(signal_bar, "long", "entry"),
                ],
            );
            run(&data, &s, ExitModel::StrategyRules)[0].exit_price
        };
        assert!(
            (exits(1) - 100.0).abs() < 1e-9,
            "known before the bar: hold"
        );
        assert!((exits(2) - 105.0).abs() < 1e-9, "only known at its close");
    }

    #[test]
    fn exports_that_miss_part_of_the_window_are_refused() {
        let data = dataset(&[FLAT, FLAT, FLAT, FLAT]);
        let window = TimeWindow {
            start: data.bars[0].time,
            end: data.bars[3].time,
            bar_count: 4,
        };
        let check = |extra: &str, line: String| {
            let s = set(&format!(r#","stoploss":-0.5{extra}"#), "clean", &[line]);
            evaluate_signals(
                &data,
                &s,
                free(),
                10_000.0,
                1_000.0,
                window,
                ExitModel::SignalOnly,
                || false,
            )
            .map(|_| ())
        };
        let range = |end: u64| format!(r#","range":{{"start":{T0},"end":{}}}"#, T0 + end * HOUR);
        assert!(check(&range(3), signal(0, "long", "entry")).is_ok());
        assert!(matches!(
            check(&range(2), signal(0, "long", "entry")),
            Err(SignalError::DatasetMismatch(_))
        ));
        let off_grid =
            signal(0, "long", "entry").replace(&T0.to_string(), &(T0 + 60_000).to_string());
        assert!(matches!(
            check(&range(3), off_grid),
            Err(SignalError::DatasetMismatch(_))
        ));
    }

    #[test]
    fn open_positions_close_at_the_window_end_and_costs_match_the_engine() {
        let data = dataset(&[FLAT, FLAT, [100.0, 111.0, 99.0, 110.0]]);
        let s = set(
            r#","stoploss":-0.5"#,
            "clean",
            &[signal(0, "long", "entry")],
        );
        let costs = CostModel::new(4.0, 2.0, 1.0, 0.25).expect("valid");
        let window = TimeWindow {
            start: data.bars[0].time,
            end: data.bars[2].time,
            bar_count: 3,
        };
        let trades = evaluate_signals(
            &data,
            &s,
            costs,
            10_000.0,
            1_000.0,
            window,
            ExitModel::SignalOnly,
            || false,
        )
        .expect("evaluates");
        let expected = execute_trade(
            &data.bars[1],
            &data.bars[2],
            TradeDirection::Long,
            2,
            costs,
            1_000.0,
        );
        assert_eq!(trades, vec![expected]);
    }

    #[test]
    fn loader_rejects_bad_files() {
        let good = header(r#","stoploss":-0.1"#, "clean");
        let load = |text: String| SignalSet::from_reader(text.as_bytes()).map(|_| ());
        assert!(load(good.clone()).is_ok());
        assert!(matches!(
            load(good.replace("signals-v1", "signals-v2")),
            Err(SignalError::Version(_))
        ));
        assert!(matches!(
            load(format!(
                "{good}\n{}\n{}",
                signal(3, "long", "entry"),
                signal(1, "long", "exit")
            )),
            Err(SignalError::OutOfOrder { line: 3 })
        ));
        assert!(matches!(
            load(format!("{good}\n{{\"t\":1}}")),
            Err(SignalError::Malformed { line: 2, .. })
        ));
        assert!(load(header(r#","stoploss":0.1"#, "clean")).is_err());
        assert!(load(header("", "clean")).is_err());
        assert!(load(String::new()).is_err());
        assert!(load(format!("{good}\n{}", " ".repeat(MAX_LINE_BYTES + 1))).is_err());
    }

    #[test]
    fn other_datasets_are_refused() {
        let data = dataset(&[FLAT, FLAT]);
        let s = set(r#","stoploss":-0.1"#, "clean", &[]);
        let mut wrong = s.clone();
        wrong.header.pair = "SOL/USDT:USDT".to_owned();
        assert!(wrong.check_dataset(&data).is_err());
        wrong = s.clone();
        wrong.timeframe = Timeframe::H4;
        assert!(wrong.check_dataset(&data).is_err());
        assert!(s.check_dataset(&data).is_ok());
    }

    #[test]
    fn holdout_baseline_matches_the_strategy_and_biased_files_are_untrusted() {
        let bars: Vec<[f64; 4]> = (0..400)
            .map(|i| {
                let open = 100.0 + f64::from(i % 20);
                let close = 100.0 + f64::from((i + 1) % 20);
                [open, open.max(close) + 1.0, open.min(close) - 1.0, close]
            })
            .collect();
        let data = dataset(&bars);
        let mut lines = Vec::new();
        for start in (0..380).step_by(20) {
            lines.push(signal(start, "long", "entry"));
            lines.push(signal(start + 15, "long", "exit"));
            lines.push(signal(start + 16, "short", "entry"));
            lines.push(signal(start + 18, "short", "exit"));
        }
        let evaluate = |status: &str| {
            evaluate_signals_holdout(
                &data,
                &set(r#","stoploss":-0.5"#, status, &lines),
                free(),
                10_000.0,
                1_000.0,
                &HoldoutSpec {
                    train_fraction: 0.5,
                    purge_bars: 2,
                    min_holdout_bars: 20,
                },
                &TradingCalendar::crypto_24x7_utc(),
                ExitModel::SignalOnly,
                7,
                200,
                || false,
            )
            .expect("evaluates")
        };
        let report = evaluate("clean");
        assert!(report.trusted && report.long_trades > 5 && report.short_trades > 5);
        assert_eq!(
            report.baseline.mean_trade_count,
            report.holdout.trade_count as f64
        );
        assert!(report.holdout.trades[0].entry_time > report.holdout.window.start);
        assert!(report.beats_random(0.05), "{:?}", report.baseline);
        assert_eq!(report, evaluate("clean"));

        for status in ["biased", "unchecked"] {
            let report = evaluate(status);
            assert!(!report.trusted && !report.beats_random(1.0));
        }
    }

    #[test]
    fn freqtrade_results_keep_their_own_profit() {
        let text = r#"{"strategy":{"Toy":{"timeframe":"1h","trading_mode":"futures","trades":[
            {"pair":"BTC/USDT:USDT","open_timestamp":0,"close_timestamp":7200000,"open_rate":100.0,
             "close_rate":110.0,"is_short":false,"profit_ratio":0.19,"profit_abs":19.0,
             "leverage":2.0,"exit_reason":"roi","orders":[]}]}},"strategy_comparison":[]}"#;
        let results = parse_freqtrade_backtest(text.as_bytes()).expect("parses");
        let trade = &results[0].trades[0];
        assert_eq!(
            (results[0].strategy_name.as_str(), trade.profit_abs),
            ("Toy", 19.0)
        );
        let ours = trade.to_simulated(Timeframe::H1, free(), 1_000.0);
        assert_eq!((ours.hold_bars, ours.net_pnl), (3, 100.0));
        assert!(parse_freqtrade_backtest(&br#"{"strategy":{"Toy":{}}}"#[..]).is_err());
        assert!(load_freqtrade_backtest(Path::new("result.zip")).is_err());
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;

    fn line(extra: &str) -> String {
        format!(
            r#"{{"schema":"flowsurface-signals-v1","strategy":"Toy","strategy_sha256":"x","algotrading_revision":"r","pair":"BTC/USDT:USDT","timeframe":"1h","stoploss":-0.1,"lookahead":{{"status":"clean"}}{extra}}}"#
        )
    }

    fn header(text: &str) -> Result<SignalHeader, SignalError> {
        SignalSet::from_reader(format!("{text}\n").as_bytes()).map(|set| set.header().clone())
    }

    #[test]
    fn an_export_from_before_the_settings_fields_still_loads() {
        let parsed = header(&line("")).expect("old files load");
        assert_eq!(parsed.strategy_file, None);
        assert!(parsed.params.is_empty());
        assert!(parsed.variant.is_empty());
        assert!(parsed.param_space.is_empty());
        assert_eq!(parsed.variant_label(), None);
    }

    #[test]
    fn a_variant_is_labelled_in_order() {
        let parsed = header(&line(
            r#","variant":{"ema_fast":7,"atr_multiplier":1.5},"params":{"ema_fast":7}"#,
        ))
        .expect("loads");
        assert_eq!(
            parsed.variant_label().as_deref(),
            Some("atr_multiplier=1.5, ema_fast=7")
        );
    }

    #[test]
    fn a_null_variant_is_a_plain_export() {
        let parsed = header(&line(r#","variant":null"#)).expect("loads");
        assert!(parsed.variant.is_empty());
        assert_eq!(parsed.variant_label(), None);
    }

    #[test]
    fn a_malformed_param_space_is_empty_and_the_file_still_loads() {
        let parsed = header(&line(r#","param_space":"oops""#)).expect("loads");
        assert!(parsed.param_space.is_empty());
        let parsed = header(&line(r#","param_space":{"a":5}"#)).expect("loads");
        assert!(parsed.param_space.is_empty());
    }

    #[test]
    fn a_well_formed_param_space_is_read() {
        let parsed = header(&line(
            r#","param_space":{"ema_fast":{"type":"int","low":2,"high":50,"default":9,"space":"buy"},"mode":{"type":"categorical","options":["a","b"],"default":"a"}}"#,
        ))
        .expect("loads");
        let ema = &parsed.param_space["ema_fast"];
        assert_eq!(ema.kind, "int");
        assert_eq!((ema.low, ema.high), (Some(2.0), Some(50.0)));
        assert_eq!(ema.default, serde_json::json!(9));
        assert_eq!(
            parsed.param_space["mode"].options.as_ref().map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn the_strategy_file_name_is_read_when_present() {
        let parsed = header(&line(r#","strategy_file":"toy.py""#)).expect("loads");
        assert_eq!(parsed.strategy_file.as_deref(), Some("toy.py"));
    }

    #[test]
    fn peek_header_reads_only_the_first_line() {
        let dir = std::env::temp_dir().join(format!("peek-header-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("one.jsonl");
        std::fs::write(&path, format!("{}\nthis line is not read\n", line(""))).expect("write");
        let parsed = SignalSet::peek_header(&path).expect("header");
        assert_eq!(parsed.strategy, "Toy");
        std::fs::write(dir.join("other.jsonl"), "{\"schema\":\"other\"}\n").expect("write");
        assert!(SignalSet::peek_header(&dir.join("other.jsonl")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
