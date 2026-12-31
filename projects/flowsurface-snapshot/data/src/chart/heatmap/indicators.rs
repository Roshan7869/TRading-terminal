use super::flow::{BucketFlow, LevelBook, OfiLevels, PriceImpact};
use super::{HistoricalDepth, ProfileKind};
use crate::chart::value::{
    PanelValueLabelMode, PanelValueLabelPolicy, PanelValuePrecision, PanelValueScale,
};
use crate::panel::liquidity::{balance, liquidity_summary};
use enum_map::{Enum, EnumMap};
use exchange::{
    TickerInfo, Timeframe, UnixMs,
    adapter::Venue,
    depth::Depth,
    unit::{MinTicksize, Power10, Price, PriceStep, Qty},
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::BTreeMap,
    ops::{Bound, ControlFlow},
};

const MIN_PANEL_RATIO: f32 = 0.08;
const PANEL_SLOTS: usize = 7;
const DEFAULT_PANEL_WEIGHTS: [f32; PANEL_SLOTS] = [70.0, 15.0, 15.0, 15.0, 15.0, 15.0, 15.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeatmapIndicator {
    Volume,
    Spread,
    Depth,
    VolumeProfile,
    OrderFlowImbalance,
    MultiLevelOfi,
    DepthImbalance,
    PriceImpact,
}

impl HeatmapIndicator {
    pub const ALL: [Self; 8] = [
        Self::Volume,
        Self::VolumeProfile,
        Self::Spread,
        Self::Depth,
        Self::OrderFlowImbalance,
        Self::MultiLevelOfi,
        Self::DepthImbalance,
        Self::PriceImpact,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Volume => "Volume",
            Self::Spread => "Spread",
            Self::Depth => "Depth",
            Self::VolumeProfile => "Volume Profile",
            Self::OrderFlowImbalance => "Order Flow Imbalance (OFI)",
            Self::MultiLevelOfi => "Multi-level OFI (normalised)",
            Self::DepthImbalance => "Depth-band imbalance",
            Self::PriceImpact => "Price impact of OFI",
        }
    }

    pub fn unsupported_reason(self, venue: Venue) -> Option<&'static str> {
        if venue != Venue::Hyperliquid {
            return None;
        }
        match self {
            Self::Spread => Some("Spread unavailable.\nDepth prices may be server-aggregated."),
            Self::OrderFlowImbalance | Self::MultiLevelOfi | Self::PriceImpact => {
                Some("OFI unavailable.\nDepth prices may be server-aggregated.")
            }
            Self::Volume | Self::Depth | Self::VolumeProfile | Self::DepthImbalance => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Enum)]
pub enum HeatmapPanel {
    Spread,
    Depth,
    OrderFlowImbalance,
    MultiLevelOfi,
    DepthImbalance,
    PriceImpact,
}

impl HeatmapPanel {
    pub const ALL: [Self; 6] = [
        Self::Spread,
        Self::Depth,
        Self::OrderFlowImbalance,
        Self::MultiLevelOfi,
        Self::DepthImbalance,
        Self::PriceImpact,
    ];

    /// Whether a sample measures change within its own bucket. Such a value
    /// must not be carried into later buckets the way a book state is.
    pub fn is_flow(self) -> bool {
        matches!(self, Self::OrderFlowImbalance | Self::MultiLevelOfi)
    }

    fn weight_index(self) -> usize {
        match self {
            Self::Spread => 1,
            Self::Depth => 2,
            Self::OrderFlowImbalance => 3,
            Self::MultiLevelOfi => 4,
            Self::DepthImbalance => 5,
            Self::PriceImpact => 6,
        }
    }

    pub fn value_scale(
        self,
        config: &HeatmapIndicatorConfig,
        ticker: TickerInfo,
    ) -> PanelValueScale {
        let precision = match self {
            Self::Spread => match config.spread_unit {
                SpreadUnit::Bps => PanelValuePrecision::FixedStep(0.001),
                SpreadUnit::Ticks => PanelValuePrecision::FixedStep(1.0),
            },
            Self::Depth | Self::OrderFlowImbalance => {
                PanelValuePrecision::FixedPower10(Power10::new(-Qty::QTY_SCALE as i8))
            }
            Self::MultiLevelOfi | Self::DepthImbalance | Self::PriceImpact => {
                PanelValuePrecision::FixedStep(0.001)
            }
        };
        PanelValueScale::new(Some(precision), Some(ticker))
    }

    pub fn value_label_policy(self) -> PanelValueLabelPolicy {
        let mode = match self {
            Self::Spread | Self::MultiLevelOfi | Self::DepthImbalance | Self::PriceImpact => {
                PanelValueLabelMode::Compact
            }
            Self::Depth | Self::OrderFlowImbalance => PanelValueLabelMode::Abbreviated,
        };
        PanelValueLabelPolicy {
            axis_mode: mode,
            header_mode: mode,
            max_decimals: None,
        }
    }
}

impl From<HeatmapPanel> for HeatmapIndicator {
    fn from(panel: HeatmapPanel) -> Self {
        match panel {
            HeatmapPanel::Spread => Self::Spread,
            HeatmapPanel::Depth => Self::Depth,
            HeatmapPanel::OrderFlowImbalance => Self::OrderFlowImbalance,
            HeatmapPanel::MultiLevelOfi => Self::MultiLevelOfi,
            HeatmapPanel::DepthImbalance => Self::DepthImbalance,
            HeatmapPanel::PriceImpact => Self::PriceImpact,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpreadUnit {
    #[default]
    Bps,
    Ticks,
}

impl std::fmt::Display for SpreadUnit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Bps => "Bps",
            Self::Ticks => "Ticks",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct DepthDistance(u16);

impl Default for DepthDistance {
    fn default() -> Self {
        Self(10)
    }
}

// Persist basis points so saved layouts retain their percentages.
impl TryFrom<f64> for DepthDistance {
    type Error = &'static str;

    fn try_from(basis_points: f64) -> Result<Self, Self::Error> {
        if !basis_points.is_finite() || !(1.0..=1_000.0).contains(&basis_points) {
            return Err("Depth distance must be between 0.01% and 10%");
        }
        Ok(Self(basis_points.round() as u16))
    }
}

impl From<DepthDistance> for f64 {
    fn from(value: DepthDistance) -> Self {
        f64::from(value.0)
    }
}

impl DepthDistance {
    pub fn from_percent(input: &str) -> Option<Self> {
        let percent = input.trim().parse::<f64>().ok()?;
        Self::try_from(percent * 100.0).ok()
    }

    pub fn percent(self) -> f64 {
        f64::from(self.0) / 100.0
    }

    fn bounds(self, bid: Price, ask: Price) -> (Price, Price) {
        let distance = i128::from(self.0);
        let lower = (i128::from(bid.units) * (10_000 - distance) + 9_999) / 10_000;
        let upper = i128::from(ask.units) * (10_000 + distance) / 10_000;
        (
            Price::from_units(lower as i64),
            Price::from_units(upper.min(i128::from(i64::MAX)) as i64),
        )
    }
}

impl std::fmt::Display for DepthDistance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.2}", self.percent())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeatmapIndicatorConfig {
    pub volume: bool,
    pub volume_profile: Option<ProfileKind>,
    pub spread: bool,
    pub spread_unit: SpreadUnit,
    pub depth: bool,
    pub distance: DepthDistance,
    pub order_flow_imbalance: bool,
    pub multi_level_ofi: bool,
    /// Levels used by the multi-level OFI and its price impact.
    pub ofi_levels: OfiLevels,
    pub depth_imbalance: bool,
    pub price_impact: bool,
    #[serde(deserialize_with = "deserialize_panel_weights")]
    panel_weights: [f32; PANEL_SLOTS],
}

impl Default for HeatmapIndicatorConfig {
    fn default() -> Self {
        Self {
            volume: true,
            volume_profile: Some(ProfileKind::default()),
            spread: false,
            spread_unit: SpreadUnit::default(),
            depth: false,
            distance: DepthDistance::default(),
            order_flow_imbalance: false,
            multi_level_ofi: false,
            ofi_levels: OfiLevels::default(),
            depth_imbalance: false,
            price_impact: false,
            panel_weights: DEFAULT_PANEL_WEIGHTS,
        }
    }
}

impl HeatmapIndicatorConfig {
    fn accepts_depth_replay(&self, distance: DepthDistance) -> bool {
        self.depth && self.distance == distance
    }

    pub fn is_enabled(&self, kind: HeatmapIndicator) -> bool {
        match kind {
            HeatmapIndicator::Volume => self.volume,
            HeatmapIndicator::Spread => self.spread,
            HeatmapIndicator::Depth => self.depth,
            HeatmapIndicator::OrderFlowImbalance => self.order_flow_imbalance,
            HeatmapIndicator::MultiLevelOfi => self.multi_level_ofi,
            HeatmapIndicator::DepthImbalance => self.depth_imbalance,
            HeatmapIndicator::PriceImpact => self.price_impact,
            HeatmapIndicator::VolumeProfile => self.volume_profile.is_some(),
        }
    }

    pub fn set_enabled(&mut self, kind: HeatmapIndicator, enabled: bool) {
        match kind {
            HeatmapIndicator::Volume => self.volume = enabled,
            HeatmapIndicator::Spread => self.spread = enabled,
            HeatmapIndicator::Depth => self.depth = enabled,
            HeatmapIndicator::OrderFlowImbalance => self.order_flow_imbalance = enabled,
            HeatmapIndicator::MultiLevelOfi => self.multi_level_ofi = enabled,
            HeatmapIndicator::DepthImbalance => self.depth_imbalance = enabled,
            HeatmapIndicator::PriceImpact => self.price_impact = enabled,
            HeatmapIndicator::VolumeProfile => {
                self.volume_profile = enabled.then(|| self.volume_profile.unwrap_or_default());
            }
        }
    }

    fn enabled_panels(&self, venue: Venue) -> impl Iterator<Item = HeatmapPanel> + '_ {
        HeatmapPanel::ALL.into_iter().filter(move |kind| {
            let indicator = HeatmapIndicator::from(*kind);
            self.is_enabled(indicator) && indicator.unsupported_reason(venue).is_none()
        })
    }

    fn panel_indices(&self, venue: Venue) -> Vec<usize> {
        std::iter::once(0)
            .chain(self.enabled_panels(venue).map(HeatmapPanel::weight_index))
            .collect()
    }

    fn normalized_weights(&self, venue: Venue) -> Vec<f32> {
        let indices = self.panel_indices(venue);
        let weights: Vec<_> = indices
            .iter()
            .map(|&index| self.panel_weights[index])
            .collect();

        let total: f64 = weights.iter().map(|weight| f64::from(*weight)).sum();
        let mut cumulative = 0.0;
        let mut previous = 0.0;
        let mut normalized = Vec::with_capacity(weights.len());
        for (index, weight) in weights.iter().enumerate() {
            cumulative += (f64::from(*weight) / total) as f32;
            let boundary = if index + 1 == weights.len() {
                1.0
            } else {
                cumulative.clamp(
                    previous + MIN_PANEL_RATIO,
                    1.0 - MIN_PANEL_RATIO * (weights.len() - index - 1) as f32,
                )
            };
            normalized.push(boundary - previous);
            previous = boundary;
        }
        normalized
    }

    fn set_split(&mut self, index: usize, split: f32, venue: Venue) {
        if !split.is_finite() {
            return;
        }
        let indices = self.panel_indices(venue);
        if index + 1 >= indices.len() {
            return;
        }

        let mut weights = self.normalized_weights(venue);
        let before: f32 = weights[..index].iter().sum();
        let combined = weights[index] + weights[index + 1];
        let first = (split - before).clamp(
            MIN_PANEL_RATIO,
            (combined - MIN_PANEL_RATIO).max(MIN_PANEL_RATIO),
        );
        weights[index] = first;
        weights[index + 1] = combined - first;
        let all_weights = self.panel_weights.map(f64::from);

        let total: f64 = all_weights.iter().sum();
        let active_total: f64 = indices
            .iter()
            .map(|&index| all_weights[index] / total)
            .sum();
        let mut panel_weights = all_weights.map(|weight| (weight / total) as f32);
        for (&slot, weight) in indices.iter().zip(weights) {
            panel_weights[slot] = (f64::from(weight) * active_total) as f32;
        }
        self.panel_weights = sanitize_panel_weights(panel_weights);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepthCoverage {
    Unknown,
    ReachesBounds,
    FallsShort,
}

#[derive(Clone, Copy)]
pub enum DepthSource {
    Live,
    Reconstructed,
}

#[derive(Clone, Copy)]
enum IndicatorValue {
    Spread {
        bid: Price,
        ask: Price,
    },
    Depth {
        bid: Qty,
        ask: Qty,
        coverage: DepthCoverage,
    },
    /// Signed OFI in quantity units, summed over the bucket.
    OrderFlowImbalance(i64),
    /// Signed, unitless or in ticks per unit; `None` when it can't be known.
    Ratio(Option<f64>),
}

/// Best prices and the sizes resting there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BestQuotes {
    bid: Price,
    bid_qty: Qty,
    ask: Price,
    ask_qty: Qty,
}

impl BestQuotes {
    fn from_depth(depth: &Depth) -> Option<Self> {
        let (bid, bid_qty) = depth.bids.iter().rev().find(|(_, qty)| **qty > Qty::ZERO)?;
        let (ask, ask_qty) = depth.asks.iter().find(|(_, qty)| **qty > Qty::ZERO)?;
        (bid < ask).then_some(Self {
            bid: *bid,
            bid_qty: *bid_qty,
            ask: *ask,
            ask_qty: *ask_qty,
        })
    }

    /// Order flow imbalance between two consecutive books, after Cont, Kukanov
    /// and Stoikov, "The Price Impact of Order Book Events" (arXiv:1011.6402).
    ///
    /// Positive when demand at the best prices grew or supply shrank. It also
    /// counts limit orders and cancellations, so it is not trade delta.
    fn imbalance_since(self, previous: Self) -> i64 {
        let mut flow = 0i128;
        if self.bid >= previous.bid {
            flow += i128::from(self.bid_qty.units);
        }
        if self.bid <= previous.bid {
            flow -= i128::from(previous.bid_qty.units);
        }
        if self.ask <= previous.ask {
            flow -= i128::from(self.ask_qty.units);
        }
        if self.ask >= previous.ask {
            flow += i128::from(previous.ask_qty.units);
        }
        flow.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

impl IndicatorValue {
    fn percentage_depth(
        depth: &Depth,
        (bid, ask): (Price, Price),
        step: PriceStep,
        distance: DepthDistance,
        source: DepthSource,
    ) -> Option<Self> {
        let bid = bid.round_to_side_step(true, step);
        let ask = ask.round_to_side_step(false, step);
        if bid.units <= 0 {
            return None;
        }

        let (lower, upper) = distance.bounds(bid, ask);
        let sum = |side: &BTreeMap<Price, Qty>, is_bid, lower: Price, upper: Price| {
            let raw_lower = Price::from_units(lower.units.saturating_sub(step.units));
            let raw_upper = Price::from_units(upper.units.saturating_add(step.units));

            side.range(raw_lower..=raw_upper)
                .filter(|(price, qty)| {
                    let price = price.round_to_side_step(is_bid, step);
                    **qty > Qty::ZERO && price >= lower && price <= upper
                })
                .try_fold(0i64, |sum, (_, qty)| sum.checked_add(qty.units))
                .map(Qty::from_units)
        };

        let coverage = match source {
            DepthSource::Reconstructed => DepthCoverage::Unknown,
            DepthSource::Live => {
                let bid_reaches_bound = depth
                    .bids
                    .iter()
                    .find(|(_, qty)| **qty > Qty::ZERO)
                    .is_some_and(|(price, _)| price.round_to_side_step(true, step) <= lower);
                let ask_reaches_bound = depth
                    .asks
                    .iter()
                    .rev()
                    .find(|(_, qty)| **qty > Qty::ZERO)
                    .is_some_and(|(price, _)| price.round_to_side_step(false, step) >= upper);

                if bid_reaches_bound && ask_reaches_bound {
                    DepthCoverage::ReachesBounds
                } else {
                    DepthCoverage::FallsShort
                }
            }
        };

        Some(Self::Depth {
            bid: sum(&depth.bids, true, lower, bid)?,
            ask: sum(&depth.asks, false, ask, upper)?,
            coverage,
        })
    }
}

struct Sample {
    timestamp: UnixMs,
    value: Option<IndicatorValue>,
}

impl Sample {
    fn from_depth(
        kind: HeatmapPanel,
        depth: &Depth,
        timestamp: UnixMs,
        step: PriceStep,
        distance: DepthDistance,
        source: DepthSource,
    ) -> Self {
        let best_prices = depth
            .bids
            .iter()
            .rev()
            .find(|(_, qty)| **qty > Qty::ZERO)
            .zip(depth.asks.iter().find(|(_, qty)| **qty > Qty::ZERO))
            .map(|((&bid, _), (&ask, _))| (bid, ask))
            .filter(|(bid, ask)| bid.units > 0 && *ask >= *bid);

        let value = best_prices.and_then(|(bid, ask)| match kind {
            HeatmapPanel::Spread => Some(IndicatorValue::Spread { bid, ask }),
            HeatmapPanel::Depth => {
                IndicatorValue::percentage_depth(depth, (bid, ask), step, distance, source)
            }
            // One book has no flow; see `HeatmapIndicators::ingest_order_flow`.
            HeatmapPanel::OrderFlowImbalance
            | HeatmapPanel::MultiLevelOfi
            | HeatmapPanel::DepthImbalance
            | HeatmapPanel::PriceImpact => None,
        });

        Self { timestamp, value }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum IndicatorValues {
    Spread(f64),
    Depth { bid: f64, ask: f64 },
    OrderFlowImbalance(f64),
    MultiLevelOfi(f64),
    DepthImbalance(f64),
    PriceImpact(f64),
}

impl IndicatorValues {
    /// The value of a signed series, drawn above or below by its sign.
    pub fn signed(self) -> Option<f64> {
        match self {
            Self::OrderFlowImbalance(value)
            | Self::MultiLevelOfi(value)
            | Self::DepthImbalance(value)
            | Self::PriceImpact(value) => Some(value),
            Self::Spread(_) | Self::Depth { .. } => None,
        }
    }
}

#[derive(Clone)]
pub struct HeatmapReplay {
    distance: DepthDistance,
    depth_timestamp: Option<UnixMs>,
}

pub struct DepthReplayResult {
    distance: DepthDistance,
    samples: BTreeMap<UnixMs, Sample>,
}

impl HeatmapReplay {
    pub fn matches(&self, config: &HeatmapIndicatorConfig) -> bool {
        config.accepts_depth_replay(self.distance)
    }

    pub fn include(&mut self, previous: &Self) {
        self.depth_timestamp = self.depth_timestamp.max(previous.depth_timestamp);
    }

    pub fn run(
        self,
        history: &HistoricalDepth,
        start: UnixMs,
        control: impl FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), DepthReplayResult> {
        let mut samples = BTreeMap::new();
        history.replay_depth_interruptible(
            start,
            |time, depth| {
                let sample = Sample::from_depth(
                    HeatmapPanel::Depth,
                    depth,
                    time,
                    history.tick_size,
                    self.distance,
                    DepthSource::Reconstructed,
                );
                samples.insert(time.floor_to(history.aggr_time), sample);
            },
            control,
        )?;

        if let Some(time) = self.depth_timestamp
            && let Some(mut latest) = samples.last_entry()
        {
            latest.get_mut().timestamp = latest.get().timestamp.max(time);
        }

        ControlFlow::Continue(DepthReplayResult {
            distance: self.distance,
            samples,
        })
    }
}

pub struct HeatmapIndicators {
    config: HeatmapIndicatorConfig,
    venue: Venue,
    samples: EnumMap<HeatmapPanel, BTreeMap<UnixMs, Sample>>,
    last_quotes: Option<BestQuotes>,
    last_levels: Option<LevelBook>,
    /// The open multi-level bucket, keyed by its start.
    bucket_flow: Option<(UnixMs, BucketFlow)>,
    /// Start of the bucket of the last ingested book.
    open_bucket: Option<UnixMs>,
    /// Set by an interrupt, until the next book arrives.
    flow_interrupted: bool,
    /// The bucket of the first book after a gap. Its flow is partial, so it has no value.
    gapped_bucket: Option<UnixMs>,
    impact: PriceImpact,
    revision: u64,
}

impl HeatmapIndicators {
    pub fn new(config: HeatmapIndicatorConfig, venue: Venue) -> Self {
        Self {
            config,
            venue,
            revision: 0,
            samples: EnumMap::default(),
            last_quotes: None,
            last_levels: None,
            bucket_flow: None,
            open_bucket: None,
            flow_interrupted: false,
            gapped_bucket: None,
            impact: PriceImpact::default(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn config(&self) -> &HeatmapIndicatorConfig {
        &self.config
    }

    pub fn enabled_panels(&self) -> impl Iterator<Item = HeatmapPanel> + '_ {
        self.config.enabled_panels(self.venue)
    }

    pub fn normalized_weights(&self) -> Vec<f32> {
        self.config.normalized_weights(self.venue)
    }

    pub fn set_panel_split(&mut self, index: usize, split: f32) {
        self.config.set_split(index, split, self.venue);
    }

    pub fn reconfigure(&mut self, config: HeatmapIndicatorConfig) -> Option<HeatmapReplay> {
        let depth_distance_changed = self.config.distance != config.distance;
        let replay = (config.depth && (!self.config.depth || depth_distance_changed)).then(|| {
            HeatmapReplay {
                distance: config.distance,
                depth_timestamp: self.samples[HeatmapPanel::Depth]
                    .last_key_value()
                    .map(|(_, sample)| sample.timestamp),
            }
        });

        let depth_changed = self.config.depth != config.depth || depth_distance_changed;
        let values_changed = depth_changed
            || self.config.spread != config.spread
            || self.config.spread_unit != config.spread_unit;
        let levels_changed = self.config.ofi_levels != config.ofi_levels;
        if levels_changed {
            self.samples[HeatmapPanel::MultiLevelOfi].clear();
            self.samples[HeatmapPanel::PriceImpact].clear();
            self.bucket_flow = None;
            self.impact = PriceImpact::default();
        }
        if depth_changed {
            self.samples[HeatmapPanel::Depth].clear();
        }

        self.config = config;
        if values_changed || levels_changed {
            self.revision = self.revision.wrapping_add(1);
        }

        replay
    }

    pub fn merge_replay(&mut self, replay: DepthReplayResult, cutoff: UnixMs) -> bool {
        if !self.config.accepts_depth_replay(replay.distance) {
            return false;
        }

        for (time, sample) in replay.samples {
            self.samples[HeatmapPanel::Depth]
                .entry(time)
                .or_insert(sample);
        }

        self.prune_before(cutoff);
        true
    }

    pub fn ingest(
        &mut self,
        kind: HeatmapPanel,
        depth: &Depth,
        timestamp: UnixMs,
        interval: Timeframe,
        source: DepthSource,
        step: PriceStep,
    ) {
        if HeatmapIndicator::from(kind)
            .unsupported_reason(self.venue)
            .is_some()
            || (kind == HeatmapPanel::Depth && !self.config.depth)
        {
            return;
        }

        let samples = &mut self.samples[kind];
        if samples
            .last_key_value()
            .is_some_and(|(_, sample)| sample.timestamp > timestamp)
        {
            return;
        }

        let sample = Sample::from_depth(kind, depth, timestamp, step, self.config.distance, source);
        samples.insert(timestamp.floor_to(interval), sample);
        self.revision = self.revision.wrapping_add(1);
    }

    /// Adds the flow between the previous book and this one to its bucket.
    ///
    /// Books arrive as periodic snapshots, so changes that cancel out between
    /// two of them are not seen.
    pub fn ingest_order_flow(
        &mut self,
        depth: &Depth,
        timestamp: UnixMs,
        interval: Timeframe,
        tick_units: i64,
    ) {
        if HeatmapIndicator::OrderFlowImbalance
            .unsupported_reason(self.venue)
            .is_some()
        {
            return;
        }
        let time = timestamp.floor_to(interval);
        if std::mem::take(&mut self.flow_interrupted) {
            // The flow from the last book before the gap is missing from this bucket.
            self.gapped_bucket = Some(time);
        }
        self.open_bucket = Some(time);

        self.ingest_level_flow(depth, timestamp, interval, tick_units);
        let quotes = BestQuotes::from_depth(depth);
        let previous = std::mem::replace(&mut self.last_quotes, quotes);
        let (Some(quotes), Some(previous)) = (quotes, previous) else {
            return;
        };

        let flow = quotes.imbalance_since(previous);
        let gapped = self.gapped_bucket == Some(time);
        let sample = self.samples[HeatmapPanel::OrderFlowImbalance]
            .entry(time)
            .or_insert(Sample {
                timestamp,
                value: None,
            });
        sample.timestamp = timestamp;
        if !gapped {
            let sum = match sample.value {
                Some(IndicatorValue::OrderFlowImbalance(sum)) => sum,
                _ => 0,
            };
            sample.value = Some(IndicatorValue::OrderFlowImbalance(sum.saturating_add(flow)));
        }
        self.revision = self.revision.wrapping_add(1);
    }

    fn ingest_level_flow(
        &mut self,
        depth: &Depth,
        timestamp: UnixMs,
        interval: Timeframe,
        tick_units: i64,
    ) {
        let book = LevelBook::from_depth(depth);
        let previous = std::mem::replace(&mut self.last_levels, book);
        let (Some(book), Some(previous)) = (book, previous) else {
            return;
        };

        let time = timestamp.floor_to(interval);
        let levels = self.config.ofi_levels;
        if self.bucket_flow.is_none_or(|(open, _)| open != time) {
            // Only closed buckets enter the regression.
            if let Some((opened, closed)) = self.bucket_flow.take()
                && self.gapped_bucket != Some(opened)
            {
                // A gapped bucket has a partial flow, so the regression does not get it.
                self.impact.push(
                    closed
                        .normalized(levels)
                        .map(|ofi| (ofi, closed.mid_change_ticks(tick_units))),
                );
            }
            self.bucket_flow = Some((time, BucketFlow::new(&previous)));
            let value = Some(IndicatorValue::Ratio(self.impact.slope()));
            self.samples[HeatmapPanel::PriceImpact].insert(time, Sample { timestamp, value });
        }
        let Some((_, flow)) = &mut self.bucket_flow else {
            return;
        };
        flow.add(&previous, &book);
        let value = (self.gapped_bucket != Some(time))
            .then(|| IndicatorValue::Ratio(flow.normalized(levels)));
        self.samples[HeatmapPanel::MultiLevelOfi].insert(time, Sample { timestamp, value });
        self.revision = self.revision.wrapping_add(1);
    }

    /// Imbalance of the depth within the configured distance of mid, `None`
    /// where the received book does not reach it.
    pub fn ingest_depth_imbalance(
        &mut self,
        depth: &Depth,
        timestamp: UnixMs,
        interval: Timeframe,
    ) {
        let bps = f64::from(self.config.distance) as u32;
        let imbalance = liquidity_summary(&depth.bids, &depth.asks, bps, bps)
            .and_then(|summary| balance(summary.bid.near, summary.ask.near));
        self.samples[HeatmapPanel::DepthImbalance].insert(
            timestamp.floor_to(interval),
            Sample {
                timestamp,
                value: Some(IndicatorValue::Ratio(imbalance)),
            },
        );
        self.revision = self.revision.wrapping_add(1);
    }

    /// Forgets the last book, so no flow is measured across missing data.
    /// The open bucket then has no flow value, because its flow is partial.
    pub fn interrupt_order_flow(&mut self) {
        if self.last_quotes.is_some() || self.last_levels.is_some() {
            self.flow_interrupted = true;
            if let Some(open) = self.open_bucket {
                for kind in [
                    HeatmapPanel::OrderFlowImbalance,
                    HeatmapPanel::MultiLevelOfi,
                ] {
                    let Some(mut newest) = self.samples[kind].last_entry() else {
                        continue;
                    };
                    if *newest.key() == open && newest.get().value.is_some() {
                        newest.get_mut().value = None;
                        self.revision = self.revision.wrapping_add(1);
                    }
                }
            }
        }

        self.last_quotes = None;
        self.last_levels = None;
        self.bucket_flow = None;
    }

    pub fn prune_before(&mut self, cutoff: UnixMs) {
        self.revision = self.revision.wrapping_add(1);
        for (kind, samples) in &mut self.samples {
            let mut retained = samples.split_off(&cutoff);
            if !kind.is_flow()
                && !retained.contains_key(&cutoff)
                && let Some((_, sample)) = samples.pop_last()
            {
                retained.insert(cutoff, sample);
            }
            *samples = retained;
        }
    }

    pub fn samples(
        &self,
        kind: HeatmapPanel,
        min_ticksize: MinTicksize,
        start: UnixMs,
        end: UnixMs,
        interval_ms: u64,
    ) -> impl Iterator<Item = (UnixMs, Option<IndicatorValues>)> + '_ {
        let interval_ms = interval_ms.max(1);
        let start = start.as_u64() / interval_ms * interval_ms;
        let end = end.as_u64();
        let samples = &self.samples[kind];

        let mut current = samples.range(..=UnixMs::new(start)).next_back();
        let mut updates = samples
            .range((Bound::Excluded(UnixMs::new(start)), Bound::Unbounded))
            .peekable();

        // Project the last observed book onto chart buckets without inventing source timestamps.
        std::iter::successors((start <= end).then_some(start), move |time| {
            time.checked_add(interval_ms).filter(|next| *next <= end)
        })
        .map(move |time| {
            let time = UnixMs::new(time);
            while updates.peek().is_some_and(|(update, _)| **update <= time) {
                current = updates.next();
            }
            let sample = current
                .filter(|(update, _)| !kind.is_flow() || **update == time)
                .map(|(_, sample)| sample);
            (
                time,
                sample.and_then(|sample| self.project(kind, sample, min_ticksize)),
            )
        })
    }

    pub fn value_at(
        &self,
        kind: HeatmapPanel,
        min_ticksize: MinTicksize,
        time: UnixMs,
        interval_ms: u64,
    ) -> Option<IndicatorValues> {
        self.samples[kind]
            .range(..=time)
            .next_back()
            .filter(|(bucket, _)| {
                !kind.is_flow() || time.as_u64() - bucket.as_u64() < interval_ms.max(1)
            })
            .and_then(|(_, sample)| self.project(kind, sample, min_ticksize))
    }

    pub fn depth_coverage_at(&self, time: UnixMs) -> Option<DepthCoverage> {
        let (_, sample) = self.samples[HeatmapPanel::Depth]
            .range(..=time)
            .next_back()?;
        match sample.value? {
            IndicatorValue::Depth { coverage, .. } => Some(coverage),
            IndicatorValue::Spread { .. }
            | IndicatorValue::OrderFlowImbalance(_)
            | IndicatorValue::Ratio(_) => None,
        }
    }

    fn project(
        &self,
        kind: HeatmapPanel,
        sample: &Sample,
        min_ticksize: MinTicksize,
    ) -> Option<IndicatorValues> {
        match sample.value? {
            IndicatorValue::Ratio(value) => value.map(match kind {
                HeatmapPanel::DepthImbalance => IndicatorValues::DepthImbalance,
                HeatmapPanel::PriceImpact => IndicatorValues::PriceImpact,
                _ => IndicatorValues::MultiLevelOfi,
            }),
            IndicatorValue::Spread { bid, ask } => {
                let gap = (ask.units - bid.units) as f64;
                Some(IndicatorValues::Spread(match self.config.spread_unit {
                    SpreadUnit::Bps => 20_000.0 * gap / (bid.units as f64 + ask.units as f64),
                    SpreadUnit::Ticks => gap / Price::min_tick_units(min_ticksize) as f64,
                }))
            }
            IndicatorValue::Depth { bid, ask, .. } => Some(IndicatorValues::Depth {
                bid: bid.to_f64(),
                ask: ask.to_f64(),
            }),
            IndicatorValue::OrderFlowImbalance(flow) => Some(IndicatorValues::OrderFlowImbalance(
                Qty::from_units(flow).to_f64(),
            )),
        }
    }
}

fn sanitize_panel_weights(weights: [f32; PANEL_SLOTS]) -> [f32; PANEL_SLOTS] {
    std::array::from_fn(|index| {
        let weight = weights[index];
        if weight.is_finite() && weight > 0.0 {
            weight
        } else {
            DEFAULT_PANEL_WEIGHTS[index]
        }
    })
}

fn deserialize_panel_weights<'de, D>(deserializer: D) -> Result<[f32; PANEL_SLOTS], D::Error>
where
    D: Deserializer<'de>,
{
    // Layouts saved before a panel was added hold fewer weights.
    let saved = Vec::<f32>::deserialize(deserializer)?;
    let mut weights = DEFAULT_PANEL_WEIGHTS;
    for (weight, saved) in weights.iter_mut().zip(saved) {
        *weight = saved;
    }
    Ok(sanitize_panel_weights(weights))
}

#[cfg(test)]
mod order_flow_tests {
    use super::*;

    const INTERVAL: Timeframe = Timeframe::MS100;

    fn book(bid: (f64, f64), ask: (f64, f64)) -> Depth {
        let level = |(price, qty)| BTreeMap::from([(Price::from_f64(price), Qty::from_f64(qty))]);
        Depth {
            bids: level(bid),
            asks: level(ask),
        }
    }

    fn flow(previous: Depth, next: Depth) -> f64 {
        let quotes = |depth: &Depth| BestQuotes::from_depth(depth).expect("two-sided book");
        Qty::from_units(quotes(&next).imbalance_since(quotes(&previous))).to_f64()
    }

    #[test]
    fn each_book_event_has_the_sign_of_its_price_pressure() {
        let base = || book((100.0, 5.0), (101.0, 4.0));
        assert_eq!(flow(base(), base()), 0.0);
        // Size added at the bid, then the same size removed.
        assert_eq!(flow(base(), book((100.0, 7.0), (101.0, 4.0))), 2.0);
        assert_eq!(flow(base(), book((100.0, 3.0), (101.0, 4.0))), -2.0);
        // Size added at the ask is supply.
        assert_eq!(flow(base(), book((100.0, 5.0), (101.0, 9.0))), -5.0);
        // A better bid counts in full; a lost bid removes its whole queue.
        assert_eq!(flow(base(), book((100.5, 3.0), (101.0, 4.0))), 3.0);
        assert_eq!(flow(base(), book((99.0, 8.0), (101.0, 4.0))), -5.0);
        // A cleared ask is demand; a lower ask is new supply.
        assert_eq!(flow(base(), book((100.0, 5.0), (102.0, 6.0))), 4.0);
        assert_eq!(flow(base(), book((100.0, 5.0), (100.5, 6.0))), -6.0);
    }

    #[test]
    fn flow_sums_per_bucket_and_is_not_carried_forward_or_across_gaps() {
        let mut indicators =
            HeatmapIndicators::new(HeatmapIndicatorConfig::default(), Venue::Binance);
        let tick = MinTicksize::new(0);
        let push = |indicators: &mut HeatmapIndicators, time, bid_qty| {
            indicators.ingest_order_flow(
                &book((100.0, bid_qty), (101.0, 4.0)),
                UnixMs::new(time),
                INTERVAL,
                Price::min_tick_units(MinTicksize::new(0)),
            );
        };
        push(&mut indicators, 1_000, 5.0);
        push(&mut indicators, 1_010, 6.0);
        push(&mut indicators, 1_020, 9.0);
        indicators.interrupt_order_flow();
        push(&mut indicators, 1_300, 50.0);

        let values: Vec<_> = indicators
            .samples(
                HeatmapPanel::OrderFlowImbalance,
                tick,
                UnixMs::new(1_000),
                UnixMs::new(1_300),
                100,
            )
            .map(|(_, value)| match value {
                Some(IndicatorValues::OrderFlowImbalance(value)) => Some(value),
                _ => None,
            })
            .collect();
        // The gap starts in bucket 1000, so its partial sum is not shown.
        assert_eq!(values, [None, None, None, None]);
        let at = |time| {
            indicators.value_at(
                HeatmapPanel::OrderFlowImbalance,
                tick,
                UnixMs::new(time),
                100,
            )
        };
        assert!(at(1_050).is_none());
        assert!(at(1_150).is_none());
    }

    #[test]
    fn flow_is_summed_per_bucket_from_book_to_book() {
        let mut indicators =
            HeatmapIndicators::new(HeatmapIndicatorConfig::default(), Venue::Binance);
        let tick = Price::min_tick_units(MinTicksize::new(0));
        let push = |indicators: &mut HeatmapIndicators, time, bid, ask| {
            indicators.ingest_order_flow(&book(bid, ask), UnixMs::new(time), INTERVAL, tick);
        };
        let value = |indicators: &HeatmapIndicators, time| match indicators.value_at(
            HeatmapPanel::OrderFlowImbalance,
            MinTicksize::new(0),
            UnixMs::new(time),
            100,
        ) {
            Some(IndicatorValues::OrderFlowImbalance(value)) => Some(value),
            _ => None,
        };

        push(&mut indicators, 1_000, (100.0, 10.0), (100.1, 10.0));
        push(&mut indicators, 1_100, (100.0, 15.0), (100.1, 10.0));
        push(&mut indicators, 1_200, (100.1, 5.0), (100.2, 10.0));
        assert_eq!(value(&indicators, 1_100), Some(5.0));
        assert_eq!(value(&indicators, 1_200), Some(15.0));

        let mut same_bucket =
            HeatmapIndicators::new(HeatmapIndicatorConfig::default(), Venue::Binance);
        push(&mut same_bucket, 1_000, (100.0, 10.0), (100.1, 10.0));
        push(&mut same_bucket, 1_010, (100.0, 15.0), (100.1, 10.0));
        push(&mut same_bucket, 1_020, (100.1, 5.0), (100.2, 10.0));
        assert_eq!(value(&same_bucket, 1_000), Some(20.0));
    }

    #[test]
    fn a_gap_inside_a_bucket_leaves_that_bucket_without_a_value() {
        let tick = Price::min_tick_units(MinTicksize::new(0));
        let run = |interrupts: usize| {
            let mut indicators =
                HeatmapIndicators::new(HeatmapIndicatorConfig::default(), Venue::Binance);
            let push = |indicators: &mut HeatmapIndicators, time, bid_qty| {
                indicators.ingest_order_flow(
                    &book((100.0, bid_qty), (101.0, 4.0)),
                    UnixMs::new(time),
                    INTERVAL,
                    tick,
                );
            };
            push(&mut indicators, 1_000, 5.0);
            push(&mut indicators, 1_010, 6.0);
            for _ in 0..interrupts {
                indicators.interrupt_order_flow();
            }
            push(&mut indicators, 1_050, 9.0);
            push(&mut indicators, 1_110, 12.0);
            let value = |time| match indicators.value_at(
                HeatmapPanel::OrderFlowImbalance,
                MinTicksize::new(0),
                UnixMs::new(time),
                100,
            ) {
                Some(IndicatorValues::OrderFlowImbalance(value)) => Some(value),
                _ => None,
            };
            (value(1_000), value(1_050), value(1_110))
        };

        // The gap started and ended in bucket 1000, so it stays gapped.
        // Bucket 1100 starts after the gap and is normal: +3 from 9 to 12.
        assert_eq!(run(1), (None, None, Some(3.0)));
        // Two interrupts in a row are the same as one.
        assert_eq!(run(2), run(1));
    }

    #[test]
    fn layouts_saved_with_three_panel_weights_still_load() {
        let config: HeatmapIndicatorConfig =
            serde_json::from_str(r#"{"panel_weights":[60.0,20.0,20.0]}"#).expect("old layout");
        assert_eq!(
            config.panel_weights,
            [60.0, 20.0, 20.0, 15.0, 15.0, 15.0, 15.0]
        );
    }
}

#[cfg(test)]
mod liquidity_panel_tests {
    use super::*;

    const INTERVAL: Timeframe = Timeframe::MS100;

    fn book(bid_qty: f64) -> Depth {
        let level = |price, qty| (Price::from_f64(price), Qty::from_f64(qty));
        Depth {
            bids: BTreeMap::from([level(9_990.0, 1.0), level(10_000.0, bid_qty)]),
            asks: BTreeMap::from([level(10_001.0, 1.0), level(10_012.0, 1.0)]),
        }
    }

    fn at(indicators: &HeatmapIndicators, kind: HeatmapPanel, time: u64) -> Option<f64> {
        indicators
            .value_at(kind, MinTicksize::new(0), UnixMs::new(time), 100)
            .and_then(IndicatorValues::signed)
    }

    #[test]
    fn multi_level_ofi_skips_the_first_book_after_a_gap() {
        let config = HeatmapIndicatorConfig {
            ofi_levels: OfiLevels::One,
            ..Default::default()
        };
        let mut indicators = HeatmapIndicators::new(config, Venue::Binance);
        let tick = Price::min_tick_units(MinTicksize::new(0));
        let push = |indicators: &mut HeatmapIndicators, time, qty| {
            indicators.ingest_order_flow(&book(qty), UnixMs::new(time), INTERVAL, tick);
        };
        push(&mut indicators, 1_000, 1.0);
        push(&mut indicators, 1_100, 3.0);
        indicators.interrupt_order_flow();
        push(&mut indicators, 1_200, 50.0);

        let kind = HeatmapPanel::MultiLevelOfi;
        // Bucket 1100 holds the gap, so it has no value.
        assert_eq!(at(&indicators, kind, 1_100), None);
        assert_eq!(at(&indicators, kind, 1_200), None);
        // Too few closed buckets for an impact estimate.
        assert_eq!(at(&indicators, HeatmapPanel::PriceImpact, 1_100), None);
    }

    #[test]
    fn depth_imbalance_is_unknown_where_the_book_stops_short() {
        let mut indicators =
            HeatmapIndicators::new(HeatmapIndicatorConfig::default(), Venue::Binance);
        let kind = HeatmapPanel::DepthImbalance;
        // Only the 10000 bid and the 10001 ask lie within 10 bps of the 10000.5 mid.
        indicators.ingest_depth_imbalance(&book(3.0), UnixMs::new(1_000), INTERVAL);
        assert_eq!(at(&indicators, kind, 1_000), Some(0.5));
        // A book state holds until the next one, unlike a flow sample.
        assert_eq!(at(&indicators, kind, 1_250), Some(0.5));
        let mut shallow = book(3.0);
        shallow.bids.remove(&Price::from_f64(9_990.0));
        indicators.ingest_depth_imbalance(&shallow, UnixMs::new(1_100), INTERVAL);
        assert_eq!(at(&indicators, kind, 1_100), None);
    }

    #[test]
    fn layouts_without_the_new_panels_still_load() {
        let config: HeatmapIndicatorConfig = serde_json::from_str(
            r#"{"order_flow_imbalance":true,"panel_weights":[70.0,15.0,15.0,15.0]}"#,
        )
        .expect("old layout");
        assert!(config.order_flow_imbalance);
        assert!(!config.multi_level_ofi && !config.depth_imbalance && !config.price_impact);
        assert_eq!(config.ofi_levels, OfiLevels::Ten);
    }
}
