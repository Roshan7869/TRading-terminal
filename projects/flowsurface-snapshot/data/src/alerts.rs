//! Market-metric alert rules.
//!
//! A rule is a conjunction of 1..=4 conditions over live market metrics (price,
//! bar delta, funding, open interest, ...). Semantics:
//!
//! - A rule fires when its conjunction changes from false to true.
//! - The first full evaluation after add, enable, unmute or restore only sets the
//!   baseline. A conjunction that already holds at that point does not fire.
//! - `Above`/`Below` are level conditions on the latest value (strict comparisons).
//! - `CrossesAbove`/`CrossesBelow` latch. A cross is `previous <= threshold < latest`
//!   (mirror for below). The latch is released when the value returns to the
//!   threshold from the crossed side. Latches update on every observation, so a cross
//!   between two evaluations is not lost, and a cross that spans a stale gap counts.
//! - Data older than its max age is stale. Non-bar metrics: 180 s. Relative volume
//!   (1h bars, observed at the close of its last closed bar): 2 h. Bar metrics:
//!   timeframe + 60 s. Timestamps up to 5 s in the future are fresh. Stale rules keep
//!   their last state and never fire.
//! - Cooldown is measured from the previous fire of the same rule. A fire inside the
//!   cooldown is counted and dropped, and it still updates the rule's state.

use exchange::{Ticker, Timeframe, UnixMs};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};
use std::fmt::{Display, Formatter};

/// Version written by [`MetricAlertEngine::to_store`].
pub const METRIC_ALERT_STORE_VERSION: u32 = 1;
/// Hard bound on configured metric alert rules.
pub const MAX_METRIC_ALERT_RULES: usize = 128;
/// Maximum number of conditions in one rule.
pub const MAX_METRIC_ALERT_CONDITIONS: usize = 4;
/// Hard bound on retained metric alert history entries (oldest are evicted first).
pub const MAX_METRIC_ALERT_HISTORY: usize = 256;
/// Largest accepted cooldown (7 days).
pub const MAX_METRIC_ALERT_COOLDOWN_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

const NON_BAR_MAX_AGE_MS: u64 = 180_000;
const BAR_MAX_AGE_GRACE_MS: u64 = 60_000;
/// Relative volume is computed from 1h bars and observed at their close time.
const RELATIVE_VOLUME_MAX_AGE_MS: u64 = 7_200_000;
/// Binance publishes open interest as 5-minute points with a delay, so the
/// latest point can lag by several minutes.
const OPEN_INTEREST_MAX_AGE_MS: u64 = 900_000;
/// Maximum live-clock skew accepted for incoming observation timestamps.
/// Unlike historical `as_of` queries in `market_scan`, live alert evaluation
/// tolerates small forward drift between venue and local clocks.
const FUTURE_TOLERANCE_MS: u64 = 5_000;

/// Market metric a condition can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlertMetric {
    Price,
    BarVolume,
    BarDelta,
    BarDeltaPercent,
    RelativeVolume,
    OpenInterestChange1h,
    FundingRate8h,
    Premium,
    SpreadBps,
    BookImbalance,
    LiquidationUsd1h,
    BuyAbsorption,
    SellAbsorption,
}

impl AlertMetric {
    pub const ALL: [Self; 13] = [
        Self::Price,
        Self::BarVolume,
        Self::BarDelta,
        Self::BarDeltaPercent,
        Self::RelativeVolume,
        Self::OpenInterestChange1h,
        Self::FundingRate8h,
        Self::Premium,
        Self::SpreadBps,
        Self::BookImbalance,
        Self::LiquidationUsd1h,
        Self::BuyAbsorption,
        Self::SellAbsorption,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Price => "Price",
            Self::BarVolume => "Volume",
            Self::BarDelta => "Delta",
            Self::BarDeltaPercent => "Delta %",
            Self::RelativeVolume => "Rel volume",
            Self::OpenInterestChange1h => "OI change 1h",
            Self::FundingRate8h => "Funding 8h",
            Self::Premium => "Premium",
            Self::SpreadBps => "Spread",
            Self::BookImbalance => "Book imbalance",
            Self::LiquidationUsd1h => "Liquidations 1h",
            Self::BuyAbsorption => "Buy absorption",
            Self::SellAbsorption => "Sell absorption",
        }
    }

    /// Display unit hint. Empty for unitless metrics.
    pub const fn unit_hint(self) -> &'static str {
        match self {
            Self::Price
            | Self::BarVolume
            | Self::BarDelta
            | Self::BookImbalance
            | Self::BuyAbsorption
            | Self::SellAbsorption => "",
            Self::BarDeltaPercent
            | Self::OpenInterestChange1h
            | Self::FundingRate8h
            | Self::Premium => "%",
            Self::RelativeVolume => "x",
            Self::SpreadBps => "bps",
            Self::LiquidationUsd1h => "USD",
        }
    }

    /// Bar metrics are computed per timeframe and need a rule timeframe.
    pub const fn is_bar_metric(self) -> bool {
        matches!(
            self,
            Self::BarVolume
                | Self::BarDelta
                | Self::BarDeltaPercent
                | Self::BuyAbsorption
                | Self::SellAbsorption
        )
    }

    fn max_age_ms(self, timeframe: Option<Timeframe>) -> u64 {
        match (self, self.is_bar_metric(), timeframe) {
            (Self::RelativeVolume, _, _) => RELATIVE_VOLUME_MAX_AGE_MS,
            (Self::OpenInterestChange1h, _, _) => OPEN_INTEREST_MAX_AGE_MS,
            (_, true, Some(tf)) => tf.to_milliseconds().saturating_add(BAR_MAX_AGE_GRACE_MS),
            _ => NON_BAR_MAX_AGE_MS,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlertOp {
    Above,
    Below,
    CrossesAbove,
    CrossesBelow,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlertCondition {
    pub metric: AlertMetric,
    pub op: AlertOp,
    pub threshold: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricAlertRule {
    pub id: u64,
    pub ticker: Ticker,
    pub timeframe: Option<Timeframe>,
    /// All conditions must hold. Length is 1..=4.
    pub conditions: Vec<AlertCondition>,
    pub cooldown_ms: u64,
    pub enabled: bool,
    pub muted: bool,
}

/// A single metric sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Observation {
    pub value: f64,
    pub time: UnixMs,
}

/// A delivered (or muted and recorded) fire of a rule.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricAlertEntry {
    pub id: u64,
    pub rule_id: u64,
    pub ticker: Ticker,
    pub timeframe: Option<Timeframe>,
    /// Newest observation time among the rule's metrics.
    pub time: UnixMs,
    pub recorded_at: UnixMs,
    pub summary: String,
    /// Latest value per distinct condition metric, in condition order.
    pub values: Vec<(AlertMetric, f64)>,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleStatus {
    Disabled,
    Muted,
    WaitingForData(AlertMetric),
    Stale(AlertMetric),
    Armed,
    Triggered,
    CoolingDown,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MetricAlertRuleError {
    InvalidConditionCount(usize),
    NonFiniteThreshold,
    TimeframeRequired(AlertMetric),
    CooldownTooLong { cooldown_ms: u64 },
    TooManyRules,
    DuplicateRule,
}

impl Display for MetricAlertRuleError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidConditionCount(count) => {
                write!(f, "rule needs 1 to 4 conditions, got {count}")
            }
            Self::NonFiniteThreshold => f.write_str("threshold must be finite"),
            Self::TimeframeRequired(metric) => {
                write!(f, "{} needs a timeframe", metric.label())
            }
            Self::CooldownTooLong { cooldown_ms } => {
                write!(f, "cooldown {cooldown_ms} ms exceeds the 7 day limit")
            }
            Self::TooManyRules => f.write_str("maximum metric alert rule limit reached"),
            Self::DuplicateRule => f.write_str("identical metric alert rule already exists"),
        }
    }
}

impl std::error::Error for MetricAlertRuleError {}

#[derive(Debug, Clone, PartialEq)]
pub enum MetricAlertStoreError {
    UnsupportedVersion(u32),
}

impl Display for MetricAlertStoreError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported metric alert store version {version}")
            }
        }
    }
}

impl std::error::Error for MetricAlertStoreError {}

/// Versioned, persistable form of the engine. Observations and runtime state
/// (latches, cooldown, baseline) are intentionally not persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricAlertStore {
    pub version: u32,
    pub rules: Vec<MetricAlertRule>,
    pub next_rule_id: u64,
    pub next_entry_id: u64,
    /// Newest first.
    pub history: Vec<MetricAlertEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SeriesKey {
    ticker: Ticker,
    metric: AlertMetric,
    timeframe: Option<Timeframe>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Series {
    previous: Option<f64>,
    latest: f64,
    latest_time: UnixMs,
}

#[derive(Debug, Clone)]
struct RuleRuntime {
    /// `None` until the first full evaluation (baseline).
    state: Option<bool>,
    latches: Vec<bool>,
    last_fire: Option<u64>,
    stale: bool,
}

impl RuleRuntime {
    fn new(condition_count: usize) -> Self {
        Self {
            state: None,
            latches: vec![false; condition_count],
            last_fire: None,
            stale: false,
        }
    }
}

enum DataState {
    Ready,
    Waiting(AlertMetric),
    Stale(AlertMetric),
}

#[derive(Debug)]
pub struct MetricAlertEngine {
    rules: Vec<MetricAlertRule>,
    runtime: Vec<RuleRuntime>,
    next_rule_id: u64,
    next_entry_id: u64,
    history: VecDeque<MetricAlertEntry>,
    series: FxHashMap<SeriesKey, Series>,
    dirty: bool,
    last_eval: Option<u64>,
    next_flip: Option<u64>,
    history_evicted: u64,
    suppressed_cooldown: u64,
    suppressed_stale: u64,
    suppressed_muted: u64,
}

impl Default for MetricAlertEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricAlertEngine {
    pub fn new() -> Self {
        Self {
            rules: Vec::new(),
            runtime: Vec::new(),
            next_rule_id: 1,
            next_entry_id: 1,
            history: VecDeque::new(),
            series: FxHashMap::default(),
            dirty: false,
            last_eval: None,
            next_flip: None,
            history_evicted: 0,
            suppressed_cooldown: 0,
            suppressed_stale: 0,
            suppressed_muted: 0,
        }
    }

    pub fn rules(&self) -> &[MetricAlertRule] {
        &self.rules
    }

    /// Newest entry first.
    pub fn history(&self) -> &VecDeque<MetricAlertEntry> {
        &self.history
    }

    pub fn history_evicted_count(&self) -> u64 {
        self.history_evicted
    }

    /// Fires dropped because they fell inside the rule's cooldown.
    pub fn suppressed_cooldown_count(&self) -> u64 {
        self.suppressed_cooldown
    }

    /// Stale episodes that blocked a rule (counted once per episode, not per evaluation).
    pub fn suppressed_stale_count(&self) -> u64 {
        self.suppressed_stale
    }

    /// Fires of muted rules (recorded in history, not returned).
    pub fn suppressed_muted_count(&self) -> u64 {
        self.suppressed_muted
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    pub fn add_rule(
        &mut self,
        ticker: Ticker,
        timeframe: Option<Timeframe>,
        conditions: Vec<AlertCondition>,
        cooldown_ms: u64,
    ) -> Result<u64, MetricAlertRuleError> {
        validate_rule_fields(timeframe, &conditions, cooldown_ms)?;
        if self.rules.len() >= MAX_METRIC_ALERT_RULES {
            return Err(MetricAlertRuleError::TooManyRules);
        }
        let duplicate = self.rules.iter().any(|rule| {
            rule.ticker == ticker
                && rule.timeframe == timeframe
                && rule.cooldown_ms == cooldown_ms
                && rule.conditions == conditions
        });
        if duplicate {
            return Err(MetricAlertRuleError::DuplicateRule);
        }
        let id = self.next_rule_id;
        self.next_rule_id = self.next_rule_id.saturating_add(1);
        self.runtime.push(RuleRuntime::new(conditions.len()));
        self.rules.push(MetricAlertRule {
            id,
            ticker,
            timeframe,
            conditions,
            cooldown_ms,
            enabled: true,
            muted: false,
        });
        self.dirty = true;
        Ok(id)
    }

    /// Removes a rule and drops observations no remaining rule needs.
    pub fn remove_rule(&mut self, rule_id: u64) -> bool {
        let Some(index) = self.index_of(rule_id) else {
            return false;
        };
        self.rules.remove(index);
        self.runtime.remove(index);
        let rules = &self.rules;
        self.series
            .retain(|key, _| rules.iter().any(|rule| rule_references(rule, key)));
        true
    }

    /// Returns `false` when no rule has this id. Enabling a disabled rule
    /// re-establishes its baseline.
    pub fn set_enabled(&mut self, rule_id: u64, enabled: bool) -> bool {
        let Some(index) = self.index_of(rule_id) else {
            return false;
        };
        let changed = self.rules[index].enabled != enabled;
        self.rules[index].enabled = enabled;
        if enabled && changed {
            self.reset_baseline(index);
        }
        true
    }

    /// Returns `false` when no rule has this id. Unmuting re-establishes the baseline.
    pub fn set_muted(&mut self, rule_id: u64, muted: bool) -> bool {
        let Some(index) = self.index_of(rule_id) else {
            return false;
        };
        let changed = self.rules[index].muted != muted;
        self.rules[index].muted = muted;
        if !muted && changed {
            self.reset_baseline(index);
        }
        true
    }

    /// Records a sample. Returns `false` if the sample was ignored: non-finite value,
    /// bar metric without a timeframe, no rule uses it, or it is older than the stored
    /// sample. An equal timestamp replaces the latest value without moving the previous one.
    pub fn observe(
        &mut self,
        ticker: Ticker,
        timeframe: Option<Timeframe>,
        metric: AlertMetric,
        observation: Observation,
    ) -> bool {
        if !observation.value.is_finite() {
            return false;
        }
        if metric.is_bar_metric() && timeframe.is_none() {
            return false;
        }
        let key = SeriesKey {
            ticker,
            metric,
            timeframe: if metric.is_bar_metric() {
                timeframe
            } else {
                None
            },
        };
        if !self.rules.iter().any(|rule| rule_references(rule, &key)) {
            return false;
        }
        let value = observation.value;
        match self.series.get_mut(&key) {
            Some(series) => {
                if observation.time < series.latest_time {
                    return false;
                }
                if observation.time == series.latest_time {
                    if series.latest == value {
                        return false;
                    }
                    series.latest = value;
                } else {
                    series.previous = Some(series.latest);
                    series.latest = value;
                    series.latest_time = observation.time;
                }
            }
            None => {
                self.series.insert(
                    key,
                    Series {
                        previous: None,
                        latest: value,
                        latest_time: observation.time,
                    },
                );
            }
        }
        let Some(current) = self.series.get(&key).copied() else {
            return false;
        };
        for (rule, runtime) in self.rules.iter().zip(self.runtime.iter_mut()) {
            for (index, condition) in rule.conditions.iter().enumerate() {
                if key_for(rule, condition) == key {
                    runtime.latches[index] = next_latch(condition, runtime.latches[index], current);
                }
            }
        }
        self.dirty = true;
        true
    }

    /// Evaluates all enabled rules at `now` and returns the non-muted fires, in rule order.
    ///
    /// Cheap when nothing changed: the full pass runs only after an accepted observation,
    /// a rule change, or a scheduled freshness flip. Muted fires are recorded in history
    /// and counted, but not returned.
    pub fn evaluate(&mut self, now: UnixMs) -> Vec<MetricAlertEntry> {
        let now_ms = now.as_u64();
        if !self.dirty
            && self.last_eval.is_some_and(|last| now_ms >= last)
            && self.next_flip.is_none_or(|flip| now_ms < flip)
        {
            return Vec::new();
        }
        self.dirty = false;
        self.last_eval = Some(now_ms);

        let mut fired = Vec::new();
        let mut next_flip: Option<u64> = None;
        let count = self.rules.len();
        for index in 0..count {
            if !self.rules[index].enabled {
                continue;
            }
            if let Some(flip) = self.earliest_flip(&self.rules[index], now_ms) {
                next_flip = Some(next_flip.map_or(flip, |current| current.min(flip)));
            }
            match self.data_state(&self.rules[index], now_ms) {
                DataState::Waiting(_) => {}
                DataState::Stale(_) => {
                    if !self.runtime[index].stale {
                        self.runtime[index].stale = true;
                        self.suppressed_stale = self.suppressed_stale.saturating_add(1);
                    }
                }
                DataState::Ready => {
                    self.runtime[index].stale = false;
                    let holds = self.conjunction_holds(index);
                    let previous = self.runtime[index].state.replace(holds);
                    // Baseline (None) and already-true (Some(true)) never fire.
                    if holds && previous == Some(false) {
                        fired.extend(self.fire(index, now));
                    }
                }
            }
        }
        self.next_flip = next_flip;
        fired
    }

    /// Status of a rule at `now`, or `None` for an unknown id.
    pub fn status(&self, rule_id: u64, now: UnixMs) -> Option<RuleStatus> {
        let index = self.index_of(rule_id)?;
        let rule = &self.rules[index];
        if !rule.enabled {
            return Some(RuleStatus::Disabled);
        }
        if rule.muted {
            return Some(RuleStatus::Muted);
        }
        Some(match self.data_state(rule, now.as_u64()) {
            DataState::Waiting(metric) => RuleStatus::WaitingForData(metric),
            DataState::Stale(metric) => RuleStatus::Stale(metric),
            DataState::Ready => {
                let runtime = &self.runtime[index];
                if runtime
                    .last_fire
                    .is_some_and(|last| now.as_u64().saturating_sub(last) < rule.cooldown_ms)
                {
                    RuleStatus::CoolingDown
                } else if runtime.state == Some(true) {
                    RuleStatus::Triggered
                } else {
                    RuleStatus::Armed
                }
            }
        })
    }

    /// Tickers with at least one enabled rule.
    pub fn needed_tickers(&self) -> BTreeSet<Ticker> {
        self.rules
            .iter()
            .filter(|rule| rule.enabled)
            .map(|rule| rule.ticker)
            .collect()
    }

    /// True when an enabled rule on `ticker` uses a bar metric on `timeframe`.
    pub fn needs_timeframe(&self, ticker: Ticker, timeframe: Timeframe) -> bool {
        self.rules.iter().any(|rule| {
            rule.enabled
                && rule.ticker == ticker
                && rule.timeframe == Some(timeframe)
                && rule.conditions.iter().any(|c| c.metric.is_bar_metric())
        })
    }

    pub fn to_store(&self) -> MetricAlertStore {
        MetricAlertStore {
            version: METRIC_ALERT_STORE_VERSION,
            rules: self.rules.clone(),
            next_rule_id: self.next_rule_id,
            next_entry_id: self.next_entry_id,
            history: self.history.iter().cloned().collect(),
        }
    }

    /// Rebuilds an engine from a store. Returns the engine and the number of rules dropped
    /// because they were invalid, duplicated, had id 0, or exceeded the rule limit.
    /// Restored rules start at baseline and never fire on the first evaluation. History is
    /// truncated to the bound and entries with non-finite values are dropped.
    pub fn from_store(store: MetricAlertStore) -> Result<(Self, usize), MetricAlertStoreError> {
        if store.version != METRIC_ALERT_STORE_VERSION {
            return Err(MetricAlertStoreError::UnsupportedVersion(store.version));
        }
        let mut engine = Self::new();
        let mut dropped = 0;
        for rule in store.rules {
            let valid = rule.id != 0
                && engine.rules.len() < MAX_METRIC_ALERT_RULES
                && validate_rule_fields(rule.timeframe, &rule.conditions, rule.cooldown_ms).is_ok()
                && !engine.rules.iter().any(|kept| {
                    kept.id == rule.id
                        || (kept.ticker == rule.ticker
                            && kept.timeframe == rule.timeframe
                            && kept.cooldown_ms == rule.cooldown_ms
                            && kept.conditions == rule.conditions)
                });
            if valid {
                engine.runtime.push(RuleRuntime::new(rule.conditions.len()));
                engine.rules.push(rule);
            } else {
                dropped += 1;
            }
        }
        let max_rule_id = engine.rules.iter().map(|rule| rule.id).max().unwrap_or(0);
        engine.next_rule_id = store.next_rule_id.max(max_rule_id.saturating_add(1)).max(1);

        let history: Vec<MetricAlertEntry> = store
            .history
            .into_iter()
            .filter(|entry| entry.values.iter().all(|(_, value)| value.is_finite()))
            .take(MAX_METRIC_ALERT_HISTORY)
            .collect();
        let max_entry_id = history.iter().map(|entry| entry.id).max().unwrap_or(0);
        engine.next_entry_id = store
            .next_entry_id
            .max(max_entry_id.saturating_add(1))
            .max(1);
        engine.history = VecDeque::from(history);
        engine.dirty = true;
        Ok((engine, dropped))
    }

    fn index_of(&self, rule_id: u64) -> Option<usize> {
        self.rules.iter().position(|rule| rule.id == rule_id)
    }

    fn reset_baseline(&mut self, index: usize) {
        self.runtime[index].state = None;
        self.dirty = true;
    }

    fn data_state(&self, rule: &MetricAlertRule, now_ms: u64) -> DataState {
        let mut stale = None;
        for condition in &rule.conditions {
            let key = key_for(rule, condition);
            match self.series.get(&key) {
                None => return DataState::Waiting(condition.metric),
                Some(series) => {
                    let max_age = condition.metric.max_age_ms(key.timeframe);
                    if stale.is_none() && !is_fresh(series.latest_time, now_ms, max_age) {
                        stale = Some(condition.metric);
                    }
                }
            }
        }
        stale.map_or(DataState::Ready, DataState::Stale)
    }

    fn earliest_flip(&self, rule: &MetricAlertRule, now_ms: u64) -> Option<u64> {
        rule.conditions
            .iter()
            .filter_map(|condition| {
                let key = key_for(rule, condition);
                let series = self.series.get(&key)?;
                next_freshness_change(
                    series.latest_time.as_u64(),
                    now_ms,
                    condition.metric.max_age_ms(key.timeframe),
                )
            })
            .min()
    }

    /// Requires all of the rule's data to be present; callers check that first.
    fn conjunction_holds(&self, index: usize) -> bool {
        let rule = &self.rules[index];
        rule.conditions
            .iter()
            .enumerate()
            .all(|(position, condition)| {
                self.series
                    .get(&key_for(rule, condition))
                    .is_some_and(|series| {
                        condition_holds(condition, self.runtime[index].latches[position], *series)
                    })
            })
    }

    fn fire(&mut self, index: usize, now: UnixMs) -> Option<MetricAlertEntry> {
        let now_ms = now.as_u64();
        let rule = &self.rules[index];
        let cooling = self.runtime[index]
            .last_fire
            .is_some_and(|last| now_ms.saturating_sub(last) < rule.cooldown_ms);
        if cooling {
            self.suppressed_cooldown = self.suppressed_cooldown.saturating_add(1);
            return None;
        }
        let id = self.next_entry_id;
        self.next_entry_id = id.saturating_add(1);
        let entry = self.build_entry(index, now, id);
        self.runtime[index].last_fire = Some(now_ms);
        let muted = entry.muted;
        self.push_history(entry.clone());
        if muted {
            self.suppressed_muted = self.suppressed_muted.saturating_add(1);
            None
        } else {
            Some(entry)
        }
    }

    fn build_entry(&self, index: usize, now: UnixMs, id: u64) -> MetricAlertEntry {
        let rule = &self.rules[index];
        let mut values: Vec<(AlertMetric, f64)> = Vec::new();
        let mut newest = UnixMs::ZERO;
        for condition in &rule.conditions {
            if let Some(series) = self.series.get(&key_for(rule, condition)) {
                newest = newest.max(series.latest_time);
                if !values.iter().any(|(metric, _)| *metric == condition.metric) {
                    values.push((condition.metric, series.latest));
                }
            }
        }
        MetricAlertEntry {
            id,
            rule_id: rule.id,
            ticker: rule.ticker,
            timeframe: rule.timeframe,
            time: newest,
            recorded_at: now,
            summary: build_summary(rule, &values),
            values,
            muted: rule.muted,
        }
    }

    fn push_history(&mut self, entry: MetricAlertEntry) {
        while self.history.len() >= MAX_METRIC_ALERT_HISTORY {
            self.history.pop_back();
            self.history_evicted = self.history_evicted.saturating_add(1);
        }
        self.history.push_front(entry);
    }
}

fn validate_rule_fields(
    timeframe: Option<Timeframe>,
    conditions: &[AlertCondition],
    cooldown_ms: u64,
) -> Result<(), MetricAlertRuleError> {
    if conditions.is_empty() || conditions.len() > MAX_METRIC_ALERT_CONDITIONS {
        return Err(MetricAlertRuleError::InvalidConditionCount(
            conditions.len(),
        ));
    }
    for condition in conditions {
        if !condition.threshold.is_finite() {
            return Err(MetricAlertRuleError::NonFiniteThreshold);
        }
        if condition.metric.is_bar_metric() && timeframe.is_none() {
            return Err(MetricAlertRuleError::TimeframeRequired(condition.metric));
        }
    }
    if cooldown_ms > MAX_METRIC_ALERT_COOLDOWN_MS {
        return Err(MetricAlertRuleError::CooldownTooLong { cooldown_ms });
    }
    Ok(())
}

/// Series key for one condition of a rule. Non-bar metrics ignore the timeframe.
fn key_for(rule: &MetricAlertRule, condition: &AlertCondition) -> SeriesKey {
    SeriesKey {
        ticker: rule.ticker,
        metric: condition.metric,
        timeframe: if condition.metric.is_bar_metric() {
            rule.timeframe
        } else {
            None
        },
    }
}

fn rule_references(rule: &MetricAlertRule, key: &SeriesKey) -> bool {
    rule.conditions
        .iter()
        .any(|condition| key_for(rule, condition) == *key)
}

/// Freshness for live evaluation: not more than `FUTURE_TOLERANCE_MS` in the
/// future and not older than `max_age_ms`.
fn is_fresh(time: UnixMs, now_ms: u64, max_age_ms: u64) -> bool {
    let time_ms = time.as_u64();
    match time_ms.checked_sub(now_ms) {
        Some(ahead) => ahead <= FUTURE_TOLERANCE_MS,
        None => now_ms - time_ms <= max_age_ms,
    }
}

/// The next time after `now_ms` at which freshness of a sample with `time_ms` changes.
/// `None` when the sample is already stale by age and only a new sample can fix that.
fn next_freshness_change(time_ms: u64, now_ms: u64, max_age_ms: u64) -> Option<u64> {
    if time_ms
        .checked_sub(now_ms)
        .is_some_and(|ahead| ahead > FUTURE_TOLERANCE_MS)
    {
        return Some(time_ms.saturating_sub(FUTURE_TOLERANCE_MS));
    }
    let last_fresh = time_ms.saturating_add(max_age_ms);
    (now_ms <= last_fresh).then(|| last_fresh.saturating_add(1))
}

/// Cross latch update for one observation. Levels never latch.
fn next_latch(condition: &AlertCondition, latched: bool, series: Series) -> bool {
    let threshold = condition.threshold;
    match condition.op {
        AlertOp::CrossesAbove => {
            if series.previous.is_some_and(|prev| prev <= threshold) && series.latest > threshold {
                true
            } else if series.latest <= threshold {
                false
            } else {
                latched
            }
        }
        AlertOp::CrossesBelow => {
            if series.previous.is_some_and(|prev| prev >= threshold) && series.latest < threshold {
                true
            } else if series.latest >= threshold {
                false
            } else {
                latched
            }
        }
        AlertOp::Above | AlertOp::Below => false,
    }
}

fn condition_holds(condition: &AlertCondition, latched: bool, series: Series) -> bool {
    match condition.op {
        AlertOp::Above => series.latest > condition.threshold,
        AlertOp::Below => series.latest < condition.threshold,
        AlertOp::CrossesAbove | AlertOp::CrossesBelow => latched,
    }
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        return format!("{}", value as i64);
    }
    let text = format!("{value:.4}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn format_value(metric: AlertMetric, value: f64) -> String {
    let number = format_number(value);
    match metric.unit_hint() {
        "" => number,
        unit @ ("%" | "x") => format!("{number}{unit}"),
        unit => format!("{number} {unit}"),
    }
}

fn op_text(op: AlertOp) -> &'static str {
    match op {
        AlertOp::Above => "above",
        AlertOp::Below => "below",
        AlertOp::CrossesAbove => "crosses above",
        AlertOp::CrossesBelow => "crosses below",
    }
}

fn build_summary(rule: &MetricAlertRule, values: &[(AlertMetric, f64)]) -> String {
    let symbol = rule.ticker.display_as_str();
    let head = match rule.timeframe {
        Some(timeframe) => format!("{symbol} {timeframe}"),
        None => symbol.to_string(),
    };
    let conditions = rule
        .conditions
        .iter()
        .map(|condition| {
            format!(
                "{} {} {}",
                condition.metric.label(),
                op_text(condition.op),
                format_value(condition.metric, condition.threshold)
            )
        })
        .collect::<Vec<_>>()
        .join(" and ");
    let now = match values {
        [(metric, value)] => format_value(*metric, *value),
        _ => values
            .iter()
            .map(|(metric, value)| format!("{} {}", metric.label(), format_value(*metric, *value)))
            .collect::<Vec<_>>()
            .join(", "),
    };
    format!("{head}: {conditions} (now {now})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::adapter::Exchange;

    fn btc() -> Ticker {
        Ticker::new("BTCUSDT", Exchange::BinanceLinear)
    }

    fn at(ms: u64) -> UnixMs {
        UnixMs::from_millis(ms)
    }

    fn sample(value: f64, time: u64) -> Observation {
        Observation {
            value,
            time: at(time),
        }
    }

    fn cond(metric: AlertMetric, op: AlertOp, threshold: f64) -> AlertCondition {
        AlertCondition {
            metric,
            op,
            threshold,
        }
    }

    fn price_rule(
        engine: &mut MetricAlertEngine,
        op: AlertOp,
        threshold: f64,
        cooldown: u64,
    ) -> u64 {
        engine
            .add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Price, op, threshold)],
                cooldown,
            )
            .unwrap()
    }

    fn price(engine: &mut MetricAlertEngine, value: f64, time: u64) {
        assert!(engine.observe(btc(), None, AlertMetric::Price, sample(value, time)));
    }

    #[test]
    fn metric_catalog_labels_units_and_bar_flags() {
        assert_eq!(AlertMetric::ALL.len(), 13);
        let labels: BTreeSet<&str> = AlertMetric::ALL.iter().map(|m| m.label()).collect();
        assert_eq!(labels.len(), 13);
        let bars: Vec<AlertMetric> = AlertMetric::ALL
            .iter()
            .copied()
            .filter(|m| m.is_bar_metric())
            .collect();
        assert_eq!(
            bars,
            vec![
                AlertMetric::BarVolume,
                AlertMetric::BarDelta,
                AlertMetric::BarDeltaPercent,
                AlertMetric::BuyAbsorption,
                AlertMetric::SellAbsorption,
            ]
        );
        assert_eq!(AlertMetric::FundingRate8h.unit_hint(), "%");
        assert_eq!(AlertMetric::SpreadBps.unit_hint(), "bps");
        assert_eq!(AlertMetric::Price.unit_hint(), "");
    }

    #[test]
    fn validation_rejects_invalid_rules() {
        let mut e = MetricAlertEngine::new();
        let one = vec![cond(AlertMetric::Price, AlertOp::Above, 1.0)];
        assert_eq!(
            e.add_rule(btc(), None, vec![], 0),
            Err(MetricAlertRuleError::InvalidConditionCount(0))
        );
        let five = vec![one[0].clone(); 5];
        assert_eq!(
            e.add_rule(btc(), None, five, 0),
            Err(MetricAlertRuleError::InvalidConditionCount(5))
        );
        let four = vec![one[0].clone(); 4];
        assert!(e.add_rule(btc(), None, four, 0).is_ok());
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let c = vec![cond(AlertMetric::Price, AlertOp::Above, bad)];
            assert_eq!(
                e.add_rule(btc(), None, c, 0),
                Err(MetricAlertRuleError::NonFiniteThreshold)
            );
        }
        let bar = vec![cond(AlertMetric::BarDelta, AlertOp::Above, 1.0)];
        assert_eq!(
            e.add_rule(btc(), None, bar.clone(), 0),
            Err(MetricAlertRuleError::TimeframeRequired(
                AlertMetric::BarDelta
            ))
        );
        assert!(e.add_rule(btc(), Some(Timeframe::M5), bar, 0).is_ok());
        assert!(e.add_rule(btc(), None, one.clone(), 0).is_ok());
        let max = MAX_METRIC_ALERT_COOLDOWN_MS;
        assert!(
            e.add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Premium, AlertOp::Below, 2.0)],
                max
            )
            .is_ok()
        );
        assert_eq!(
            e.add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Premium, AlertOp::Below, 3.0)],
                max + 1
            ),
            Err(MetricAlertRuleError::CooldownTooLong {
                cooldown_ms: max + 1
            })
        );
    }

    #[test]
    fn duplicates_are_rejected_and_rule_limit_holds() {
        let mut e = MetricAlertEngine::new();
        let c = vec![cond(AlertMetric::Price, AlertOp::Above, 100.0)];
        e.add_rule(btc(), None, c.clone(), 0).unwrap();
        assert_eq!(
            e.add_rule(btc(), None, c.clone(), 0),
            Err(MetricAlertRuleError::DuplicateRule)
        );
        // Different cooldown is not an exact duplicate.
        assert!(e.add_rule(btc(), None, c.clone(), 1_000).is_ok());
        // Different ticker is not a duplicate either.
        let eth = Ticker::new("ETHUSDT", Exchange::BinanceLinear);
        assert!(e.add_rule(eth, None, c, 0).is_ok());

        let mut full = MetricAlertEngine::new();
        for i in 0..MAX_METRIC_ALERT_RULES {
            full.add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Price, AlertOp::Above, i as f64)],
                0,
            )
            .unwrap();
        }
        assert_eq!(
            full.add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Price, AlertOp::Above, -1.0)],
                0
            ),
            Err(MetricAlertRuleError::TooManyRules)
        );
    }

    #[test]
    fn observe_ignores_invalid_untracked_and_older_samples() {
        let mut e = MetricAlertEngine::new();
        price_rule(&mut e, AlertOp::Above, 100.0, 0);
        assert!(!e.observe(btc(), None, AlertMetric::Price, sample(f64::NAN, 1_000)));
        // Bar metric without timeframe.
        assert!(!e.observe(btc(), None, AlertMetric::BarDelta, sample(1.0, 1_000)));
        // Bar metric with a timeframe no rule uses.
        assert!(!e.observe(
            btc(),
            Some(Timeframe::M1),
            AlertMetric::BarDelta,
            sample(1.0, 1_000)
        ));
        // Ticker without rules.
        let eth = Ticker::new("ETHUSDT", Exchange::BinanceLinear);
        assert!(!e.observe(eth, None, AlertMetric::Price, sample(1.0, 1_000)));
        // Metric no rule uses.
        assert!(!e.observe(btc(), None, AlertMetric::Premium, sample(1.0, 1_000)));

        price(&mut e, 150.0, 2_000);
        assert!(!e.observe(btc(), None, AlertMetric::Price, sample(50.0, 1_000)));
        // Equal time replaces latest value, keeps previous.
        assert!(e.observe(btc(), None, AlertMetric::Price, sample(160.0, 2_000)));
        let key = key_for(&e.rules[0], &e.rules[0].conditions[0]);
        let series = e.series.get(&key).copied().unwrap();
        assert_eq!(series.latest, 160.0);
        assert_eq!(series.previous, None);
        price(&mut e, 170.0, 3_000);
        let series = e.series.get(&key).copied().unwrap();
        assert_eq!(series.previous, Some(160.0));
        assert_eq!(series.latest, 170.0);
    }

    #[test]
    fn level_condition_fires_on_false_to_true_only() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 0);
        price(&mut e, 50.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty());
        price(&mut e, 150.0, 2_000);
        let fired = e.evaluate(at(2_000));
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].rule_id, id);
        price(&mut e, 160.0, 3_000);
        assert!(e.evaluate(at(3_000)).is_empty());
        price(&mut e, 90.0, 4_000);
        assert!(e.evaluate(at(4_000)).is_empty());
        price(&mut e, 120.0, 5_000);
        assert_eq!(e.evaluate(at(5_000)).len(), 1);
        assert_eq!(e.history().len(), 2);
        assert_eq!(e.status(id, at(5_000)), Some(RuleStatus::Triggered));

        // Strict comparison: equal to the threshold is not above.
        let mut strict = MetricAlertEngine::new();
        price_rule(&mut strict, AlertOp::Above, 100.0, 0);
        price(&mut strict, 50.0, 1_000);
        strict.evaluate(at(1_000));
        price(&mut strict, 100.0, 2_000);
        assert!(strict.evaluate(at(2_000)).is_empty());
    }

    #[test]
    fn baseline_never_fires_on_add_enable_unmute_or_restore() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 0);
        price(&mut e, 150.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty(), "baseline after add");
        price(&mut e, 160.0, 2_000);
        assert!(e.evaluate(at(2_000)).is_empty());
        price(&mut e, 90.0, 3_000);
        e.evaluate(at(3_000));
        price(&mut e, 150.0, 4_000);
        assert_eq!(e.evaluate(at(4_000)).len(), 1);

        // Disable, move while disabled, re-enable while still true: baseline, no fire.
        assert!(e.set_enabled(id, false));
        price(&mut e, 90.0, 5_000);
        assert!(e.evaluate(at(5_000)).is_empty());
        assert_eq!(e.status(id, at(5_000)), Some(RuleStatus::Disabled));
        assert!(e.set_enabled(id, true));
        price(&mut e, 200.0, 6_000);
        assert!(e.evaluate(at(6_000)).is_empty(), "enable baseline");

        // Muted fire, then unmute while true: baseline, no fire.
        price(&mut e, 90.0, 7_000);
        e.evaluate(at(7_000));
        assert!(e.set_muted(id, true));
        price(&mut e, 150.0, 8_000);
        assert!(e.evaluate(at(8_000)).is_empty());
        assert_eq!(e.suppressed_muted_count(), 1);
        assert!(e.set_muted(id, false));
        price(&mut e, 160.0, 9_000);
        assert!(e.evaluate(at(9_000)).is_empty(), "unmute baseline");

        // Restore from disk: baseline, never re-fires on a true conjunction.
        let (mut restored, dropped) = MetricAlertEngine::from_store(e.to_store()).unwrap();
        assert_eq!(dropped, 0);
        price(&mut restored, 170.0, 10_000);
        assert!(restored.evaluate(at(10_000)).is_empty(), "restore baseline");
        price(&mut restored, 50.0, 11_000);
        restored.evaluate(at(11_000));
        price(&mut restored, 150.0, 12_000);
        assert_eq!(restored.evaluate(at(12_000)).len(), 1);
    }

    #[test]
    fn crosses_latch_and_first_observation_never_counts() {
        let mut e = MetricAlertEngine::new();
        price_rule(&mut e, AlertOp::CrossesAbove, 500.0, 0);
        price(&mut e, 600.0, 1_000);
        assert!(
            e.evaluate(at(1_000)).is_empty(),
            "first observation is not a cross"
        );
        price(&mut e, 700.0, 2_000);
        assert!(
            e.evaluate(at(2_000)).is_empty(),
            "600 to 700 is not a cross"
        );
        price(&mut e, 400.0, 3_000);
        assert!(e.evaluate(at(3_000)).is_empty());
        price(&mut e, 600.0, 4_000);
        assert_eq!(e.evaluate(at(4_000)).len(), 1, "400 to 600 is a cross");
        price(&mut e, 550.0, 5_000);
        assert!(e.evaluate(at(5_000)).is_empty(), "latched, no refire");
        price(&mut e, 450.0, 6_000);
        assert!(e.evaluate(at(6_000)).is_empty(), "released below threshold");
        price(&mut e, 510.0, 7_000);
        assert_eq!(e.evaluate(at(7_000)).len(), 1, "crosses again");
    }

    #[test]
    fn crosses_below_mirrors_crosses_above() {
        let mut e = MetricAlertEngine::new();
        price_rule(&mut e, AlertOp::CrossesBelow, 500.0, 0);
        price(&mut e, 600.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty());
        price(&mut e, 400.0, 2_000);
        assert_eq!(e.evaluate(at(2_000)).len(), 1);
        price(&mut e, 450.0, 3_000);
        assert!(e.evaluate(at(3_000)).is_empty(), "latched");
        price(&mut e, 520.0, 4_000);
        assert!(
            e.evaluate(at(4_000)).is_empty(),
            "released at or above threshold"
        );
        price(&mut e, 480.0, 5_000);
        assert_eq!(e.evaluate(at(5_000)).len(), 1);

        // A first observation already below the threshold is not a cross.
        let mut first = MetricAlertEngine::new();
        price_rule(&mut first, AlertOp::CrossesBelow, 500.0, 0);
        price(&mut first, 400.0, 1_000);
        assert!(first.evaluate(at(1_000)).is_empty());
    }

    #[test]
    fn cross_latch_lets_conjunction_complete_later() {
        let mut e = MetricAlertEngine::new();
        let id = e
            .add_rule(
                btc(),
                None,
                vec![
                    cond(AlertMetric::Price, AlertOp::CrossesAbove, 500.0),
                    cond(AlertMetric::SpreadBps, AlertOp::Below, 10.0),
                ],
                0,
            )
            .unwrap();
        assert!(e.observe(btc(), None, AlertMetric::SpreadBps, sample(20.0, 1_000)));
        price(&mut e, 400.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty());
        price(&mut e, 600.0, 2_000);
        assert!(
            e.evaluate(at(2_000)).is_empty(),
            "cross latched, spread too wide"
        );
        price(&mut e, 550.0, 3_000);
        assert!(e.evaluate(at(3_000)).is_empty());
        assert!(e.observe(btc(), None, AlertMetric::SpreadBps, sample(5.0, 4_000)));
        let fired = e.evaluate(at(4_000));
        assert_eq!(fired.len(), 1, "cross still latched when spread tightens");
        assert_eq!(fired[0].values.len(), 2);
        assert_eq!(fired[0].values[0], (AlertMetric::Price, 550.0));
        assert_eq!(fired[0].values[1], (AlertMetric::SpreadBps, 5.0));
        assert_eq!(e.status(id, at(4_000)), Some(RuleStatus::Triggered));
    }

    #[test]
    fn cross_spanning_a_stale_gap_counts() {
        let mut e = MetricAlertEngine::new();
        price_rule(&mut e, AlertOp::CrossesAbove, 500.0, 0);
        price(&mut e, 400.0, 0);
        assert!(e.evaluate(at(0)).is_empty());
        // Gap: nothing for a long time, the stored 400 is now stale.
        assert!(e.evaluate(at(200_000)).is_empty());
        price(&mut e, 600.0, 200_000);
        assert_eq!(
            e.evaluate(at(200_000)).len(),
            1,
            "cross across stale gap counts"
        );
    }

    #[test]
    fn stale_by_age_keeps_state_and_does_not_refire_on_fresh_true() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 0);
        price(&mut e, 150.0, 0);
        assert!(e.evaluate(at(0)).is_empty());
        assert_eq!(e.status(id, at(180_000)), Some(RuleStatus::Triggered));
        assert_eq!(
            e.status(id, at(180_001)),
            Some(RuleStatus::Stale(AlertMetric::Price))
        );
        assert!(e.evaluate(at(180_001)).is_empty());
        assert_eq!(e.suppressed_stale_count(), 1);
        assert!(e.evaluate(at(190_000)).is_empty());
        assert_eq!(e.suppressed_stale_count(), 1, "counted once per episode");

        // Fresh again with the same truth value: no fire.
        price(&mut e, 160.0, 190_000);
        assert!(e.evaluate(at(190_000)).is_empty());

        // False before a stale gap, true after: fires.
        price(&mut e, 50.0, 190_000);
        assert!(e.evaluate(at(190_000)).is_empty());
        assert!(e.evaluate(at(400_000)).is_empty());
        assert_eq!(
            e.status(id, at(400_000)),
            Some(RuleStatus::Stale(AlertMetric::Price))
        );
        price(&mut e, 150.0, 400_000);
        assert_eq!(e.evaluate(at(400_000)).len(), 1);
    }

    #[test]
    fn staleness_thresholds_for_bar_metrics_and_future_tolerance() {
        let mut bar = MetricAlertEngine::new();
        let id = bar
            .add_rule(
                btc(),
                Some(Timeframe::M5),
                vec![cond(AlertMetric::BarDelta, AlertOp::Above, 0.0)],
                0,
            )
            .unwrap();
        assert!(bar.observe(
            btc(),
            Some(Timeframe::M5),
            AlertMetric::BarDelta,
            sample(1.0, 0)
        ));
        // 5 minute bar: max age 5 min + 60 s.
        assert_eq!(bar.status(id, at(360_000)), Some(RuleStatus::Armed));
        assert_eq!(
            bar.status(id, at(360_001)),
            Some(RuleStatus::Stale(AlertMetric::BarDelta))
        );

        // Timestamps up to 5 s in the future are fine, beyond that they are stale.
        let mut future = MetricAlertEngine::new();
        let id = price_rule(&mut future, AlertOp::Above, 100.0, 0);
        price(&mut future, 50.0, 15_000);
        assert_eq!(future.status(id, at(10_000)), Some(RuleStatus::Armed));
        let mut far = MetricAlertEngine::new();
        let id = price_rule(&mut far, AlertOp::Above, 100.0, 0);
        price(&mut far, 50.0, 15_001);
        assert_eq!(
            far.status(id, at(10_000)),
            Some(RuleStatus::Stale(AlertMetric::Price))
        );
    }

    #[test]
    fn relative_volume_uses_its_own_two_hour_max_age() {
        let mut engine = MetricAlertEngine::new();
        let id = engine
            .add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::RelativeVolume, AlertOp::Above, 0.0)],
                0,
            )
            .unwrap();
        assert!(engine.observe(btc(), None, AlertMetric::RelativeVolume, sample(1.0, 0)));

        // Well past the 180 s non-bar limit, still fresh within 2 h.
        assert_eq!(engine.status(id, at(600_000)), Some(RuleStatus::Armed));
        assert_eq!(engine.status(id, at(7_200_000)), Some(RuleStatus::Armed));
        assert_eq!(
            engine.status(id, at(7_200_001)),
            Some(RuleStatus::Stale(AlertMetric::RelativeVolume))
        );
    }

    #[test]
    fn open_interest_uses_its_own_fifteen_minute_max_age() {
        let mut engine = MetricAlertEngine::new();
        let id = engine
            .add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::OpenInterestChange1h, AlertOp::Above, 0.0)],
                0,
            )
            .unwrap();
        assert!(engine.observe(
            btc(),
            None,
            AlertMetric::OpenInterestChange1h,
            sample(1.0, 0)
        ));

        // Past the 180 s non-bar limit, still fresh within 15 min.
        assert_eq!(engine.status(id, at(600_000)), Some(RuleStatus::Armed));
        assert_eq!(engine.status(id, at(900_000)), Some(RuleStatus::Armed));
        assert_eq!(
            engine.status(id, at(900_001)),
            Some(RuleStatus::Stale(AlertMetric::OpenInterestChange1h))
        );
    }

    #[test]
    fn time_passing_flips_freshness_without_new_observations() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 0);
        price(&mut e, 50.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty());

        // Sample 10 s in the future is stale at now=10_000, and fresh from 15_000.
        price(&mut e, 150.0, 20_000);
        assert!(e.evaluate(at(10_000)).is_empty());
        assert_eq!(e.suppressed_stale_count(), 1);
        assert!(e.evaluate(at(14_999)).is_empty());
        assert_eq!(
            e.evaluate(at(15_000)).len(),
            1,
            "fires when data becomes fresh"
        );

        // Goes stale by age with no new data; the stale episode is counted.
        assert!(e.evaluate(at(200_000)).is_empty());
        assert_eq!(e.suppressed_stale_count(), 1);
        assert!(e.evaluate(at(200_001)).is_empty());
        assert_eq!(e.suppressed_stale_count(), 2);
        assert_eq!(
            e.status(id, at(200_001)),
            Some(RuleStatus::Stale(AlertMetric::Price))
        );
    }

    #[test]
    fn waiting_for_data_reports_missing_metric() {
        let mut e = MetricAlertEngine::new();
        let id = e
            .add_rule(
                btc(),
                None,
                vec![
                    cond(AlertMetric::Price, AlertOp::Above, 100.0),
                    cond(AlertMetric::SpreadBps, AlertOp::Below, 10.0),
                ],
                0,
            )
            .unwrap();
        assert_eq!(
            e.status(id, at(0)),
            Some(RuleStatus::WaitingForData(AlertMetric::Price))
        );
        price(&mut e, 150.0, 0);
        assert_eq!(
            e.status(id, at(0)),
            Some(RuleStatus::WaitingForData(AlertMetric::SpreadBps))
        );
        assert!(e.evaluate(at(0)).is_empty());
        assert_eq!(e.status(9_999, at(0)), None);
    }

    #[test]
    fn cooldown_suppresses_counts_and_keeps_history_clean() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 60_000);
        price(&mut e, 50.0, 0);
        e.evaluate(at(0));
        price(&mut e, 150.0, 1_000);
        assert_eq!(e.evaluate(at(1_000)).len(), 1);
        assert_eq!(e.status(id, at(1_000)), Some(RuleStatus::CoolingDown));

        price(&mut e, 50.0, 2_000);
        assert!(e.evaluate(at(2_000)).is_empty());
        price(&mut e, 150.0, 3_000);
        assert!(e.evaluate(at(3_000)).is_empty(), "inside cooldown");
        assert_eq!(e.suppressed_cooldown_count(), 1);
        assert_eq!(e.history().len(), 1, "suppressed fire is not in history");
        assert_eq!(e.status(id, at(3_000)), Some(RuleStatus::CoolingDown));

        // The suppressed fire still moved the state to true, so a drop is needed first.
        price(&mut e, 50.0, 70_000);
        assert!(e.evaluate(at(70_000)).is_empty());
        assert_eq!(e.status(id, at(70_000)), Some(RuleStatus::Armed));
        price(&mut e, 150.0, 71_000);
        assert_eq!(
            e.evaluate(at(71_000)).len(),
            1,
            "cooldown measured from last fire"
        );
        assert_eq!(e.history().len(), 2);
    }

    #[test]
    fn muted_rule_records_history_but_returns_nothing() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 0);
        assert!(e.set_muted(id, true));
        price(&mut e, 50.0, 0);
        e.evaluate(at(0));
        price(&mut e, 150.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty());
        assert_eq!(e.suppressed_muted_count(), 1);
        let front = e.history().front().unwrap();
        assert!(front.muted);
        assert_eq!(front.rule_id, id);
        assert_eq!(e.status(id, at(1_000)), Some(RuleStatus::Muted));
        assert!(!e.set_muted(999, true));
    }

    #[test]
    fn disabled_rule_does_nothing() {
        let mut e = MetricAlertEngine::new();
        let id = price_rule(&mut e, AlertOp::Above, 100.0, 0);
        assert!(e.set_enabled(id, false));
        price(&mut e, 50.0, 0);
        assert!(e.evaluate(at(0)).is_empty());
        price(&mut e, 150.0, 1_000);
        assert!(e.evaluate(at(1_000)).is_empty());
        assert!(e.history().is_empty());
        assert_eq!(e.status(id, at(1_000)), Some(RuleStatus::Disabled));
        assert!(!e.set_enabled(999, true));
    }

    #[test]
    fn history_is_bounded_newest_first_and_clearable() {
        let mut e = MetricAlertEngine::new();
        price_rule(&mut e, AlertOp::Above, 100.0, 0);
        price(&mut e, 50.0, 0);
        e.evaluate(at(0));
        let fires = MAX_METRIC_ALERT_HISTORY as u64 + 44;
        for i in 0..fires {
            price(&mut e, 150.0, 2 * i + 1_000);
            assert_eq!(e.evaluate(at(2 * i + 1_000)).len(), 1);
            price(&mut e, 50.0, 2 * i + 1_001);
            e.evaluate(at(2 * i + 1_001));
        }
        assert_eq!(e.history().len(), MAX_METRIC_ALERT_HISTORY);
        assert_eq!(e.history_evicted_count(), 44);
        let last_fire_time = 2 * (fires - 1) + 1_000;
        assert_eq!(e.history().front().unwrap().time, at(last_fire_time));
        assert_eq!(e.history().front().unwrap().id, fires);
        e.clear_history();
        assert!(e.history().is_empty());
        assert_eq!(e.history_evicted_count(), 44);
    }

    #[test]
    fn needed_tickers_timeframes_and_removal_prune_observations() {
        let mut e = MetricAlertEngine::new();
        let eth = Ticker::new("ETHUSDT", Exchange::BinanceLinear);
        let bar_id = e
            .add_rule(
                btc(),
                Some(Timeframe::M5),
                vec![cond(AlertMetric::BarDelta, AlertOp::Above, 0.0)],
                0,
            )
            .unwrap();
        let eth_id = price_rule_on(&mut e, eth, AlertOp::Above, 1.0);
        assert_eq!(e.needed_tickers(), BTreeSet::from([btc(), eth]));
        assert!(e.needs_timeframe(btc(), Timeframe::M5));
        assert!(!e.needs_timeframe(btc(), Timeframe::M1));
        assert!(!e.needs_timeframe(eth, Timeframe::M5));

        e.set_enabled(eth_id, false);
        assert_eq!(e.needed_tickers(), BTreeSet::from([btc()]));
        e.set_enabled(bar_id, false);
        assert!(e.needed_tickers().is_empty());
        assert!(!e.needs_timeframe(btc(), Timeframe::M5));
        e.set_enabled(bar_id, true);

        assert!(e.observe(eth, None, AlertMetric::Price, sample(2.0, 0)));
        assert!(e.remove_rule(eth_id));
        assert!(!e.remove_rule(eth_id));
        assert!(!e.series.keys().any(|key| key.ticker == eth));
        assert!(e.observe(
            btc(),
            Some(Timeframe::M5),
            AlertMetric::BarDelta,
            sample(1.0, 0)
        ));
        assert_eq!(e.rules().len(), 1);
    }

    fn price_rule_on(
        engine: &mut MetricAlertEngine,
        ticker: Ticker,
        op: AlertOp,
        threshold: f64,
    ) -> u64 {
        engine
            .add_rule(
                ticker,
                None,
                vec![cond(AlertMetric::Price, op, threshold)],
                0,
            )
            .unwrap()
    }

    #[test]
    fn summary_uses_display_symbol_and_values() {
        let mut e = MetricAlertEngine::new();
        e.add_rule(
            btc(),
            Some(Timeframe::M5),
            vec![cond(AlertMetric::BarDelta, AlertOp::CrossesAbove, 500.0)],
            0,
        )
        .unwrap();
        assert!(e.observe(
            btc(),
            Some(Timeframe::M5),
            AlertMetric::BarDelta,
            sample(400.0, 1_000)
        ));
        e.evaluate(at(1_000));
        assert!(e.observe(
            btc(),
            Some(Timeframe::M5),
            AlertMetric::BarDelta,
            sample(612.0, 2_000)
        ));
        let fired = e.evaluate(at(2_000));
        assert_eq!(
            fired[0].summary,
            "BTCUSDT 5m: Delta crosses above 500 (now 612)"
        );
        assert_eq!(fired[0].time, at(2_000));
        assert_eq!(fired[0].recorded_at, at(2_000));

        let hype = Ticker::new_with_display("@107", Exchange::HyperliquidSpot, Some("HYPEUSDC"));
        let mut h = MetricAlertEngine::new();
        h.add_rule(
            hype,
            None,
            vec![
                cond(AlertMetric::Price, AlertOp::Above, 10.0),
                cond(AlertMetric::SpreadBps, AlertOp::Below, 3.5),
            ],
            0,
        )
        .unwrap();
        assert!(h.observe(hype, None, AlertMetric::Price, sample(5.0, 0)));
        assert!(h.observe(hype, None, AlertMetric::SpreadBps, sample(20.0, 0)));
        assert!(h.evaluate(at(0)).is_empty());
        assert!(h.observe(hype, None, AlertMetric::Price, sample(12.5, 1_000)));
        assert!(h.observe(hype, None, AlertMetric::SpreadBps, sample(2.0, 1_000)));
        let fired = h.evaluate(at(1_000));
        assert_eq!(fired.len(), 1);
        assert_eq!(
            fired[0].summary,
            "HYPEUSDC: Price above 10 and Spread below 3.5 bps (now Price 12.5, Spread 2 bps)"
        );
    }

    #[test]
    fn store_round_trips_through_serde_json_without_refiring() {
        let mut e = MetricAlertEngine::new();
        let hype = Ticker::new_with_display("@107", Exchange::HyperliquidSpot, Some("HYPEUSDC"));
        e.add_rule(
            btc(),
            Some(Timeframe::M5),
            vec![
                cond(AlertMetric::BarDelta, AlertOp::CrossesAbove, 500.0),
                cond(AlertMetric::FundingRate8h, AlertOp::Below, -0.01),
            ],
            1_000,
        )
        .unwrap();
        let hype_id = e
            .add_rule(
                hype,
                None,
                vec![cond(AlertMetric::Price, AlertOp::Above, 10.0)],
                0,
            )
            .unwrap();
        assert!(e.observe(
            btc(),
            Some(Timeframe::M5),
            AlertMetric::BarDelta,
            sample(400.0, 1_000)
        ));
        assert!(e.observe(btc(), None, AlertMetric::FundingRate8h, sample(-0.5, 1_000)));
        e.evaluate(at(1_000));
        assert!(e.observe(
            btc(),
            Some(Timeframe::M5),
            AlertMetric::BarDelta,
            sample(612.0, 2_000)
        ));
        assert_eq!(e.evaluate(at(2_000)).len(), 1);
        assert!(e.observe(hype, None, AlertMetric::Price, sample(5.0, 2_000)));
        e.evaluate(at(2_000));

        let store = e.to_store();
        assert_eq!(store.version, 1);
        let json = serde_json::to_string(&store).unwrap();
        let parsed: MetricAlertStore = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, store);

        let (mut restored, dropped) = MetricAlertEngine::from_store(parsed).unwrap();
        assert_eq!(dropped, 0);
        assert_eq!(restored.rules(), e.rules());
        assert_eq!(restored.history(), e.history());
        assert_eq!(restored.to_store(), store);
        assert_eq!(restored.rules()[1].ticker, hype);
        assert_eq!(
            restored.rules()[1].ticker.display_symbol(),
            Some("HYPEUSDC")
        );

        // Observations are not persisted: the restored rule waits for data.
        assert_eq!(
            restored.status(hype_id, at(3_000)),
            Some(RuleStatus::WaitingForData(AlertMetric::Price))
        );
        // Baseline after restore: a conjunction that already holds does not fire.
        assert!(restored.observe(hype, None, AlertMetric::Price, sample(12.5, 3_000)));
        assert!(restored.evaluate(at(3_000)).is_empty());
        assert_eq!(
            restored.status(hype_id, at(3_000)),
            Some(RuleStatus::Triggered)
        );
        // Next ids continue after the stored ones.
        let next = restored
            .add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Premium, AlertOp::Above, 1.0)],
                0,
            )
            .unwrap();
        assert_eq!(next, 3);
    }

    #[test]
    fn unsupported_store_version_is_rejected() {
        let mut store = MetricAlertEngine::new().to_store();
        store.version = 2;
        assert_eq!(
            MetricAlertEngine::from_store(store).map(|(_, dropped)| dropped),
            Err(MetricAlertStoreError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn restore_drops_invalid_rules_and_bounds_history() {
        let valid = MetricAlertRule {
            id: 1,
            ticker: btc(),
            timeframe: None,
            conditions: vec![cond(AlertMetric::Price, AlertOp::Above, 100.0)],
            cooldown_ms: 0,
            enabled: true,
            muted: false,
        };
        let mut five = valid.clone();
        five.id = 2;
        five.conditions = vec![cond(AlertMetric::Price, AlertOp::Above, 1.0); 5];
        let mut nan = valid.clone();
        nan.id = 3;
        nan.conditions[0].threshold = f64::NAN;
        let mut dup = valid.clone();
        dup.id = 4;
        let mut zero = valid.clone();
        zero.id = 0;
        let mut other = valid.clone();
        other.id = 5;
        other.ticker = Ticker::new("ETHUSDT", Exchange::BinanceLinear);
        let mut too_slow = valid.clone();
        too_slow.id = 6;
        too_slow.cooldown_ms = MAX_METRIC_ALERT_COOLDOWN_MS + 1;

        let entry = |id: u64, value: f64| MetricAlertEntry {
            id,
            rule_id: 1,
            ticker: btc(),
            timeframe: None,
            time: at(id),
            recorded_at: at(id),
            summary: format!("entry {id}"),
            values: vec![(AlertMetric::Price, value)],
            muted: false,
        };
        let mut history: Vec<MetricAlertEntry> = (1..=300).rev().map(|id| entry(id, 1.0)).collect();
        history.insert(0, entry(999, f64::INFINITY));

        let store = MetricAlertStore {
            version: METRIC_ALERT_STORE_VERSION,
            rules: vec![valid, five, nan, dup, zero, other, too_slow],
            next_rule_id: 2,
            next_entry_id: 1,
            history,
        };
        let (mut engine, dropped) = MetricAlertEngine::from_store(store).unwrap();
        assert_eq!(dropped, 5);
        let ids: Vec<u64> = engine.rules().iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 5]);
        assert_eq!(engine.history().len(), MAX_METRIC_ALERT_HISTORY);
        assert_eq!(engine.history().front().unwrap().id, 300);
        assert!(engine.next_entry_id > 300);
        let next = engine
            .add_rule(
                btc(),
                None,
                vec![cond(AlertMetric::Premium, AlertOp::Above, 1.0)],
                0,
            )
            .unwrap();
        assert_eq!(next, 6);
    }
}
