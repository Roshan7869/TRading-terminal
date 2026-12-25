use crate::scene::Color;
use crate::types::Value;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The two bar bases understood by the live indicator runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TimeOrTick {
    #[default]
    Time,
    Tick,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TradeAggregate {
    pub buy_qty: f64,
    pub sell_qty: f64,
    pub buy_count: u64,
    pub sell_count: u64,
}

impl TradeAggregate {
    pub fn trade_count(self) -> u64 {
        self.buy_count.saturating_add(self.sell_count)
    }
}

/// Stable metadata shared by all bars for one instrument evaluation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct InstrumentContext {
    pub min_tick: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChartFrame {
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub close: Option<f64>,
    pub volume: Option<f64>,
    /// Bar volume in the base asset: `volume` valued at the bar close when the
    /// feed reports quote value. `None` when the bar has no volume.
    pub base_volume: Option<f64>,
    pub directional_volume_available: bool,
    pub buy_qty: f64,
    pub sell_qty: f64,
    pub trade: Option<TradeAggregate>,
    /// Final confirmed-path bar delta; `None` when no observed trade coverage exists.
    pub delta: Option<f64>,
    /// Intrabar high delta excursion along the arrival-order path; `Some` ONLY
    /// when the arrival path is known AND the bar's signed delta is complete.
    /// Collapsed re-bins and unknown-side volume MUST yield `None`, never a
    /// number that claims to be the true excursion.
    pub delta_high: Option<f64>,
    /// Intrabar low delta excursion along the arrival-order path; `Some` ONLY when the arrival path is known (if extrema were collapsed by a re-bin, MUST be `None`, never a collapsed number).
    pub delta_low: Option<f64>,
    /// `true` when unknown-side volume made signed delta incomplete.
    pub delta_incomplete: bool,
    /// `true` when at least one observed trade event exists; `false` indicates missing coverage, distinct from an observed zero delta.
    pub delta_coverage: bool,
    /// Per-bar trade-weighted VWAP (`S1 / W`) accumulated from exact bar trades;
    /// `None` when `W == 0` or trade data is disabled.
    /// Anchor is explicitly per-bar; see `session_vwap` for the session anchor.
    pub vwap: Option<f64>,
    /// Upper 1-σ band (`vwap + σ`, population std dev); `Some` ONLY when
    /// `W > 0`, trade data is enabled, and the bar's trade moments are complete
    /// (`!vwap_incomplete`). Incomplete bars MUST yield `None`, never a number
    /// that claims to be an exact band.
    pub vwap_upper: Option<f64>,
    /// Lower 1-σ band (`vwap - σ`, population std dev); `Some` ONLY when
    /// `W > 0`, trade data is enabled, and the bar's trade moments are complete
    /// (`!vwap_incomplete`).
    pub vwap_lower: Option<f64>,
    /// `true` when rejected, saturated, or unknown-side trade events made the
    /// bar's trade moments incomplete.
    pub vwap_incomplete: bool,
    /// `true` when positive trade quantity (`W > 0`) was observed for this bar; `false` indicates missing coverage.
    pub vwap_coverage: bool,
    /// Venue-session cumulative trade-weighted VWAP (`S1 / W` over all bars in
    /// the current venue session up to and including this bar); `None` when
    /// the session has no observed trade quantity yet (`W == 0`) or trade
    /// data is disabled. Resets at the venue session boundary (the series'
    /// session definition, `floor_to(D1)` of the venue calendar), never at
    /// local machine midnight.
    pub session_vwap: Option<f64>,
    /// Upper 1-σ band (`session_vwap + σ`, population std dev over the
    /// session moments); `Some` ONLY when session `W > 0`, trade data is
    /// enabled, and no bar in the session so far is incomplete
    /// (`!session_vwap_incomplete`).
    pub session_vwap_upper: Option<f64>,
    /// Lower 1-σ band (`session_vwap - σ`, population std dev over the
    /// session moments); `Some` ONLY under the same conditions as
    /// `session_vwap_upper`.
    pub session_vwap_lower: Option<f64>,
    /// `true` when any bar in the current venue session up to and including
    /// this bar had rejected, saturated, or unknown-side trade events.
    /// Resets with the session moments at the venue session boundary.
    pub session_vwap_incomplete: bool,
    /// `true` when positive trade quantity was observed in the current
    /// venue session up to and including this bar; `false` indicates the
    /// session has no coverage yet (e.g. its first bar had no trades).
    pub session_vwap_coverage: bool,
}

impl ChartFrame {
    pub fn to_value(&self) -> Value {
        let mut fields = std::collections::BTreeMap::new();
        fields.insert("open".to_owned(), optional_float(self.open));
        fields.insert("high".to_owned(), optional_float(self.high));
        fields.insert("low".to_owned(), optional_float(self.low));
        fields.insert("close".to_owned(), optional_float(self.close));
        fields.insert("volume".to_owned(), optional_float(self.volume));
        fields.insert("base_volume".to_owned(), optional_float(self.base_volume));
        fields.insert(
            "directional_volume_available".to_owned(),
            Value::Bool(self.directional_volume_available),
        );
        fields.insert(
            "buy_qty".to_owned(),
            directional_float(self.directional_volume_available, self.buy_qty),
        );
        fields.insert(
            "sell_qty".to_owned(),
            directional_float(self.directional_volume_available, self.sell_qty),
        );
        fields.insert("trade".to_owned(), trade_value(self.trade));
        fields.insert("delta".to_owned(), optional_float(self.delta));
        fields.insert("delta_high".to_owned(), optional_float(self.delta_high));
        fields.insert("delta_low".to_owned(), optional_float(self.delta_low));
        fields.insert(
            "delta_incomplete".to_owned(),
            Value::Bool(self.delta_incomplete),
        );
        fields.insert(
            "delta_coverage".to_owned(),
            Value::Bool(self.delta_coverage),
        );
        fields.insert("vwap".to_owned(), optional_float(self.vwap));
        fields.insert("vwap_upper".to_owned(), optional_float(self.vwap_upper));
        fields.insert("vwap_lower".to_owned(), optional_float(self.vwap_lower));
        fields.insert(
            "vwap_incomplete".to_owned(),
            Value::Bool(self.vwap_incomplete),
        );
        fields.insert("vwap_coverage".to_owned(), Value::Bool(self.vwap_coverage));
        fields.insert("session_vwap".to_owned(), optional_float(self.session_vwap));
        fields.insert(
            "session_vwap_upper".to_owned(),
            optional_float(self.session_vwap_upper),
        );
        fields.insert(
            "session_vwap_lower".to_owned(),
            optional_float(self.session_vwap_lower),
        );
        fields.insert(
            "session_vwap_incomplete".to_owned(),
            Value::Bool(self.session_vwap_incomplete),
        );
        fields.insert(
            "session_vwap_coverage".to_owned(),
            Value::Bool(self.session_vwap_coverage),
        );
        Value::Record(fields)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameField {
    ChartTime,
    ChartOpen,
    ChartHigh,
    ChartLow,
    ChartClose,
    ChartHl2,
    ChartHlc3,
    ChartOhlc4,
    ChartHlcc4,
    ChartVolume,
    ChartBaseVolume,
    ChartDirectionalVolumeAvailable,
    ChartBuyQty,
    ChartSellQty,
    ChartTrade,
    ChartTradeAvailable,
    ChartTradeBuyQty,
    ChartTradeSellQty,
    ChartTradeBuyCount,
    ChartTradeSellCount,
    ChartTradeCount,
    ChartDelta,
    ChartDeltaHigh,
    ChartDeltaLow,
    ChartDeltaIncomplete,
    ChartDeltaCoverage,
    ChartVwap,
    ChartVwapUpper,
    ChartVwapLower,
    ChartVwapIncomplete,
    ChartVwapCoverage,
    ChartSessionVwap,
    ChartSessionVwapUpper,
    ChartSessionVwapLower,
    ChartSessionVwapIncomplete,
    ChartSessionVwapCoverage,
    InstrumentMinTick,
    OpenInterest,
    Chart,
}

/// Standard chart-derived numeric sources exposed by `input.source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseSeriesSource {
    Open,
    High,
    Low,
    Close,
    Hl2,
    Hlc3,
    Ohlc4,
    Hlcc4,
}

impl BaseSeriesSource {
    pub const ALL: [Self; 8] = [
        Self::Open,
        Self::High,
        Self::Low,
        Self::Close,
        Self::Hl2,
        Self::Hlc3,
        Self::Ohlc4,
        Self::Hlcc4,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::High => "High",
            Self::Low => "Low",
            Self::Close => "Close",
            Self::Hl2 => "(H + L)/2",
            Self::Hlc3 => "(H + L + C)/3",
            Self::Ohlc4 => "(O + H + L + C)/4",
            Self::Hlcc4 => "(H + L + C + C)/4",
        }
    }

    pub fn value(self, frame: &IndicatorFrame) -> Option<f64> {
        let finite = |value: Option<f64>| value.filter(|value| value.is_finite());
        let average = |values: &[Option<f64>]| {
            let sum = values
                .iter()
                .try_fold(0.0, |sum, value| Some(sum + finite(*value)?))?;
            Some(sum / values.len() as f64).filter(|value| value.is_finite())
        };

        match self {
            Self::Open => finite(frame.chart.open),
            Self::High => finite(frame.chart.high),
            Self::Low => finite(frame.chart.low),
            Self::Close => finite(frame.chart.close),
            Self::Hl2 => average(&[frame.chart.high, frame.chart.low]),
            Self::Hlc3 => average(&[frame.chart.high, frame.chart.low, frame.chart.close]),
            Self::Ohlc4 => average(&[
                frame.chart.open,
                frame.chart.high,
                frame.chart.low,
                frame.chart.close,
            ]),
            Self::Hlcc4 => average(&[
                frame.chart.high,
                frame.chart.low,
                frame.chart.close,
                frame.chart.close,
            ]),
        }
    }
}

impl FrameField {
    pub const fn source_input_label(self) -> Option<&'static str> {
        match self {
            Self::ChartOpen => Some(BaseSeriesSource::Open.label()),
            Self::ChartHigh => Some(BaseSeriesSource::High.label()),
            Self::ChartLow => Some(BaseSeriesSource::Low.label()),
            Self::ChartClose => Some(BaseSeriesSource::Close.label()),
            Self::ChartHl2 => Some(BaseSeriesSource::Hl2.label()),
            Self::ChartHlc3 => Some(BaseSeriesSource::Hlc3.label()),
            Self::ChartOhlc4 => Some(BaseSeriesSource::Ohlc4.label()),
            Self::ChartHlcc4 => Some(BaseSeriesSource::Hlcc4.label()),
            Self::ChartVolume => Some("Volume"),
            Self::ChartBaseVolume => Some("Base volume"),
            Self::OpenInterest => Some("Open interest"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SeriesInputValue {
    Default,
    Base(BaseSeriesSource),
    Value(Option<f64>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndicatorFrame {
    pub index: usize,
    pub time: i64,
    pub basis: TimeOrTick,
    pub instrument: InstrumentContext,
    pub chart: ChartFrame,
    pub open_interest: Option<f64>,
    pub series_inputs: Arc<[SeriesInputValue]>,
}

impl IndicatorFrame {
    pub(crate) fn primary_value(&self, field: FrameField) -> Value {
        match field {
            FrameField::ChartTime => Value::Int(self.time),
            FrameField::ChartOpen => optional_float(self.chart.open),
            FrameField::ChartHigh => optional_float(self.chart.high),
            FrameField::ChartLow => optional_float(self.chart.low),
            FrameField::ChartClose => optional_float(self.chart.close),
            FrameField::ChartHl2 => BaseSeriesSource::Hl2
                .value(self)
                .map_or(Value::Na, Value::Float),
            FrameField::ChartHlc3 => BaseSeriesSource::Hlc3
                .value(self)
                .map_or(Value::Na, Value::Float),
            FrameField::ChartOhlc4 => BaseSeriesSource::Ohlc4
                .value(self)
                .map_or(Value::Na, Value::Float),
            FrameField::ChartHlcc4 => BaseSeriesSource::Hlcc4
                .value(self)
                .map_or(Value::Na, Value::Float),
            FrameField::ChartVolume => optional_float(self.chart.volume),
            FrameField::ChartBaseVolume => optional_float(self.chart.base_volume),
            FrameField::ChartDirectionalVolumeAvailable => {
                Value::Bool(self.chart.directional_volume_available)
            }
            FrameField::ChartBuyQty => {
                directional_float(self.chart.directional_volume_available, self.chart.buy_qty)
            }
            FrameField::ChartSellQty => {
                directional_float(self.chart.directional_volume_available, self.chart.sell_qty)
            }
            FrameField::ChartTrade => trade_value(self.chart.trade),
            FrameField::ChartTradeAvailable => Value::Bool(self.chart.trade.is_some()),
            FrameField::ChartTradeBuyQty => trade_float(self.chart.trade, |trade| trade.buy_qty),
            FrameField::ChartTradeSellQty => trade_float(self.chart.trade, |trade| trade.sell_qty),
            FrameField::ChartTradeBuyCount => trade_int(self.chart.trade, |trade| trade.buy_count),
            FrameField::ChartTradeSellCount => {
                trade_int(self.chart.trade, |trade| trade.sell_count)
            }
            FrameField::ChartTradeCount => trade_int(self.chart.trade, TradeAggregate::trade_count),
            FrameField::ChartDelta => optional_float(self.chart.delta),
            FrameField::ChartDeltaHigh => optional_float(self.chart.delta_high),
            FrameField::ChartDeltaLow => optional_float(self.chart.delta_low),
            FrameField::ChartDeltaIncomplete => Value::Bool(self.chart.delta_incomplete),
            FrameField::ChartDeltaCoverage => Value::Bool(self.chart.delta_coverage),
            FrameField::ChartVwap => optional_float(self.chart.vwap),
            FrameField::ChartVwapUpper => optional_float(self.chart.vwap_upper),
            FrameField::ChartVwapLower => optional_float(self.chart.vwap_lower),
            FrameField::ChartVwapIncomplete => Value::Bool(self.chart.vwap_incomplete),
            FrameField::ChartVwapCoverage => Value::Bool(self.chart.vwap_coverage),
            FrameField::ChartSessionVwap => optional_float(self.chart.session_vwap),
            FrameField::ChartSessionVwapUpper => optional_float(self.chart.session_vwap_upper),
            FrameField::ChartSessionVwapLower => optional_float(self.chart.session_vwap_lower),
            FrameField::ChartSessionVwapIncomplete => {
                Value::Bool(self.chart.session_vwap_incomplete)
            }
            FrameField::ChartSessionVwapCoverage => Value::Bool(self.chart.session_vwap_coverage),
            FrameField::InstrumentMinTick => optional_float(self.instrument.min_tick),
            FrameField::OpenInterest => optional_float(self.open_interest),
            FrameField::Chart => self.chart.to_value(),
        }
    }

    pub fn field(&self, field: FrameField) -> Value {
        self.primary_value(field)
    }

    pub fn series_input(&self, slot: usize) -> SeriesInputValue {
        self.series_inputs
            .get(slot)
            .cloned()
            .unwrap_or(SeriesInputValue::Default)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlotOutput {
    pub id: String,
    pub value: Value,
    pub color: Option<Color>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MarkerOutput {
    pub id: String,
    pub value: Option<f64>,
    pub color: Option<Color>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SegmentOutput {
    pub id: String,
    pub start_index: usize,
    pub start_value: Option<f64>,
    pub end_index: usize,
    pub end_value: Option<f64>,
    pub color: Option<Color>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HorizontalLevelOutput {
    pub id: String,
    pub value: Option<f64>,
    pub color: Option<Color>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OhlcOutput {
    pub id: String,
    pub open: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub close: Option<f64>,
    pub color: Option<Color>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RangeOutput {
    pub id: String,
    pub upper: Option<f64>,
    pub lower: Option<f64>,
    pub color: Option<Color>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegionOutput {
    pub id: String,
    pub key: i64,
    pub left_index: usize,
    pub right_index: usize,
    pub upper: f64,
    pub lower: f64,
    pub border_color: Option<Color>,
    pub fill_color: Option<Color>,
    pub border_color_slot: Option<String>,
    pub fill_color_slot: Option<String>,
    pub extend_right: bool,
    pub width: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RegionUpdate {
    Upsert(RegionOutput),
    Remove { id: String, key: i64 },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameOutput {
    pub index: usize,
    pub time: i64,
    pub plots: Arc<[PlotOutput]>,
    pub markers: Arc<[MarkerOutput]>,
    pub segments: Arc<[SegmentOutput]>,
    pub levels: Arc<[HorizontalLevelOutput]>,
    pub ohlc: Arc<[OhlcOutput]>,
    pub ranges: Arc<[RangeOutput]>,
    pub regions: Arc<[RegionOutput]>,
    pub region_updates: Arc<[RegionUpdate]>,
}

fn optional_float(value: Option<f64>) -> Value {
    value.map_or(Value::Na, Value::Float)
}

fn directional_float(available: bool, value: f64) -> Value {
    if available {
        Value::Float(value)
    } else {
        Value::Na
    }
}

fn trade_float(trade: Option<TradeAggregate>, value: impl FnOnce(TradeAggregate) -> f64) -> Value {
    trade.map_or(Value::Na, |trade| Value::Float(value(trade)))
}

fn trade_int(trade: Option<TradeAggregate>, value: impl FnOnce(TradeAggregate) -> u64) -> Value {
    trade.map_or(Value::Na, |trade| Value::Int(value(trade) as i64))
}

fn trade_value(trade: Option<TradeAggregate>) -> Value {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("available".to_owned(), Value::Bool(trade.is_some()));
    fields.insert(
        "buy_qty".to_owned(),
        trade_float(trade, |trade| trade.buy_qty),
    );
    fields.insert(
        "sell_qty".to_owned(),
        trade_float(trade, |trade| trade.sell_qty),
    );
    fields.insert(
        "buy_count".to_owned(),
        trade_int(trade, |trade| trade.buy_count),
    );
    fields.insert(
        "sell_count".to_owned(),
        trade_int(trade, |trade| trade.sell_count),
    );
    fields.insert(
        "count".to_owned(),
        trade_int(trade, TradeAggregate::trade_count),
    );
    Value::Record(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record_field<'a>(value: &'a Value, name: &str) -> &'a Value {
        match value {
            Value::Record(fields) => fields.get(name).expect("expected record field"),
            other => panic!("expected Value::Record, got {other:?}"),
        }
    }

    #[test]
    fn chart_frame_delta_ordered_coverage_exposes_numeric_values() {
        let frame = ChartFrame {
            delta: Some(-1.0),
            delta_high: Some(5.0),
            delta_low: Some(-3.0),
            delta_incomplete: false,
            delta_coverage: true,
            ..Default::default()
        };
        let value = frame.to_value();

        assert_eq!(record_field(&value, "delta"), &Value::Float(-1.0));
        assert_eq!(record_field(&value, "delta_high"), &Value::Float(5.0));
        assert_eq!(record_field(&value, "delta_low"), &Value::Float(-3.0));
        assert_eq!(
            record_field(&value, "delta_incomplete"),
            &Value::Bool(false)
        );
        assert_eq!(record_field(&value, "delta_coverage"), &Value::Bool(true));
    }

    #[test]
    fn chart_frame_delta_without_coverage_exposes_na_values() {
        let frame = ChartFrame::default();
        let value = frame.to_value();

        assert_eq!(record_field(&value, "delta"), &Value::Na);
        assert_eq!(record_field(&value, "delta_high"), &Value::Na);
        assert_eq!(record_field(&value, "delta_low"), &Value::Na);
        assert_eq!(
            record_field(&value, "delta_incomplete"),
            &Value::Bool(false)
        );
        assert_eq!(record_field(&value, "delta_coverage"), &Value::Bool(false));
    }

    #[test]
    fn chart_frame_delta_collapsed_path_exposes_na_extrema() {
        let frame = ChartFrame {
            delta: Some(2.5),
            delta_high: None,
            delta_low: None,
            delta_incomplete: false,
            delta_coverage: true,
            ..Default::default()
        };
        let value = frame.to_value();

        assert_eq!(record_field(&value, "delta"), &Value::Float(2.5));
        assert_eq!(record_field(&value, "delta_high"), &Value::Na);
        assert_eq!(record_field(&value, "delta_low"), &Value::Na);
        assert_eq!(record_field(&value, "delta_coverage"), &Value::Bool(true));
    }

    #[test]
    fn chart_frame_delta_incomplete_round_trips_as_bool_true() {
        // Producer contract: an incomplete bar keeps numeric final delta but
        // suppresses extrema (confirmed-path excursions are not true extremes).
        let frame = ChartFrame {
            delta: Some(0.0),
            delta_high: None,
            delta_low: None,
            delta_incomplete: true,
            delta_coverage: true,
            ..Default::default()
        };
        let value = frame.to_value();

        assert_eq!(record_field(&value, "delta_incomplete"), &Value::Bool(true));
        assert_eq!(record_field(&value, "delta"), &Value::Float(0.0));
        assert_eq!(record_field(&value, "delta_high"), &Value::Na);
        assert_eq!(record_field(&value, "delta_low"), &Value::Na);
        assert_eq!(record_field(&value, "delta_coverage"), &Value::Bool(true));
    }

    #[test]
    fn chart_frame_base_volume_exposes_float_or_na() {
        let with_volume = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame {
                volume: Some(704.0),
                base_volume: Some(6.5),
                ..Default::default()
            },
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = with_volume.chart.to_value();

        assert_eq!(record_field(&value, "base_volume"), &Value::Float(6.5));
        assert_eq!(
            with_volume.field(FrameField::ChartBaseVolume),
            Value::Float(6.5)
        );

        let without = IndicatorFrame {
            chart: ChartFrame::default(),
            ..with_volume
        };
        let value = without.chart.to_value();

        assert_eq!(record_field(&value, "base_volume"), &Value::Na);
        assert_eq!(without.field(FrameField::ChartBaseVolume), Value::Na);
    }

    #[test]
    fn chart_frame_vwap_without_coverage_exposes_na_values() {
        let frame = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame::default(),
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = frame.chart.to_value();

        assert_eq!(record_field(&value, "vwap"), &Value::Na);
        assert_eq!(record_field(&value, "vwap_upper"), &Value::Na);
        assert_eq!(record_field(&value, "vwap_lower"), &Value::Na);
        assert_eq!(record_field(&value, "vwap_incomplete"), &Value::Bool(false));
        assert_eq!(record_field(&value, "vwap_coverage"), &Value::Bool(false));
        assert_eq!(frame.field(FrameField::ChartVwap), Value::Na);
        assert_eq!(frame.field(FrameField::ChartVwapUpper), Value::Na);
        assert_eq!(frame.field(FrameField::ChartVwapLower), Value::Na);
        assert_eq!(
            frame.field(FrameField::ChartVwapIncomplete),
            Value::Bool(false)
        );
        assert_eq!(
            frame.field(FrameField::ChartVwapCoverage),
            Value::Bool(false)
        );
    }

    #[test]
    fn chart_frame_vwap_with_coverage_exposes_numeric_values() {
        let frame = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame {
                vwap: Some(100.5),
                vwap_upper: Some(101.5),
                vwap_lower: Some(99.5),
                vwap_incomplete: false,
                vwap_coverage: true,
                ..Default::default()
            },
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = frame.chart.to_value();

        assert_eq!(record_field(&value, "vwap"), &Value::Float(100.5));
        assert_eq!(record_field(&value, "vwap_upper"), &Value::Float(101.5));
        assert_eq!(record_field(&value, "vwap_lower"), &Value::Float(99.5));
        assert_eq!(record_field(&value, "vwap_incomplete"), &Value::Bool(false));
        assert_eq!(record_field(&value, "vwap_coverage"), &Value::Bool(true));
        assert_eq!(frame.field(FrameField::ChartVwap), Value::Float(100.5));
        assert_eq!(frame.field(FrameField::ChartVwapUpper), Value::Float(101.5));
        assert_eq!(frame.field(FrameField::ChartVwapLower), Value::Float(99.5));
        assert_eq!(
            frame.field(FrameField::ChartVwapIncomplete),
            Value::Bool(false)
        );
        assert_eq!(
            frame.field(FrameField::ChartVwapCoverage),
            Value::Bool(true)
        );
    }

    #[test]
    fn chart_frame_vwap_incomplete_round_trips_as_bool_true() {
        let frame = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame {
                vwap: Some(100.5),
                vwap_upper: None,
                vwap_lower: None,
                vwap_incomplete: true,
                vwap_coverage: true,
                ..Default::default()
            },
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = frame.chart.to_value();

        assert_eq!(record_field(&value, "vwap"), &Value::Float(100.5));
        assert_eq!(record_field(&value, "vwap_upper"), &Value::Na);
        assert_eq!(record_field(&value, "vwap_lower"), &Value::Na);
        assert_eq!(record_field(&value, "vwap_incomplete"), &Value::Bool(true));
        assert_eq!(record_field(&value, "vwap_coverage"), &Value::Bool(true));
        assert_eq!(frame.field(FrameField::ChartVwap), Value::Float(100.5));
        assert_eq!(frame.field(FrameField::ChartVwapUpper), Value::Na);
        assert_eq!(frame.field(FrameField::ChartVwapLower), Value::Na);
        assert_eq!(
            frame.field(FrameField::ChartVwapIncomplete),
            Value::Bool(true)
        );
        assert_eq!(
            frame.field(FrameField::ChartVwapCoverage),
            Value::Bool(true)
        );
    }

    #[test]
    fn chart_frame_session_vwap_without_coverage_exposes_na_values() {
        let frame = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame::default(),
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = frame.chart.to_value();

        assert_eq!(record_field(&value, "session_vwap"), &Value::Na);
        assert_eq!(record_field(&value, "session_vwap_upper"), &Value::Na);
        assert_eq!(record_field(&value, "session_vwap_lower"), &Value::Na);
        assert_eq!(
            record_field(&value, "session_vwap_incomplete"),
            &Value::Bool(false)
        );
        assert_eq!(
            record_field(&value, "session_vwap_coverage"),
            &Value::Bool(false)
        );
        assert_eq!(frame.field(FrameField::ChartSessionVwap), Value::Na);
        assert_eq!(frame.field(FrameField::ChartSessionVwapUpper), Value::Na);
        assert_eq!(frame.field(FrameField::ChartSessionVwapLower), Value::Na);
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapIncomplete),
            Value::Bool(false)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapCoverage),
            Value::Bool(false)
        );
    }

    #[test]
    fn chart_frame_session_vwap_with_coverage_exposes_numeric_values() {
        let frame = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame {
                session_vwap: Some(101.0),
                session_vwap_upper: Some(102.0),
                session_vwap_lower: Some(100.0),
                session_vwap_incomplete: false,
                session_vwap_coverage: true,
                ..Default::default()
            },
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = frame.chart.to_value();

        assert_eq!(record_field(&value, "session_vwap"), &Value::Float(101.0));
        assert_eq!(
            record_field(&value, "session_vwap_upper"),
            &Value::Float(102.0)
        );
        assert_eq!(
            record_field(&value, "session_vwap_lower"),
            &Value::Float(100.0)
        );
        assert_eq!(
            record_field(&value, "session_vwap_incomplete"),
            &Value::Bool(false)
        );
        assert_eq!(
            record_field(&value, "session_vwap_coverage"),
            &Value::Bool(true)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwap),
            Value::Float(101.0)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapUpper),
            Value::Float(102.0)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapLower),
            Value::Float(100.0)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapIncomplete),
            Value::Bool(false)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapCoverage),
            Value::Bool(true)
        );
    }

    #[test]
    fn chart_frame_session_vwap_incomplete_suppresses_bands() {
        let frame = IndicatorFrame {
            index: 0,
            time: 60_000,
            basis: TimeOrTick::Time,
            instrument: InstrumentContext::default(),
            chart: ChartFrame {
                session_vwap: Some(101.0),
                session_vwap_upper: None,
                session_vwap_lower: None,
                session_vwap_incomplete: true,
                session_vwap_coverage: true,
                ..Default::default()
            },
            open_interest: None,
            series_inputs: Arc::from([]),
        };
        let value = frame.chart.to_value();

        assert_eq!(record_field(&value, "session_vwap"), &Value::Float(101.0));
        assert_eq!(record_field(&value, "session_vwap_upper"), &Value::Na);
        assert_eq!(record_field(&value, "session_vwap_lower"), &Value::Na);
        assert_eq!(
            record_field(&value, "session_vwap_incomplete"),
            &Value::Bool(true)
        );
        assert_eq!(
            record_field(&value, "session_vwap_coverage"),
            &Value::Bool(true)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwap),
            Value::Float(101.0)
        );
        assert_eq!(frame.field(FrameField::ChartSessionVwapUpper), Value::Na);
        assert_eq!(frame.field(FrameField::ChartSessionVwapLower), Value::Na);
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapIncomplete),
            Value::Bool(true)
        );
        assert_eq!(
            frame.field(FrameField::ChartSessionVwapCoverage),
            Value::Bool(true)
        );
    }
}
