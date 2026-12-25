//! Offline deterministic strategy research, chronological holdout evaluation,
//! random-entry baseline comparison, and multiple-hypothesis correction.
//!
//! Every [`ResearchReport`] carries its full provenance (`run_config`,
//! `costs`, `calendar`, `dataset_hash`, `seed`, `code_revision`) and enforces
//! strict chronological holdout isolation and multiple-test significance rules.

pub mod dataset_io;
pub mod export_runner;
pub mod flow;
pub mod grid;
pub mod lab;
pub mod manual;
pub mod signals;
pub mod signals_walk;
pub mod similar;
pub mod stats;
pub mod trade_marks;
pub mod workbench;

use crate::replay::CanonicalHasher;
use crate::scanner::{OrderBlockConfig, OrderBlockDirection, OrderBlockScanner, ScannerBar};
use chrono::{Datelike, Timelike};
use exchange::{
    InstrumentId, Kline, SessionTag, Timeframe, UnixMs, Volume,
    unit::{Price, PriceStep, Qty},
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Current research report schema version.
pub const RESEARCH_REPORT_SCHEMA_VERSION: u32 = 1;

const MILLIS_PER_DAY_F64: f64 = 86_400_000.0;

/// Typed failures for research configuration, simulation, and report auditing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResearchError {
    #[error("missing required RNG seed")]
    MissingSeed,
    #[error("missing or invalid dataset hash: {0}")]
    InvalidDatasetHash(String),
    #[error("missing code revision")]
    MissingCodeRevision,
    #[error("invalid cost model: {0}")]
    InvalidCostModel(String),
    #[error("invalid trading calendar: {0}")]
    InvalidCalendar(String),
    #[error("invalid dataset: {0}")]
    InvalidDataset(String),
    #[error("invalid holdout configuration: {0}")]
    InvalidHoldoutConfig(String),
    #[error("invalid parameter search configuration: {0}")]
    InvalidSearchConfig(String),
    #[error("in-sample metrics cannot be presented as holdout results: {0}")]
    InSamplePresentedAsHoldout(String),
    #[error("uncorrected multiple comparison cannot be presented as significant: {0}")]
    UncorrectedMultipleComparison(String),
    #[error("report integrity violation: {0}")]
    ReportIntegrityViolation(String),
    #[error("research run cancelled")]
    Cancelled,
}

/// Canonical 64-char lowercase SHA-256 hex digest of an immutable dataset.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct DatasetHash(pub String);

impl DatasetHash {
    pub fn from_hex(hex: impl Into<String>) -> Result<Self, ResearchError> {
        let value = hex.into();
        let hash = Self(value);
        hash.validate()?;
        Ok(hash)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn validate(&self) -> Result<(), ResearchError> {
        if self.0.len() != 64
            || !self
                .0
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(ResearchError::InvalidDatasetHash(format!(
                "expected 64-character lowercase SHA-256 hex digest, got {:?}",
                self.0
            )));
        }
        Ok(())
    }
}

/// Code revision metadata traveling with every research report.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CodeRevision {
    pub revision: String,
    pub crate_version: String,
    pub dirty: Option<bool>,
}

impl CodeRevision {
    pub fn current() -> Self {
        let crate_version = env!("CARGO_PKG_VERSION").to_owned();
        let revision = option_env!("FLOWSURFACE_DATA_GIT_SHA")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("flowsurface-data@{crate_version}"));
        Self {
            revision,
            crate_version,
            dirty: option_env!("FLOWSURFACE_DATA_GIT_DIRTY").map(|dirty| dirty == "true"),
        }
    }

    pub fn new(
        revision: impl Into<String>,
        crate_version: impl Into<String>,
        dirty: Option<bool>,
    ) -> Result<Self, ResearchError> {
        let rev = Self {
            revision: revision.into(),
            crate_version: crate_version.into(),
            dirty,
        };
        rev.validate()?;
        Ok(rev)
    }

    pub fn validate(&self) -> Result<(), ResearchError> {
        if self.revision.trim().is_empty() || self.crate_version.trim().is_empty() {
            return Err(ResearchError::MissingCodeRevision);
        }
        Ok(())
    }
}

/// Explicit transaction, slippage, and carry cost model applied to every trade.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CostModel {
    pub fee_bps_per_side: f64,
    pub slippage_bps_per_side: f64,
    pub funding_bps_per_day: f64,
    pub fixed_fee_per_trade: f64,
}

impl CostModel {
    pub fn new(
        fee_bps_per_side: f64,
        slippage_bps_per_side: f64,
        funding_bps_per_day: f64,
        fixed_fee_per_trade: f64,
    ) -> Result<Self, ResearchError> {
        let model = Self {
            fee_bps_per_side,
            slippage_bps_per_side,
            funding_bps_per_day,
            fixed_fee_per_trade,
        };
        model.validate()?;
        Ok(model)
    }

    pub const fn zero() -> Self {
        Self {
            fee_bps_per_side: 0.0,
            slippage_bps_per_side: 0.0,
            funding_bps_per_day: 0.0,
            fixed_fee_per_trade: 0.0,
        }
    }

    pub fn validate(&self) -> Result<(), ResearchError> {
        for (name, val) in [
            ("fee_bps_per_side", self.fee_bps_per_side),
            ("slippage_bps_per_side", self.slippage_bps_per_side),
            ("funding_bps_per_day", self.funding_bps_per_day),
            ("fixed_fee_per_trade", self.fixed_fee_per_trade),
        ] {
            if !val.is_finite() || val < 0.0 {
                return Err(ResearchError::InvalidCostModel(format!(
                    "{name} must be finite and non-negative, got {val}"
                )));
            }
        }
        Ok(())
    }

    /// Total round-trip cost in quote currency for a trade with given entry/exit
    /// notionals and holding duration in milliseconds.
    pub fn round_trip_cost(&self, entry_notional: f64, exit_notional: f64, holding_ms: u64) -> f64 {
        let side_bps = (self.fee_bps_per_side + self.slippage_bps_per_side) / 10_000.0;
        let execution_cost = (entry_notional + exit_notional) * side_bps;
        let hold_days = (holding_ms as f64) / MILLIS_PER_DAY_F64;
        let funding_cost = entry_notional * (self.funding_bps_per_day / 10_000.0) * hold_days;
        execution_cost + funding_cost + self.fixed_fee_per_trade
    }
}

/// Session and holiday rules under which bars are admitted and evaluated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CalendarKind {
    Continuous24x7Utc,
    ScheduledUtc {
        /// ISO weekday indices: 0 = Monday .. 6 = Sunday.
        weekdays_mon_0: Vec<u8>,
        /// Inclusive UTC minute of day `[0, 1440)`.
        session_start_minute_utc: u16,
        /// Exclusive UTC minute of day `(0, 1440]`.
        session_end_minute_utc: u16,
        /// Holiday dates formatted as `YYYYMMDD`.
        holidays_yyyymmdd: Vec<u32>,
    },
}

/// Trading calendar specification traveling with each run and report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradingCalendar {
    pub id: String,
    pub kind: CalendarKind,
}

impl TradingCalendar {
    pub fn crypto_24x7_utc() -> Self {
        Self {
            id: "UTC-24x7".to_owned(),
            kind: CalendarKind::Continuous24x7Utc,
        }
    }

    pub fn scheduled_utc(
        id: impl Into<String>,
        weekdays_mon_0: Vec<u8>,
        session_start_minute_utc: u16,
        session_end_minute_utc: u16,
        holidays_yyyymmdd: Vec<u32>,
    ) -> Result<Self, ResearchError> {
        let cal = Self {
            id: id.into(),
            kind: CalendarKind::ScheduledUtc {
                weekdays_mon_0,
                session_start_minute_utc,
                session_end_minute_utc,
                holidays_yyyymmdd,
            },
        };
        cal.validate()?;
        Ok(cal)
    }

    pub fn validate(&self) -> Result<(), ResearchError> {
        if self.id.trim().is_empty() {
            return Err(ResearchError::InvalidCalendar(
                "calendar id must be non-empty".to_owned(),
            ));
        }
        if let CalendarKind::ScheduledUtc {
            weekdays_mon_0,
            session_start_minute_utc,
            session_end_minute_utc,
            ..
        } = &self.kind
        {
            if weekdays_mon_0.is_empty() || weekdays_mon_0.iter().any(|&d| d > 6) {
                return Err(ResearchError::InvalidCalendar(
                    "weekdays_mon_0 must contain valid days in 0..=6".to_owned(),
                ));
            }
            if *session_start_minute_utc >= 1440
                || *session_end_minute_utc == 0
                || *session_end_minute_utc > 1440
                || session_start_minute_utc >= session_end_minute_utc
            {
                return Err(ResearchError::InvalidCalendar(format!(
                    "invalid UTC session window [{session_start_minute_utc}, {session_end_minute_utc})"
                )));
            }
        }
        Ok(())
    }

    pub fn is_active(&self, time: UnixMs) -> bool {
        match &self.kind {
            CalendarKind::Continuous24x7Utc => true,
            CalendarKind::ScheduledUtc {
                weekdays_mon_0,
                session_start_minute_utc,
                session_end_minute_utc,
                holidays_yyyymmdd,
            } => {
                let Some(dt) = time.as_datetime_utc() else {
                    return false;
                };
                let weekday = dt.weekday().num_days_from_monday() as u8;
                if !weekdays_mon_0.contains(&weekday) {
                    return false;
                }
                let yyyymmdd = (dt.year() as u32) * 10_000 + dt.month() * 100 + dt.day();
                if holidays_yyyymmdd.contains(&yyyymmdd) {
                    return false;
                }
                let minute_of_day = (dt.hour() * 60 + dt.minute()) as u16;
                minute_of_day >= *session_start_minute_utc
                    && minute_of_day < *session_end_minute_utc
            }
        }
    }

    pub fn session_tag(&self, time: UnixMs) -> SessionTag {
        SessionTag::from_exchange_time(time)
    }
}

/// Chronological train/holdout split configuration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HoldoutSpec {
    /// Fraction of calendar-active bars allocated to the earlier in-sample window.
    pub train_fraction: f64,
    /// Optional purge/embargo gap bars dropped between in-sample and holdout.
    pub purge_bars: usize,
    /// Minimum bars required in the chronological holdout slice.
    pub min_holdout_bars: usize,
}

impl Default for HoldoutSpec {
    fn default() -> Self {
        Self {
            train_fraction: 0.7,
            purge_bars: 0,
            min_holdout_bars: 10,
        }
    }
}

impl HoldoutSpec {
    pub fn validate(&self) -> Result<(), ResearchError> {
        if !self.train_fraction.is_finite()
            || self.train_fraction <= 0.0
            || self.train_fraction >= 1.0
        {
            return Err(ResearchError::InvalidHoldoutConfig(format!(
                "train_fraction must be in (0.0, 1.0), got {}",
                self.train_fraction
            )));
        }
        if self.min_holdout_bars < 2 {
            return Err(ResearchError::InvalidHoldoutConfig(
                "min_holdout_bars must be >= 2".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Multiple-hypothesis correction applied when searching parameter grids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MultipleTestCorrectionMethod {
    Bonferroni,
    HolmBonferroni,
    BenjaminiHochberg,
}

/// Parameterized strategy variants supported by the offline research runner.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum StrategyParams {
    MovingAverageCrossover {
        fast_period: usize,
        slow_period: usize,
        hold_bars: usize,
    },
    MomentumBreakout {
        lookback: usize,
        threshold_bps: f64,
        hold_bars: usize,
    },
    MeanReversionZScore {
        lookback: usize,
        entry_z: f64,
        hold_bars: usize,
    },
    OrderBlockSignal {
        config: OrderBlockConfig,
        hold_bars: usize,
        price_step_f64: f64,
    },
}

impl StrategyParams {
    pub fn validate(&self) -> Result<(), ResearchError> {
        match *self {
            Self::MovingAverageCrossover {
                fast_period,
                slow_period,
                hold_bars,
            } => {
                if fast_period == 0 || slow_period <= fast_period || hold_bars == 0 {
                    return Err(ResearchError::InvalidSearchConfig(format!(
                        "invalid MovingAverageCrossover params: fast={fast_period}, slow={slow_period}, hold={hold_bars}"
                    )));
                }
            }
            Self::MomentumBreakout {
                lookback,
                threshold_bps,
                hold_bars,
            } => {
                if lookback == 0
                    || hold_bars == 0
                    || !threshold_bps.is_finite()
                    || threshold_bps < 0.0
                {
                    return Err(ResearchError::InvalidSearchConfig(format!(
                        "invalid MomentumBreakout params: lookback={lookback}, threshold_bps={threshold_bps}, hold={hold_bars}"
                    )));
                }
            }
            Self::MeanReversionZScore {
                lookback,
                entry_z,
                hold_bars,
            } => {
                if lookback < 2 || hold_bars == 0 || !entry_z.is_finite() || entry_z <= 0.0 {
                    return Err(ResearchError::InvalidSearchConfig(format!(
                        "invalid MeanReversionZScore params: lookback={lookback}, entry_z={entry_z}, hold={hold_bars}"
                    )));
                }
            }
            Self::OrderBlockSignal {
                config,
                hold_bars,
                price_step_f64,
            } => {
                config.validate().map_err(|e| {
                    ResearchError::InvalidSearchConfig(format!("invalid OrderBlockConfig: {e:?}"))
                })?;
                if hold_bars == 0
                    || !price_step_f64.is_finite()
                    || price_step_f64 <= 0.0
                    || Price::from_f64(price_step_f64).units <= 0
                {
                    return Err(ResearchError::InvalidSearchConfig(
                        "invalid OrderBlockSignal hold_bars or price_step_f64".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Complete run configuration traveling with each [`ResearchReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchRunConfig {
    pub run_id: String,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub initial_capital: f64,
    pub position_notional: f64,
    pub costs: CostModel,
    pub calendar: TradingCalendar,
    pub holdout: HoldoutSpec,
    #[serde(default)]
    pub seed: Option<u64>,
    pub code_revision: CodeRevision,
    pub random_baseline_trials: usize,
    pub correction_method: MultipleTestCorrectionMethod,
    pub alpha: f64,
    pub candidate_grid: Vec<StrategyParams>,
}

impl ResearchRunConfig {
    pub fn validate(&self) -> Result<u64, ResearchError> {
        let seed = self.seed.ok_or(ResearchError::MissingSeed)?;
        if self.run_id.trim().is_empty() {
            return Err(ResearchError::InvalidSearchConfig(
                "run_id must be non-empty".to_owned(),
            ));
        }
        if !self.initial_capital.is_finite() || self.initial_capital <= 0.0 {
            return Err(ResearchError::InvalidSearchConfig(
                "initial_capital must be finite and positive".to_owned(),
            ));
        }
        if !self.position_notional.is_finite() || self.position_notional <= 0.0 {
            return Err(ResearchError::InvalidSearchConfig(
                "position_notional must be finite and positive".to_owned(),
            ));
        }
        self.costs.validate()?;
        self.calendar.validate()?;
        self.holdout.validate()?;
        self.code_revision.validate()?;
        if self.random_baseline_trials == 0 {
            return Err(ResearchError::InvalidSearchConfig(
                "random_baseline_trials must be >= 1".to_owned(),
            ));
        }
        if !self.alpha.is_finite() || self.alpha <= 0.0 || self.alpha >= 1.0 {
            return Err(ResearchError::InvalidSearchConfig(format!(
                "alpha must be in (0.0, 1.0), got {}",
                self.alpha
            )));
        }
        if self.candidate_grid.is_empty() {
            return Err(ResearchError::InvalidSearchConfig(
                "candidate_grid must contain at least one strategy configuration".to_owned(),
            ));
        }
        for params in &self.candidate_grid {
            params.validate()?;
        }
        Ok(seed)
    }
}

/// Single completed OHLCV bar in a [`ResearchDataset`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ResearchBar {
    pub time: UnixMs,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: Qty,
}

impl ResearchBar {
    pub fn new(time: UnixMs, open: f64, high: f64, low: f64, close: f64, volume: f64) -> Self {
        Self {
            time,
            open: Price::from_f64(open),
            high: Price::from_f64(high),
            low: Price::from_f64(low),
            close: Price::from_f64(close),
            volume: Qty::from_f64(volume),
        }
    }

    pub fn from_kline(kline: Kline) -> Self {
        Self {
            time: kline.time,
            open: kline.open,
            high: kline.high,
            low: kline.low,
            close: kline.close,
            volume: kline.volume.total(),
        }
    }

    fn to_kline(self) -> Kline {
        Kline {
            time: self.time,
            open: self.open,
            high: self.high,
            low: self.low,
            close: self.close,
            volume: Volume::TotalOnly(self.volume),
        }
    }
}

/// Validated, chronologically ordered OHLCV dataset with canonical SHA-256 hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchDataset {
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub bars: Vec<ResearchBar>,
}

impl ResearchDataset {
    pub fn new(
        instrument: InstrumentId,
        timeframe: Timeframe,
        bars: Vec<ResearchBar>,
    ) -> Result<Self, ResearchError> {
        let dataset = Self {
            instrument,
            timeframe,
            bars,
        };
        dataset.validate()?;
        Ok(dataset)
    }

    pub fn validate(&self) -> Result<(), ResearchError> {
        if self.bars.is_empty() {
            return Err(ResearchError::InvalidDataset(
                "dataset must contain at least one bar".to_owned(),
            ));
        }
        for (idx, bar) in self.bars.iter().enumerate() {
            if bar.open.units <= 0
                || bar.close.units <= 0
                || bar.low.units <= 0
                || bar.high.units < bar.low.units
            {
                return Err(ResearchError::InvalidDataset(format!(
                    "bar {idx} has invalid OHLC prices"
                )));
            }
            if bar.high < bar.open
                || bar.high < bar.close
                || bar.low > bar.open
                || bar.low > bar.close
            {
                return Err(ResearchError::InvalidDataset(format!(
                    "bar {idx} open/close outside [low, high]"
                )));
            }
            if bar.volume.units < 0 {
                return Err(ResearchError::InvalidDataset(format!(
                    "bar {idx} has negative volume"
                )));
            }
            if idx > 0 && bar.time <= self.bars[idx - 1].time {
                return Err(ResearchError::InvalidDataset(format!(
                    "bar {idx} timestamp {:?} is not strictly chronological after {:?}",
                    bar.time,
                    self.bars[idx - 1].time
                )));
            }
        }
        Ok(())
    }

    pub fn dataset_hash(&self) -> DatasetHash {
        let mut hasher = CanonicalHasher::new();
        hasher.write_str("flowsurface-research-dataset-v1");
        hasher.write_instrument(self.instrument);
        hasher.write_u64(self.timeframe.to_milliseconds());
        hasher.write_u64(self.bars.len() as u64);
        for bar in &self.bars {
            hasher.write_u64(bar.time.as_u64());
            hasher.write_i64(bar.open.units);
            hasher.write_i64(bar.high.units);
            hasher.write_i64(bar.low.units);
            hasher.write_i64(bar.close.units);
            hasher.write_i64(bar.volume.units);
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        DatasetHash(hex)
    }
}

/// Inclusive timestamp window `[start, end]` covering `bar_count` bars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeWindow {
    pub start: UnixMs,
    pub end: UnixMs,
    pub bar_count: usize,
}

impl TimeWindow {
    pub fn contains(&self, time: UnixMs) -> bool {
        time >= self.start && time <= self.end
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start <= other.end && other.start <= self.end
    }
}

/// Partitioned chronological dataset separating earlier in-sample bars from
/// strictly later holdout bars.
#[derive(Debug, Clone)]
struct ChronologicalSplit {
    active_bars: Vec<ResearchBar>,
    in_sample_end_idx: usize,
    holdout_start_idx: usize,
    in_sample_window: TimeWindow,
    holdout_window: TimeWindow,
}

fn split_dataset_chronological(
    dataset: &ResearchDataset,
    spec: &HoldoutSpec,
    calendar: &TradingCalendar,
) -> Result<ChronologicalSplit, ResearchError> {
    let active_bars: Vec<ResearchBar> = dataset
        .bars
        .iter()
        .copied()
        .filter(|bar| calendar.is_active(bar.time))
        .collect();

    let total = active_bars.len();
    if total < spec.min_holdout_bars + spec.purge_bars + 2 {
        return Err(ResearchError::InvalidHoldoutConfig(format!(
            "only {total} calendar-active bars available; need at least {}",
            spec.min_holdout_bars + spec.purge_bars + 2
        )));
    }

    let raw_train = ((total as f64) * spec.train_fraction).floor() as usize;
    let in_sample_end_idx = raw_train.max(2);
    let holdout_start_idx = in_sample_end_idx.saturating_add(spec.purge_bars);

    if holdout_start_idx >= total || (total - holdout_start_idx) < spec.min_holdout_bars {
        return Err(ResearchError::InvalidHoldoutConfig(format!(
            "insufficient holdout bars after train ({in_sample_end_idx}) and purge ({})",
            spec.purge_bars
        )));
    }

    let in_sample_slice = &active_bars[..in_sample_end_idx];
    let holdout_slice = &active_bars[holdout_start_idx..];

    let in_sample_window = TimeWindow {
        start: in_sample_slice.first().expect("non-empty").time,
        end: in_sample_slice.last().expect("non-empty").time,
        bar_count: in_sample_slice.len(),
    };
    let holdout_window = TimeWindow {
        start: holdout_slice.first().expect("non-empty").time,
        end: holdout_slice.last().expect("non-empty").time,
        bar_count: holdout_slice.len(),
    };

    if in_sample_window.end >= holdout_window.start {
        return Err(ResearchError::InvalidHoldoutConfig(
            "in-sample window must end strictly before holdout window starts".to_owned(),
        ));
    }

    Ok(ChronologicalSplit {
        active_bars,
        in_sample_end_idx,
        holdout_start_idx,
        in_sample_window,
        holdout_window,
    })
}

/// Trade direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TradeDirection {
    Long,
    Short,
}

/// Executed simulated trade with full cost accounting.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SimulatedTrade {
    pub entry_time: UnixMs,
    pub exit_time: UnixMs,
    pub direction: TradeDirection,
    pub entry_price: f64,
    pub exit_price: f64,
    pub gross_pnl: f64,
    pub cost: f64,
    pub net_pnl: f64,
    pub hold_bars: usize,
}

/// Explicit scope tag preventing in-sample metrics from masquerading as holdout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MetricScope {
    HoldoutOnly,
    InSampleOnly,
}

mod serde_option_profit_factor {
    use serde::{Deserializer, Serializer, de};

    pub fn serialize<S>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match value {
            None => serializer.serialize_none(),
            Some(v) if v.is_finite() => serializer.serialize_f64(*v),
            Some(v) if v.is_infinite() && v.is_sign_positive() => {
                serializer.serialize_str("Infinity")
            }
            Some(v) if v.is_infinite() && v.is_sign_negative() => {
                serializer.serialize_str("-Infinity")
            }
            Some(_) => serializer.serialize_str("NaN"),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ProfitFactorVisitor;

        impl<'de> de::Visitor<'de> for ProfitFactorVisitor {
            type Value = Option<f64>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("null, a finite number, or \"Infinity\"")
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
            where
                D2: Deserializer<'de>,
            {
                deserializer.deserialize_any(self)
            }

            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(Some(v))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Some(v as f64))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(Some(v as f64))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                match v {
                    "Infinity" | "inf" | "Inf" => Ok(Some(f64::INFINITY)),
                    "-Infinity" | "-inf" | "-Inf" => Ok(Some(f64::NEG_INFINITY)),
                    "NaN" => Ok(Some(f64::NAN)),
                    _ => Err(E::custom(format!("invalid profit_factor string {v:?}"))),
                }
            }
        }

        deserializer.deserialize_any(ProfitFactorVisitor)
    }
}

/// Performance metrics computed strictly over one declared [`MetricScope`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerformanceMetrics {
    pub scope: MetricScope,
    pub window: TimeWindow,
    pub trade_count: usize,
    pub winning_trades: usize,
    pub losing_trades: usize,
    pub win_rate: f64,
    pub total_gross_pnl: f64,
    pub total_costs: f64,
    pub total_net_pnl: f64,
    pub gross_expectancy: f64,
    pub net_expectancy: f64,
    pub max_drawdown_abs: f64,
    pub max_drawdown_pct: f64,
    #[serde(with = "serde_option_profit_factor")]
    pub profit_factor: Option<f64>,
    pub trades: Vec<SimulatedTrade>,
}

fn summarize_trades(
    scope: MetricScope,
    window: TimeWindow,
    initial_capital: f64,
    trades: Vec<SimulatedTrade>,
) -> PerformanceMetrics {
    let trade_count = trades.len();
    let mut winning_trades = 0usize;
    let mut losing_trades = 0usize;
    let mut total_gross_pnl = 0.0_f64;
    let mut total_costs = 0.0_f64;
    let mut total_net_pnl = 0.0_f64;
    let mut gross_wins = 0.0_f64;
    let mut gross_losses = 0.0_f64;

    let mut equity = initial_capital;
    let mut peak_equity = initial_capital;
    let mut max_drawdown_abs = 0.0_f64;
    let mut max_drawdown_pct = 0.0_f64;

    for trade in &trades {
        total_gross_pnl += trade.gross_pnl;
        total_costs += trade.cost;
        total_net_pnl += trade.net_pnl;

        if trade.net_pnl > 0.0 {
            winning_trades += 1;
            gross_wins += trade.net_pnl;
        } else {
            losing_trades += 1;
            gross_losses += (-trade.net_pnl).max(0.0);
        }

        equity += trade.net_pnl;
        if equity > peak_equity {
            peak_equity = equity;
        }
        let dd_abs = (peak_equity - equity).max(0.0);
        if dd_abs > max_drawdown_abs {
            max_drawdown_abs = dd_abs;
        }
        if peak_equity > 0.0 {
            let dd_pct = dd_abs / peak_equity;
            if dd_pct > max_drawdown_pct {
                max_drawdown_pct = dd_pct;
            }
        }
    }

    let (win_rate, gross_expectancy, net_expectancy) = if trade_count > 0 {
        let count_f = trade_count as f64;
        (
            (winning_trades as f64) / count_f,
            total_gross_pnl / count_f,
            total_net_pnl / count_f,
        )
    } else {
        (0.0, 0.0, 0.0)
    };

    let profit_factor = if gross_losses > 0.0 {
        Some(gross_wins / gross_losses)
    } else if gross_wins > 0.0 {
        Some(f64::INFINITY)
    } else {
        None
    };

    PerformanceMetrics {
        scope,
        window,
        trade_count,
        winning_trades,
        losing_trades,
        win_rate,
        total_gross_pnl,
        total_costs,
        total_net_pnl,
        gross_expectancy,
        net_expectancy,
        max_drawdown_abs,
        max_drawdown_pct,
        profit_factor,
        trades,
    }
}

/// Aggregated holdout baseline generated from seeded random entries under the
/// exact same cost model and holdout window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RandomEntryBaseline {
    pub iterations: usize,
    pub seed: u64,
    pub mean_net_expectancy: f64,
    pub median_net_expectancy: f64,
    pub std_net_expectancy: f64,
    pub mean_max_drawdown_pct: f64,
    pub mean_total_net_pnl: f64,
    pub mean_trade_count: f64,
    pub empirical_p_value: f64,
    pub excess_net_expectancy: f64,
}

/// Multiple-hypothesis correction details attached to each candidate report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultipleTestCorrection {
    pub method: MultipleTestCorrectionMethod,
    pub num_hypotheses: usize,
    pub alpha: f64,
    pub raw_p_value: f64,
    pub adjusted_p_value: f64,
    pub correction_applied: bool,
    pub is_significant: bool,
}

/// Per-candidate evaluation containing in-sample reference, holdout-only metrics,
/// random-entry comparator, and multiple-test correction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateReport {
    pub candidate_index: usize,
    pub params: StrategyParams,
    pub in_sample_window: TimeWindow,
    pub in_sample_net_expectancy: f64,
    pub in_sample_trade_count: usize,
    #[serde(default)]
    pub in_sample_total_net_pnl: Option<f64>,
    #[serde(default)]
    pub in_sample_metrics: Option<PerformanceMetrics>,
    pub holdout_metrics: PerformanceMetrics,
    pub random_entry_baseline: RandomEntryBaseline,
    pub multiple_test: MultipleTestCorrection,
}

/// Auditable research report carrying full provenance, chronological holdout
/// metrics, random-entry baseline, and multiple-test corrections.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchReport {
    pub schema_version: u32,
    pub run_config: ResearchRunConfig,
    pub costs: CostModel,
    pub calendar: TradingCalendar,
    pub dataset_hash: DatasetHash,
    #[serde(default)]
    pub seed: Option<u64>,
    pub code_revision: CodeRevision,
    pub in_sample_window: TimeWindow,
    pub holdout_window: TimeWindow,
    pub selected_candidate_index: usize,
    pub candidates: Vec<CandidateReport>,
}

/// Event kind recorded in a deterministic [`ResearchLedger`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ResearchLedgerEntryKind {
    StrategyTrade {
        candidate_index: usize,
        scope: MetricScope,
        trade_index: usize,
        trade: SimulatedTrade,
    },
    BaselineTrial {
        candidate_index: usize,
        trial_index: usize,
        trade_count: usize,
        total_net_pnl: f64,
        max_drawdown_pct: f64,
        trial_trades_checksum: u64,
    },
}

/// Deterministic ledger entry for one simulated strategy trade or Monte Carlo trial.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchLedgerEntry {
    pub index: u64,
    pub kind: ResearchLedgerEntryKind,
    pub entry_checksum: u64,
}

/// Append-only deterministic ledger capturing every simulated strategy trade and
/// baseline trial draw across a research run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchLedger {
    pub schema_version: u32,
    pub run_id: String,
    pub seed: u64,
    pub dataset_hash: DatasetHash,
    pub in_sample_window: TimeWindow,
    pub holdout_window: TimeWindow,
    pub selected_candidate_index: usize,
    pub entries: Vec<ResearchLedgerEntry>,
    pub ledger_checksum: u64,
}

impl ResearchLedger {
    fn new(
        run_id: String,
        seed: u64,
        dataset_hash: DatasetHash,
        in_sample_window: TimeWindow,
        holdout_window: TimeWindow,
    ) -> Self {
        let mut h = CanonicalHasher::new();
        h.write_str("flowsurface-research-ledger-v1");
        h.write_u32(RESEARCH_REPORT_SCHEMA_VERSION);
        h.write_str(&run_id);
        h.write_u64(seed);
        h.write_str(dataset_hash.as_str());
        h.write_u64(in_sample_window.start.as_u64());
        h.write_u64(in_sample_window.end.as_u64());
        h.write_u64(in_sample_window.bar_count as u64);
        h.write_u64(holdout_window.start.as_u64());
        h.write_u64(holdout_window.end.as_u64());
        h.write_u64(holdout_window.bar_count as u64);
        Self {
            schema_version: RESEARCH_REPORT_SCHEMA_VERSION,
            run_id,
            seed,
            dataset_hash,
            in_sample_window,
            holdout_window,
            selected_candidate_index: 0,
            entries: Vec::new(),
            ledger_checksum: h.finish_u64(),
        }
    }

    fn push(&mut self, kind: ResearchLedgerEntryKind) {
        let index = self.entries.len() as u64;
        let entry_checksum =
            compute_research_ledger_entry_checksum(self.ledger_checksum, index, &kind);
        self.ledger_checksum = entry_checksum;
        self.entries.push(ResearchLedgerEntry {
            index,
            kind,
            entry_checksum,
        });
    }

    fn finalize_selected(&mut self, selected_candidate_index: usize) {
        self.selected_candidate_index = selected_candidate_index;
        let mut h = CanonicalHasher::new();
        h.write_str("flowsurface-research-ledger-final-v1");
        h.write_u64(self.ledger_checksum);
        h.write_u64(selected_candidate_index as u64);
        self.ledger_checksum = h.finish_u64();
    }

    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>, ResearchError> {
        serde_json::to_vec(self).map_err(|e| ResearchError::ReportIntegrityViolation(e.to_string()))
    }
}

/// Complete output of a seeded research run: validated report plus full trade/trial ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResearchRunOutput {
    pub report: ResearchReport,
    pub ledger: ResearchLedger,
}

impl ResearchReport {
    pub fn selected_candidate(&self) -> Option<&CandidateReport> {
        self.candidates.get(self.selected_candidate_index)
    }

    pub fn to_json_pretty(&self) -> Result<String, ResearchError> {
        self.validate()?;
        serde_json::to_string_pretty(self)
            .map_err(|e| ResearchError::ReportIntegrityViolation(e.to_string()))
    }

    pub fn from_json_verified(json: &str) -> Result<Self, ResearchError> {
        let report: Self = serde_json::from_str(json)
            .map_err(|e| ResearchError::ReportIntegrityViolation(e.to_string()))?;
        report.validate()?;
        Ok(report)
    }

    /// Verify report provenance, chronological holdout integrity, and
    /// multiple-hypothesis correction consistency.
    pub fn validate(&self) -> Result<(), ResearchError> {
        if self.schema_version != RESEARCH_REPORT_SCHEMA_VERSION {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "unsupported schema_version {}",
                self.schema_version
            )));
        }

        let seed = self.seed.ok_or(ResearchError::MissingSeed)?;
        if self.run_config.seed != Some(seed) {
            return Err(ResearchError::MissingSeed);
        }

        self.dataset_hash.validate()?;
        self.code_revision.validate()?;
        self.costs.validate()?;
        self.calendar.validate()?;
        self.run_config.validate()?;

        if self.run_config.costs != self.costs {
            return Err(ResearchError::ReportIntegrityViolation(
                "report cost model differs from run_config.costs".to_owned(),
            ));
        }
        if self.run_config.calendar != self.calendar {
            return Err(ResearchError::ReportIntegrityViolation(
                "report calendar differs from run_config.calendar".to_owned(),
            ));
        }
        if self.run_config.code_revision != self.code_revision {
            return Err(ResearchError::ReportIntegrityViolation(
                "report code_revision differs from run_config.code_revision".to_owned(),
            ));
        }

        if self.in_sample_window.bar_count == 0
            || self.holdout_window.bar_count == 0
            || self.in_sample_window.start > self.in_sample_window.end
            || self.holdout_window.start > self.holdout_window.end
        {
            return Err(ResearchError::InSamplePresentedAsHoldout(
                "invalid in-sample or holdout time window bounds".to_owned(),
            ));
        }

        if self.in_sample_window.end >= self.holdout_window.start
            || self.in_sample_window.overlaps(&self.holdout_window)
        {
            return Err(ResearchError::InSamplePresentedAsHoldout(
                "holdout window overlaps or precedes in-sample window".to_owned(),
            ));
        }

        if self.candidates.is_empty() {
            return Err(ResearchError::ReportIntegrityViolation(
                "report contains zero candidates".to_owned(),
            ));
        }
        if self.candidates.len() != self.run_config.candidate_grid.len() {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "candidates len {} does not match run_config.candidate_grid len {}",
                self.candidates.len(),
                self.run_config.candidate_grid.len()
            )));
        }
        if self.selected_candidate_index >= self.candidates.len() {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "selected_candidate_index {} out of bounds ({})",
                self.selected_candidate_index,
                self.candidates.len()
            )));
        }

        let num_hypotheses = self.run_config.candidate_grid.len();
        let mut raw_p_values = Vec::with_capacity(num_hypotheses);
        let mut in_sample_scores = Vec::with_capacity(num_hypotheses);

        for (idx, cand) in self.candidates.iter().enumerate() {
            if cand.candidate_index != idx {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate_index {} does not match position {idx}",
                    cand.candidate_index
                )));
            }
            if self.run_config.candidate_grid.get(idx) != Some(&cand.params) {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {idx} params differ from run_config.candidate_grid"
                )));
            }
            if cand.in_sample_window != self.in_sample_window {
                return Err(ResearchError::InSamplePresentedAsHoldout(format!(
                    "candidate {idx} in_sample_window differs from report in_sample_window"
                )));
            }

            if !cand.in_sample_net_expectancy.is_finite() {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} non-finite in_sample_net_expectancy",
                    cand.candidate_index
                )));
            }
            let Some(total_net_pnl) = cand.in_sample_total_net_pnl else {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} missing in_sample_total_net_pnl",
                    cand.candidate_index
                )));
            };
            if !total_net_pnl.is_finite() {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} non-finite in_sample_total_net_pnl",
                    cand.candidate_index
                )));
            }

            let Some(ref in_sample) = cand.in_sample_metrics else {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} missing in_sample_metrics",
                    cand.candidate_index
                )));
            };
            validate_trades_and_metrics(
                in_sample,
                MetricScope::InSampleOnly,
                self.in_sample_window,
                &self.holdout_window,
                self.run_config.initial_capital,
                self.run_config.position_notional,
                self.costs,
                cand.candidate_index,
            )?;
            if cand.in_sample_trade_count != in_sample.trade_count
                || !finite_approx_eq(
                    cand.in_sample_net_expectancy,
                    in_sample.net_expectancy,
                    1e-9 * in_sample.net_expectancy.abs().max(1.0),
                )
            {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} in-sample summary fields disagree with in_sample_metrics",
                    cand.candidate_index
                )));
            }
            if !finite_approx_eq(
                total_net_pnl,
                in_sample.total_net_pnl,
                1e-9 * in_sample.total_net_pnl.abs().max(1.0),
            ) {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} in_sample_total_net_pnl disagrees with in_sample_metrics",
                    cand.candidate_index
                )));
            }
            let in_sample_score =
                in_sample_selection_score(in_sample.trade_count, in_sample.total_net_pnl);
            in_sample_scores.push(in_sample_score);

            validate_trades_and_metrics(
                &cand.holdout_metrics,
                MetricScope::HoldoutOnly,
                self.holdout_window,
                &self.in_sample_window,
                self.run_config.initial_capital,
                self.run_config.position_notional,
                self.costs,
                cand.candidate_index,
            )?;

            if cand.random_entry_baseline.iterations == 0
                || cand.random_entry_baseline.iterations != self.run_config.random_baseline_trials
                || cand.random_entry_baseline.seed != derive_baseline_seed(seed, idx)
                || !cand.random_entry_baseline.mean_net_expectancy.is_finite()
                || !cand.random_entry_baseline.median_net_expectancy.is_finite()
                || !cand.random_entry_baseline.std_net_expectancy.is_finite()
                || cand.random_entry_baseline.std_net_expectancy < 0.0
                || !cand.random_entry_baseline.mean_max_drawdown_pct.is_finite()
                || cand.random_entry_baseline.mean_max_drawdown_pct < 0.0
                || !cand.random_entry_baseline.mean_total_net_pnl.is_finite()
                || !cand.random_entry_baseline.mean_trade_count.is_finite()
                || cand.random_entry_baseline.mean_trade_count < 0.0
                || !cand.random_entry_baseline.empirical_p_value.is_finite()
                || cand.random_entry_baseline.empirical_p_value <= 0.0
                || cand.random_entry_baseline.empirical_p_value > 1.0
                || !cand.random_entry_baseline.excess_net_expectancy.is_finite()
                || !finite_approx_eq(
                    cand.random_entry_baseline.excess_net_expectancy,
                    cand.holdout_metrics.net_expectancy
                        - cand.random_entry_baseline.mean_net_expectancy,
                    1e-9 * cand.holdout_metrics.net_expectancy.abs().max(1.0),
                )
                || !finite_approx_eq(
                    cand.random_entry_baseline.empirical_p_value,
                    cand.multiple_test.raw_p_value,
                    1e-12,
                )
            {
                return Err(ResearchError::ReportIntegrityViolation(format!(
                    "candidate {} has invalid random_entry_baseline",
                    cand.candidate_index
                )));
            }
            if cand.multiple_test.num_hypotheses != num_hypotheses {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} num_hypotheses {} != candidate count {num_hypotheses}",
                    cand.candidate_index, cand.multiple_test.num_hypotheses
                )));
            }
            if cand.multiple_test.method != self.run_config.correction_method {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} correction method mismatch",
                    cand.candidate_index
                )));
            }
            if !finite_approx_eq(cand.multiple_test.alpha, self.run_config.alpha, 1e-12) {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} alpha mismatch",
                    cand.candidate_index
                )));
            }
            if !cand.multiple_test.raw_p_value.is_finite()
                || cand.multiple_test.raw_p_value <= 0.0
                || cand.multiple_test.raw_p_value > 1.0
            {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} invalid raw_p_value {}",
                    cand.candidate_index, cand.multiple_test.raw_p_value
                )));
            }
            raw_p_values.push(cand.multiple_test.raw_p_value);
        }

        let expected_selected = select_best_index_from_scores(in_sample_scores);
        if self.selected_candidate_index != expected_selected {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "selected_candidate_index {} does not match in-sample argmax {}",
                self.selected_candidate_index, expected_selected
            )));
        }

        let expected_adjusted =
            apply_multiple_test_correction(&raw_p_values, self.run_config.correction_method);

        for (idx, cand) in self.candidates.iter().enumerate() {
            if num_hypotheses > 1 && !cand.multiple_test.correction_applied {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} lacks multiple-test correction across {num_hypotheses} hypotheses",
                    cand.candidate_index
                )));
            }
            if !finite_approx_eq(
                cand.multiple_test.adjusted_p_value,
                expected_adjusted[idx],
                1e-12,
            ) {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} adjusted_p_value {} does not match corrected value {}",
                    cand.candidate_index,
                    cand.multiple_test.adjusted_p_value,
                    expected_adjusted[idx]
                )));
            }
            let expected_sig = cand.multiple_test.adjusted_p_value < cand.multiple_test.alpha;
            if cand.multiple_test.is_significant != expected_sig {
                return Err(ResearchError::UncorrectedMultipleComparison(format!(
                    "candidate {} significance={} violates adjusted_p_value={} < alpha={}",
                    cand.candidate_index,
                    cand.multiple_test.is_significant,
                    cand.multiple_test.adjusted_p_value,
                    cand.multiple_test.alpha
                )));
            }
        }

        Ok(())
    }

    /// Validate report integrity and verify its `dataset_hash` matches `dataset`.
    pub fn verify_against_dataset(&self, dataset: &ResearchDataset) -> Result<(), ResearchError> {
        self.validate()?;
        dataset.validate()?;
        if self.run_config.instrument != dataset.instrument {
            return Err(ResearchError::InvalidDataset(format!(
                "report instrument {:?} does not match dataset instrument {:?}",
                self.run_config.instrument, dataset.instrument
            )));
        }
        if self.run_config.timeframe != dataset.timeframe {
            return Err(ResearchError::InvalidDataset(format!(
                "report timeframe {:?} does not match dataset timeframe {:?}",
                self.run_config.timeframe, dataset.timeframe
            )));
        }
        let expected_hash = dataset.dataset_hash();
        if self.dataset_hash != expected_hash {
            return Err(ResearchError::InvalidDatasetHash(format!(
                "report dataset_hash {} does not match dataset hash {}",
                self.dataset_hash.as_str(),
                expected_hash.as_str()
            )));
        }
        Ok(())
    }
}

/// Apply Bonferroni, Holm-Bonferroni, or Benjamini-Hochberg p-value adjustment.
pub fn apply_multiple_test_correction(
    raw_p_values: &[f64],
    method: MultipleTestCorrectionMethod,
) -> Vec<f64> {
    let m = raw_p_values.len();
    if m == 0 {
        return Vec::new();
    }
    if m == 1 {
        return vec![raw_p_values[0].clamp(0.0, 1.0)];
    }

    match method {
        MultipleTestCorrectionMethod::Bonferroni => raw_p_values
            .iter()
            .map(|&p| (p * (m as f64)).clamp(0.0, 1.0))
            .collect(),
        MultipleTestCorrectionMethod::HolmBonferroni => {
            let mut order: Vec<usize> = (0..m).collect();
            order.sort_by(|&a, &b| {
                raw_p_values[a]
                    .partial_cmp(&raw_p_values[b])
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.cmp(&b))
            });
            let mut adjusted = vec![1.0_f64; m];
            let mut running_max = 0.0_f64;
            for (rank, &idx) in order.iter().enumerate() {
                let factor = (m - rank) as f64;
                let candidate = (raw_p_values[idx] * factor).clamp(0.0, 1.0);
                running_max = running_max.max(candidate);
                adjusted[idx] = running_max;
            }
            adjusted
        }
        MultipleTestCorrectionMethod::BenjaminiHochberg => {
            let mut order: Vec<usize> = (0..m).collect();
            order.sort_by(|&a, &b| {
                raw_p_values[a]
                    .partial_cmp(&raw_p_values[b])
                    .unwrap_or(Ordering::Equal)
                    .then_with(|| a.cmp(&b))
            });
            let mut adjusted = vec![1.0_f64; m];
            let mut running_min = 1.0_f64;
            for (rank, &idx) in order.iter().enumerate().rev() {
                let candidate =
                    (raw_p_values[idx] * (m as f64) / ((rank + 1) as f64)).clamp(0.0, 1.0);
                running_min = running_min.min(candidate);
                adjusted[idx] = running_min;
            }
            adjusted
        }
    }
}

/// Run an offline, seeded, chronological-holdout parameter search over `dataset`.
pub fn run_research(
    dataset: &ResearchDataset,
    config: &ResearchRunConfig,
) -> Result<ResearchReport, ResearchError> {
    run_research_with_ledger(dataset, config).map(|out| out.report)
}

/// Run an offline, seeded parameter search returning both the validated
/// [`ResearchReport`] and full [`ResearchLedger`].
pub fn run_research_with_ledger(
    dataset: &ResearchDataset,
    config: &ResearchRunConfig,
) -> Result<ResearchRunOutput, ResearchError> {
    run_research_interruptible(dataset, config, || false)
}

/// Run an offline, seeded parameter search that checks `should_cancel` between
/// bars, trades, and Monte Carlo trials so large runs abort promptly.
pub fn run_research_interruptible<F>(
    dataset: &ResearchDataset,
    config: &ResearchRunConfig,
    mut should_cancel: F,
) -> Result<ResearchRunOutput, ResearchError>
where
    F: FnMut() -> bool,
{
    if should_cancel() {
        return Err(ResearchError::Cancelled);
    }
    let seed = config.validate()?;
    dataset.validate()?;
    if config.instrument != dataset.instrument {
        return Err(ResearchError::InvalidDataset(format!(
            "config instrument {:?} does not match dataset instrument {:?}",
            config.instrument, dataset.instrument
        )));
    }
    if config.timeframe != dataset.timeframe {
        return Err(ResearchError::InvalidDataset(format!(
            "config timeframe {:?} does not match dataset timeframe {:?}",
            config.timeframe, dataset.timeframe
        )));
    }
    let dataset_hash = dataset.dataset_hash();
    let split = split_dataset_chronological(dataset, &config.holdout, &config.calendar)?;

    let in_sample_bars = &split.active_bars[..split.in_sample_end_idx];
    let mut in_sample_results = Vec::with_capacity(config.candidate_grid.len());
    let mut holdout_results = Vec::with_capacity(config.candidate_grid.len());
    let mut baselines = Vec::with_capacity(config.candidate_grid.len());
    let mut raw_p_values = Vec::with_capacity(config.candidate_grid.len());
    let mut ledger = ResearchLedger::new(
        config.run_id.clone(),
        seed,
        dataset_hash.clone(),
        split.in_sample_window,
        split.holdout_window,
    );

    for (cand_idx, &params) in config.candidate_grid.iter().enumerate() {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }

        // In-sample evaluation sees ONLY `in_sample_bars` — zero holdout access.
        let in_sample_metrics = simulate_strategy_window_interruptible(
            in_sample_bars,
            0,
            in_sample_bars.len(),
            params,
            MetricScope::InSampleOnly,
            split.in_sample_window,
            config.costs,
            config.initial_capital,
            config.position_notional,
            &mut should_cancel,
        )?;
        for (trade_idx, &trade) in in_sample_metrics.trades.iter().enumerate() {
            ledger.push(ResearchLedgerEntryKind::StrategyTrade {
                candidate_index: cand_idx,
                scope: MetricScope::InSampleOnly,
                trade_index: trade_idx,
                trade,
            });
        }

        // Holdout evaluation sees causal history up to bar `t` for warmup while
        // permitting entries/exits strictly within `[holdout_start_idx, len)`.
        let holdout_metrics = simulate_strategy_window_interruptible(
            &split.active_bars,
            split.holdout_start_idx,
            split.active_bars.len(),
            params,
            MetricScope::HoldoutOnly,
            split.holdout_window,
            config.costs,
            config.initial_capital,
            config.position_notional,
            &mut should_cancel,
        )?;
        for (trade_idx, &trade) in holdout_metrics.trades.iter().enumerate() {
            ledger.push(ResearchLedgerEntryKind::StrategyTrade {
                candidate_index: cand_idx,
                scope: MetricScope::HoldoutOnly,
                trade_index: trade_idx,
                trade,
            });
        }

        let holdout_bars = &split.active_bars[split.holdout_start_idx..];
        let baseline = run_random_entry_baseline_interruptible(
            holdout_bars,
            &holdout_metrics,
            seed,
            cand_idx,
            config.random_baseline_trials,
            config.costs,
            config.initial_capital,
            config.position_notional,
            &mut ledger,
            &mut should_cancel,
        )?;

        raw_p_values.push(baseline.empirical_p_value);
        in_sample_results.push(in_sample_metrics);
        holdout_results.push(holdout_metrics);
        baselines.push(baseline);
    }

    // Select winning candidate strictly from in-sample performance so holdout
    // never guides parameter choice.
    let selected_candidate_index = select_best_in_sample(&in_sample_results);
    ledger.finalize_selected(selected_candidate_index);
    let adjusted_p_values = apply_multiple_test_correction(&raw_p_values, config.correction_method);
    let num_hypotheses = config.candidate_grid.len();
    let correction_applied = num_hypotheses > 1;

    let candidates = config
        .candidate_grid
        .iter()
        .enumerate()
        .map(|(idx, &params)| {
            let raw_p = raw_p_values[idx];
            let adj_p = adjusted_p_values[idx];
            CandidateReport {
                candidate_index: idx,
                params,
                in_sample_window: split.in_sample_window,
                in_sample_net_expectancy: in_sample_results[idx].net_expectancy,
                in_sample_trade_count: in_sample_results[idx].trade_count,
                in_sample_total_net_pnl: Some(in_sample_results[idx].total_net_pnl),
                in_sample_metrics: Some(in_sample_results[idx].clone()),
                holdout_metrics: holdout_results[idx].clone(),
                random_entry_baseline: baselines[idx].clone(),
                multiple_test: MultipleTestCorrection {
                    method: config.correction_method,
                    num_hypotheses,
                    alpha: config.alpha,
                    raw_p_value: raw_p,
                    adjusted_p_value: adj_p,
                    correction_applied,
                    is_significant: adj_p < config.alpha,
                },
            }
        })
        .collect();

    let report = ResearchReport {
        schema_version: RESEARCH_REPORT_SCHEMA_VERSION,
        run_config: config.clone(),
        costs: config.costs,
        calendar: config.calendar.clone(),
        dataset_hash,
        seed: Some(seed),
        code_revision: config.code_revision.clone(),
        in_sample_window: split.in_sample_window,
        holdout_window: split.holdout_window,
        selected_candidate_index,
        candidates,
    };
    report.validate()?;
    Ok(ResearchRunOutput { report, ledger })
}

fn finite_approx_eq(actual: f64, expected: f64, tol: f64) -> bool {
    actual.is_finite() && expected.is_finite() && (actual - expected).abs() <= tol
}

fn profit_factor_matches(actual: Option<f64>, expected: Option<f64>) -> bool {
    match (actual, expected) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            if b.is_infinite() && b.is_sign_positive() {
                a.is_infinite() && a.is_sign_positive()
            } else {
                b.is_finite() && finite_approx_eq(a, b, 1e-9 * b.abs().max(1.0))
            }
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_trades_and_metrics(
    metrics: &PerformanceMetrics,
    expected_scope: MetricScope,
    expected_window: TimeWindow,
    forbidden_window: &TimeWindow,
    initial_capital: f64,
    position_notional: f64,
    costs: CostModel,
    candidate_index: usize,
) -> Result<(), ResearchError> {
    let scope_err = |msg: String| match expected_scope {
        MetricScope::HoldoutOnly => ResearchError::InSamplePresentedAsHoldout(msg),
        MetricScope::InSampleOnly => ResearchError::ReportIntegrityViolation(msg),
    };

    if metrics.scope != expected_scope {
        return Err(scope_err(format!(
            "candidate {candidate_index} metrics has scope {:?}, expected {expected_scope:?}",
            metrics.scope
        )));
    }
    if metrics.window != expected_window || metrics.window.overlaps(forbidden_window) {
        return Err(scope_err(format!(
            "candidate {candidate_index} {expected_scope:?} window does not match isolated window"
        )));
    }
    if metrics.trade_count != metrics.trades.len() {
        return Err(ResearchError::ReportIntegrityViolation(format!(
            "candidate {candidate_index} trade_count {} != trades.len() {}",
            metrics.trade_count,
            metrics.trades.len()
        )));
    }

    for (t_idx, trade) in metrics.trades.iter().enumerate() {
        let leaks_window = match expected_scope {
            MetricScope::HoldoutOnly => {
                !expected_window.contains(trade.entry_time)
                    || !expected_window.contains(trade.exit_time)
                    || trade.entry_time <= forbidden_window.end
            }
            MetricScope::InSampleOnly => {
                !expected_window.contains(trade.entry_time)
                    || !expected_window.contains(trade.exit_time)
                    || trade.exit_time >= forbidden_window.start
            }
        };
        if leaks_window {
            return Err(scope_err(format!(
                "candidate {candidate_index} {expected_scope:?} trade {t_idx} {:?}..={:?} leaks outside window",
                trade.entry_time, trade.exit_time
            )));
        }
        if trade.entry_time > trade.exit_time || trade.hold_bars == 0 {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "candidate {candidate_index} trade {t_idx} has invalid timing/hold_bars"
            )));
        }
        if !trade.entry_price.is_finite()
            || trade.entry_price <= 0.0
            || !trade.exit_price.is_finite()
            || trade.exit_price <= 0.0
            || !trade.gross_pnl.is_finite()
            || !trade.cost.is_finite()
            || trade.cost < 0.0
            || !trade.net_pnl.is_finite()
        {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "candidate {candidate_index} trade {t_idx} has non-finite or invalid fields"
            )));
        }

        let units = position_notional / trade.entry_price;
        let expected_gross = match trade.direction {
            TradeDirection::Long => (trade.exit_price - trade.entry_price) * units,
            TradeDirection::Short => (trade.entry_price - trade.exit_price) * units,
        };
        let exit_notional = trade.exit_price * units;
        let hold_ms = trade
            .exit_time
            .as_u64()
            .saturating_sub(trade.entry_time.as_u64());
        let expected_cost = costs.round_trip_cost(position_notional, exit_notional, hold_ms);

        if !finite_approx_eq(
            trade.gross_pnl,
            expected_gross,
            1e-9 * expected_gross.abs().max(1.0),
        ) {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "candidate {candidate_index} trade {t_idx} gross_pnl mismatch"
            )));
        }
        if !finite_approx_eq(
            trade.cost,
            expected_cost,
            1e-9 * expected_cost.abs().max(1.0),
        ) {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "candidate {candidate_index} trade {t_idx} cost violates CostModel"
            )));
        }
        if !finite_approx_eq(
            trade.net_pnl,
            trade.gross_pnl - trade.cost,
            1e-9 * trade.gross_pnl.abs().max(1.0),
        ) {
            return Err(ResearchError::ReportIntegrityViolation(format!(
                "candidate {candidate_index} trade {t_idx} net_pnl != gross_pnl - cost"
            )));
        }
    }

    let recomputed = summarize_trades(
        expected_scope,
        expected_window,
        initial_capital,
        metrics.trades.clone(),
    );
    if metrics.winning_trades != recomputed.winning_trades
        || metrics.losing_trades != recomputed.losing_trades
        || !finite_approx_eq(metrics.win_rate, recomputed.win_rate, 1e-9)
        || !finite_approx_eq(
            metrics.total_gross_pnl,
            recomputed.total_gross_pnl,
            1e-9 * recomputed.total_gross_pnl.abs().max(1.0),
        )
        || !metrics.total_costs.is_finite()
        || metrics.total_costs < 0.0
        || !finite_approx_eq(
            metrics.total_costs,
            recomputed.total_costs,
            1e-9 * recomputed.total_costs.abs().max(1.0),
        )
        || !finite_approx_eq(
            metrics.total_net_pnl,
            recomputed.total_net_pnl,
            1e-9 * recomputed.total_net_pnl.abs().max(1.0),
        )
        || !finite_approx_eq(
            metrics.gross_expectancy,
            recomputed.gross_expectancy,
            1e-9 * recomputed.gross_expectancy.abs().max(1.0),
        )
        || !finite_approx_eq(
            metrics.net_expectancy,
            recomputed.net_expectancy,
            1e-9 * recomputed.net_expectancy.abs().max(1.0),
        )
        || !metrics.max_drawdown_abs.is_finite()
        || metrics.max_drawdown_abs < 0.0
        || !finite_approx_eq(
            metrics.max_drawdown_abs,
            recomputed.max_drawdown_abs,
            1e-9 * recomputed.max_drawdown_abs.abs().max(1.0),
        )
        || !metrics.max_drawdown_pct.is_finite()
        || metrics.max_drawdown_pct < 0.0
        || !finite_approx_eq(metrics.max_drawdown_pct, recomputed.max_drawdown_pct, 1e-9)
        || !profit_factor_matches(metrics.profit_factor, recomputed.profit_factor)
    {
        return Err(scope_err(format!(
            "candidate {candidate_index} {expected_scope:?} summary metrics do not match trades"
        )));
    }

    Ok(())
}

fn in_sample_selection_score(trade_count: usize, total_net_pnl: f64) -> f64 {
    if trade_count == 0 {
        f64::NEG_INFINITY
    } else {
        total_net_pnl
    }
}

fn select_best_index_from_scores<I>(scores: I) -> usize
where
    I: IntoIterator<Item = f64>,
{
    let mut best_idx = 0usize;
    let mut best_score = f64::NEG_INFINITY;
    for (idx, score) in scores.into_iter().enumerate() {
        if score > best_score {
            best_score = score;
            best_idx = idx;
        }
    }
    best_idx
}

fn select_best_in_sample(in_sample_results: &[PerformanceMetrics]) -> usize {
    select_best_index_from_scores(
        in_sample_results
            .iter()
            .map(|m| in_sample_selection_score(m.trade_count, m.total_net_pnl)),
    )
}

#[allow(clippy::too_many_arguments)]
fn simulate_strategy_window_interruptible<F>(
    bars: &[ResearchBar],
    eval_start_idx: usize,
    eval_end_idx: usize,
    params: StrategyParams,
    scope: MetricScope,
    window: TimeWindow,
    costs: CostModel,
    initial_capital: f64,
    position_notional: f64,
    should_cancel: &mut F,
) -> Result<PerformanceMetrics, ResearchError>
where
    F: FnMut() -> bool,
{
    let signals =
        compute_causal_signals_interruptible(&bars[..eval_end_idx], params, should_cancel)?;
    let hold_bars = match params {
        StrategyParams::MovingAverageCrossover { hold_bars, .. }
        | StrategyParams::MomentumBreakout { hold_bars, .. }
        | StrategyParams::MeanReversionZScore { hold_bars, .. }
        | StrategyParams::OrderBlockSignal { hold_bars, .. } => hold_bars,
    };

    let mut trades = Vec::new();
    let mut signal_idx = eval_start_idx;
    let mut steps = 0usize;

    // Causal execution: signal observed on completed bar `signal_idx` enters
    // on `signal_idx + 1` open and exits on `exit_idx` close inside `eval_end_idx`.
    while signal_idx + 1 < eval_end_idx {
        if steps & 63 == 0 && should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        steps += 1;
        if let Some(direction) = signals[signal_idx] {
            let entry_idx = signal_idx + 1;
            let exit_idx = entry_idx
                .saturating_add(hold_bars - 1)
                .min(eval_end_idx - 1);
            let trade = execute_trade(
                &bars[entry_idx],
                &bars[exit_idx],
                direction,
                exit_idx - entry_idx + 1,
                costs,
                position_notional,
            );
            trades.push(trade);
            signal_idx = exit_idx + 1;
        } else {
            signal_idx += 1;
        }
    }

    Ok(summarize_trades(scope, window, initial_capital, trades))
}

fn execute_trade(
    entry_bar: &ResearchBar,
    exit_bar: &ResearchBar,
    direction: TradeDirection,
    hold_bars: usize,
    costs: CostModel,
    position_notional: f64,
) -> SimulatedTrade {
    let entry_price = entry_bar.open.to_f64();
    let exit_price = exit_bar.close.to_f64();
    let units = position_notional / entry_price;
    let gross_pnl = match direction {
        TradeDirection::Long => (exit_price - entry_price) * units,
        TradeDirection::Short => (entry_price - exit_price) * units,
    };
    let exit_notional = exit_price * units;
    let hold_ms = exit_bar
        .time
        .as_u64()
        .saturating_sub(entry_bar.time.as_u64());
    let cost = costs.round_trip_cost(position_notional, exit_notional, hold_ms);
    let net_pnl = gross_pnl - cost;

    SimulatedTrade {
        entry_time: entry_bar.time,
        exit_time: exit_bar.time,
        direction,
        entry_price,
        exit_price,
        gross_pnl,
        cost,
        net_pnl,
        hold_bars,
    }
}

fn compute_causal_signals_interruptible<F>(
    bars: &[ResearchBar],
    params: StrategyParams,
    should_cancel: &mut F,
) -> Result<Vec<Option<TradeDirection>>, ResearchError>
where
    F: FnMut() -> bool,
{
    let n = bars.len();
    let mut signals = vec![None; n];
    let closes: Vec<f64> = bars.iter().map(|b| b.close.to_f64()).collect();

    match params {
        StrategyParams::MovingAverageCrossover {
            fast_period,
            slow_period,
            ..
        } => {
            if n < slow_period {
                return Ok(signals);
            }
            // Exact integer prefix sums keep this O(n), and ties on flat
            // prices are compared without floating-point rounding.
            let mut prefix = Vec::with_capacity(n + 1);
            prefix.push(0i128);
            for bar in bars {
                prefix.push(prefix[prefix.len() - 1] + i128::from(bar.close.units));
            }
            // Ordering of the fast mean against the slow mean for the windows
            // ending just before index `end`.
            let compare = |end: usize| {
                let fast = prefix[end] - prefix[end - fast_period];
                let slow = prefix[end] - prefix[end - slow_period];
                (fast * slow_period as i128).cmp(&(slow * fast_period as i128))
            };
            for (i, signal) in signals.iter_mut().enumerate().skip(slow_period) {
                if (i - slow_period) & 63 == 0 && should_cancel() {
                    return Err(ResearchError::Cancelled);
                }
                let (previous, now) = (compare(i), compare(i + 1));
                if previous.is_le() && now.is_gt() {
                    *signal = Some(TradeDirection::Long);
                } else if previous.is_ge() && now.is_lt() {
                    *signal = Some(TradeDirection::Short);
                }
            }
        }
        StrategyParams::MomentumBreakout {
            lookback,
            threshold_bps,
            ..
        } => {
            let threshold_frac = threshold_bps / 10_000.0;
            for i in lookback..n {
                if (i - lookback) & 63 == 0 && should_cancel() {
                    return Err(ResearchError::Cancelled);
                }
                let prior_close = closes[i - lookback];
                if prior_close <= 0.0 {
                    continue;
                }
                let ret = (closes[i] - prior_close) / prior_close;
                if ret >= threshold_frac {
                    signals[i] = Some(TradeDirection::Long);
                } else if ret <= -threshold_frac {
                    signals[i] = Some(TradeDirection::Short);
                }
            }
        }
        StrategyParams::MeanReversionZScore {
            lookback, entry_z, ..
        } => {
            for i in (lookback - 1)..n {
                if (i + 1 - lookback) & 63 == 0 && should_cancel() {
                    return Err(ResearchError::Cancelled);
                }
                let window = &closes[i + 1 - lookback..=i];
                let avg = mean(window);
                let var =
                    window.iter().map(|&x| (x - avg) * (x - avg)).sum::<f64>() / (lookback as f64);
                let std = var.sqrt();
                if std <= 1e-12 {
                    continue;
                }
                let z = (closes[i] - avg) / std;
                if z <= -entry_z {
                    signals[i] = Some(TradeDirection::Long);
                } else if z >= entry_z {
                    signals[i] = Some(TradeDirection::Short);
                }
            }
        }
        StrategyParams::OrderBlockSignal {
            config,
            price_step_f64,
            ..
        } => {
            let step = PriceStep {
                units: Price::from_f64(price_step_f64).units,
            };
            let mut scanner = OrderBlockScanner::new(step, config).map_err(|e| {
                ResearchError::InvalidSearchConfig(format!("scanner init error: {e:?}"))
            })?;
            for (i, bar) in bars.iter().enumerate() {
                if i & 63 == 0 && should_cancel() {
                    return Err(ResearchError::Cancelled);
                }
                let outcome = scanner
                    .push_bar(ScannerBar::completed(i, bar.to_kline()))
                    .map_err(|e| {
                        ResearchError::InvalidDataset(format!("scanner step failed: {e:?}"))
                    })?;
                if let Some(zone_id) = outcome.confirmed_zone_id
                    && let Some(zone) = scanner.order_blocks().iter().rfind(|ob| ob.id == zone_id)
                {
                    signals[i] = Some(match zone.direction {
                        OrderBlockDirection::Bullish => TradeDirection::Long,
                        OrderBlockDirection::Bearish => TradeDirection::Short,
                    });
                }
            }
        }
    }

    Ok(signals)
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / (values.len() as f64)
}

#[allow(clippy::too_many_arguments)]
fn run_random_entry_baseline_interruptible<F>(
    holdout_bars: &[ResearchBar],
    strategy_holdout: &PerformanceMetrics,
    root_seed: u64,
    candidate_index: usize,
    iterations: usize,
    costs: CostModel,
    initial_capital: f64,
    position_notional: f64,
    ledger: &mut ResearchLedger,
    should_cancel: &mut F,
) -> Result<RandomEntryBaseline, ResearchError>
where
    F: FnMut() -> bool,
{
    let baseline_seed = derive_baseline_seed(root_seed, candidate_index);
    let mut rng = SplitMix64::new(baseline_seed);

    let target_trades = strategy_holdout.trade_count;
    if target_trades == 0 || holdout_bars.len() < 2 {
        return Ok(RandomEntryBaseline {
            iterations,
            seed: baseline_seed,
            mean_net_expectancy: 0.0,
            median_net_expectancy: 0.0,
            std_net_expectancy: 0.0,
            mean_max_drawdown_pct: 0.0,
            mean_total_net_pnl: 0.0,
            mean_trade_count: 0.0,
            empirical_p_value: 1.0,
            excess_net_expectancy: strategy_holdout.net_expectancy,
        });
    }

    let hold_lengths: Vec<usize> = strategy_holdout
        .trades
        .iter()
        .map(|t| t.hold_bars.max(1))
        .collect();
    // Random entries keep the strategy's own long/short mix. A coin flip would
    // credit a mostly-long strategy for a rising market.
    let mut sides: Vec<TradeDirection> = strategy_holdout
        .trades
        .iter()
        .map(|t| t.direction)
        .collect();
    let holdout_window = strategy_holdout.window;

    let mut expectancies = Vec::with_capacity(iterations);
    let mut drawdowns = Vec::with_capacity(iterations);
    let mut total_pnls = Vec::with_capacity(iterations);
    let mut trade_counts = Vec::with_capacity(iterations);
    let mut exceed_count = 0usize;

    for trial_index in 0..iterations {
        if should_cancel() {
            return Err(ResearchError::Cancelled);
        }
        for i in (1..sides.len()).rev() {
            sides.swap(i, rng.gen_range_usize(i + 1));
        }
        let mut trades = Vec::with_capacity(target_trades);
        let mut cursor = 0usize;
        let max_start = holdout_bars.len() - 1;

        for (trade_slot, &direction) in sides.iter().enumerate() {
            if cursor >= max_start {
                break;
            }
            let remaining_slots = target_trades - trade_slot;
            let available = max_start - cursor;
            let stride = (available / remaining_slots).max(1);
            let offset = rng.gen_range_usize(stride);
            let entry_idx = (cursor + offset).min(max_start - 1);
            let hold = hold_lengths[rng.gen_range_usize(hold_lengths.len())];
            let exit_idx = (entry_idx + hold - 1).min(max_start);

            trades.push(execute_trade(
                &holdout_bars[entry_idx],
                &holdout_bars[exit_idx],
                direction,
                exit_idx - entry_idx + 1,
                costs,
                position_notional,
            ));
            cursor = exit_idx + 1;
        }

        let trial_trades_checksum = compute_trial_trades_checksum(&trades);
        let summary = summarize_trades(
            MetricScope::HoldoutOnly,
            holdout_window,
            initial_capital,
            trades,
        );
        ledger.push(ResearchLedgerEntryKind::BaselineTrial {
            candidate_index,
            trial_index,
            trade_count: summary.trade_count,
            total_net_pnl: summary.total_net_pnl,
            max_drawdown_pct: summary.max_drawdown_pct,
            trial_trades_checksum,
        });
        if summary.net_expectancy >= strategy_holdout.net_expectancy {
            exceed_count += 1;
        }
        expectancies.push(summary.net_expectancy);
        drawdowns.push(summary.max_drawdown_pct);
        total_pnls.push(summary.total_net_pnl);
        trade_counts.push(summary.trade_count as f64);
    }

    let mean_net_expectancy = mean(&expectancies);
    let std_net_expectancy = std_dev(&expectancies, mean_net_expectancy);
    let median_net_expectancy = median(&mut expectancies);
    let empirical_p_value = ((exceed_count + 1) as f64) / ((iterations + 1) as f64);

    Ok(RandomEntryBaseline {
        iterations,
        seed: baseline_seed,
        mean_net_expectancy,
        median_net_expectancy,
        std_net_expectancy,
        mean_max_drawdown_pct: mean(&drawdowns),
        mean_total_net_pnl: mean(&total_pnls),
        mean_trade_count: mean(&trade_counts),
        empirical_p_value,
        excess_net_expectancy: strategy_holdout.net_expectancy - mean_net_expectancy,
    })
}

fn hash_simulated_trade(h: &mut CanonicalHasher, trade: &SimulatedTrade) {
    h.write_u64(trade.entry_time.as_u64());
    h.write_u64(trade.exit_time.as_u64());
    h.write_u8(match trade.direction {
        TradeDirection::Long => 0,
        TradeDirection::Short => 1,
    });
    h.write_u64(trade.entry_price.to_bits());
    h.write_u64(trade.exit_price.to_bits());
    h.write_u64(trade.gross_pnl.to_bits());
    h.write_u64(trade.cost.to_bits());
    h.write_u64(trade.net_pnl.to_bits());
    h.write_u64(trade.hold_bars as u64);
}

fn compute_trial_trades_checksum(trades: &[SimulatedTrade]) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-research-trial-trades-v1");
    h.write_u64(trades.len() as u64);
    for trade in trades {
        hash_simulated_trade(&mut h, trade);
    }
    h.finish_u64()
}

fn compute_research_ledger_entry_checksum(
    prev_checksum: u64,
    index: u64,
    kind: &ResearchLedgerEntryKind,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-research-ledger-entry-v1");
    h.write_u64(prev_checksum);
    h.write_u64(index);
    match kind {
        ResearchLedgerEntryKind::StrategyTrade {
            candidate_index,
            scope,
            trade_index,
            trade,
        } => {
            h.write_u8(0);
            h.write_u64(*candidate_index as u64);
            h.write_u8(match scope {
                MetricScope::InSampleOnly => 0,
                MetricScope::HoldoutOnly => 1,
            });
            h.write_u64(*trade_index as u64);
            hash_simulated_trade(&mut h, trade);
        }
        ResearchLedgerEntryKind::BaselineTrial {
            candidate_index,
            trial_index,
            trade_count,
            total_net_pnl,
            max_drawdown_pct,
            trial_trades_checksum,
        } => {
            h.write_u8(1);
            h.write_u64(*candidate_index as u64);
            h.write_u64(*trial_index as u64);
            h.write_u64(*trade_count as u64);
            h.write_u64(total_net_pnl.to_bits());
            h.write_u64(max_drawdown_pct.to_bits());
            h.write_u64(*trial_trades_checksum);
        }
    }
    h.finish_u64()
}

fn std_dev(values: &[f64], avg: f64) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let var = values.iter().map(|&v| (v - avg) * (v - avg)).sum::<f64>() / (values.len() as f64);
    var.sqrt()
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        0.5 * (values[mid - 1] + values[mid])
    }
}

fn derive_baseline_seed(root_seed: u64, candidate_index: usize) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-research-random-entry-v1");
    h.write_u64(root_seed);
    h.write_u64(candidate_index as u64);
    h.finish_u64()
}

/// Deterministic zero-dependency SplitMix64 PRNG for reproducible random-entry
/// Monte Carlo comparators.
#[derive(Debug, Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn gen_range_usize(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            return 0;
        }
        (self.next_u64() % (upper_exclusive as u64)) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{Ticker, TickerInfo, adapter::Exchange};

    fn test_instrument() -> InstrumentId {
        InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ))
    }

    fn synthetic_trending_dataset(bar_count: usize) -> ResearchDataset {
        let start_ms = 1_704_067_200_000_u64; // 2024-01-01T00:00:00Z
        let step_ms = 60_000_u64;
        let mut bars = Vec::with_capacity(bar_count);
        let mut price = 100.0_f64;

        for i in 0..bar_count {
            // Alternating regime swings so crossover/momentum strategies find
            // repeatable trades in both in-sample and chronological holdout.
            let cycle = (i % 24) as f64;
            let drift = if cycle < 12.0 { 0.45 } else { -0.40 };
            let open = price;
            let close = (open + drift).max(10.0);
            let high = open.max(close) + 0.35;
            let low = (open.min(close) - 0.35).max(1.0);
            bars.push(ResearchBar::new(
                UnixMs::from_millis(start_ms + (i as u64) * step_ms),
                open,
                high,
                low,
                close,
                10.0 + (i % 7) as f64,
            ));
            price = close;
        }

        ResearchDataset::new(test_instrument(), Timeframe::M1, bars)
            .expect("valid synthetic dataset")
    }

    fn base_config(seed: Option<u64>, grid: Vec<StrategyParams>) -> ResearchRunConfig {
        ResearchRunConfig {
            run_id: "m4-4-regression".to_owned(),
            instrument: test_instrument(),
            timeframe: Timeframe::M1,
            initial_capital: 10_000.0,
            position_notional: 1_000.0,
            costs: CostModel::new(4.0, 2.0, 1.0, 0.25).expect("valid cost model"),
            calendar: TradingCalendar::crypto_24x7_utc(),
            holdout: HoldoutSpec {
                train_fraction: 0.6,
                purge_bars: 2,
                min_holdout_bars: 20,
            },
            seed,
            code_revision: CodeRevision::new("deadbeef", "0.9.0", Some(false))
                .expect("valid code revision"),
            random_baseline_trials: 100,
            correction_method: MultipleTestCorrectionMethod::HolmBonferroni,
            alpha: 0.05,
            candidate_grid: grid,
        }
    }

    #[test]
    fn seeded_parameter_search_carries_full_provenance_holdout_metrics_and_baseline() {
        let dataset = synthetic_trending_dataset(180);
        let grid = vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 4,
            },
            StrategyParams::MovingAverageCrossover {
                fast_period: 3,
                slow_period: 8,
                hold_bars: 5,
            },
            StrategyParams::MomentumBreakout {
                lookback: 4,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
            StrategyParams::MeanReversionZScore {
                lookback: 6,
                entry_z: 1.2,
                hold_bars: 3,
            },
        ];

        let cfg = base_config(Some(42), grid);
        let report_a = run_research(&dataset, &cfg).expect("seeded search succeeds");
        let report_b = run_research(&dataset, &cfg).expect("same seed is deterministic");
        assert_eq!(report_a, report_b);

        // Verify provenance travels with the report.
        assert_eq!(report_a.dataset_hash, dataset.dataset_hash());
        assert_eq!(report_a.seed, Some(42));
        assert_eq!(report_a.code_revision.revision, "deadbeef");
        assert_eq!(report_a.costs, cfg.costs);
        assert_eq!(report_a.calendar, cfg.calendar);
        assert_eq!(report_a.run_config, cfg);
        report_a
            .verify_against_dataset(&dataset)
            .expect("report verifies against original dataset");

        // Verify chronological holdout separation (including purge gap).
        assert!(report_a.in_sample_window.end < report_a.holdout_window.start);
        assert_eq!(report_a.in_sample_window.bar_count, 108);
        assert_eq!(report_a.holdout_window.bar_count, 70);
        assert_eq!(report_a.candidates.len(), 4);

        for cand in &report_a.candidates {
            assert_eq!(cand.holdout_metrics.scope, MetricScope::HoldoutOnly);
            assert_eq!(cand.holdout_metrics.window, report_a.holdout_window);
            assert!(cand.holdout_metrics.trade_count > 0);
            assert!(cand.holdout_metrics.total_costs > 0.0);
            assert!(cand.holdout_metrics.net_expectancy < cand.holdout_metrics.gross_expectancy);
            assert!(cand.holdout_metrics.max_drawdown_abs >= 0.0);
            assert!(cand.holdout_metrics.max_drawdown_pct >= 0.0);

            for trade in &cand.holdout_metrics.trades {
                assert!(report_a.holdout_window.contains(trade.entry_time));
                assert!(report_a.holdout_window.contains(trade.exit_time));
                assert!(trade.entry_time > report_a.in_sample_window.end);
            }

            // Random-entry comparator sits beside holdout strategy numbers.
            assert_eq!(cand.random_entry_baseline.iterations, 100);
            assert!(cand.random_entry_baseline.mean_trade_count > 0.0);
            assert!(cand.random_entry_baseline.empirical_p_value > 0.0);
            assert!(cand.random_entry_baseline.empirical_p_value <= 1.0);

            // Multiple-test correction applied across all 4 parameter candidates.
            assert!(cand.multiple_test.correction_applied);
            assert_eq!(cand.multiple_test.num_hypotheses, 4);
            assert!(cand.multiple_test.adjusted_p_value >= cand.multiple_test.raw_p_value);
        }

        // Different seed preserves dataset_hash while altering random-entry baseline draws.
        let cfg_other_seed = base_config(Some(99), cfg.candidate_grid.clone());
        let report_other = run_research(&dataset, &cfg_other_seed).expect("other seed runs");
        assert_eq!(report_other.dataset_hash, report_a.dataset_hash);
        assert_ne!(
            report_other.candidates[0].random_entry_baseline.seed,
            report_a.candidates[0].random_entry_baseline.seed
        );
    }

    #[test]
    fn negative_missing_seed_or_dataset_hash_fails() {
        let dataset = synthetic_trending_dataset(120);
        let grid = vec![StrategyParams::MovingAverageCrossover {
            fast_period: 2,
            slow_period: 5,
            hold_bars: 3,
        }];

        // Missing seed rejected at run time.
        let missing_seed_cfg = base_config(None, grid.clone());
        let err = run_research(&dataset, &missing_seed_cfg).expect_err("missing seed must fail");
        assert_eq!(err, ResearchError::MissingSeed);

        // Build a valid report, then strip seed / dataset_hash and verify validation fails.
        let valid = run_research(&dataset, &base_config(Some(7), grid)).expect("valid report");

        let mut no_seed = valid.clone();
        no_seed.seed = None;
        assert_eq!(no_seed.validate().unwrap_err(), ResearchError::MissingSeed);

        let json_missing_seed = serde_json::to_string(&no_seed).expect("serialize");
        assert_eq!(
            ResearchReport::from_json_verified(&json_missing_seed).unwrap_err(),
            ResearchError::MissingSeed
        );

        let mut empty_hash = valid.clone();
        empty_hash.dataset_hash = DatasetHash(String::new());
        assert!(matches!(
            empty_hash.validate().unwrap_err(),
            ResearchError::InvalidDatasetHash(_)
        ));

        let mut bad_hash = valid.clone();
        bad_hash.dataset_hash = DatasetHash("not-a-sha256".to_owned());
        assert!(matches!(
            bad_hash.validate().unwrap_err(),
            ResearchError::InvalidDatasetHash(_)
        ));

        let mut bad_rev = valid.clone();
        bad_rev.code_revision.revision.clear();
        assert_eq!(
            bad_rev.validate().unwrap_err(),
            ResearchError::MissingCodeRevision
        );

        // Mutating the dataset invalidates verification against the original report.
        let mut altered_bars = dataset.bars.clone();
        altered_bars[10].close = Price::from_f64(altered_bars[10].close.to_f64() + 1.0);
        altered_bars[10].high = altered_bars[10].high.max(altered_bars[10].close);
        let altered_dataset =
            ResearchDataset::new(dataset.instrument, dataset.timeframe, altered_bars)
                .expect("altered dataset");
        assert!(matches!(
            valid.verify_against_dataset(&altered_dataset).unwrap_err(),
            ResearchError::InvalidDatasetHash(_)
        ));
    }

    #[test]
    fn negative_in_sample_presented_as_holdout_fails() {
        let dataset = synthetic_trending_dataset(140);
        let grid = vec![StrategyParams::MovingAverageCrossover {
            fast_period: 2,
            slow_period: 5,
            hold_bars: 3,
        }];
        let valid = run_research(&dataset, &base_config(Some(11), grid)).expect("valid report");

        // Case 1: holdout_metrics tagged with MetricScope::InSampleOnly.
        let mut mislabeled_scope = valid.clone();
        mislabeled_scope.candidates[0].holdout_metrics.scope = MetricScope::InSampleOnly;
        assert!(matches!(
            mislabeled_scope.validate().unwrap_err(),
            ResearchError::InSamplePresentedAsHoldout(_)
        ));

        // Case 2: holdout_metrics window points at in_sample_window.
        let mut in_sample_window_swap = valid.clone();
        in_sample_window_swap.candidates[0].holdout_metrics.window = valid.in_sample_window;
        assert!(matches!(
            in_sample_window_swap.validate().unwrap_err(),
            ResearchError::InSamplePresentedAsHoldout(_)
        ));

        // Case 3: holdout trades include a trade whose timestamp falls in in-sample window.
        let mut leaked_trade = valid.clone();
        assert!(!leaked_trade.candidates[0].holdout_metrics.trades.is_empty());
        leaked_trade.candidates[0].holdout_metrics.trades[0].entry_time =
            valid.in_sample_window.start;
        assert!(matches!(
            leaked_trade.validate().unwrap_err(),
            ResearchError::InSamplePresentedAsHoldout(_)
        ));
        // Case 4: holdout summary numbers replaced with in-sample numbers while keeping holdout trades.
        let mut fake_summary = valid.clone();
        fake_summary.candidates[0].holdout_metrics.net_expectancy += 50.0;
        assert!(matches!(
            fake_summary.validate().unwrap_err(),
            ResearchError::InSamplePresentedAsHoldout(_)
        ));
    }

    #[test]
    fn negative_uncorrected_multiple_comparisons_presented_as_significant_fails() {
        let dataset = synthetic_trending_dataset(160);
        let grid = vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 4,
                hold_bars: 3,
            },
            StrategyParams::MovingAverageCrossover {
                fast_period: 3,
                slow_period: 6,
                hold_bars: 4,
            },
            StrategyParams::MovingAverageCrossover {
                fast_period: 4,
                slow_period: 9,
                hold_bars: 5,
            },
            StrategyParams::MomentumBreakout {
                lookback: 3,
                threshold_bps: 20.0,
                hold_bars: 4,
            },
            StrategyParams::MomentumBreakout {
                lookback: 5,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
        ];
        let mut report =
            run_research(&dataset, &base_config(Some(23), grid)).expect("valid multi-trial run");

        // Simulate a p=0.02 raw hit across 5 trials (Bonferroni/Holm adjusted >= 0.10 >= alpha=0.05)
        // being falsely reported as significant.
        for (i, cand) in report.candidates.iter_mut().enumerate() {
            cand.multiple_test.raw_p_value = if i == 0 { 0.02 } else { 0.50 };
            cand.random_entry_baseline.empirical_p_value = cand.multiple_test.raw_p_value;
        }
        let adjusted = apply_multiple_test_correction(
            &[0.02, 0.50, 0.50, 0.50, 0.50],
            report.run_config.correction_method,
        );
        assert!(
            adjusted[0] >= 0.05,
            "corrected p-value must fail 0.05 alpha"
        );

        // Case 1: Claiming significance using raw p=0.02 instead of adjusted p=0.10 fails.
        let mut false_sig = report.clone();
        for (i, cand) in false_sig.candidates.iter_mut().enumerate() {
            cand.multiple_test.adjusted_p_value = adjusted[i];
            cand.multiple_test.is_significant = i == 0; // falsely marked significant!
        }
        assert!(matches!(
            false_sig.validate().unwrap_err(),
            ResearchError::UncorrectedMultipleComparison(_)
        ));

        // Case 2: Leaving adjusted_p_value equal to raw_p_value (uncorrected) fails.
        let mut skipped_adjustment = report.clone();
        for (i, cand) in skipped_adjustment.candidates.iter_mut().enumerate() {
            cand.multiple_test.adjusted_p_value = cand.multiple_test.raw_p_value;
            cand.multiple_test.is_significant = i == 0;
        }
        assert!(matches!(
            skipped_adjustment.validate().unwrap_err(),
            ResearchError::UncorrectedMultipleComparison(_)
        ));

        // Case 3: Setting correction_applied = false in a multi-parameter search fails.
        let mut flag_false = report.clone();
        for (i, cand) in flag_false.candidates.iter_mut().enumerate() {
            cand.multiple_test.adjusted_p_value = adjusted[i];
            cand.multiple_test.is_significant = false;
        }
        flag_false.candidates[0].multiple_test.correction_applied = false;
        assert!(matches!(
            flag_false.validate().unwrap_err(),
            ResearchError::UncorrectedMultipleComparison(_)
        ));
    }

    #[test]
    fn multiple_test_correction_formulas_and_drawdown_math_are_exact() {
        let raw = [0.01, 0.04, 0.03, 0.20];

        let bonf = apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::Bonferroni);
        assert!((bonf[0] - 0.04).abs() < 1e-12);
        assert!((bonf[1] - 0.16).abs() < 1e-12);
        assert!((bonf[2] - 0.12).abs() < 1e-12);
        assert!((bonf[3] - 0.80).abs() < 1e-12);

        // Holm sorted p-values: 0.01(*4=0.04), 0.03(*3=0.09), 0.04(*2=0.08->monotone 0.09), 0.20(*1=0.20)
        let holm =
            apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::HolmBonferroni);
        assert!((holm[0] - 0.04).abs() < 1e-12);
        assert!((holm[2] - 0.09).abs() < 1e-12);
        assert!((holm[1] - 0.09).abs() < 1e-12);
        assert!((holm[3] - 0.20).abs() < 1e-12);

        // BH sorted p-values: rank4: 0.20*4/4=0.20, rank3: 0.04*4/3=0.053333..., rank2: 0.03*4/2=0.06->min 0.053333..., rank1: 0.01*4/1=0.04
        let bh =
            apply_multiple_test_correction(&raw, MultipleTestCorrectionMethod::BenjaminiHochberg);
        assert!((bh[0] - 0.04).abs() < 1e-12);
        assert!((bh[2] - (0.04 * 4.0 / 3.0)).abs() < 1e-12);
        assert!((bh[1] - (0.04 * 4.0 / 3.0)).abs() < 1e-12);
        assert!((bh[3] - 0.20).abs() < 1e-12);

        // Analytical drawdown & net expectancy verification:
        // Initial capital = 1000. Trades: +200 (equity 1200, peak 1200), -300 (equity 900, dd=300=25%), +100 (equity 1000).
        let window = TimeWindow {
            start: UnixMs::from_millis(1000),
            end: UnixMs::from_millis(5000),
            bar_count: 5,
        };
        let trades = vec![
            SimulatedTrade {
                entry_time: UnixMs::from_millis(1000),
                exit_time: UnixMs::from_millis(2000),
                direction: TradeDirection::Long,
                entry_price: 100.0,
                exit_price: 120.0,
                gross_pnl: 210.0,
                cost: 10.0,
                net_pnl: 200.0,
                hold_bars: 1,
            },
            SimulatedTrade {
                entry_time: UnixMs::from_millis(2000),
                exit_time: UnixMs::from_millis(3000),
                direction: TradeDirection::Long,
                entry_price: 100.0,
                exit_price: 70.0,
                gross_pnl: -290.0,
                cost: 10.0,
                net_pnl: -300.0,
                hold_bars: 1,
            },
            SimulatedTrade {
                entry_time: UnixMs::from_millis(3000),
                exit_time: UnixMs::from_millis(4000),
                direction: TradeDirection::Long,
                entry_price: 100.0,
                exit_price: 110.0,
                gross_pnl: 110.0,
                cost: 10.0,
                net_pnl: 100.0,
                hold_bars: 1,
            },
        ];
        let summary = summarize_trades(MetricScope::HoldoutOnly, window, 1_000.0, trades);
        assert_eq!(summary.trade_count, 3);
        assert_eq!(summary.winning_trades, 2);
        assert_eq!(summary.losing_trades, 1);
        assert!((summary.total_costs - 30.0).abs() < 1e-12);
        assert!((summary.net_expectancy - 0.0).abs() < 1e-12);
        assert!((summary.gross_expectancy - 10.0).abs() < 1e-12);
        assert!((summary.max_drawdown_abs - 300.0).abs() < 1e-12);
        assert!((summary.max_drawdown_pct - 0.25).abs() < 1e-12);
    }

    #[test]
    fn calendar_filtering_and_order_block_strategy_integrate_cleanly() {
        // 2024-01-05 is Friday, 2024-01-06 is Saturday, 2024-01-07 is Sunday, 2024-01-08 is Monday.
        let fri_ms = 1_704_441_600_000_u64; // 2024-01-05T08:00:00Z
        let day_ms = 86_400_000_u64;
        let calendar = TradingCalendar::scheduled_utc(
            "MON-FRI-DAYTIME",
            vec![0, 1, 2, 3, 4],
            8 * 60,
            18 * 60,
            vec![],
        )
        .expect("valid scheduled calendar");
        assert!(calendar.is_active(UnixMs::from_millis(fri_ms)));
        assert!(!calendar.is_active(UnixMs::from_millis(fri_ms + day_ms))); // Saturday excluded

        let mut bars = Vec::new();
        let mut anchor = 100.0_f64;
        // Build 120 hourly bars across Fri..Wed so weekend/off-hours bars get filtered out
        // and active weekday bars contain 6-bar motifs (5 tight bearish bars + 1 bullish displacement)
        // that confirm OrderBlocks in both in-sample and chronological holdout.
        for i in 0..120 {
            let t = UnixMs::from_millis(fri_ms + (i as u64) * 3_600_000);
            let phase = i % 6;
            let bar = if phase < 5 {
                ResearchBar::new(t, anchor, anchor + 0.1, anchor - 0.3, anchor - 0.1, 5.0)
            } else {
                let b = ResearchBar::new(
                    t,
                    anchor - 0.1,
                    anchor + 2.0,
                    anchor - 0.1,
                    anchor + 1.8,
                    12.0,
                );
                if calendar.is_active(t) {
                    anchor += 1.8;
                }
                b
            };
            bars.push(bar);
        }
        let dataset =
            ResearchDataset::new(test_instrument(), Timeframe::H1, bars).expect("valid dataset");

        let mut cfg = base_config(
            Some(55),
            vec![
                StrategyParams::OrderBlockSignal {
                    config: OrderBlockConfig::default(),
                    hold_bars: 3,
                    price_step_f64: 0.1,
                },
                StrategyParams::MomentumBreakout {
                    lookback: 3,
                    threshold_bps: 15.0,
                    hold_bars: 3,
                },
            ],
        );
        cfg.timeframe = Timeframe::H1;
        cfg.calendar = calendar.clone();
        cfg.holdout = HoldoutSpec {
            train_fraction: 0.5,
            purge_bars: 1,
            min_holdout_bars: 5,
        };

        let report = run_research(&dataset, &cfg).expect("calendar + OB search succeeds");
        assert_eq!(report.calendar, calendar);
        assert!(report.in_sample_window.end < report.holdout_window.start);
        assert!(
            report.candidates[0].in_sample_trade_count >= 1,
            "OrderBlock candidate must produce at least one in-sample trade"
        );
        assert!(
            report.candidates[0].holdout_metrics.trade_count >= 1,
            "OrderBlock candidate must produce at least one holdout trade"
        );
        report.validate().expect("valid report");
    }

    #[test]
    fn negative_selected_candidate_index_non_argmax_rejected() {
        let dataset = synthetic_trending_dataset(180);
        let grid = vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 4,
            },
            StrategyParams::MovingAverageCrossover {
                fast_period: 4,
                slow_period: 12,
                hold_bars: 6,
            },
            StrategyParams::MomentumBreakout {
                lookback: 4,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
        ];
        let valid = run_research(&dataset, &base_config(Some(42), grid)).expect("valid report");
        let non_best = (valid.selected_candidate_index + 1) % valid.candidates.len();
        assert_ne!(
            valid.candidates[non_best].in_sample_total_net_pnl,
            valid.candidates[valid.selected_candidate_index].in_sample_total_net_pnl
        );

        let mut tampered = valid.clone();
        tampered.selected_candidate_index = non_best;
        assert!(matches!(
            tampered.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));
        let tampered_json = serde_json::to_string(&tampered).expect("serialize tampered");
        assert!(matches!(
            ResearchReport::from_json_verified(&tampered_json).unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        // Stripping in_sample_total_net_pnl / in_sample_metrics must be rejected even if the JSON
        // still parses via serde defaults (plain stripping AND summary+selection tampering).
        let mut legacy_val: serde_json::Value =
            serde_json::from_str(&valid.to_json_pretty().expect("serialize valid"))
                .expect("parse json");
        for cand in legacy_val["candidates"]
            .as_array_mut()
            .expect("candidates array")
        {
            let obj = cand.as_object_mut().expect("candidate object");
            obj.remove("in_sample_total_net_pnl");
            obj.remove("in_sample_metrics");
        }
        let legacy_json = serde_json::to_string(&legacy_val).expect("serialize legacy");
        assert!(matches!(
            ResearchReport::from_json_verified(&legacy_json).unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        // Tampering summaries AND selected_candidate_index after stripping must also be rejected.
        legacy_val["selected_candidate_index"] = serde_json::json!(non_best);
        let tampered_cand = legacy_val["candidates"][non_best]
            .as_object_mut()
            .expect("non_best candidate object");
        tampered_cand.insert("in_sample_trade_count".to_owned(), serde_json::json!(100));
        tampered_cand.insert(
            "in_sample_net_expectancy".to_owned(),
            serde_json::json!(1_000_000.0),
        );
        let tampered_legacy_json =
            serde_json::to_string(&legacy_val).expect("serialize tampered legacy");
        assert!(matches!(
            ResearchReport::from_json_verified(&tampered_legacy_json).unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));
    }

    #[test]
    fn negative_dropped_trailing_candidate_and_baseline_iterations_mismatch_rejected() {
        let dataset = synthetic_trending_dataset(180);
        let grid = vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 4,
            },
            StrategyParams::MovingAverageCrossover {
                fast_period: 4,
                slow_period: 12,
                hold_bars: 6,
            },
            StrategyParams::MomentumBreakout {
                lookback: 4,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
        ];
        let valid = run_research(&dataset, &base_config(Some(42), grid)).expect("valid report");

        // (1) Drop the trailing candidate and recompute selection + multiple-test adjustments.
        let mut dropped = valid.clone();
        dropped.candidates.pop().expect("trailing candidate");
        let remaining_len = dropped.candidates.len();
        let raw_p: Vec<f64> = dropped
            .candidates
            .iter()
            .map(|c| c.multiple_test.raw_p_value)
            .collect();
        let adjusted = apply_multiple_test_correction(&raw_p, dropped.run_config.correction_method);
        for (idx, cand) in dropped.candidates.iter_mut().enumerate() {
            cand.multiple_test.num_hypotheses = remaining_len;
            cand.multiple_test.adjusted_p_value = adjusted[idx];
            cand.multiple_test.correction_applied = remaining_len > 1;
            cand.multiple_test.is_significant = adjusted[idx] < cand.multiple_test.alpha;
        }
        dropped.selected_candidate_index =
            select_best_index_from_scores(dropped.candidates.iter().map(|c| {
                let m = c.in_sample_metrics.as_ref().expect("in_sample_metrics");
                in_sample_selection_score(m.trade_count, m.total_net_pnl)
            }));
        assert!(matches!(
            dropped.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        // (3) Mutate random_entry_baseline.iterations away from run_config.random_baseline_trials.
        let mut wrong_iters = valid.clone();
        wrong_iters.candidates[0].random_entry_baseline.iterations =
            wrong_iters.run_config.random_baseline_trials + 1;
        assert!(matches!(
            wrong_iters.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        let mut zero_iters = valid;
        zero_iters.candidates[0].random_entry_baseline.iterations = 0;
        assert!(matches!(
            zero_iters.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));
    }

    #[test]
    fn negative_dataset_validation_and_binding_mismatch_rejected() {
        let valid_dataset = synthetic_trending_dataset(120);
        let grid = vec![StrategyParams::MovingAverageCrossover {
            fast_period: 2,
            slow_period: 5,
            hold_bars: 3,
        }];
        let cfg = base_config(Some(7), grid);
        let valid_report = run_research(&valid_dataset, &cfg).expect("valid report");

        // Struct literal with out-of-order bars.
        let mut out_of_order_bars = valid_dataset.bars.clone();
        out_of_order_bars.swap(10, 11);
        let out_of_order_ds = ResearchDataset {
            instrument: valid_dataset.instrument,
            timeframe: valid_dataset.timeframe,
            bars: out_of_order_bars,
        };
        assert!(matches!(
            out_of_order_ds.validate().unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));
        assert!(matches!(
            run_research(&out_of_order_ds, &cfg).unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));
        assert!(matches!(
            valid_report
                .verify_against_dataset(&out_of_order_ds)
                .unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));

        // Struct literal with bad OHLC (high < low).
        let mut bad_ohlc_bars = valid_dataset.bars.clone();
        bad_ohlc_bars[5].high = Price::from_f64(1.0);
        bad_ohlc_bars[5].low = Price::from_f64(200.0);
        let bad_ohlc_ds = ResearchDataset {
            instrument: valid_dataset.instrument,
            timeframe: valid_dataset.timeframe,
            bars: bad_ohlc_bars,
        };
        assert!(matches!(
            bad_ohlc_ds.validate().unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));
        assert!(matches!(
            run_research(&bad_ohlc_ds, &cfg).unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));

        // Timeframe mismatch between config and dataset.
        let mut mismatched_tf_cfg = cfg.clone();
        mismatched_tf_cfg.timeframe = Timeframe::M5;
        assert!(matches!(
            run_research(&valid_dataset, &mismatched_tf_cfg).unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));
        let m5_dataset = ResearchDataset::new(
            valid_dataset.instrument,
            Timeframe::M5,
            valid_dataset.bars.clone(),
        )
        .expect("valid m5 dataset");
        assert!(matches!(
            valid_report
                .verify_against_dataset(&m5_dataset)
                .unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));

        // Instrument mismatch between config and dataset.
        let other_inst = InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        ));
        let mut mismatched_inst_cfg = cfg;
        mismatched_inst_cfg.instrument = other_inst;
        assert!(matches!(
            run_research(&valid_dataset, &mismatched_inst_cfg).unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));
        let other_inst_ds = ResearchDataset::new(
            other_inst,
            valid_dataset.timeframe,
            valid_dataset.bars.clone(),
        )
        .expect("valid eth dataset");
        assert!(matches!(
            valid_report
                .verify_against_dataset(&other_inst_ds)
                .unwrap_err(),
            ResearchError::InvalidDataset(_)
        ));
    }

    #[test]
    fn negative_tampered_metrics_trades_costs_and_nan_rejected() {
        let dataset = synthetic_trending_dataset(140);
        let grid = vec![StrategyParams::MovingAverageCrossover {
            fast_period: 2,
            slow_period: 5,
            hold_bars: 3,
        }];
        let valid = run_research(&dataset, &base_config(Some(13), grid)).expect("valid report");
        assert!(!valid.candidates[0].holdout_metrics.trades.is_empty());

        // Tamper holdout gross_expectancy.
        let mut bad_gross_exp = valid.clone();
        bad_gross_exp.candidates[0].holdout_metrics.gross_expectancy += 1.0;
        assert!(matches!(
            bad_gross_exp.validate().unwrap_err(),
            ResearchError::InSamplePresentedAsHoldout(_)
        ));

        // Tamper holdout total_gross_pnl, total_costs, win_rate, winning_trades.
        let mut bad_total_gross = valid.clone();
        bad_total_gross.candidates[0]
            .holdout_metrics
            .total_gross_pnl += 5.0;
        assert!(bad_total_gross.validate().is_err());

        let mut bad_total_costs = valid.clone();
        bad_total_costs.candidates[0].holdout_metrics.total_costs += 1.0;
        assert!(bad_total_costs.validate().is_err());

        let mut bad_win_rate = valid.clone();
        bad_win_rate.candidates[0].holdout_metrics.win_rate += 0.1;
        assert!(bad_win_rate.validate().is_err());

        let mut bad_win_count = valid.clone();
        bad_win_count.candidates[0].holdout_metrics.winning_trades += 1;
        assert!(bad_win_count.validate().is_err());

        // Tamper trade net_pnl.
        let mut bad_trade_net = valid.clone();
        bad_trade_net.candidates[0].holdout_metrics.trades[0].net_pnl += 0.5;
        assert!(matches!(
            bad_trade_net.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        // Tamper trade cost (while adjusting net_pnl to preserve net = gross - cost) -> CostModel check rejects.
        let mut bad_trade_cost = valid.clone();
        let t0 = &mut bad_trade_cost.candidates[0].holdout_metrics.trades[0];
        t0.cost = 0.0;
        t0.net_pnl = t0.gross_pnl;
        assert!(matches!(
            bad_trade_cost.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        // NaN net_expectancy & Infinity gross_expectancy must be explicitly rejected.
        let mut nan_net_exp = valid.clone();
        nan_net_exp.candidates[0].holdout_metrics.net_expectancy = f64::NAN;
        assert!(nan_net_exp.validate().is_err());

        let mut inf_gross_exp = valid.clone();
        inf_gross_exp.candidates[0].holdout_metrics.gross_expectancy = f64::INFINITY;
        assert!(inf_gross_exp.validate().is_err());

        // Tamper in-sample summary aggregate & in-sample trade net_pnl.
        let mut bad_in_sample_gross = valid.clone();
        bad_in_sample_gross.candidates[0]
            .in_sample_metrics
            .as_mut()
            .expect("in_sample_metrics")
            .gross_expectancy += 2.0;
        assert!(matches!(
            bad_in_sample_gross.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));

        let mut bad_in_sample_trade = valid;
        let is_metrics = bad_in_sample_trade.candidates[0]
            .in_sample_metrics
            .as_mut()
            .expect("in_sample_metrics");
        assert!(!is_metrics.trades.is_empty());
        is_metrics.trades[0].net_pnl += 0.25;
        assert!(matches!(
            bad_in_sample_trade.validate().unwrap_err(),
            ResearchError::ReportIntegrityViolation(_)
        ));
    }

    #[test]
    fn profit_factor_infinity_json_round_trip_preserves_value_and_rejects_null_tampering() {
        let start_ms = 1_704_067_200_000_u64;
        let step_ms = 60_000_u64;
        let mut bars = Vec::with_capacity(100);
        for i in 0..100 {
            let open = 100.0 + (i as f64) * 0.5;
            let close = open + 0.45;
            bars.push(ResearchBar::new(
                UnixMs::from_millis(start_ms + (i as u64) * step_ms),
                open,
                close + 0.1,
                open - 0.1,
                close,
                10.0,
            ));
        }
        let dataset =
            ResearchDataset::new(test_instrument(), Timeframe::M1, bars).expect("valid dataset");
        let mut cfg = base_config(
            Some(91),
            vec![StrategyParams::MomentumBreakout {
                lookback: 2,
                threshold_bps: 10.0,
                hold_bars: 3,
            }],
        );
        cfg.costs = CostModel::zero();

        let report = run_research(&dataset, &cfg).expect("all-winning run succeeds");
        let holdout = &report.candidates[0].holdout_metrics;
        assert!(holdout.trade_count >= 1);
        assert_eq!(holdout.losing_trades, 0);
        assert_eq!(holdout.profit_factor, Some(f64::INFINITY));

        let json = report.to_json_pretty().expect("serialize with INFINITY");
        assert!(json.contains("\"Infinity\""));
        let round_tripped =
            ResearchReport::from_json_verified(&json).expect("round-trip preserves INFINITY");
        assert_eq!(
            round_tripped.candidates[0].holdout_metrics.profit_factor,
            Some(f64::INFINITY)
        );

        let nulled_json = json.replace("\"Infinity\"", "null");
        assert!(
            ResearchReport::from_json_verified(&nulled_json).is_err(),
            "silently nulled profit_factor must be rejected"
        );
    }

    #[test]
    fn m45_research_repeated_seeded_runs_produce_byte_identical_full_ledgers() {
        let dataset = synthetic_trending_dataset(180);
        let grid = vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 4,
            },
            StrategyParams::MomentumBreakout {
                lookback: 4,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
            StrategyParams::MeanReversionZScore {
                lookback: 6,
                entry_z: 1.2,
                hold_bars: 3,
            },
        ];
        let cfg = base_config(Some(4242), grid);

        let run_a = run_research_with_ledger(&dataset, &cfg).expect("seeded run A");
        let run_b = run_research_with_ledger(&dataset, &cfg).expect("seeded run B");

        assert!(!run_a.ledger.entries.is_empty());
        assert_eq!(run_a.report, run_b.report);
        assert_eq!(run_a.ledger, run_b.ledger);
        assert_eq!(run_a.ledger.ledger_checksum, run_b.ledger.ledger_checksum);
        assert_eq!(
            run_a.ledger.to_canonical_bytes().expect("ledger A bytes"),
            run_b.ledger.to_canonical_bytes().expect("ledger B bytes")
        );

        // Negative: different seed alters baseline trial draws in the full ledger even though
        // strategy totals and bar count are identical.
        let cfg_diff_seed = base_config(Some(9999), cfg.candidate_grid.clone());
        let run_c = run_research_with_ledger(&dataset, &cfg_diff_seed).expect("seeded run C");
        assert_eq!(
            run_a.report.candidates[0].holdout_metrics.total_net_pnl,
            run_c.report.candidates[0].holdout_metrics.total_net_pnl
        );
        assert_ne!(
            run_a.ledger.to_canonical_bytes().expect("ledger A"),
            run_c.ledger.to_canonical_bytes().expect("ledger C")
        );
    }

    #[test]
    fn m45_research_future_data_alteration_leaves_prior_in_sample_events_unchanged() {
        let base_dataset = synthetic_trending_dataset(180);
        let grid = vec![
            StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 4,
            },
            StrategyParams::MomentumBreakout {
                lookback: 4,
                threshold_bps: 30.0,
                hold_bars: 4,
            },
        ];
        let cfg = base_config(Some(777), grid);
        let base_out = run_research_with_ledger(&base_dataset, &cfg).expect("base run");

        // Radically alter all bars strictly after the in-sample window (purge + holdout).
        let in_sample_end = base_out.report.in_sample_window.end;
        let mut altered_bars = base_dataset.bars.clone();
        for bar in &mut altered_bars {
            if bar.time > in_sample_end {
                let open = 500.0;
                let close = 650.0;
                *bar = ResearchBar::new(bar.time, open, close + 20.0, open - 10.0, close, 999.0);
            }
        }
        let altered_dataset = ResearchDataset::new(
            base_dataset.instrument,
            base_dataset.timeframe,
            altered_bars,
        )
        .expect("altered dataset");
        let altered_out = run_research_with_ledger(&altered_dataset, &cfg).expect("altered run");

        assert_eq!(
            base_out.report.in_sample_window,
            altered_out.report.in_sample_window
        );
        for (cand_base, cand_alt) in base_out
            .report
            .candidates
            .iter()
            .zip(altered_out.report.candidates.iter())
        {
            assert_eq!(cand_base.in_sample_metrics, cand_alt.in_sample_metrics);
        }

        let in_sample_entries_base: Vec<&ResearchLedgerEntryKind> = base_out
            .ledger
            .entries
            .iter()
            .map(|e| &e.kind)
            .filter(|k| {
                matches!(
                    k,
                    ResearchLedgerEntryKind::StrategyTrade {
                        scope: MetricScope::InSampleOnly,
                        ..
                    }
                )
            })
            .collect();
        let in_sample_entries_alt: Vec<&ResearchLedgerEntryKind> = altered_out
            .ledger
            .entries
            .iter()
            .map(|e| &e.kind)
            .filter(|k| {
                matches!(
                    k,
                    ResearchLedgerEntryKind::StrategyTrade {
                        scope: MetricScope::InSampleOnly,
                        ..
                    }
                )
            })
            .collect();
        assert!(!in_sample_entries_base.is_empty());
        assert_eq!(in_sample_entries_base, in_sample_entries_alt);
        assert_ne!(
            base_out.report.dataset_hash,
            altered_out.report.dataset_hash
        );
    }

    #[test]
    fn m45_research_large_run_cancels_promptly() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let dataset = synthetic_trending_dataset(2_000);
        let mut cfg = base_config(
            Some(1234),
            vec![
                StrategyParams::MovingAverageCrossover {
                    fast_period: 2,
                    slow_period: 6,
                    hold_bars: 4,
                },
                StrategyParams::MomentumBreakout {
                    lookback: 5,
                    threshold_bps: 20.0,
                    hold_bars: 4,
                },
                StrategyParams::MeanReversionZScore {
                    lookback: 10,
                    entry_z: 1.0,
                    hold_bars: 4,
                },
            ],
        );
        cfg.random_baseline_trials = 2_000;

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let cancel_clone = Arc::clone(&cancel_flag);
        let checks_clone = Arc::clone(&checks);

        let started = std::time::Instant::now();
        let err = run_research_interruptible(&dataset, &cfg, move || {
            let count = checks_clone.fetch_add(1, Ordering::Relaxed);
            if count >= 4 {
                cancel_clone.store(true, Ordering::Release);
            }
            cancel_clone.load(Ordering::Acquire)
        })
        .expect_err("large run must abort cleanly when cancelled");

        assert_eq!(err, ResearchError::Cancelled);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "cancelled large run took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn m45_research_negative_truncated_dataset_rejected() {
        let full = synthetic_trending_dataset(100);
        let cfg = base_config(
            Some(5),
            vec![StrategyParams::MovingAverageCrossover {
                fast_period: 2,
                slow_period: 5,
                hold_bars: 3,
            }],
        );

        let truncated_empty = ResearchDataset::new(full.instrument, full.timeframe, Vec::new());
        assert!(matches!(
            truncated_empty,
            Err(ResearchError::InvalidDataset(_))
        ));

        let truncated_short =
            ResearchDataset::new(full.instrument, full.timeframe, full.bars[..10].to_vec())
                .expect("10 bars valid dataset");
        let err = run_research(&truncated_short, &cfg)
            .expect_err("truncated dataset shorter than holdout+purge must fail");
        assert!(matches!(err, ResearchError::InvalidHoldoutConfig(_)));
    }
}
