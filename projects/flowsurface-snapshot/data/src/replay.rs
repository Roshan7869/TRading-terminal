use crate::chart::Basis;
use crate::chart::kline::series::{KlineSeries, SeriesColor};
use crate::panel::ladder::{
    BookChangeStatus, ChaseTracker, GroupedDepth, InferredBookTracker, Side, TradeStore,
};
use crate::scanner::{
    BarStatus, FeedStepResult, HardenedScanner, OrderBlockConfig, OrderBlockScanner, ScannerBar,
    ScannerFeedBar, SeriesZoneScan, closed_bar_count_in_series,
};
use exchange::{
    InstrumentId, Kline, SessionTag, TickLotUnits, TickerInfo, Timeframe, Trade, UnixMs,
    UpdateCoverage, UpdateMeta, Volume,
    adapter::{Event, StreamKind},
    depth::Depth,
    unit::{
        Price, PriceStep, Qty,
        qty::{SizeUnit, volume_size_unit},
    },
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{self, Display, Formatter};
use std::io::{BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::time::Duration;

/// Current replay recording schema version.
pub const REPLAY_SCHEMA_VERSION: u32 = 1;

/// Data fidelity / coverage profile of a recorded replay segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HistoryKind {
    /// Full L2 depth snapshots/deltas, trades, and optional bars.
    FullDepthAndTrades,
    /// Trades and OHLCV bars without order-book depth.
    TradesAndBars,
    /// Historical OHLCV bars only; order-book depth reconstruction is disabled.
    BarOnly,
}

impl HistoryKind {
    pub const fn supports_depth(self) -> bool {
        matches!(self, Self::FullDepthAndTrades)
    }

    pub const fn supports_trades(self) -> bool {
        matches!(self, Self::FullDepthAndTrades | Self::TradesAndBars)
    }

    pub const fn is_bar_only(self) -> bool {
        matches!(self, Self::BarOnly)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::FullDepthAndTrades => "full-depth-and-trades",
            Self::TradesAndBars => "trades-and-bars",
            Self::BarOnly => "bar-only",
        }
    }
}

impl Display for HistoryKind {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Explicit reason depth reconstruction is disabled during replay.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DepthDisabledReason {
    BarOnlyHistory,
    TradesOnlyHistory,
    NoDepthSnapshotYet,
    DepthGap { marker: GapMarker },
}

impl Display for DepthDisabledReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::BarOnlyHistory => {
                f.write_str("depth reconstruction disabled: bar-only historical data")
            }
            Self::TradesOnlyHistory => {
                f.write_str("depth reconstruction disabled: trades-only historical data")
            }
            Self::NoDepthSnapshotYet => {
                f.write_str("depth reconstruction disabled: awaiting initial depth snapshot")
            }
            Self::DepthGap { marker } => {
                write!(f, "depth reconstruction disabled due to gap: {marker}")
            }
        }
    }
}

/// Visible status of order-book depth reconstruction at a replay point-in-time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DepthReconstructionStatus {
    Available {
        snapshot_sequence: u64,
        last_update_sequence: u64,
        synced: bool,
    },
    Disabled {
        reason: DepthDisabledReason,
    },
}

impl DepthReconstructionStatus {
    pub const fn is_available(&self) -> bool {
        matches!(self, Self::Available { synced: true, .. })
    }

    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled { .. })
    }

    pub fn disabled_reason(&self) -> Option<&DepthDisabledReason> {
        match self {
            Self::Disabled { reason } => Some(reason),
            Self::Available { .. } => None,
        }
    }

    pub fn status_label(&self) -> String {
        match self {
            Self::Available {
                snapshot_sequence,
                last_update_sequence,
                synced,
            } => format!(
                "Depth available (snapshot #{snapshot_sequence}, seq #{last_update_sequence}, synced={synced})"
            ),
            Self::Disabled { reason } => reason.to_string(),
        }
    }
}

/// Classification for recorded or replay-detected stream/segment gaps.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GapReason {
    UpstreamCoverageGap,
    SequenceGap {
        expected: u64,
        found: u64,
    },
    ChecksumMismatch {
        sequence: u64,
        expected: u64,
        actual: u64,
    },
    TruncatedSegment {
        expected_events: u64,
        found_events: u64,
    },
    MissingFooter,
    CorruptRecord {
        line: usize,
        detail: String,
    },
    UnsupportedSchema {
        expected: u32,
        found: u32,
    },
    OrderingViolation {
        detail: String,
    },
}

impl Display for GapReason {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UpstreamCoverageGap => f.write_str("upstream coverage gap"),
            Self::SequenceGap { expected, found } => {
                write!(f, "sequence gap (expected {expected}, found {found})")
            }
            Self::ChecksumMismatch {
                sequence,
                expected,
                actual,
            } => write!(
                f,
                "checksum mismatch at seq {sequence} (expected {expected:#018x}, got {actual:#018x})"
            ),
            Self::TruncatedSegment {
                expected_events,
                found_events,
            } => write!(
                f,
                "truncated segment (expected {expected_events} events, found {found_events})"
            ),
            Self::MissingFooter => f.write_str("truncated segment (missing footer)"),
            Self::CorruptRecord { line, detail } => {
                write!(f, "corrupt record at line {line}: {detail}")
            }
            Self::UnsupportedSchema { expected, found } => {
                write!(
                    f,
                    "unsupported schema version {found} (expected {expected})"
                )
            }
            Self::OrderingViolation { detail } => write!(f, "ordering violation: {detail}"),
        }
    }
}

/// Explicit marker denoting missing, damaged, or non-contiguous replay data.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GapMarker {
    pub segment_id: u64,
    pub instrument: InstrumentId,
    pub from_sequence: Option<u64>,
    pub to_sequence: Option<u64>,
    pub from_availability_time: Option<UnixMs>,
    pub to_availability_time: Option<UnixMs>,
    pub reason: GapReason,
}

impl Display for GapMarker {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "GAP[segment={}, instrument={}, seq={}..{}, reason={}]",
            self.segment_id,
            self.instrument,
            self.from_sequence
                .map_or_else(|| "?".to_string(), |s| s.to_string()),
            self.to_sequence
                .map_or_else(|| "?".to_string(), |s| s.to_string()),
            self.reason
        )
    }
}

/// Canonical serializable depth price level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ReplayDepthLevel {
    pub price: Price,
    pub qty: Qty,
}

impl ReplayDepthLevel {
    pub const fn new(price: Price, qty: Qty) -> Self {
        Self { price, qty }
    }
}

/// Canonical serializable mirror of [`exchange::Volume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplayVolume {
    TotalOnly(Qty),
    BuySell(Qty, Qty),
    Classified {
        native_buy: Qty,
        native_sell: Qty,
        inferred_buy: Qty,
        inferred_sell: Qty,
        unknown: Qty,
    },
}

impl From<Volume> for ReplayVolume {
    fn from(value: Volume) -> Self {
        match value {
            Volume::TotalOnly(qty) => Self::TotalOnly(qty),
            Volume::BuySell(buy, sell) => Self::BuySell(buy, sell),
            Volume::Classified {
                native_buy,
                native_sell,
                inferred_buy,
                inferred_sell,
                unknown,
            } => Self::Classified {
                native_buy,
                native_sell,
                inferred_buy,
                inferred_sell,
                unknown,
            },
        }
    }
}

impl From<ReplayVolume> for Volume {
    fn from(value: ReplayVolume) -> Self {
        match value {
            ReplayVolume::TotalOnly(qty) => Self::TotalOnly(qty),
            ReplayVolume::BuySell(buy, sell) => Self::BuySell(buy, sell),
            ReplayVolume::Classified {
                native_buy,
                native_sell,
                inferred_buy,
                inferred_sell,
                unknown,
            } => Self::Classified {
                native_buy,
                native_sell,
                inferred_buy,
                inferred_sell,
                unknown,
            },
        }
    }
}

/// Canonical serializable mirror of [`exchange::Kline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplayKline {
    pub time: UnixMs,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: ReplayVolume,
}

impl From<Kline> for ReplayKline {
    fn from(value: Kline) -> Self {
        Self {
            time: value.time,
            open: value.open,
            high: value.high,
            low: value.low,
            close: value.close,
            volume: ReplayVolume::from(value.volume),
        }
    }
}

impl From<ReplayKline> for Kline {
    fn from(value: ReplayKline) -> Self {
        Self {
            time: value.time,
            open: value.open,
            high: value.high,
            low: value.low,
            close: value.close,
            volume: Volume::from(value.volume),
        }
    }
}

/// Normalized market event payload recorded for deterministic replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NormalizedEventPayload {
    DepthSnapshot {
        bids: Vec<ReplayDepthLevel>,
        asks: Vec<ReplayDepthLevel>,
    },
    DepthDelta {
        bids: Vec<ReplayDepthLevel>,
        asks: Vec<ReplayDepthLevel>,
    },
    Trade {
        trade: Trade,
    },
    Bar {
        timeframe: Timeframe,
        kline: ReplayKline,
        status: BarStatus,
    },
    Gap {
        marker: GapMarker,
    },
}

/// Canonical normalized event carrying point-in-time `availability_time`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedEvent {
    pub instrument: InstrumentId,
    pub generation: u64,
    pub exchange_time: UnixMs,
    pub arrival_time: Option<UnixMs>,
    /// Causal point-in-time availability timestamp: research and replay may
    /// observe this event only when `as_of >= availability_time`.
    pub availability_time: UnixMs,
    pub source_sequence: Option<u64>,
    pub prev_source_sequence: Option<u64>,
    pub units: TickLotUnits,
    pub session: SessionTag,
    pub coverage: UpdateCoverage,
    pub payload: NormalizedEventPayload,
}

impl NormalizedEvent {
    pub fn depth_snapshot(
        instrument: InstrumentId,
        meta: UpdateMeta,
        depth: &Depth,
        availability_time: Option<UnixMs>,
    ) -> Self {
        let avail = availability_time.unwrap_or_else(|| meta.arrival_time.max(meta.exchange_time));
        Self {
            instrument,
            generation: meta.generation,
            exchange_time: meta.exchange_time,
            arrival_time: Some(meta.arrival_time),
            availability_time: avail,
            source_sequence: meta.source_sequence,
            prev_source_sequence: meta.prev_source_sequence,
            units: meta.units,
            session: SessionTag::from_exchange_time(meta.exchange_time),
            coverage: meta.coverage,
            payload: NormalizedEventPayload::DepthSnapshot {
                bids: canonical_levels_from_map(&depth.bids),
                asks: canonical_levels_from_map(&depth.asks),
            },
        }
    }

    pub fn depth_delta(
        instrument: InstrumentId,
        meta: UpdateMeta,
        bids: impl IntoIterator<Item = (Price, Qty)>,
        asks: impl IntoIterator<Item = (Price, Qty)>,
        availability_time: Option<UnixMs>,
    ) -> Self {
        let avail = availability_time.unwrap_or_else(|| meta.arrival_time.max(meta.exchange_time));
        Self {
            instrument,
            generation: meta.generation,
            exchange_time: meta.exchange_time,
            arrival_time: Some(meta.arrival_time),
            availability_time: avail,
            source_sequence: meta.source_sequence,
            prev_source_sequence: meta.prev_source_sequence,
            units: meta.units,
            session: SessionTag::from_exchange_time(meta.exchange_time),
            coverage: meta.coverage,
            payload: NormalizedEventPayload::DepthDelta {
                bids: canonical_levels_from_iter(bids),
                asks: canonical_levels_from_iter(asks),
            },
        }
    }

    pub fn trade(
        instrument: InstrumentId,
        meta: UpdateMeta,
        trade: Trade,
        availability_time: Option<UnixMs>,
    ) -> Self {
        let avail = availability_time.unwrap_or_else(|| meta.arrival_time.max(trade.time));
        Self {
            instrument,
            generation: meta.generation,
            exchange_time: trade.time,
            arrival_time: Some(meta.arrival_time),
            availability_time: avail,
            source_sequence: meta.source_sequence,
            prev_source_sequence: meta.prev_source_sequence,
            units: meta.units,
            session: SessionTag::from_exchange_time(trade.time),
            coverage: meta.coverage,
            payload: NormalizedEventPayload::Trade { trade },
        }
    }

    fn bar_event(
        instrument: InstrumentId,
        units: TickLotUnits,
        timeframe: Timeframe,
        kline: Kline,
        coverage: UpdateCoverage,
        availability_time: UnixMs,
        status: BarStatus,
    ) -> Self {
        Self {
            instrument,
            generation: 1,
            exchange_time: kline.time,
            arrival_time: None,
            availability_time,
            source_sequence: None,
            prev_source_sequence: None,
            units,
            session: SessionTag::from_exchange_time(kline.time),
            coverage,
            payload: NormalizedEventPayload::Bar {
                timeframe,
                kline: ReplayKline::from(kline),
                status,
            },
        }
    }

    pub fn completed_bar(
        instrument: InstrumentId,
        units: TickLotUnits,
        timeframe: Timeframe,
        kline: Kline,
        coverage: UpdateCoverage,
        availability_time: Option<UnixMs>,
    ) -> Self {
        let close_time = bar_close_time(kline.time, timeframe);
        let avail = availability_time.unwrap_or(close_time);
        Self::bar_event(
            instrument,
            units,
            timeframe,
            kline,
            coverage,
            avail,
            BarStatus::Completed,
        )
    }

    pub fn forming_bar(
        instrument: InstrumentId,
        units: TickLotUnits,
        timeframe: Timeframe,
        kline: Kline,
        coverage: UpdateCoverage,
        availability_time: UnixMs,
    ) -> Self {
        Self::bar_event(
            instrument,
            units,
            timeframe,
            kline,
            coverage,
            availability_time,
            BarStatus::Forming,
        )
    }

    pub fn gap(
        marker: GapMarker,
        units: TickLotUnits,
        exchange_time: UnixMs,
        availability_time: UnixMs,
    ) -> Self {
        Self {
            instrument: marker.instrument,
            generation: 1,
            exchange_time,
            arrival_time: Some(availability_time),
            availability_time,
            source_sequence: marker.to_sequence,
            prev_source_sequence: marker.from_sequence,
            units,
            session: SessionTag::from_exchange_time(exchange_time),
            coverage: UpdateCoverage::Gapped,
            payload: NormalizedEventPayload::Gap { marker },
        }
    }

    /// Normalize an adapter [`Event`] into zero or more replayable events.
    pub fn from_exchange_event(
        event: &Event,
        availability_time: Option<UnixMs>,
    ) -> Result<Vec<Self>, ReplayError> {
        match event {
            Event::Connected(_) | Event::Disconnected(_, _) => Ok(Vec::new()),
            Event::DepthReceived(stream, _, depth, meta) => {
                let instrument = stream.ticker_info().instrument_id();
                Ok(vec![Self::depth_snapshot(
                    instrument,
                    *meta,
                    depth.as_ref(),
                    availability_time,
                )])
            }
            Event::TradesReceived(stream, _, trades, meta) => {
                let instrument = stream.ticker_info().instrument_id();
                Ok(trades
                    .iter()
                    .copied()
                    .map(|trade| Self::trade(instrument, *meta, trade, availability_time))
                    .collect())
            }
            Event::KlineReceived(stream, kline, meta) => {
                let StreamKind::Kline {
                    ticker_info,
                    timeframe,
                } = *stream
                else {
                    return Err(ReplayError::InvalidEvent(
                        "KlineReceived carried non-Kline StreamKind".to_string(),
                    ));
                };
                let instrument = ticker_info.instrument_id();
                let close_time = bar_close_time(kline.time, timeframe);
                let mut bar = if meta.arrival_time >= close_time {
                    let avail =
                        availability_time.unwrap_or_else(|| meta.arrival_time.max(close_time));
                    Self::completed_bar(
                        instrument,
                        meta.units,
                        timeframe,
                        *kline,
                        meta.coverage,
                        Some(avail),
                    )
                } else {
                    let avail = availability_time.unwrap_or_else(|| {
                        meta.arrival_time.max(kline.time).max(meta.exchange_time)
                    });
                    Self::forming_bar(
                        instrument,
                        meta.units,
                        timeframe,
                        *kline,
                        meta.coverage,
                        avail,
                    )
                };
                bar.generation = meta.generation;
                bar.arrival_time = Some(meta.arrival_time);
                bar.source_sequence = meta.source_sequence;
                bar.prev_source_sequence = meta.prev_source_sequence;
                Ok(vec![bar])
            }
        }
    }

    pub fn validate(&self, expected_instrument: Option<InstrumentId>) -> Result<(), ReplayError> {
        if let Some(expected) = expected_instrument
            && self.instrument != expected
        {
            return Err(ReplayError::InstrumentMismatch {
                expected: Box::new(expected),
                found: Box::new(self.instrument),
            });
        }

        if self.availability_time < self.exchange_time {
            return Err(ReplayError::InvalidAvailabilityTime {
                exchange_time: self.exchange_time,
                availability_time: self.availability_time,
            });
        }

        if let NormalizedEventPayload::Bar {
            timeframe,
            kline,
            status,
        } = &self.payload
        {
            if kline.high < kline.low {
                return Err(ReplayError::InvalidEvent(
                    "bar high cannot be lower than low".to_string(),
                ));
            }
            if *status == BarStatus::Completed {
                let close_time = bar_close_time(kline.time, *timeframe);
                if self.availability_time < close_time {
                    return Err(ReplayError::BarAvailabilityBeforeClose {
                        bar_open: kline.time,
                        bar_close: close_time,
                        availability_time: self.availability_time,
                    });
                }
            }
        }

        Ok(())
    }
}

/// Recorded normalized event envelope with schema version, monotonic sequence,
/// and canonical SHA-256-derived checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedEvent {
    pub schema_version: u32,
    pub segment_id: u64,
    pub sequence: u64,
    pub event: NormalizedEvent,
    pub checksum: u64,
}

impl RecordedEvent {
    pub fn compute_checksum(&self) -> u64 {
        compute_event_checksum(
            self.schema_version,
            self.segment_id,
            self.sequence,
            &self.event,
        )
    }

    pub fn verify_checksum(&self) -> Result<(), (u64, u64)> {
        let expected = self.compute_checksum();
        if self.checksum == expected {
            Ok(())
        } else {
            Err((expected, self.checksum))
        }
    }
}

/// Segment header declaring schema version, instrument, history fidelity, and starting sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentHeader {
    pub schema_version: u32,
    pub segment_id: u64,
    pub instrument: InstrumentId,
    pub history_kind: HistoryKind,
    pub first_sequence: u64,
    /// Unit of every quantity in the segment, which follows the size setting
    /// at recording time. Absent when unknown or independent of the setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_unit: Option<SizeUnit>,
}

/// Segment footer sealing event count, sequence bounds, availability range, and segment checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentFooter {
    pub schema_version: u32,
    pub segment_id: u64,
    pub event_count: u64,
    pub first_sequence: Option<u64>,
    pub last_sequence: Option<u64>,
    pub min_availability_time: Option<UnixMs>,
    pub max_availability_time: Option<UnixMs>,
    pub segment_checksum: u64,
}

/// Immutable verified/recorded replay segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySegment {
    pub header: SegmentHeader,
    pub events: Vec<RecordedEvent>,
    pub footer: SegmentFooter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "record", content = "data", rename_all = "snake_case")]
enum JsonlRecord {
    Header(SegmentHeader),
    Event(Box<RecordedEvent>),
    Footer(SegmentFooter),
}

/// Configuration to record a replay segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayRecorderConfig {
    pub schema_version: u32,
    pub segment_id: u64,
    pub instrument: InstrumentId,
    pub history_kind: HistoryKind,
    pub first_sequence: u64,
}

impl ReplayRecorderConfig {
    pub fn new(segment_id: u64, instrument: InstrumentId, history_kind: HistoryKind) -> Self {
        Self {
            schema_version: REPLAY_SCHEMA_VERSION,
            segment_id,
            instrument,
            history_kind,
            first_sequence: 1,
        }
    }

    pub fn with_first_sequence(mut self, first_sequence: u64) -> Self {
        self.first_sequence = first_sequence;
        self
    }
}

/// Records normalized events sequentially into a sealed [`ReplaySegment`].
#[derive(Debug, Clone)]
pub struct ReplayRecorder {
    header: SegmentHeader,
    next_sequence: u64,
    last_availability_time: Option<UnixMs>,
    events: Vec<RecordedEvent>,
}

impl ReplayRecorder {
    pub fn new(config: ReplayRecorderConfig) -> Result<Self, ReplayError> {
        if config.schema_version != REPLAY_SCHEMA_VERSION {
            return Err(ReplayError::UnsupportedSchemaVersion {
                expected: REPLAY_SCHEMA_VERSION,
                found: config.schema_version,
            });
        }

        Ok(Self {
            header: SegmentHeader {
                schema_version: config.schema_version,
                segment_id: config.segment_id,
                instrument: config.instrument,
                history_kind: config.history_kind,
                first_sequence: config.first_sequence,
                size_unit: None,
            },
            next_sequence: config.first_sequence,
            last_availability_time: None,
            events: Vec::new(),
        })
    }

    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    pub fn header(&self) -> &SegmentHeader {
        &self.header
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    pub fn last_availability_time(&self) -> Option<UnixMs> {
        self.last_availability_time
    }

    pub fn record(&mut self, event: NormalizedEvent) -> Result<&RecordedEvent, ReplayError> {
        event.validate(Some(self.header.instrument))?;
        ensure_event_compatible_with_history(self.header.history_kind, &event.payload)?;

        if let Some(prev_avail) = self.last_availability_time
            && event.availability_time < prev_avail
        {
            return Err(ReplayError::OutOfOrderAvailabilityTime {
                last_availability_time: prev_avail,
                got_availability_time: event.availability_time,
            });
        }

        let sequence = self.next_sequence;
        let checksum = compute_event_checksum(
            self.header.schema_version,
            self.header.segment_id,
            sequence,
            &event,
        );
        self.last_availability_time = Some(event.availability_time);
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or_else(|| ReplayError::InvalidEvent("sequence counter overflow".to_string()))?;

        self.events.push(RecordedEvent {
            schema_version: self.header.schema_version,
            segment_id: self.header.segment_id,
            sequence,
            event,
            checksum,
        });

        Ok(self.events.last().expect("event pushed"))
    }

    pub fn record_exchange_event(
        &mut self,
        event: &Event,
        availability_time: Option<UnixMs>,
    ) -> Result<usize, ReplayError> {
        let normalized = NormalizedEvent::from_exchange_event(event, availability_time)?;
        let count = normalized.len();
        for item in normalized {
            self.record(item)?;
        }
        Ok(count)
    }

    pub fn finish_segment(self) -> ReplaySegment {
        ReplaySegment::seal(self.header, self.events)
    }
}

impl SegmentHeader {
    /// Parse one JSONL line; `None` when it is not a header record.
    pub fn from_jsonl_line(line: &str) -> Option<Self> {
        match serde_json::from_str(line) {
            Ok(JsonlRecord::Header(header)) => Some(header),
            _ => None,
        }
    }

    /// One JSONL line (with trailing newline) for streaming writers.
    pub fn to_jsonl_line(&self) -> Result<Vec<u8>, ReplayError> {
        let mut buf = Vec::new();
        write_jsonl_line(&mut buf, &JsonlRecord::Header(self.clone()))?;
        Ok(buf)
    }
}

impl RecordedEvent {
    /// Wrap `event` in a checksummed envelope.
    pub fn new(segment_id: u64, sequence: u64, event: NormalizedEvent) -> Self {
        let checksum = compute_event_checksum(REPLAY_SCHEMA_VERSION, segment_id, sequence, &event);
        Self {
            schema_version: REPLAY_SCHEMA_VERSION,
            segment_id,
            sequence,
            event,
            checksum,
        }
    }

    /// One JSONL line (with trailing newline) for streaming writers.
    pub fn to_jsonl_line(&self) -> Result<Vec<u8>, ReplayError> {
        self.clone().into_jsonl_line()
    }

    /// Like [`Self::to_jsonl_line`], without copying the event payload.
    pub fn into_jsonl_line(self) -> Result<Vec<u8>, ReplayError> {
        let mut buf = Vec::new();
        write_jsonl_line(&mut buf, &JsonlRecord::Event(Box::new(self)))?;
        Ok(buf)
    }
}

impl SegmentFooter {
    /// Footer for a segment written one event at a time. `checksums` holds the
    /// event checksums in order, for the contiguous sequences starting at
    /// `header.first_sequence`.
    pub fn for_contiguous(
        header: &SegmentHeader,
        checksums: &[u64],
        min_availability_time: Option<UnixMs>,
        max_availability_time: Option<UnixMs>,
    ) -> Self {
        let count = checksums.len() as u64;
        let first = header.first_sequence;
        Self {
            schema_version: REPLAY_SCHEMA_VERSION,
            segment_id: header.segment_id,
            event_count: count,
            first_sequence: (count > 0).then_some(first),
            last_sequence: (count > 0).then(|| first.saturating_add(count - 1)),
            min_availability_time,
            max_availability_time,
            segment_checksum: segment_checksum_from_pairs(
                header,
                count,
                (first..).zip(checksums.iter().copied()),
            ),
        }
    }

    /// Parse one JSONL line; `None` when it is not a footer record.
    pub fn from_jsonl_line(line: &str) -> Option<Self> {
        match serde_json::from_str(line) {
            Ok(JsonlRecord::Footer(footer)) => Some(footer),
            _ => None,
        }
    }

    /// One JSONL line (with trailing newline) for streaming writers.
    pub fn to_jsonl_line(&self) -> Result<Vec<u8>, ReplayError> {
        let mut buf = Vec::new();
        write_jsonl_line(&mut buf, &JsonlRecord::Footer(self.clone()))?;
        Ok(buf)
    }
}

impl ReplaySegment {
    /// Seal a header and an already-verified event list into a segment,
    /// computing the footer. Used by crash recovery of unsealed segments.
    pub fn seal(header: SegmentHeader, events: Vec<RecordedEvent>) -> Self {
        let footer = SegmentFooter {
            schema_version: REPLAY_SCHEMA_VERSION,
            segment_id: header.segment_id,
            event_count: events.len() as u64,
            first_sequence: events.first().map(|e| e.sequence),
            last_sequence: events.last().map(|e| e.sequence),
            min_availability_time: events.first().map(|e| e.event.availability_time),
            max_availability_time: events.last().map(|e| e.event.availability_time),
            segment_checksum: compute_segment_checksum(&header, &events),
        };
        Self {
            header,
            events,
            footer,
        }
    }

    /// Recover a segment left unsealed by a crash or power loss.
    ///
    /// Events are kept up to the first corrupt, out-of-order or truncated
    /// record. When anything was lost, an explicit gap event is appended so
    /// replay shows the hole instead of hiding it. Returns `Ok(None)` when no
    /// valid event survived. A fully valid, already sealed segment is
    /// returned unchanged.
    pub fn recover_unsealed(input: &str) -> Result<Option<Self>, ReplayError> {
        let err = match Self::from_jsonl_checked(input) {
            Ok(segment) => return Ok(Some(segment)),
            Err(err) => err,
        };
        let first = input.lines().next().unwrap_or_default();
        let header = match serde_json::from_str::<JsonlRecord>(first) {
            Ok(JsonlRecord::Header(h)) if h.schema_version == REPLAY_SCHEMA_VERSION => h,
            _ => return Ok(None),
        };
        let mut events = err.valid_prefix;
        let Some(last) = events.last().cloned() else {
            return Ok(None);
        };
        let marker = GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(last.sequence.saturating_add(1)),
            to_sequence: None,
            from_availability_time: Some(last.event.availability_time),
            to_availability_time: None,
            reason: err.primary_gap.reason.clone(),
        };
        let sequence = last.sequence.saturating_add(1);
        let event = NormalizedEvent::gap(
            marker,
            last.event.units,
            last.event.exchange_time,
            last.event.availability_time,
        );
        let checksum =
            compute_event_checksum(header.schema_version, header.segment_id, sequence, &event);
        events.push(RecordedEvent {
            schema_version: header.schema_version,
            segment_id: header.segment_id,
            sequence,
            event,
            checksum,
        });
        Ok(Some(Self::seal(header, events)))
    }

    /// Encode this segment into deterministic newline-delimited JSON records.
    pub fn to_jsonl(&self) -> Result<String, ReplayError> {
        let mut buf = Vec::new();
        self.write_jsonl(&mut buf)?;
        String::from_utf8(buf)
            .map_err(|e| ReplayError::Serialization(format!("UTF-8 encoding error: {e}")))
    }

    /// Write newline-delimited JSON records to `writer`.
    pub fn write_jsonl<W: Write>(&self, mut writer: W) -> Result<(), ReplayError> {
        write_jsonl_line(&mut writer, &JsonlRecord::Header(self.header.clone()))?;
        for event in &self.events {
            write_jsonl_line(&mut writer, &JsonlRecord::Event(Box::new(event.clone())))?;
        }
        write_jsonl_line(&mut writer, &JsonlRecord::Footer(self.footer.clone()))?;
        Ok(())
    }

    /// Parse and strictly verify a serialized JSONL segment.
    /// Fails visibly with a [`SegmentLoadError`] containing a [`GapMarker`]
    /// on checksum corruption, truncation, schema mismatch, or ordering violation.
    // Public API returns `SegmentLoadError` unboxed on cold verification failure paths.
    #[allow(clippy::result_large_err)]
    pub fn from_jsonl_checked(input: &str) -> Result<Self, SegmentLoadError> {
        Self::read_jsonl_checked(std::io::Cursor::new(input.as_bytes()))
    }

    /// Read and strictly verify a serialized JSONL segment from `reader`.
    // Public API returns `SegmentLoadError` unboxed on cold verification failure paths.
    #[allow(clippy::result_large_err)]
    pub fn read_jsonl_checked<R: BufRead>(reader: R) -> Result<Self, SegmentLoadError> {
        let mut lines = reader.lines();
        let Some(first_line_res) = lines.next() else {
            return Err(SegmentLoadError::missing_header(
                "segment is empty (missing header)".to_string(),
            ));
        };
        let first_line = first_line_res.map_err(|e| {
            SegmentLoadError::missing_header(format!("failed reading segment header: {e}"))
        })?;
        let header = match serde_json::from_str::<JsonlRecord>(&first_line) {
            Ok(JsonlRecord::Header(header)) => header,
            Ok(_) => {
                return Err(SegmentLoadError::missing_header(
                    "first record in segment must be header".to_string(),
                ));
            }
            Err(e) => {
                return Err(SegmentLoadError::missing_header(format!(
                    "corrupt segment header at line 1: {e}"
                )));
            }
        };

        if header.schema_version != REPLAY_SCHEMA_VERSION {
            let marker = GapMarker {
                segment_id: header.segment_id,
                instrument: header.instrument,
                from_sequence: Some(header.first_sequence),
                to_sequence: None,
                from_availability_time: None,
                to_availability_time: None,
                reason: GapReason::UnsupportedSchema {
                    expected: REPLAY_SCHEMA_VERSION,
                    found: header.schema_version,
                },
            };
            return Err(SegmentLoadError::from_gap(marker, Vec::new()));
        }

        let mut events = Vec::new();
        let mut valid_prefix = Vec::new();
        let mut gaps = Vec::new();
        let mut prefix_broken = false;
        let mut expected_seq = header.first_sequence;
        let mut prev_avail: Option<UnixMs> = None;
        let mut footer: Option<SegmentFooter> = None;
        let mut line_no: usize = 1;

        for line_res in lines {
            line_no += 1;
            let line = match line_res {
                Ok(l) => l,
                Err(e) => {
                    gaps.push(GapMarker {
                        segment_id: header.segment_id,
                        instrument: header.instrument,
                        from_sequence: Some(expected_seq),
                        to_sequence: None,
                        from_availability_time: prev_avail,
                        to_availability_time: None,
                        reason: GapReason::CorruptRecord {
                            line: line_no,
                            detail: e.to_string(),
                        },
                    });
                    break;
                }
            };
            if line.trim().is_empty() {
                continue;
            }

            if footer.is_some() {
                prefix_broken = true;
                let reason = match serde_json::from_str::<JsonlRecord>(&line) {
                    Ok(_) => GapReason::OrderingViolation {
                        detail: format!("trailing content after footer at line {line_no}"),
                    },
                    Err(e) => GapReason::CorruptRecord {
                        line: line_no,
                        detail: format!("trailing content after footer at line {line_no}: {e}"),
                    },
                };
                gaps.push(GapMarker {
                    segment_id: header.segment_id,
                    instrument: header.instrument,
                    from_sequence: Some(expected_seq),
                    to_sequence: None,
                    from_availability_time: prev_avail,
                    to_availability_time: None,
                    reason,
                });
                continue;
            }

            let record = match serde_json::from_str::<JsonlRecord>(&line) {
                Ok(rec) => rec,
                Err(e) => {
                    prefix_broken = true;
                    gaps.push(GapMarker {
                        segment_id: header.segment_id,
                        instrument: header.instrument,
                        from_sequence: Some(expected_seq),
                        to_sequence: None,
                        from_availability_time: prev_avail,
                        to_availability_time: None,
                        reason: GapReason::CorruptRecord {
                            line: line_no,
                            detail: e.to_string(),
                        },
                    });
                    continue;
                }
            };

            match record {
                JsonlRecord::Header(_) => {
                    prefix_broken = true;
                    gaps.push(GapMarker {
                        segment_id: header.segment_id,
                        instrument: header.instrument,
                        from_sequence: Some(expected_seq),
                        to_sequence: None,
                        from_availability_time: prev_avail,
                        to_availability_time: None,
                        reason: GapReason::OrderingViolation {
                            detail: format!("unexpected duplicate header at line {line_no}"),
                        },
                    });
                }
                JsonlRecord::Footer(f) => {
                    footer = Some(f);
                }
                JsonlRecord::Event(ev) => {
                    let ev = *ev;
                    let event_gap = validate_recorded_event(&header, &ev, expected_seq, prev_avail);
                    if let Some(gap) = event_gap {
                        prefix_broken = true;
                        gaps.push(gap);
                    } else if !prefix_broken {
                        valid_prefix.push(ev.clone());
                    }

                    prev_avail = Some(prev_avail.map_or(ev.event.availability_time, |p| {
                        p.max(ev.event.availability_time)
                    }));
                    expected_seq = ev.sequence.saturating_add(1);
                    events.push(ev);
                }
            }
        }

        match footer {
            None => {
                // Missing footer indicates a truncated segment tail.
                gaps.push(GapMarker {
                    segment_id: header.segment_id,
                    instrument: header.instrument,
                    from_sequence: Some(expected_seq),
                    to_sequence: None,
                    from_availability_time: prev_avail,
                    to_availability_time: None,
                    reason: GapReason::MissingFooter,
                });
            }
            Some(ref f) => {
                if let Some(gap) = validate_footer(&header, &events, f) {
                    gaps.push(gap);
                }
            }
        }

        if let Some(primary_gap) = gaps.first().cloned() {
            return Err(SegmentLoadError {
                segment_id: Some(header.segment_id),
                instrument: Some(header.instrument),
                size_unit: header.size_unit,
                primary_gap,
                gaps,
                valid_prefix,
            });
        }

        Ok(Self {
            header,
            events,
            footer: footer.expect("verified footer present"),
        })
    }

    /// Verify schema, ordering, per-event checksums, and segment footer in memory.
    // Public API returns `SegmentLoadError` unboxed on cold verification failure paths.
    #[allow(clippy::result_large_err)]
    pub fn verify(&self) -> Result<(), SegmentLoadError> {
        if self.header.schema_version != REPLAY_SCHEMA_VERSION {
            return Err(SegmentLoadError::from_gap(
                GapMarker {
                    segment_id: self.header.segment_id,
                    instrument: self.header.instrument,
                    from_sequence: Some(self.header.first_sequence),
                    to_sequence: None,
                    from_availability_time: None,
                    to_availability_time: None,
                    reason: GapReason::UnsupportedSchema {
                        expected: REPLAY_SCHEMA_VERSION,
                        found: self.header.schema_version,
                    },
                },
                Vec::new(),
            ));
        }

        let mut expected_seq = self.header.first_sequence;
        let mut prev_avail: Option<UnixMs> = None;
        let mut valid_prefix = Vec::new();
        let mut gaps = Vec::new();
        let mut prefix_broken = false;

        for ev in &self.events {
            if let Some(gap) = validate_recorded_event(&self.header, ev, expected_seq, prev_avail) {
                prefix_broken = true;
                gaps.push(gap);
            } else if !prefix_broken {
                valid_prefix.push(ev.clone());
            }
            prev_avail = Some(prev_avail.map_or(ev.event.availability_time, |p| {
                p.max(ev.event.availability_time)
            }));
            expected_seq = ev.sequence.saturating_add(1);
        }

        if let Some(gap) = validate_footer(&self.header, &self.events, &self.footer) {
            gaps.push(gap);
        }

        if let Some(primary_gap) = gaps.first().cloned() {
            return Err(SegmentLoadError {
                segment_id: Some(self.header.segment_id),
                instrument: Some(self.header.instrument),
                size_unit: self.header.size_unit,
                primary_gap,
                gaps,
                valid_prefix,
            });
        }

        Ok(())
    }
}

/// Completed bar stored in a [`ReplaySnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayBar {
    pub timeframe: Timeframe,
    pub kline: ReplayKline,
    pub availability_time: UnixMs,
    pub coverage: UpdateCoverage,
}

/// Point-in-time deterministic snapshot produced by replaying normalized events
/// up to `as_of` (`event.availability_time <= as_of`).
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    pub schema_version: u32,
    pub instrument: InstrumentId,
    pub as_of: UnixMs,
    pub history_kind: HistoryKind,
    pub applied_event_count: u64,
    pub last_sequence: Option<u64>,
    pub last_exchange_time: Option<UnixMs>,
    pub last_availability_time: Option<UnixMs>,
    pub depth_reconstruction: DepthReconstructionStatus,
    pub depth: Option<Depth>,
    pub trades: Vec<Trade>,
    pub bars: Vec<ReplayBar>,
    pub gap_markers: Vec<GapMarker>,
    pub snapshot_checksum: u64,
}

impl PartialEq for ReplaySnapshot {
    fn eq(&self, other: &Self) -> bool {
        let depth_eq = match (&self.depth, &other.depth) {
            (Some(a), Some(b)) => a.bids == b.bids && a.asks == b.asks,
            (None, None) => true,
            _ => false,
        };
        self.schema_version == other.schema_version
            && self.instrument == other.instrument
            && self.as_of == other.as_of
            && self.history_kind == other.history_kind
            && self.applied_event_count == other.applied_event_count
            && self.last_sequence == other.last_sequence
            && self.last_exchange_time == other.last_exchange_time
            && self.last_availability_time == other.last_availability_time
            && self.depth_reconstruction == other.depth_reconstruction
            && depth_eq
            && self.trades == other.trades
            && self.bars == other.bars
            && self.gap_markers == other.gap_markers
            && self.snapshot_checksum == other.snapshot_checksum
    }
}

impl Eq for ReplaySnapshot {}

/// Collection of verified replay segments supporting point-in-time snapshots
/// and depth reconstruction.
#[derive(Debug, Clone, Default)]
pub struct ReplayStream {
    segments: Vec<ReplaySegment>,
}

impl ReplayStream {
    /// Load and verify a sequence of JSONL segments.
    /// Intact segments are preserved in [`StreamLoadError::intact_segments`] while
    /// any damaged segment fails visibly with its [`GapMarker`].
    pub fn load_jsonl_segments<I, S>(inputs: I) -> Result<Self, StreamLoadError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut intact_segments = Vec::new();
        let mut damaged_segments = Vec::new();
        let mut gap_markers = Vec::new();

        for input in inputs {
            match ReplaySegment::from_jsonl_checked(input.as_ref()) {
                Ok(segment) => intact_segments.push(segment),
                Err(err) => {
                    gap_markers.extend(err.gaps.clone());
                    damaged_segments.push(err);
                }
            }
        }

        if !damaged_segments.is_empty() {
            return Err(StreamLoadError {
                intact_segments,
                damaged_segments,
                gap_markers,
            });
        }

        Self::from_segments(intact_segments).map_err(|err| {
            let gap_markers = err.gaps.clone();
            StreamLoadError {
                intact_segments: Vec::new(),
                damaged_segments: vec![err],
                gap_markers,
            }
        })
    }

    /// Construct a verified [`ReplayStream`] from in-memory segments.
    // Public API returns `SegmentLoadError` unboxed on cold verification failure paths.
    #[allow(clippy::result_large_err)]
    pub fn from_segments(segments: Vec<ReplaySegment>) -> Result<Self, SegmentLoadError> {
        for segment in &segments {
            segment.verify()?;
        }

        let mut last_by_instrument: BTreeMap<InstrumentId, (u64, Option<UnixMs>)> = BTreeMap::new();
        for segment in &segments {
            if let Some((prev_last_seq, prev_last_avail)) =
                last_by_instrument.get(&segment.header.instrument).copied()
            {
                let expected_first = prev_last_seq.saturating_add(1);
                if segment.header.first_sequence != expected_first {
                    return Err(SegmentLoadError::from_gap(
                        GapMarker {
                            segment_id: segment.header.segment_id,
                            instrument: segment.header.instrument,
                            from_sequence: Some(expected_first),
                            to_sequence: Some(segment.header.first_sequence),
                            from_availability_time: prev_last_avail,
                            to_availability_time: segment.footer.min_availability_time,
                            reason: GapReason::SequenceGap {
                                expected: expected_first,
                                found: segment.header.first_sequence,
                            },
                        },
                        Vec::new(),
                    ));
                }
                if let (Some(prev_avail), Some(min_avail)) =
                    (prev_last_avail, segment.footer.min_availability_time)
                    && min_avail < prev_avail
                {
                    return Err(SegmentLoadError::from_gap(
                        GapMarker {
                            segment_id: segment.header.segment_id,
                            instrument: segment.header.instrument,
                            from_sequence: Some(segment.header.first_sequence),
                            to_sequence: segment.footer.last_sequence,
                            from_availability_time: Some(prev_avail),
                            to_availability_time: Some(min_avail),
                            reason: GapReason::OrderingViolation {
                                detail: format!(
                                    "segment {} min availability_time {} precedes prior {}",
                                    segment.header.segment_id, min_avail, prev_avail
                                ),
                            },
                        },
                        Vec::new(),
                    ));
                }
            }

            if let Some(last_seq) = segment.footer.last_sequence {
                last_by_instrument.insert(
                    segment.header.instrument,
                    (last_seq, segment.footer.max_availability_time),
                );
            }
        }

        Ok(Self { segments })
    }

    pub fn segments(&self) -> &[ReplaySegment] {
        &self.segments
    }

    /// Reconstruct deterministic point-in-time state for `instrument` using only
    /// events whose `availability_time <= as_of`. Future events (`availability_time > as_of`)
    /// are strictly excluded.
    pub fn snapshot_at(
        &self,
        instrument: InstrumentId,
        as_of: UnixMs,
    ) -> Result<ReplaySnapshot, ReplayError> {
        let mut matching_segments: Vec<&ReplaySegment> = self
            .segments
            .iter()
            .filter(|s| s.header.instrument == instrument)
            .collect();

        if matching_segments.is_empty() {
            return Err(ReplayError::InstrumentNotFound(Box::new(instrument)));
        }

        matching_segments.sort_by_key(|s| s.header.first_sequence);

        // Derive history_kind strictly from segments active at or before `as_of`
        // (falling back to the earliest segment if `as_of` precedes all events)
        // so future segments can never retroactively alter a prior snapshot.
        let active_segments: Vec<&ReplaySegment> = matching_segments
            .iter()
            .copied()
            .filter(|s| {
                s.footer
                    .min_availability_time
                    .is_some_and(|min_t| min_t <= as_of)
            })
            .collect();
        let history_kind = active_segments
            .last()
            .map_or(matching_segments[0].header.history_kind, |s| {
                s.header.history_kind
            });

        let mut visible_events: Vec<&RecordedEvent> = matching_segments
            .into_iter()
            .flat_map(|s| s.events.iter())
            .filter(|ev| ev.event.availability_time <= as_of)
            .collect();

        visible_events.sort_by_key(|ev| {
            (
                ev.event.availability_time,
                ev.event.exchange_time,
                ev.sequence,
            )
        });

        let mut depth: Option<Depth> = None;
        let mut depth_status = match history_kind {
            HistoryKind::BarOnly => DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::BarOnlyHistory,
            },
            HistoryKind::TradesAndBars => DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::TradesOnlyHistory,
            },
            HistoryKind::FullDepthAndTrades => DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::NoDepthSnapshotYet,
            },
        };
        let mut trades = Vec::new();
        let mut bars = Vec::new();
        let mut gap_markers = Vec::new();
        let mut last_sequence = None;
        let mut last_exchange_time = None;
        let mut last_availability_time = None;
        let mut applied_event_count = 0u64;

        for rec in visible_events {
            applied_event_count += 1;
            last_sequence = Some(rec.sequence);
            last_exchange_time = Some(rec.event.exchange_time);
            last_availability_time = Some(rec.event.availability_time);

            if rec.event.coverage == UpdateCoverage::Gapped
                && matches!(
                    rec.event.payload,
                    NormalizedEventPayload::DepthSnapshot { .. }
                        | NormalizedEventPayload::DepthDelta { .. }
                )
            {
                let marker = GapMarker {
                    segment_id: rec.segment_id,
                    instrument,
                    from_sequence: Some(rec.sequence),
                    to_sequence: Some(rec.sequence),
                    from_availability_time: Some(rec.event.availability_time),
                    to_availability_time: Some(rec.event.availability_time),
                    reason: GapReason::UpstreamCoverageGap,
                };
                gap_markers.push(marker.clone());
                depth = None;
                depth_status = DepthReconstructionStatus::Disabled {
                    reason: DepthDisabledReason::DepthGap { marker },
                };
                continue;
            }

            match &rec.event.payload {
                NormalizedEventPayload::DepthSnapshot { bids, asks } => {
                    depth = Some(Depth {
                        bids: bids.iter().map(|l| (l.price, l.qty)).collect(),
                        asks: asks.iter().map(|l| (l.price, l.qty)).collect(),
                    });
                    depth_status = DepthReconstructionStatus::Available {
                        snapshot_sequence: rec.sequence,
                        last_update_sequence: rec.sequence,
                        synced: true,
                    };
                }
                NormalizedEventPayload::DepthDelta { bids, asks } => {
                    if let (
                        Some(book),
                        DepthReconstructionStatus::Available {
                            snapshot_sequence,
                            synced: true,
                            ..
                        },
                    ) = (&mut depth, &depth_status)
                    {
                        apply_delta_levels(&mut book.bids, bids);
                        apply_delta_levels(&mut book.asks, asks);
                        depth_status = DepthReconstructionStatus::Available {
                            snapshot_sequence: *snapshot_sequence,
                            last_update_sequence: rec.sequence,
                            synced: true,
                        };
                    }
                }
                NormalizedEventPayload::Trade { trade } => {
                    trades.push(*trade);
                }
                NormalizedEventPayload::Bar {
                    timeframe,
                    kline,
                    status,
                } => {
                    if *status == BarStatus::Completed {
                        bars.push(ReplayBar {
                            timeframe: *timeframe,
                            kline: *kline,
                            availability_time: rec.event.availability_time,
                            coverage: rec.event.coverage,
                        });
                    }
                }
                NormalizedEventPayload::Gap { marker } => {
                    gap_markers.push(marker.clone());
                    if history_kind.supports_depth() {
                        depth = None;
                        depth_status = DepthReconstructionStatus::Disabled {
                            reason: DepthDisabledReason::DepthGap {
                                marker: marker.clone(),
                            },
                        };
                    }
                }
            }
        }

        match history_kind {
            HistoryKind::BarOnly => {
                depth = None;
                depth_status = DepthReconstructionStatus::Disabled {
                    reason: DepthDisabledReason::BarOnlyHistory,
                };
            }
            HistoryKind::TradesAndBars => {
                depth = None;
                depth_status = DepthReconstructionStatus::Disabled {
                    reason: DepthDisabledReason::TradesOnlyHistory,
                };
            }
            HistoryKind::FullDepthAndTrades => {}
        }

        let snapshot_checksum = compute_snapshot_checksum(
            REPLAY_SCHEMA_VERSION,
            instrument,
            as_of,
            history_kind,
            applied_event_count,
            last_sequence,
            &depth_status,
            depth.as_ref(),
            &trades,
            &bars,
            &gap_markers,
            None,
        );

        Ok(ReplaySnapshot {
            schema_version: REPLAY_SCHEMA_VERSION,
            instrument,
            as_of,
            history_kind,
            applied_event_count,
            last_sequence,
            last_exchange_time,
            last_availability_time,
            depth_reconstruction: depth_status,
            depth,
            trades,
            bars,
            gap_markers,
            snapshot_checksum,
        })
    }

    /// Attempt to reconstruct the order-book depth for `instrument` at `as_of`.
    /// Explicitly fails when depth reconstruction is disabled (such as on bar-only history).
    pub fn reconstruct_depth_at(
        &self,
        instrument: InstrumentId,
        as_of: UnixMs,
    ) -> Result<Depth, ReplayError> {
        let snapshot = self.snapshot_at(instrument, as_of)?;
        match (snapshot.depth_reconstruction, snapshot.depth) {
            (DepthReconstructionStatus::Available { synced: true, .. }, Some(depth)) => Ok(depth),
            (DepthReconstructionStatus::Disabled { reason }, _) => {
                Err(ReplayError::DepthReconstructionDisabled {
                    reason: Box::new(reason),
                })
            }
            _ => Err(ReplayError::DepthReconstructionDisabled {
                reason: Box::new(DepthDisabledReason::NoDepthSnapshotYet),
            }),
        }
    }

    /// Assert that a previously captured point-in-time snapshot remains identical
    /// against this stream (detecting any retroactive/future-data leakage).
    pub fn verify_prior_snapshot_unchanged(
        &self,
        prior: &ReplaySnapshot,
    ) -> Result<(), ReplayError> {
        let recomputed = self.snapshot_at(prior.instrument, prior.as_of)?;
        if recomputed.snapshot_checksum != prior.snapshot_checksum || recomputed != *prior {
            return Err(ReplayError::PriorSnapshotMutated {
                instrument: Box::new(prior.instrument),
                as_of: prior.as_of,
                expected_checksum: prior.snapshot_checksum,
                actual_checksum: recomputed.snapshot_checksum,
            });
        }
        Ok(())
    }
}

/// Failure returned when loading or verifying a single replay segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentLoadError {
    pub segment_id: Option<u64>,
    pub instrument: Option<InstrumentId>,
    pub size_unit: Option<SizeUnit>,
    pub primary_gap: GapMarker,
    pub gaps: Vec<GapMarker>,
    pub valid_prefix: Vec<RecordedEvent>,
}

impl SegmentLoadError {
    fn from_gap(primary_gap: GapMarker, valid_prefix: Vec<RecordedEvent>) -> Self {
        Self {
            segment_id: Some(primary_gap.segment_id),
            instrument: Some(primary_gap.instrument),
            size_unit: None,
            gaps: vec![primary_gap.clone()],
            primary_gap,
            valid_prefix,
        }
    }

    fn missing_header(detail: String) -> Self {
        let fallback_instrument = exchange::TickerInfo::new(
            exchange::Ticker::new("UNKNOWN", exchange::adapter::Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
        .instrument_id();
        let marker = GapMarker {
            segment_id: 0,
            instrument: fallback_instrument,
            from_sequence: None,
            to_sequence: None,
            from_availability_time: None,
            to_availability_time: None,
            reason: GapReason::CorruptRecord { line: 1, detail },
        };
        Self {
            segment_id: None,
            instrument: None,
            size_unit: None,
            gaps: vec![marker.clone()],
            primary_gap: marker,
            valid_prefix: Vec::new(),
        }
    }
}

impl Display for SegmentLoadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "replay segment load failed ({} gap marker(s)): {}",
            self.gaps.len(),
            self.primary_gap
        )
    }
}

impl std::error::Error for SegmentLoadError {}

/// Failure returned when loading a multi-segment replay stream where one or more
/// segments are damaged, preserving any intact segments alongside visible gap markers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLoadError {
    pub intact_segments: Vec<ReplaySegment>,
    pub damaged_segments: Vec<SegmentLoadError>,
    pub gap_markers: Vec<GapMarker>,
}

impl Display for StreamLoadError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "replay stream load failed: {} intact segment(s), {} damaged segment(s), {} gap marker(s)",
            self.intact_segments.len(),
            self.damaged_segments.len(),
            self.gap_markers.len()
        )?;
        if let Some(first) = self.gap_markers.first() {
            write!(f, "; first gap: {first}")?;
        }
        Ok(())
    }
}

impl std::error::Error for StreamLoadError {}

/// Errors produced during replay recording, validation, or reconstruction.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplayError {
    #[error("unsupported replay schema version {found} (expected {expected})")]
    UnsupportedSchemaVersion { expected: u32, found: u32 },
    #[error("instrument mismatch: expected {expected}, found {found}")]
    InstrumentMismatch {
        expected: Box<InstrumentId>,
        found: Box<InstrumentId>,
    },
    #[error("invalid availability time {availability_time} before exchange time {exchange_time}")]
    InvalidAvailabilityTime {
        exchange_time: UnixMs,
        availability_time: UnixMs,
    },
    #[error(
        "completed bar availability time {availability_time} precedes bar close {bar_close} (open {bar_open})"
    )]
    BarAvailabilityBeforeClose {
        bar_open: UnixMs,
        bar_close: UnixMs,
        availability_time: UnixMs,
    },
    #[error(
        "out-of-order availability time: got {got_availability_time} before last {last_availability_time}"
    )]
    OutOfOrderAvailabilityTime {
        last_availability_time: UnixMs,
        got_availability_time: UnixMs,
    },
    #[error("event payload '{payload_kind}' is incompatible with {history_kind} history")]
    EventIncompatibleWithHistoryKind {
        history_kind: HistoryKind,
        payload_kind: &'static str,
    },
    #[error("{reason}")]
    DepthReconstructionDisabled { reason: Box<DepthDisabledReason> },
    #[error("instrument {0} not found in replay stream")]
    InstrumentNotFound(Box<InstrumentId>),
    #[error(
        "prior snapshot mutated for {instrument} at {as_of} (expected {expected_checksum:#018x}, got {actual_checksum:#018x})"
    )]
    PriorSnapshotMutated {
        instrument: Box<InstrumentId>,
        as_of: UnixMs,
        expected_checksum: u64,
        actual_checksum: u64,
    },
    #[error("invalid replay event: {0}")]
    InvalidEvent(String),
    #[error("replay serialization error: {0}")]
    Serialization(String),
    #[error("invalid replay speed {0}: supported range is 0.25x..=16x")]
    InvalidSpeed(String),
    #[error("as-of query timestamp {requested} exceeds current simulation clock {clock}")]
    FutureAsOfQuery { clock: UnixMs, requested: UnixMs },
    #[error("scanner reducer error during replay: {0}")]
    Scanner(String),
    #[error("no recorded event with segment {segment_id} and sequence {sequence}")]
    UnknownEvent { segment_id: u64, sequence: u64 },
}

/// Sidecar file holding the bookmarks of the recording at `recording`.
pub fn bookmark_path(recording: &std::path::Path) -> std::path::PathBuf {
    let mut name = recording.as_os_str().to_owned();
    name.push(".bookmarks.json");
    name.into()
}

fn bar_close_time(open_time: UnixMs, timeframe: Timeframe) -> UnixMs {
    open_time.saturating_add(timeframe.to_milliseconds())
}

fn canonical_levels_from_map(levels: &BTreeMap<Price, Qty>) -> Vec<ReplayDepthLevel> {
    levels
        .iter()
        .map(|(&price, &qty)| ReplayDepthLevel::new(price, qty))
        .collect()
}

fn canonical_levels_from_iter(
    levels: impl IntoIterator<Item = (Price, Qty)>,
) -> Vec<ReplayDepthLevel> {
    let mut map = BTreeMap::new();
    for (price, qty) in levels {
        map.insert(price, qty);
    }
    canonical_levels_from_map(&map)
}

fn apply_delta_levels(map: &mut BTreeMap<Price, Qty>, levels: &[ReplayDepthLevel]) {
    for level in levels {
        if level.qty.is_zero() {
            map.remove(&level.price);
        } else {
            map.insert(level.price, level.qty);
        }
    }
}

fn ensure_event_compatible_with_history(
    history_kind: HistoryKind,
    payload: &NormalizedEventPayload,
) -> Result<(), ReplayError> {
    match (history_kind, payload) {
        (HistoryKind::BarOnly, NormalizedEventPayload::DepthSnapshot { .. })
        | (HistoryKind::TradesAndBars, NormalizedEventPayload::DepthSnapshot { .. }) => {
            Err(ReplayError::EventIncompatibleWithHistoryKind {
                history_kind,
                payload_kind: "depth_snapshot",
            })
        }
        (HistoryKind::BarOnly, NormalizedEventPayload::DepthDelta { .. })
        | (HistoryKind::TradesAndBars, NormalizedEventPayload::DepthDelta { .. }) => {
            Err(ReplayError::EventIncompatibleWithHistoryKind {
                history_kind,
                payload_kind: "depth_delta",
            })
        }
        (HistoryKind::BarOnly, NormalizedEventPayload::Trade { .. }) => {
            Err(ReplayError::EventIncompatibleWithHistoryKind {
                history_kind,
                payload_kind: "trade",
            })
        }
        _ => Ok(()),
    }
}

fn write_jsonl_line<W: Write>(writer: &mut W, record: &JsonlRecord) -> Result<(), ReplayError> {
    serde_json::to_writer(&mut *writer, record)
        .map_err(|e| ReplayError::Serialization(e.to_string()))?;
    writer
        .write_all(b"\n")
        .map_err(|e| ReplayError::Serialization(e.to_string()))
}

fn validate_recorded_event(
    header: &SegmentHeader,
    ev: &RecordedEvent,
    expected_seq: u64,
    prev_avail: Option<UnixMs>,
) -> Option<GapMarker> {
    if ev.schema_version != REPLAY_SCHEMA_VERSION {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(ev.sequence),
            to_sequence: Some(ev.sequence),
            from_availability_time: Some(ev.event.availability_time),
            to_availability_time: Some(ev.event.availability_time),
            reason: GapReason::UnsupportedSchema {
                expected: REPLAY_SCHEMA_VERSION,
                found: ev.schema_version,
            },
        });
    }

    if ev.segment_id != header.segment_id {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(ev.sequence),
            to_sequence: Some(ev.sequence),
            from_availability_time: Some(ev.event.availability_time),
            to_availability_time: Some(ev.event.availability_time),
            reason: GapReason::OrderingViolation {
                detail: format!(
                    "event segment_id {} does not match header {}",
                    ev.segment_id, header.segment_id
                ),
            },
        });
    }

    if let Err((expected, actual)) = ev.verify_checksum() {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(ev.sequence),
            to_sequence: Some(ev.sequence),
            from_availability_time: Some(ev.event.availability_time),
            to_availability_time: Some(ev.event.availability_time),
            reason: GapReason::ChecksumMismatch {
                sequence: ev.sequence,
                expected,
                actual,
            },
        });
    }

    if ev.sequence != expected_seq {
        let reason = if ev.sequence > expected_seq {
            GapReason::SequenceGap {
                expected: expected_seq,
                found: ev.sequence,
            }
        } else {
            GapReason::OrderingViolation {
                detail: format!(
                    "out-of-order sequence (expected {expected_seq}, found {})",
                    ev.sequence
                ),
            }
        };
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(expected_seq),
            to_sequence: Some(ev.sequence),
            from_availability_time: prev_avail,
            to_availability_time: Some(ev.event.availability_time),
            reason,
        });
    }

    if let Err(err) = ev.event.validate(Some(header.instrument)) {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(ev.sequence),
            to_sequence: Some(ev.sequence),
            from_availability_time: Some(ev.event.availability_time),
            to_availability_time: Some(ev.event.availability_time),
            reason: GapReason::OrderingViolation {
                detail: err.to_string(),
            },
        });
    }

    if let Err(err) = ensure_event_compatible_with_history(header.history_kind, &ev.event.payload) {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(ev.sequence),
            to_sequence: Some(ev.sequence),
            from_availability_time: Some(ev.event.availability_time),
            to_availability_time: Some(ev.event.availability_time),
            reason: GapReason::OrderingViolation {
                detail: err.to_string(),
            },
        });
    }

    if let Some(prev) = prev_avail
        && ev.event.availability_time < prev
    {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: Some(ev.sequence),
            to_sequence: Some(ev.sequence),
            from_availability_time: Some(prev),
            to_availability_time: Some(ev.event.availability_time),
            reason: GapReason::OrderingViolation {
                detail: format!(
                    "availability_time {} regressed below previous {prev}",
                    ev.event.availability_time
                ),
            },
        });
    }

    None
}

fn validate_footer(
    header: &SegmentHeader,
    events: &[RecordedEvent],
    footer: &SegmentFooter,
) -> Option<GapMarker> {
    if footer.schema_version != REPLAY_SCHEMA_VERSION {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: events.first().map(|e| e.sequence),
            to_sequence: events.last().map(|e| e.sequence),
            from_availability_time: events.first().map(|e| e.event.availability_time),
            to_availability_time: events.last().map(|e| e.event.availability_time),
            reason: GapReason::UnsupportedSchema {
                expected: REPLAY_SCHEMA_VERSION,
                found: footer.schema_version,
            },
        });
    }

    let found_events = events.len() as u64;
    if footer.segment_id != header.segment_id
        || footer.event_count != found_events
        || footer.first_sequence != events.first().map(|e| e.sequence)
        || footer.last_sequence != events.last().map(|e| e.sequence)
        || footer.min_availability_time != events.first().map(|e| e.event.availability_time)
        || footer.max_availability_time != events.last().map(|e| e.event.availability_time)
    {
        let from_seq = events
            .last()
            .map(|e| e.sequence.saturating_add(1))
            .or(Some(header.first_sequence));
        let to_seq = footer.last_sequence;
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: from_seq,
            to_sequence: to_seq,
            from_availability_time: events.last().map(|e| e.event.availability_time),
            to_availability_time: footer.max_availability_time,
            reason: GapReason::TruncatedSegment {
                expected_events: footer.event_count,
                found_events,
            },
        });
    }

    let expected_checksum = compute_segment_checksum(header, events);
    if footer.segment_checksum != expected_checksum {
        return Some(GapMarker {
            segment_id: header.segment_id,
            instrument: header.instrument,
            from_sequence: events.first().map(|e| e.sequence),
            to_sequence: events.last().map(|e| e.sequence),
            from_availability_time: events.first().map(|e| e.event.availability_time),
            to_availability_time: events.last().map(|e| e.event.availability_time),
            reason: GapReason::ChecksumMismatch {
                sequence: footer.last_sequence.unwrap_or(0),
                expected: expected_checksum,
                actual: footer.segment_checksum,
            },
        });
    }

    None
}

// --- Canonical deterministic SHA-256 checksum helpers ---

pub(crate) struct CanonicalHasher {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl CanonicalHasher {
    pub(crate) const fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.total_len += data.len() as u64;
        let mut offset = 0;

        if self.buffer_len > 0 {
            let need = 64 - self.buffer_len;
            if data.len() < need {
                self.buffer[self.buffer_len..self.buffer_len + data.len()].copy_from_slice(data);
                self.buffer_len += data.len();
                return;
            }
            self.buffer[self.buffer_len..64].copy_from_slice(&data[..need]);
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer_len = 0;
            offset = need;
        }

        while offset + 64 <= data.len() {
            let block: &[u8; 64] = data[offset..offset + 64].try_into().expect("64-byte slice");
            Self::compress(&mut self.state, block);
            offset += 64;
        }

        if offset < data.len() {
            let rem = data.len() - offset;
            self.buffer[..rem].copy_from_slice(&data[offset..]);
            self.buffer_len = rem;
        }
    }

    pub(crate) fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            Self::compress(&mut self.state, &block);
            self.buffer_len = 0;
        }

        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        Self::compress(&mut self.state, &block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub(crate) fn finish_u64(self) -> u64 {
        let digest = self.finalize();
        u64::from_le_bytes(digest[..8].try_into().expect("8-byte prefix"))
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        // Same FIPS 180-4 rounds, using the CPU's SHA instructions when present.
        sha2::compress256(state, &[(*block).into()]);
    }

    pub(crate) fn write_u8(&mut self, v: u8) {
        self.update(&[v]);
    }

    fn write_i8(&mut self, v: i8) {
        self.update(&[v as u8]);
    }

    pub(crate) fn write_u32(&mut self, v: u32) {
        self.update(&v.to_le_bytes());
    }

    pub(crate) fn write_u64(&mut self, v: u64) {
        self.update(&v.to_le_bytes());
    }

    pub(crate) fn write_i64(&mut self, v: i64) {
        self.update(&v.to_le_bytes());
    }

    pub(crate) fn write_str(&mut self, s: &str) {
        self.write_u64(s.len() as u64);
        self.update(s.as_bytes());
    }

    fn write_opt_u64(&mut self, v: Option<u64>) {
        match v {
            Some(inner) => {
                self.write_u8(1);
                self.write_u64(inner);
            }
            None => self.write_u8(0),
        }
    }

    fn write_opt_unix_ms(&mut self, v: Option<UnixMs>) {
        self.write_opt_u64(v.map(UnixMs::as_u64));
    }

    pub(crate) fn write_instrument(&mut self, instrument: InstrumentId) {
        self.write_str(&instrument.venue.to_string());
        self.write_str(&instrument.market_kind.to_string());
        self.write_str(instrument.ticker.as_str());
        match instrument.ticker.display_symbol() {
            Some(disp) => {
                self.write_u8(1);
                self.write_str(disp);
            }
            None => self.write_u8(0),
        }
        match instrument.contract_size {
            Some(cs) => {
                self.write_u8(1);
                self.write_i8(cs.power);
            }
            None => self.write_u8(0),
        }
    }

    fn write_units(&mut self, units: TickLotUnits) {
        self.write_i8(units.tick_size.power);
        self.write_i8(units.lot_size.power);
        match units.contract_size {
            Some(cs) => {
                self.write_u8(1);
                self.write_i8(cs.power);
            }
            None => self.write_u8(0),
        }
    }

    fn write_coverage(&mut self, coverage: UpdateCoverage) {
        let code = match coverage {
            UpdateCoverage::Complete => 0,
            UpdateCoverage::Snapshot => 1,
            UpdateCoverage::Partial => 2,
            UpdateCoverage::Gapped => 3,
            UpdateCoverage::Stale => 4,
        };
        self.write_u8(code);
    }

    fn write_trade(&mut self, trade: Trade) {
        self.write_u64(trade.time.as_u64());
        self.write_u8(u8::from(trade.is_sell));
        self.write_i64(trade.price.units);
        self.write_i64(trade.qty.units);
        let side_code = match trade.side {
            exchange::AggressorSide::NativeBuy => 0,
            exchange::AggressorSide::NativeSell => 1,
            exchange::AggressorSide::InferredBuy => 2,
            exchange::AggressorSide::InferredSell => 3,
            exchange::AggressorSide::Unknown => 4,
        };
        self.write_u8(side_code);
    }

    fn write_kline(&mut self, kline: ReplayKline) {
        self.write_u64(kline.time.as_u64());
        self.write_i64(kline.open.units);
        self.write_i64(kline.high.units);
        self.write_i64(kline.low.units);
        self.write_i64(kline.close.units);
        match kline.volume {
            ReplayVolume::TotalOnly(qty) => {
                self.write_u8(0);
                self.write_i64(qty.units);
            }
            ReplayVolume::BuySell(buy, sell) => {
                self.write_u8(1);
                self.write_i64(buy.units);
                self.write_i64(sell.units);
            }
            ReplayVolume::Classified {
                native_buy,
                native_sell,
                inferred_buy,
                inferred_sell,
                unknown,
            } => {
                self.write_u8(2);
                self.write_i64(native_buy.units);
                self.write_i64(native_sell.units);
                self.write_i64(inferred_buy.units);
                self.write_i64(inferred_sell.units);
                self.write_i64(unknown.units);
            }
        }
    }

    fn write_gap_reason(&mut self, reason: &GapReason) {
        match reason {
            GapReason::UpstreamCoverageGap => self.write_u8(0),
            GapReason::SequenceGap { expected, found } => {
                self.write_u8(1);
                self.write_u64(*expected);
                self.write_u64(*found);
            }
            GapReason::ChecksumMismatch {
                sequence,
                expected,
                actual,
            } => {
                self.write_u8(2);
                self.write_u64(*sequence);
                self.write_u64(*expected);
                self.write_u64(*actual);
            }
            GapReason::TruncatedSegment {
                expected_events,
                found_events,
            } => {
                self.write_u8(3);
                self.write_u64(*expected_events);
                self.write_u64(*found_events);
            }
            GapReason::MissingFooter => self.write_u8(4),
            GapReason::CorruptRecord { line, detail } => {
                self.write_u8(5);
                self.write_u64(*line as u64);
                self.write_str(detail);
            }
            GapReason::UnsupportedSchema { expected, found } => {
                self.write_u8(6);
                self.write_u32(*expected);
                self.write_u32(*found);
            }
            GapReason::OrderingViolation { detail } => {
                self.write_u8(7);
                self.write_str(detail);
            }
        }
    }

    fn write_depth_disabled_reason(&mut self, reason: &DepthDisabledReason) {
        match reason {
            DepthDisabledReason::BarOnlyHistory => self.write_u8(0),
            DepthDisabledReason::TradesOnlyHistory => self.write_u8(1),
            DepthDisabledReason::NoDepthSnapshotYet => self.write_u8(2),
            DepthDisabledReason::DepthGap { marker } => {
                self.write_u8(3);
                self.write_gap_marker(marker);
            }
        }
    }

    fn write_gap_marker(&mut self, marker: &GapMarker) {
        self.write_u64(marker.segment_id);
        self.write_instrument(marker.instrument);
        self.write_opt_u64(marker.from_sequence);
        self.write_opt_u64(marker.to_sequence);
        self.write_opt_unix_ms(marker.from_availability_time);
        self.write_opt_unix_ms(marker.to_availability_time);
        self.write_gap_reason(&marker.reason);
    }

    fn write_levels(&mut self, levels: &[ReplayDepthLevel]) {
        self.write_u64(levels.len() as u64);
        for level in levels {
            self.write_i64(level.price.units);
            self.write_i64(level.qty.units);
        }
    }

    fn write_history_kind(&mut self, kind: HistoryKind) {
        let code = match kind {
            HistoryKind::FullDepthAndTrades => 0,
            HistoryKind::TradesAndBars => 1,
            HistoryKind::BarOnly => 2,
        };
        self.write_u8(code);
    }
}

fn compute_event_checksum(
    schema_version: u32,
    segment_id: u64,
    sequence: u64,
    event: &NormalizedEvent,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-replay-event-v1");
    h.write_u32(schema_version);
    h.write_u64(segment_id);
    h.write_u64(sequence);
    h.write_instrument(event.instrument);
    h.write_u64(event.generation);
    h.write_u64(event.exchange_time.as_u64());
    h.write_opt_unix_ms(event.arrival_time);
    h.write_u64(event.availability_time.as_u64());
    h.write_opt_u64(event.source_sequence);
    h.write_opt_u64(event.prev_source_sequence);
    h.write_units(event.units);
    let SessionTag::ContinuousUtc { day_start } = event.session;
    h.write_u64(day_start.as_u64());
    h.write_coverage(event.coverage);

    match &event.payload {
        NormalizedEventPayload::DepthSnapshot { bids, asks } => {
            h.write_u8(0);
            h.write_levels(bids);
            h.write_levels(asks);
        }
        NormalizedEventPayload::DepthDelta { bids, asks } => {
            h.write_u8(1);
            h.write_levels(bids);
            h.write_levels(asks);
        }
        NormalizedEventPayload::Trade { trade } => {
            h.write_u8(2);
            h.write_trade(*trade);
        }
        NormalizedEventPayload::Bar {
            timeframe,
            kline,
            status,
        } => {
            h.write_u8(3);
            h.write_u64(timeframe.to_milliseconds());
            h.write_kline(*kline);
            let status_code = match status {
                BarStatus::Forming => 0,
                BarStatus::Completed => 1,
            };
            h.write_u8(status_code);
        }
        NormalizedEventPayload::Gap { marker } => {
            h.write_u8(4);
            h.write_gap_marker(marker);
        }
    }

    h.finish_u64()
}

fn compute_segment_checksum(header: &SegmentHeader, events: &[RecordedEvent]) -> u64 {
    segment_checksum_from_pairs(
        header,
        events.len() as u64,
        events.iter().map(|ev| (ev.sequence, ev.checksum)),
    )
}

/// The segment hash writes the event count before the events, so it cannot be
/// updated while the count is still unknown. A streaming writer keeps one
/// `u64` per event instead of the events themselves.
fn segment_checksum_from_pairs(
    header: &SegmentHeader,
    event_count: u64,
    pairs: impl Iterator<Item = (u64, u64)>,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-replay-segment-v1");
    h.write_u32(header.schema_version);
    h.write_u64(header.segment_id);
    h.write_instrument(header.instrument);
    h.write_history_kind(header.history_kind);
    h.write_u64(header.first_sequence);
    // Left out when absent, so older recordings keep their checksum.
    if let Some(unit) = header.size_unit {
        h.write_u8(unit as u8);
    }
    h.write_u64(event_count);
    for (sequence, checksum) in pairs {
        h.write_u64(sequence);
        h.write_u64(checksum);
    }
    h.finish_u64()
}

#[allow(clippy::too_many_arguments)]
fn compute_snapshot_checksum(
    schema_version: u32,
    instrument: InstrumentId,
    as_of: UnixMs,
    history_kind: HistoryKind,
    applied_event_count: u64,
    last_sequence: Option<u64>,
    depth_status: &DepthReconstructionStatus,
    depth: Option<&Depth>,
    trades: &[Trade],
    bars: &[ReplayBar],
    gap_markers: &[GapMarker],
    open_gap: Option<UnixMs>,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-replay-snapshot-v1");
    h.write_u32(schema_version);
    h.write_instrument(instrument);
    h.write_u64(as_of.as_u64());
    h.write_history_kind(history_kind);
    h.write_u64(applied_event_count);
    h.write_opt_u64(last_sequence);

    match depth_status {
        DepthReconstructionStatus::Available {
            snapshot_sequence,
            last_update_sequence,
            synced,
        } => {
            h.write_u8(1);
            h.write_u64(*snapshot_sequence);
            h.write_u64(*last_update_sequence);
            h.write_u8(u8::from(*synced));
        }
        DepthReconstructionStatus::Disabled { reason } => {
            h.write_u8(0);
            h.write_depth_disabled_reason(reason);
        }
    }

    match depth {
        Some(book) => {
            h.write_u8(1);
            h.write_u64(book.bids.len() as u64);
            for (p, q) in &book.bids {
                h.write_i64(p.units);
                h.write_i64(q.units);
            }
            h.write_u64(book.asks.len() as u64);
            for (p, q) in &book.asks {
                h.write_i64(p.units);
                h.write_i64(q.units);
            }
        }
        None => h.write_u8(0),
    }

    h.write_u64(trades.len() as u64);
    for &trade in trades {
        h.write_trade(trade);
    }

    h.write_u64(bars.len() as u64);
    for bar in bars {
        h.write_u64(bar.timeframe.to_milliseconds());
        h.write_kline(bar.kline);
        h.write_u64(bar.availability_time.as_u64());
        h.write_coverage(bar.coverage);
    }

    h.write_u64(gap_markers.len() as u64);
    for marker in gap_markers {
        h.write_gap_marker(marker);
    }

    // Only when open, so checksums without an open gap stay as they were.
    if let Some(end) = open_gap {
        h.write_str("open_gap");
        h.write_u64(end.as_u64());
    }

    h.finish_u64()
}

// ============================================================================
// M4.2 Deterministic Replay Playback Engine (Production Reducers + Seek Cancel)
// ============================================================================

/// Bounded playback rate multipliers supported by [`ReplayPlayer`].
///
/// Speed changes only the simulation clock rate per wall-clock tick; it never
/// alters event ordering, as-of join boundaries, or produced snapshots/ledgers.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub enum ReplaySpeed {
    X0_25,
    X0_5,
    #[default]
    X1,
    X2,
    X4,
    X8,
    X16,
}

impl ReplaySpeed {
    pub const ALL: [Self; 7] = [
        Self::X0_25,
        Self::X0_5,
        Self::X1,
        Self::X2,
        Self::X4,
        Self::X8,
        Self::X16,
    ];

    /// Exact rational `(numerator, denominator)` multiplier for drift-free
    /// deterministic simulation-clock arithmetic.
    pub const fn numerator_denominator(self) -> (u64, u64) {
        match self {
            Self::X0_25 => (1, 4),
            Self::X0_5 => (1, 2),
            Self::X1 => (1, 1),
            Self::X2 => (2, 1),
            Self::X4 => (4, 1),
            Self::X8 => (8, 1),
            Self::X16 => (16, 1),
        }
    }

    pub const fn factor(self) -> f64 {
        match self {
            Self::X0_25 => 0.25,
            Self::X0_5 => 0.5,
            Self::X1 => 1.0,
            Self::X2 => 2.0,
            Self::X4 => 4.0,
            Self::X8 => 8.0,
            Self::X16 => 16.0,
        }
    }

    pub fn try_from_factor(factor: f64) -> Result<Self, ReplayError> {
        if !factor.is_finite() {
            return Err(ReplayError::InvalidSpeed(factor.to_string()));
        }
        const EPS: f64 = 1e-9;
        for candidate in Self::ALL {
            if (candidate.factor() - factor).abs() <= EPS {
                return Ok(candidate);
            }
        }
        Err(ReplayError::InvalidSpeed(format!("{factor}x")))
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::X0_25 => "0.25x",
            Self::X0_5 => "0.5x",
            Self::X1 => "1x",
            Self::X2 => "2x",
            Self::X4 => "4x",
            Self::X8 => "8x",
            Self::X16 => "16x",
        }
    }
}

impl Display for ReplaySpeed {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Unit advanced by [`ReplayPlayer::step`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplayStepMode {
    /// Advance by exactly one canonical recorded event, setting the simulation
    /// clock to `clock.max(event.availability_time)`.
    #[default]
    Event,
    /// Advance the simulation clock to the next bar close boundary of `Timeframe`
    /// and apply all events with `availability_time <= new_clock`.
    BarBoundary(Timeframe),
}

/// Transport state of [`ReplayPlayer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PlaybackState {
    Paused,
    Playing,
    Completed,
}

/// Data completeness / integrity state observed during replay playback.
///
/// Any encountered [`GapMarker`], gapped depth update, or damaged segment
/// transitions this away from [`ReplayCompleteness::Complete`], and playback
/// over a damaged stream never silently presents as complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplayCompleteness {
    NotStarted,
    Complete,
    Gapped,
    Damaged,
}

impl ReplayCompleteness {
    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }

    pub const fn has_gap_or_damage(self) -> bool {
        matches!(self, Self::Gapped | Self::Damaged)
    }
}

/// Serializable mirror of [`BookChangeStatus`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplayBookChangeStatus {
    AwaitingSnapshot,
    Active,
    Suspended,
}

impl From<BookChangeStatus> for ReplayBookChangeStatus {
    fn from(value: BookChangeStatus) -> Self {
        match value {
            BookChangeStatus::AwaitingSnapshot => Self::AwaitingSnapshot,
            BookChangeStatus::Active => Self::Active,
            BookChangeStatus::Suspended => Self::Suspended,
        }
    }
}

/// Serializable mirror of a price-level entry in [`InferredBookTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplayBookChange {
    pub price: Price,
    pub prev_qty: Qty,
    pub new_qty: Qty,
    pub delta_units: i64,
}

/// Serializable mirror of a grouped trade side breakdown in [`TradeStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplayTradeBin {
    pub price: Price,
    pub native_buy: Qty,
    pub native_sell: Qty,
    pub inferred_buy: Qty,
    pub inferred_sell: Qty,
    pub unknown: Qty,
}

/// Canonical footprint price level extracted from [`KlineSeries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReplayFootprintLevel {
    pub price: Price,
    pub buy_qty: Qty,
    pub sell_qty: Qty,
}

/// Deterministic chart bar snapshot extracted from [`KlineSeries`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayChartBar {
    pub kline: ReplayKline,
    pub confirmed: bool,
    pub footprint_buy_qty: Qty,
    pub footprint_sell_qty: Qty,
    pub footprint_event_count: u64,
    pub footprint_delta_units: i64,
    pub footprint_poc_price: Option<Price>,
    pub footprint_levels: Vec<ReplayFootprintLevel>,
}

/// Canonical scanner ranking row extracted from [`HardenedScanner`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayScannerRow {
    pub rank: usize,
    pub bar_time: UnixMs,
    pub zone_id: String,
    pub timeframe_ms: u64,
    pub lower: Price,
    pub upper: Price,
    pub generation: u64,
    pub stale: bool,
    pub total: Option<i64>,
    pub total_is_partial: bool,
}

/// Event kind recorded in [`ReplayLedgerEntry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReplayLedgerEventKind {
    DepthSnapshot,
    DepthDelta,
    Trade,
    BarForming,
    BarCompleted,
    Gap,
}

/// Deterministic execution ledger entry for one applied replay event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayLedgerEntry {
    pub index: u64,
    pub segment_id: u64,
    pub sequence: u64,
    pub event_checksum: u64,
    pub exchange_time: UnixMs,
    pub availability_time: UnixMs,
    pub kind: ReplayLedgerEventKind,
    pub coverage: UpdateCoverage,
    pub scanner_accepted: Option<bool>,
    pub emitted_alerts: u64,
    pub entry_checksum: u64,
}

/// Append-only deterministic ledger of all events processed up to the simulation clock.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReplayLedger {
    pub entries: Vec<ReplayLedgerEntry>,
    pub ledger_checksum: u64,
}

impl ReplayLedger {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            ledger_checksum: compute_ledger_seed(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push(
        &mut self,
        segment_id: u64,
        sequence: u64,
        event_checksum: u64,
        exchange_time: UnixMs,
        availability_time: UnixMs,
        kind: ReplayLedgerEventKind,
        coverage: UpdateCoverage,
        scanner_accepted: Option<bool>,
        emitted_alerts: u64,
    ) {
        let index = self.entries.len() as u64;
        let entry_checksum = compute_ledger_entry_checksum(
            self.ledger_checksum,
            index,
            segment_id,
            sequence,
            event_checksum,
            exchange_time,
            availability_time,
            kind,
            coverage,
            scanner_accepted,
            emitted_alerts,
        );
        self.ledger_checksum = entry_checksum;
        self.entries.push(ReplayLedgerEntry {
            index,
            segment_id,
            sequence,
            event_checksum,
            exchange_time,
            availability_time,
            kind,
            coverage,
            scanner_accepted,
            emitted_alerts,
            entry_checksum,
        });
    }

    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>, ReplayError> {
        serde_json::to_vec(self).map_err(|e| ReplayError::Serialization(e.to_string()))
    }
}

/// Deterministic point-in-time snapshot produced by [`ReplayPlayer`] after
/// feeding normalized events through the production reducers:
/// - Chart series ingestion: [`KlineSeries::insert_time_trades`],
///   [`KlineSeries::update_latest_kline`] (forming), [`KlineSeries::insert_klines`] (completed)
/// - Ladder/book application: [`TradeStore::insert_trades`],
///   [`GroupedDepth::regroup_from_raw`], [`InferredBookTracker`], [`ChaseTracker`]
/// - Scanner ingest: [`HardenedScanner::push_feed_bar`] & [`scan_kline_series`]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayPlayerSnapshot {
    pub schema_version: u32,
    pub instrument: InstrumentId,
    pub as_of: UnixMs,
    pub history_kind: HistoryKind,
    pub completeness: ReplayCompleteness,
    pub applied_event_count: u64,
    pub last_sequence: Option<u64>,
    pub last_exchange_time: Option<UnixMs>,
    pub last_availability_time: Option<UnixMs>,
    pub depth_reconstruction: DepthReconstructionStatus,
    pub raw_bids: Vec<ReplayDepthLevel>,
    pub raw_asks: Vec<ReplayDepthLevel>,
    pub grouped_bids: Vec<ReplayDepthLevel>,
    pub grouped_asks: Vec<ReplayDepthLevel>,
    pub book_change_status: ReplayBookChangeStatus,
    pub bid_book_changes: Vec<ReplayBookChange>,
    pub ask_book_changes: Vec<ReplayBookChange>,
    pub ladder_trade_count: u64,
    pub ladder_trade_bins: Vec<ReplayTradeBin>,
    pub trades: Vec<Trade>,
    pub chart_series: BTreeMap<u64, Vec<ReplayChartBar>>,
    pub confirmed_bars: Vec<ReplayBar>,
    pub scanner_rankings: Vec<ReplayScannerRow>,
    pub scanner_stale_row_count: u64,
    pub scanner_alert_count: u64,
    pub gap_markers: Vec<GapMarker>,
    /// End time of the gap that still freezes fills; `None` once usable data has returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_gap: Option<UnixMs>,
    pub ledger_checksum: u64,
    pub snapshot_checksum: u64,
}

impl ReplayPlayerSnapshot {
    /// Deterministic canonical byte encoding of the full snapshot including
    /// [`Self::snapshot_checksum`] and [`Self::ledger_checksum`].
    pub fn to_canonical_bytes(&self) -> Result<Vec<u8>, ReplayError> {
        serde_json::to_vec(self).map_err(|e| ReplayError::Serialization(e.to_string()))
    }

    /// Project this player snapshot into the M4.1 [`ReplaySnapshot`] shape.
    pub fn to_m4_1_snapshot(&self) -> ReplaySnapshot {
        let depth = if self.depth_reconstruction.is_available() {
            Some(Depth {
                bids: self.raw_bids.iter().map(|l| (l.price, l.qty)).collect(),
                asks: self.raw_asks.iter().map(|l| (l.price, l.qty)).collect(),
            })
        } else {
            None
        };
        let snapshot_checksum = compute_snapshot_checksum(
            self.schema_version,
            self.instrument,
            self.as_of,
            self.history_kind,
            self.applied_event_count,
            self.last_sequence,
            &self.depth_reconstruction,
            depth.as_ref(),
            &self.trades,
            &self.confirmed_bars,
            &self.gap_markers,
            self.open_gap,
        );
        ReplaySnapshot {
            schema_version: self.schema_version,
            instrument: self.instrument,
            as_of: self.as_of,
            history_kind: self.history_kind,
            applied_event_count: self.applied_event_count,
            last_sequence: self.last_sequence,
            last_exchange_time: self.last_exchange_time,
            last_availability_time: self.last_availability_time,
            depth_reconstruction: self.depth_reconstruction.clone(),
            depth,
            trades: self.trades.clone(),
            bars: self.confirmed_bars.clone(),
            gap_markers: self.gap_markers.clone(),
            snapshot_checksum,
        }
    }
}

/// Completed background worker scan painted only when its `generation` matches
/// the player's current `worker_generation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayWorkerScan {
    pub generation: u64,
    pub as_of: UnixMs,
    pub series_scans: Vec<(Timeframe, SeriesZoneScan)>,
}

/// Configuration for [`ReplayPlayer`].
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayPlayerConfig {
    pub instrument: InstrumentId,
    pub ticker_info: TickerInfo,
    pub default_timeframe: Timeframe,
    pub price_step: PriceStep,
    pub scanner_config: OrderBlockConfig,
    pub step_mode: ReplayStepMode,
    pub initial_speed: ReplaySpeed,
    /// Unit the panes read quantities in. Segments recorded in the other unit
    /// are converted when they are loaded.
    pub size_unit: SizeUnit,
}

impl ReplayPlayerConfig {
    pub fn new(ticker_info: TickerInfo) -> Self {
        Self {
            instrument: ticker_info.instrument_id(),
            ticker_info,
            default_timeframe: Timeframe::M1,
            price_step: PriceStep::from(ticker_info.min_ticksize),
            scanner_config: OrderBlockConfig::default(),
            step_mode: ReplayStepMode::Event,
            initial_speed: ReplaySpeed::X1,
            size_unit: volume_size_unit(),
        }
    }

    pub fn with_timeframe(mut self, timeframe: Timeframe) -> Self {
        self.default_timeframe = timeframe;
        self
    }

    pub fn with_price_step(mut self, price_step: PriceStep) -> Self {
        self.price_step = price_step;
        self
    }

    pub fn with_scanner_config(mut self, scanner_config: OrderBlockConfig) -> Self {
        self.scanner_config = scanner_config;
        self
    }

    pub fn with_step_mode(mut self, step_mode: ReplayStepMode) -> Self {
        self.step_mode = step_mode;
        self
    }

    pub fn with_speed(mut self, speed: ReplaySpeed) -> Self {
        self.initial_speed = speed;
        self
    }
}

/// Converts recorded quantities the way the adapters do: at their own price,
/// and bar volume at the close.
#[derive(Debug, Clone, Copy)]
enum SizeConversion {
    BaseToQuote,
    QuoteToBase,
}

impl SizeConversion {
    /// `None` when the units match or the recorded one is unknown.
    fn between(recorded: Option<SizeUnit>, wanted: SizeUnit) -> Option<Self> {
        match (recorded?, wanted) {
            (SizeUnit::Base, SizeUnit::Quote) => Some(Self::BaseToQuote),
            (SizeUnit::Quote, SizeUnit::Base) => Some(Self::QuoteToBase),
            _ => None,
        }
    }

    fn qty(self, qty: Qty, price: Price) -> Qty {
        let price = price.to_f64();
        if qty.is_zero() || price <= 0.0 {
            return qty;
        }
        let converted = Qty::from_f64(match self {
            Self::BaseToQuote => qty.to_f64() * price,
            Self::QuoteToBase => qty.to_f64() / price,
        });
        // A depth level of zero means "removed", so a tiny one must not round to it.
        if converted.is_zero() {
            Qty::from_units(qty.units.signum())
        } else {
            converted
        }
    }

    /// Checksums are verified before this and not again afterwards.
    fn apply(self, payload: &mut NormalizedEventPayload) {
        match payload {
            NormalizedEventPayload::DepthSnapshot { bids, asks }
            | NormalizedEventPayload::DepthDelta { bids, asks } => {
                for level in bids.iter_mut().chain(asks) {
                    level.qty = self.qty(level.qty, level.price);
                }
            }
            NormalizedEventPayload::Trade { trade } => {
                trade.qty = self.qty(trade.qty, trade.price);
            }
            NormalizedEventPayload::Bar { kline, .. } => {
                let close = kline.close;
                match &mut kline.volume {
                    ReplayVolume::TotalOnly(qty) => *qty = self.qty(*qty, close),
                    ReplayVolume::BuySell(buy, sell) => {
                        *buy = self.qty(*buy, close);
                        *sell = self.qty(*sell, close);
                    }
                    ReplayVolume::Classified {
                        native_buy,
                        native_sell,
                        inferred_buy,
                        inferred_sell,
                        unknown,
                    } => {
                        for qty in [
                            native_buy,
                            native_sell,
                            inferred_buy,
                            inferred_sell,
                            unknown,
                        ] {
                            *qty = self.qty(*qty, close);
                        }
                    }
                }
            }
            NormalizedEventPayload::Gap { .. } => {}
        }
    }
}

#[derive(Debug, Clone)]
struct TimelineEntry {
    event: RecordedEvent,
    is_damage_gap: bool,
}

#[derive(Clone)]
struct ReplayReducers {
    config: ReplayPlayerConfig,
    history_kind: HistoryKind,
    completeness: ReplayCompleteness,
    applied_event_count: u64,
    last_sequence: Option<u64>,
    last_exchange_time: Option<UnixMs>,
    last_availability_time: Option<UnixMs>,
    raw_depth: Option<Depth>,
    depth_status: DepthReconstructionStatus,
    grouped_bids: GroupedDepth,
    grouped_asks: GroupedDepth,
    book_tracker: InferredBookTracker,
    chase_bid: ChaseTracker,
    chase_ask: ChaseTracker,
    ladder_trades: TradeStore,
    trades: Vec<Trade>,
    confirmed_bars: Vec<ReplayBar>,
    confirmed_bar_keys: std::collections::BTreeSet<(u64, UnixMs)>,
    chart_series: BTreeMap<Timeframe, KlineSeries>,
    confirmed_series: BTreeMap<Timeframe, KlineSeries>,
    confirmed_klines_by_tf: BTreeMap<Timeframe, Vec<Kline>>,
    scanner: HardenedScanner,
    active_gaps: Vec<GapMarker>,
    /// Gap end time while fills stay frozen; cleared when usable data returns.
    open_gap: Option<UnixMs>,
    ledger: ReplayLedger,
}

impl ReplayReducers {
    fn new(
        config: ReplayPlayerConfig,
        initial_history_kind: HistoryKind,
    ) -> Result<Self, ReplayError> {
        let scanner = HardenedScanner::new(config.scanner_config, 0)
            .map_err(|e| ReplayError::Scanner(e.to_string()))?;
        let mut chart_series = BTreeMap::new();
        let mut confirmed_series = BTreeMap::new();
        chart_series.insert(
            config.default_timeframe,
            KlineSeries::new_with_basis(
                config.ticker_info,
                SeriesColor::default(),
                Basis::Time(config.default_timeframe),
                config.price_step,
            ),
        );
        confirmed_series.insert(
            config.default_timeframe,
            KlineSeries::new_with_basis(
                config.ticker_info,
                SeriesColor::default(),
                Basis::Time(config.default_timeframe),
                config.price_step,
            ),
        );
        let depth_status = initial_depth_status(initial_history_kind);
        Ok(Self {
            config,
            history_kind: initial_history_kind,
            completeness: ReplayCompleteness::NotStarted,
            applied_event_count: 0,
            last_sequence: None,
            last_exchange_time: None,
            last_availability_time: None,
            raw_depth: None,
            depth_status,
            grouped_bids: GroupedDepth::new(),
            grouped_asks: GroupedDepth::new(),
            book_tracker: InferredBookTracker::new(),
            chase_bid: ChaseTracker::default(),
            chase_ask: ChaseTracker::default(),
            ladder_trades: TradeStore::new(),
            trades: Vec::new(),
            confirmed_bars: Vec::new(),
            confirmed_bar_keys: std::collections::BTreeSet::new(),
            chart_series,
            confirmed_series,
            confirmed_klines_by_tf: BTreeMap::new(),
            scanner,
            active_gaps: Vec::new(),
            open_gap: None,
            ledger: ReplayLedger::new(),
        })
    }

    /// Rough heap size, for bounding checkpoint memory. Errs high.
    fn approximate_bytes(&self) -> usize {
        // Trades are held here, in the ladder store and in every series.
        let trade_copies = 2 + self.chart_series.len() + self.confirmed_series.len();
        let levels = self
            .raw_depth
            .as_ref()
            .map_or(0, |book| book.bids.len() + book.asks.len());
        64 * 1024
            + self.trades.len() * trade_copies * (std::mem::size_of::<Trade>() + 16)
            + self.ledger.entries.len() * std::mem::size_of::<ReplayLedgerEntry>()
            + self.confirmed_bars.len() * 4 * 1024
            + levels * 4 * 48
    }

    fn ensure_series(&mut self, timeframe: Timeframe) {
        if !self.chart_series.contains_key(&timeframe) {
            let mut chart = KlineSeries::new_with_basis(
                self.config.ticker_info,
                SeriesColor::default(),
                Basis::Time(timeframe),
                self.config.price_step,
            );
            if !self.trades.is_empty() {
                chart.insert_time_trades(&self.trades);
            }
            self.chart_series.insert(timeframe, chart);
        }
        if !self.confirmed_series.contains_key(&timeframe) {
            let mut confirmed = KlineSeries::new_with_basis(
                self.config.ticker_info,
                SeriesColor::default(),
                Basis::Time(timeframe),
                self.config.price_step,
            );
            if !self.trades.is_empty() {
                confirmed.insert_time_trades(&self.trades);
            }
            self.confirmed_series.insert(timeframe, confirmed);
        }
    }

    fn apply_history_kind(&mut self, history_kind: HistoryKind) {
        self.history_kind = history_kind;
        match history_kind {
            HistoryKind::BarOnly => {
                self.raw_depth = None;
                self.grouped_bids = GroupedDepth::new();
                self.grouped_asks = GroupedDepth::new();
                self.book_tracker.reset_uninit();
                self.chase_bid.reset();
                self.chase_ask.reset();
                if !matches!(
                    self.depth_status,
                    DepthReconstructionStatus::Disabled {
                        reason: DepthDisabledReason::DepthGap { .. }
                    }
                ) {
                    self.depth_status = DepthReconstructionStatus::Disabled {
                        reason: DepthDisabledReason::BarOnlyHistory,
                    };
                }
            }
            HistoryKind::TradesAndBars => {
                self.raw_depth = None;
                self.grouped_bids = GroupedDepth::new();
                self.grouped_asks = GroupedDepth::new();
                self.book_tracker.reset_uninit();
                self.chase_bid.reset();
                self.chase_ask.reset();
                if !matches!(
                    self.depth_status,
                    DepthReconstructionStatus::Disabled {
                        reason: DepthDisabledReason::DepthGap { .. }
                    }
                ) {
                    self.depth_status = DepthReconstructionStatus::Disabled {
                        reason: DepthDisabledReason::TradesOnlyHistory,
                    };
                }
            }
            HistoryKind::FullDepthAndTrades => {}
        }
    }

    fn mark_gap(&mut self, marker: GapMarker, is_damage_gap: bool) {
        let resumed_at = marker
            .to_availability_time
            .or(self.last_availability_time)
            .unwrap_or(UnixMs::ZERO);
        self.ladder_trades.mark_gap(resumed_at);
        for series in self
            .chart_series
            .values_mut()
            .chain(self.confirmed_series.values_mut())
        {
            series.mark_trade_gap(resumed_at);
        }
        self.active_gaps.push(marker.clone());
        self.completeness = if is_damage_gap || self.completeness == ReplayCompleteness::Damaged {
            ReplayCompleteness::Damaged
        } else {
            ReplayCompleteness::Gapped
        };
        if self.history_kind.supports_depth() || is_damage_gap {
            self.raw_depth = None;
            self.grouped_bids = GroupedDepth::new();
            self.grouped_asks = GroupedDepth::new();
            self.book_tracker.suspend();
            self.chase_bid.reset();
            self.chase_ask.reset();
            self.depth_status = DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::DepthGap { marker },
            };
        }
        self.open_gap = Some(resumed_at);
    }

    /// Clears the open gap once data strictly later than its end arrives.
    fn clear_open_gap_before(&mut self, availability_time: UnixMs) {
        if let Some(end) = self.open_gap
            && availability_time > end
        {
            self.open_gap = None;
        }
    }

    fn apply_entry(&mut self, entry: &TimelineEntry) -> Result<bool, ReplayError> {
        let rec = &entry.event;
        let ev = &rec.event;

        self.applied_event_count = self.applied_event_count.saturating_add(1);
        self.last_sequence = Some(rec.sequence);
        self.last_exchange_time = Some(ev.exchange_time);
        self.last_availability_time = Some(ev.availability_time);

        if self.completeness == ReplayCompleteness::NotStarted {
            self.completeness = ReplayCompleteness::Complete;
        }

        if ev.coverage == UpdateCoverage::Gapped
            && matches!(
                ev.payload,
                NormalizedEventPayload::DepthSnapshot { .. }
                    | NormalizedEventPayload::DepthDelta { .. }
            )
        {
            let marker = GapMarker {
                segment_id: rec.segment_id,
                instrument: self.config.instrument,
                from_sequence: Some(rec.sequence),
                to_sequence: Some(rec.sequence),
                from_availability_time: Some(ev.availability_time),
                to_availability_time: Some(ev.availability_time),
                reason: GapReason::UpstreamCoverageGap,
            };
            self.mark_gap(marker, entry.is_damage_gap);
            self.ledger.push(
                rec.segment_id,
                rec.sequence,
                rec.checksum,
                ev.exchange_time,
                ev.availability_time,
                ReplayLedgerEventKind::Gap,
                ev.coverage,
                None,
                0,
            );
            return Ok(false);
        }

        let mut scan_relevant = false;

        match &ev.payload {
            NormalizedEventPayload::DepthSnapshot { bids, asks } => {
                if self.history_kind.supports_depth() {
                    let depth = Depth {
                        bids: bids.iter().map(|l| (l.price, l.qty)).collect(),
                        asks: asks.iter().map(|l| (l.price, l.qty)).collect(),
                    };
                    self.grouped_bids.regroup_from_raw(
                        &depth.bids,
                        Side::Bid,
                        self.config.price_step,
                    );
                    self.grouped_asks.regroup_from_raw(
                        &depth.asks,
                        Side::Ask,
                        self.config.price_step,
                    );
                    self.book_tracker
                        .resync_from_snapshot(&self.grouped_bids.orders, &self.grouped_asks.orders);
                    let chase_window = Duration::from_secs(30);
                    self.chase_bid.update(
                        depth.bids.last_key_value().map(|(p, _)| *p),
                        true,
                        ev.exchange_time,
                        chase_window,
                    );
                    self.chase_ask.update(
                        depth.asks.first_key_value().map(|(p, _)| *p),
                        false,
                        ev.exchange_time,
                        chase_window,
                    );
                    self.raw_depth = Some(depth);
                    self.depth_status = DepthReconstructionStatus::Available {
                        snapshot_sequence: rec.sequence,
                        last_update_sequence: rec.sequence,
                        synced: true,
                    };
                    self.open_gap = None;
                }
                self.ledger.push(
                    rec.segment_id,
                    rec.sequence,
                    rec.checksum,
                    ev.exchange_time,
                    ev.availability_time,
                    ReplayLedgerEventKind::DepthSnapshot,
                    ev.coverage,
                    None,
                    0,
                );
            }
            NormalizedEventPayload::DepthDelta { bids, asks } => {
                if self.history_kind.supports_depth()
                    && let (
                        Some(book),
                        DepthReconstructionStatus::Available {
                            snapshot_sequence,
                            synced: true,
                            ..
                        },
                    ) = (&mut self.raw_depth, &self.depth_status)
                {
                    apply_delta_levels(&mut book.bids, bids);
                    apply_delta_levels(&mut book.asks, asks);
                    let changed_bids = self.grouped_bids.regroup_changed(
                        &book.bids,
                        bids.iter().map(|level| level.price),
                        Side::Bid,
                        self.config.price_step,
                    );
                    let changed_asks = self.grouped_asks.regroup_changed(
                        &book.asks,
                        asks.iter().map(|level| level.price),
                        Side::Ask,
                        self.config.price_step,
                    );
                    self.book_tracker.derive_changed(
                        &self.grouped_bids.orders,
                        &self.grouped_asks.orders,
                        &changed_bids,
                        &changed_asks,
                    );
                    let chase_window = Duration::from_secs(30);
                    self.chase_bid.update(
                        book.bids.last_key_value().map(|(p, _)| *p),
                        true,
                        ev.exchange_time,
                        chase_window,
                    );
                    self.chase_ask.update(
                        book.asks.first_key_value().map(|(p, _)| *p),
                        false,
                        ev.exchange_time,
                        chase_window,
                    );
                    self.depth_status = DepthReconstructionStatus::Available {
                        snapshot_sequence: *snapshot_sequence,
                        last_update_sequence: rec.sequence,
                        synced: true,
                    };
                }
                self.ledger.push(
                    rec.segment_id,
                    rec.sequence,
                    rec.checksum,
                    ev.exchange_time,
                    ev.availability_time,
                    ReplayLedgerEventKind::DepthDelta,
                    ev.coverage,
                    None,
                    0,
                );
            }
            NormalizedEventPayload::Trade { trade } => {
                if !self.history_kind.supports_depth() {
                    self.clear_open_gap_before(ev.availability_time);
                }
                self.trades.push(*trade);
                let trade_slice = std::slice::from_ref(trade);
                self.ladder_trades
                    .insert_trades(trade_slice, self.config.price_step);
                for series in self.chart_series.values_mut() {
                    series.insert_time_trades(trade_slice);
                }
                for series in self.confirmed_series.values_mut() {
                    series.insert_time_trades(trade_slice);
                }
                self.ledger.push(
                    rec.segment_id,
                    rec.sequence,
                    rec.checksum,
                    ev.exchange_time,
                    ev.availability_time,
                    ReplayLedgerEventKind::Trade,
                    ev.coverage,
                    None,
                    0,
                );
            }
            NormalizedEventPayload::Bar {
                timeframe,
                kline,
                status,
            } => {
                self.ensure_series(*timeframe);
                let exchange_kline = Kline::from(*kline);
                let feed_bar = ScannerFeedBar {
                    instrument: ev.instrument,
                    timeframe: *timeframe,
                    price_step: self.config.price_step,
                    min_ticksize: self.config.ticker_info.min_ticksize,
                    kline: exchange_kline,
                    status: *status,
                    generation: ev.generation,
                    session: Some(ev.session),
                    coverage: Some(ev.coverage),
                    event_lag_ms: Some(ev.availability_time.saturating_diff(ev.exchange_time)),
                    observed_flow_units: kline_flow_units(exchange_kline),
                };
                let step_result: FeedStepResult = self
                    .scanner
                    .push_feed_bar(feed_bar)
                    .map_err(|e| ReplayError::Scanner(e.to_string()))?;

                let kind = match status {
                    BarStatus::Forming => {
                        if let Some(series) = self.chart_series.get_mut(timeframe) {
                            series.update_latest_kline(&exchange_kline, Basis::Time(*timeframe));
                        }
                        ReplayLedgerEventKind::BarForming
                    }
                    BarStatus::Completed => {
                        if !self.history_kind.supports_depth() {
                            self.clear_open_gap_before(ev.availability_time);
                        }
                        if let Some(series) = self.chart_series.get_mut(timeframe) {
                            series.insert_klines(
                                std::slice::from_ref(&exchange_kline),
                                Basis::Time(*timeframe),
                            );
                        }
                        if let Some(series) = self.confirmed_series.get_mut(timeframe) {
                            series.insert_klines(
                                std::slice::from_ref(&exchange_kline),
                                Basis::Time(*timeframe),
                            );
                        }
                        self.confirmed_klines_by_tf
                            .entry(*timeframe)
                            .or_default()
                            .push(exchange_kline);
                        self.confirmed_bars.push(ReplayBar {
                            timeframe: *timeframe,
                            kline: *kline,
                            availability_time: ev.availability_time,
                            coverage: ev.coverage,
                        });
                        self.confirmed_bar_keys
                            .insert((timeframe.to_milliseconds(), kline.time));
                        scan_relevant = true;
                        ReplayLedgerEventKind::BarCompleted
                    }
                };

                self.ledger.push(
                    rec.segment_id,
                    rec.sequence,
                    rec.checksum,
                    ev.exchange_time,
                    ev.availability_time,
                    kind,
                    ev.coverage,
                    Some(step_result.accepted),
                    step_result.emitted_alerts.len() as u64,
                );
            }
            NormalizedEventPayload::Gap { marker } => {
                self.mark_gap(marker.clone(), entry.is_damage_gap);
                self.ledger.push(
                    rec.segment_id,
                    rec.sequence,
                    rec.checksum,
                    ev.exchange_time,
                    ev.availability_time,
                    ReplayLedgerEventKind::Gap,
                    ev.coverage,
                    None,
                    0,
                );
            }
        }

        Ok(scan_relevant)
    }

    fn snapshot(&self, as_of: UnixMs) -> ReplayPlayerSnapshot {
        let (raw_bids, raw_asks) = match &self.raw_depth {
            Some(book) => (
                canonical_levels_from_map(&book.bids),
                canonical_levels_from_map(&book.asks),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let grouped_bids = canonical_levels_from_map(&self.grouped_bids.orders);
        let grouped_asks = canonical_levels_from_map(&self.grouped_asks.orders);
        let book_change_status = ReplayBookChangeStatus::from(self.book_tracker.status());
        let bid_book_changes = self
            .book_tracker
            .bid_changes()
            .iter()
            .map(|(&price, c)| ReplayBookChange {
                price,
                prev_qty: c.prev_qty,
                new_qty: c.new_qty,
                delta_units: c.delta_units,
            })
            .collect::<Vec<_>>();
        let ask_book_changes = self
            .book_tracker
            .ask_changes()
            .iter()
            .map(|(&price, c)| ReplayBookChange {
                price,
                prev_qty: c.prev_qty,
                new_qty: c.new_qty,
                delta_units: c.delta_units,
            })
            .collect::<Vec<_>>();
        let ladder_trade_count = self.ladder_trades.raw.len() as u64;
        let ladder_trade_bins = self
            .ladder_trades
            .price_side_breakdowns()
            .into_iter()
            .map(|(price, b)| ReplayTradeBin {
                price,
                native_buy: b.native_buy,
                native_sell: b.native_sell,
                inferred_buy: b.inferred_buy,
                inferred_sell: b.inferred_sell,
                unknown: b.unknown,
            })
            .collect::<Vec<_>>();

        let mut chart_series = BTreeMap::new();
        for (&tf, series) in &self.chart_series {
            let tf_ms = tf.to_milliseconds();
            let mut bars = Vec::with_capacity(series.point_count());
            for pt in series.points() {
                let confirmed = self.confirmed_bar_keys.contains(&(tf_ms, pt.kline.time));
                let summary = pt.footprint.trade_summary();
                let delta = pt.bar_delta_summary();
                let mut footprint_levels: Vec<ReplayFootprintLevel> = pt
                    .footprint
                    .trades
                    .iter()
                    .map(|(&price, g)| ReplayFootprintLevel {
                        price,
                        buy_qty: g.buy_qty,
                        sell_qty: g.sell_qty,
                    })
                    .collect();
                footprint_levels.sort_by_key(|l| l.price);
                bars.push(ReplayChartBar {
                    kline: ReplayKline::from(*pt.kline),
                    confirmed,
                    footprint_buy_qty: summary.map_or(Qty::ZERO, |s| s.buy_qty),
                    footprint_sell_qty: summary.map_or(Qty::ZERO, |s| s.sell_qty),
                    footprint_event_count: delta.event_count,
                    footprint_delta_units: delta.delta.units,
                    footprint_poc_price: pt.footprint.poc.map(|p| p.price),
                    footprint_levels,
                });
            }
            chart_series.insert(tf_ms, bars);
        }

        let scanner_rankings: Vec<ReplayScannerRow> = self
            .scanner
            .latest_rankings()
            .map(|(_, rows)| {
                rows.iter()
                    .map(|r| ReplayScannerRow {
                        rank: r.rank,
                        bar_time: r.bar_time,
                        zone_id: r.zone_id.clone(),
                        timeframe_ms: r.timeframe.to_milliseconds(),
                        lower: r.lower,
                        upper: r.upper,
                        generation: r.generation,
                        stale: r.stale,
                        total: r.total,
                        total_is_partial: r.total_is_partial,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let scanner_stale_row_count = self.scanner.stale_rows().len() as u64;
        let scanner_alert_count = self.scanner.alert_history().len() as u64;
        let ledger_checksum = self.ledger.ledger_checksum;

        let snapshot_checksum = compute_player_snapshot_checksum(
            REPLAY_SCHEMA_VERSION,
            self.config.instrument,
            as_of,
            self.history_kind,
            self.completeness,
            self.applied_event_count,
            self.last_sequence,
            self.last_exchange_time,
            self.last_availability_time,
            &self.depth_status,
            &raw_bids,
            &raw_asks,
            &grouped_bids,
            &grouped_asks,
            book_change_status,
            &bid_book_changes,
            &ask_book_changes,
            ladder_trade_count,
            &ladder_trade_bins,
            &self.trades,
            &chart_series,
            &self.confirmed_bars,
            &scanner_rankings,
            scanner_stale_row_count,
            scanner_alert_count,
            &self.active_gaps,
            self.open_gap,
            ledger_checksum,
        );

        ReplayPlayerSnapshot {
            schema_version: REPLAY_SCHEMA_VERSION,
            instrument: self.config.instrument,
            as_of,
            history_kind: self.history_kind,
            completeness: self.completeness,
            applied_event_count: self.applied_event_count,
            last_sequence: self.last_sequence,
            last_exchange_time: self.last_exchange_time,
            last_availability_time: self.last_availability_time,
            depth_reconstruction: self.depth_status.clone(),
            raw_bids,
            raw_asks,
            grouped_bids,
            grouped_asks,
            book_change_status,
            bid_book_changes,
            ask_book_changes,
            ladder_trade_count,
            ladder_trade_bins,
            trades: self.trades.clone(),
            chart_series,
            confirmed_bars: self.confirmed_bars.clone(),
            scanner_rankings,
            scanner_stale_row_count,
            scanner_alert_count,
            gap_markers: self.active_gaps.clone(),
            open_gap: self.open_gap,
            ledger_checksum,
            snapshot_checksum,
        }
    }
}

/// Optional worker hook invoked at the start of each bounded scan job
/// (generation, as-of). `None` in production; the dashboard test surface
/// installs a barrier hook to deterministically pause a worker job.
pub type ReplayWorkerHook = Arc<dyn Fn(u64, UnixMs) + Send + Sync>;

/// Reducer state after `cursor` timeline entries, applied from the start with
/// `history_kind` as the initial kind.
struct Checkpoint {
    cursor: usize,
    history_kind: HistoryKind,
    bytes: usize,
    reducers: ReplayReducers,
}

/// In-memory seek checkpoints, evenly spaced. When either bound is exceeded
/// the spacing doubles and every other checkpoint is discarded.
struct Checkpoints {
    entries: Vec<Checkpoint>,
    interval: usize,
    max_count: usize,
    max_bytes: usize,
}

impl Checkpoints {
    const INTERVAL: usize = 1_000;
    const MAX_COUNT: usize = 32;
    /// Bound on the estimated size of all checkpoints together.
    const MAX_BYTES: usize = 128 * 1024 * 1024;

    fn new() -> Self {
        Self {
            entries: Vec::new(),
            interval: Self::INTERVAL,
            max_count: Self::MAX_COUNT,
            max_bytes: Self::MAX_BYTES,
        }
    }

    fn offer(&mut self, cursor: usize, history_kind: HistoryKind, reducers: &ReplayReducers) {
        if !cursor.is_multiple_of(self.interval) {
            return;
        }
        let Err(position) = self
            .entries
            .binary_search_by_key(&(cursor, history_kind), |c| (c.cursor, c.history_kind))
        else {
            return;
        };
        self.entries.insert(
            position,
            Checkpoint {
                cursor,
                history_kind,
                bytes: reducers.approximate_bytes(),
                reducers: reducers.clone(),
            },
        );
        while self.entries.len() > self.max_count
            || self.entries.iter().map(|c| c.bytes).sum::<usize>() > self.max_bytes
        {
            self.interval = self.interval.saturating_mul(2);
            let interval = self.interval;
            self.entries.retain(|c| c.cursor.is_multiple_of(interval));
        }
    }

    /// The latest checkpoint at or before `cursor`.
    fn nearest(&self, cursor: usize, history_kind: HistoryKind) -> Option<&Checkpoint> {
        self.entries
            .iter()
            .rev()
            .find(|c| c.cursor <= cursor && c.history_kind == history_kind)
    }
}

struct ReplayWorkerJob {
    generation: u64,
    as_of: UnixMs,
    ticker_info: TickerInfo,
    price_step: PriceStep,
    scanner_config: OrderBlockConfig,
    confirmed_klines_by_tf: BTreeMap<Timeframe, Vec<Kline>>,
    trades: Vec<Trade>,
    worker_hook: Option<ReplayWorkerHook>,
}

struct ReplayWorkerResult {
    generation: u64,
    as_of: UnixMs,
    cancelled: bool,
    series_scans: Vec<(Timeframe, SeriesZoneScan)>,
}

fn scan_kline_series_interruptible(
    series: &KlineSeries,
    as_of: UnixMs,
    ob_config: OrderBlockConfig,
    active_generation: &AtomicU64,
    generation: u64,
) -> Option<SeriesZoneScan> {
    let closed_bar_count = closed_bar_count_in_series(series, as_of);
    let mut scanner = OrderBlockScanner::new(series.tick_size(), ob_config).ok()?;

    for index in 0..closed_bar_count {
        if index & 63 == 0 && active_generation.load(Ordering::Acquire) != generation {
            return None;
        }
        let Some(point) = series.point_at(index) else {
            break;
        };
        scanner
            .push_bar(ScannerBar::completed(index, *point.kline))
            .ok()?;
    }

    Some(SeriesZoneScan {
        closed_bar_count,
        order_blocks: scanner.order_blocks().to_vec(),
        footprint_imbalance_zones: Vec::new(),
    })
}

type ReplayWorkerHandles = (
    Option<SyncSender<ReplayWorkerJob>>,
    Option<Receiver<ReplayWorkerResult>>,
    Option<std::thread::JoinHandle<()>>,
);

fn spawn_replay_worker(
    active_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
) -> ReplayWorkerHandles {
    let (job_tx, job_rx) = sync_channel::<ReplayWorkerJob>(1);
    let (result_tx, result_rx) = sync_channel::<ReplayWorkerResult>(1);
    match std::thread::Builder::new()
        .name("replay-scan-worker".to_string())
        .spawn(move || {
            while let Ok(job) = job_rx.recv() {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Some(hook) = &job.worker_hook {
                    hook(job.generation, job.as_of);
                }
                if shutdown.load(Ordering::Acquire) {
                    break;
                }

                let mut cancelled = shutdown.load(Ordering::Acquire)
                    || active_generation.load(Ordering::Acquire) != job.generation;
                let mut series_scans = Vec::new();
                if !cancelled {
                    for (&tf, klines) in &job.confirmed_klines_by_tf {
                        if shutdown.load(Ordering::Acquire)
                            || active_generation.load(Ordering::Acquire) != job.generation
                        {
                            cancelled = true;
                            break;
                        }
                        let mut series = KlineSeries::new_with_basis(
                            job.ticker_info,
                            SeriesColor::default(),
                            Basis::Time(tf),
                            job.price_step,
                        );
                        if !job.trades.is_empty() {
                            series.insert_time_trades(&job.trades);
                        }
                        if shutdown.load(Ordering::Acquire)
                            || active_generation.load(Ordering::Acquire) != job.generation
                        {
                            cancelled = true;
                            break;
                        }
                        series.insert_klines(klines, Basis::Time(tf));
                        if let Some(scan) = scan_kline_series_interruptible(
                            &series,
                            job.as_of,
                            job.scanner_config,
                            &active_generation,
                            job.generation,
                        ) {
                            series_scans.push((tf, scan));
                        } else if shutdown.load(Ordering::Acquire)
                            || active_generation.load(Ordering::Acquire) != job.generation
                        {
                            cancelled = true;
                            break;
                        }
                    }
                }
                if shutdown.load(Ordering::Acquire)
                    || active_generation.load(Ordering::Acquire) != job.generation
                {
                    cancelled = true;
                }
                if shutdown.load(Ordering::Acquire) {
                    break;
                }

                let result = ReplayWorkerResult {
                    generation: job.generation,
                    as_of: job.as_of,
                    cancelled,
                    series_scans,
                };
                if result_tx.send(result).is_err() {
                    break;
                }
            }
        }) {
        Ok(handle) => (Some(job_tx), Some(result_rx), Some(handle)),
        Err(_) => (None, None, None),
    }
}

/// One applied recorded event, handed to a visitor in timeline order.
pub struct ReplayTick<'a> {
    /// Clock after this event (its availability time).
    pub as_of: UnixMs,
    pub instrument: InstrumentId,
    pub payload: &'a NormalizedEventPayload,
    /// `None` while the book is not in sync.
    pub depth: Option<&'a Depth>,
    /// History kind in force for this event.
    pub history: HistoryKind,
    /// Gap end that freezes fills after this event, if any.
    pub open_gap: Option<UnixMs>,
}

/// Deterministic point-in-time replay player driving the live production reducers
/// (`KlineSeries`, ladder `TradeStore` / `GroupedDepth` / `InferredBookTracker`,
/// and `HardenedScanner` / `scan_kline_series`) with transport controls and
/// generation-stamped bounded-worker cancellation on seek.
pub struct ReplayPlayer {
    timeline: Vec<TimelineEntry>,
    checkpoints: Checkpoints,
    segment_windows: Vec<(Option<UnixMs>, HistoryKind)>,
    stream_damage_gaps: Vec<GapMarker>,
    cursor: usize,
    clock: UnixMs,
    state: PlaybackState,
    speed: ReplaySpeed,
    step_mode: ReplayStepMode,
    sub_ms_remainder: u64,
    reducers: ReplayReducers,
    worker_generation: u64,
    active_generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    dirty: bool,
    in_flight_generation: Option<u64>,
    cancelled_jobs_count: u64,
    stale_results_discarded_count: u64,
    coalesced_jobs_count: u64,
    completed_scans_count: u64,
    painted_worker_scan: Option<ReplayWorkerScan>,
    job_tx: Option<SyncSender<ReplayWorkerJob>>,
    result_rx: Option<Receiver<ReplayWorkerResult>>,
    worker: Option<std::thread::JoinHandle<()>>,
    worker_hook: Option<ReplayWorkerHook>,
}

impl Drop for ReplayPlayer {
    fn drop(&mut self) {
        // `std::thread::JoinHandle` has no stable bounded-timeout join, so
        // signal shutdown via flag + generation invalidation and close both
        // channels first, then join only if the worker has already finished.
        // Otherwise drop the handle without blocking so `exit_replay_session`
        // cannot block the UI thread; the worker exits at its next step check
        // (every <= 64 bars) or closed-channel send/recv.
        self.shutdown.store(true, Ordering::Release);
        self.active_generation.store(u64::MAX, Ordering::Release);
        drop(self.job_tx.take());
        drop(self.result_rx.take());
        if let Some(handle) = self.worker.take()
            && handle.is_finished()
        {
            let _ = handle.join();
        }
    }
}

impl ReplayPlayer {
    /// Construct a [`ReplayPlayer`] from a verified [`ReplayStream`].
    pub fn new(stream: ReplayStream, config: ReplayPlayerConfig) -> Result<Self, ReplayError> {
        Self::from_parts(stream.segments, Vec::new(), Vec::new(), config)
    }

    /// Construct a [`ReplayPlayer`] from the result of
    /// [`ReplayStream::load_jsonl_segments`], preserving intact segments and
    /// valid prefixes while visibly surfacing any damaged segment [`GapMarker`]s.
    pub fn from_load_result(
        load_result: Result<ReplayStream, StreamLoadError>,
        config: ReplayPlayerConfig,
    ) -> Result<Self, ReplayError> {
        match load_result {
            Ok(stream) => Self::new(stream, config),
            Err(err) => Self::from_parts(
                err.intact_segments,
                err.damaged_segments,
                err.gap_markers,
                config,
            ),
        }
    }

    /// Load JSONL segments into a [`ReplayPlayer`], surfacing any damaged
    /// segments as explicit [`GapMarker`]s instead of silently dropping them.
    pub fn from_jsonl_segments_allow_damaged<I, S>(
        inputs: I,
        config: ReplayPlayerConfig,
    ) -> Result<Self, ReplayError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::from_load_result(ReplayStream::load_jsonl_segments(inputs), config)
    }

    fn from_parts(
        intact_segments: Vec<ReplaySegment>,
        damaged_segments: Vec<SegmentLoadError>,
        _all_gaps: Vec<GapMarker>,
        config: ReplayPlayerConfig,
    ) -> Result<Self, ReplayError> {
        let mut matching_intact: Vec<ReplaySegment> = intact_segments
            .into_iter()
            .filter(|s| s.header.instrument == config.instrument)
            .collect();
        matching_intact.sort_by_key(|s| s.header.first_sequence);

        let matching_damaged: Vec<SegmentLoadError> = damaged_segments
            .into_iter()
            .filter(|d| d.instrument.is_none_or(|inst| inst == config.instrument))
            .collect();

        if matching_intact.is_empty() && matching_damaged.is_empty() {
            return Err(ReplayError::InstrumentNotFound(Box::new(config.instrument)));
        }

        let mut segment_windows: Vec<(Option<UnixMs>, HistoryKind)> = matching_intact
            .iter()
            .map(|s| (s.footer.min_availability_time, s.header.history_kind))
            .collect();
        if segment_windows.is_empty() {
            segment_windows.push((Some(UnixMs::ZERO), HistoryKind::FullDepthAndTrades));
        }

        let mut timeline: Vec<TimelineEntry> = Vec::new();
        for seg in matching_intact {
            let conversion = SizeConversion::between(seg.header.size_unit, config.size_unit);
            for mut ev in seg.events {
                if let Some(conversion) = conversion {
                    conversion.apply(&mut ev.event.payload);
                }
                timeline.push(TimelineEntry {
                    event: ev,
                    is_damage_gap: false,
                });
            }
        }

        let mut stream_damage_gaps = Vec::new();
        let units = config.ticker_info.tick_lot_units();
        for seg_err in matching_damaged {
            let conversion = SizeConversion::between(seg_err.size_unit, config.size_unit);
            for ev in &seg_err.valid_prefix {
                let mut ev = ev.clone();
                if let Some(conversion) = conversion {
                    conversion.apply(&mut ev.event.payload);
                }
                timeline.push(TimelineEntry {
                    event: ev,
                    is_damage_gap: false,
                });
            }
            for mut gap in seg_err.gaps {
                if seg_err.instrument.is_none() {
                    gap.instrument = config.instrument;
                }
                stream_damage_gaps.push(gap.clone());
                let gap_avail = gap
                    .to_availability_time
                    .or(gap.from_availability_time)
                    .or_else(|| {
                        seg_err
                            .valid_prefix
                            .last()
                            .map(|e| e.event.availability_time)
                    })
                    .unwrap_or(UnixMs::ZERO);
                let gap_seq = gap.from_sequence.unwrap_or_else(|| {
                    seg_err
                        .valid_prefix
                        .last()
                        .map_or(0, |e| e.sequence.saturating_add(1))
                });
                let synthetic = RecordedEvent {
                    schema_version: REPLAY_SCHEMA_VERSION,
                    segment_id: gap.segment_id,
                    sequence: gap_seq,
                    event: NormalizedEvent::gap(gap, units, gap_avail, gap_avail),
                    checksum: 0,
                };
                timeline.push(TimelineEntry {
                    event: synthetic,
                    is_damage_gap: true,
                });
            }
        }

        timeline.sort_by_key(|entry| {
            (
                entry.event.event.availability_time,
                entry.event.event.exchange_time,
                entry.event.sequence,
                entry.is_damage_gap,
            )
        });

        let initial_history_kind = history_kind_from_windows(&segment_windows, UnixMs::ZERO);
        let reducers = ReplayReducers::new(config.clone(), initial_history_kind)?;

        let active_generation = Arc::new(AtomicU64::new(1));
        let shutdown = Arc::new(AtomicBool::new(false));
        let (job_tx, result_rx, worker) =
            spawn_replay_worker(Arc::clone(&active_generation), Arc::clone(&shutdown));

        Ok(Self {
            timeline,
            checkpoints: Checkpoints::new(),
            segment_windows,
            stream_damage_gaps,
            cursor: 0,
            clock: UnixMs::ZERO,
            state: PlaybackState::Paused,
            speed: config.initial_speed,
            step_mode: config.step_mode,
            sub_ms_remainder: 0,
            reducers,
            worker_generation: 1,
            active_generation,
            shutdown,
            dirty: false,
            in_flight_generation: None,
            cancelled_jobs_count: 0,
            stale_results_discarded_count: 0,
            coalesced_jobs_count: 0,
            completed_scans_count: 0,
            painted_worker_scan: None,
            job_tx,
            result_rx,
            worker,
            worker_hook: None,
        })
    }

    /// Install (or clear) the bounded-worker job hook. Jobs already queued
    /// keep the hook they were sent with; the next scheduled scan picks
    /// this up. Production callers leave this unset (`None`).
    pub fn set_worker_hook(&mut self, hook: Option<ReplayWorkerHook>) {
        self.worker_hook = hook;
    }

    pub fn play(&mut self) {
        if self.cursor >= self.timeline.len()
            && self.timeline_max_time().is_none_or(|t| self.clock >= t)
        {
            self.state = PlaybackState::Completed;
        } else {
            self.state = PlaybackState::Playing;
        }
    }

    pub fn pause(&mut self) {
        self.state = PlaybackState::Paused;
    }

    pub fn state(&self) -> PlaybackState {
        self.state
    }

    pub fn is_paused(&self) -> bool {
        self.state == PlaybackState::Paused
    }

    pub fn clock(&self) -> UnixMs {
        self.clock
    }

    pub fn speed(&self) -> ReplaySpeed {
        self.speed
    }

    pub fn set_speed(&mut self, speed: ReplaySpeed) {
        self.speed = speed;
        self.sub_ms_remainder = 0;
    }

    pub fn step_mode(&self) -> ReplayStepMode {
        self.step_mode
    }

    pub fn set_step_mode(&mut self, step_mode: ReplayStepMode) {
        self.step_mode = step_mode;
    }

    pub fn total_events(&self) -> usize {
        self.timeline.len()
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn completeness(&self) -> ReplayCompleteness {
        self.reducers.completeness
    }

    pub fn has_gaps(&self) -> bool {
        !self.reducers.active_gaps.is_empty() || !self.stream_damage_gaps.is_empty()
    }

    pub fn has_stream_damage(&self) -> bool {
        !self.stream_damage_gaps.is_empty()
    }

    pub fn active_gaps(&self) -> &[GapMarker] {
        &self.reducers.active_gaps
    }

    pub fn stream_damage_gaps(&self) -> &[GapMarker] {
        &self.stream_damage_gaps
    }

    /// End time of the gap that still freezes fills, if any.
    pub fn open_gap(&self) -> Option<UnixMs> {
        self.reducers.open_gap
    }

    /// Number of gap events seen so far, including stream damage.
    pub fn gap_event_count(&self) -> usize {
        self.reducers.active_gaps.len() + self.stream_damage_gaps.len()
    }

    pub fn worker_generation(&self) -> u64 {
        self.worker_generation
    }

    pub fn cancelled_jobs_count(&self) -> u64 {
        self.cancelled_jobs_count
    }

    pub fn stale_results_discarded_count(&self) -> u64 {
        self.stale_results_discarded_count
    }

    pub fn coalesced_jobs_count(&self) -> u64 {
        self.coalesced_jobs_count
    }

    pub fn completed_scans_count(&self) -> u64 {
        self.completed_scans_count
    }

    pub fn scan_pending(&self) -> bool {
        self.dirty || self.in_flight_generation == Some(self.worker_generation)
    }

    fn worker_busy(&self) -> bool {
        self.dirty || self.in_flight_generation.is_some()
    }

    pub fn painted_worker_scan(&self) -> Option<&ReplayWorkerScan> {
        self.painted_worker_scan.as_ref()
    }

    pub fn chart_series(&self, timeframe: Timeframe) -> Option<&KlineSeries> {
        self.reducers.chart_series.get(&timeframe)
    }

    pub fn confirmed_chart_series(&self, timeframe: Timeframe) -> Option<&KlineSeries> {
        self.reducers.confirmed_series.get(&timeframe)
    }

    pub fn scanner(&self) -> &HardenedScanner {
        &self.reducers.scanner
    }

    pub fn ladder_trades(&self) -> &TradeStore {
        &self.reducers.ladder_trades
    }

    pub fn grouped_bids(&self) -> &GroupedDepth {
        &self.reducers.grouped_bids
    }

    pub fn grouped_asks(&self) -> &GroupedDepth {
        &self.reducers.grouped_asks
    }

    pub fn book_tracker(&self) -> &InferredBookTracker {
        &self.reducers.book_tracker
    }

    pub fn raw_depth(&self) -> Option<&Depth> {
        self.reducers.raw_depth.as_ref()
    }

    pub fn depth_status(&self) -> &DepthReconstructionStatus {
        &self.reducers.depth_status
    }

    pub fn ledger(&self) -> &ReplayLedger {
        &self.reducers.ledger
    }

    /// Number of trades applied so far. Trades are only ever appended.
    pub fn trades_seen(&self) -> usize {
        self.reducers.trades.len()
    }

    pub fn snapshot(&self) -> ReplayPlayerSnapshot {
        self.reducers.snapshot(self.clock)
    }

    /// Query deterministic point-in-time state at `as_of`.
    /// Rejects queries past the current simulation clock (`as_of > self.clock`)
    /// and excludes any unconfirmed events or events with `availability_time > as_of`.
    pub fn query_as_of(&self, as_of: UnixMs) -> Result<ReplayPlayerSnapshot, ReplayError> {
        if as_of > self.clock {
            return Err(ReplayError::FutureAsOfQuery {
                clock: self.clock,
                requested: as_of,
            });
        }
        if as_of == self.clock {
            return Ok(self.snapshot());
        }
        let initial_hk = history_kind_from_windows(&self.segment_windows, as_of);
        let mut scratch = ReplayReducers::new(self.reducers.config.clone(), initial_hk)?;
        scratch.apply_history_kind(initial_hk);
        for entry in &self.timeline {
            if entry.event.event.availability_time > as_of {
                break;
            }
            scratch.apply_entry(entry)?;
        }
        scratch.apply_history_kind(initial_hk);
        Ok(scratch.snapshot(as_of))
    }

    /// Advance simulation clock by `wall_elapsed_ms * speed` when [`PlaybackState::Playing`].
    /// While paused, the simulation clock is strictly frozen and returns `Ok(0)`.
    pub fn tick(&mut self, wall_elapsed_ms: u64) -> Result<usize, ReplayError> {
        self.tick_with(wall_elapsed_ms, |_| {})
    }

    /// Like [`Self::tick`], calling `visit` once per applied event, in order.
    pub fn tick_with<F: FnMut(ReplayTick<'_>)>(
        &mut self,
        wall_elapsed_ms: u64,
        visit: F,
    ) -> Result<usize, ReplayError> {
        if self.state != PlaybackState::Playing {
            return Ok(0);
        }
        let (num, den) = self.speed.numerator_denominator();
        let total_num = (wall_elapsed_ms as u128)
            .saturating_mul(num as u128)
            .saturating_add(self.sub_ms_remainder as u128);
        let sim_delta = u64::try_from(total_num / (den as u128)).unwrap_or(u64::MAX);
        self.sub_ms_remainder = (total_num % (den as u128)) as u64;

        let target = self.clock.saturating_add(sim_delta);
        self.advance_clock_and_apply_with(target, visit)
    }

    /// Advance simulation clock to `target_as_of` when [`PlaybackState::Playing`].
    /// While paused, the simulation clock is frozen and returns `Ok(0)`.
    pub fn advance_to(&mut self, target_as_of: UnixMs) -> Result<usize, ReplayError> {
        if self.state != PlaybackState::Playing {
            return Ok(0);
        }
        if target_as_of < self.clock {
            return Ok(0);
        }
        self.sub_ms_remainder = 0;
        self.advance_clock_and_apply(target_as_of)
    }

    /// Advance by exactly one documented unit according to [`Self::step_mode`].
    pub fn step(&mut self) -> Result<usize, ReplayError> {
        match self.step_mode {
            ReplayStepMode::Event => self.step_event(),
            ReplayStepMode::BarBoundary(tf) => self.step_bar_boundary(tf),
        }
    }

    /// Advance by exactly one canonical recorded event, moving the simulation
    /// clock forward to `clock.max(event.availability_time)` if needed.
    pub fn step_event(&mut self) -> Result<usize, ReplayError> {
        self.step_event_with(|_| {})
    }

    /// Like [`Self::step_event`], calling `visit` for the applied event.
    pub fn step_event_with<F: FnMut(ReplayTick<'_>)>(
        &mut self,
        mut visit: F,
    ) -> Result<usize, ReplayError> {
        if self.cursor >= self.timeline.len() {
            return Ok(0);
        }
        self.sub_ms_remainder = 0;
        let next_avail = self.timeline[self.cursor].event.event.availability_time;
        if next_avail > self.clock {
            self.clock = next_avail;
        }
        let hk = history_kind_from_windows(&self.segment_windows, self.clock);
        self.reducers.apply_history_kind(hk);
        let entry = &self.timeline[self.cursor];
        let scan_relevant = self.reducers.apply_entry(entry)?;
        self.cursor += 1;
        self.reducers.apply_history_kind(hk);
        visit(ReplayTick {
            as_of: self.clock,
            instrument: self.reducers.config.instrument,
            payload: &self.timeline[self.cursor - 1].event.event.payload,
            depth: self.reducers.raw_depth.as_ref(),
            history: hk,
            open_gap: self.reducers.open_gap,
        });
        self.offer_playback_checkpoint();

        if scan_relevant {
            self.schedule_worker_scan();
        }
        self.pump_worker();
        Ok(1)
    }

    /// Like [`Self::step`], calling `visit` once per applied event.
    pub fn step_with<F: FnMut(ReplayTick<'_>)>(&mut self, visit: F) -> Result<usize, ReplayError> {
        match self.step_mode {
            ReplayStepMode::Event => self.step_event_with(visit),
            ReplayStepMode::BarBoundary(tf) => self.step_bar_boundary_with(tf, visit),
        }
    }

    /// Advance the simulation clock by exactly one bar boundary (`Timeframe`)
    /// and apply all events with `availability_time <= new_clock`.
    pub fn step_bar_boundary(&mut self, timeframe: Timeframe) -> Result<usize, ReplayError> {
        self.step_bar_boundary_with(timeframe, |_| {})
    }

    /// Like [`Self::step_bar_boundary`], calling `visit` once per applied event.
    pub fn step_bar_boundary_with<F: FnMut(ReplayTick<'_>)>(
        &mut self,
        timeframe: Timeframe,
        visit: F,
    ) -> Result<usize, ReplayError> {
        let interval = timeframe.to_milliseconds();
        if interval == 0 {
            return Ok(0);
        }
        self.sub_ms_remainder = 0;
        let next_boundary = UnixMs::new(
            ((self.clock.as_u64() / interval).saturating_add(1)).saturating_mul(interval),
        );
        self.advance_clock_and_apply_with(next_boundary, visit)
    }

    /// Cancel any pending or in-flight bounded worker scan immediately by
    /// bumping the generation stamp without blocking on the worker thread.
    pub fn cancel_pending_scan(&mut self) -> bool {
        let had_pending = self.dirty || self.in_flight_generation.is_some();
        self.worker_generation = self.worker_generation.wrapping_add(1);
        self.active_generation
            .store(self.worker_generation, Ordering::Release);
        self.dirty = false;
        self.painted_worker_scan = None;
        if had_pending {
            self.cancelled_jobs_count = self.cancelled_jobs_count.saturating_add(1);
        }
        self.drain_stale_worker_results();
        had_pending
    }

    /// Jump deterministically to `as_of`, cancelling any outstanding bounded
    /// worker scan (via generation bump + stale-result discard) and rebuilding
    /// all production reducers identically to sequential playback to `as_of`.
    pub fn seek(&mut self, as_of: UnixMs) -> Result<usize, ReplayError> {
        let end = self
            .timeline
            .partition_point(|entry| entry.event.event.availability_time <= as_of);
        self.jump_to(as_of, end)
    }

    /// Set the clock to `as_of` and rebuild the reducers from the first `end`
    /// timeline entries. Shared by [`Self::seek`] and `seek_to_event`.
    fn jump_to(&mut self, as_of: UnixMs, end: usize) -> Result<usize, ReplayError> {
        // Cancel any outstanding or pending bounded-worker task first.
        self.cancel_pending_scan();

        let initial_hk = history_kind_from_windows(&self.segment_windows, as_of);
        self.clock = as_of;
        self.rebuild_to(end, initial_hk)?;
        if self.state == PlaybackState::Completed && self.cursor < self.timeline.len() {
            self.state = PlaybackState::Paused;
        }

        self.schedule_worker_scan();
        self.pump_worker();
        Ok(end)
    }

    /// Leave the reducers exactly as if the first `end` entries had been
    /// applied to new ones, starting from the nearest earlier checkpoint.
    fn rebuild_to(&mut self, end: usize, initial_hk: HistoryKind) -> Result<(), ReplayError> {
        if let Some(checkpoint) = self.checkpoints.nearest(end, initial_hk) {
            self.reducers = checkpoint.reducers.clone();
            self.cursor = checkpoint.cursor;
        } else {
            self.reducers = ReplayReducers::new(self.reducers.config.clone(), initial_hk)?;
            self.cursor = 0;
        }
        self.sub_ms_remainder = 0;
        while self.cursor < end {
            self.reducers.apply_entry(&self.timeline[self.cursor])?;
            self.cursor += 1;
            self.checkpoints
                .offer(self.cursor, initial_hk, &self.reducers);
        }
        self.reducers.apply_history_kind(initial_hk);
        Ok(())
    }

    /// Checkpoint during playback, when the state equals a from-start rebuild:
    /// only if every segment has full depth, so no kind change can intervene.
    fn offer_playback_checkpoint(&mut self) {
        if self
            .segment_windows
            .iter()
            .all(|(_, kind)| *kind == HistoryKind::FullDepthAndTrades)
        {
            self.checkpoints
                .offer(self.cursor, HistoryKind::FullDepthAndTrades, &self.reducers);
        }
    }

    /// Poll the bounded background worker: discard any stale/cancelled results
    /// whose generation does not match [`Self::worker_generation`], paint only
    /// current-generation results, and launch at most one pending dirty job.
    pub fn pump_worker(&mut self) {
        self.drain_stale_worker_results();

        if self.dirty && self.in_flight_generation.is_none() {
            let job = ReplayWorkerJob {
                generation: self.worker_generation,
                as_of: self.clock,
                ticker_info: self.reducers.config.ticker_info,
                price_step: self.reducers.config.price_step,
                scanner_config: self.reducers.config.scanner_config,
                confirmed_klines_by_tf: self.reducers.confirmed_klines_by_tf.clone(),
                trades: self.reducers.trades.clone(),
                worker_hook: self.worker_hook.clone(),
            };
            if let Some(tx) = &self.job_tx {
                match tx.try_send(job) {
                    Ok(()) => {
                        self.in_flight_generation = Some(self.worker_generation);
                        self.dirty = false;
                    }
                    Err(TrySendError::Full(_)) => {
                        self.coalesced_jobs_count = self.coalesced_jobs_count.saturating_add(1);
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        self.job_tx = None;
                    }
                }
            }
        }
    }

    /// Bounded blocking pump until no worker scan is pending (for deterministic tests).
    pub fn pump_until_idle(&mut self) {
        for _ in 0..2000 {
            self.pump_worker();
            if !self.worker_busy() || self.job_tx.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.pump_worker();
    }

    fn drain_stale_worker_results(&mut self) {
        let Some(rx) = &self.result_rx else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(result) => {
                    if self.in_flight_generation == Some(result.generation) {
                        self.in_flight_generation = None;
                    }
                    if result.generation == self.worker_generation && !result.cancelled {
                        self.painted_worker_scan = Some(ReplayWorkerScan {
                            generation: result.generation,
                            as_of: result.as_of,
                            series_scans: result.series_scans,
                        });
                        self.completed_scans_count = self.completed_scans_count.saturating_add(1);
                    } else {
                        self.stale_results_discarded_count =
                            self.stale_results_discarded_count.saturating_add(1);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.in_flight_generation = None;
                    break;
                }
            }
        }
    }

    fn schedule_worker_scan(&mut self) {
        if self.dirty || self.in_flight_generation.is_some() {
            self.coalesced_jobs_count = self.coalesced_jobs_count.saturating_add(1);
        }
        self.dirty = true;
    }

    fn advance_clock_and_apply(&mut self, target: UnixMs) -> Result<usize, ReplayError> {
        self.advance_clock_and_apply_with(target, |_| {})
    }

    /// Applies every event up to `target`, one at a time, with the clock at
    /// each event's availability time, so a batch equals single steps. `visit`
    /// sees each applied event in order.
    fn advance_clock_and_apply_with<F: FnMut(ReplayTick<'_>)>(
        &mut self,
        target: UnixMs,
        mut visit: F,
    ) -> Result<usize, ReplayError> {
        let mut applied = 0usize;
        let mut scan_relevant = false;
        while self.cursor < self.timeline.len() {
            let available = self.timeline[self.cursor].event.event.availability_time;
            if available > target {
                break;
            }
            let new_clock = self.clock.max(available);
            let hk = history_kind_from_windows(&self.segment_windows, new_clock);
            if hk != self.reducers.history_kind {
                self.reducers.apply_history_kind(hk);
            }
            self.clock = new_clock;
            let entry = &self.timeline[self.cursor];
            if self.reducers.apply_entry(entry)? {
                scan_relevant = true;
            }
            self.cursor += 1;
            applied += 1;
            // Same post-apply reset as step_event, so a batch and single steps agree.
            self.reducers.apply_history_kind(hk);
            visit(ReplayTick {
                as_of: self.clock,
                instrument: self.reducers.config.instrument,
                payload: &self.timeline[self.cursor - 1].event.event.payload,
                depth: self.reducers.raw_depth.as_ref(),
                history: hk,
                open_gap: self.reducers.open_gap,
            });
            self.offer_playback_checkpoint();
        }
        self.clock = self.clock.max(target);
        let hk_end = history_kind_from_windows(&self.segment_windows, self.clock);
        self.reducers.apply_history_kind(hk_end);

        if self.cursor >= self.timeline.len() && self.state == PlaybackState::Playing {
            self.state = PlaybackState::Completed;
        }

        if scan_relevant {
            self.schedule_worker_scan();
        }
        self.pump_worker();
        Ok(applied)
    }

    fn timeline_max_time(&self) -> Option<UnixMs> {
        self.timeline
            .last()
            .map(|entry| entry.event.event.availability_time)
    }
}

fn initial_depth_status(history_kind: HistoryKind) -> DepthReconstructionStatus {
    match history_kind {
        HistoryKind::BarOnly => DepthReconstructionStatus::Disabled {
            reason: DepthDisabledReason::BarOnlyHistory,
        },
        HistoryKind::TradesAndBars => DepthReconstructionStatus::Disabled {
            reason: DepthDisabledReason::TradesOnlyHistory,
        },
        HistoryKind::FullDepthAndTrades => DepthReconstructionStatus::Disabled {
            reason: DepthDisabledReason::NoDepthSnapshotYet,
        },
    }
}

fn history_kind_from_windows(
    windows: &[(Option<UnixMs>, HistoryKind)],
    as_of: UnixMs,
) -> HistoryKind {
    let active = windows
        .iter()
        .filter(|(min_t, _)| min_t.is_some_and(|t| t <= as_of))
        .map(|(_, hk)| *hk)
        .next_back();
    active.unwrap_or_else(|| {
        windows
            .first()
            .map_or(HistoryKind::FullDepthAndTrades, |w| w.1)
    })
}

fn kline_flow_units(kline: Kline) -> Option<i64> {
    match kline.volume {
        Volume::TotalOnly(_) => None,
        Volume::BuySell(buy, sell) => Some(buy.units.saturating_sub(sell.units)),
        Volume::Classified {
            native_buy,
            native_sell,
            inferred_buy,
            inferred_sell,
            ..
        } => {
            let total_buy = native_buy.units.saturating_add(inferred_buy.units);
            let total_sell = native_sell.units.saturating_add(inferred_sell.units);
            Some(total_buy.saturating_sub(total_sell))
        }
    }
}

fn compute_ledger_seed() -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-replay-ledger-v1");
    h.finish_u64()
}

#[allow(clippy::too_many_arguments)]
fn compute_ledger_entry_checksum(
    prev_checksum: u64,
    index: u64,
    segment_id: u64,
    sequence: u64,
    event_checksum: u64,
    exchange_time: UnixMs,
    availability_time: UnixMs,
    kind: ReplayLedgerEventKind,
    coverage: UpdateCoverage,
    scanner_accepted: Option<bool>,
    emitted_alerts: u64,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-replay-ledger-entry-v1");
    h.write_u64(prev_checksum);
    h.write_u64(index);
    h.write_u64(segment_id);
    h.write_u64(sequence);
    h.write_u64(event_checksum);
    h.write_u64(exchange_time.as_u64());
    h.write_u64(availability_time.as_u64());
    let kind_code = match kind {
        ReplayLedgerEventKind::DepthSnapshot => 0,
        ReplayLedgerEventKind::DepthDelta => 1,
        ReplayLedgerEventKind::Trade => 2,
        ReplayLedgerEventKind::BarForming => 3,
        ReplayLedgerEventKind::BarCompleted => 4,
        ReplayLedgerEventKind::Gap => 5,
    };
    h.write_u8(kind_code);
    h.write_coverage(coverage);
    match scanner_accepted {
        Some(accepted) => {
            h.write_u8(1);
            h.write_u8(u8::from(accepted));
        }
        None => h.write_u8(0),
    }
    h.write_u64(emitted_alerts);
    h.finish_u64()
}

#[allow(clippy::too_many_arguments)]
fn compute_player_snapshot_checksum(
    schema_version: u32,
    instrument: InstrumentId,
    as_of: UnixMs,
    history_kind: HistoryKind,
    completeness: ReplayCompleteness,
    applied_event_count: u64,
    last_sequence: Option<u64>,
    last_exchange_time: Option<UnixMs>,
    last_availability_time: Option<UnixMs>,
    depth_status: &DepthReconstructionStatus,
    raw_bids: &[ReplayDepthLevel],
    raw_asks: &[ReplayDepthLevel],
    grouped_bids: &[ReplayDepthLevel],
    grouped_asks: &[ReplayDepthLevel],
    book_change_status: ReplayBookChangeStatus,
    bid_book_changes: &[ReplayBookChange],
    ask_book_changes: &[ReplayBookChange],
    ladder_trade_count: u64,
    ladder_trade_bins: &[ReplayTradeBin],
    trades: &[Trade],
    chart_series: &BTreeMap<u64, Vec<ReplayChartBar>>,
    confirmed_bars: &[ReplayBar],
    scanner_rankings: &[ReplayScannerRow],
    scanner_stale_row_count: u64,
    scanner_alert_count: u64,
    gap_markers: &[GapMarker],
    open_gap: Option<UnixMs>,
    ledger_checksum: u64,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-replay-player-snapshot-v1");
    h.write_u32(schema_version);
    h.write_instrument(instrument);
    h.write_u64(as_of.as_u64());
    h.write_history_kind(history_kind);
    let comp_code = match completeness {
        ReplayCompleteness::NotStarted => 0,
        ReplayCompleteness::Complete => 1,
        ReplayCompleteness::Gapped => 2,
        ReplayCompleteness::Damaged => 3,
    };
    h.write_u8(comp_code);
    h.write_u64(applied_event_count);
    h.write_opt_u64(last_sequence);
    h.write_opt_unix_ms(last_exchange_time);
    h.write_opt_unix_ms(last_availability_time);

    match depth_status {
        DepthReconstructionStatus::Available {
            snapshot_sequence,
            last_update_sequence,
            synced,
        } => {
            h.write_u8(1);
            h.write_u64(*snapshot_sequence);
            h.write_u64(*last_update_sequence);
            h.write_u8(u8::from(*synced));
        }
        DepthReconstructionStatus::Disabled { reason } => {
            h.write_u8(0);
            h.write_depth_disabled_reason(reason);
        }
    }

    h.write_levels(raw_bids);
    h.write_levels(raw_asks);
    h.write_levels(grouped_bids);
    h.write_levels(grouped_asks);

    let bcs_code = match book_change_status {
        ReplayBookChangeStatus::AwaitingSnapshot => 0,
        ReplayBookChangeStatus::Active => 1,
        ReplayBookChangeStatus::Suspended => 2,
    };
    h.write_u8(bcs_code);
    for changes in [bid_book_changes, ask_book_changes] {
        h.write_u64(changes.len() as u64);
        for c in changes {
            h.write_i64(c.price.units);
            h.write_i64(c.prev_qty.units);
            h.write_i64(c.new_qty.units);
            h.write_i64(c.delta_units);
        }
    }

    h.write_u64(ladder_trade_count);
    h.write_u64(ladder_trade_bins.len() as u64);
    for bin in ladder_trade_bins {
        h.write_i64(bin.price.units);
        h.write_i64(bin.native_buy.units);
        h.write_i64(bin.native_sell.units);
        h.write_i64(bin.inferred_buy.units);
        h.write_i64(bin.inferred_sell.units);
        h.write_i64(bin.unknown.units);
    }

    h.write_u64(trades.len() as u64);
    for &trade in trades {
        h.write_trade(trade);
    }

    h.write_u64(chart_series.len() as u64);
    for (&tf_ms, bars) in chart_series {
        h.write_u64(tf_ms);
        h.write_u64(bars.len() as u64);
        for bar in bars {
            h.write_kline(bar.kline);
            h.write_u8(u8::from(bar.confirmed));
            h.write_i64(bar.footprint_buy_qty.units);
            h.write_i64(bar.footprint_sell_qty.units);
            h.write_u64(bar.footprint_event_count);
            h.write_i64(bar.footprint_delta_units);
            match bar.footprint_poc_price {
                Some(p) => {
                    h.write_u8(1);
                    h.write_i64(p.units);
                }
                None => h.write_u8(0),
            }
            h.write_u64(bar.footprint_levels.len() as u64);
            for lvl in &bar.footprint_levels {
                h.write_i64(lvl.price.units);
                h.write_i64(lvl.buy_qty.units);
                h.write_i64(lvl.sell_qty.units);
            }
        }
    }

    h.write_u64(confirmed_bars.len() as u64);
    for bar in confirmed_bars {
        h.write_u64(bar.timeframe.to_milliseconds());
        h.write_kline(bar.kline);
        h.write_u64(bar.availability_time.as_u64());
        h.write_coverage(bar.coverage);
    }

    h.write_u64(scanner_rankings.len() as u64);
    for row in scanner_rankings {
        h.write_u64(row.rank as u64);
        h.write_u64(row.bar_time.as_u64());
        h.write_str(&row.zone_id);
        h.write_u64(row.timeframe_ms);
        h.write_i64(row.lower.units);
        h.write_i64(row.upper.units);
        h.write_u64(row.generation);
        h.write_u8(u8::from(row.stale));
        match row.total {
            Some(t) => {
                h.write_u8(1);
                h.write_i64(t);
            }
            None => h.write_u8(0),
        }
        h.write_u8(u8::from(row.total_is_partial));
    }

    h.write_u64(scanner_stale_row_count);
    h.write_u64(scanner_alert_count);
    h.write_u64(gap_markers.len() as u64);
    for marker in gap_markers {
        h.write_gap_marker(marker);
    }
    // Only when open, so checksums without an open gap stay as they were.
    if let Some(end) = open_gap {
        h.write_str("open_gap");
        h.write_u64(end.as_u64());
    }
    h.write_u64(ledger_checksum);

    h.finish_u64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{Ticker, TickerInfo, adapter::Exchange};

    fn test_ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn test_meta(
        ticker: TickerInfo,
        exchange_time: UnixMs,
        arrival_time: UnixMs,
        seq: Option<u64>,
        prev_seq: Option<u64>,
        coverage: UpdateCoverage,
    ) -> UpdateMeta {
        UpdateMeta::new(
            1,
            ticker,
            exchange_time,
            arrival_time,
            seq,
            prev_seq,
            coverage,
        )
    }

    fn make_depth(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Depth {
        Depth {
            bids: bids
                .iter()
                .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
                .collect(),
            asks: asks
                .iter()
                .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
                .collect(),
        }
    }

    fn record_fixture_two_segments() -> (InstrumentId, String, String) {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        // Segment 1: initial depth snapshot + trade + delta (seqs 1..=3)
        let mut seg1 = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("segment 1 recorder");

        let depth0 = make_depth(&[(64000.0, 2.0), (63999.0, 3.0)], &[(64001.0, 1.5)]);
        seg1.record(NormalizedEvent::depth_snapshot(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(1_000),
                UnixMs::from_millis(1_005),
                Some(10),
                None,
                UpdateCoverage::Snapshot,
            ),
            &depth0,
            Some(UnixMs::from_millis(1_005)),
        ))
        .expect("record snapshot");

        seg1.record(NormalizedEvent::trade(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(2_000),
                UnixMs::from_millis(2_010),
                Some(11),
                Some(10),
                UpdateCoverage::Complete,
            ),
            Trade::native(
                UnixMs::from_millis(2_000),
                false,
                Price::from_f64(64001.0),
                Qty::from_f64(0.5),
            ),
            Some(UnixMs::from_millis(2_010)),
        ))
        .expect("record trade");

        seg1.record(NormalizedEvent::depth_delta(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(3_000),
                UnixMs::from_millis(3_005),
                Some(12),
                Some(11),
                UpdateCoverage::Complete,
            ),
            [(Price::from_f64(64000.0), Qty::from_f64(4.0))],
            [(Price::from_f64(64001.0), Qty::from_f64(1.0))],
            Some(UnixMs::from_millis(3_005)),
        ))
        .expect("record delta");

        let seg1_done = seg1.finish_segment();
        let seg1_jsonl = seg1_done.to_jsonl().expect("serialize seg1");

        // Segment 2: completed bar + delta + trade (seqs 4..=6)
        let mut seg2 = ReplayRecorder::new(
            ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
                .with_first_sequence(4),
        )
        .expect("segment 2 recorder");

        let bar = Kline::new(
            UnixMs::from_millis(0),
            64000.0,
            64010.0,
            63990.0,
            64005.0,
            Volume::BuySell(Qty::from_f64(5.0), Qty::from_f64(3.0)),
            ticker.min_ticksize,
        );
        // 1-minute bar opened at 0ms becomes available at 60_000ms.
        seg2.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            bar,
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(60_000)),
        ))
        .expect("record completed bar");

        seg2.record(NormalizedEvent::depth_delta(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(61_000),
                UnixMs::from_millis(61_010),
                Some(13),
                Some(12),
                UpdateCoverage::Complete,
            ),
            [(Price::from_f64(63999.0), Qty::ZERO)],
            [(Price::from_f64(64002.0), Qty::from_f64(2.5))],
            Some(UnixMs::from_millis(61_010)),
        ))
        .expect("record seg2 delta");

        seg2.record(NormalizedEvent::trade(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(62_000),
                UnixMs::from_millis(62_005),
                Some(14),
                Some(13),
                UpdateCoverage::Complete,
            ),
            Trade::native(
                UnixMs::from_millis(62_000),
                true,
                Price::from_f64(64000.0),
                Qty::from_f64(1.25),
            ),
            Some(UnixMs::from_millis(62_005)),
        ))
        .expect("record seg2 trade");

        let seg2_done = seg2.finish_segment();
        let seg2_jsonl = seg2_done.to_jsonl().expect("serialize seg2");

        (instrument, seg1_jsonl, seg2_jsonl)
    }

    #[test]
    fn canonical_sha256_matches_nist_abc_vector() {
        let mut h = CanonicalHasher::new();
        h.update(b"abc");
        let digest = h.finalize();
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn proof_intact_stream_loads_and_damaged_checksum_and_truncated_segment_fail_with_gap_markers()
    {
        let (instrument, seg1_jsonl, seg2_jsonl) = record_fixture_two_segments();

        // 1. Intact stream loads cleanly and reconstructs snapshots and depth.
        let intact = ReplayStream::load_jsonl_segments([&seg1_jsonl, &seg2_jsonl])
            .expect("intact fixture stream must load");
        assert_eq!(intact.segments().len(), 2);

        let snap = intact
            .snapshot_at(instrument, UnixMs::from_millis(62_005))
            .expect("snapshot at end");
        assert_eq!(snap.schema_version, REPLAY_SCHEMA_VERSION);
        assert_eq!(snap.applied_event_count, 6);
        assert_eq!(snap.trades.len(), 2);
        assert_eq!(snap.bars.len(), 1);
        assert!(snap.depth_reconstruction.is_available());
        let depth = intact
            .reconstruct_depth_at(instrument, UnixMs::from_millis(62_005))
            .expect("reconstructed depth");
        assert_eq!(
            depth.bids.get(&Price::from_f64(64000.0)),
            Some(&Qty::from_f64(4.0))
        );
        assert!(!depth.bids.contains_key(&Price::from_f64(63999.0)));
        assert_eq!(
            depth.asks.get(&Price::from_f64(64002.0)),
            Some(&Qty::from_f64(2.5))
        );

        // 2. Corrupt one event checksum in segment 2, and truncate a third segment (cloned from seg2).
        let mut seg2_corrupt: ReplaySegment =
            ReplaySegment::from_jsonl_checked(&seg2_jsonl).expect("parse seg2");
        seg2_corrupt.events[1].checksum ^= 0x00ff_00ff;
        let seg2_corrupt_jsonl = seg2_corrupt.to_jsonl().expect("serialize corrupted seg2");

        // Truncate segment by dropping its footer and last line bytes.
        let mut seg3_truncated_lines: Vec<&str> = seg2_jsonl.lines().collect();
        seg3_truncated_lines.pop(); // drop footer
        seg3_truncated_lines.pop(); // drop last event
        let mut seg3_truncated = seg3_truncated_lines.join("\n");
        seg3_truncated.push('\n');

        let err = ReplayStream::load_jsonl_segments([
            seg1_jsonl.as_str(),
            seg2_corrupt_jsonl.as_str(),
            seg3_truncated.as_str(),
        ])
        .expect_err("damaged segments must fail visibly");

        // Intact segment 1 still loaded cleanly.
        assert_eq!(err.intact_segments.len(), 1);
        assert_eq!(err.intact_segments[0].header.segment_id, 1);

        // Both damaged segments failed visibly with explicit GapMarkers.
        assert_eq!(err.damaged_segments.len(), 2);
        assert!(
            err.gap_markers
                .iter()
                .any(|g| matches!(g.reason, GapReason::ChecksumMismatch { sequence: 5, .. })),
            "expected ChecksumMismatch gap marker, got {:?}",
            err.gap_markers
        );
        assert!(
            err.gap_markers
                .iter()
                .any(|g| matches!(g.reason, GapReason::MissingFooter)),
            "expected MissingFooter truncation gap marker, got {:?}",
            err.gap_markers
        );
        let msg = err.to_string();
        assert!(
            msg.contains("GAP["),
            "error must visibly surface gap marker: {msg}"
        );

        // Also verify mid-line byte truncation fails visibly with a gap marker.
        let byte_truncated = &seg2_jsonl[..seg2_jsonl.len() - 12];
        let byte_err = ReplaySegment::from_jsonl_checked(byte_truncated)
            .expect_err("mid-line byte truncation must fail");
        assert!(byte_err.gaps.iter().any(|g| matches!(
            g.reason,
            GapReason::CorruptRecord { .. } | GapReason::MissingFooter
        )));
    }

    #[test]
    fn negative_altered_future_data_cannot_change_prior_snapshots_and_backdating_fails() {
        let (instrument, seg1_jsonl, seg2_jsonl) = record_fixture_two_segments();
        let ticker = test_ticker();
        let units = ticker.tick_lot_units();

        // Stream A: intact segments 1 + 2.
        let stream_a =
            ReplayStream::load_jsonl_segments([&seg1_jsonl, &seg2_jsonl]).expect("load stream A");
        let prior_cutoff = UnixMs::from_millis(3_005);
        let prior_snapshot_a = stream_a
            .snapshot_at(instrument, prior_cutoff)
            .expect("prior snapshot A");

        // Stream B: identical segment 1 up to prior_cutoff, but radically altered future data
        // (including a bar whose exchange_time = 0 <= prior_cutoff, yet availability_time = 60_000 > prior_cutoff!).
        let mut seg2_altered = ReplayRecorder::new(
            ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
                .with_first_sequence(4),
        )
        .expect("altered seg2");

        let altered_bar = Kline::new(
            UnixMs::from_millis(0),
            99_000.0,
            99_999.0,
            50_000.0,
            98_500.0,
            Volume::BuySell(Qty::from_f64(999.0), Qty::from_f64(1.0)),
            ticker.min_ticksize,
        );
        seg2_altered
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                altered_bar,
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(60_000)),
            ))
            .expect("record altered future bar");
        seg2_altered
            .record(NormalizedEvent::trade(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(61_500),
                    UnixMs::from_millis(61_505),
                    Some(99),
                    Some(98),
                    UpdateCoverage::Complete,
                ),
                Trade::native(
                    UnixMs::from_millis(61_500),
                    false,
                    Price::from_f64(99_500.0),
                    Qty::from_f64(500.0),
                ),
                Some(UnixMs::from_millis(61_505)),
            ))
            .expect("record altered future trade");
        let seg2_altered_jsonl = seg2_altered.finish_segment().to_jsonl().expect("serialize");

        let stream_b = ReplayStream::load_jsonl_segments([&seg1_jsonl, &seg2_altered_jsonl])
            .expect("load stream B");

        // Prior snapshot at prior_cutoff must be strictly invariant.
        stream_b
            .verify_prior_snapshot_unchanged(&prior_snapshot_a)
            .expect("altered future data must not change prior snapshot");
        let prior_snapshot_b = stream_b
            .snapshot_at(instrument, prior_cutoff)
            .expect("prior snapshot B");
        assert_eq!(prior_snapshot_a, prior_snapshot_b);
        assert_eq!(
            prior_snapshot_a.snapshot_checksum,
            prior_snapshot_b.snapshot_checksum
        );

        // Negative guard: attempting to claim a completed 1m bar is available before bar close fails,
        // and attempting to record out-of-order availability_time fails.
        let mut bad_rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            10,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("bar recorder");

        let early_avail_err = bad_rec
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                altered_bar,
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(30_000)), // before 60_000ms bar close!
            ))
            .expect_err("bar available before close must fail");
        assert!(matches!(
            early_avail_err,
            ReplayError::BarAvailabilityBeforeClose { .. }
        ));

        bad_rec
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                altered_bar,
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(120_000)),
            ))
            .expect("valid bar at 120s");
        let ooo_err = bad_rec
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                Kline::new(
                    UnixMs::from_millis(0),
                    64000.0,
                    64010.0,
                    63990.0,
                    64005.0,
                    Volume::TotalOnly(Qty::from_f64(1.0)),
                    ticker.min_ticksize,
                ),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(60_000)),
            ))
            .expect_err("regressing availability_time must fail");
        assert!(matches!(
            ooo_err,
            ReplayError::OutOfOrderAvailabilityTime { .. }
        ));
    }

    #[test]
    fn negative_bar_only_history_visibly_disables_depth_reconstruction() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        let mut recorder = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("bar-only recorder");

        // Negative: recording depth into a BarOnly stream must fail immediately.
        let depth = make_depth(&[(64000.0, 1.0)], &[(64001.0, 1.0)]);
        let depth_record_err = recorder
            .record(NormalizedEvent::depth_snapshot(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(1_000),
                    UnixMs::from_millis(1_000),
                    Some(1),
                    None,
                    UpdateCoverage::Snapshot,
                ),
                &depth,
                Some(UnixMs::from_millis(1_000)),
            ))
            .expect_err("bar-only history must reject depth events");
        assert!(matches!(
            depth_record_err,
            ReplayError::EventIncompatibleWithHistoryKind {
                history_kind: HistoryKind::BarOnly,
                ..
            }
        ));

        // Record valid completed bars with availability time = bar close.
        let bar1 = Kline::new(
            UnixMs::from_millis(60_000),
            64000.0,
            64050.0,
            63980.0,
            64020.0,
            Volume::TotalOnly(Qty::from_f64(12.0)),
            ticker.min_ticksize,
        );
        recorder
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                bar1,
                UpdateCoverage::Complete,
                None,
            ))
            .expect("record bar1");

        let jsonl = recorder
            .finish_segment()
            .to_jsonl()
            .expect("serialize bar-only");
        let stream = ReplayStream::load_jsonl_segments([&jsonl]).expect("load bar-only stream");

        // Before bar1 availability time (120_000ms), bar1 is not visible yet and depth is still disabled.
        let before_close = stream
            .snapshot_at(instrument, UnixMs::from_millis(119_999))
            .expect("snapshot before bar close");
        assert_eq!(before_close.bars.len(), 0);
        assert!(before_close.depth.is_none());
        assert_eq!(
            before_close.depth_reconstruction,
            DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::BarOnlyHistory,
            }
        );

        // At bar1 availability time (120_000ms), bar1 is visible while depth reconstruction remains visibly disabled.
        let at_close = stream
            .snapshot_at(instrument, UnixMs::from_millis(120_000))
            .expect("snapshot at bar close");
        assert_eq!(at_close.bars.len(), 1);
        assert!(at_close.depth.is_none());
        assert!(at_close.depth_reconstruction.is_disabled());
        let label = at_close.depth_reconstruction.status_label();
        assert!(
            label.contains("disabled") && label.contains("bar-only"),
            "status label must visibly disable depth reconstruction: {label}"
        );

        // Negative: attempting depth reconstruction on bar-only history fails.
        let depth_err = stream
            .reconstruct_depth_at(instrument, UnixMs::from_millis(120_000))
            .expect_err("bar-only history reconstructing depth must fail");
        assert_eq!(
            depth_err,
            ReplayError::DepthReconstructionDisabled {
                reason: Box::new(DepthDisabledReason::BarOnlyHistory),
            }
        );
    }

    #[test]
    fn schema_version_mismatch_fails_visibly() {
        let (_, seg1_jsonl, _) = record_fixture_two_segments();
        let mutated = seg1_jsonl.replacen("\"schema_version\":1", "\"schema_version\":99", 1);
        let err = ReplaySegment::from_jsonl_checked(&mutated)
            .expect_err("unsupported schema version must fail");
        assert!(matches!(
            err.primary_gap.reason,
            GapReason::UnsupportedSchema {
                expected: REPLAY_SCHEMA_VERSION,
                found: 99,
            }
        ));
    }

    #[test]
    fn exchange_event_normalization_and_upstream_gap_disables_depth_until_resync() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut recorder = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder");

        let depth0 = std::sync::Arc::new(make_depth(&[(64000.0, 2.0)], &[(64001.0, 2.0)]));
        let depth_event = Event::DepthReceived(
            StreamKind::Depth {
                ticker_info: ticker,
                depth_aggr: exchange::adapter::StreamTicksize::Client,
                push_freq: exchange::PushFrequency::ServerDefault,
            },
            UnixMs::from_millis(1_000),
            depth0,
            test_meta(
                ticker,
                UnixMs::from_millis(1_000),
                UnixMs::from_millis(1_005),
                Some(1),
                None,
                UpdateCoverage::Snapshot,
            ),
        );
        assert_eq!(
            recorder
                .record_exchange_event(&depth_event, None)
                .expect("record depth event"),
            1
        );

        let trade_event = Event::TradesReceived(
            StreamKind::Trades {
                ticker_info: ticker,
            },
            UnixMs::from_millis(2_000),
            Box::new([Trade::native(
                UnixMs::from_millis(2_000),
                false,
                Price::from_f64(64001.0),
                Qty::from_f64(0.25),
            )]),
            test_meta(
                ticker,
                UnixMs::from_millis(2_000),
                UnixMs::from_millis(2_005),
                Some(2),
                Some(1),
                UpdateCoverage::Complete,
            ),
        );
        assert_eq!(
            recorder
                .record_exchange_event(&trade_event, None)
                .expect("record trade event"),
            1
        );

        // Upstream coverage gap disables depth reconstruction visibly.
        recorder
            .record(NormalizedEvent::depth_delta(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(3_000),
                    UnixMs::from_millis(3_005),
                    Some(4),
                    Some(2),
                    UpdateCoverage::Gapped,
                ),
                [(Price::from_f64(64000.0), Qty::from_f64(9.0))],
                [],
                None,
            ))
            .expect("record gapped delta");

        // Fresh snapshot resyncs depth later.
        let depth1 = make_depth(&[(64000.5, 5.0)], &[(64001.5, 5.0)]);
        recorder
            .record(NormalizedEvent::depth_snapshot(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(4_000),
                    UnixMs::from_millis(4_005),
                    Some(5),
                    Some(4),
                    UpdateCoverage::Snapshot,
                ),
                &depth1,
                None,
            ))
            .expect("record resync snapshot");

        let jsonl = recorder.finish_segment().to_jsonl().expect("serialize");
        let stream = ReplayStream::load_jsonl_segments([&jsonl]).expect("load");

        let at_gap = stream
            .snapshot_at(instrument, UnixMs::from_millis(3_005))
            .expect("snapshot at gap");
        assert!(at_gap.depth.is_none());
        assert!(matches!(
            at_gap.depth_reconstruction,
            DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::DepthGap { .. }
            }
        ));
        assert_eq!(at_gap.gap_markers.len(), 1);
        assert!(
            stream
                .reconstruct_depth_at(instrument, UnixMs::from_millis(3_005))
                .is_err()
        );

        let after_resync = stream
            .reconstruct_depth_at(instrument, UnixMs::from_millis(4_005))
            .expect("depth after resync");
        assert_eq!(
            after_resync.bids.get(&Price::from_f64(64000.5)),
            Some(&Qty::from_f64(5.0))
        );
    }

    #[test]
    fn altered_or_added_future_segment_cannot_change_prior_snapshot() {
        let (instrument, seg1_jsonl, _) = record_fixture_two_segments();
        let ticker = test_ticker();
        let units = ticker.tick_lot_units();

        let stream_only_seg1 = ReplayStream::load_jsonl_segments([&seg1_jsonl]).expect("load seg1");
        let prior = stream_only_seg1
            .snapshot_at(instrument, UnixMs::from_millis(3_005))
            .expect("prior snapshot");

        // Append a future BarOnly segment starting at seq 4, availability_time 60_000.
        let mut future_bar_seg = ReplayRecorder::new(
            ReplayRecorderConfig::new(2, instrument, HistoryKind::BarOnly).with_first_sequence(4),
        )
        .expect("future bar segment");
        future_bar_seg
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                Kline::new(
                    UnixMs::from_millis(0),
                    64000.0,
                    64100.0,
                    63900.0,
                    64050.0,
                    Volume::TotalOnly(Qty::from_f64(50.0)),
                    ticker.min_ticksize,
                ),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(60_000)),
            ))
            .expect("record future bar");
        let future_jsonl = future_bar_seg
            .finish_segment()
            .to_jsonl()
            .expect("serialize future segment");

        let stream_with_future =
            ReplayStream::load_jsonl_segments([&seg1_jsonl, &future_jsonl]).expect("load both");
        stream_with_future
            .verify_prior_snapshot_unchanged(&prior)
            .expect("future segment must not alter prior snapshot");
    }

    #[test]
    fn trailing_content_after_footer_fails_visibly_and_preserves_prior_intact_segments() {
        let (_instrument, seg1_jsonl, seg2_jsonl) = record_fixture_two_segments();

        // Clean segment ending at footer (with or without trailing newline) stays valid.
        ReplaySegment::from_jsonl_checked(&seg2_jsonl).expect("clean segment with newline");
        ReplaySegment::from_jsonl_checked(seg2_jsonl.trim_end_matches('\n'))
            .expect("clean segment without trailing newline");

        // Append garbage line after footer on segment 2.
        let seg2_trailing_garbage = format!("{seg2_jsonl}not-valid-jsonl-trailing-garbage\n");
        let err = ReplayStream::load_jsonl_segments([
            seg1_jsonl.as_str(),
            seg2_trailing_garbage.as_str(),
        ])
        .expect_err("trailing garbage after footer must fail visibly");

        assert_eq!(err.intact_segments.len(), 1);
        assert_eq!(err.intact_segments[0].header.segment_id, 1);
        assert_eq!(err.damaged_segments.len(), 1);
        assert_eq!(err.damaged_segments[0].segment_id, Some(2));
        assert!(
            err.gap_markers.iter().any(|g| {
                g.segment_id == 2
                    && matches!(
                        &g.reason,
                        GapReason::CorruptRecord { detail, .. }
                            if detail.contains("trailing content after footer")
                    )
            }),
            "expected CorruptRecord gap marker for trailing content, got {:?}",
            err.gap_markers
        );

        // Append a second footer / extra JSONL record after footer -> also fails visibly.
        let footer_line = seg2_jsonl.lines().last().expect("seg2 footer line");
        let seg2_second_footer = format!("{seg2_jsonl}{footer_line}\n");
        let second_footer_err = ReplaySegment::from_jsonl_checked(&seg2_second_footer)
            .expect_err("second footer after footer must fail");
        assert!(
            second_footer_err.gaps.iter().any(|g| matches!(
                &g.reason,
                GapReason::OrderingViolation { detail }
                    if detail.contains("trailing content after footer")
            )),
            "expected OrderingViolation for trailing record after footer, got {:?}",
            second_footer_err.gaps
        );
    }

    #[test]
    fn kline_received_before_bar_close_is_forming_and_not_completed_in_snapshot() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let bar_open = UnixMs::from_millis(0);
        let kline = Kline::new(
            bar_open,
            64000.0,
            64020.0,
            63990.0,
            64010.0,
            Volume::TotalOnly(Qty::from_f64(4.0)),
            ticker.min_ticksize,
        );
        let stream_kind = StreamKind::Kline {
            ticker_info: ticker,
            timeframe: Timeframe::M1,
        };

        // Arrival at 30_000ms is strictly before M1 close at 60_000ms -> must be Forming.
        let forming_event = Event::KlineReceived(
            stream_kind,
            kline,
            test_meta(
                ticker,
                bar_open,
                UnixMs::from_millis(30_000),
                Some(1),
                None,
                UpdateCoverage::Partial,
            ),
        );
        let normalized_forming = NormalizedEvent::from_exchange_event(&forming_event, None)
            .expect("normalize forming kline");
        assert_eq!(normalized_forming.len(), 1);
        assert_eq!(
            normalized_forming[0].availability_time,
            UnixMs::from_millis(30_000)
        );
        assert!(matches!(
            normalized_forming[0].payload,
            NormalizedEventPayload::Bar {
                status: BarStatus::Forming,
                ..
            }
        ));

        // When exchange_time > arrival_time and both < close, availability = max(arrival, exchange).
        let skewed_forming_event = Event::KlineReceived(
            stream_kind,
            kline,
            test_meta(
                ticker,
                UnixMs::from_millis(25_000),
                UnixMs::from_millis(20_000),
                Some(1),
                None,
                UpdateCoverage::Partial,
            ),
        );
        let normalized_skewed = NormalizedEvent::from_exchange_event(&skewed_forming_event, None)
            .expect("normalize skewed forming kline");
        assert_eq!(
            normalized_skewed[0].availability_time,
            UnixMs::from_millis(25_000)
        );
        assert!(matches!(
            normalized_skewed[0].payload,
            NormalizedEventPayload::Bar {
                status: BarStatus::Forming,
                ..
            }
        ));

        // Record forming update and verify snapshot_at(before close) cannot see a Completed bar.
        let mut recorder = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("bar-only recorder");
        recorder
            .record_exchange_event(&forming_event, None)
            .expect("record forming kline");

        // Later update arriving at/after close (60_005ms) becomes Completed.
        let closed_event = Event::KlineReceived(
            stream_kind,
            kline,
            test_meta(
                ticker,
                bar_open,
                UnixMs::from_millis(60_005),
                Some(2),
                Some(1),
                UpdateCoverage::Complete,
            ),
        );
        let normalized_closed = NormalizedEvent::from_exchange_event(&closed_event, None)
            .expect("normalize closed kline");
        assert!(matches!(
            normalized_closed[0].payload,
            NormalizedEventPayload::Bar {
                status: BarStatus::Completed,
                ..
            }
        ));
        recorder
            .record_exchange_event(&closed_event, None)
            .expect("record closed kline");

        let jsonl = recorder.finish_segment().to_jsonl().expect("serialize");
        let stream = ReplayStream::load_jsonl_segments([&jsonl]).expect("load");

        let before_close = stream
            .snapshot_at(instrument, UnixMs::from_millis(59_999))
            .expect("snapshot before close");
        assert_eq!(before_close.applied_event_count, 1);
        assert!(
            before_close.bars.is_empty(),
            "forming bar before close must never appear as Completed in snapshot"
        );

        let after_close = stream
            .snapshot_at(instrument, UnixMs::from_millis(60_005))
            .expect("snapshot after close");
        assert_eq!(after_close.applied_event_count, 2);
        assert_eq!(after_close.bars.len(), 1);
    }

    #[test]
    fn canonical_gap_and_depth_disabled_hashing_uses_tags_and_typed_fields_not_display() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        // Build two independent streams with identical structured gap & depth-disabled inputs.
        let build_stream = |reason: GapReason, history_kind: HistoryKind| {
            let mut rec =
                ReplayRecorder::new(ReplayRecorderConfig::new(7, instrument, history_kind))
                    .expect("recorder");
            let marker = GapMarker {
                segment_id: 7,
                instrument,
                from_sequence: Some(10),
                to_sequence: Some(12),
                from_availability_time: Some(UnixMs::from_millis(1_000)),
                to_availability_time: Some(UnixMs::from_millis(2_000)),
                reason,
            };
            rec.record(NormalizedEvent::gap(
                marker,
                units,
                UnixMs::from_millis(1_500),
                UnixMs::from_millis(2_000),
            ))
            .expect("record gap");
            let jsonl = rec.finish_segment().to_jsonl().expect("serialize");
            ReplayStream::load_jsonl_segments([&jsonl]).expect("load")
        };

        let stream_a = build_stream(
            GapReason::SequenceGap {
                expected: 10,
                found: 12,
            },
            HistoryKind::FullDepthAndTrades,
        );
        let stream_b = build_stream(
            GapReason::SequenceGap {
                expected: 10,
                found: 12,
            },
            HistoryKind::FullDepthAndTrades,
        );

        let snap_a = stream_a
            .snapshot_at(instrument, UnixMs::from_millis(2_000))
            .expect("snap A");
        let snap_b = stream_b
            .snapshot_at(instrument, UnixMs::from_millis(2_000))
            .expect("snap B");
        assert_eq!(snap_a.snapshot_checksum, snap_b.snapshot_checksum);

        // Different variant or different typed fields must yield distinct snapshot checksums.
        let stream_diff_fields = build_stream(
            GapReason::SequenceGap {
                expected: 10,
                found: 13,
            },
            HistoryKind::FullDepthAndTrades,
        );
        let snap_diff_fields = stream_diff_fields
            .snapshot_at(instrument, UnixMs::from_millis(2_000))
            .expect("snap diff fields");
        assert_ne!(snap_a.snapshot_checksum, snap_diff_fields.snapshot_checksum);

        let stream_bar_only = build_stream(
            GapReason::SequenceGap {
                expected: 10,
                found: 12,
            },
            HistoryKind::BarOnly,
        );
        let snap_bar_only = stream_bar_only
            .snapshot_at(instrument, UnixMs::from_millis(2_000))
            .expect("snap bar-only");
        assert_ne!(snap_a.snapshot_checksum, snap_bar_only.snapshot_checksum);

        // Verify canonical tag+field encoding differs from Display string hashing directly.
        let gap_reason = GapReason::SequenceGap {
            expected: 10,
            found: 12,
        };
        let mut canonical_gap = CanonicalHasher::new();
        canonical_gap.write_gap_reason(&gap_reason);
        let mut display_gap = CanonicalHasher::new();
        display_gap.write_str(&gap_reason.to_string());
        assert_ne!(canonical_gap.finish_u64(), display_gap.finish_u64());

        let disabled_reason = DepthDisabledReason::BarOnlyHistory;
        let mut canonical_disabled = CanonicalHasher::new();
        canonical_disabled.write_depth_disabled_reason(&disabled_reason);
        let mut display_disabled = CanonicalHasher::new();
        display_disabled.write_str(&disabled_reason.to_string());
        assert_ne!(
            canonical_disabled.finish_u64(),
            display_disabled.finish_u64()
        );
    }

    fn ob_test_config() -> OrderBlockConfig {
        OrderBlockConfig {
            prior_range_bars: 2,
            opposing_bar_lookback: 2,
            min_breakout_range_ratio: 0.2,
            min_breakout_ticks: 1,
            min_body_ratio: 0.5,
            min_range_multiplier: 1.0,
            ..OrderBlockConfig::default()
        }
    }

    fn player_config(ticker: TickerInfo) -> ReplayPlayerConfig {
        ReplayPlayerConfig::new(ticker)
            .with_timeframe(Timeframe::M1)
            .with_scanner_config(ob_test_config())
    }

    /// The snapshot checksum depends on `open_gap` only while a gap is open.
    #[test]
    fn open_gap_changes_snapshot_checksum_only_while_open() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder");
        let meta = |ms: u64, seq: u64| {
            test_meta(
                ticker,
                UnixMs::from_millis(ms),
                UnixMs::from_millis(ms),
                Some(seq),
                None,
                UpdateCoverage::Complete,
            )
        };
        let depth = make_depth(&[(99.0, 2.0)], &[(101.0, 1.5)]);
        rec.record(NormalizedEvent::depth_snapshot(
            instrument,
            meta(1_000, 1),
            &depth,
            Some(UnixMs::from_millis(1_000)),
        ))
        .expect("depth");
        let marker = GapMarker {
            segment_id: 1,
            instrument,
            from_sequence: None,
            to_sequence: None,
            from_availability_time: Some(UnixMs::from_millis(1_100)),
            to_availability_time: Some(UnixMs::from_millis(1_100)),
            reason: GapReason::UpstreamCoverageGap,
        };
        rec.record(NormalizedEvent::gap(
            marker,
            ticker.tick_lot_units(),
            UnixMs::from_millis(1_100),
            UnixMs::from_millis(1_100),
        ))
        .expect("gap");
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");
        let mut player = ReplayPlayer::new(stream, player_config(ticker)).expect("player");
        player.step().expect("depth step");
        player.step().expect("gap step");

        let s = player.snapshot();
        assert_eq!(s.open_gap, Some(UnixMs::from_millis(1_100)));
        let checksum = |open_gap: Option<UnixMs>| {
            compute_player_snapshot_checksum(
                s.schema_version,
                s.instrument,
                s.as_of,
                s.history_kind,
                s.completeness,
                s.applied_event_count,
                s.last_sequence,
                s.last_exchange_time,
                s.last_availability_time,
                &s.depth_reconstruction,
                &s.raw_bids,
                &s.raw_asks,
                &s.grouped_bids,
                &s.grouped_asks,
                s.book_change_status,
                &s.bid_book_changes,
                &s.ask_book_changes,
                s.ladder_trade_count,
                &s.ladder_trade_bins,
                &s.trades,
                &s.chart_series,
                &s.confirmed_bars,
                &s.scanner_rankings,
                s.scanner_stale_row_count,
                s.scanner_alert_count,
                &s.gap_markers,
                open_gap,
                s.ledger_checksum,
            )
        };
        assert_eq!(checksum(s.open_gap), s.snapshot_checksum);
        assert_ne!(checksum(None), s.snapshot_checksum);

        // Serialized form without an open gap has no open_gap key.
        let mut closed = s.clone();
        closed.open_gap = None;
        let json = serde_json::to_string(&closed).expect("json");
        assert!(!json.contains("open_gap"));
    }

    fn make_kline_bar(
        ticker: TickerInfo,
        open_ms: u64,
        o: f64,
        h: f64,
        l: f64,
        c: f64,
        buy: f64,
        sell: f64,
    ) -> Kline {
        Kline::new(
            UnixMs::from_millis(open_ms),
            o,
            h,
            l,
            c,
            Volume::BuySell(Qty::from_f64(buy), Qty::from_f64(sell)),
            ticker.min_ticksize,
        )
    }

    /// Fixture stream exercising depth snapshot, depth deltas, trades,
    /// forming bar, and completed bars that confirm a real OrderBlock.
    fn record_m42_fixture_stream() -> (TickerInfo, ReplayStream) {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder");

        // 1. Initial depth snapshot at avail 1_000ms.
        let depth0 = make_depth(&[(64000.0, 2.0), (63999.0, 3.0)], &[(64001.0, 1.5)]);
        rec.record(NormalizedEvent::depth_snapshot(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(1_000),
                UnixMs::from_millis(1_000),
                Some(1),
                None,
                UpdateCoverage::Snapshot,
            ),
            &depth0,
            Some(UnixMs::from_millis(1_000)),
        ))
        .expect("depth0");

        // 2. Completed M1 bar #0 (open=0, close_avail=60_000).
        let bar0 = make_kline_bar(ticker, 0, 64000.0, 64004.0, 63998.0, 64002.0, 4.0, 2.0);
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            bar0,
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(60_000)),
        ))
        .expect("bar0");

        // 3. Trade inside bar #1 window at avail 65_000ms.
        rec.record(NormalizedEvent::trade(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(65_000),
                UnixMs::from_millis(65_000),
                Some(2),
                Some(1),
                UpdateCoverage::Complete,
            ),
            Trade::native(
                UnixMs::from_millis(65_000),
                false,
                Price::from_f64(64001.0),
                Qty::from_f64(0.75),
            ),
            Some(UnixMs::from_millis(65_000)),
        ))
        .expect("trade1");

        // 4. Forming update for bar #1 at avail 90_000ms (before 120_000ms close).
        let bar1_forming =
            make_kline_bar(ticker, 60_000, 64002.0, 64003.0, 63997.0, 63999.0, 1.0, 2.0);
        rec.record(NormalizedEvent::forming_bar(
            instrument,
            units,
            Timeframe::M1,
            bar1_forming,
            UpdateCoverage::Partial,
            UnixMs::from_millis(90_000),
        ))
        .expect("bar1 forming");

        // 5. Completed bearish opposing bar #1 (open=60_000, close_avail=120_000).
        let bar1 = make_kline_bar(ticker, 60_000, 64002.0, 64003.0, 63997.0, 63998.0, 2.0, 5.0);
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            bar1,
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .expect("bar1");

        // 6. Depth delta at avail 125_000ms.
        rec.record(NormalizedEvent::depth_delta(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(125_000),
                UnixMs::from_millis(125_000),
                Some(3),
                Some(2),
                UpdateCoverage::Complete,
            ),
            [(Price::from_f64(64000.0), Qty::from_f64(5.5))],
            [(Price::from_f64(64002.0), Qty::from_f64(3.0))],
            Some(UnixMs::from_millis(125_000)),
        ))
        .expect("delta1");

        // 7. Completed strong bullish displacement bar #2 (open=120_000, close_avail=180_000) -> confirms Bullish OB!
        let bar2 = make_kline_bar(
            ticker, 120_000, 63998.0, 64015.0, 63997.5, 64014.0, 15.0, 2.0,
        );
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            bar2,
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(180_000)),
        ))
        .expect("bar2");

        // 8. Trade + completed bar #3 (open=180_000, close_avail=240_000) + bar #4 (240_000 -> 300_000)
        rec.record(NormalizedEvent::trade(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(185_000),
                UnixMs::from_millis(185_000),
                Some(4),
                Some(3),
                UpdateCoverage::Complete,
            ),
            Trade::native(
                UnixMs::from_millis(185_000),
                true,
                Price::from_f64(64014.0),
                Qty::from_f64(1.25),
            ),
            Some(UnixMs::from_millis(185_000)),
        ))
        .expect("trade2");

        let bar3 = make_kline_bar(
            ticker, 180_000, 64014.0, 64016.0, 64010.0, 64011.0, 3.0, 6.0,
        );
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            bar3,
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(240_000)),
        ))
        .expect("bar3");

        let bar4 = make_kline_bar(
            ticker, 240_000, 64011.0, 64030.0, 64010.5, 64029.0, 18.0, 1.0,
        );
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            bar4,
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(300_000)),
        ))
        .expect("bar4");

        let jsonl = rec.finish_segment().to_jsonl().expect("serialize");
        let stream = ReplayStream::load_jsonl_segments([&jsonl]).expect("load stream");
        (ticker, stream)
    }

    #[test]
    fn m42_a_sequential_playback_and_seek_produce_byte_identical_snapshot_and_ledger() {
        let (ticker, stream) = record_m42_fixture_stream();
        let mid_t = UnixMs::from_millis(180_000);

        // Player 1: sequential playback to mid_t (180_000ms).
        let mut seq_player =
            ReplayPlayer::new(stream.clone(), player_config(ticker)).expect("seq player");
        seq_player.play();
        seq_player.tick(60_000).expect("tick 1");
        seq_player.tick(60_000).expect("tick 2");
        seq_player.tick(60_000).expect("tick 3");
        assert_eq!(seq_player.clock(), mid_t);
        seq_player.pump_until_idle();

        let snap_seq = seq_player.snapshot();
        let ledger_seq = seq_player.ledger().clone();
        let snap_seq_bytes = snap_seq.to_canonical_bytes().expect("serialize seq snap");
        let ledger_seq_bytes = ledger_seq
            .to_canonical_bytes()
            .expect("serialize seq ledger");

        // Player 2: fresh player seeking directly to mid_t.
        let mut seek_player =
            ReplayPlayer::new(stream.clone(), player_config(ticker)).expect("seek player");
        seek_player.seek(mid_t).expect("seek to mid_t");
        seek_player.pump_until_idle();

        let snap_seek = seek_player.snapshot();
        let ledger_seek = seek_player.ledger().clone();
        let snap_seek_bytes = snap_seek.to_canonical_bytes().expect("serialize seek snap");
        let ledger_seek_bytes = ledger_seek
            .to_canonical_bytes()
            .expect("serialize seek ledger");

        assert_eq!(snap_seq, snap_seek);
        assert_eq!(snap_seq.snapshot_checksum, snap_seek.snapshot_checksum);
        assert_eq!(snap_seq_bytes, snap_seek_bytes);
        assert_eq!(ledger_seq, ledger_seek);
        assert_eq!(ledger_seq.ledger_checksum, ledger_seek.ledger_checksum);
        assert_eq!(ledger_seq_bytes, ledger_seek_bytes);

        // Verify production reducers were actually exercised and populated.
        assert_eq!(snap_seq.applied_event_count, 7);
        assert_eq!(snap_seq.confirmed_bars.len(), 3);
        assert_eq!(
            seq_player
                .chart_series(Timeframe::M1)
                .expect("chart series")
                .point_count(),
            3
        );
        assert!(snap_seq.depth_reconstruction.is_available());
        assert_eq!(snap_seq.book_change_status, ReplayBookChangeStatus::Active);
        assert!(
            !snap_seq.scanner_rankings.is_empty(),
            "OrderBlock ranking must populate via HardenedScanner"
        );
        let seq_scan = seq_player
            .painted_worker_scan()
            .expect("sequential worker scan painted");
        let seek_scan = seek_player
            .painted_worker_scan()
            .expect("seek worker scan painted");
        assert_eq!(seq_scan.generation, seq_player.worker_generation());
        assert_eq!(seek_scan.generation, seek_player.worker_generation());
        assert_eq!(seq_scan.as_of, seek_scan.as_of);
        assert_eq!(seq_scan.series_scans, seek_scan.series_scans);
        assert!(
            !seq_scan.series_scans[0].1.order_blocks.is_empty(),
            "worker scan_kline_series must detect confirmed OrderBlock"
        );
        assert_eq!(
            snap_seq.to_m4_1_snapshot(),
            stream
                .snapshot_at(ticker.instrument_id(), mid_t)
                .expect("m4.1 snapshot at mid_t")
        );
    }

    #[test]
    fn m42_b_seek_backwards_then_forwards_cancels_pending_scan_and_discards_stale_result() {
        use std::sync::Barrier;

        let (ticker, stream) = record_m42_fixture_stream();
        let t1 = UnixMs::from_millis(180_000);
        let t2 = UnixMs::from_millis(300_000);

        let mut player = ReplayPlayer::new(stream.clone(), player_config(ticker)).expect("player");
        player.seek(t2).expect("initial seek to t2");
        player.pump_until_idle();
        let baseline_scan = player
            .painted_worker_scan()
            .expect("baseline scan at t2")
            .series_scans
            .clone();

        // Install a deterministic barrier that pauses the worker only when it
        // runs the scan triggered by our backwards seek to t1 (generation 3).
        let entered_gen = Arc::new(AtomicU64::new(0));
        let start_barrier = Arc::new(Barrier::new(2));
        let release_barrier = Arc::new(Barrier::new(2));

        let target_gen = player.worker_generation() + 1;
        let entered_clone = Arc::clone(&entered_gen);
        let start_clone = Arc::clone(&start_barrier);
        let release_clone = Arc::clone(&release_barrier);
        player.set_worker_hook(Some(Arc::new(move |gen_id, _as_of| {
            if gen_id == target_gen {
                entered_clone.store(gen_id, Ordering::Release);
                start_clone.wait();
                release_clone.wait();
            }
        })));

        // Seek backwards to t1 -> starts worker job `target_gen` and blocks inside worker.
        player.seek(t1).expect("seek backwards to t1");
        start_barrier.wait();
        assert_eq!(entered_gen.load(Ordering::Acquire), target_gen);
        assert!(player.scan_pending());
        assert!(
            player.painted_worker_scan().is_none(),
            "seek must clear prior painted scan immediately"
        );

        // Seek forwards to t2 while the backwards scan is still pending on the worker.
        player
            .seek(t2)
            .expect("seek forwards to t2 across pending scan");
        assert!(
            player.cancelled_jobs_count() > 0,
            "seek must record cancelled job when superseding in-flight scan"
        );
        assert!(
            player.painted_worker_scan().is_none(),
            "no stale result may paint after seek"
        );

        // Release the blocked backwards scan and drain to idle.
        release_barrier.wait();
        player.pump_until_idle();

        assert!(
            player.stale_results_discarded_count() > 0,
            "late result from cancelled generation must be discarded and counted"
        );
        let final_scan = player
            .painted_worker_scan()
            .expect("final scan at t2 must paint");
        assert_eq!(final_scan.generation, player.worker_generation());
        assert_eq!(final_scan.as_of, t2);
        assert_eq!(final_scan.series_scans, baseline_scan);

        // Final snapshot must match sequential playback to t2 byte-for-byte.
        let mut seq = ReplayPlayer::new(stream, player_config(ticker)).expect("seq");
        seq.play();
        seq.advance_to(t2).expect("advance to t2");
        assert_eq!(
            player
                .snapshot()
                .to_canonical_bytes()
                .expect("player bytes"),
            seq.snapshot().to_canonical_bytes().expect("seq bytes")
        );
    }

    #[test]
    fn m42_c_as_of_join_excludes_future_availability_and_unconfirmed_bars_and_includes_at_avail() {
        let (ticker, stream) = record_m42_fixture_stream();
        let instrument = ticker.instrument_id();

        let mut player = ReplayPlayer::new(stream.clone(), player_config(ticker)).expect("player");

        // At 90_000ms: bar #1 has a Forming update (avail 90_000ms), while its
        // Completed confirmation arrives at 120_000ms.
        player.seek(UnixMs::from_millis(90_000)).expect("seek 90s");
        let snap_90 = player.snapshot();
        // Forming bar is present on live chart_series (2 bars: bar0 + forming bar1),
        // but ONLY bar0 is confirmed!
        assert_eq!(
            player
                .chart_series(Timeframe::M1)
                .expect("chart")
                .point_count(),
            2
        );
        assert_eq!(snap_90.confirmed_bars.len(), 1);
        assert_eq!(snap_90.confirmed_bars[0].kline.time, UnixMs::from_millis(0));

        // Future completed bar #1 (avail 120_000ms) must be excluded at 119_999ms.
        player
            .seek(UnixMs::from_millis(119_999))
            .expect("seek 119.999s");
        let snap_before_close = player.snapshot();
        assert_eq!(snap_before_close.confirmed_bars.len(), 1);
        assert_eq!(
            stream
                .snapshot_at(instrument, UnixMs::from_millis(119_999))
                .expect("m4.1 snapshot")
                .bars
                .len(),
            1
        );

        // Negative guard: querying future as-of past simulation clock must fail.
        let future_err = player
            .query_as_of(UnixMs::from_millis(120_000))
            .expect_err("future as-of query beyond simulation clock must fail");
        assert!(matches!(future_err, ReplayError::FutureAsOfQuery { .. }));

        // At as_of == 120_000ms: completed bar #1 joins confirmed state and scanner.
        player
            .seek(UnixMs::from_millis(120_000))
            .expect("seek 120s");
        let snap_at_close = player.snapshot();
        assert_eq!(snap_at_close.confirmed_bars.len(), 2);
        assert_eq!(
            snap_at_close.confirmed_bars[1].kline.time,
            UnixMs::from_millis(60_000)
        );
        // Earlier as-of join query at 90_000ms still excludes bar #1.
        let as_of_90 = player
            .query_as_of(UnixMs::from_millis(90_000))
            .expect("past as-of query");
        assert_eq!(as_of_90.confirmed_bars.len(), 1);
        assert_eq!(as_of_90.snapshot_checksum, snap_90.snapshot_checksum);

        // Delayed trade whose exchange_time (10_000) precedes as_of (50_000) yet
        // availability_time (70_000) is in the future must be excluded until 70_000.
        let mut delayed_rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("delayed recorder");
        delayed_rec
            .record(NormalizedEvent::trade(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(10_000),
                    UnixMs::from_millis(70_000),
                    Some(1),
                    None,
                    UpdateCoverage::Complete,
                ),
                Trade::native(
                    UnixMs::from_millis(10_000),
                    false,
                    Price::from_f64(64005.0),
                    Qty::from_f64(2.0),
                ),
                Some(UnixMs::from_millis(70_000)),
            ))
            .expect("record delayed trade");
        let delayed_jsonl = delayed_rec.finish_segment().to_jsonl().expect("serialize");
        let delayed_stream =
            ReplayStream::load_jsonl_segments([delayed_jsonl.as_str()]).expect("load delayed");
        let mut delayed_player =
            ReplayPlayer::new(delayed_stream.clone(), player_config(ticker)).expect("player");
        delayed_player
            .seek(UnixMs::from_millis(69_999))
            .expect("seek before trade availability");
        assert_eq!(delayed_player.snapshot().trades.len(), 0);
        assert_eq!(delayed_player.ladder_trades().raw.len(), 0);
        assert_eq!(
            delayed_stream
                .snapshot_at(instrument, UnixMs::from_millis(69_999))
                .expect("m4.1 before avail")
                .trades
                .len(),
            0
        );
        delayed_player
            .seek(UnixMs::from_millis(70_000))
            .expect("seek at trade availability");
        assert_eq!(delayed_player.snapshot().trades.len(), 1);
        assert_eq!(delayed_player.ladder_trades().raw.len(), 1);
    }

    #[test]
    fn m42_d_pause_freezes_clock_step_advances_one_unit_and_speed_preserves_ledger() {
        let (ticker, stream) = record_m42_fixture_stream();

        // Validate bounded speed set (0.25x..=16x).
        assert!(ReplaySpeed::try_from_factor(0.1).is_err());
        assert!(ReplaySpeed::try_from_factor(32.0).is_err());
        assert_eq!(
            ReplaySpeed::try_from_factor(0.25).expect("0.25x"),
            ReplaySpeed::X0_25
        );
        assert_eq!(
            ReplaySpeed::try_from_factor(8.0).expect("8x"),
            ReplaySpeed::X8
        );
        assert_eq!(
            ReplaySpeed::try_from_factor(16.0).expect("16x"),
            ReplaySpeed::X16
        );

        // 1. Pause freezes clock; step advances exactly one unit.
        let mut p_step = ReplayPlayer::new(stream.clone(), player_config(ticker)).expect("player");
        assert!(p_step.is_paused());
        assert_eq!(p_step.tick(10_000).expect("paused tick"), 0);
        assert_eq!(p_step.clock(), UnixMs::ZERO);
        assert_eq!(
            p_step
                .advance_to(UnixMs::from_millis(5_000))
                .expect("paused advance"),
            0
        );
        assert_eq!(p_step.clock(), UnixMs::ZERO);

        // Step by Event: advances exactly 1 event per step.
        assert_eq!(p_step.step().expect("step 1"), 1);
        assert_eq!(p_step.snapshot().applied_event_count, 1);
        assert_eq!(p_step.clock(), UnixMs::from_millis(1_000));
        assert_eq!(p_step.step().expect("step 2"), 1);
        assert_eq!(p_step.snapshot().applied_event_count, 2);
        assert_eq!(p_step.clock(), UnixMs::from_millis(60_000));

        // Step by BarBoundary(M1): advances clock by exactly one M1 boundary (60_000 -> 120_000).
        p_step.set_step_mode(ReplayStepMode::BarBoundary(Timeframe::M1));
        p_step.step().expect("step bar boundary");
        assert_eq!(p_step.clock(), UnixMs::from_millis(120_000));
        assert_eq!(p_step.snapshot().confirmed_bars.len(), 2);

        // 2. Speed changes only rate, never content: 1x vs 8x produce identical ledger & snapshot.
        let target = UnixMs::from_millis(240_000);
        let mut p_1x = ReplayPlayer::new(stream.clone(), player_config(ticker)).expect("p_1x");
        p_1x.set_speed(ReplaySpeed::X1);
        p_1x.play();
        for _ in 0..24 {
            p_1x.tick(10_000).expect("1x tick");
        }
        assert_eq!(p_1x.clock(), target);

        let mut p_8x = ReplayPlayer::new(stream, player_config(ticker)).expect("p_8x");
        p_8x.set_speed(ReplaySpeed::X8);
        p_8x.play();
        for _ in 0..3 {
            p_8x.tick(10_000).expect("8x tick");
        }
        assert_eq!(p_8x.clock(), target);

        assert_eq!(
            p_1x.ledger().to_canonical_bytes().expect("1x ledger"),
            p_8x.ledger().to_canonical_bytes().expect("8x ledger")
        );
        assert_eq!(
            p_1x.snapshot().to_canonical_bytes().expect("1x snap"),
            p_8x.snapshot().to_canonical_bytes().expect("8x snap")
        );
    }

    #[test]
    fn m42_e_damaged_segment_surfaces_gap_state_and_bar_only_disables_depth() {
        let ticker = test_ticker();
        let (instrument, seg1_jsonl, seg2_jsonl) = record_fixture_two_segments();

        // Corrupt event checksum in segment 2 so loading detects damage with GapMarker.
        let mut seg2_corrupt = ReplaySegment::from_jsonl_checked(&seg2_jsonl).expect("parse seg2");
        seg2_corrupt.events[1].checksum ^= 0x00ff_00ff;
        let seg2_corrupt_jsonl = seg2_corrupt.to_jsonl().expect("serialize corrupt");

        let mut damaged_player = ReplayPlayer::from_jsonl_segments_allow_damaged(
            [seg1_jsonl.as_str(), seg2_corrupt_jsonl.as_str()],
            ReplayPlayerConfig::new(ticker).with_scanner_config(ob_test_config()),
        )
        .expect("damaged stream loads into player");
        assert!(damaged_player.has_stream_damage());

        damaged_player.play();
        damaged_player
            .advance_to(UnixMs::from_millis(100_000))
            .expect("play across damaged segment");

        assert_eq!(damaged_player.state(), PlaybackState::Completed);
        assert_eq!(damaged_player.completeness(), ReplayCompleteness::Damaged);
        assert!(!damaged_player.completeness().is_complete());
        assert!(damaged_player.has_gaps());
        assert!(
            damaged_player
                .active_gaps()
                .iter()
                .any(|g| matches!(g.reason, GapReason::ChecksumMismatch { sequence: 5, .. })),
            "expected ChecksumMismatch gap marker surfaced, got {:?}",
            damaged_player.active_gaps()
        );
        assert!(matches!(
            damaged_player.depth_status(),
            DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::DepthGap { .. }
            }
        ));
        assert_eq!(
            damaged_player.book_tracker().status(),
            BookChangeStatus::Suspended
        );
        let damaged_snap = damaged_player.snapshot();
        assert_eq!(damaged_snap.completeness, ReplayCompleteness::Damaged);
        assert!(!damaged_snap.gap_markers.is_empty());

        // Truncated segment (missing footer) also enters Damaged + GapMarker state.
        let mut truncated_lines: Vec<&str> = seg2_jsonl.lines().collect();
        truncated_lines.pop();
        let mut seg2_truncated = truncated_lines.join("\n");
        seg2_truncated.push('\n');
        let mut truncated_player = ReplayPlayer::from_jsonl_segments_allow_damaged(
            [seg1_jsonl.as_str(), seg2_truncated.as_str()],
            ReplayPlayerConfig::new(ticker).with_scanner_config(ob_test_config()),
        )
        .expect("truncated stream loads into player");
        truncated_player.play();
        truncated_player
            .advance_to(UnixMs::from_millis(100_000))
            .expect("play across truncated segment");
        assert_eq!(truncated_player.completeness(), ReplayCompleteness::Damaged);
        assert!(
            truncated_player
                .active_gaps()
                .iter()
                .any(|g| matches!(g.reason, GapReason::MissingFooter))
        );

        // Bar-only history keeps depth unavailable throughout playback.
        let units = ticker.tick_lot_units();
        let mut bar_rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::BarOnly,
        ))
        .expect("bar-only recorder");
        let bar = make_kline_bar(ticker, 0, 64000.0, 64020.0, 63990.0, 64010.0, 5.0, 2.0);
        bar_rec
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                bar,
                UpdateCoverage::Complete,
                None,
            ))
            .expect("record bar");
        let bar_jsonl = bar_rec.finish_segment().to_jsonl().expect("serialize");
        let bar_stream =
            ReplayStream::load_jsonl_segments([bar_jsonl.as_str()]).expect("load bar-only");

        let mut bar_player =
            ReplayPlayer::new(bar_stream, player_config(ticker)).expect("bar player");
        assert_eq!(
            bar_player.depth_status(),
            &DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::BarOnlyHistory
            }
        );
        bar_player.play();
        bar_player
            .advance_to(UnixMs::from_millis(60_000))
            .expect("play bar-only");
        assert!(bar_player.raw_depth().is_none());
        assert_eq!(
            bar_player.depth_status(),
            &DepthReconstructionStatus::Disabled {
                reason: DepthDisabledReason::BarOnlyHistory
            }
        );
        assert_eq!(
            bar_player.book_tracker().status(),
            BookChangeStatus::AwaitingSnapshot
        );
        assert_eq!(bar_player.snapshot().confirmed_bars.len(), 1);
    }

    fn next_splitmix64(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn record_seeded_replay_stream(
        seed: u64,
        bar_count: usize,
    ) -> (TickerInfo, ReplayStream, UnixMs) {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let mut rng = seed;
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("seeded recorder");

        let mut price = 64_000.0_f64;
        let mut seq = 1u64;
        let depth0 = make_depth(
            &[(price - 1.0, 2.5), (price - 2.0, 4.0)],
            &[(price + 1.0, 2.0), (price + 2.0, 3.5)],
        );
        rec.record(NormalizedEvent::depth_snapshot(
            instrument,
            test_meta(
                ticker,
                UnixMs::from_millis(1_000),
                UnixMs::from_millis(1_000),
                Some(seq),
                None,
                UpdateCoverage::Snapshot,
            ),
            &depth0,
            Some(UnixMs::from_millis(1_000)),
        ))
        .expect("initial snapshot");

        let mut last_avail_ms = 1_000u64;
        for i in 0..bar_count {
            let open_ms = (i as u64) * 60_000;
            let r1 = (next_splitmix64(&mut rng) % 200) as f64 / 10.0 - 10.0;
            let r2 = (next_splitmix64(&mut rng) % 100) as f64 / 10.0 + 1.0;
            let open = price;
            let close = (open + r1).max(1_000.0);
            let high = open.max(close) + r2;
            let low = (open.min(close) - r2).max(500.0);
            let buy_qty = 1.0 + ((next_splitmix64(&mut rng) % 50) as f64) * 0.25;
            let sell_qty = 1.0 + ((next_splitmix64(&mut rng) % 50) as f64) * 0.25;

            let trade_avail = open_ms + 25_000;
            if trade_avail >= last_avail_ms {
                seq += 1;
                let is_buyer_maker = next_splitmix64(&mut rng) & 1 == 0;
                rec.record(NormalizedEvent::trade(
                    instrument,
                    test_meta(
                        ticker,
                        UnixMs::from_millis(trade_avail),
                        UnixMs::from_millis(trade_avail),
                        Some(seq),
                        Some(seq - 1),
                        UpdateCoverage::Complete,
                    ),
                    Trade::native(
                        UnixMs::from_millis(trade_avail),
                        is_buyer_maker,
                        Price::from_f64(close),
                        Qty::from_f64(0.5 + ((next_splitmix64(&mut rng) % 10) as f64) * 0.1),
                    ),
                    Some(UnixMs::from_millis(trade_avail)),
                ))
                .expect("seeded trade");
            }

            let delta_avail = open_ms + 40_000;
            seq += 1;
            rec.record(NormalizedEvent::depth_delta(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(delta_avail),
                    UnixMs::from_millis(delta_avail),
                    Some(seq),
                    Some(seq - 1),
                    UpdateCoverage::Complete,
                ),
                [(Price::from_f64(low), Qty::from_f64(1.0 + (i % 4) as f64))],
                [(Price::from_f64(high), Qty::from_f64(1.5 + (i % 3) as f64))],
                Some(UnixMs::from_millis(delta_avail)),
            ))
            .expect("seeded delta");

            let bar_avail = open_ms + 60_000;
            let bar = make_kline_bar(ticker, open_ms, open, high, low, close, buy_qty, sell_qty);
            rec.record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                bar,
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(bar_avail)),
            ))
            .expect("seeded bar");
            last_avail_ms = bar_avail;
            price = close;
        }

        let jsonl = rec.finish_segment().to_jsonl().expect("serialize seeded");
        let stream = ReplayStream::load_jsonl_segments([&jsonl]).expect("load seeded");
        (ticker, stream, UnixMs::from_millis(last_avail_ms))
    }

    #[test]
    fn m45_replay_repeated_seeded_runs_produce_byte_identical_full_ledgers() {
        let (ticker_a, stream_a, end_t) = record_seeded_replay_stream(0x5EED_4501, 48);
        let (ticker_b, stream_b, end_t_b) = record_seeded_replay_stream(0x5EED_4501, 48);
        assert_eq!(end_t, end_t_b);

        let mut run_a = ReplayPlayer::new(stream_a, player_config(ticker_a)).expect("run A");
        run_a.play();
        run_a.advance_to(end_t).expect("advance A");
        run_a.pump_until_idle();

        let mut run_b = ReplayPlayer::new(stream_b, player_config(ticker_b)).expect("run B");
        run_b.play();
        run_b.advance_to(end_t).expect("advance B");
        run_b.pump_until_idle();

        let ledger_a = run_a.ledger();
        let ledger_b = run_b.ledger();
        assert!(!ledger_a.entries.is_empty());
        assert_eq!(ledger_a.entries, ledger_b.entries);
        assert_eq!(ledger_a.ledger_checksum, ledger_b.ledger_checksum);
        assert_eq!(
            ledger_a.to_canonical_bytes().expect("ledger A bytes"),
            ledger_b.to_canonical_bytes().expect("ledger B bytes")
        );
        assert_eq!(
            run_a.snapshot().to_canonical_bytes().expect("snap A bytes"),
            run_b.snapshot().to_canonical_bytes().expect("snap B bytes")
        );

        // Negative: a divergent seed with identical bar/event count must diverge in full ledger bytes.
        let (ticker_c, stream_c, end_t_c) = record_seeded_replay_stream(0x5EED_9999, 48);
        let mut run_c = ReplayPlayer::new(stream_c, player_config(ticker_c)).expect("run C");
        run_c.play();
        run_c.advance_to(end_t_c).expect("advance C");
        run_c.pump_until_idle();
        assert_eq!(run_a.ledger().entries.len(), run_c.ledger().entries.len());
        assert_ne!(
            run_a.ledger().to_canonical_bytes().expect("ledger A"),
            run_c.ledger().to_canonical_bytes().expect("ledger C")
        );
    }

    #[test]
    fn m45_replay_future_data_alteration_leaves_prior_ledger_and_events_unchanged() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();
        let cutoff = UnixMs::from_millis(120_000);

        let build_with_future = |future_price: f64, future_avail_ms: u64| -> ReplayStream {
            let mut seg1 = ReplayRecorder::new(ReplayRecorderConfig::new(
                1,
                instrument,
                HistoryKind::FullDepthAndTrades,
            ))
            .expect("seg1");
            seg1.record(NormalizedEvent::depth_snapshot(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(1_000),
                    UnixMs::from_millis(1_000),
                    Some(1),
                    None,
                    UpdateCoverage::Snapshot,
                ),
                &make_depth(&[(64_000.0, 2.0)], &[(64_001.0, 2.0)]),
                Some(UnixMs::from_millis(1_000)),
            ))
            .expect("depth");
            seg1.record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                make_kline_bar(ticker, 0, 64_000.0, 64_005.0, 63_995.0, 64_002.0, 5.0, 3.0),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(60_000)),
            ))
            .expect("bar0");
            seg1.record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                make_kline_bar(
                    ticker, 60_000, 64_002.0, 64_010.0, 64_000.0, 64_008.0, 7.0, 2.0,
                ),
                UpdateCoverage::Complete,
                Some(cutoff),
            ))
            .expect("bar1");
            let seg1_jsonl = seg1.finish_segment().to_jsonl().expect("seg1 jsonl");

            let mut seg2 = ReplayRecorder::new(
                ReplayRecorderConfig::new(2, instrument, HistoryKind::FullDepthAndTrades)
                    .with_first_sequence(4),
            )
            .expect("seg2");
            // Future bar (even with backdated exchange_time <= cutoff, availability_time > cutoff)
            seg2.record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                make_kline_bar(
                    ticker,
                    120_000,
                    future_price,
                    future_price + 10.0,
                    future_price - 10.0,
                    future_price + 5.0,
                    20.0,
                    1.0,
                ),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(future_avail_ms)),
            ))
            .expect("future bar");
            seg2.record(NormalizedEvent::trade(
                instrument,
                test_meta(
                    ticker,
                    UnixMs::from_millis(30_000), // backdated exchange_time < cutoff
                    UnixMs::from_millis(future_avail_ms + 1_000),
                    Some(2),
                    Some(1),
                    UpdateCoverage::Complete,
                ),
                Trade::native(
                    UnixMs::from_millis(30_000),
                    false,
                    Price::from_f64(future_price),
                    Qty::from_f64(50.0),
                ),
                Some(UnixMs::from_millis(future_avail_ms + 1_000)),
            ))
            .expect("future trade");
            let seg2_jsonl = seg2.finish_segment().to_jsonl().expect("seg2 jsonl");
            ReplayStream::load_jsonl_segments([&seg1_jsonl, &seg2_jsonl]).expect("load stream")
        };

        let stream_a = build_with_future(64_100.0, 180_000);
        let stream_b = build_with_future(99_900.0, 240_000);

        let mut p_a = ReplayPlayer::new(stream_a.clone(), player_config(ticker)).expect("p_a");
        p_a.play();
        p_a.advance_to(cutoff).expect("advance a");
        p_a.pump_until_idle();

        let mut p_b = ReplayPlayer::new(stream_b.clone(), player_config(ticker)).expect("p_b");
        p_b.play();
        p_b.advance_to(cutoff).expect("advance b");
        p_b.pump_until_idle();

        assert_eq!(
            p_a.ledger().to_canonical_bytes().expect("ledger a"),
            p_b.ledger().to_canonical_bytes().expect("ledger b")
        );
        assert_eq!(
            p_a.snapshot().to_canonical_bytes().expect("snap a"),
            p_b.snapshot().to_canonical_bytes().expect("snap b")
        );

        // Advancing both past future events changes future state while query_as_of(cutoff) remains unchanged.
        p_a.advance_to(UnixMs::from_millis(300_000))
            .expect("future a");
        p_b.advance_to(UnixMs::from_millis(300_000))
            .expect("future b");
        assert_ne!(
            p_a.snapshot().to_canonical_bytes().expect("future snap a"),
            p_b.snapshot().to_canonical_bytes().expect("future snap b")
        );
        assert_eq!(
            p_a.query_as_of(cutoff)
                .expect("as_of a")
                .to_canonical_bytes()
                .expect("bytes a"),
            p_b.query_as_of(cutoff)
                .expect("as_of b")
                .to_canonical_bytes()
                .expect("bytes b")
        );
    }

    #[test]
    fn m45_replay_large_worker_scan_cancels_promptly_and_discards_stale_results() {
        use std::sync::Barrier;

        let (ticker, stream, end_t) = record_seeded_replay_stream(0x5EED_BEEF, 2_000);
        let mut player = ReplayPlayer::new(stream, player_config(ticker)).expect("large player");

        let start_barrier = Arc::new(Barrier::new(2));
        let release_barrier = Arc::new(Barrier::new(2));
        let target_gen = player.worker_generation() + 1;

        let start_clone = Arc::clone(&start_barrier);
        let release_clone = Arc::clone(&release_barrier);
        player.set_worker_hook(Some(Arc::new(move |gen_id, _as_of| {
            if gen_id == target_gen {
                start_clone.wait();
                release_clone.wait();
            }
        })));

        // Trigger bounded worker scan on large stream.
        player.seek(end_t).expect("seek to end");
        start_barrier.wait();
        assert!(player.scan_pending());

        // Cancel promptly without blocking on the worker.
        let started_cancel = std::time::Instant::now();
        let cancelled = player.cancel_pending_scan();
        assert!(cancelled);
        assert!(
            started_cancel.elapsed() < Duration::from_millis(50),
            "cancellation must return promptly without blocking"
        );
        assert!(!player.scan_pending());
        assert_eq!(player.cancelled_jobs_count(), 1);
        assert!(player.painted_worker_scan().is_none());

        // Release worker; stale result must be discarded and never paint.
        release_barrier.wait();
        player.pump_until_idle();
        assert_eq!(player.stale_results_discarded_count(), 1);
        assert!(player.painted_worker_scan().is_none());
    }

    #[test]
    fn m45_replay_negative_truncated_input_fails_visibly_and_never_replays_as_complete() {
        let (instrument, seg1_jsonl, seg2_jsonl) = record_fixture_two_segments();
        let ticker = test_ticker();

        let mut seg2_lines: Vec<&str> = seg2_jsonl.lines().collect();
        seg2_lines.pop(); // drop footer
        seg2_lines.push("{\"record\":\"event\",\"data\":{\"truncated\":");
        let truncated_jsonl = format!("{}\n", seg2_lines.join("\n"));

        let load_err =
            ReplayStream::load_jsonl_segments([seg1_jsonl.as_str(), truncated_jsonl.as_str()])
                .expect_err("truncated input must fail strict stream load");
        assert!(!load_err.gap_markers.is_empty());

        let mut player = ReplayPlayer::from_jsonl_segments_allow_damaged(
            [seg1_jsonl.as_str(), truncated_jsonl.as_str()],
            player_config(ticker),
        )
        .expect("damaged player constructs with gap markers");
        player.play();
        player
            .advance_to(UnixMs::from_millis(120_000))
            .expect("advance");

        assert_ne!(player.completeness(), ReplayCompleteness::Complete);
        assert!(!player.completeness().is_complete());
        assert_eq!(player.completeness(), ReplayCompleteness::Damaged);
        assert!(player.has_gaps());
        assert!(player.has_stream_damage());
        let snap = player.snapshot();
        assert_eq!(snap.instrument, instrument);
        assert_eq!(snap.completeness, ReplayCompleteness::Damaged);
        assert!(!snap.gap_markers.is_empty());
    }

    #[test]
    fn m45_replay_player_drop_does_not_block_on_stalled_worker() {
        use std::sync::Barrier;
        use std::time::Instant;

        let (ticker, stream, end_t) = record_seeded_replay_stream(0x5EED_4502, 48);
        let mut player = ReplayPlayer::new(stream, player_config(ticker)).expect("player");
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let entered_clone = Arc::clone(&entered);
        let release_clone = Arc::clone(&release);
        player.set_worker_hook(Some(Arc::new(move |_gen_id, _as_of| {
            entered_clone.wait();
            release_clone.wait();
        })));

        player.seek(end_t).expect("seek starts worker");
        entered.wait();

        let drop_started = Instant::now();
        drop(player);
        assert!(
            drop_started.elapsed() < Duration::from_millis(50),
            "ReplayPlayer::drop must not block on stalled worker: {:?}",
            drop_started.elapsed()
        );

        release.wait();
    }
}

pub mod bookmarks;

#[cfg(test)]
mod bench_tests;
