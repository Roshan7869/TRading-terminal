use crate::layout::pane::{ContentKind, LinkGroup};
use crate::panel::ladder::{BookChangeStatus, InferredBookChange};
use exchange::{
    AggressorSide, InstrumentId, SessionTag, TickLotUnits, UnixMs, UpdateCoverage,
    unit::{Price, PriceStep, Qty},
};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TradeSideBreakdown {
    pub native_buy: Qty,
    pub native_sell: Qty,
    pub inferred_buy: Qty,
    pub inferred_sell: Qty,
    pub unknown: Qty,
}

impl TradeSideBreakdown {
    pub fn add_trade(&mut self, side: AggressorSide, qty: Qty) {
        if qty.units < 0 {
            return;
        }
        match side {
            AggressorSide::NativeBuy => self.native_buy += qty,
            AggressorSide::NativeSell => self.native_sell += qty,
            AggressorSide::InferredBuy => self.inferred_buy += qty,
            AggressorSide::InferredSell => self.inferred_sell += qty,
            AggressorSide::Unknown => self.unknown += qty,
        }
    }

    pub fn total_buy(&self) -> Qty {
        self.native_buy + self.inferred_buy
    }

    pub fn total_sell(&self) -> Qty {
        self.native_sell + self.inferred_sell
    }

    pub fn total(&self) -> Qty {
        self.native_buy + self.native_sell + self.inferred_buy + self.inferred_sell + self.unknown
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DepthSyncStatus {
    #[default]
    Uninit,
    Synced,
    ResyncingFromSnapshot,
}

impl std::fmt::Display for DepthSyncStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Uninit => "Uninit",
            Self::Synced => "Synced",
            Self::ResyncingFromSnapshot => "Resyncing",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AnalyticsStatus {
    #[default]
    Active,
    PausedOnGap {
        reason: String,
    },
}

impl AnalyticsStatus {
    pub fn is_paused(&self) -> bool {
        matches!(self, Self::PausedOnGap { .. })
    }
}

impl std::fmt::Display for AnalyticsStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Active => f.write_str("Active"),
            Self::PausedOnGap { reason } => write!(f, "Paused ({reason})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionKind {
    StaleGeneration,
    SequenceGap,
    CoverageGap,
    AwaitingSnapshot,
    StaleTimestamp,
    InstrumentMismatch,
}

impl std::fmt::Display for RejectionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::StaleGeneration => "Old generation",
            Self::SequenceGap => "Sequence gap",
            Self::CoverageGap => "Coverage gap",
            Self::AwaitingSnapshot => "Awaiting snapshot",
            Self::StaleTimestamp => "Stale timestamp",
            Self::InstrumentMismatch => "Instrument mismatch",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectionInfo {
    pub kind: RejectionKind,
    pub reason: String,
    pub generation: u64,
    pub source_sequence: Option<u64>,
    pub exchange_time: UnixMs,
    pub arrival_time: UnixMs,
}

/// Immutable ladder/DOM snapshot exposed to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LadderSnapshot {
    pub instrument: InstrumentId,
    pub price_step: PriceStep,
    pub bids: BTreeMap<Price, Qty>,
    pub asks: BTreeMap<Price, Qty>,
    pub trade_bins: BTreeMap<Price, TradeSideBreakdown>,
    pub raw_spread: Option<Price>,
    pub last_exchange_time: Option<UnixMs>,
    pub analytics_paused: bool,
    pub depth_synced: bool,
    pub book_change_status: BookChangeStatus,
    pub bid_book_changes: BTreeMap<Price, InferredBookChange>,
    pub ask_book_changes: BTreeMap<Price, InferredBookChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapeRowSnapshot {
    pub time: UnixMs,
    pub price: Price,
    pub qty: Qty,
    pub side: AggressorSide,
    pub source: InstrumentId,
}

/// Most rows a [`TapeSnapshot`] holds.
pub const TAPE_SNAPSHOT_ROWS: usize = 512;

/// Immutable time-and-sales tape snapshot exposed to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapeSnapshot {
    pub sources: Vec<InstrumentId>,
    /// The newest trades, oldest first, up to [`TAPE_SNAPSHOT_ROWS`]. The
    /// totals below cover the whole retained tape.
    pub rows: Vec<TapeRowSnapshot>,
    pub native_buy_qty: Qty,
    pub native_sell_qty: Qty,
    pub inferred_buy_qty: Qty,
    pub inferred_sell_qty: Qty,
    pub unknown_qty: Qty,
    pub native_buy_count: u64,
    pub native_sell_count: u64,
    pub inferred_buy_count: u64,
    pub inferred_sell_count: u64,
    pub unknown_count: u64,
    pub analytics_paused: bool,
}

/// Immutable candlestick/footprint chart snapshot exposed to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartSnapshot {
    pub base_instrument: InstrumentId,
    pub series_instruments: Vec<InstrumentId>,
    pub bar_count: usize,
    pub raw_trade_count: usize,
    pub latest_price: Option<Price>,
    pub latest_time: Option<UnixMs>,
    pub price_range: Option<(Price, Price)>,
    pub native_buy_qty: Qty,
    pub native_sell_qty: Qty,
    pub inferred_buy_qty: Qty,
    pub inferred_sell_qty: Qty,
    pub unknown_qty: Qty,
    pub indicator_evaluations: u64,
    pub analytics_paused: bool,
}

/// Immutable heatmap snapshot exposed to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeatmapSnapshot {
    pub instrument: InstrumentId,
    pub base_price: Option<Price>,
    pub latest_depth_time: Option<UnixMs>,
    pub trade_bucket_count: usize,
    pub depth_level_count: usize,
    pub analytics_paused: bool,
}

/// Immutable point-in-time snapshot of a pane's state for UI rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneUiSnapshot {
    pub pane_id: uuid::Uuid,
    pub content_kind: ContentKind,
    pub link_group: Option<LinkGroup>,
    pub selected_instrument: Option<InstrumentId>,
    pub subscription_generation: u64,
    pub last_exchange_time: Option<UnixMs>,
    pub last_arrival_time: Option<UnixMs>,
    pub last_source_sequence: Option<u64>,
    pub units: Option<TickLotUnits>,
    pub session: Option<SessionTag>,
    pub coverage: Option<UpdateCoverage>,
    pub depth_sync: DepthSyncStatus,
    pub analytics_status: AnalyticsStatus,
    pub last_rejection: Option<RejectionInfo>,
    pub rejected_count: u64,
    pub ladder: Option<Arc<LadderSnapshot>>,
    pub tape: Option<Arc<TapeSnapshot>>,
    pub chart: Option<Arc<ChartSnapshot>>,
    pub heatmap: Option<Arc<HeatmapSnapshot>>,
}

impl PaneUiSnapshot {
    pub fn empty(
        pane_id: uuid::Uuid,
        content_kind: ContentKind,
        link_group: Option<LinkGroup>,
    ) -> Self {
        Self {
            pane_id,
            content_kind,
            link_group,
            selected_instrument: None,
            subscription_generation: 0,
            last_exchange_time: None,
            last_arrival_time: None,
            last_source_sequence: None,
            units: None,
            session: None,
            coverage: None,
            depth_sync: DepthSyncStatus::Uninit,
            analytics_status: AnalyticsStatus::Active,
            last_rejection: None,
            rejected_count: 0,
            ladder: None,
            tape: None,
            chart: None,
            heatmap: None,
        }
    }
}

/// Immutable point-in-time snapshot of the entire dashboard for UI rendering.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DashboardUiSnapshot {
    pub link_group_instruments: BTreeMap<LinkGroup, InstrumentId>,
    pub active_generation: u64,
    pub panes: BTreeMap<uuid::Uuid, Arc<PaneUiSnapshot>>,
}
