//! Offline deterministic paper-trading engine driven by a single append-only
//! event ledger.
//!
//! Every user-visible surface—simulated order tickets, chart markers, working
//! orders, positions, fee entries, realized/unrealized P&L, and JSON/CSV/JSONL
//! exports—is derived exclusively from [`PaperLedger`] events (plus current
//! simulated mark quotes for mark-to-market unrealized P&L) and reconciles to
//! the exact cent.
//!
//! Paper mode is persistently labelled (`"PAPER"`) across all types and exports,
//! and cannot instantiate or attach any live broker or network transport.

pub use crate::journal::EpisodeExcursion;
use crate::journal::JournalAnnotations;
use crate::replay::{
    CanonicalHasher, NormalizedEventPayload, ReplayCompleteness, ReplayError, ReplayKline,
    ReplayPlayer, ReplayPlayerSnapshot, ReplayTick,
};
pub use crate::risk::{
    ExitCosts, RiskLimits, RiskLock, RiskLockReason, RiskState, TradingHours, loss_at_stop_cents,
    risk_based_qty,
};
use exchange::{
    InstrumentId, Kline, Trade, UnixMs, UpdateCoverage,
    unit::{Price, PriceStep, Qty},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Display, Formatter, Write as _};

/// Current paper ledger and export schema version.
pub const PAPER_SCHEMA_VERSION: u32 = 1;

/// Current persisted versioned-journal + client-order-state schema version.
pub const PAPER_JOURNAL_SCHEMA_VERSION: u32 = 1;

/// Persistent short badge required across all paper surfaces and exports.
pub const PAPER_MODE_BADGE: &str = "PAPER";

/// Persistent human-readable mode banner for paper trading.
pub const PAPER_MODE_LABEL: &str = "PAPER TRADING (SIMULATED)";

const CENT_DIVISOR_NO_CS: i128 = 100_000_000_000_000_000; // 10^11 (Price) * 10^8 (Qty) / 10^2 (cents)
const CONTRACT_SCALE: i128 = 100_000_000; // 10^8
/// OCO group prefix of engine-made bracket children; refused on user orders.
const FUNDING_RATE_SCALE: i128 = 10_000_000_000; // rates are in 1e-10 units
const BRACKET_GROUP_PREFIX: &str = "bracket-";
const CENT_DIVISOR_WITH_CS: i128 = 10_000_000_000_000_000_000_000_000; // 10^17 * 10^8

/// Fixed-point sub-cent scale: `10^8` units per `1.0` quote unit (`10^6` micro-cents per cent).
pub const SUB_CENT_SCALE: i128 = 100_000_000;
/// Number of sub-cent (`1e-8` quote) units in one cent (`1e-2` quote).
pub const SUB_CENT_PER_CENT: i128 = 1_000_000;
const SUB_CENT_DIVISOR_NO_CS: i128 = 100_000_000_000; // 10^11 (Price) * 10^8 (Qty) / 10^8 (1e-8 quote)
const SUB_CENT_DIVISOR_WITH_CS: i128 = 10_000_000_000_000_000_000; // 10^17 * 10^8 / 10^6

/// Typed failures for paper configuration, execution, ledger integrity, and
/// cent-exact reconciliation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PaperError {
    #[error("live transport is forbidden in paper mode: {0}")]
    LiveTransportForbidden(String),
    #[error("invalid or missing persistent paper label: {0}")]
    InvalidPaperLabel(String),
    #[error("invalid paper configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid paper order: {0}")]
    InvalidOrder(String),
    #[error("paper order {0} not found")]
    OrderNotFound(u64),
    #[error("paper order {0} is not working")]
    OrderNotWorking(u64),
    #[error("no simulated market quote available for {0}")]
    NoMarketQuote(InstrumentId),
    #[error("no open paper position for {0}")]
    NoOpenPosition(InstrumentId),
    #[error("paper clock regression: current {current}, requested {requested}")]
    ClockRegression { current: UnixMs, requested: UnixMs },
    #[error("paper ledger integrity failure: {0}")]
    LedgerIntegrity(String),
    #[error("paper reconciliation mismatch on {field}: expected {expected}, actual {actual}")]
    ReconciliationMismatch {
        field: String,
        expected: i128,
        actual: i128,
    },
    #[error("replay integration error: {0}")]
    Replay(String),
    #[error("paper serialization error: {0}")]
    Serialization(String),
    #[error(
        "ambiguous bar execution on {instrument} under {tie_break:?}: simultaneous exits refused"
    )]
    AmbiguousBar {
        instrument: InstrumentId,
        tie_break: PaperBarTieBreak,
    },
}

impl From<ReplayError> for PaperError {
    fn from(err: ReplayError) -> Self {
        Self::Replay(err.to_string())
    }
}

/// Validated persistent `"PAPER"` mode label carried on all paper state and
/// derived views.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PaperLabel(String);

impl PaperLabel {
    pub fn simulated() -> Self {
        Self(PAPER_MODE_BADGE.to_owned())
    }

    pub fn banner() -> Self {
        Self(PAPER_MODE_LABEL.to_owned())
    }

    pub fn new(label: impl Into<String>) -> Result<Self, PaperError> {
        let s = label.into();
        validate_paper_label_str(&s)?;
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn validate(&self) -> Result<(), PaperError> {
        validate_paper_label_str(&self.0)
    }
}

impl Default for PaperLabel {
    fn default() -> Self {
        Self::simulated()
    }
}

impl Display for PaperLabel {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for PaperLabel {
    type Error = PaperError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<PaperLabel> for String {
    fn from(value: PaperLabel) -> Self {
        value.0
    }
}

fn validate_paper_label_str(label: &str) -> Result<(), PaperError> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return Err(PaperError::InvalidPaperLabel(
            "paper label cannot be empty".to_owned(),
        ));
    }
    let upper = trimmed.to_ascii_uppercase();
    if !upper.contains(PAPER_MODE_BADGE) {
        return Err(PaperError::InvalidPaperLabel(format!(
            "paper label {trimmed:?} must contain {PAPER_MODE_BADGE:?}"
        )));
    }
    for forbidden in ["LIVE", "PRODUCTION", "REAL_MONEY", "BROKER"] {
        if upper.contains(forbidden) {
            return Err(PaperError::InvalidPaperLabel(format!(
                "paper label {trimmed:?} cannot contain live marker {forbidden:?}"
            )));
        }
    }
    Ok(())
}

/// Sealed execution transport for paper trading: only simulated ledger
/// execution exists, making live broker instantiation structurally impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PaperTransportMode {
    #[default]
    SimulatedLedgerOnly,
}

impl PaperTransportMode {
    pub const fn is_live(&self) -> bool {
        false
    }

    pub const fn can_instantiate_live_transport(&self) -> bool {
        false
    }

    pub const fn label(&self) -> &'static str {
        "PAPER_SIMULATED_LEDGER_ONLY"
    }

    pub fn try_from_mode_str(mode: &str) -> Result<Self, PaperError> {
        let normalized = mode.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "paper" | "simulated" | "paper_simulated" | "paper_simulated_ledger_only" => {
                Ok(Self::SimulatedLedgerOnly)
            }
            _ => Err(PaperError::LiveTransportForbidden(format!(
                "refusing non-paper execution transport {mode:?}"
            ))),
        }
    }

    pub fn try_request(request: RequestedExecutionTransport) -> Result<Self, PaperError> {
        match request {
            RequestedExecutionTransport::SimulatedPaper => Ok(Self::SimulatedLedgerOnly),
            RequestedExecutionTransport::LiveBroker => Err(PaperError::LiveTransportForbidden(
                "paper trading cannot instantiate a live broker client or network transport"
                    .to_owned(),
            )),
        }
    }
}

impl Display for PaperTransportMode {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Execution transport request passed to the paper transport guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RequestedExecutionTransport {
    SimulatedPaper,
    LiveBroker,
}

/// Explicit tie-break rule applied when a single candle/bar triggers
/// simultaneous competing exits (such as a stop-loss and take-profit).
/// Never resolves simultaneous exits silently in an optimistic direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PaperBarTieBreak {
    /// Conservative/pessimistic default: evaluate the stop / worse exit first
    /// and increment `ambiguous_bar_count`.
    #[default]
    StopFirstPessimistic,
    /// Conservative explicit halt: cancel competing simultaneous exits on the
    /// ambiguous bar without filling either, and increment `ambiguous_bar_count`.
    CancelAmbiguousExits,
    /// Strict failure mode: reject processing the bar with
    /// [`PaperError::AmbiguousBar`] rather than resolving simultaneous exits.
    RejectBarOnAmbiguity,
}

/// Paper account, fee, and execution-realism configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperConfig {
    pub account_id: String,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub initial_cash_cents: i64,
    pub maker_fee_bps: u32,
    pub taker_fee_bps: u32,
    pub slippage_bps: u32,
    #[serde(default)]
    pub spread_bps: u32,
    #[serde(default)]
    pub order_latency_ms: u64,
    #[serde(default)]
    pub max_bar_participation_bps: Option<u32>,
    #[serde(default)]
    pub max_fill_qty_per_quote: Option<Qty>,
    #[serde(default)]
    pub max_order_notional_cents: Option<i64>,
    #[serde(default)]
    pub max_position_abs_qty: Option<Qty>,
    #[serde(default)]
    pub enforce_cash_balance: bool,
    #[serde(default = "default_allow_short")]
    pub allow_short: bool,
    #[serde(default)]
    pub ambiguous_bar_tie_break: PaperBarTieBreak,
    /// Account risk limits; absent from serialized form when every limit is off.
    #[serde(default, skip_serializing_if = "RiskLimits::is_unset")]
    pub risk: RiskLimits,
}

const fn default_allow_short() -> bool {
    true
}

impl PaperConfig {
    pub fn new(initial_cash_cents: i64, fee_bps: u32) -> Result<Self, PaperError> {
        let cfg = Self {
            account_id: "paper-default".to_owned(),
            paper_label: PaperLabel::simulated(),
            transport: PaperTransportMode::SimulatedLedgerOnly,
            initial_cash_cents,
            maker_fee_bps: fee_bps,
            taker_fee_bps: fee_bps,
            slippage_bps: 0,
            spread_bps: 0,
            order_latency_ms: 0,
            max_bar_participation_bps: None,
            max_fill_qty_per_quote: None,
            max_order_notional_cents: None,
            max_position_abs_qty: None,
            enforce_cash_balance: false,
            allow_short: true,
            ambiguous_bar_tie_break: PaperBarTieBreak::StopFirstPessimistic,
            risk: RiskLimits::default(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn with_account_id(mut self, account_id: impl Into<String>) -> Result<Self, PaperError> {
        self.account_id = account_id.into();
        self.validate()?;
        Ok(self)
    }

    pub fn with_fees(mut self, maker_fee_bps: u32, taker_fee_bps: u32) -> Result<Self, PaperError> {
        self.maker_fee_bps = maker_fee_bps;
        self.taker_fee_bps = taker_fee_bps;
        self.validate()?;
        Ok(self)
    }

    pub fn with_slippage_bps(mut self, slippage_bps: u32) -> Result<Self, PaperError> {
        self.slippage_bps = slippage_bps;
        self.validate()?;
        Ok(self)
    }

    pub fn with_spread_bps(mut self, spread_bps: u32) -> Result<Self, PaperError> {
        self.spread_bps = spread_bps;
        self.validate()?;
        Ok(self)
    }

    pub fn with_latency_ms(mut self, order_latency_ms: u64) -> Self {
        self.order_latency_ms = order_latency_ms;
        self
    }

    pub fn with_max_bar_participation_bps(mut self, bps: Option<u32>) -> Result<Self, PaperError> {
        self.max_bar_participation_bps = bps;
        self.validate()?;
        Ok(self)
    }

    pub fn with_max_fill_qty_per_quote(mut self, qty: Option<Qty>) -> Result<Self, PaperError> {
        self.max_fill_qty_per_quote = qty;
        self.validate()?;
        Ok(self)
    }

    pub fn with_max_order_notional_cents(mut self, cents: Option<i64>) -> Result<Self, PaperError> {
        self.max_order_notional_cents = cents;
        self.validate()?;
        Ok(self)
    }

    pub fn with_max_position_abs_qty(mut self, qty: Option<Qty>) -> Result<Self, PaperError> {
        self.max_position_abs_qty = qty;
        self.validate()?;
        Ok(self)
    }

    pub fn with_enforce_cash_balance(mut self, enforce: bool) -> Self {
        self.enforce_cash_balance = enforce;
        self
    }

    pub fn with_allow_short(mut self, allow: bool) -> Self {
        self.allow_short = allow;
        self
    }

    pub fn with_risk_limits(mut self, limits: RiskLimits) -> Result<Self, PaperError> {
        self.risk = limits;
        self.validate()?;
        Ok(self)
    }

    pub fn with_ambiguous_bar_tie_break(
        mut self,
        tie_break: PaperBarTieBreak,
    ) -> Result<Self, PaperError> {
        self.ambiguous_bar_tie_break = tie_break;
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), PaperError> {
        if self.account_id.trim().is_empty() {
            return Err(PaperError::InvalidConfig(
                "account_id cannot be empty".to_owned(),
            ));
        }
        self.paper_label.validate()?;
        if self.initial_cash_cents < 0 {
            return Err(PaperError::InvalidConfig(
                "initial_cash_cents cannot be negative".to_owned(),
            ));
        }
        if self.maker_fee_bps > 10_000 || self.taker_fee_bps > 10_000 {
            return Err(PaperError::InvalidConfig(
                "fee_bps cannot exceed 10_000 bps (100%)".to_owned(),
            ));
        }
        if self.slippage_bps > 10_000 {
            return Err(PaperError::InvalidConfig(
                "slippage_bps cannot exceed 10_000 bps (100%)".to_owned(),
            ));
        }
        if self.spread_bps > 10_000 {
            return Err(PaperError::InvalidConfig(
                "spread_bps cannot exceed 10_000 bps (100%)".to_owned(),
            ));
        }
        if let Some(bps) = self.max_bar_participation_bps
            && (bps == 0 || bps > 10_000)
        {
            return Err(PaperError::InvalidConfig(
                "max_bar_participation_bps must be in 1..=10_000".to_owned(),
            ));
        }
        if let Some(qty) = self.max_fill_qty_per_quote
            && qty.units <= 0
        {
            return Err(PaperError::InvalidConfig(
                "max_fill_qty_per_quote must be positive".to_owned(),
            ));
        }
        if let Some(cents) = self.max_order_notional_cents
            && cents <= 0
        {
            return Err(PaperError::InvalidConfig(
                "max_order_notional_cents must be positive".to_owned(),
            ));
        }
        if let Some(qty) = self.max_position_abs_qty
            && qty.units <= 0
        {
            return Err(PaperError::InvalidConfig(
                "max_position_abs_qty must be positive".to_owned(),
            ));
        }
        self.risk.validate().map_err(PaperError::InvalidConfig)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperOrderSide {
    Buy,
    Sell,
}

impl PaperOrderSide {
    pub const fn signed_multiplier(self) -> i64 {
        match self {
            Self::Buy => 1,
            Self::Sell => -1,
        }
    }

    pub const fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
        }
    }
}

impl Display for PaperOrderSide {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperOrderType {
    Market,
    Limit { limit_price: Price },
    StopMarket { stop_price: Price },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PaperTimeInForce {
    #[default]
    GoodTilCancelled,
    ImmediateOrCancel,
    FillOrKill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperLiquidityRole {
    Maker,
    Taker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperPositionEffect {
    Open,
    Increase,
    Reduce,
    Close,
    Flip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperOrderRequest {
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub order_type: PaperOrderType,
    pub qty: Qty,
    pub time_in_force: PaperTimeInForce,
    pub reduce_only: bool,
    pub client_tag: Option<String>,
    #[serde(default)]
    pub post_only: bool,
    #[serde(default)]
    pub oco_group: Option<String>,
}

impl PaperOrderRequest {
    pub fn market(instrument: InstrumentId, side: PaperOrderSide, qty: Qty) -> Self {
        Self {
            instrument,
            side,
            order_type: PaperOrderType::Market,
            qty,
            time_in_force: PaperTimeInForce::ImmediateOrCancel,
            reduce_only: false,
            client_tag: None,
            post_only: false,
            oco_group: None,
        }
    }

    pub fn limit(
        instrument: InstrumentId,
        side: PaperOrderSide,
        qty: Qty,
        limit_price: Price,
    ) -> Self {
        Self {
            instrument,
            side,
            order_type: PaperOrderType::Limit { limit_price },
            qty,
            time_in_force: PaperTimeInForce::GoodTilCancelled,
            reduce_only: false,
            client_tag: None,
            post_only: false,
            oco_group: None,
        }
    }

    pub fn stop_market(
        instrument: InstrumentId,
        side: PaperOrderSide,
        qty: Qty,
        stop_price: Price,
    ) -> Self {
        Self {
            instrument,
            side,
            order_type: PaperOrderType::StopMarket { stop_price },
            qty,
            time_in_force: PaperTimeInForce::GoodTilCancelled,
            reduce_only: false,
            client_tag: None,
            post_only: false,
            oco_group: None,
        }
    }

    pub fn with_reduce_only(mut self, reduce_only: bool) -> Self {
        self.reduce_only = reduce_only;
        self
    }

    pub fn with_time_in_force(mut self, tif: PaperTimeInForce) -> Self {
        self.time_in_force = tif;
        self
    }

    pub fn with_client_tag(mut self, tag: impl Into<String>) -> Self {
        self.client_tag = Some(tag.into());
        self
    }

    pub fn with_post_only(mut self, post_only: bool) -> Self {
        self.post_only = post_only;
        self
    }

    pub fn with_oco_group(mut self, group: impl Into<String>) -> Self {
        self.oco_group = Some(group.into());
        self
    }
}

/// Parameters for a cancel-and-replace request on an existing working paper order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperOrderReplace {
    pub new_qty: Option<Qty>,
    pub new_price: Option<Price>,
    pub new_time_in_force: Option<PaperTimeInForce>,
    pub new_post_only: Option<bool>,
    pub new_client_tag: Option<Option<String>>,
    pub reason: String,
}

impl PaperOrderReplace {
    pub fn price(new_price: Price) -> Self {
        Self {
            new_qty: None,
            new_price: Some(new_price),
            new_time_in_force: None,
            new_post_only: None,
            new_client_tag: None,
            reason: "cancel and replace".to_owned(),
        }
    }

    pub fn qty(new_qty: Qty) -> Self {
        Self {
            new_qty: Some(new_qty),
            new_price: None,
            new_time_in_force: None,
            new_post_only: None,
            new_client_tag: None,
            reason: "cancel and replace".to_owned(),
        }
    }

    pub fn price_and_qty(new_price: Price, new_qty: Qty) -> Self {
        Self {
            new_qty: Some(new_qty),
            new_price: Some(new_price),
            new_time_in_force: None,
            new_post_only: None,
            new_client_tag: None,
            reason: "cancel and replace".to_owned(),
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = reason.into();
        self
    }

    pub fn with_time_in_force(mut self, tif: PaperTimeInForce) -> Self {
        self.new_time_in_force = Some(tif);
        self
    }

    pub fn with_post_only(mut self, post_only: bool) -> Self {
        self.new_post_only = Some(post_only);
        self
    }

    pub fn with_client_tag(mut self, tag: Option<String>) -> Self {
        self.new_client_tag = Some(tag);
        self
    }
}

/// Simulated market quote driving order fills and mark-to-market unrealized P&L.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperMarketQuote {
    pub instrument: InstrumentId,
    pub as_of: UnixMs,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub last: Option<Price>,
    pub mark: Price,
    pub bar_high: Option<Price>,
    pub bar_low: Option<Price>,
    pub price_step: Option<PriceStep>,
    #[serde(default)]
    pub available_bid_qty: Option<Qty>,
    #[serde(default)]
    pub available_ask_qty: Option<Qty>,
    #[serde(default)]
    pub bar_volume: Option<Qty>,
}

impl PaperMarketQuote {
    pub fn mid_or_mark(instrument: InstrumentId, as_of: UnixMs, bid: Price, ask: Price) -> Self {
        let mark = Price::from_units(bid.units.saturating_add(ask.units) / 2);
        Self {
            instrument,
            as_of,
            bid: Some(bid),
            ask: Some(ask),
            last: Some(mark),
            mark,
            bar_high: None,
            bar_low: None,
            price_step: None,
            available_bid_qty: None,
            available_ask_qty: None,
            bar_volume: None,
        }
    }

    pub fn last_only(instrument: InstrumentId, as_of: UnixMs, price: Price) -> Self {
        Self {
            instrument,
            as_of,
            bid: None,
            ask: None,
            last: Some(price),
            mark: price,
            bar_high: None,
            bar_low: None,
            price_step: None,
            available_bid_qty: None,
            available_ask_qty: None,
            bar_volume: None,
        }
    }

    pub fn from_bar(instrument: InstrumentId, bar: Kline, as_of: UnixMs) -> Self {
        Self {
            instrument,
            as_of,
            bid: None,
            ask: None,
            last: Some(bar.close),
            mark: bar.close,
            bar_high: Some(bar.high),
            bar_low: Some(bar.low),
            price_step: None,
            available_bid_qty: None,
            available_ask_qty: None,
            bar_volume: Some(bar.volume.total()),
        }
    }

    pub fn from_trade(instrument: InstrumentId, trade: Trade, as_of: UnixMs) -> Self {
        Self {
            instrument,
            as_of,
            bid: None,
            ask: None,
            last: Some(trade.price),
            mark: trade.price,
            bar_high: None,
            bar_low: None,
            price_step: None,
            available_bid_qty: None,
            available_ask_qty: None,
            bar_volume: None,
        }
    }

    pub fn with_available_liquidity(mut self, bid_qty: Option<Qty>, ask_qty: Option<Qty>) -> Self {
        self.available_bid_qty = bid_qty;
        self.available_ask_qty = ask_qty;
        self
    }

    pub fn with_bar_volume(mut self, volume: Qty) -> Self {
        self.bar_volume = Some(volume);
        self
    }

    pub fn with_price_step(mut self, step: PriceStep) -> Self {
        self.price_step = Some(step);
        self
    }
}

/// Canonical event payload stored in the single append-only [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaperLedgerEventKind {
    AccountInitialized {
        initial_cash_cents: i64,
        maker_fee_bps: u32,
        taker_fee_bps: u32,
        slippage_bps: u32,
        #[serde(default)]
        spread_bps: u32,
        #[serde(default)]
        order_latency_ms: u64,
        #[serde(default)]
        ambiguous_bar_tie_break: PaperBarTieBreak,
    },
    OrderSubmitted {
        order_id: u64,
        instrument: InstrumentId,
        side: PaperOrderSide,
        order_type: PaperOrderType,
        qty: Qty,
        time_in_force: PaperTimeInForce,
        reduce_only: bool,
        submitted_price: Option<Price>,
        client_tag: Option<String>,
        #[serde(default)]
        effective_at: Option<UnixMs>,
        #[serde(default)]
        post_only: bool,
        #[serde(default)]
        oco_group: Option<String>,
        #[serde(default)]
        replaces_order_id: Option<u64>,
    },
    OrderFilled {
        order_id: u64,
        fill_id: u64,
        instrument: InstrumentId,
        side: PaperOrderSide,
        liquidity: PaperLiquidityRole,
        fill_qty: Qty,
        fill_price: Price,
        notional_cents: i64,
        fee_bps: u32,
        fee_cents: i64,
        gross_realized_pnl_cents: i64,
        position_effect: PaperPositionEffect,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_key: Option<String>,
    },
    OrderCancelled {
        order_id: u64,
        instrument: InstrumentId,
        cancelled_qty: Qty,
        reason: String,
    },
    OrderRejected {
        order_id: u64,
        instrument: InstrumentId,
        reason: String,
    },
    AmbiguousBarEvaluated {
        instrument: InstrumentId,
        bar_high: Price,
        bar_low: Price,
        tie_break: PaperBarTieBreak,
        competing_order_ids: Vec<u64>,
        resolved_order_id: Option<u64>,
    },
    /// Protective prices attached to an entry order. Every fill of the parent
    /// that opens or adds to a position gets its own reduce-only children.
    BracketAttached {
        parent_order_id: u64,
        stop_price: Option<Price>,
        target_price: Option<Price>,
    },
    /// A perpetual's funding settlement on the quantity held just before
    /// `settled_at`. It is recorded once the venue publishes the rate, so the
    /// entry's own timestamp is later.
    FundingApplied {
        instrument: InstrumentId,
        settled_at: UnixMs,
        /// Fraction per interval in 1e-10 units; longs pay when positive.
        rate_e10: i64,
        signed_qty_units: i64,
        mark_price: Price,
        notional_cents: i64,
        /// Paid by the account when positive, received when negative.
        funding_cents: i64,
    },
}

/// A published funding settlement to charge to the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingCharge {
    pub settled_at: UnixMs,
    pub rate_e10: i64,
    pub mark_price: Price,
}

/// Where a resting limit order stands in the queue at its price.
#[derive(Debug, Clone, Copy)]
struct QueueSpot {
    ahead_units: i64,
    /// Exchange time of the book the estimate last saw. Earlier trades are
    /// already reflected in it.
    book_time: UnixMs,
}

const fn is_zero(value: &i64) -> bool {
    *value == 0
}

/// One immutable entry in [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperLedgerEntry {
    pub index: u64,
    pub timestamp: UnixMs,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub kind: PaperLedgerEventKind,
    pub entry_checksum: u64,
}

/// Single-source append-only event ledger for all simulated paper trading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperLedger {
    pub schema_version: u32,
    pub account_id: String,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub entries: Vec<PaperLedgerEntry>,
    pub ledger_checksum: u64,
}

impl PaperLedger {
    fn new(config: &PaperConfig, started_at: UnixMs) -> Self {
        let seed = compute_paper_ledger_seed(
            PAPER_SCHEMA_VERSION,
            &config.account_id,
            &config.paper_label,
            config.transport,
        );
        let mut ledger = Self {
            schema_version: PAPER_SCHEMA_VERSION,
            account_id: config.account_id.clone(),
            paper_label: config.paper_label.clone(),
            transport: config.transport,
            entries: Vec::new(),
            ledger_checksum: seed,
        };
        ledger.push(
            started_at,
            PaperLedgerEventKind::AccountInitialized {
                initial_cash_cents: config.initial_cash_cents,
                maker_fee_bps: config.maker_fee_bps,
                taker_fee_bps: config.taker_fee_bps,
                slippage_bps: config.slippage_bps,
                spread_bps: config.spread_bps,
                order_latency_ms: config.order_latency_ms,
                ambiguous_bar_tie_break: config.ambiguous_bar_tie_break,
            },
        );
        ledger
    }

    fn push(&mut self, timestamp: UnixMs, kind: PaperLedgerEventKind) -> PaperLedgerEntry {
        let index = self.entries.len() as u64;
        let entry_checksum = compute_paper_entry_checksum(
            self.ledger_checksum,
            index,
            timestamp,
            &self.paper_label,
            self.transport,
            &kind,
        );
        self.ledger_checksum = entry_checksum;
        let entry = PaperLedgerEntry {
            index,
            timestamp,
            paper_label: self.paper_label.clone(),
            transport: self.transport,
            kind,
            entry_checksum,
        };
        self.entries.push(entry.clone());
        entry
    }

    pub fn verify_integrity(&self) -> Result<(), PaperError> {
        if self.schema_version != PAPER_SCHEMA_VERSION {
            return Err(PaperError::LedgerIntegrity(format!(
                "unsupported schema_version {} (expected {PAPER_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if self.account_id.trim().is_empty() {
            return Err(PaperError::LedgerIntegrity(
                "account_id cannot be empty".to_owned(),
            ));
        }
        self.paper_label.validate()?;
        if self.entries.is_empty() {
            return Err(PaperError::LedgerIntegrity(
                "ledger must contain AccountInitialized entry".to_owned(),
            ));
        }
        if !matches!(
            self.entries[0].kind,
            PaperLedgerEventKind::AccountInitialized { .. }
        ) {
            return Err(PaperError::LedgerIntegrity(
                "first ledger entry must be AccountInitialized".to_owned(),
            ));
        }

        let mut running_checksum = compute_paper_ledger_seed(
            self.schema_version,
            &self.account_id,
            &self.paper_label,
            self.transport,
        );
        let mut prev_ts = UnixMs::ZERO;

        for (pos, entry) in self.entries.iter().enumerate() {
            if entry.index != pos as u64 {
                return Err(PaperError::LedgerIntegrity(format!(
                    "expected entry index {pos}, found {}",
                    entry.index
                )));
            }
            if pos > 0 && entry.timestamp < prev_ts {
                return Err(PaperError::LedgerIntegrity(format!(
                    "timestamp regression at entry {pos}: {} < {prev_ts}",
                    entry.timestamp
                )));
            }
            prev_ts = entry.timestamp;
            entry.paper_label.validate()?;
            if entry.paper_label != self.paper_label {
                return Err(PaperError::LedgerIntegrity(format!(
                    "entry {pos} paper_label {:?} does not match ledger {:?}",
                    entry.paper_label, self.paper_label
                )));
            }
            if entry.transport != self.transport {
                return Err(PaperError::LedgerIntegrity(format!(
                    "entry {pos} transport {:?} does not match ledger {:?}",
                    entry.transport, self.transport
                )));
            }

            let expected = compute_paper_entry_checksum(
                running_checksum,
                entry.index,
                entry.timestamp,
                &entry.paper_label,
                entry.transport,
                &entry.kind,
            );
            if entry.entry_checksum != expected {
                return Err(PaperError::LedgerIntegrity(format!(
                    "checksum mismatch at entry {pos}: expected {expected:#018x}, found {:#018x}",
                    entry.entry_checksum
                )));
            }
            running_checksum = expected;
        }

        if self.ledger_checksum != running_checksum {
            return Err(PaperError::LedgerIntegrity(format!(
                "ledger_checksum mismatch: expected {running_checksum:#018x}, found {:#018x}",
                self.ledger_checksum
            )));
        }
        Ok(())
    }

    pub fn from_json_verified(json: &str) -> Result<Self, PaperError> {
        let ledger: Self =
            serde_json::from_str(json).map_err(|e| PaperError::Serialization(e.to_string()))?;
        fold_ledger(&ledger, &BTreeMap::new())?;
        Ok(ledger)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperTicketStatus {
    Working,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
}

/// Simulated order ticket view derived solely from [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperTicket {
    pub order_id: u64,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub order_type: PaperOrderType,
    pub status: PaperTicketStatus,
    pub submitted_qty: Qty,
    pub filled_qty: Qty,
    pub remaining_qty: Qty,
    pub submitted_price: Option<Price>,
    pub avg_fill_price: Option<Price>,
    pub notional_cents: i64,
    pub fee_cents: i64,
    pub gross_realized_pnl_cents: i64,
    pub net_realized_pnl_cents: i64,
    pub submitted_at: UnixMs,
    pub effective_at: UnixMs,
    pub last_event_at: UnixMs,
    pub post_only: bool,
    pub oco_group: Option<String>,
    pub replaces_order_id: Option<u64>,
    pub replaced_by_order_id: Option<u64>,
    pub rejection_reason: Option<String>,
    pub cancel_reason: Option<String>,
    pub client_tag: Option<String>,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub source_ledger_events: Vec<u64>,
}

/// Working order view derived solely from [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperWorkingOrder {
    pub order_id: u64,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub order_type: PaperOrderType,
    pub time_in_force: PaperTimeInForce,
    pub submitted_qty: Qty,
    pub filled_qty: Qty,
    pub remaining_qty: Qty,
    pub trigger_or_limit_price: Option<Price>,
    pub reduce_only: bool,
    pub post_only: bool,
    pub oco_group: Option<String>,
    pub submitted_at: UnixMs,
    pub effective_at: UnixMs,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub source_ledger_events: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperMarkerKind {
    OrderSubmitted,
    OrderCancelled,
    OrderRejected,
    FillEntry,
    FillIncrease,
    FillReduce,
    FillClose,
    FillFlip,
}

/// Chart annotation marker derived solely from [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperChartMarker {
    pub marker_id: u64,
    pub ledger_event_index: u64,
    pub order_id: u64,
    pub fill_id: Option<u64>,
    pub instrument: InstrumentId,
    pub time: UnixMs,
    pub price: Price,
    pub side: PaperOrderSide,
    pub qty: Qty,
    pub fee_cents: i64,
    pub gross_realized_pnl_cents: i64,
    pub net_realized_pnl_cents: i64,
    pub kind: PaperMarkerKind,
    pub paper_label: PaperLabel,
    pub label_text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PaperPositionSide {
    Flat,
    Long,
    Short,
}

/// Position view derived solely from [`PaperLedger`] fills (+ optional mark quote
/// for unrealized P&L).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperPosition {
    pub instrument: InstrumentId,
    pub side: PaperPositionSide,
    pub signed_qty_units: i64,
    pub abs_qty: Qty,
    pub avg_entry_price: Option<Price>,
    pub open_cost_cents: i64,
    pub mark_price: Option<Price>,
    pub mark_value_cents: i64,
    pub gross_realized_pnl_cents: i64,
    pub fees_paid_cents: i64,
    /// Net funding paid; negative when more was received.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub funding_paid_cents: i64,
    /// Gross realized P&L less fees and funding.
    pub net_realized_pnl_cents: i64,
    pub unrealized_pnl_cents: i64,
    pub total_pnl_cents: i64,
    pub fill_count: u64,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub source_ledger_events: Vec<u64>,
}

/// The open episode of one instrument's position: when it opened, its average
/// entry, and the highest and lowest prices seen since it opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenPositionRange {
    pub opened_at: UnixMs,
    pub avg_entry: Price,
    pub high: Price,
    pub low: Price,
}

/// Fee entry derived solely from [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperFeeEntry {
    pub ledger_event_index: u64,
    pub timestamp: UnixMs,
    pub order_id: u64,
    pub fill_id: u64,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub liquidity: PaperLiquidityRole,
    pub notional_cents: i64,
    pub fee_bps: u32,
    pub fee_cents: i64,
    pub paper_label: PaperLabel,
}

/// Exact sub-cent (`1e-8` quote unit / micro-cent) fixed-point account totals
/// derived from [`PaperLedger`] + simulated marks without premature cent
/// rounding or truncation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PaperSubCentSummary {
    pub initial_cash_e8: i128,
    pub gross_realized_pnl_e8: i128,
    pub total_fees_e8: i128,
    /// Net funding paid in `1e-8` quote units; negative when more was received.
    pub total_funding_e8: i128,
    /// Gross realized P&L less fees and funding in `1e-8` quote units.
    pub net_realized_pnl_e8: i128,
    pub unrealized_pnl_e8: i128,
    pub total_net_pnl_e8: i128,
    pub cash_balance_e8: i128,
    pub equity_e8: i128,
}

impl PaperSubCentSummary {
    pub fn from_ledger(
        ledger: &PaperLedger,
        market_marks: &BTreeMap<InstrumentId, PaperMarketQuote>,
    ) -> Result<Self, PaperError> {
        fold_ledger(ledger, market_marks)?
            .summary
            .sub_cent
            .ok_or_else(|| {
                PaperError::LedgerIntegrity("missing sub-cent summary from fold".to_owned())
            })
    }

    pub fn gross_realized_pnl_f64(&self) -> f64 {
        self.gross_realized_pnl_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn total_fees_f64(&self) -> f64 {
        self.total_fees_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn total_funding_f64(&self) -> f64 {
        self.total_funding_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn net_realized_pnl_f64(&self) -> f64 {
        self.net_realized_pnl_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn unrealized_pnl_f64(&self) -> f64 {
        self.unrealized_pnl_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn total_net_pnl_f64(&self) -> f64 {
        self.total_net_pnl_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn cash_balance_f64(&self) -> f64 {
        self.cash_balance_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn equity_f64(&self) -> f64 {
        self.equity_e8 as f64 / SUB_CENT_SCALE as f64
    }
}

/// Paired comparison between the ledger's recorded fills (which may include
/// FIFO passive/maker fills) and a conservative taker-only baseline assuming
/// zero passive fills (worst-case half-spread + slippage sweep and taker fees
/// on every fill). All monetary values use exact `1e-8` quote-unit fixed point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperNoPassiveFillBaseline {
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub maker_fill_count: u64,
    pub taker_fill_count: u64,
    pub passive_fill_share_bps: u32,
    pub assumed_taker_fee_bps: u32,
    pub assumed_spread_bps: u32,
    pub assumed_slippage_bps: u32,
    pub actual_gross_pnl_e8: i128,
    pub actual_fees_e8: i128,
    pub actual_funding_e8: i128,
    pub actual_net_pnl_e8: i128,
    pub baseline_gross_pnl_e8: i128,
    pub baseline_fees_e8: i128,
    pub baseline_funding_e8: i128,
    pub baseline_net_pnl_e8: i128,
    /// `actual_gross_pnl_e8 - baseline_gross_pnl_e8`.
    pub gross_pnl_advantage_e8: i128,
    /// `baseline_fees_e8 - actual_fees_e8`.
    pub fee_savings_e8: i128,
    /// `actual_net_pnl_e8 - baseline_net_pnl_e8`.
    pub net_pnl_advantage_e8: i128,
}

impl PaperNoPassiveFillBaseline {
    pub fn from_ledger(ledger: &PaperLedger, config: &PaperConfig) -> Result<Self, PaperError> {
        Self::from_ledger_with_assumptions(
            ledger,
            config.taker_fee_bps,
            config.spread_bps,
            config.slippage_bps,
        )
    }

    pub fn from_ledger_with_assumptions(
        ledger: &PaperLedger,
        taker_fee_bps: u32,
        spread_bps: u32,
        slippage_bps: u32,
    ) -> Result<Self, PaperError> {
        if taker_fee_bps > 10_000 {
            return Err(PaperError::InvalidConfig(
                "taker_fee_bps cannot exceed 10_000 bps (100%)".to_owned(),
            ));
        }
        if spread_bps > 10_000 {
            return Err(PaperError::InvalidConfig(
                "spread_bps cannot exceed 10_000 bps (100%)".to_owned(),
            ));
        }
        if slippage_bps > 10_000 {
            return Err(PaperError::InvalidConfig(
                "slippage_bps cannot exceed 10_000 bps (100%)".to_owned(),
            ));
        }
        ledger.verify_integrity()?;

        let mut actual_pos: BTreeMap<InstrumentId, (i64, i128)> = BTreeMap::new();
        let mut baseline_pos: BTreeMap<InstrumentId, (i64, i128)> = BTreeMap::new();
        let mut maker_fill_count = 0u64;
        let mut taker_fill_count = 0u64;
        let mut actual_gross_pnl_e8 = 0i128;
        let mut actual_fees_e8 = 0i128;
        let mut actual_funding_e8 = 0i128;
        let mut baseline_gross_pnl_e8 = 0i128;
        let mut baseline_fees_e8 = 0i128;
        let mut baseline_funding_e8 = 0i128;

        for entry in &ledger.entries {
            match &entry.kind {
                PaperLedgerEventKind::OrderFilled {
                    instrument,
                    side,
                    liquidity,
                    fill_qty,
                    fill_price,
                    fee_bps,
                    ..
                } => {
                    let contract_size = instrument.contract_size.map(|cs| cs.as_f64());
                    let actual_notional = notional_e8(*fill_price, *fill_qty, contract_size)?;
                    let actual_fee = fee_e8_from_notional(actual_notional, *fee_bps)?;
                    let (a_qty, a_cost) = actual_pos.entry(*instrument).or_insert((0, 0));
                    let a_tr = apply_fill_to_position_e8(
                        *a_qty,
                        *a_cost,
                        *side,
                        *fill_qty,
                        actual_notional,
                    )?;
                    *a_qty = a_tr.new_signed_qty_units;
                    *a_cost = a_tr.new_open_cost_e8;
                    actual_gross_pnl_e8 = actual_gross_pnl_e8
                        .checked_add(a_tr.gross_realized_pnl_e8)
                        .ok_or_else(|| {
                            PaperError::InvalidOrder("baseline actual gross overflow".to_owned())
                        })?;
                    actual_fees_e8 = actual_fees_e8.checked_add(actual_fee).ok_or_else(|| {
                        PaperError::InvalidOrder("baseline actual fees overflow".to_owned())
                    })?;

                    let baseline_price = match liquidity {
                        PaperLiquidityRole::Maker => {
                            maker_fill_count = maker_fill_count.saturating_add(1);
                            let crossed = apply_half_spread(*fill_price, *side, spread_bps, None);
                            let swept = apply_slippage(crossed, *side, slippage_bps, None);
                            Price::from_units(swept.units.max(1))
                        }
                        PaperLiquidityRole::Taker => {
                            taker_fill_count = taker_fill_count.saturating_add(1);
                            *fill_price
                        }
                    };
                    let base_notional = notional_e8(baseline_price, *fill_qty, contract_size)?;
                    let base_fee = fee_e8_from_notional(base_notional, taker_fee_bps)?;
                    let (b_qty, b_cost) = baseline_pos.entry(*instrument).or_insert((0, 0));
                    let b_tr = apply_fill_to_position_e8(
                        *b_qty,
                        *b_cost,
                        *side,
                        *fill_qty,
                        base_notional,
                    )?;
                    *b_qty = b_tr.new_signed_qty_units;
                    *b_cost = b_tr.new_open_cost_e8;
                    baseline_gross_pnl_e8 = baseline_gross_pnl_e8
                        .checked_add(b_tr.gross_realized_pnl_e8)
                        .ok_or_else(|| {
                            PaperError::InvalidOrder("baseline gross overflow".to_owned())
                        })?;
                    baseline_fees_e8 = baseline_fees_e8.checked_add(base_fee).ok_or_else(|| {
                        PaperError::InvalidOrder("baseline fees overflow".to_owned())
                    })?;
                }
                PaperLedgerEventKind::FundingApplied {
                    instrument,
                    signed_qty_units,
                    mark_price,
                    rate_e10,
                    ..
                } => {
                    let (_, funding) =
                        funding_e8(*instrument, *signed_qty_units, *mark_price, *rate_e10)?;
                    actual_funding_e8 =
                        actual_funding_e8.checked_add(funding).ok_or_else(|| {
                            PaperError::InvalidOrder("baseline funding overflow".to_owned())
                        })?;
                    baseline_funding_e8 =
                        baseline_funding_e8.checked_add(funding).ok_or_else(|| {
                            PaperError::InvalidOrder("baseline funding overflow".to_owned())
                        })?;
                }
                _ => {}
            }
        }

        let total_fills = maker_fill_count.saturating_add(taker_fill_count);
        let passive_fill_share_bps = if total_fills == 0 {
            0
        } else {
            ((u128::from(maker_fill_count) * 10_000) / u128::from(total_fills)) as u32
        };
        let actual_net_pnl_e8 = actual_gross_pnl_e8
            .checked_sub(actual_fees_e8)
            .and_then(|v| v.checked_sub(actual_funding_e8))
            .ok_or_else(|| PaperError::InvalidOrder("baseline actual net overflow".to_owned()))?;
        let baseline_net_pnl_e8 = baseline_gross_pnl_e8
            .checked_sub(baseline_fees_e8)
            .and_then(|v| v.checked_sub(baseline_funding_e8))
            .ok_or_else(|| PaperError::InvalidOrder("baseline net overflow".to_owned()))?;

        Ok(Self {
            paper_label: ledger.paper_label.clone(),
            transport: ledger.transport,
            maker_fill_count,
            taker_fill_count,
            passive_fill_share_bps,
            assumed_taker_fee_bps: taker_fee_bps,
            assumed_spread_bps: spread_bps,
            assumed_slippage_bps: slippage_bps,
            actual_gross_pnl_e8,
            actual_fees_e8,
            actual_funding_e8,
            actual_net_pnl_e8,
            baseline_gross_pnl_e8,
            baseline_fees_e8,
            baseline_funding_e8,
            baseline_net_pnl_e8,
            gross_pnl_advantage_e8: actual_gross_pnl_e8.saturating_sub(baseline_gross_pnl_e8),
            fee_savings_e8: baseline_fees_e8.saturating_sub(actual_fees_e8),
            net_pnl_advantage_e8: actual_net_pnl_e8.saturating_sub(baseline_net_pnl_e8),
        })
    }

    pub fn actual_net_pnl_f64(&self) -> f64 {
        self.actual_net_pnl_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn baseline_net_pnl_f64(&self) -> f64 {
        self.baseline_net_pnl_e8 as f64 / SUB_CENT_SCALE as f64
    }

    pub fn net_pnl_advantage_f64(&self) -> f64 {
        self.net_pnl_advantage_e8 as f64 / SUB_CENT_SCALE as f64
    }
}

/// Account-level summary derived solely from [`PaperLedger`] + simulated marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperAccountSummary {
    pub account_id: String,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub as_of: UnixMs,
    pub initial_cash_cents: i64,
    pub gross_realized_pnl_cents: i64,
    pub total_fees_cents: i64,
    /// Net funding paid; negative when more was received.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub total_funding_cents: i64,
    /// Gross realized P&L less fees and funding.
    pub net_realized_pnl_cents: i64,
    pub unrealized_pnl_cents: i64,
    pub total_net_pnl_cents: i64,
    pub cash_balance_cents: i64,
    pub equity_cents: i64,
    pub open_position_count: usize,
    pub working_order_count: usize,
    pub ticket_count: usize,
    pub fill_count: usize,
    pub ledger_event_count: usize,
    pub ambiguous_bar_tie_break: PaperBarTieBreak,
    pub ambiguous_bar_count: u64,
    /// Exact `1e-8` quote-unit (sub-cent) fixed-point totals without premature
    /// cent truncation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_cent: Option<PaperSubCentSummary>,
}

/// Point-in-time snapshot combining all projections derived from [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperSnapshot {
    pub schema_version: u32,
    pub account_id: String,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub as_of: UnixMs,
    pub ledger_checksum: u64,
    pub snapshot_checksum: u64,
    pub summary: PaperAccountSummary,
    pub tickets: Vec<PaperTicket>,
    pub working_orders: Vec<PaperWorkingOrder>,
    pub chart_markers: Vec<PaperChartMarker>,
    pub positions: Vec<PaperPosition>,
    pub fee_entries: Vec<PaperFeeEntry>,
}

impl PaperSnapshot {
    pub fn reconcile_with_ledger(
        &self,
        ledger: &PaperLedger,
        market_marks: &BTreeMap<InstrumentId, PaperMarketQuote>,
    ) -> Result<PaperReconciliationReport, PaperError> {
        ledger.verify_integrity()?;
        self.paper_label.validate()?;
        self.summary.paper_label.validate()?;

        check_eq_i128(
            "snapshot.schema_version",
            i128::from(PAPER_SCHEMA_VERSION),
            i128::from(self.schema_version),
        )?;
        check_eq_field("snapshot.account_id", &ledger.account_id, &self.account_id)?;
        check_eq_field(
            "snapshot.paper_label",
            &ledger.paper_label,
            &self.paper_label,
        )?;
        check_eq_field("snapshot.transport", &ledger.transport, &self.transport)?;
        check_eq_i128(
            "ledger_checksum",
            i128::from(ledger.ledger_checksum),
            i128::from(self.ledger_checksum),
        )?;

        let expected = fold_ledger(ledger, market_marks)?;

        if let Some(max_mark_ts) = market_marks.values().map(|q| q.as_of).max()
            && self.as_of < max_mark_ts
        {
            return Err(PaperError::ReconciliationMismatch {
                field: "snapshot.as_of".to_owned(),
                expected: i128::from(max_mark_ts.as_u64()),
                actual: i128::from(self.as_of.as_u64()),
            });
        }
        check_eq_i128(
            "snapshot.as_of",
            i128::from(expected.summary.as_of.as_u64()),
            i128::from(self.as_of.as_u64()),
        )?;

        let expected_snapshot_checksum = compute_paper_snapshot_checksum(
            PAPER_SCHEMA_VERSION,
            &ledger.account_id,
            &ledger.paper_label,
            ledger.transport,
            ledger,
            expected.summary.as_of,
            &expected.summary,
            &expected.tickets,
            &expected.working_orders,
            &expected.chart_markers,
            &expected.positions,
            &expected.fee_entries,
        );
        check_eq_i128(
            "snapshot.snapshot_checksum",
            i128::from(expected_snapshot_checksum),
            i128::from(self.snapshot_checksum),
        )?;

        // Verify every field of summary
        check_eq_field(
            "summary.account_id",
            &expected.summary.account_id,
            &self.summary.account_id,
        )?;
        check_eq_field(
            "summary.paper_label",
            &expected.summary.paper_label,
            &self.summary.paper_label,
        )?;
        check_eq_field(
            "summary.transport",
            &expected.summary.transport,
            &self.summary.transport,
        )?;
        check_eq_i128(
            "summary.as_of",
            i128::from(expected.summary.as_of.as_u64()),
            i128::from(self.summary.as_of.as_u64()),
        )?;
        check_eq_i128(
            "summary.initial_cash_cents",
            i128::from(expected.summary.initial_cash_cents),
            i128::from(self.summary.initial_cash_cents),
        )?;
        check_eq_i128(
            "summary.gross_realized_pnl_cents",
            i128::from(expected.summary.gross_realized_pnl_cents),
            i128::from(self.summary.gross_realized_pnl_cents),
        )?;
        check_eq_i128(
            "summary.total_fees_cents",
            i128::from(expected.summary.total_fees_cents),
            i128::from(self.summary.total_fees_cents),
        )?;
        check_eq_i128(
            "summary.total_funding_cents",
            i128::from(expected.summary.total_funding_cents),
            i128::from(self.summary.total_funding_cents),
        )?;
        check_eq_i128(
            "summary.net_realized_pnl_cents",
            i128::from(expected.summary.net_realized_pnl_cents),
            i128::from(self.summary.net_realized_pnl_cents),
        )?;
        check_eq_i128(
            "summary.unrealized_pnl_cents",
            i128::from(expected.summary.unrealized_pnl_cents),
            i128::from(self.summary.unrealized_pnl_cents),
        )?;
        check_eq_i128(
            "summary.total_net_pnl_cents",
            i128::from(expected.summary.total_net_pnl_cents),
            i128::from(self.summary.total_net_pnl_cents),
        )?;
        check_eq_i128(
            "summary.cash_balance_cents",
            i128::from(expected.summary.cash_balance_cents),
            i128::from(self.summary.cash_balance_cents),
        )?;
        check_eq_i128(
            "summary.equity_cents",
            i128::from(expected.summary.equity_cents),
            i128::from(self.summary.equity_cents),
        )?;
        check_eq_i128(
            "summary.open_position_count",
            expected.summary.open_position_count as i128,
            self.summary.open_position_count as i128,
        )?;
        check_eq_i128(
            "summary.working_order_count",
            expected.summary.working_order_count as i128,
            self.summary.working_order_count as i128,
        )?;
        check_eq_i128(
            "summary.ticket_count",
            expected.summary.ticket_count as i128,
            self.summary.ticket_count as i128,
        )?;
        check_eq_i128(
            "summary.fill_count",
            expected.summary.fill_count as i128,
            self.summary.fill_count as i128,
        )?;
        check_eq_i128(
            "summary.ledger_event_count",
            expected.summary.ledger_event_count as i128,
            self.summary.ledger_event_count as i128,
        )?;
        if let Some(actual_sub) = self.summary.sub_cent {
            check_eq_field(
                "summary.sub_cent",
                &expected.summary.sub_cent,
                &Some(actual_sub),
            )?;
        }
        check_eq_field(
            "summary.ambiguous_bar_tie_break",
            &expected.summary.ambiguous_bar_tie_break,
            &self.summary.ambiguous_bar_tie_break,
        )?;
        check_eq_i128(
            "summary.ambiguous_bar_count",
            i128::from(expected.summary.ambiguous_bar_count),
            i128::from(self.summary.ambiguous_bar_count),
        )?;

        // Verify every field of every position (and guard against duplicate instrument rows)
        let mut seen_pos_instruments: BTreeSet<InstrumentId> = BTreeSet::new();
        for pos in &self.positions {
            if !seen_pos_instruments.insert(pos.instrument) {
                return Err(PaperError::ReconciliationMismatch {
                    field: format!("position[{}].duplicate", pos.instrument),
                    expected: 1,
                    actual: 2,
                });
            }
        }
        check_eq_i128(
            "positions.len",
            expected.positions.len() as i128,
            self.positions.len() as i128,
        )?;
        for (exp_pos, act_pos) in expected.positions.iter().zip(self.positions.iter()) {
            act_pos.paper_label.validate()?;
            if let Some(cs) = act_pos.instrument.contract_size {
                validate_contract_size(cs.as_f64())?;
            }
            if exp_pos.instrument != act_pos.instrument {
                return Err(PaperError::ReconciliationMismatch {
                    field: "position.instrument".to_owned(),
                    expected: 1,
                    actual: 0,
                });
            }
            let prefix = format!("position[{}]", exp_pos.instrument);
            check_eq_field(&format!("{prefix}.side"), &exp_pos.side, &act_pos.side)?;
            check_eq_i128(
                &format!("{prefix}.signed_qty_units"),
                i128::from(exp_pos.signed_qty_units),
                i128::from(act_pos.signed_qty_units),
            )?;
            check_eq_i128(
                &format!("{prefix}.abs_qty"),
                i128::from(exp_pos.abs_qty.units),
                i128::from(act_pos.abs_qty.units),
            )?;
            check_eq_opt_price(
                &format!("{prefix}.avg_entry_price"),
                exp_pos.avg_entry_price,
                act_pos.avg_entry_price,
            )?;
            check_eq_i128(
                &format!("{prefix}.open_cost_cents"),
                i128::from(exp_pos.open_cost_cents),
                i128::from(act_pos.open_cost_cents),
            )?;
            check_eq_opt_price(
                &format!("{prefix}.mark_price"),
                exp_pos.mark_price,
                act_pos.mark_price,
            )?;
            check_eq_i128(
                &format!("{prefix}.mark_value_cents"),
                i128::from(exp_pos.mark_value_cents),
                i128::from(act_pos.mark_value_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.gross_realized_pnl_cents"),
                i128::from(exp_pos.gross_realized_pnl_cents),
                i128::from(act_pos.gross_realized_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.fees_paid_cents"),
                i128::from(exp_pos.fees_paid_cents),
                i128::from(act_pos.fees_paid_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.funding_paid_cents"),
                i128::from(exp_pos.funding_paid_cents),
                i128::from(act_pos.funding_paid_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.net_realized_pnl_cents"),
                i128::from(exp_pos.net_realized_pnl_cents),
                i128::from(act_pos.net_realized_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.unrealized_pnl_cents"),
                i128::from(exp_pos.unrealized_pnl_cents),
                i128::from(act_pos.unrealized_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.total_pnl_cents"),
                i128::from(exp_pos.total_pnl_cents),
                i128::from(act_pos.total_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.fill_count"),
                i128::from(exp_pos.fill_count),
                i128::from(act_pos.fill_count),
            )?;
            check_eq_field(
                &format!("{prefix}.paper_label"),
                &exp_pos.paper_label,
                &act_pos.paper_label,
            )?;
            check_eq_field(
                &format!("{prefix}.transport"),
                &exp_pos.transport,
                &act_pos.transport,
            )?;
            check_eq_field(
                &format!("{prefix}.source_ledger_events"),
                &exp_pos.source_ledger_events,
                &act_pos.source_ledger_events,
            )?;
        }

        // Cross-check fee entries, ticket sums, marker sums, and position sums against ledger sums
        let fee_entries_sum: i128 = self
            .fee_entries
            .iter()
            .map(|f| i128::from(f.fee_cents))
            .sum();
        let ticket_fees_sum: i128 = self.tickets.iter().map(|t| i128::from(t.fee_cents)).sum();
        let marker_fees_sum: i128 = self
            .chart_markers
            .iter()
            .map(|m| i128::from(m.fee_cents))
            .sum();
        let position_fees_sum: i128 = self
            .positions
            .iter()
            .map(|p| i128::from(p.fees_paid_cents))
            .sum();

        // Independent of the fold: the funding entries themselves.
        let ledger_funding_sum: i128 = ledger
            .entries
            .iter()
            .map(|entry| match entry.kind {
                PaperLedgerEventKind::FundingApplied { funding_cents, .. } => {
                    i128::from(funding_cents)
                }
                _ => 0,
            })
            .sum();
        check_eq_i128(
            "position_funding_sum",
            ledger_funding_sum,
            self.positions
                .iter()
                .map(|p| i128::from(p.funding_paid_cents))
                .sum(),
        )?;
        check_eq_i128(
            "summary_funding",
            ledger_funding_sum,
            i128::from(self.summary.total_funding_cents),
        )?;

        check_eq_i128(
            "fee_entries_sum",
            i128::from(expected.summary.total_fees_cents),
            fee_entries_sum,
        )?;
        check_eq_i128(
            "ticket_fees_sum",
            i128::from(expected.summary.total_fees_cents),
            ticket_fees_sum,
        )?;
        check_eq_i128(
            "marker_fees_sum",
            i128::from(expected.summary.total_fees_cents),
            marker_fees_sum,
        )?;
        check_eq_i128(
            "position_fees_sum",
            i128::from(expected.summary.total_fees_cents),
            position_fees_sum,
        )?;

        let ticket_realized_sum: i128 = self
            .tickets
            .iter()
            .map(|t| i128::from(t.gross_realized_pnl_cents))
            .sum();
        let marker_realized_sum: i128 = self
            .chart_markers
            .iter()
            .map(|m| i128::from(m.gross_realized_pnl_cents))
            .sum();
        let position_realized_sum: i128 = self
            .positions
            .iter()
            .map(|p| i128::from(p.gross_realized_pnl_cents))
            .sum();

        check_eq_i128(
            "ticket_realized_sum",
            i128::from(expected.summary.gross_realized_pnl_cents),
            ticket_realized_sum,
        )?;
        check_eq_i128(
            "marker_realized_sum",
            i128::from(expected.summary.gross_realized_pnl_cents),
            marker_realized_sum,
        )?;
        check_eq_i128(
            "position_realized_sum",
            i128::from(expected.summary.gross_realized_pnl_cents),
            position_realized_sum,
        )?;

        // Verify every field of every working order
        check_eq_i128(
            "working_orders.len",
            expected.working_orders.len() as i128,
            self.working_orders.len() as i128,
        )?;
        for (idx, (exp_wo, act_wo)) in expected
            .working_orders
            .iter()
            .zip(self.working_orders.iter())
            .enumerate()
        {
            act_wo.paper_label.validate()?;
            if exp_wo != act_wo {
                return Err(PaperError::ReconciliationMismatch {
                    field: format!("working_orders[{idx}]"),
                    expected: i128::from(exp_wo.remaining_qty.units),
                    actual: i128::from(act_wo.remaining_qty.units),
                });
            }
        }

        // Verify every field of every ticket
        check_eq_i128(
            "tickets.len",
            expected.tickets.len() as i128,
            self.tickets.len() as i128,
        )?;
        for (idx, (exp_t, act_t)) in expected.tickets.iter().zip(self.tickets.iter()).enumerate() {
            act_t.paper_label.validate()?;
            let prefix = format!("tickets[{idx}]");
            check_eq_i128(
                &format!("{prefix}.order_id"),
                i128::from(exp_t.order_id),
                i128::from(act_t.order_id),
            )?;
            check_eq_field(
                &format!("{prefix}.instrument"),
                &exp_t.instrument,
                &act_t.instrument,
            )?;
            check_eq_field(&format!("{prefix}.side"), &exp_t.side, &act_t.side)?;
            check_eq_field(
                &format!("{prefix}.order_type"),
                &exp_t.order_type,
                &act_t.order_type,
            )?;
            check_eq_field(&format!("{prefix}.status"), &exp_t.status, &act_t.status)?;
            check_eq_i128(
                &format!("{prefix}.submitted_qty"),
                i128::from(exp_t.submitted_qty.units),
                i128::from(act_t.submitted_qty.units),
            )?;
            check_eq_i128(
                &format!("{prefix}.filled_qty"),
                i128::from(exp_t.filled_qty.units),
                i128::from(act_t.filled_qty.units),
            )?;
            check_eq_i128(
                &format!("{prefix}.remaining_qty"),
                i128::from(exp_t.remaining_qty.units),
                i128::from(act_t.remaining_qty.units),
            )?;
            check_eq_opt_price(
                &format!("{prefix}.submitted_price"),
                exp_t.submitted_price,
                act_t.submitted_price,
            )?;
            check_eq_opt_price(
                &format!("{prefix}.avg_fill_price"),
                exp_t.avg_fill_price,
                act_t.avg_fill_price,
            )?;
            check_eq_i128(
                &format!("{prefix}.notional_cents"),
                i128::from(exp_t.notional_cents),
                i128::from(act_t.notional_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.fee_cents"),
                i128::from(exp_t.fee_cents),
                i128::from(act_t.fee_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.gross_realized_pnl_cents"),
                i128::from(exp_t.gross_realized_pnl_cents),
                i128::from(act_t.gross_realized_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.net_realized_pnl_cents"),
                i128::from(exp_t.net_realized_pnl_cents),
                i128::from(act_t.net_realized_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.submitted_at"),
                i128::from(exp_t.submitted_at.as_u64()),
                i128::from(act_t.submitted_at.as_u64()),
            )?;
            check_eq_i128(
                &format!("{prefix}.effective_at"),
                i128::from(exp_t.effective_at.as_u64()),
                i128::from(act_t.effective_at.as_u64()),
            )?;
            check_eq_i128(
                &format!("{prefix}.last_event_at"),
                i128::from(exp_t.last_event_at.as_u64()),
                i128::from(act_t.last_event_at.as_u64()),
            )?;
            check_eq_field(
                &format!("{prefix}.post_only"),
                &exp_t.post_only,
                &act_t.post_only,
            )?;
            check_eq_field(
                &format!("{prefix}.oco_group"),
                &exp_t.oco_group,
                &act_t.oco_group,
            )?;
            check_eq_field(
                &format!("{prefix}.replaces_order_id"),
                &exp_t.replaces_order_id,
                &act_t.replaces_order_id,
            )?;
            check_eq_field(
                &format!("{prefix}.replaced_by_order_id"),
                &exp_t.replaced_by_order_id,
                &act_t.replaced_by_order_id,
            )?;
            check_eq_field(
                &format!("{prefix}.rejection_reason"),
                &exp_t.rejection_reason,
                &act_t.rejection_reason,
            )?;
            check_eq_field(
                &format!("{prefix}.cancel_reason"),
                &exp_t.cancel_reason,
                &act_t.cancel_reason,
            )?;
            check_eq_field(
                &format!("{prefix}.client_tag"),
                &exp_t.client_tag,
                &act_t.client_tag,
            )?;
            check_eq_field(
                &format!("{prefix}.paper_label"),
                &exp_t.paper_label,
                &act_t.paper_label,
            )?;
            check_eq_field(
                &format!("{prefix}.transport"),
                &exp_t.transport,
                &act_t.transport,
            )?;
            check_eq_field(
                &format!("{prefix}.source_ledger_events"),
                &exp_t.source_ledger_events,
                &act_t.source_ledger_events,
            )?;
        }

        // Verify every field of every chart marker + ledger linkage
        check_eq_i128(
            "chart_markers.len",
            expected.chart_markers.len() as i128,
            self.chart_markers.len() as i128,
        )?;
        for (idx, (exp_m, act_m)) in expected
            .chart_markers
            .iter()
            .zip(self.chart_markers.iter())
            .enumerate()
        {
            act_m.paper_label.validate()?;
            let prefix = format!("chart_markers[{idx}]");
            check_eq_i128(
                &format!("{prefix}.marker_id"),
                i128::from(exp_m.marker_id),
                i128::from(act_m.marker_id),
            )?;
            check_eq_i128(
                &format!("{prefix}.ledger_event_index"),
                i128::from(exp_m.ledger_event_index),
                i128::from(act_m.ledger_event_index),
            )?;
            let Some(linked_entry) = ledger.entries.get(act_m.ledger_event_index as usize) else {
                return Err(PaperError::ReconciliationMismatch {
                    field: format!("{prefix}.ledger_event_index"),
                    expected: i128::from(exp_m.ledger_event_index),
                    actual: i128::from(act_m.ledger_event_index),
                });
            };
            check_eq_i128(
                &format!("{prefix}.ledger_linkage"),
                i128::from(linked_entry.index),
                i128::from(act_m.ledger_event_index),
            )?;
            check_eq_i128(
                &format!("{prefix}.order_id"),
                i128::from(exp_m.order_id),
                i128::from(act_m.order_id),
            )?;
            check_eq_field(&format!("{prefix}.fill_id"), &exp_m.fill_id, &act_m.fill_id)?;
            check_eq_field(
                &format!("{prefix}.instrument"),
                &exp_m.instrument,
                &act_m.instrument,
            )?;
            check_eq_i128(
                &format!("{prefix}.time"),
                i128::from(exp_m.time.as_u64()),
                i128::from(act_m.time.as_u64()),
            )?;
            check_eq_i128(
                &format!("{prefix}.price"),
                i128::from(exp_m.price.units),
                i128::from(act_m.price.units),
            )?;
            check_eq_field(&format!("{prefix}.side"), &exp_m.side, &act_m.side)?;
            check_eq_i128(
                &format!("{prefix}.qty"),
                i128::from(exp_m.qty.units),
                i128::from(act_m.qty.units),
            )?;
            check_eq_i128(
                &format!("{prefix}.fee_cents"),
                i128::from(exp_m.fee_cents),
                i128::from(act_m.fee_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.gross_realized_pnl_cents"),
                i128::from(exp_m.gross_realized_pnl_cents),
                i128::from(act_m.gross_realized_pnl_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.net_realized_pnl_cents"),
                i128::from(exp_m.net_realized_pnl_cents),
                i128::from(act_m.net_realized_pnl_cents),
            )?;
            check_eq_field(&format!("{prefix}.kind"), &exp_m.kind, &act_m.kind)?;
            check_eq_field(
                &format!("{prefix}.paper_label"),
                &exp_m.paper_label,
                &act_m.paper_label,
            )?;
            check_eq_field(
                &format!("{prefix}.label_text"),
                &exp_m.label_text,
                &act_m.label_text,
            )?;
        }

        // Verify every field of every fee entry (and guard against duplicate fill_ids)
        let mut seen_fee_fill_ids: BTreeSet<u64> = BTreeSet::new();
        for fee in &self.fee_entries {
            if !seen_fee_fill_ids.insert(fee.fill_id) {
                return Err(PaperError::ReconciliationMismatch {
                    field: format!("fee_entries.duplicate_fill_id[{}]", fee.fill_id),
                    expected: 1,
                    actual: 2,
                });
            }
        }
        check_eq_i128(
            "fee_entries.len",
            expected.fee_entries.len() as i128,
            self.fee_entries.len() as i128,
        )?;
        for (idx, (exp_f, act_f)) in expected
            .fee_entries
            .iter()
            .zip(self.fee_entries.iter())
            .enumerate()
        {
            act_f.paper_label.validate()?;
            let prefix = format!("fee_entries[{idx}]");
            check_eq_i128(
                &format!("{prefix}.ledger_event_index"),
                i128::from(exp_f.ledger_event_index),
                i128::from(act_f.ledger_event_index),
            )?;
            check_eq_i128(
                &format!("{prefix}.timestamp"),
                i128::from(exp_f.timestamp.as_u64()),
                i128::from(act_f.timestamp.as_u64()),
            )?;
            check_eq_i128(
                &format!("{prefix}.order_id"),
                i128::from(exp_f.order_id),
                i128::from(act_f.order_id),
            )?;
            check_eq_i128(
                &format!("{prefix}.fill_id"),
                i128::from(exp_f.fill_id),
                i128::from(act_f.fill_id),
            )?;
            check_eq_field(
                &format!("{prefix}.instrument"),
                &exp_f.instrument,
                &act_f.instrument,
            )?;
            check_eq_field(&format!("{prefix}.side"), &exp_f.side, &act_f.side)?;
            check_eq_field(
                &format!("{prefix}.liquidity"),
                &exp_f.liquidity,
                &act_f.liquidity,
            )?;
            check_eq_i128(
                &format!("{prefix}.notional_cents"),
                i128::from(exp_f.notional_cents),
                i128::from(act_f.notional_cents),
            )?;
            check_eq_i128(
                &format!("{prefix}.fee_bps"),
                i128::from(exp_f.fee_bps),
                i128::from(act_f.fee_bps),
            )?;
            check_eq_i128(
                &format!("{prefix}.fee_cents"),
                i128::from(exp_f.fee_cents),
                i128::from(act_f.fee_cents),
            )?;
            check_eq_field(
                &format!("{prefix}.paper_label"),
                &exp_f.paper_label,
                &act_f.paper_label,
            )?;
        }

        Ok(PaperReconciliationReport {
            paper_label: self.paper_label.clone(),
            transport: self.transport,
            ledger_event_count: ledger.entries.len(),
            ledger_checksum: ledger.ledger_checksum,
            total_fees_cents: expected.summary.total_fees_cents,
            total_gross_realized_pnl_cents: expected.summary.gross_realized_pnl_cents,
            total_net_realized_pnl_cents: expected.summary.net_realized_pnl_cents,
            total_unrealized_pnl_cents: expected.summary.unrealized_pnl_cents,
            cash_balance_cents: expected.summary.cash_balance_cents,
            equity_cents: expected.summary.equity_cents,
            max_cent_discrepancy: 0,
            ambiguous_bar_tie_break: expected.summary.ambiguous_bar_tie_break,
            ambiguous_bar_count: expected.summary.ambiguous_bar_count,
        })
    }
}

/// Cent-exact reconciliation proof between [`PaperLedger`] and derived views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperReconciliationReport {
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub ledger_event_count: usize,
    pub ledger_checksum: u64,
    pub total_fees_cents: i64,
    pub total_gross_realized_pnl_cents: i64,
    pub total_net_realized_pnl_cents: i64,
    pub total_unrealized_pnl_cents: i64,
    pub cash_balance_cents: i64,
    pub equity_cents: i64,
    pub max_cent_discrepancy: i64,
    pub ambiguous_bar_tie_break: PaperBarTieBreak,
    pub ambiguous_bar_count: u64,
}

/// Complete verified export payload derived from [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperExportBundle {
    pub schema_version: u32,
    pub exported_at: UnixMs,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub ledger: PaperLedger,
    pub snapshot: PaperSnapshot,
    pub reconciliation: PaperReconciliationReport,
}

/// Explicit simulated fill delivery with a stable deduplication key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperFillDelivery {
    pub order_id: u64,
    pub external_fill_id: String,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub liquidity: PaperLiquidityRole,
    pub fill_qty: Qty,
    pub fill_price: Price,
    pub timestamp: UnixMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_fill_id: Option<u64>,
}

impl PaperFillDelivery {
    /// Constructs a [`PaperFillDelivery`] from an existing `OrderFilled` ledger entry.
    pub fn from_ledger_entry(entry: &PaperLedgerEntry) -> Result<Self, PaperError> {
        let PaperLedgerEventKind::OrderFilled {
            order_id,
            fill_id,
            instrument,
            side,
            liquidity,
            fill_qty,
            fill_price,
            delivery_key,
            ..
        } = &entry.kind
        else {
            return Err(PaperError::InvalidOrder(
                "expected OrderFilled ledger entry".to_owned(),
            ));
        };
        Ok(Self {
            order_id: *order_id,
            external_fill_id: delivery_key
                .clone()
                .unwrap_or_else(|| format!("ledger-fill:{fill_id}")),
            instrument: *instrument,
            side: *side,
            liquidity: *liquidity,
            fill_qty: *fill_qty,
            fill_price: *fill_price,
            timestamp: entry.timestamp,
            source_fill_id: Some(*fill_id),
        })
    }
}

/// Outcome of delivering or replaying a simulated fill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaperFillDeliveryOutcome {
    Applied {
        entry: Box<PaperLedgerEntry>,
        fill_id: u64,
    },
    SuppressedDuplicate {
        order_id: u64,
        fill_id: u64,
        external_fill_id: String,
    },
}

/// Outcome of idempotent client-order submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaperIdempotentOrderStatus {
    Submitted,
    DuplicateSuppressed,
}

/// Result returned by [`PaperEngine::submit_order_idempotent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperIdempotentOrderSubmission {
    pub order_id: u64,
    pub status: PaperIdempotentOrderStatus,
}

/// Persisted client-side order record synchronized with [`PaperLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperClientOrderRecord {
    pub order_id: u64,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub order_type: PaperOrderType,
    pub time_in_force: PaperTimeInForce,
    pub status: PaperTicketStatus,
    pub submitted_qty: Qty,
    pub filled_qty: Qty,
    pub remaining_qty: Qty,
    pub notional_cents: i64,
    pub fee_cents: i64,
    pub gross_realized_pnl_cents: i64,
    pub submitted_at: UnixMs,
    pub effective_at: UnixMs,
    pub last_event_at: UnixMs,
    pub reduce_only: bool,
    pub post_only: bool,
    pub oco_group: Option<String>,
    pub replaces_order_id: Option<u64>,
    pub replaced_by_order_id: Option<u64>,
    pub client_tag: Option<String>,
    pub cancel_reason: Option<String>,
    pub rejection_reason: Option<String>,
}

/// Fingerprint of an applied fill used for duplicate-fill suppression across
/// in-memory deliveries and process restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperAppliedFillRecord {
    pub order_id: u64,
    pub fill_id: u64,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub liquidity: PaperLiquidityRole,
    pub fill_qty: Qty,
    pub fill_price: Price,
    pub notional_cents: i64,
    pub fee_cents: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_key: Option<String>,
}

mod instrument_map_serde {
    use super::*;
    use serde::de::{Deserializer, SeqAccess, Visitor};
    use serde::ser::{SerializeSeq, Serializer};

    pub fn serialize<S, V>(
        map: &BTreeMap<InstrumentId, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        V: Serialize,
    {
        let mut seq = serializer.serialize_seq(Some(map.len()))?;
        for (k, v) in map {
            seq.serialize_element(&(k, v))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D, V>(deserializer: D) -> Result<BTreeMap<InstrumentId, V>, D::Error>
    where
        D: Deserializer<'de>,
        V: Deserialize<'de>,
    {
        struct MapSeqVisitor<V>(std::marker::PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for MapSeqVisitor<V> {
            type Value = BTreeMap<InstrumentId, V>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a sequence of (InstrumentId, value) pairs")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut map = BTreeMap::new();
                while let Some((key, value)) = seq.next_element::<(InstrumentId, V)>()? {
                    if map.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom(
                            "duplicate InstrumentId key in persisted journal map",
                        ));
                    }
                }
                Ok(map)
            }
        }

        deserializer.deserialize_seq(MapSeqVisitor(std::marker::PhantomData))
    }
}

/// Persisted client-side order state coupled with the versioned [`PaperLedger`]
/// journal so restarts recover exact order, fill-dedup, and replay state
/// without rewinding the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperClientOrderState {
    pub clock: UnixMs,
    pub next_order_id: u64,
    pub next_fill_id: u64,
    pub orders: BTreeMap<u64, PaperClientOrderRecord>,
    pub applied_fills_by_id: BTreeMap<u64, PaperAppliedFillRecord>,
    pub applied_fills_by_key: BTreeMap<String, PaperAppliedFillRecord>,
    pub client_order_keys: BTreeMap<String, u64>,
    #[serde(with = "instrument_map_serde")]
    pub market_marks: BTreeMap<InstrumentId, PaperMarketQuote>,
    #[serde(with = "instrument_map_serde")]
    pub last_replay_trade_count: BTreeMap<InstrumentId, usize>,
    #[serde(with = "instrument_map_serde")]
    pub last_replay_bar_time: BTreeMap<InstrumentId, UnixMs>,
    #[serde(with = "instrument_map_serde")]
    pub last_replay_snapshot_fingerprint: BTreeMap<InstrumentId, u64>,
    pub touch_no_fill_count: u64,
    pub suppressed_duplicate_fills: u64,
    pub suppressed_duplicate_replays: u64,
}

/// Persisted state that lives next to the ledger rather than in it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PaperCompanionState {
    pub risk: RiskState,
    /// Price extremes keyed by [`crate::journal::TradeEpisode::open_ledger_index`].
    pub excursions: BTreeMap<u64, EpisodeExcursion>,
    pub annotations: JournalAnnotations,
    /// Funding is charged for settlements after this time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub funding_from: Option<UnixMs>,
}

impl PaperCompanionState {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Current risk figures, as of the engine clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskStatus {
    pub equity_cents: i64,
    pub day_start_equity_cents: i64,
    pub daily_pnl_cents: i64,
    /// Loss still available today, `None` when there is no daily limit.
    pub daily_loss_left_cents: Option<i64>,
    /// Profit still allowed today, `None` when there is no daily profit limit.
    pub daily_profit_left_cents: Option<i64>,
    /// Loss still allowed from the day's peak, `None` without a trailing limit.
    pub trailing_loss_left_cents: Option<i64>,
    pub peak_equity_cents: i64,
    pub drawdown_bps: u32,
    pub open_positions: u32,
    pub gross_exposure_cents: i64,
    pub locks: Vec<RiskLock>,
    /// Set while the risk limits are frozen; see [`PaperEngine::freeze_risk_limits`].
    pub limits_frozen_until: Option<UnixMs>,
    /// Whether exposure-increasing orders are refused at the engine clock.
    pub outside_trading_hours: bool,
}

/// Versioned journal envelope persisting both the append-only [`PaperLedger`]
/// and the verified [`PaperClientOrderState`] across app restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperPersistedJournal {
    pub schema_version: u32,
    pub account_id: String,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub config: PaperConfig,
    pub ledger: PaperLedger,
    pub client_order_state: PaperClientOrderState,
    /// Risk locks, excursions and notes. Hashed into the checksum only when
    /// non-default so journals written before it existed still verify.
    #[serde(default, skip_serializing_if = "PaperCompanionState::is_default")]
    pub companion: PaperCompanionState,
    pub journal_checksum: u64,
}

impl PaperPersistedJournal {
    /// Verifies schema version, checksums, ledger invariants, and exact
    /// non-rewound consistency of persisted client-side order state.
    pub fn verify_integrity(&self) -> Result<(), PaperError> {
        if self.schema_version != PAPER_JOURNAL_SCHEMA_VERSION {
            return Err(PaperError::LedgerIntegrity(format!(
                "unsupported journal schema_version {} (expected {PAPER_JOURNAL_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        self.paper_label.validate()?;
        self.config.validate()?;
        check_eq_field(
            "journal.account_id",
            &self.config.account_id,
            &self.account_id,
        )?;
        check_eq_field(
            "journal.ledger.account_id",
            &self.ledger.account_id,
            &self.account_id,
        )?;
        check_eq_field(
            "journal.paper_label",
            &self.config.paper_label,
            &self.paper_label,
        )?;
        check_eq_field(
            "journal.ledger.paper_label",
            &self.ledger.paper_label,
            &self.paper_label,
        )?;
        check_eq_field("journal.transport", &self.config.transport, &self.transport)?;
        check_eq_field(
            "journal.ledger.transport",
            &self.ledger.transport,
            &self.transport,
        )?;

        let expected_checksum = compute_paper_journal_checksum(self);
        if self.journal_checksum != expected_checksum {
            return Err(PaperError::LedgerIntegrity(format!(
                "persisted journal checksum mismatch: expected {expected_checksum:#018x}, found {:#018x}",
                self.journal_checksum
            )));
        }

        let folded = fold_ledger(&self.ledger, &self.client_order_state.market_marks)?;
        verify_persisted_journal_against_fold(self, &folded)?;
        Ok(())
    }

    pub fn from_json_verified(json: &str) -> Result<Self, PaperError> {
        let journal: Self =
            serde_json::from_str(json).map_err(|e| PaperError::Serialization(e.to_string()))?;
        journal.verify_integrity()?;
        Ok(journal)
    }
}

/// Who an open position belongs to, judged from the client keys of the orders
/// that filled it. Walks the ledger since the instrument was last flat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PositionOwner {
    Flat,
    /// Opened by a key of the strategy, and changed only by its orders or their
    /// bracket children. `order_key` is the key of the opening order.
    Keyed {
        order_key: String,
    },
    /// Opened without a client key.
    Other,
    /// Opened by a key that is not this strategy's, or opened by a strategy key
    /// and later changed by any other order. Not the strategy's to close.
    Mixed {
        order_key: String,
    },
}

/// Single-ledger simulated paper trading engine.
#[derive(Debug, Clone)]
pub struct PaperEngine {
    config: PaperConfig,
    ledger: PaperLedger,
    market_marks: BTreeMap<InstrumentId, PaperMarketQuote>,
    last_replay_trade_count: BTreeMap<InstrumentId, usize>,
    last_replay_bar_time: BTreeMap<InstrumentId, UnixMs>,
    last_replay_snapshot_fingerprint: BTreeMap<InstrumentId, u64>,
    orders: BTreeMap<u64, PaperClientOrderRecord>,
    applied_fills_by_id: BTreeMap<u64, PaperAppliedFillRecord>,
    applied_fills_by_key: BTreeMap<String, PaperAppliedFillRecord>,
    client_order_keys: BTreeMap<String, u64>,
    clock: UnixMs,
    next_order_id: u64,
    next_fill_id: u64,
    touch_no_fill_count: u64,
    suppressed_duplicate_fills: u64,
    suppressed_duplicate_replays: u64,
    /// Always equal to `fold_ledger(&ledger, &market_marks)`.
    cache: FoldedPaperState,
    companion: PaperCompanionState,
    /// Queue estimates by order id. Not saved: after a restart an order goes
    /// to the back of the queue again.
    queues: BTreeMap<u64, QueueSpot>,
    /// Whether the underlying market data feed is connected. When `false`, all
    /// simulated fills are frozen.
    feed_connected: bool,
    /// Last observed feed coverage per instrument. When `UpdateCoverage::Gapped`,
    /// all simulated fills for that instrument are frozen.
    feed_coverage: BTreeMap<InstrumentId, UpdateCoverage>,
    /// Feeds that came back from a gap. Not saved.
    feed_resumes: BTreeMap<InstrumentId, FeedResume>,
    /// Gap end of each replay instrument whose gap closed or is open. Not saved.
    replay_gap_end: BTreeMap<InstrumentId, UnixMs>,
    /// Limit orders accepted without a match test, waiting for their first
    /// usable quote. Not saved, so after a restart they use the resting rule.
    arrival_untested: BTreeSet<u64>,
    /// Newest replay quote held back for an instrument with no order and no
    /// position, with its bar start. Not saved; flushed by `finish_replay_tick`.
    pending_replay_quote: Option<(PaperMarketQuote, Option<UnixMs>)>,
}

/// When a feed came back from a gap, and whether the next usable quote is the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FeedResume {
    at: UnixMs,
    first_quote: bool,
}

impl PaperEngine {
    pub fn new(config: PaperConfig, started_at: UnixMs) -> Result<Self, PaperError> {
        config.validate()?;
        let ledger = PaperLedger::new(&config, started_at);
        let cache = fold_ledger(&ledger, &BTreeMap::new())?;
        let mut companion = PaperCompanionState::default();
        companion
            .risk
            .observe(&config.risk, started_at, cache.summary.equity_cents);
        Ok(Self {
            cache,
            queues: BTreeMap::new(),
            feed_connected: true,
            feed_coverage: BTreeMap::new(),
            feed_resumes: BTreeMap::new(),
            replay_gap_end: BTreeMap::new(),
            arrival_untested: BTreeSet::new(),
            pending_replay_quote: None,
            companion,
            config,
            ledger,
            market_marks: BTreeMap::new(),
            last_replay_trade_count: BTreeMap::new(),
            last_replay_bar_time: BTreeMap::new(),
            last_replay_snapshot_fingerprint: BTreeMap::new(),
            orders: BTreeMap::new(),
            applied_fills_by_id: BTreeMap::new(),
            applied_fills_by_key: BTreeMap::new(),
            client_order_keys: BTreeMap::new(),
            clock: started_at,
            next_order_id: 1,
            next_fill_id: 1,
            touch_no_fill_count: 0,
            suppressed_duplicate_fills: 0,
            suppressed_duplicate_replays: 0,
        })
    }

    pub fn from_persisted_journal(journal: PaperPersistedJournal) -> Result<Self, PaperError> {
        journal.verify_integrity()?;
        let state = journal.client_order_state;
        let cache = fold_ledger(&journal.ledger, &state.market_marks)?;
        let mut companion = journal.companion;
        if companion.risk == RiskState::default() {
            companion.risk.observe(
                &journal.config.risk,
                state.clock,
                cache.summary.equity_cents,
            );
        }
        let engine = Self {
            cache,
            queues: BTreeMap::new(),
            feed_connected: true,
            feed_coverage: BTreeMap::new(),
            feed_resumes: BTreeMap::new(),
            replay_gap_end: BTreeMap::new(),
            arrival_untested: BTreeSet::new(),
            pending_replay_quote: None,
            companion,
            config: journal.config,
            ledger: journal.ledger,
            market_marks: state.market_marks,
            last_replay_trade_count: state.last_replay_trade_count,
            last_replay_bar_time: state.last_replay_bar_time,
            last_replay_snapshot_fingerprint: state.last_replay_snapshot_fingerprint,
            orders: state.orders,
            applied_fills_by_id: state.applied_fills_by_id,
            applied_fills_by_key: state.applied_fills_by_key,
            client_order_keys: state.client_order_keys,
            clock: state.clock,
            next_order_id: state.next_order_id,
            next_fill_id: state.next_fill_id,
            touch_no_fill_count: state.touch_no_fill_count,
            suppressed_duplicate_fills: state.suppressed_duplicate_fills,
            suppressed_duplicate_replays: state.suppressed_duplicate_replays,
        };
        let _ = engine.reconcile()?;
        Ok(engine)
    }

    pub fn from_journal_json(json: &str) -> Result<Self, PaperError> {
        let journal = PaperPersistedJournal::from_json_verified(json)?;
        Self::from_persisted_journal(journal)
    }

    pub fn load_journal_from_path(path: &std::path::Path) -> Result<Self, PaperError> {
        let json = std::fs::read_to_string(path)
            .map_err(|e| PaperError::Serialization(format!("read journal: {e}")))?;
        Self::from_journal_json(&json)
    }

    /// Loads an existing persisted journal if present on disk, or initializes a
    /// new engine only when the journal file does not exist (`NotFound`).
    /// Never overwrites or rewinds a corrupt or unreadable journal.
    pub fn open_or_init_journal_at_path(
        path: &std::path::Path,
        config: PaperConfig,
        started_at: UnixMs,
    ) -> Result<Self, PaperError> {
        match std::fs::read_to_string(path) {
            Ok(json) => Self::from_journal_json(&json),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::new(config, started_at),
            Err(err) => Err(PaperError::Serialization(format!("read journal: {err}"))),
        }
    }

    pub fn client_order_state(&self) -> PaperClientOrderState {
        PaperClientOrderState {
            clock: self.clock,
            next_order_id: self.next_order_id,
            next_fill_id: self.next_fill_id,
            orders: self.orders.clone(),
            applied_fills_by_id: self.applied_fills_by_id.clone(),
            applied_fills_by_key: self.applied_fills_by_key.clone(),
            client_order_keys: self.client_order_keys.clone(),
            market_marks: self.market_marks.clone(),
            last_replay_trade_count: self.last_replay_trade_count.clone(),
            last_replay_bar_time: self.last_replay_bar_time.clone(),
            last_replay_snapshot_fingerprint: self.last_replay_snapshot_fingerprint.clone(),
            touch_no_fill_count: self.touch_no_fill_count,
            suppressed_duplicate_fills: self.suppressed_duplicate_fills,
            suppressed_duplicate_replays: self.suppressed_duplicate_replays,
        }
    }

    pub fn persisted_journal(&self) -> Result<PaperPersistedJournal, PaperError> {
        let _ = self.reconcile()?;
        let mut journal = PaperPersistedJournal {
            schema_version: PAPER_JOURNAL_SCHEMA_VERSION,
            account_id: self.config.account_id.clone(),
            paper_label: self.config.paper_label.clone(),
            transport: self.config.transport,
            config: self.config.clone(),
            ledger: self.ledger.clone(),
            client_order_state: self.client_order_state(),
            companion: self.companion.clone(),
            journal_checksum: 0,
        };
        journal.journal_checksum = compute_paper_journal_checksum(&journal);
        Ok(journal)
    }

    pub fn to_journal_json(&self) -> Result<String, PaperError> {
        let journal = self.persisted_journal()?;
        serde_json::to_string(&journal).map_err(|e| PaperError::Serialization(e.to_string()))
    }

    pub fn save_journal_to_path(&self, path: &std::path::Path) -> Result<(), PaperError> {
        let json = self.to_journal_json()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| PaperError::Serialization(format!("create journal dir: {e}")))?;
        }
        let tmp_path = path.with_extension("json.tmp");
        let write_result = std::fs::File::create(&tmp_path).and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp_path, path)
        });
        if let Err(e) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(PaperError::Serialization(format!("write journal: {e}")));
        }
        Ok(())
    }

    pub fn try_request_transport(
        request: RequestedExecutionTransport,
    ) -> Result<PaperTransportMode, PaperError> {
        PaperTransportMode::try_request(request)
    }

    pub fn config(&self) -> &PaperConfig {
        &self.config
    }

    pub fn ledger(&self) -> &PaperLedger {
        &self.ledger
    }

    pub fn market_marks(&self) -> &BTreeMap<InstrumentId, PaperMarketQuote> {
        &self.market_marks
    }

    pub fn clock(&self) -> UnixMs {
        self.clock
    }

    pub fn paper_label(&self) -> &PaperLabel {
        &self.config.paper_label
    }

    pub fn transport(&self) -> PaperTransportMode {
        self.config.transport
    }

    pub fn ambiguous_bar_tie_break(&self) -> PaperBarTieBreak {
        self.config.ambiguous_bar_tie_break
    }

    pub fn ambiguous_bar_count(&self) -> Result<u64, PaperError> {
        Ok(self.summary()?.ambiguous_bar_count)
    }

    pub fn touch_no_fill_count(&self) -> u64 {
        self.touch_no_fill_count
    }

    pub fn suppressed_duplicate_fills(&self) -> u64 {
        self.suppressed_duplicate_fills
    }

    pub fn suppressed_duplicate_replays(&self) -> u64 {
        self.suppressed_duplicate_replays
    }

    /// Sets whether the market data feed is connected. When disconnected
    /// (`false`), all simulated fills are frozen until reconnected.
    pub fn set_feed_connected(&mut self, connected: bool) {
        self.feed_connected = connected;
    }

    /// Returns whether the market data feed is currently marked connected.
    pub fn is_feed_connected(&self) -> bool {
        self.feed_connected
    }

    /// Records the latest feed coverage state for `instrument`. When coverage
    /// is [`UpdateCoverage::Gapped`], all simulated fills for that instrument
    /// are frozen until coverage recovers.
    pub fn set_feed_coverage(&mut self, instrument: InstrumentId, coverage: UpdateCoverage) {
        self.set_coverage_at(instrument, coverage, self.clock);
    }

    /// Sets whether `instrument` has a gap in its feed. Fills stay frozen
    /// while it does.
    pub fn set_feed_gapped(&mut self, instrument: InstrumentId, gapped: bool, at: UnixMs) {
        let coverage = if gapped {
            UpdateCoverage::Gapped
        } else {
            UpdateCoverage::Complete
        };
        self.set_coverage_at(instrument, coverage, at);
    }

    /// Stores `coverage`. Leaving `Gapped` drops the queue spots of the
    /// instrument's orders and makes the next usable quote the first one.
    fn set_coverage_at(&mut self, instrument: InstrumentId, coverage: UpdateCoverage, at: UnixMs) {
        let was_gapped = self.feed_coverage(&instrument) == UpdateCoverage::Gapped;
        self.feed_coverage.insert(instrument, coverage);
        if was_gapped && coverage != UpdateCoverage::Gapped {
            for order in &self.cache.working_orders {
                if order.instrument == instrument {
                    self.queues.remove(&order.order_id);
                }
            }
            self.feed_resumes.insert(
                instrument,
                FeedResume {
                    at: at.max(self.clock),
                    first_quote: true,
                },
            );
        }
    }

    /// Returns the last recorded feed coverage for `instrument`, defaulting to
    /// [`UpdateCoverage::Complete`].
    pub fn feed_coverage(&self, instrument: &InstrumentId) -> UpdateCoverage {
        self.feed_coverage
            .get(instrument)
            .copied()
            .unwrap_or(UpdateCoverage::Complete)
    }

    /// Returns `true` when simulated fills for `instrument` are frozen due to
    /// a disconnected feed or [`UpdateCoverage::Gapped`] coverage.
    pub fn is_fills_frozen(&self, instrument: &InstrumentId) -> bool {
        !self.feed_connected || self.feed_coverage(instrument) == UpdateCoverage::Gapped
    }

    /// Finishes a state change whose new ledger entries start at `start`: adds
    /// the bracket orders they call for, refolds, and only then replaces engine
    /// state. On error nothing is changed.
    #[allow(clippy::too_many_arguments)]
    fn commit(
        &mut self,
        mut ledger: PaperLedger,
        marks: Option<BTreeMap<InstrumentId, PaperMarketQuote>>,
        start: usize,
        as_of: UnixMs,
        mut next_order_id: u64,
        next_fill_id: u64,
        mut risk: RiskState,
    ) -> Result<(), PaperError> {
        let marks_ref = marks.as_ref().unwrap_or(&self.market_marks);
        let mut folded = fold_ledger(&ledger, marks_ref)?;
        if !folded.bracket_lots.is_empty()
            && maintain_brackets(
                &mut ledger,
                &folded,
                start,
                as_of,
                self.config.order_latency_ms,
                &mut next_order_id,
            )?
        {
            folded = fold_ledger(&ledger, marks_ref)?;
        }
        risk.observe(&self.config.risk, as_of, folded.summary.equity_cents);
        let (orders, fills_by_id, fills_by_key) = build_client_order_sync_maps(&ledger, &folded);

        record_fill_excursions(
            &mut self.companion.excursions,
            self.cache.open_episodes.clone(),
            ledger.entries.get(start..).unwrap_or_default(),
        );
        self.orders = orders;
        self.applied_fills_by_id = fills_by_id;
        self.applied_fills_by_key = fills_by_key;
        self.clock = as_of;
        self.next_order_id = next_order_id;
        self.next_fill_id = next_fill_id;
        self.companion.risk = risk;
        self.ledger = ledger;
        if let Some(marks) = marks {
            self.market_marks = marks;
        }
        self.cache = folded;
        if !self.arrival_untested.is_empty() {
            let working = &self.cache.working_orders;
            self.arrival_untested
                .retain(|id| working.iter().any(|o| o.order_id == *id));
        }
        Ok(())
    }

    /// A copy of the risk state rolled forward to `as_of` at current equity.
    fn risk_at(&self, as_of: UnixMs) -> RiskState {
        let mut risk = self.companion.risk.clone();
        risk.observe(&self.config.risk, as_of, self.cache.summary.equity_cents);
        risk
    }

    // --- Risk, kill switch and companion state ---

    /// Replaces the risk limits. Locks already set stay set; a tighter limit
    /// may set one immediately.
    pub fn set_risk_limits(&mut self, limits: RiskLimits) -> Result<(), PaperError> {
        self.ensure_limits_unfrozen()?;
        limits.validate().map_err(PaperError::InvalidConfig)?;
        self.config.risk = limits;
        self.companion.risk = self.risk_at(self.clock);
        Ok(())
    }

    pub fn set_max_position_abs_qty(&mut self, qty: Option<Qty>) -> Result<(), PaperError> {
        self.ensure_limits_unfrozen()?;
        self.config = self.config.clone().with_max_position_abs_qty(qty)?;
        Ok(())
    }

    pub fn set_max_order_notional_cents(&mut self, cents: Option<i64>) -> Result<(), PaperError> {
        self.ensure_limits_unfrozen()?;
        self.config = self.config.clone().with_max_order_notional_cents(cents)?;
        Ok(())
    }

    fn ensure_limits_unfrozen(&self) -> Result<(), PaperError> {
        if self.companion.risk.limits_frozen(self.clock).is_some() {
            return Err(PaperError::InvalidOrder(
                "risk limits are frozen until the next session".to_owned(),
            ));
        }
        Ok(())
    }

    /// Freezes the risk limits until the next UTC midnight. There is no way to
    /// unfreeze them early.
    pub fn freeze_risk_limits(&mut self) {
        let mut risk = self.risk_at(self.clock);
        risk.freeze_limits(self.clock);
        self.companion.risk = risk;
    }

    pub fn risk_status(&self) -> RiskStatus {
        let equity_cents = self.cache.summary.equity_cents;
        let risk = self.risk_at(self.clock);
        let limits = &self.config.risk;
        let daily_pnl_cents = risk.daily_pnl_cents(equity_cents);
        RiskStatus {
            equity_cents,
            day_start_equity_cents: risk.day_start_equity_cents,
            daily_pnl_cents,
            daily_loss_left_cents: limits.max_daily_loss_cents.map(|max| {
                max.saturating_sub(daily_pnl_cents.saturating_neg().max(0))
                    .max(0)
            }),
            daily_profit_left_cents: limits
                .max_daily_profit_cents
                .map(|max| max.saturating_sub(daily_pnl_cents.max(0)).max(0)),
            trailing_loss_left_cents: limits.max_trailing_loss_cents.map(|max| {
                let peak = risk.day_peak_equity_cents.unwrap_or(equity_cents);
                max.saturating_sub(peak.saturating_sub(equity_cents).max(0))
                    .max(0)
            }),
            peak_equity_cents: risk.peak_equity_cents,
            drawdown_bps: risk.drawdown_bps(equity_cents),
            open_positions: u32::try_from(self.cache.summary.open_position_count)
                .unwrap_or(u32::MAX),
            gross_exposure_cents: self
                .cache
                .positions
                .iter()
                .fold(0i64, |sum, p| sum.saturating_add(p.open_cost_cents)),
            locks: risk.active_locks(self.clock),
            limits_frozen_until: risk.limits_frozen(self.clock),
            outside_trading_hours: limits
                .trading_hours
                .is_some_and(|hours| !hours.contains(self.clock)),
        }
    }

    /// Sets the manual lock and cancels every working order, protective ones
    /// included. Returns the number cancelled. Never fails: an `as_of` behind
    /// the engine clock is read as the clock.
    pub fn engage_kill_switch(&mut self, as_of: UnixMs) -> usize {
        let as_of = as_of.max(self.clock);
        let mut risk = self.risk_at(as_of);
        risk.engage_manual(as_of);
        self.companion.risk = risk;
        self.cancel_all_orders(as_of)
    }

    /// Clears a manual or drawdown lock; see [`RiskState::clear`].
    pub fn clear_lock(&mut self, reason: RiskLockReason, as_of: UnixMs) -> Result<(), PaperError> {
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }
        let mut risk = self.risk_at(as_of);
        risk.clear(reason, as_of, self.cache.summary.equity_cents)
            .map_err(PaperError::InvalidOrder)?;
        risk.observe(&self.config.risk, as_of, self.cache.summary.equity_cents);
        self.clock = as_of;
        self.companion.risk = risk;
        Ok(())
    }

    /// Cancels every working order and returns how many were cancelled. An
    /// `as_of` behind the engine clock is read as the clock.
    pub fn cancel_all_orders(&mut self, as_of: UnixMs) -> usize {
        let as_of = as_of.max(self.clock);
        // Appending cancels for working orders cannot make a valid ledger
        // invalid, so an error here means nothing was cancelled.
        self.try_cancel_all(as_of, "cancel all").unwrap_or(0)
    }

    fn try_cancel_all(&mut self, as_of: UnixMs, reason: &str) -> Result<usize, PaperError> {
        let count = self.cache.working_orders.len();
        let start = self.ledger.entries.len();
        let mut ledger = self.ledger.clone();
        for order in &self.cache.working_orders {
            ledger.push(as_of, cancel_event(order, reason));
        }
        let risk = self.risk_at(as_of);
        self.commit(
            ledger,
            None,
            start,
            as_of,
            self.next_order_id,
            self.next_fill_id,
            risk,
        )?;
        Ok(count)
    }

    /// Cancels every working order, then closes every open position with a
    /// reduce-only market order. Works while locked. Returns the number of
    /// closing orders. Any remainder that cannot fill at once keeps working.
    pub fn flatten_all(&mut self, as_of: UnixMs) -> Result<usize, PaperError> {
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }
        let mut staged = self.clone();
        staged.try_cancel_all(as_of, "flatten all")?;
        let closes: Vec<PaperOrderRequest> = staged
            .cache
            .positions
            .iter()
            .filter(|p| p.signed_qty_units != 0)
            .map(|p| {
                let side = if p.signed_qty_units > 0 {
                    PaperOrderSide::Sell
                } else {
                    PaperOrderSide::Buy
                };
                PaperOrderRequest::market(p.instrument, side, p.abs_qty)
                    .with_reduce_only(true)
                    .with_time_in_force(PaperTimeInForce::GoodTilCancelled)
                    .with_client_tag("flatten")
            })
            .collect();
        let count = closes.len();
        for request in closes {
            staged.submit_order_internal(request, as_of, None, None, SubmitIntent::EXIT)?;
        }
        *self = staged;
        Ok(count)
    }

    /// Closes what the risk limits call for, as of the latest quote. When a
    /// daily lock flattens positions, every open position is closed. Otherwise
    /// each position past its own loss or profit limit is closed, and then
    /// paused for `position_pause_ms` when that is set. Returns the number of
    /// closing orders submitted. An instrument with a working risk exit is
    /// left alone until that order fills or is cancelled.
    pub fn enforce_risk_exits(&mut self, as_of: UnixMs) -> Result<usize, PaperError> {
        let limits = self.config.risk;
        let position_limits =
            limits.max_position_loss_cents.is_some() || limits.max_position_profit_cents.is_some();
        let open: Vec<PaperPosition> = self
            .cache
            .positions
            .iter()
            .filter(|p| p.signed_qty_units != 0)
            .cloned()
            .collect();
        if open.is_empty() || (!position_limits && !limits.flatten_on_lock) {
            return Ok(0);
        }
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }

        let risk = self.risk_at(as_of);
        let daily_lock = risk.locks.iter().any(|lock| {
            lock.is_active(as_of)
                && matches!(
                    lock.reason,
                    RiskLockReason::DailyLoss
                        | RiskLockReason::DailyProfit
                        | RiskLockReason::TrailingLoss
                )
        });
        // Each target carries the pause detail when a position limit closes it.
        let targets: Vec<(PaperPosition, Option<String>)> = if limits.flatten_on_lock && daily_lock
        {
            open.into_iter().map(|p| (p, None)).collect()
        } else {
            open.into_iter()
                .filter_map(|p| {
                    let pnl = p.unrealized_pnl_cents;
                    let which = if limits
                        .max_position_loss_cents
                        .is_some_and(|max| pnl <= -max)
                    {
                        "loss"
                    } else if limits
                        .max_position_profit_cents
                        .is_some_and(|max| pnl >= max)
                    {
                        "profit"
                    } else {
                        return None;
                    };
                    let detail = format!(
                        "{} closed at its position {which} limit, open P&L {}{}",
                        p.instrument,
                        if pnl < 0 { "-" } else { "" },
                        crate::risk::dollars(pnl.saturating_abs())
                    );
                    Some((p, Some(detail)))
                })
                .collect()
        };

        // Most quotes close nothing, so don't copy the ledger for them.
        if targets.is_empty() {
            return Ok(0);
        }

        let mut staged = self.clone();
        let mut count = 0;
        let mut pauses = Vec::new();
        for (position, pause_detail) in targets {
            let instrument = position.instrument;
            if self.is_fills_frozen(&instrument) {
                continue;
            }
            let exit_working = self.cache.tickets.iter().any(|t| {
                t.instrument == instrument
                    && t.client_tag.as_deref() == Some("risk-exit")
                    && matches!(
                        t.status,
                        PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
                    )
            });
            if exit_working {
                continue;
            }
            staged.try_cancel_instrument(instrument, as_of, "risk exit")?;
            let side = if position.signed_qty_units > 0 {
                PaperOrderSide::Sell
            } else {
                PaperOrderSide::Buy
            };
            let request = PaperOrderRequest::market(instrument, side, position.abs_qty)
                .with_reduce_only(true)
                .with_time_in_force(PaperTimeInForce::GoodTilCancelled)
                .with_client_tag("risk-exit");
            staged.submit_order_internal(request, as_of, None, None, SubmitIntent::EXIT)?;
            count += 1;
            if let (Some(detail), Some(pause_ms)) = (pause_detail, limits.position_pause_ms) {
                pauses.push((pause_ms, detail));
            }
        }
        if count == 0 {
            return Ok(0);
        }
        for (pause_ms, detail) in pauses {
            staged
                .companion
                .risk
                .lock_position_limit(as_of, pause_ms, detail);
        }
        *self = staged;
        Ok(count)
    }

    /// Cancels the working orders of one instrument, protective ones included.
    fn try_cancel_instrument(
        &mut self,
        instrument: InstrumentId,
        as_of: UnixMs,
        reason: &str,
    ) -> Result<usize, PaperError> {
        let orders: Vec<PaperWorkingOrder> = self
            .cache
            .working_orders
            .iter()
            .filter(|o| o.instrument == instrument)
            .cloned()
            .collect();
        if orders.is_empty() {
            return Ok(0);
        }
        let start = self.ledger.entries.len();
        let mut ledger = self.ledger.clone();
        for order in &orders {
            ledger.push(as_of, cancel_event(order, reason));
        }
        let risk = self.risk_at(as_of);
        self.commit(
            ledger,
            None,
            start,
            as_of,
            self.next_order_id,
            self.next_fill_id,
            risk,
        )?;
        Ok(orders.len())
    }

    pub fn companion(&self) -> &PaperCompanionState {
        &self.companion
    }

    pub fn annotations_mut(&mut self) -> &mut JournalAnnotations {
        &mut self.companion.annotations
    }

    /// The cached account summary. Unlike [`Self::summary`] it does not refold
    /// or re-verify the ledger.
    pub fn live_summary(&self) -> &PaperAccountSummary {
        &self.cache.summary
    }

    /// Cached positions; see [`Self::live_summary`].
    pub fn live_positions(&self) -> &[PaperPosition] {
        &self.cache.positions
    }

    /// Cached working orders; see [`Self::live_summary`].
    pub fn live_working_orders(&self) -> &[PaperWorkingOrder] {
        &self.cache.working_orders
    }

    // --- Orders ---

    fn advance_clock(&mut self, as_of: UnixMs) -> Result<(), PaperError> {
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }
        self.clock = as_of;
        Ok(())
    }

    pub fn submit_order(
        &mut self,
        request: PaperOrderRequest,
        as_of: UnixMs,
    ) -> Result<u64, PaperError> {
        refuse_reserved_group(&request)?;
        self.submit_order_internal(request, as_of, None, None, SubmitIntent::ENTRY)
    }

    /// Submits an entry order with a protective stop, a target, or both. Each
    /// fill of the entry creates its own reduce-only children for the filled
    /// quantity, linked one-cancels-other.
    pub fn submit_bracket(
        &mut self,
        entry: PaperOrderRequest,
        stop: Option<Price>,
        target: Option<Price>,
        as_of: UnixMs,
    ) -> Result<u64, PaperError> {
        refuse_reserved_group(&entry)?;
        if entry.reduce_only {
            return Err(PaperError::InvalidOrder(
                "a bracket entry cannot be reduce_only".to_owned(),
            ));
        }
        if stop.is_none() && target.is_none() {
            return Err(PaperError::InvalidOrder(
                "a bracket needs a stop, a target, or both".to_owned(),
            ));
        }
        let intent = SubmitIntent {
            bracket: Some(Bracket { stop, target }),
            exit: false,
        };
        self.submit_order_internal(entry, as_of, None, None, intent)
    }

    /// The order id recorded under an idempotency key, if any. A rejected order
    /// keeps its key, so a retry never submits it again.
    pub fn client_order_id(&self, key: &str) -> Option<u64> {
        self.client_order_keys.get(key).copied()
    }

    /// Submits a client order idempotently using `client_order_key`, persisting
    /// the key in [`PaperClientOrderState`] so retries across restarts return
    /// the existing order without duplicating submissions, fills, or fees.
    pub fn submit_order_idempotent(
        &mut self,
        client_order_key: impl Into<String>,
        request: PaperOrderRequest,
        as_of: UnixMs,
    ) -> Result<PaperIdempotentOrderSubmission, PaperError> {
        let expected = request.clone();
        self.submit_idempotent(
            client_order_key,
            move |_, existing| same_order_request(existing, &expected),
            move |engine| engine.submit_order(request, as_of),
            true,
        )
    }

    /// Idempotent form of [`PaperEngine::submit_bracket`]. A retry must repeat
    /// the same entry request and the same protective prices.
    pub fn submit_bracket_idempotent(
        &mut self,
        client_order_key: impl Into<String>,
        entry: PaperOrderRequest,
        stop: Option<Price>,
        target: Option<Price>,
        as_of: UnixMs,
    ) -> Result<PaperIdempotentOrderSubmission, PaperError> {
        let expected = entry.clone();
        let bracket = Bracket { stop, target };
        self.submit_idempotent(
            client_order_key,
            move |engine, existing| {
                same_order_request(existing, &expected)
                    && engine.cache.brackets.get(&existing.order_id) == Some(&bracket)
            },
            move |engine| engine.submit_bracket(entry, stop, target, as_of),
            true,
        )
    }

    /// Idempotent form of [`PaperEngine::close_position`], submitted as an exit:
    /// size caps, risk locks and the kill switch never stop it. A retry after the
    /// position closed returns the first close instead of failing with
    /// `NoOpenPosition`. A rejected close keeps no key, so the caller may send
    /// the close again.
    pub fn close_position_idempotent(
        &mut self,
        client_order_key: impl Into<String>,
        instrument: InstrumentId,
        as_of: UnixMs,
        client_tag: Option<String>,
    ) -> Result<PaperIdempotentOrderSubmission, PaperError> {
        let expected_tag = client_tag.clone();
        self.submit_idempotent(
            client_order_key,
            move |_, existing| {
                existing.instrument == instrument
                    && existing.reduce_only
                    && existing.client_tag == expected_tag
            },
            move |engine| {
                let request = engine.close_request(instrument, client_tag)?;
                engine.submit_order_internal(request, as_of, None, None, SubmitIntent::EXIT)
            },
            false,
        )
    }

    /// Shared duplicate handling of the idempotent submits. A known key returns
    /// its order after `matches` confirms the request is the same; anything else
    /// is a conflict. A new key is recorded only once `submit` has succeeded, and
    /// a rejected order keeps its key only when `rejected_keeps_key` is set.
    fn submit_idempotent(
        &mut self,
        client_order_key: impl Into<String>,
        matches: impl FnOnce(&Self, &PaperClientOrderRecord) -> bool,
        submit: impl FnOnce(&mut Self) -> Result<u64, PaperError>,
        rejected_keeps_key: bool,
    ) -> Result<PaperIdempotentOrderSubmission, PaperError> {
        let key = client_order_key.into();
        if key.trim().is_empty() {
            return Err(PaperError::InvalidOrder(
                "client_order_key cannot be empty".to_owned(),
            ));
        }
        if let Some(&existing_id) = self.client_order_keys.get(&key) {
            let existing = self.orders.get(&existing_id).ok_or_else(|| {
                PaperError::LedgerIntegrity(format!(
                    "client_order_key {key:?} references missing order_id {existing_id}"
                ))
            })?;
            if !matches(self, existing) {
                return Err(PaperError::LedgerIntegrity(format!(
                    "conflicting order request for duplicate client_order_key {key:?}"
                )));
            }
            return Ok(PaperIdempotentOrderSubmission {
                order_id: existing_id,
                status: PaperIdempotentOrderStatus::DuplicateSuppressed,
            });
        }
        let order_id = submit(self)?;
        let rejected = self
            .orders
            .get(&order_id)
            .is_some_and(|record| record.status == PaperTicketStatus::Rejected);
        if rejected_keeps_key || !rejected {
            self.client_order_keys.insert(key, order_id);
        }
        Ok(PaperIdempotentOrderSubmission {
            order_id,
            status: PaperIdempotentOrderStatus::Submitted,
        })
    }

    pub fn replace_order(
        &mut self,
        order_id: u64,
        replace: PaperOrderReplace,
        as_of: UnixMs,
    ) -> Result<u64, PaperError> {
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }
        let folded = &self.cache;
        let Some(ticket) = folded.tickets.iter().find(|t| t.order_id == order_id) else {
            return Err(PaperError::OrderNotFound(order_id));
        };
        if !matches!(
            ticket.status,
            PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
        ) {
            return Err(PaperError::OrderNotWorking(order_id));
        }
        let Some(wo) = folded
            .working_orders
            .iter()
            .find(|w| w.order_id == order_id)
        else {
            return Err(PaperError::OrderNotWorking(order_id));
        };

        let new_order_type = match (wo.order_type, replace.new_price) {
            (PaperOrderType::Market, Some(_)) => {
                return Err(PaperError::InvalidOrder(
                    "cannot set price when replacing a market order".to_owned(),
                ));
            }
            (PaperOrderType::Market, None) => PaperOrderType::Market,
            (PaperOrderType::Limit { limit_price }, new_px) => PaperOrderType::Limit {
                limit_price: new_px.unwrap_or(limit_price),
            },
            (PaperOrderType::StopMarket { stop_price }, new_px) => PaperOrderType::StopMarket {
                stop_price: new_px.unwrap_or(stop_price),
            },
        };
        let new_qty = replace.new_qty.unwrap_or(wo.remaining_qty);
        let new_req = PaperOrderRequest {
            instrument: wo.instrument,
            side: wo.side,
            order_type: new_order_type,
            qty: new_qty,
            time_in_force: replace.new_time_in_force.unwrap_or(wo.time_in_force),
            reduce_only: wo.reduce_only,
            client_tag: match replace.new_client_tag {
                Some(tag) => tag,
                None => ticket.client_tag.clone(),
            },
            post_only: replace.new_post_only.unwrap_or(wo.post_only),
            oco_group: wo.oco_group.clone(),
        };
        let intent = SubmitIntent {
            bracket: folded.brackets.get(&order_id).copied(),
            exit: folded.is_bracket_child(wo),
        };
        let cancel = (order_id, wo.instrument, wo.remaining_qty, replace.reason);

        self.submit_order_internal(new_req, as_of, Some(order_id), Some(cancel), intent)
    }

    pub fn cancel_and_replace(
        &mut self,
        order_id: u64,
        new_qty: Option<Qty>,
        new_price: Option<Price>,
        as_of: UnixMs,
        reason: impl Into<String>,
    ) -> Result<u64, PaperError> {
        let replace = PaperOrderReplace {
            new_qty,
            new_price,
            new_time_in_force: None,
            new_post_only: None,
            new_client_tag: None,
            reason: reason.into(),
        };
        self.replace_order(order_id, replace, as_of)
    }

    fn submit_order_internal(
        &mut self,
        request: PaperOrderRequest,
        as_of: UnixMs,
        replaces_order_id: Option<u64>,
        cancel_before_replace: Option<(u64, InstrumentId, Qty, String)>,
        intent: SubmitIntent,
    ) -> Result<u64, PaperError> {
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }
        if let Some(cs) = request.instrument.contract_size {
            validate_contract_size(cs.as_f64())?;
        }
        if request.qty.units <= 0 {
            return Err(PaperError::InvalidOrder(
                "order qty must be positive".to_owned(),
            ));
        }
        if request.post_only && !matches!(request.order_type, PaperOrderType::Limit { .. }) {
            return Err(PaperError::InvalidOrder(
                "post_only is only valid for limit orders".to_owned(),
            ));
        }

        let submitted_price = match request.order_type {
            PaperOrderType::Market => {
                let q = self
                    .market_marks
                    .get(&request.instrument)
                    .ok_or(PaperError::NoMarketQuote(request.instrument))?;
                let px = quote_taker_base_price(q, request.side, self.config.spread_bps);
                if px.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "market quote execution price must be positive".to_owned(),
                    ));
                }
                Some(px)
            }
            PaperOrderType::Limit { limit_price } => {
                if limit_price.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "limit price must be positive".to_owned(),
                    ));
                }
                Some(limit_price)
            }
            PaperOrderType::StopMarket { stop_price } => {
                if stop_price.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "stop price must be positive".to_owned(),
                    ));
                }
                Some(stop_price)
            }
        };

        let folded = &self.cache;
        let current_pos = folded
            .positions
            .iter()
            .find(|p| p.instrument == request.instrument);
        let current_signed_qty = current_pos.map_or(0, |p| p.signed_qty_units);
        let current_open_cost = current_pos.map_or(0, |p| p.open_cost_cents);
        let total_open_cost_cents: i64 = folded
            .positions
            .iter()
            .map(|p| p.open_cost_cents)
            .try_fold(0i64, |acc, c| acc.checked_add(c))
            .ok_or_else(|| PaperError::InvalidOrder("open cost sum overflow".to_owned()))?;
        let cash_balance_cents = folded.summary.cash_balance_cents;
        let open_position_count = folded.summary.open_position_count;

        if request.reduce_only && !is_reduce_only_valid(current_signed_qty, request.side) {
            return Err(PaperError::InvalidOrder(
                "reduce_only order requires an opposing open position".to_owned(),
            ));
        }

        let effective_at = as_of.saturating_add(self.config.order_latency_ms);
        let quote = self.market_marks.get(&request.instrument).copied();
        let contract_size = request.instrument.contract_size.map(|cs| cs.as_f64());

        enum SubmitOutcome {
            Fill {
                liquidity: PaperLiquidityRole,
                fill_qty: Qty,
                fill_price: Price,
                notional: i64,
                fee_bps: u32,
                fee_cents: i64,
                transition: FillTransition,
                cancel_remainder: Option<Qty>,
                consume_quote_liq: bool,
            },
            Reject {
                reason: String,
            },
            Cancel {
                reason: String,
            },
            Working,
        }

        let est_price = submitted_price
            .ok_or_else(|| PaperError::InvalidOrder("order has no price".to_owned()))?;
        // Where a market entry is expected to fill, for bracket validation.
        let entry_price = match request.order_type {
            PaperOrderType::Market => apply_slippage(
                est_price,
                request.side,
                self.config.slippage_bps,
                quote.and_then(|q| q.price_step),
            ),
            _ => est_price,
        };
        if let Some(bracket) = intent.bracket {
            bracket.validate(request.side, entry_price)?;
        }

        let risk = self.risk_at(as_of);
        let mut risk_rejection = evaluate_risk_rejection(
            &self.config,
            current_signed_qty,
            total_open_cost_cents,
            cash_balance_cents,
            request.side,
            request.qty,
            est_price,
            request.reduce_only,
            intent.exit,
            contract_size,
        )?;
        let increases = !(request.reduce_only
            || is_strict_reduction(current_signed_qty, request.side, request.qty));
        if risk_rejection.is_none() {
            risk_rejection = evaluate_limit_rejection(&LimitCheck {
                limits: &self.config.risk,
                lock: risk.active_lock(as_of),
                as_of,
                increases,
                current_signed_qty,
                instrument_open_cost_cents: current_open_cost,
                total_open_cost_cents,
                open_positions: open_position_count,
                qty: request.qty,
                price: est_price,
                contract_size,
            })?;
        }
        if risk_rejection.is_none() && increases {
            risk_rejection =
                self.submit_rejection(&request, as_of, effective_at, replaces_order_id.is_some());
        }
        if risk_rejection.is_none()
            && let Some(bracket) = intent.bracket
        {
            risk_rejection = risk_per_trade_rejection(
                &self.config.risk,
                self.cache.summary.equity_cents,
                bracket,
                entry_price,
                request.qty,
                contract_size,
            )?;
        }

        let outcome = if let Some(reason) = risk_rejection {
            SubmitOutcome::Reject { reason }
        } else if effective_at > as_of {
            // Latency prevents immediate matching until `effective_at`.
            SubmitOutcome::Working
        } else if self.is_fills_frozen(&request.instrument) {
            // Feed is gapped or disconnected: freeze all fills.
            match request.time_in_force {
                PaperTimeInForce::ImmediateOrCancel => SubmitOutcome::Cancel {
                    reason: "IOC order frozen: feed gapped or disconnected".to_owned(),
                },
                PaperTimeInForce::FillOrKill => SubmitOutcome::Reject {
                    reason: "FOK order frozen: feed gapped or disconnected".to_owned(),
                },
                PaperTimeInForce::GoodTilCancelled => SubmitOutcome::Working,
            }
        } else if request.post_only
            && let (PaperOrderType::Limit { limit_price }, Some(q)) = (request.order_type, quote)
            && is_post_only_crossing(request.side, limit_price, &q, self.config.spread_bps)
        {
            SubmitOutcome::Reject {
                reason: "post-only order would take liquidity".to_owned(),
            }
        } else if let Some(q) = quote {
            if let Some((fill_price, liquidity)) = evaluate_immediate_fill(
                request.order_type,
                request.side,
                q,
                self.config.spread_bps,
                self.config.slippage_bps,
            ) {
                if fill_price.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "fill price must be positive".to_owned(),
                    ));
                }
                let desired_units = if request.reduce_only {
                    request.qty.units.min(current_signed_qty.abs())
                } else {
                    request.qty.units
                };
                let quote_cap = available_l1_fill_cap(&self.config, &q, request.side);
                let fillable_units = match quote_cap {
                    Some(cap) => desired_units.min(cap.units.max(0)),
                    None => desired_units,
                };
                if request.time_in_force == PaperTimeInForce::FillOrKill
                    && (desired_units == 0 || fillable_units < desired_units)
                {
                    SubmitOutcome::Reject {
                        reason: "FOK order could not fill in full".to_owned(),
                    }
                } else if fillable_units <= 0 {
                    if request.time_in_force == PaperTimeInForce::ImmediateOrCancel {
                        SubmitOutcome::Cancel {
                            reason: "IOC order had zero available liquidity".to_owned(),
                        }
                    } else {
                        SubmitOutcome::Working
                    }
                } else {
                    let fill_qty = Qty::from_units(fillable_units);
                    let notional = notional_cents(fill_price, fill_qty, contract_size)?;
                    let fee_bps = match liquidity {
                        PaperLiquidityRole::Maker => self.config.maker_fee_bps,
                        PaperLiquidityRole::Taker => self.config.taker_fee_bps,
                    };
                    let fee_cents = fee_cents_from_notional(notional, fee_bps)?;
                    let transition = apply_fill_to_position(
                        current_signed_qty,
                        current_open_cost,
                        request.side,
                        fill_qty,
                        notional,
                    )?;
                    let rem_units = request.qty.units - fillable_units;
                    let cancel_remainder = if rem_units > 0
                        && request.time_in_force == PaperTimeInForce::ImmediateOrCancel
                    {
                        Some(Qty::from_units(rem_units))
                    } else {
                        None
                    };
                    SubmitOutcome::Fill {
                        liquidity,
                        fill_qty,
                        fill_price,
                        notional,
                        fee_bps,
                        fee_cents,
                        transition,
                        cancel_remainder,
                        consume_quote_liq: true,
                    }
                }
            } else {
                match request.time_in_force {
                    PaperTimeInForce::ImmediateOrCancel => SubmitOutcome::Cancel {
                        reason: "IOC order did not immediately fill".to_owned(),
                    },
                    PaperTimeInForce::FillOrKill => SubmitOutcome::Reject {
                        reason: "FOK order could not fill in full".to_owned(),
                    },
                    PaperTimeInForce::GoodTilCancelled => SubmitOutcome::Working,
                }
            }
        } else {
            match request.time_in_force {
                PaperTimeInForce::ImmediateOrCancel => SubmitOutcome::Cancel {
                    reason: "IOC order had no simulated quote".to_owned(),
                },
                PaperTimeInForce::FillOrKill => SubmitOutcome::Reject {
                    reason: "FOK order had no simulated quote".to_owned(),
                },
                PaperTimeInForce::GoodTilCancelled => SubmitOutcome::Working,
            }
        };

        // Accepted resting without a match test: the first usable quote tests it.
        let untested = matches!(request.order_type, PaperOrderType::Limit { .. })
            && request.time_in_force == PaperTimeInForce::GoodTilCancelled
            && (effective_at > as_of
                || self.is_fills_frozen(&request.instrument)
                || quote.is_none())
            && matches!(outcome, SubmitOutcome::Working);

        // Commit state only after all validation, folding, and arithmetic succeed.
        let start = self.ledger.entries.len();
        let mut staged_ledger = self.ledger.clone();
        let mut staged_marks = self.market_marks.clone();
        let order_id = self.next_order_id;
        let mut next_fill_id = self.next_fill_id;

        if let Some((old_id, old_inst, old_rem_qty, cancel_reason)) = cancel_before_replace {
            staged_ledger.push(
                as_of,
                PaperLedgerEventKind::OrderCancelled {
                    order_id: old_id,
                    instrument: old_inst,
                    cancelled_qty: old_rem_qty,
                    reason: cancel_reason,
                },
            );
        }

        staged_ledger.push(
            as_of,
            PaperLedgerEventKind::OrderSubmitted {
                order_id,
                instrument: request.instrument,
                side: request.side,
                order_type: request.order_type,
                qty: request.qty,
                time_in_force: request.time_in_force,
                reduce_only: request.reduce_only,
                submitted_price,
                client_tag: request.client_tag.clone(),
                effective_at: Some(effective_at),
                post_only: request.post_only,
                oco_group: request.oco_group.clone(),
                replaces_order_id,
            },
        );
        if let Some(bracket) = intent.bracket {
            staged_ledger.push(
                as_of,
                PaperLedgerEventKind::BracketAttached {
                    parent_order_id: order_id,
                    stop_price: bracket.stop,
                    target_price: bracket.target,
                },
            );
        }

        match outcome {
            SubmitOutcome::Fill {
                liquidity,
                fill_qty,
                fill_price,
                notional,
                fee_bps,
                fee_cents,
                transition,
                cancel_remainder,
                consume_quote_liq,
            } => {
                let fill_id = next_fill_id;
                next_fill_id = next_fill_id.saturating_add(1);
                staged_ledger.push(
                    as_of,
                    PaperLedgerEventKind::OrderFilled {
                        order_id,
                        fill_id,
                        instrument: request.instrument,
                        side: request.side,
                        liquidity,
                        fill_qty,
                        fill_price,
                        notional_cents: notional,
                        fee_bps,
                        fee_cents,
                        gross_realized_pnl_cents: transition.gross_realized_pnl_cents,
                        position_effect: transition.effect,
                        delivery_key: None,
                    },
                );
                if let Some(rem) = cancel_remainder {
                    staged_ledger.push(
                        as_of,
                        PaperLedgerEventKind::OrderCancelled {
                            order_id,
                            instrument: request.instrument,
                            cancelled_qty: rem,
                            reason: "IOC order unfilled remainder cancelled".to_owned(),
                        },
                    );
                }
                if consume_quote_liq && let Some(mark) = staged_marks.get_mut(&request.instrument) {
                    consume_quote_side_liquidity(mark, request.side, fill_qty);
                }
                if fill_qty == request.qty
                    && let Some(ref group) = request.oco_group
                {
                    for wo in &self.cache.working_orders {
                        if wo.instrument == request.instrument
                            && Some(wo.order_id) != replaces_order_id
                            && wo.oco_group.as_deref() == Some(group.as_str())
                        {
                            staged_ledger.push(as_of, cancel_event(wo, "OCO sibling filled"));
                        }
                    }
                }
            }
            SubmitOutcome::Reject { reason } => {
                staged_ledger.push(
                    as_of,
                    PaperLedgerEventKind::OrderRejected {
                        order_id,
                        instrument: request.instrument,
                        reason,
                    },
                );
            }
            SubmitOutcome::Cancel { reason } => {
                staged_ledger.push(
                    as_of,
                    PaperLedgerEventKind::OrderCancelled {
                        order_id,
                        instrument: request.instrument,
                        cancelled_qty: request.qty,
                        reason,
                    },
                );
            }
            SubmitOutcome::Working => {}
        }

        self.commit(
            staged_ledger,
            Some(staged_marks),
            start,
            as_of,
            order_id.saturating_add(1),
            next_fill_id,
            risk,
        )?;
        if untested {
            self.arrival_untested.insert(order_id);
        }

        Ok(order_id)
    }

    /// Checks that apply only when an exposure-increasing order is submitted:
    /// stale feed, duplicate and displayed liquidity.
    fn submit_rejection(
        &self,
        request: &PaperOrderRequest,
        as_of: UnixMs,
        effective_at: UnixMs,
        is_replacement: bool,
    ) -> Option<String> {
        let limits = &self.config.risk;
        let quote = self.market_marks.get(&request.instrument).copied();
        if let Some(max_age) = limits.max_quote_age_ms {
            match quote {
                None => return Some("stale market data: no quote".to_owned()),
                Some(q) => {
                    let age = as_of.saturating_diff(q.as_of);
                    if age > max_age {
                        return Some(format!(
                            "stale market data: quote is {age} ms old, limit {max_age} ms"
                        ));
                    }
                }
            }
        }
        if let Some(window) = limits.duplicate_window_ms
            && !is_replacement
            && self.cache.tickets.iter().any(|t| {
                t.instrument == request.instrument
                    && t.side == request.side
                    && t.order_type == request.order_type
                    && t.submitted_qty == request.qty
                    && t.status != PaperTicketStatus::Rejected
                    && as_of.saturating_diff(t.submitted_at) <= window
                    && !t
                        .oco_group
                        .as_deref()
                        .is_some_and(|g| g.starts_with(BRACKET_GROUP_PREFIX))
            })
        {
            return Some(format!("duplicate order within {window} ms"));
        }
        if limits.require_displayed_liquidity {
            let immediate = if effective_at > as_of {
                None
            } else {
                quote.and_then(|q| {
                    evaluate_immediate_fill(
                        request.order_type,
                        request.side,
                        q,
                        self.config.spread_bps,
                        self.config.slippage_bps,
                    )
                })
            };
            let taker = request.order_type == PaperOrderType::Market
                || matches!(immediate, Some((_, PaperLiquidityRole::Taker)));
            if taker {
                let displayed = quote.and_then(|q| match request.side {
                    PaperOrderSide::Buy => q.available_ask_qty,
                    PaperOrderSide::Sell => q.available_bid_qty,
                });
                match displayed {
                    None => return Some("displayed liquidity is unknown".to_owned()),
                    Some(shown) if shown < request.qty => {
                        return Some(format!(
                            "displayed liquidity {} is smaller than the order {}",
                            shown.units, request.qty.units
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
        None
    }

    pub fn cancel_order(
        &mut self,
        order_id: u64,
        as_of: UnixMs,
        reason: impl Into<String>,
    ) -> Result<(), PaperError> {
        if as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: as_of,
            });
        }
        let folded = &self.cache;
        let Some(ticket) = folded.tickets.iter().find(|t| t.order_id == order_id) else {
            return Err(PaperError::OrderNotFound(order_id));
        };
        if !matches!(
            ticket.status,
            PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
        ) {
            return Err(PaperError::OrderNotWorking(order_id));
        }
        let start = self.ledger.entries.len();
        let mut staged_ledger = self.ledger.clone();
        staged_ledger.push(
            as_of,
            PaperLedgerEventKind::OrderCancelled {
                order_id,
                instrument: ticket.instrument,
                cancelled_qty: ticket.remaining_qty,
                reason: reason.into(),
            },
        );
        let risk = self.risk_at(as_of);
        self.commit(
            staged_ledger,
            None,
            start,
            as_of,
            self.next_order_id,
            self.next_fill_id,
            risk,
        )
    }

    /// Delivers a simulated fill with duplicate-fill suppression across partial
    /// fill, cancel-remainder, and restart sequences.
    pub fn deliver_fill(
        &mut self,
        delivery: PaperFillDelivery,
    ) -> Result<PaperFillDeliveryOutcome, PaperError> {
        if delivery.external_fill_id.trim().is_empty() {
            return Err(PaperError::InvalidOrder(
                "external_fill_id cannot be empty".to_owned(),
            ));
        }
        if delivery.fill_qty.units <= 0 || delivery.fill_price.units <= 0 {
            return Err(PaperError::InvalidOrder(
                "fill_qty and fill_price must be positive".to_owned(),
            ));
        }
        if let Some(cs) = delivery.instrument.contract_size {
            validate_contract_size(cs.as_f64())?;
        }

        if let Some(fid) = delivery.source_fill_id
            && let Some(existing) = self.applied_fills_by_id.get(&fid)
        {
            check_applied_fill_matches_delivery(existing, &delivery)?;
            self.suppressed_duplicate_fills = self.suppressed_duplicate_fills.saturating_add(1);
            return Ok(PaperFillDeliveryOutcome::SuppressedDuplicate {
                order_id: existing.order_id,
                fill_id: existing.fill_id,
                external_fill_id: delivery.external_fill_id,
            });
        }
        if let Some(existing) = self.applied_fills_by_key.get(&delivery.external_fill_id) {
            check_applied_fill_matches_delivery(existing, &delivery)?;
            self.suppressed_duplicate_fills = self.suppressed_duplicate_fills.saturating_add(1);
            return Ok(PaperFillDeliveryOutcome::SuppressedDuplicate {
                order_id: existing.order_id,
                fill_id: existing.fill_id,
                external_fill_id: delivery.external_fill_id,
            });
        }

        self.apply_new_fill_delivery(delivery, None)
    }

    /// Replays a ledger `OrderFilled` entry idempotently, suppressing duplicate
    /// fill deliveries while keeping positions and fees reconciled once.
    pub fn replay_fill_entry(
        &mut self,
        entry: &PaperLedgerEntry,
    ) -> Result<PaperFillDeliveryOutcome, PaperError> {
        let PaperLedgerEventKind::OrderFilled {
            order_id,
            fill_id,
            instrument,
            side,
            liquidity,
            fill_qty,
            fill_price,
            notional_cents: expected_notional,
            fee_bps: expected_fee_bps,
            fee_cents: expected_fee_cents,
            gross_realized_pnl_cents: expected_gross,
            position_effect: expected_effect,
            delivery_key,
        } = &entry.kind
        else {
            return Err(PaperError::InvalidOrder(
                "expected OrderFilled ledger entry".to_owned(),
            ));
        };

        let delivery = PaperFillDelivery::from_ledger_entry(entry)?;
        if let Some(existing) = self.applied_fills_by_id.get(fill_id) {
            check_applied_fill_matches_delivery(existing, &delivery)?;
            check_eq_i128(
                "replay_fill.notional_cents",
                i128::from(existing.notional_cents),
                i128::from(*expected_notional),
            )?;
            check_eq_i128(
                "replay_fill.fee_cents",
                i128::from(existing.fee_cents),
                i128::from(*expected_fee_cents),
            )?;
            self.suppressed_duplicate_fills = self.suppressed_duplicate_fills.saturating_add(1);
            return Ok(PaperFillDeliveryOutcome::SuppressedDuplicate {
                order_id: *order_id,
                fill_id: *fill_id,
                external_fill_id: delivery.external_fill_id,
            });
        }
        if let Some(key) = delivery_key
            && let Some(existing) = self.applied_fills_by_key.get(key)
        {
            check_applied_fill_matches_delivery(existing, &delivery)?;
            self.suppressed_duplicate_fills = self.suppressed_duplicate_fills.saturating_add(1);
            return Ok(PaperFillDeliveryOutcome::SuppressedDuplicate {
                order_id: existing.order_id,
                fill_id: existing.fill_id,
                external_fill_id: key.clone(),
            });
        }

        let _ = (instrument, side, liquidity, fill_qty, fill_price);
        self.apply_new_fill_delivery(
            delivery,
            Some((
                *fill_id,
                *expected_notional,
                *expected_fee_bps,
                *expected_fee_cents,
                *expected_gross,
                *expected_effect,
                delivery_key.clone(),
            )),
        )
    }

    #[allow(clippy::type_complexity)]
    fn apply_new_fill_delivery(
        &mut self,
        delivery: PaperFillDelivery,
        expected_entry_fields: Option<(
            u64,
            i64,
            u32,
            i64,
            i64,
            PaperPositionEffect,
            Option<String>,
        )>,
    ) -> Result<PaperFillDeliveryOutcome, PaperError> {
        if delivery.timestamp < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: delivery.timestamp,
            });
        }

        let folded = &self.cache;
        let Some(ticket) = folded
            .tickets
            .iter()
            .find(|t| t.order_id == delivery.order_id)
        else {
            return Err(PaperError::OrderNotFound(delivery.order_id));
        };
        if !matches!(
            ticket.status,
            PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
        ) {
            return Err(PaperError::OrderNotWorking(delivery.order_id));
        }
        if ticket.instrument != delivery.instrument {
            return Err(PaperError::InvalidOrder(format!(
                "fill delivery instrument mismatch for order {}",
                delivery.order_id
            )));
        }
        if ticket.side != delivery.side {
            return Err(PaperError::InvalidOrder(format!(
                "fill delivery side mismatch for order {}",
                delivery.order_id
            )));
        }
        if delivery.timestamp < ticket.effective_at {
            return Err(PaperError::InvalidOrder(format!(
                "fill delivery for order {} at {} precedes effective_at {}",
                delivery.order_id, delivery.timestamp, ticket.effective_at
            )));
        }
        if delivery.fill_qty.units > ticket.remaining_qty.units {
            return Err(PaperError::InvalidOrder(format!(
                "fill_qty {} exceeds order {} remaining_qty {}",
                delivery.fill_qty.units, delivery.order_id, ticket.remaining_qty.units
            )));
        }

        let wo = folded
            .working_orders
            .iter()
            .find(|w| w.order_id == delivery.order_id)
            .ok_or(PaperError::OrderNotWorking(delivery.order_id))?;

        let current_pos = folded
            .positions
            .iter()
            .find(|p| p.instrument == delivery.instrument);
        let current_signed_qty = current_pos.map_or(0, |p| p.signed_qty_units);
        let current_open_cost = current_pos.map_or(0, |p| p.open_cost_cents);
        let total_open_cost: i64 = folded
            .positions
            .iter()
            .map(|p| p.open_cost_cents)
            .try_fold(0i64, |acc, c| acc.checked_add(c))
            .ok_or_else(|| PaperError::InvalidOrder("open cost sum overflow".to_owned()))?;
        let contract_size = delivery.instrument.contract_size.map(|cs| cs.as_f64());

        if let Some(reason) = evaluate_risk_rejection(
            &self.config,
            current_signed_qty,
            total_open_cost,
            folded.summary.cash_balance_cents,
            delivery.side,
            delivery.fill_qty,
            delivery.fill_price,
            wo.reduce_only,
            folded.is_bracket_child(wo),
            contract_size,
        )? {
            return Err(PaperError::InvalidOrder(reason));
        }
        let risk = self.risk_at(delivery.timestamp);
        if let Some(reason) = evaluate_limit_rejection(&LimitCheck {
            limits: &self.config.risk,
            lock: risk.active_lock(delivery.timestamp),
            as_of: delivery.timestamp,
            increases: !(wo.reduce_only
                || is_strict_reduction(current_signed_qty, delivery.side, delivery.fill_qty)),
            current_signed_qty,
            instrument_open_cost_cents: current_open_cost,
            total_open_cost_cents: total_open_cost,
            open_positions: folded.summary.open_position_count,
            qty: delivery.fill_qty,
            price: delivery.fill_price,
            contract_size,
        })? {
            return Err(PaperError::InvalidOrder(reason));
        }

        let notional = notional_cents(delivery.fill_price, delivery.fill_qty, contract_size)?;
        let fee_bps = match delivery.liquidity {
            PaperLiquidityRole::Maker => self.config.maker_fee_bps,
            PaperLiquidityRole::Taker => self.config.taker_fee_bps,
        };
        let fee_cents = fee_cents_from_notional(notional, fee_bps)?;
        let transition = apply_fill_to_position(
            current_signed_qty,
            current_open_cost,
            delivery.side,
            delivery.fill_qty,
            notional,
        )?;
        if wo.reduce_only
            && !matches!(
                transition.effect,
                PaperPositionEffect::Reduce | PaperPositionEffect::Close
            )
        {
            return Err(PaperError::InvalidOrder(format!(
                "reduce_only order {} cannot {:?}",
                delivery.order_id, transition.effect
            )));
        }

        let (fill_id, event_delivery_key) = if let Some((
            exp_fill_id,
            exp_notional,
            exp_fee_bps,
            exp_fee_cents,
            exp_gross,
            exp_effect,
            exp_deliv_key,
        )) = expected_entry_fields
        {
            check_eq_i128(
                "replay_fill.notional_cents",
                i128::from(notional),
                i128::from(exp_notional),
            )?;
            check_eq_i128(
                "replay_fill.fee_bps",
                i128::from(fee_bps),
                i128::from(exp_fee_bps),
            )?;
            check_eq_i128(
                "replay_fill.fee_cents",
                i128::from(fee_cents),
                i128::from(exp_fee_cents),
            )?;
            check_eq_i128(
                "replay_fill.gross_realized_pnl_cents",
                i128::from(transition.gross_realized_pnl_cents),
                i128::from(exp_gross),
            )?;
            if transition.effect != exp_effect {
                return Err(PaperError::ReconciliationMismatch {
                    field: "replay_fill.position_effect".to_owned(),
                    expected: transition.effect as i128,
                    actual: exp_effect as i128,
                });
            }
            if exp_fill_id < self.next_fill_id {
                return Err(PaperError::LedgerIntegrity(format!(
                    "fill_id regression: {} < next_fill_id {}",
                    exp_fill_id, self.next_fill_id
                )));
            }
            (exp_fill_id, exp_deliv_key)
        } else {
            (self.next_fill_id, Some(delivery.external_fill_id))
        };

        let start = self.ledger.entries.len();
        let mut staged_ledger = self.ledger.clone();
        let entry = staged_ledger.push(
            delivery.timestamp,
            PaperLedgerEventKind::OrderFilled {
                order_id: delivery.order_id,
                fill_id,
                instrument: delivery.instrument,
                side: delivery.side,
                liquidity: delivery.liquidity,
                fill_qty: delivery.fill_qty,
                fill_price: delivery.fill_price,
                notional_cents: notional,
                fee_bps,
                fee_cents,
                gross_realized_pnl_cents: transition.gross_realized_pnl_cents,
                position_effect: transition.effect,
                delivery_key: event_delivery_key,
            },
        );

        if delivery.fill_qty == ticket.remaining_qty
            && let Some(ref group) = wo.oco_group
        {
            for sibling in &folded.working_orders {
                if sibling.instrument == delivery.instrument
                    && sibling.order_id != delivery.order_id
                    && sibling.oco_group.as_deref() == Some(group.as_str())
                {
                    staged_ledger.push(
                        delivery.timestamp,
                        cancel_event(sibling, "OCO sibling filled"),
                    );
                }
            }
        }

        self.commit(
            staged_ledger,
            None,
            start,
            delivery.timestamp,
            self.next_order_id,
            fill_id.saturating_add(1),
            risk,
        )?;
        Ok(PaperFillDeliveryOutcome::Applied {
            entry: Box::new(entry),
            fill_id,
        })
    }

    pub fn close_position(
        &mut self,
        instrument: InstrumentId,
        as_of: UnixMs,
        client_tag: Option<String>,
    ) -> Result<u64, PaperError> {
        let request = self.close_request(instrument, client_tag)?;
        self.submit_order(request, as_of)
    }

    /// The reduce-only market order that closes the open position in `instrument`.
    fn close_request(
        &self,
        instrument: InstrumentId,
        client_tag: Option<String>,
    ) -> Result<PaperOrderRequest, PaperError> {
        let pos = self
            .cache
            .positions
            .iter()
            .find(|p| p.instrument == instrument)
            .filter(|p| p.side != PaperPositionSide::Flat && p.abs_qty.units > 0)
            .ok_or(PaperError::NoOpenPosition(instrument))?;

        let close_side = match pos.side {
            PaperPositionSide::Long => PaperOrderSide::Sell,
            PaperPositionSide::Short => PaperOrderSide::Buy,
            PaperPositionSide::Flat => return Err(PaperError::NoOpenPosition(instrument)),
        };

        let mut req =
            PaperOrderRequest::market(instrument, close_side, pos.abs_qty).with_reduce_only(true);
        if let Some(tag) = client_tag {
            req = req.with_client_tag(tag);
        }
        Ok(req)
    }

    /// The price a market entry's size cap is checked with: the taker price on
    /// `side` at the last quote, or the slipped price when that is higher, so a
    /// size chosen on it never exceeds the cap. `None` without a quote.
    pub fn market_entry_price(
        &self,
        instrument: InstrumentId,
        side: PaperOrderSide,
    ) -> Option<Price> {
        let quote = self.market_marks.get(&instrument)?;
        let taker = quote_taker_base_price(quote, side, self.config.spread_bps);
        let slipped = apply_slippage(taker, side, self.config.slippage_bps, quote.price_step);
        Some(taker.max(slipped))
    }

    pub fn on_market_quote(
        &mut self,
        quote: PaperMarketQuote,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        self.apply_quote(quote, None, None)
    }

    /// Updates feed coverage for `quote.instrument` and processes the quote.
    /// When `coverage` is [`UpdateCoverage::Gapped`] (or the feed is
    /// disconnected), all simulated fills are frozen.
    pub fn on_market_quote_with_coverage(
        &mut self,
        quote: PaperMarketQuote,
        coverage: UpdateCoverage,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        self.set_feed_coverage(quote.instrument, coverage);
        self.on_market_quote(quote)
    }

    /// `bar_start` is when the range in a bar quote began, if known.
    /// `queue_fills` are quantities that trades filled in resting limit orders:
    /// then only those orders are evaluated and `quote` is the last known one.
    fn apply_quote(
        &mut self,
        mut quote: PaperMarketQuote,
        bar_start: Option<UnixMs>,
        queue_fills: Option<&BTreeMap<u64, i64>>,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        if quote.as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: quote.as_of,
            });
        }
        if let Some(cs) = quote.instrument.contract_size {
            validate_contract_size(cs.as_f64())?;
        }
        if quote.mark.units <= 0 {
            return Err(PaperError::InvalidOrder(
                "market quote mark price must be positive".to_owned(),
            ));
        }

        if self.is_fills_frozen(&quote.instrument) {
            let remark = self.cache.plan_remark(&quote)?;
            self.market_marks.insert(quote.instrument, quote);
            self.clock = self.clock.max(quote.as_of);
            self.companion
                .risk
                .observe(&self.config.risk, quote.as_of, remark.equity_cents);
            self.cache.apply_remark(remark);
            return Ok(Vec::new());
        }

        let mut bar_start = bar_start;
        let mut first_quote = false;
        if queue_fills.is_none()
            && let Some(resume) = self.feed_resumes.get(&quote.instrument).copied()
        {
            first_quote = resume.first_quote;
            if bar_start.is_some_and(|start| start < resume.at) {
                // A bar that began in the gap has a range the gap may have made up.
                quote.bar_high = None;
                quote.bar_low = None;
                quote.bar_volume = None;
                bar_start = None;
            }
        }

        let prior_quote = self.market_marks.get(&quote.instrument).copied();
        if queue_fills.is_some() {
            // The range of an old bar says nothing about now.
            quote.bar_high = None;
            quote.bar_low = None;
        }
        let remark = self.cache.plan_remark(&quote)?;
        let folded = &self.cache;
        let mut current_pos = folded
            .positions
            .iter()
            .find(|p| p.instrument == quote.instrument)
            .map(|p| (p.signed_qty_units, p.open_cost_cents))
            .unwrap_or((0, 0));
        let other_open_cost_cents: i64 = folded
            .positions
            .iter()
            .filter(|p| p.instrument != quote.instrument)
            .map(|p| p.open_cost_cents)
            .try_fold(0i64, |acc, c| acc.checked_add(c))
            .ok_or_else(|| PaperError::InvalidOrder("open cost sum overflow".to_owned()))?;
        let other_open_positions =
            folded.summary.open_position_count - usize::from(current_pos.0 != 0);
        let other_unrealized_cents = remark.unrealized_excluding_instrument;
        let mut running_cash_balance_cents = folded.summary.cash_balance_cents;
        // Locks reflect equity at this quote before anything fills on it.
        let mut risk = self.companion.risk.clone();
        risk.observe(&self.config.risk, quote.as_of, remark.equity_cents);

        let mut touch_no_fill_delta = 0u64;
        let mut eligible_orders: Vec<PaperWorkingOrder> = Vec::new();
        for order in &folded.working_orders {
            if order.instrument == quote.instrument && quote.as_of >= order.effective_at {
                eligible_orders.push(order.clone());
            }
        }

        enum PlannedOrderEval {
            Reject {
                order: PaperWorkingOrder,
                reason: String,
            },
            Cancel {
                order: PaperWorkingOrder,
                reason: String,
            },
        }

        let mut triggered_fills: Vec<TriggeredOrder> = Vec::new();
        let mut non_fill_actions: Vec<PlannedOrderEval> = Vec::new();
        let mut consumed_untested: Vec<u64> = Vec::new();

        // A bar that began before an order existed may have reached its high or
        // low before it too, so that order only sees the bar's latest price.
        let latest_only = PaperMarketQuote {
            bar_high: quote.bar_high.and(quote.last.or(Some(quote.mark))),
            bar_low: quote.bar_low.and(quote.last.or(Some(quote.mark))),
            ..quote
        };

        for order in &eligible_orders {
            if let Some(fills) = queue_fills {
                if let Some(&units) = fills.get(&order.order_id)
                    && let PaperOrderType::Limit { limit_price } = order.order_type
                {
                    triggered_fills.push(TriggeredOrder {
                        order: order.clone(),
                        fill_price: limit_price,
                        liquidity: PaperLiquidityRole::Maker,
                        queue_units: Some(units),
                    });
                }
                continue;
            }
            let quote = if bar_start.is_some_and(|start| order.effective_at > start) {
                latest_only
            } else {
                quote
            };
            if let PaperOrderType::Limit { limit_price } = order.order_type
                && is_limit_touch_without_fill(order.side, limit_price, quote)
            {
                touch_no_fill_delta = touch_no_fill_delta.saturating_add(1);
            }

            if order.post_only
                && let PaperOrderType::Limit { limit_price } = order.order_type
                && is_post_only_crossing(order.side, limit_price, &quote, self.config.spread_bps)
            {
                non_fill_actions.push(PlannedOrderEval::Reject {
                    order: order.clone(),
                    reason: "post-only order would take liquidity".to_owned(),
                });
                continue;
            }

            // An order accepted without a match test gets the taker rule once.
            // The caps applied when it fills are the same as for resting fills.
            let first_usable = self.arrival_untested.contains(&order.order_id);
            if first_usable {
                consumed_untested.push(order.order_id);
            }
            let taker = match order.order_type {
                PaperOrderType::Limit { .. } if first_usable => evaluate_immediate_fill(
                    order.order_type,
                    order.side,
                    quote,
                    self.config.spread_bps,
                    self.config.slippage_bps,
                ),
                _ => None,
            };
            // A stop the market jumped over fills at the price after the gap.
            let fill_quote = match order.order_type {
                PaperOrderType::StopMarket { .. }
                    if first_quote
                        && quote.bid.is_none()
                        && quote.ask.is_none()
                        && quote.last.is_some() =>
                {
                    PaperMarketQuote {
                        bid: quote.last,
                        ask: quote.last,
                        ..quote
                    }
                }
                _ => quote,
            };

            if let Some((fill_price, liquidity)) = taker.or_else(|| {
                evaluate_resting_fill(
                    order.order_type,
                    order.side,
                    fill_quote,
                    self.config.spread_bps,
                    self.config.slippage_bps,
                )
            }) {
                triggered_fills.push(TriggeredOrder {
                    order: order.clone(),
                    fill_price,
                    liquidity,
                    queue_units: None,
                });
            } else {
                match order.time_in_force {
                    PaperTimeInForce::ImmediateOrCancel => {
                        non_fill_actions.push(PlannedOrderEval::Cancel {
                            order: order.clone(),
                            reason: "IOC order did not immediately fill".to_owned(),
                        });
                    }
                    PaperTimeInForce::FillOrKill => {
                        non_fill_actions.push(PlannedOrderEval::Reject {
                            order: order.clone(),
                            reason: "FOK order could not fill in full".to_owned(),
                        });
                    }
                    PaperTimeInForce::GoodTilCancelled => {}
                }
            }
        }

        let mut planned_events = Vec::new();
        let is_bar = quote.bar_high.is_some() || quote.bar_low.is_some();
        let mut cancel_all_triggered = false;

        if is_bar && detect_bar_ambiguity(&triggered_fills, current_pos.0) {
            let bar_high = quote.bar_high.or(quote.last).unwrap_or(quote.mark);
            let bar_low = quote.bar_low.or(quote.last).unwrap_or(quote.mark);
            let (bar_low, bar_high) = if bar_low <= bar_high {
                (bar_low, bar_high)
            } else {
                (bar_high, bar_low)
            };
            let competing_order_ids: Vec<u64> =
                triggered_fills.iter().map(|t| t.order.order_id).collect();

            match self.config.ambiguous_bar_tie_break {
                PaperBarTieBreak::RejectBarOnAmbiguity => {
                    return Err(PaperError::AmbiguousBar {
                        instrument: quote.instrument,
                        tie_break: PaperBarTieBreak::RejectBarOnAmbiguity,
                    });
                }
                PaperBarTieBreak::CancelAmbiguousExits => {
                    planned_events.push(PaperLedgerEventKind::AmbiguousBarEvaluated {
                        instrument: quote.instrument,
                        bar_high,
                        bar_low,
                        tie_break: PaperBarTieBreak::CancelAmbiguousExits,
                        competing_order_ids,
                        resolved_order_id: None,
                    });
                    cancel_all_triggered = true;
                }
                PaperBarTieBreak::StopFirstPessimistic => {
                    sort_triggered_orders_pessimistic(&mut triggered_fills, current_pos.0);
                    let resolved = triggered_fills.first().map(|t| t.order.order_id);
                    planned_events.push(PaperLedgerEventKind::AmbiguousBarEvaluated {
                        instrument: quote.instrument,
                        bar_high,
                        bar_low,
                        tie_break: PaperBarTieBreak::StopFirstPessimistic,
                        competing_order_ids,
                        resolved_order_id: resolved,
                    });
                }
            }
        }

        let mut planned_next_fill_id = self.next_fill_id;
        let mut rem_bid_qty = quote.available_bid_qty.map(|q| q.units.max(0));
        let mut rem_ask_qty = quote.available_ask_qty.map(|q| q.units.max(0));
        let mut rem_bar_cap = bar_fill_cap(&self.config, &quote)?.map(|q| q.units.max(0));
        let mut rem_quote_cap = self.config.max_fill_qty_per_quote.map(|q| q.units.max(0));
        let mut completed_oco_groups: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut processed_order_ids: std::collections::BTreeSet<u64> =
            std::collections::BTreeSet::new();
        // Set once a fill on this quote leaves the position flat or reversed.
        let mut position_reset = false;
        let mut bracket_filled: BTreeMap<String, i64> = BTreeMap::new();

        if cancel_all_triggered {
            for trig in triggered_fills {
                processed_order_ids.insert(trig.order.order_id);
                planned_events.push(PaperLedgerEventKind::OrderCancelled {
                    order_id: trig.order.order_id,
                    instrument: trig.order.instrument,
                    cancelled_qty: trig.order.remaining_qty,
                    reason: "ambiguous bar simultaneous exits cancelled".to_owned(),
                });
            }
        } else {
            for trig in triggered_fills {
                let order = trig.order;
                processed_order_ids.insert(order.order_id);

                if let Some(ref group) = order.oco_group
                    && completed_oco_groups.contains(group)
                {
                    planned_events.push(PaperLedgerEventKind::OrderCancelled {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        cancelled_qty: order.remaining_qty,
                        reason: "OCO sibling filled".to_owned(),
                    });
                    continue;
                }

                let fill_price = trig.fill_price;
                let liquidity = trig.liquidity;
                if fill_price.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "fill price must be positive".to_owned(),
                    ));
                }

                let bracket_child = self.cache.is_bracket_child(&order);
                if bracket_child && position_reset {
                    planned_events.push(cancel_event(&order, "position closed"));
                    continue;
                }
                // A sibling filled earlier on this quote leaves less to protect.
                let sibling_filled = order
                    .oco_group
                    .as_ref()
                    .and_then(|g| bracket_filled.get(g))
                    .copied()
                    .unwrap_or(0);
                let protect_units = order.remaining_qty.units - sibling_filled;
                if protect_units <= 0 {
                    planned_events.push(cancel_event(&order, "OCO sibling filled"));
                    continue;
                }

                let (current_signed_qty, current_open_cost) = current_pos;
                let desired_units = if order.reduce_only {
                    if !is_reduce_only_valid(current_signed_qty, order.side) {
                        planned_events.push(PaperLedgerEventKind::OrderRejected {
                            order_id: order.order_id,
                            instrument: order.instrument,
                            reason: "reduce_only order triggered with no opposing position"
                                .to_owned(),
                        });
                        continue;
                    }
                    protect_units.min(current_signed_qty.abs())
                } else {
                    order.remaining_qty.units
                };

                let mut available_units = desired_units;
                if let Some(units) = trig.queue_units {
                    // Traded volume, not displayed size, limits this fill.
                    available_units = available_units.min(units);
                } else if is_bar {
                    if let Some(cap) = rem_bar_cap {
                        available_units = available_units.min(cap);
                    }
                } else {
                    match order.side {
                        PaperOrderSide::Buy => {
                            if let Some(cap) = rem_ask_qty {
                                available_units = available_units.min(cap);
                            }
                        }
                        PaperOrderSide::Sell => {
                            if let Some(cap) = rem_bid_qty {
                                available_units = available_units.min(cap);
                            }
                        }
                    }
                }
                if let Some(cap) = rem_quote_cap {
                    available_units = available_units.min(cap);
                }

                if order.time_in_force == PaperTimeInForce::FillOrKill
                    && available_units < desired_units
                {
                    planned_events.push(PaperLedgerEventKind::OrderRejected {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        reason: "FOK order could not fill in full".to_owned(),
                    });
                    continue;
                }

                if available_units <= 0 {
                    if order.time_in_force == PaperTimeInForce::ImmediateOrCancel {
                        planned_events.push(PaperLedgerEventKind::OrderCancelled {
                            order_id: order.order_id,
                            instrument: order.instrument,
                            cancelled_qty: order.remaining_qty,
                            reason: "IOC order had zero available liquidity".to_owned(),
                        });
                    }
                    continue;
                }

                let fill_qty = Qty::from_units(available_units);
                let contract_size = order.instrument.contract_size.map(|cs| cs.as_f64());
                let total_open_cost = other_open_cost_cents
                    .checked_add(current_open_cost)
                    .ok_or_else(|| PaperError::InvalidOrder("open cost sum overflow".to_owned()))?;
                if let Some(reason) = evaluate_risk_rejection(
                    &self.config,
                    current_signed_qty,
                    total_open_cost,
                    running_cash_balance_cents,
                    order.side,
                    fill_qty,
                    fill_price,
                    order.reduce_only,
                    bracket_child,
                    contract_size,
                )? {
                    planned_events.push(PaperLedgerEventKind::OrderRejected {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        reason,
                    });
                    continue;
                }

                if let Some(reason) = evaluate_limit_rejection(&LimitCheck {
                    limits: &self.config.risk,
                    lock: risk.active_lock(quote.as_of),
                    as_of: quote.as_of,
                    increases: !(order.reduce_only
                        || is_strict_reduction(current_signed_qty, order.side, fill_qty)),
                    current_signed_qty,
                    instrument_open_cost_cents: current_open_cost,
                    total_open_cost_cents: total_open_cost,
                    open_positions: other_open_positions + usize::from(current_signed_qty != 0),
                    qty: fill_qty,
                    price: fill_price,
                    contract_size,
                })? {
                    planned_events.push(PaperLedgerEventKind::OrderRejected {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        reason,
                    });
                    continue;
                }

                let notional_cents = notional_cents(fill_price, fill_qty, contract_size)?;
                let fee_bps = match liquidity {
                    PaperLiquidityRole::Maker => self.config.maker_fee_bps,
                    PaperLiquidityRole::Taker => self.config.taker_fee_bps,
                };
                let fee_cents = fee_cents_from_notional(notional_cents, fee_bps)?;
                let transition = apply_fill_to_position(
                    current_signed_qty,
                    current_open_cost,
                    order.side,
                    fill_qty,
                    notional_cents,
                )?;

                current_pos = (
                    transition.new_signed_qty_units,
                    transition.new_open_cost_cents,
                );
                running_cash_balance_cents = running_cash_balance_cents
                    .checked_add(transition.gross_realized_pnl_cents - fee_cents)
                    .ok_or_else(|| PaperError::InvalidOrder("cash balance overflow".to_owned()))?;
                position_reset |= matches!(
                    transition.effect,
                    PaperPositionEffect::Close | PaperPositionEffect::Flip
                );
                if bracket_child && let Some(ref group) = order.oco_group {
                    *bracket_filled.entry(group.clone()).or_insert(0) += fill_qty.units;
                }
                let mark_value = self::notional_cents(
                    quote.mark,
                    Qty::from_units(current_pos.0.abs()),
                    contract_size,
                )?;
                let unrealized = if current_pos.0 >= 0 {
                    mark_value - current_pos.1
                } else {
                    current_pos.1 - mark_value
                };
                let equity = running_cash_balance_cents
                    .saturating_add(other_unrealized_cents)
                    .saturating_add(unrealized);
                risk.observe(&self.config.risk, quote.as_of, equity);

                if is_bar {
                    if let Some(ref mut cap) = rem_bar_cap {
                        *cap = (*cap - fill_qty.units).max(0);
                    }
                } else if trig.queue_units.is_none() {
                    match order.side {
                        PaperOrderSide::Buy => {
                            if let Some(ref mut cap) = rem_ask_qty {
                                *cap = (*cap - fill_qty.units).max(0);
                            }
                        }
                        PaperOrderSide::Sell => {
                            if let Some(ref mut cap) = rem_bid_qty {
                                *cap = (*cap - fill_qty.units).max(0);
                            }
                        }
                    }
                }
                if let Some(ref mut cap) = rem_quote_cap {
                    *cap = (*cap - fill_qty.units).max(0);
                }

                let fill_id = planned_next_fill_id;
                planned_next_fill_id = planned_next_fill_id.saturating_add(1);
                planned_events.push(PaperLedgerEventKind::OrderFilled {
                    order_id: order.order_id,
                    fill_id,
                    instrument: order.instrument,
                    side: order.side,
                    liquidity,
                    fill_qty,
                    fill_price,
                    notional_cents,
                    fee_bps,
                    fee_cents,
                    gross_realized_pnl_cents: transition.gross_realized_pnl_cents,
                    position_effect: transition.effect,
                    delivery_key: None,
                });

                let rem_after = order.remaining_qty.units - fill_qty.units;
                if rem_after == 0 {
                    if let Some(ref group) = order.oco_group {
                        completed_oco_groups.insert(group.clone());
                    }
                } else if order.time_in_force == PaperTimeInForce::ImmediateOrCancel {
                    planned_events.push(PaperLedgerEventKind::OrderCancelled {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        cancelled_qty: Qty::from_units(rem_after),
                        reason: "IOC order unfilled remainder cancelled".to_owned(),
                    });
                }
            }
        }

        for action in non_fill_actions {
            match action {
                PlannedOrderEval::Reject { order, reason } => {
                    processed_order_ids.insert(order.order_id);
                    if let Some(ref group) = order.oco_group
                        && completed_oco_groups.contains(group)
                    {
                        planned_events.push(PaperLedgerEventKind::OrderCancelled {
                            order_id: order.order_id,
                            instrument: order.instrument,
                            cancelled_qty: order.remaining_qty,
                            reason: "OCO sibling filled".to_owned(),
                        });
                    } else {
                        planned_events.push(PaperLedgerEventKind::OrderRejected {
                            order_id: order.order_id,
                            instrument: order.instrument,
                            reason,
                        });
                    }
                }
                PlannedOrderEval::Cancel { order, reason } => {
                    processed_order_ids.insert(order.order_id);
                    let cancel_reason = if let Some(ref group) = order.oco_group
                        && completed_oco_groups.contains(group)
                    {
                        "OCO sibling filled".to_owned()
                    } else {
                        reason
                    };
                    planned_events.push(PaperLedgerEventKind::OrderCancelled {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        cancelled_qty: order.remaining_qty,
                        reason: cancel_reason,
                    });
                }
            }
        }

        if !completed_oco_groups.is_empty() {
            for order in eligible_orders {
                if !processed_order_ids.contains(&order.order_id)
                    && let Some(ref group) = order.oco_group
                    && completed_oco_groups.contains(group)
                {
                    planned_events.push(PaperLedgerEventKind::OrderCancelled {
                        order_id: order.order_id,
                        instrument: order.instrument,
                        cancelled_qty: order.remaining_qty,
                        reason: "OCO sibling filled".to_owned(),
                    });
                }
            }
        }

        let mut stored_quote = quote;
        if !is_bar {
            stored_quote.available_bid_qty = rem_bid_qty.map(Qty::from_units);
            stored_quote.available_ask_qty = rem_ask_qty.map(Qty::from_units);
        }
        if queue_fills.is_some()
            && let Some(prior) = prior_quote
        {
            // Trades did not refresh the quote, so its age must not change.
            stored_quote = prior;
        }

        let prior_mark_as_of = self.market_marks.get(&quote.instrument).map(|q| q.as_of);

        if planned_events.is_empty() {
            // Nothing traded: re-mark the cache instead of refolding the ledger.
            risk.observe(&self.config.risk, quote.as_of, remark.equity_cents);
            self.cache.apply_remark(remark);
            self.market_marks.insert(quote.instrument, stored_quote);
            self.clock = quote.as_of;
            self.companion.risk = risk;
            self.mark_excursion(&quote, bar_start, prior_mark_as_of);
            self.touch_no_fill_count = self.touch_no_fill_count.saturating_add(touch_no_fill_delta);
            self.finish_usable_quote(quote.instrument, first_quote, &consumed_untested);
            return Ok(Vec::new());
        }

        let mut staged_marks = self.market_marks.clone();
        staged_marks.insert(quote.instrument, stored_quote);
        let start = self.ledger.entries.len();
        let mut staged_ledger = self.ledger.clone();
        for kind in planned_events {
            staged_ledger.push(quote.as_of, kind);
        }
        self.commit(
            staged_ledger,
            Some(staged_marks),
            start,
            quote.as_of,
            self.next_order_id,
            planned_next_fill_id,
            risk,
        )?;
        self.mark_excursion(&quote, bar_start, prior_mark_as_of);
        self.touch_no_fill_count = self.touch_no_fill_count.saturating_add(touch_no_fill_delta);
        self.finish_usable_quote(quote.instrument, first_quote, &consumed_untested);
        Ok(self
            .ledger
            .entries
            .get(start..)
            .unwrap_or_default()
            .to_vec())
    }

    /// Runs once `apply_quote` has succeeded on a usable quote: the orders it
    /// tested leave the untested set, and the gap's first quote is used up.
    fn finish_usable_quote(
        &mut self,
        instrument: InstrumentId,
        first_quote: bool,
        consumed: &[u64],
    ) {
        for id in consumed {
            self.arrival_untested.remove(id);
        }
        if first_quote && let Some(resume) = self.feed_resumes.get_mut(&instrument) {
            resume.first_quote = false;
        }
    }

    /// Extends the open episode's price range with a quote. A bar that may have
    /// started before the position opened contributes only its close.
    fn mark_excursion(
        &mut self,
        quote: &PaperMarketQuote,
        bar_start: Option<UnixMs>,
        prior_mark_as_of: Option<UnixMs>,
    ) {
        let Some(&episode) = self.cache.open_episodes.get(&quote.instrument) else {
            return;
        };
        let Some(opened) = usize::try_from(episode)
            .ok()
            .and_then(|i| self.ledger.entries.get(i))
            .map(|e| e.timestamp)
        else {
            return;
        };
        let Some(entry_price) = self
            .cache
            .positions
            .iter()
            .find(|p| p.instrument == quote.instrument)
            .and_then(|p| p.avg_entry_price)
        else {
            return;
        };
        let range = self
            .companion
            .excursions
            .entry(episode)
            .or_insert_with(|| EpisodeExcursion::at(entry_price));
        range.include(quote.mark);
        // Without a known start, the previous quote bounds it: bars do not overlap.
        let whole_bar = bar_start
            .or(prior_mark_as_of)
            .is_some_and(|start| start >= opened);
        if whole_bar {
            for price in [quote.bar_high, quote.bar_low].into_iter().flatten() {
                range.include(price);
            }
        }
    }

    /// Starts charging funding for settlements after `at`, unless it already
    /// started. Earlier trades keep the results they were recorded with.
    /// Returns whether this changed anything.
    pub fn start_funding(&mut self, at: UnixMs) -> bool {
        let starts = self.companion.funding_from.is_none();
        self.companion.funding_from.get_or_insert(at);
        starts
    }

    /// Charges published settlements that are not in the ledger yet, on what
    /// was held at each settlement. Returns how many were recorded.
    pub fn apply_funding(
        &mut self,
        instrument: InstrumentId,
        settlements: &[FundingCharge],
        as_of: UnixMs,
    ) -> Result<usize, PaperError> {
        let as_of = as_of.max(self.clock);
        let mut last = self
            .cache
            .last_funding
            .get(&instrument)
            .copied()
            .max(self.companion.funding_from);
        let mut events = Vec::new();
        for charge in settlements {
            if charge.settled_at > as_of || last.is_some_and(|last| charge.settled_at <= last) {
                continue;
            }
            let held = held_before(&self.cache.holdings, &instrument, charge.settled_at);
            if held == 0 {
                continue;
            }
            let mark_price = charge.mark_price;
            let (notional_cents, funding_cents) =
                funding_amounts(instrument, held, mark_price, charge.rate_e10)?;
            last = Some(charge.settled_at);
            events.push(PaperLedgerEventKind::FundingApplied {
                instrument,
                settled_at: charge.settled_at,
                rate_e10: charge.rate_e10,
                signed_qty_units: held,
                mark_price,
                notional_cents,
                funding_cents,
            });
        }
        if events.is_empty() {
            return Ok(0);
        }
        let count = events.len();
        let start = self.ledger.entries.len();
        let mut ledger = self.ledger.clone();
        for kind in events {
            ledger.push(as_of, kind);
        }
        let risk = self.companion.risk.clone();
        self.commit(
            ledger,
            None,
            start,
            as_of,
            self.next_order_id,
            self.next_fill_id,
            risk,
        )?;
        Ok(count)
    }

    /// Time after which settlements of `instrument` may still be missing from
    /// the ledger. `None` if nothing was held after `checked` and the latest
    /// recorded settlement.
    pub fn funding_missing_since(
        &self,
        instrument: &InstrumentId,
        checked: UnixMs,
    ) -> Option<UnixMs> {
        let steps = self.cache.holdings.get(instrument)?;
        let since = self
            .cache
            .last_funding
            .get(instrument)
            .copied()
            .unwrap_or(steps.first()?.0)
            .max(self.companion.funding_from.unwrap_or(UnixMs::ZERO))
            .max(checked);
        let (last_change, held) = *steps.last()?;
        (held != 0 || last_change > since).then_some(since)
    }

    /// Estimated quantity ahead of a resting limit order at its price; `None`
    /// until a book showing that price has been seen.
    pub fn queue_ahead(&self, order_id: u64) -> Option<Qty> {
        self.queues
            .get(&order_id)
            .map(|spot| Qty::from_units(spot.ahead_units))
    }

    /// Updates queue estimates from a book. `displayed` gives the size shown
    /// at a price on one side, or `None` outside the visible range. A new order
    /// joins behind everything displayed. When a level shrinks without trades
    /// the cancelled size is assumed to have been behind the order, so the
    /// estimate only falls once less than it is left.
    pub fn observe_queue_book(
        &mut self,
        instrument: InstrumentId,
        book_time: UnixMs,
        as_of: UnixMs,
        displayed: impl Fn(PaperOrderSide, Price) -> Option<Qty>,
    ) {
        let orders = &self.cache.working_orders;
        self.queues
            .retain(|id, _| orders.iter().any(|order| order.order_id == *id));
        for order in orders {
            let PaperOrderType::Limit { limit_price } = order.order_type else {
                continue;
            };
            if order.instrument != instrument || as_of < order.effective_at {
                continue;
            }
            let Some(shown) = displayed(order.side, limit_price) else {
                continue;
            };
            let shown = shown.units.max(0);
            self.queues
                .entry(order.order_id)
                .and_modify(|spot| {
                    spot.ahead_units = spot.ahead_units.min(shown);
                    spot.book_time = spot.book_time.max(book_time);
                })
                .or_insert(QueueSpot {
                    ahead_units: shown,
                    book_time,
                });
        }
    }

    /// Lets trades work through the queue ahead of resting limit orders. Volume
    /// beyond it fills the order, as does any trade through its price.
    pub fn on_trade_prints(
        &mut self,
        instrument: InstrumentId,
        trades: &[Trade],
        as_of: UnixMs,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        if self.queues.is_empty() || self.is_fills_frozen(&instrument) {
            return Ok(Vec::new());
        }
        let as_of = as_of.max(self.clock);
        let mut spots = self.queues.clone();
        let mut fills: BTreeMap<u64, i64> = BTreeMap::new();
        for trade in trades {
            // Own orders at one price share the volume that gets past the queue.
            let mut taken: BTreeMap<Price, i64> = BTreeMap::new();
            for order in &self.cache.working_orders {
                let PaperOrderType::Limit { limit_price } = order.order_type else {
                    continue;
                };
                // Not yet tested against the book, so not in a queue.
                if self.arrival_untested.contains(&order.order_id) {
                    continue;
                }
                let hits = match order.side {
                    PaperOrderSide::Buy => trade.side.is_sell() && trade.price <= limit_price,
                    PaperOrderSide::Sell => trade.side.is_buy() && trade.price >= limit_price,
                };
                let Some(spot) = spots
                    .get_mut(&order.order_id)
                    .filter(|spot| hits && trade.time > spot.book_time)
                    .filter(|_| order.instrument == instrument)
                else {
                    continue;
                };
                let filled = fills.get(&order.order_id).copied().unwrap_or(0);
                let left = order.remaining_qty.units - filled;
                let volume = if trade.price == limit_price {
                    let own = taken.entry(limit_price).or_insert(0);
                    let past = (trade.qty.units - spot.ahead_units - *own).clamp(0, left);
                    *own += past;
                    spot.ahead_units = (spot.ahead_units - trade.qty.units).max(0);
                    past
                } else {
                    let own = taken.entry(limit_price).or_insert(0);
                    let past = trade.qty.units.saturating_sub(*own).clamp(0, left);
                    *own += past;
                    spot.ahead_units = (spot.ahead_units - trade.qty.units).max(0);
                    past
                };
                if volume > 0 {
                    *fills.entry(order.order_id).or_insert(0) += volume;
                }
            }
        }
        let entries = match self.market_marks.get(&instrument).copied() {
            Some(quote) if !fills.is_empty() => {
                self.apply_quote(PaperMarketQuote { as_of, ..quote }, None, Some(&fills))?
            }
            _ => Vec::new(),
        };
        self.queues = spots;
        Ok(entries)
    }

    pub fn on_trade(
        &mut self,
        instrument: InstrumentId,
        trade: Trade,
        availability_time: UnixMs,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        let quote = PaperMarketQuote::from_trade(instrument, trade, availability_time);
        self.on_market_quote(quote)
    }

    pub fn on_bar(
        &mut self,
        instrument: InstrumentId,
        bar: Kline,
        availability_time: UnixMs,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        let quote = PaperMarketQuote::from_bar(instrument, bar, availability_time);
        self.apply_quote(quote, Some(bar.time), None)
    }

    /// Applies one replayed event as it happens, so fills match single steps.
    /// Quotes for an instrument with no order and no position are held in
    /// `pending_replay_quote`; `finish_replay_tick` applies the newest one.
    pub fn on_replay_tick(
        &mut self,
        tick: ReplayTick<'_>,
        order_qty: impl Fn(Qty, Price) -> Qty,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        if tick.as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: tick.as_of,
            });
        }
        let instrument = tick.instrument;
        match tick.open_gap {
            Some(end) => {
                self.replay_gap_end.insert(instrument, end);
                self.set_feed_gapped(instrument, true, tick.as_of);
                // A quote from before the gap is not a price to fill on after it.
                self.pending_replay_quote = None;
            }
            None => self.set_feed_gapped(instrument, false, tick.as_of),
        }

        let (bid, ask) = match tick.depth {
            Some(book) => depth_best_bid_ask(book.bids.iter(), book.asks.iter()),
            None => (None, None),
        };
        let (quote_bid, quote_ask) = match (bid, ask) {
            (Some(b), Some(a)) if b < a => (Some(b), Some(a)),
            _ => (None, None),
        };
        let mid = match (bid, ask) {
            (Some(b), Some(a)) => Some(Price::from_units(b.units.saturating_add(a.units) / 2)),
            _ => None,
        };

        let mut bar_start = None;
        let quote = match tick.payload {
            NormalizedEventPayload::Trade { trade } => Some(PaperMarketQuote {
                instrument,
                as_of: tick.as_of,
                bid: quote_bid,
                ask: quote_ask,
                last: Some(trade.price),
                mark: mid.unwrap_or(trade.price),
                bar_high: Some(trade.price),
                bar_low: Some(trade.price),
                price_step: None,
                available_bid_qty: None,
                available_ask_qty: None,
                bar_volume: None,
            }),
            NormalizedEventPayload::DepthSnapshot { .. }
            | NormalizedEventPayload::DepthDelta { .. } => match (quote_bid, quote_ask) {
                (Some(b), Some(a)) => {
                    Some(PaperMarketQuote::mid_or_mark(instrument, tick.as_of, b, a))
                }
                _ => None,
            },
            // A completed bar's range counts even beside trades, as the snapshot sync does.
            NormalizedEventPayload::Bar {
                kline,
                status: crate::scanner::BarStatus::Completed,
                ..
            } => {
                bar_start = Some(kline.time);
                Some(PaperMarketQuote {
                    instrument,
                    as_of: tick.as_of,
                    bid: quote_bid,
                    ask: quote_ask,
                    last: Some(kline.close),
                    mark: kline.close,
                    bar_high: Some(kline.high),
                    bar_low: Some(kline.low),
                    price_step: None,
                    available_bid_qty: None,
                    available_ask_qty: None,
                    bar_volume: Some(order_qty(
                        exchange::Volume::from(kline.volume).total(),
                        kline.close,
                    )),
                })
            }
            NormalizedEventPayload::Bar { .. } | NormalizedEventPayload::Gap { .. } => None,
        };

        let Some(quote) = quote else {
            self.advance_clock(tick.as_of)?;
            return Ok(Vec::new());
        };

        let has_order = self
            .cache
            .working_orders
            .iter()
            .any(|o| o.instrument == instrument);
        let has_position = self
            .cache
            .positions
            .iter()
            .any(|p| p.instrument == instrument && p.signed_qty_units != 0);
        if !has_order && !has_position {
            self.pending_replay_quote = Some((quote, bar_start));
            return Ok(Vec::new());
        }
        self.pending_replay_quote = None;
        self.apply_quote(quote, bar_start, None)
    }

    /// Ends a replay batch: applies the held quote, moves the clock and risk to
    /// the snapshot, and records the trade, bar and snapshot markers that
    /// `sync_from_replay_snapshot` would record, so a sync right after is a
    /// suppressed duplicate.
    pub fn finish_replay_tick(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        let instrument = snapshot.instrument;
        let mut emitted = match self.pending_replay_quote.take() {
            Some((quote, bar_start)) => self.apply_quote(quote, bar_start, None)?,
            None => Vec::new(),
        };
        if snapshot.as_of > self.clock {
            self.clock = snapshot.as_of;
        }
        self.companion.risk = self.risk_at(snapshot.as_of);
        // Replay practice runs have no live quote path, so exits are checked here.
        let exits_from = self.ledger.entries.len();
        if let Err(err) = self.enforce_risk_exits(self.clock) {
            ::log::warn!("risk exits not enforced at replay time: {err}");
        }
        emitted.extend(
            self.ledger
                .entries
                .get(exits_from..)
                .unwrap_or_default()
                .iter()
                .cloned(),
        );

        let gap_end = self.replay_gap_end.get(&instrument).copied();
        let (bid, ask) = snapshot_best_bid_ask(snapshot);
        let latest_trade = latest_trade_after_gap(snapshot, gap_end);
        let latest_bar = latest_replay_bar(snapshot);
        let fingerprint =
            compute_replay_snapshot_fingerprint(snapshot, bid, ask, latest_trade, latest_bar);
        self.last_replay_trade_count
            .insert(instrument, snapshot.trades.len());
        if let Some((bar_ts, _)) = latest_bar {
            self.last_replay_bar_time.insert(instrument, bar_ts);
        }
        self.last_replay_snapshot_fingerprint
            .insert(instrument, fingerprint);
        Ok(emitted)
    }

    /// Follows a replay whose quantities are already order quantities.
    pub fn sync_from_replay_snapshot(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        self.sync_from_replay_snapshot_with(snapshot, |qty, _| qty)
    }

    /// Like [`Self::sync_from_replay_snapshot`], for a replay that holds feed
    /// quantities: `order_qty` turns one, at a price, into an order quantity.
    pub fn sync_from_replay_snapshot_with(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
        order_qty: impl FnOnce(Qty, Price) -> Qty,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        if snapshot.as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: snapshot.as_of,
            });
        }

        let instrument = snapshot.instrument;
        if let Some(end) = snapshot.open_gap {
            self.replay_gap_end.insert(instrument, end);
            self.set_feed_gapped(instrument, true, snapshot.as_of);
        } else if snapshot.completeness != ReplayCompleteness::NotStarted {
            self.set_feed_gapped(instrument, false, snapshot.as_of);
        }
        let gap_end = self.replay_gap_end.get(&instrument).copied();
        let (bid, ask) = snapshot_best_bid_ask(snapshot);

        let prev_trade_count = self
            .last_replay_trade_count
            .get(&instrument)
            .copied()
            .unwrap_or(0);
        if snapshot.trades.len() < prev_trade_count {
            return Err(PaperError::LedgerIntegrity(format!(
                "replay trade count regression for {instrument}: {} < {prev_trade_count}",
                snapshot.trades.len()
            )));
        }
        let new_trades = &snapshot.trades[prev_trade_count..];

        let latest_trade = latest_trade_after_gap(snapshot, gap_end);
        let latest_bar = latest_replay_bar(snapshot);

        let prev_bar_time = self.last_replay_bar_time.get(&instrument).copied();
        if let (Some(prev_ts), Some((bar_ts, _))) = (prev_bar_time, latest_bar)
            && bar_ts < prev_ts
        {
            return Err(PaperError::ClockRegression {
                current: prev_ts,
                requested: bar_ts,
            });
        }

        let snapshot_fp =
            compute_replay_snapshot_fingerprint(snapshot, bid, ask, latest_trade, latest_bar);
        if self.last_replay_snapshot_fingerprint.get(&instrument) == Some(&snapshot_fp) {
            self.suppressed_duplicate_replays = self.suppressed_duplicate_replays.saturating_add(1);
            return Ok(Vec::new());
        }

        let mut next_bar_time = None;
        let (bar_high, bar_low) = match latest_bar {
            Some((bar_ts, bar)) if prev_bar_time != Some(bar_ts) => {
                next_bar_time = Some(bar_ts);
                (Some(bar.high), Some(bar.low))
            }
            _ => (None, None),
        };

        // Combine any new trades with bar extremes for deterministic limit/stop crossing
        let mut range_high = bar_high;
        let mut range_low = bar_low;
        for trade in new_trades {
            range_high = Some(range_high.map_or(trade.price, |h| h.max(trade.price)));
            range_low = Some(range_low.map_or(trade.price, |l| l.min(trade.price)));
        }

        let mark_bar = latest_bar.filter(|(bar_ts, _)| gap_end.is_none_or(|end| *bar_ts > end));
        let mark = match (bid, ask, latest_trade, mark_bar) {
            (Some(b), Some(a), _, _) => Price::from_units(b.units.saturating_add(a.units) / 2),
            (_, _, Some(t), Some((bar_ts, bar))) => {
                if bar_ts >= t.time {
                    bar.close
                } else {
                    t.price
                }
            }
            (_, _, Some(t), None) => t.price,
            (_, _, None, Some((_, bar))) => bar.close,
            (Some(b), None, None, None) => b,
            (None, Some(a), None, None) => a,
            (None, None, None, None) => {
                self.advance_clock(snapshot.as_of)?;
                self.companion.risk = self.risk_at(snapshot.as_of);
                self.last_replay_trade_count
                    .insert(instrument, snapshot.trades.len());
                self.last_replay_snapshot_fingerprint
                    .insert(instrument, snapshot_fp);
                return Ok(Vec::new());
            }
        };

        let bar_volume = match latest_bar {
            Some((_, bar)) if next_bar_time.is_some() => Some(order_qty(
                exchange::Volume::from(bar.volume).total(),
                bar.close,
            )),
            _ => None,
        };

        let quote = PaperMarketQuote {
            instrument,
            as_of: snapshot.as_of,
            bid,
            ask,
            last: latest_trade.map(|t| t.price).or(Some(mark)),
            mark,
            bar_high: range_high,
            bar_low: range_low,
            price_step: None,
            available_bid_qty: None,
            available_ask_qty: None,
            bar_volume,
        };
        let range_start = next_bar_time
            .and(latest_bar.map(|(_, bar)| bar.time))
            .into_iter()
            .chain(new_trades.iter().map(|t| t.time))
            .min();
        let mut emitted = self.apply_quote(quote, range_start, None)?;
        self.last_replay_trade_count
            .insert(instrument, snapshot.trades.len());
        if let Some(bar_ts) = next_bar_time {
            self.last_replay_bar_time.insert(instrument, bar_ts);
        }
        self.last_replay_snapshot_fingerprint
            .insert(instrument, snapshot_fp);
        let exits_from = self.ledger.entries.len();
        if let Err(err) = self.enforce_risk_exits(self.clock) {
            ::log::warn!("risk exits not enforced at replay time: {err}");
        }
        emitted.extend(
            self.ledger
                .entries
                .get(exits_from..)
                .unwrap_or_default()
                .iter()
                .cloned(),
        );
        Ok(emitted)
    }

    pub fn step_replay(
        &mut self,
        player: &mut ReplayPlayer,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        player.step()?;
        let snapshot = player.snapshot();
        self.sync_from_replay_snapshot(&snapshot)
    }

    pub fn advance_replay_to(
        &mut self,
        player: &mut ReplayPlayer,
        as_of: UnixMs,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        player.advance_to(as_of)?;
        let snapshot = player.snapshot();
        self.sync_from_replay_snapshot(&snapshot)
    }

    fn fold(&self) -> Result<FoldedPaperState, PaperError> {
        fold_ledger(&self.ledger, &self.market_marks)
    }

    pub fn working_orders(&self) -> Result<Vec<PaperWorkingOrder>, PaperError> {
        Ok(self.fold()?.working_orders)
    }

    pub fn tickets(&self) -> Result<Vec<PaperTicket>, PaperError> {
        Ok(self.fold()?.tickets)
    }

    pub fn ticket(&self, order_id: u64) -> Result<Option<PaperTicket>, PaperError> {
        Ok(self.tickets()?.into_iter().find(|t| t.order_id == order_id))
    }

    pub fn chart_markers(&self) -> Result<Vec<PaperChartMarker>, PaperError> {
        Ok(self.fold()?.chart_markers)
    }

    pub fn positions(&self) -> Result<Vec<PaperPosition>, PaperError> {
        Ok(self.fold()?.positions)
    }

    /// Owner of the open position in `instrument`. An order belongs to the
    /// strategy when its client key starts with `strategy_key_prefix`; pass the
    /// prefix with its trailing separator so that "A|" never matches "AB|".
    pub fn position_key_owner(
        &self,
        instrument: InstrumentId,
        owns_key: impl Fn(&str) -> bool,
    ) -> PositionOwner {
        let keys_by_order: BTreeMap<u64, &str> = self
            .client_order_keys
            .iter()
            .map(|(key, &order_id)| (order_id, key.as_str()))
            .collect();
        let mut origins: BTreeMap<u64, FillOrigin> = BTreeMap::new();
        let mut owner = PositionOwner::Flat;
        let mut signed_units = 0i64;
        for entry in &self.ledger.entries {
            match &entry.kind {
                PaperLedgerEventKind::OrderSubmitted {
                    order_id,
                    oco_group,
                    ..
                } => {
                    let origin = match bracket_parent_order_id(oco_group.as_deref()) {
                        Some(parent) => {
                            origins.get(&parent).cloned().unwrap_or(FillOrigin::Unkeyed)
                        }
                        None => keys_by_order
                            .get(order_id)
                            .map_or(FillOrigin::Unkeyed, |key| {
                                FillOrigin::from_key(key, &owns_key)
                            }),
                    };
                    origins.insert(*order_id, origin);
                }
                PaperLedgerEventKind::OrderFilled {
                    order_id,
                    instrument: filled,
                    side,
                    fill_qty,
                    ..
                } if *filled == instrument => {
                    let delta = match side {
                        PaperOrderSide::Buy => fill_qty.units,
                        PaperOrderSide::Sell => -fill_qty.units,
                    };
                    let origin = origins
                        .get(order_id)
                        .cloned()
                        .unwrap_or(FillOrigin::Unkeyed);
                    owner = next_position_owner(owner, signed_units, delta, &origin);
                    signed_units += delta;
                }
                _ => {}
            }
        }
        owner
    }

    pub fn position(&self, instrument: InstrumentId) -> Result<Option<PaperPosition>, PaperError> {
        Ok(self
            .positions()?
            .into_iter()
            .find(|p| p.instrument == instrument))
    }

    /// The range of the open episode on `instrument`. Kept in the journal, so it
    /// survives a restart. `None` when there is no open position or no range yet.
    pub fn open_position_range(&self, instrument: InstrumentId) -> Option<OpenPositionRange> {
        let episode = *self.cache.open_episodes.get(&instrument)?;
        let opened_at = self
            .ledger
            .entries
            .get(usize::try_from(episode).ok()?)?
            .timestamp;
        let avg_entry = self
            .cache
            .positions
            .iter()
            .find(|p| p.instrument == instrument)?
            .avg_entry_price?;
        let range = self.companion.excursions.get(&episode)?;
        Some(OpenPositionRange {
            opened_at,
            avg_entry,
            high: range.high,
            low: range.low,
        })
    }

    pub fn fee_entries(&self) -> Result<Vec<PaperFeeEntry>, PaperError> {
        Ok(self.fold()?.fee_entries)
    }

    pub fn summary(&self) -> Result<PaperAccountSummary, PaperError> {
        Ok(self.fold()?.summary)
    }

    /// Returns exact sub-cent (`1e-8` quote-unit) fixed-point accounting totals
    /// derived from the ledger and current marks without premature cent truncation.
    pub fn sub_cent_summary(&self) -> Result<PaperSubCentSummary, PaperError> {
        PaperSubCentSummary::from_ledger(&self.ledger, &self.market_marks)
    }

    /// Computes a paired comparison between the ledger's recorded fills (which
    /// may include FIFO passive/maker fills) and a conservative taker-only
    /// baseline assuming zero passive fills using this engine's configured taker
    /// fee, spread, and slippage assumptions.
    pub fn no_passive_fill_baseline(&self) -> Result<PaperNoPassiveFillBaseline, PaperError> {
        PaperNoPassiveFillBaseline::from_ledger(&self.ledger, &self.config)
    }

    pub fn snapshot(&self) -> Result<PaperSnapshot, PaperError> {
        let folded = self.fold()?;
        let as_of = folded.summary.as_of;
        let snapshot_checksum = compute_paper_snapshot_checksum(
            PAPER_SCHEMA_VERSION,
            &self.config.account_id,
            &self.config.paper_label,
            self.config.transport,
            &self.ledger,
            as_of,
            &folded.summary,
            &folded.tickets,
            &folded.working_orders,
            &folded.chart_markers,
            &folded.positions,
            &folded.fee_entries,
        );
        Ok(PaperSnapshot {
            schema_version: PAPER_SCHEMA_VERSION,
            account_id: self.config.account_id.clone(),
            paper_label: self.config.paper_label.clone(),
            transport: self.config.transport,
            as_of,
            ledger_checksum: self.ledger.ledger_checksum,
            snapshot_checksum,
            summary: folded.summary,
            tickets: folded.tickets,
            working_orders: folded.working_orders,
            chart_markers: folded.chart_markers,
            positions: folded.positions,
            fee_entries: folded.fee_entries,
        })
    }

    pub fn reconcile(&self) -> Result<PaperReconciliationReport, PaperError> {
        let snapshot = self.snapshot()?;
        snapshot.reconcile_with_ledger(&self.ledger, &self.market_marks)
    }

    pub fn export_bundle(&self) -> Result<PaperExportBundle, PaperError> {
        let snapshot = self.snapshot()?;
        let reconciliation = snapshot.reconcile_with_ledger(&self.ledger, &self.market_marks)?;
        Ok(PaperExportBundle {
            schema_version: PAPER_SCHEMA_VERSION,
            exported_at: self.clock,
            paper_label: self.config.paper_label.clone(),
            transport: self.config.transport,
            ledger: self.ledger.clone(),
            snapshot,
            reconciliation,
        })
    }

    pub fn export_json(&self) -> Result<String, PaperError> {
        let bundle = self.export_bundle()?;
        serde_json::to_string(&bundle).map_err(|e| PaperError::Serialization(e.to_string()))
    }

    pub fn export_json_pretty(&self) -> Result<String, PaperError> {
        let bundle = self.export_bundle()?;
        serde_json::to_string_pretty(&bundle).map_err(|e| PaperError::Serialization(e.to_string()))
    }

    pub fn export_csv(&self) -> Result<String, PaperError> {
        let bundle = self.export_bundle()?;
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# MODE={},TRANSPORT={},ACCOUNT={},SCHEMA_VERSION={},LEDGER_CHECKSUM={:#018x},TIE_BREAK={:?},AMBIGUOUS_BARS={}",
            bundle.paper_label,
            bundle.transport,
            bundle.ledger.account_id,
            bundle.schema_version,
            bundle.ledger.ledger_checksum,
            bundle.snapshot.summary.ambiguous_bar_tie_break,
            bundle.snapshot.summary.ambiguous_bar_count
        );
        let _ = writeln!(
            out,
            "RECORD_TYPE,MODE,TIME_MS,INSTRUMENT,SIDE,QTY,PRICE,NOTIONAL_CENTS,FEE_CENTS,GROSS_REALIZED_PNL_CENTS,UNREALIZED_PNL_CENTS,NET_PNL_CENTS,CASH_BALANCE_CENTS,EQUITY_CENTS"
        );
        let s = &bundle.snapshot.summary;
        let _ = writeln!(
            out,
            "SUMMARY,{},{},ALL,ALL,0,0,0,{},{},{},{},{},{}",
            s.paper_label,
            s.as_of.as_u64(),
            s.total_fees_cents,
            s.gross_realized_pnl_cents,
            s.unrealized_pnl_cents,
            s.total_net_pnl_cents,
            s.cash_balance_cents,
            s.equity_cents
        );
        for pos in &bundle.snapshot.positions {
            let _ = writeln!(
                out,
                "POSITION,{},{},{},{:?},{:.8},{:.8},{},{},{},{},{},,",
                pos.paper_label,
                s.as_of.as_u64(),
                pos.instrument,
                pos.side,
                pos.abs_qty.to_f64(),
                pos.avg_entry_price.map_or(0.0, |p| p.to_f64()),
                pos.open_cost_cents,
                pos.fees_paid_cents,
                pos.gross_realized_pnl_cents,
                pos.unrealized_pnl_cents,
                pos.total_pnl_cents
            );
        }
        for fee in &bundle.snapshot.fee_entries {
            let _ = writeln!(
                out,
                "FEE,{},{},{},{},0,0,{},{},0,0,-{},,",
                fee.paper_label,
                fee.timestamp.as_u64(),
                fee.instrument,
                fee.side,
                fee.notional_cents,
                fee.fee_cents,
                fee.fee_cents
            );
        }
        for entry in &bundle.ledger.entries {
            if let PaperLedgerEventKind::FundingApplied {
                instrument,
                settled_at,
                signed_qty_units,
                mark_price,
                notional_cents,
                funding_cents,
                ..
            } = &entry.kind
            {
                let side = if *signed_qty_units > 0 {
                    "Long"
                } else {
                    "Short"
                };
                let _ = writeln!(
                    out,
                    "FUNDING,{},{},{},{side},{:.8},{:.8},{},0,0,0,{},,",
                    entry.paper_label,
                    settled_at.as_u64(),
                    instrument,
                    Qty::from_units(signed_qty_units.abs()).to_f64(),
                    mark_price.to_f64(),
                    notional_cents,
                    -funding_cents
                );
            }
        }
        Ok(out)
    }

    pub fn export_ledger_jsonl(&self) -> Result<String, PaperError> {
        let _reconciliation = self.reconcile()?;
        let mut out = String::new();
        for entry in &self.ledger.entries {
            let line = serde_json::to_string(entry)
                .map_err(|e| PaperError::Serialization(e.to_string()))?;
            out.push_str(&line);
            out.push('\n');
        }
        Ok(out)
    }
}

// --- Internal folding, matching, exact arithmetic, and checksum helpers ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bracket {
    stop: Option<Price>,
    target: Option<Price>,
}

impl Bracket {
    /// The stop must be on the losing side of `entry`, the target on the winning side.
    fn validate(&self, side: PaperOrderSide, entry: Price) -> Result<(), PaperError> {
        let beyond = |price: Price, above: bool| {
            price.units > 0 && if above { price > entry } else { price < entry }
        };
        let long = side == PaperOrderSide::Buy;
        if self.stop.is_some_and(|p| !beyond(p, !long)) {
            return Err(PaperError::InvalidOrder(
                "bracket stop is on the wrong side of the entry price".to_owned(),
            ));
        }
        if self.target.is_some_and(|p| !beyond(p, long)) {
            return Err(PaperError::InvalidOrder(
                "bracket target is on the wrong side of the entry price".to_owned(),
            ));
        }
        Ok(())
    }
}

/// The part of one parent fill that opened or added to a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BracketLot {
    parent_order_id: u64,
    instrument: InstrumentId,
    exit_side: PaperOrderSide,
    qty: Qty,
    ledger_index: u64,
}

#[derive(Debug, Clone, Copy)]
struct SubmitIntent {
    bracket: Option<Bracket>,
    /// An engine-protected exit, not subject to the order notional cap.
    exit: bool,
}

impl SubmitIntent {
    const ENTRY: Self = Self {
        bracket: None,
        exit: false,
    };
    const EXIT: Self = Self {
        bracket: None,
        exit: true,
    };
}

/// Who sent the order behind a fill, as far as its client key says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FillOrigin {
    Strategy(String),
    Foreign(String),
    Unkeyed,
}

impl FillOrigin {
    fn from_key(key: &str, owns_key: &dyn Fn(&str) -> bool) -> Self {
        if owns_key(key) {
            Self::Strategy(key.to_owned())
        } else {
            Self::Foreign(key.to_owned())
        }
    }
}

/// Parent order of a bracket child, from its `bracket-<parent>-<fill>` group.
fn bracket_parent_order_id(group: Option<&str>) -> Option<u64> {
    group?
        .strip_prefix(BRACKET_GROUP_PREFIX)?
        .split_once('-')?
        .0
        .parse()
        .ok()
}

/// Owner after one fill of `delta` units (signed) on a position of `before`.
fn next_position_owner(
    owner: PositionOwner,
    before: i64,
    delta: i64,
    origin: &FillOrigin,
) -> PositionOwner {
    let after = before + delta;
    if after == 0 {
        return PositionOwner::Flat;
    }
    let opens = before == 0 || (before > 0) != (after > 0);
    if opens {
        return match origin {
            FillOrigin::Strategy(key) => PositionOwner::Keyed {
                order_key: key.clone(),
            },
            FillOrigin::Foreign(key) => PositionOwner::Mixed {
                order_key: key.clone(),
            },
            FillOrigin::Unkeyed => PositionOwner::Other,
        };
    }
    match (owner, origin) {
        (PositionOwner::Keyed { order_key }, FillOrigin::Strategy(_)) => {
            PositionOwner::Keyed { order_key }
        }
        (PositionOwner::Keyed { order_key }, _) => PositionOwner::Mixed { order_key },
        (owner, _) => owner,
    }
}

/// Whether a stored order was made from `request`. Used to tell a retry of the
/// same submission from a reuse of the key for something else.
fn same_order_request(existing: &PaperClientOrderRecord, request: &PaperOrderRequest) -> bool {
    existing.instrument == request.instrument
        && existing.side == request.side
        && existing.order_type == request.order_type
        && existing.time_in_force == request.time_in_force
        && existing.submitted_qty == request.qty
        && existing.reduce_only == request.reduce_only
        && existing.post_only == request.post_only
        && existing.oco_group == request.oco_group
}

fn refuse_reserved_group(request: &PaperOrderRequest) -> Result<(), PaperError> {
    if request
        .oco_group
        .as_deref()
        .is_some_and(|g| g.starts_with(BRACKET_GROUP_PREFIX))
    {
        return Err(PaperError::InvalidOrder(format!(
            "oco_group prefix {BRACKET_GROUP_PREFIX:?} is reserved"
        )));
    }
    Ok(())
}

/// Fill id encoded in a `bracket-<parent>-<fill_id>` group.
fn bracket_fill_id(group: Option<&str>) -> Option<u64> {
    group?
        .strip_prefix(BRACKET_GROUP_PREFIX)?
        .split_once('-')?
        .1
        .parse()
        .ok()
}

fn cancel_event(order: &PaperWorkingOrder, reason: &str) -> PaperLedgerEventKind {
    PaperLedgerEventKind::OrderCancelled {
        order_id: order.order_id,
        instrument: order.instrument,
        cancelled_qty: order.remaining_qty,
        reason: reason.to_owned(),
    }
}

/// Appends the bracket work the folded ledger calls for: cancels children of a
/// closed or reversed position, shrinks children that protect more than is
/// left, and creates children for parent fills at or after `start`.
fn maintain_brackets(
    ledger: &mut PaperLedger,
    folded: &FoldedPaperState,
    start: usize,
    as_of: UnixMs,
    latency_ms: u64,
    next_order_id: &mut u64,
) -> Result<bool, PaperError> {
    let before = ledger.entries.len();
    let mut filled: BTreeMap<u64, i64> = BTreeMap::new();
    for ticket in &folded.tickets {
        if let Some(fill_id) = bracket_fill_id(ticket.oco_group.as_deref()) {
            *filled.entry(fill_id).or_insert(0) += ticket.filled_qty.units;
        }
    }
    let stale = |lot: &BracketLot| {
        folded
            .last_flat
            .get(&lot.instrument)
            .is_some_and(|&flat| lot.ledger_index < flat)
    };
    let effective_at = as_of.saturating_add(latency_ms);
    let mut child = |ledger: &mut PaperLedger,
                     lot: &BracketLot,
                     group: String,
                     order_type: PaperOrderType,
                     price: Price,
                     qty: Qty,
                     tag: Option<String>,
                     replaces_order_id: Option<u64>| {
        ledger.push(
            as_of,
            PaperLedgerEventKind::OrderSubmitted {
                order_id: *next_order_id,
                instrument: lot.instrument,
                side: lot.exit_side,
                order_type,
                qty,
                time_in_force: PaperTimeInForce::GoodTilCancelled,
                reduce_only: true,
                submitted_price: Some(price),
                client_tag: tag,
                effective_at: Some(effective_at),
                post_only: false,
                oco_group: Some(group),
                replaces_order_id,
            },
        );
        *next_order_id = next_order_id.saturating_add(1);
    };

    for order in &folded.working_orders {
        let Some(fill_id) = bracket_fill_id(order.oco_group.as_deref()) else {
            continue;
        };
        let Some(lot) = folded.bracket_lots.get(&fill_id) else {
            continue;
        };
        if stale(lot) {
            ledger.push(as_of, cancel_event(order, "position closed"));
            continue;
        }
        let protect = lot.qty.units - filled.get(&fill_id).copied().unwrap_or(0);
        if protect <= 0 {
            ledger.push(as_of, cancel_event(order, "bracket protection filled"));
        } else if order.remaining_qty.units > protect
            && let Some(price) = order.trigger_or_limit_price
            && let Some(group) = order.oco_group.clone()
        {
            ledger.push(as_of, cancel_event(order, "bracket protection resized"));
            let tag = folded
                .tickets
                .iter()
                .find(|t| t.order_id == order.order_id)
                .and_then(|t| t.client_tag.clone());
            child(
                ledger,
                lot,
                group,
                order.order_type,
                price,
                Qty::from_units(protect),
                tag,
                Some(order.order_id),
            );
        }
    }

    for (&fill_id, lot) in &folded.bracket_lots {
        if usize::try_from(lot.ledger_index).map_or(true, |i| i < start)
            || stale(lot)
            || filled.contains_key(&fill_id)
        {
            continue;
        }
        let bracket = folded
            .brackets
            .get(&lot.parent_order_id)
            .copied()
            .ok_or_else(|| PaperError::LedgerIntegrity("bracket lot without parent".to_owned()))?;
        let group = format!("{BRACKET_GROUP_PREFIX}{}-{fill_id}", lot.parent_order_id);
        if let Some(stop_price) = bracket.stop {
            child(
                ledger,
                lot,
                group.clone(),
                PaperOrderType::StopMarket { stop_price },
                stop_price,
                lot.qty,
                Some("bracket-stop".to_owned()),
                None,
            );
        }
        if let Some(limit_price) = bracket.target {
            child(
                ledger,
                lot,
                group,
                PaperOrderType::Limit { limit_price },
                limit_price,
                lot.qty,
                Some("bracket-target".to_owned()),
                None,
            );
        }
    }
    Ok(ledger.entries.len() > before)
}

/// Adds the prices of new fills to the range of each episode they touch.
fn record_fill_excursions(
    excursions: &mut BTreeMap<u64, EpisodeExcursion>,
    mut open: BTreeMap<InstrumentId, u64>,
    entries: &[PaperLedgerEntry],
) {
    for entry in entries {
        let PaperLedgerEventKind::OrderFilled {
            instrument,
            fill_price,
            position_effect,
            ..
        } = &entry.kind
        else {
            continue;
        };
        let mut include = |key: u64| {
            excursions
                .entry(key)
                .or_insert_with(|| EpisodeExcursion::at(*fill_price))
                .include(*fill_price);
        };
        if let Some(&key) = open.get(instrument) {
            include(key);
        }
        match position_effect {
            PaperPositionEffect::Open | PaperPositionEffect::Flip => {
                include(entry.index);
                open.insert(*instrument, entry.index);
            }
            PaperPositionEffect::Close => {
                open.remove(instrument);
            }
            PaperPositionEffect::Increase | PaperPositionEffect::Reduce => {}
        }
    }
}

/// Mark-dependent figures of one position: mark, mark value, unrealized, total.
/// Signed quantity held just before `time`.
fn held_before(
    holdings: &BTreeMap<InstrumentId, Vec<(UnixMs, i64)>>,
    instrument: &InstrumentId,
    time: UnixMs,
) -> i64 {
    holdings.get(instrument).map_or(0, |steps| {
        let next = steps.partition_point(|(at, _)| *at < time);
        next.checked_sub(1).map_or(0, |last| steps[last].1)
    })
}

/// Notional and funding in cents; funding is positive when the holder pays.
fn funding_amounts(
    instrument: InstrumentId,
    signed_qty_units: i64,
    mark_price: Price,
    rate_e10: i64,
) -> Result<(i64, i64), PaperError> {
    if mark_price.units <= 0 {
        return Err(PaperError::InvalidOrder(
            "funding mark price must be positive".to_owned(),
        ));
    }
    let contract_size = instrument.contract_size.map(|cs| cs.as_f64());
    let qty = Qty::from_units(signed_qty_units.abs());
    let notional = notional_cents(mark_price, qty, contract_size)?;
    let paid = i128::from(notional)
        .checked_mul(i128::from(rate_e10))
        .map(|product| product * i128::from(signed_qty_units.signum()))
        .ok_or_else(|| PaperError::InvalidOrder("funding overflow".to_owned()))?;
    Ok((notional, round_div_half_away(paid, FUNDING_RATE_SCALE)?))
}

fn mark_position(
    instrument: InstrumentId,
    side: PaperPositionSide,
    abs_qty: Qty,
    open_cost_cents: i64,
    net_realized_pnl_cents: i64,
    mark_price: Option<Price>,
) -> Result<(i64, i64, i64), PaperError> {
    let contract_size = instrument.contract_size.map(|cs| cs.as_f64());
    let (mark_value_cents, unrealized_pnl_cents) = if side == PaperPositionSide::Flat {
        (0, 0)
    } else if let Some(mp) = mark_price {
        let mv = notional_cents(mp, abs_qty, contract_size)?;
        let upnl = match side {
            PaperPositionSide::Long => mv - open_cost_cents,
            PaperPositionSide::Short => open_cost_cents - mv,
            PaperPositionSide::Flat => 0,
        };
        (mv, upnl)
    } else {
        (open_cost_cents, 0)
    };
    let total_pnl_cents = net_realized_pnl_cents
        .checked_add(unrealized_pnl_cents)
        .ok_or_else(|| PaperError::InvalidOrder("total pnl overflow".to_owned()))?;
    Ok((mark_value_cents, unrealized_pnl_cents, total_pnl_cents))
}

/// A computed but not yet applied re-mark of the cached fold.
struct Remark {
    /// Position index, mark, mark value, unrealized and total P&L.
    position: Option<(usize, Price, i64, i64, i64)>,
    instrument: InstrumentId,
    unrealized_excluding_instrument: i64,
    unrealized_pnl_cents: i64,
    total_net_pnl_cents: i64,
    equity_cents: i64,
    marked_unrealized_e8: Option<i128>,
    unrealized_pnl_e8: i128,
    total_net_pnl_e8: i128,
    equity_e8: i128,
    as_of: UnixMs,
}

#[derive(Debug, Clone, PartialEq)]
struct FoldedPaperState {
    brackets: BTreeMap<u64, Bracket>,
    /// Keyed by the parent's fill id.
    bracket_lots: BTreeMap<u64, BracketLot>,
    /// Ledger index of each instrument's latest closing or reversing fill.
    last_flat: BTreeMap<InstrumentId, u64>,
    /// Ledger index of the fill that opened each open position.
    open_episodes: BTreeMap<InstrumentId, u64>,
    /// Signed quantity after each fill, oldest first.
    holdings: BTreeMap<InstrumentId, Vec<(UnixMs, i64)>>,
    /// Settlement time of each instrument's latest funding entry.
    last_funding: BTreeMap<InstrumentId, UnixMs>,
    /// Exact `1e-8` quote-unit open cost per instrument for fast re-marking.
    open_cost_e8: BTreeMap<InstrumentId, i128>,
    /// Exact `1e-8` quote-unit unrealized P&L per instrument for fast re-marking.
    position_unrealized_e8: BTreeMap<InstrumentId, i128>,
    tickets: Vec<PaperTicket>,
    working_orders: Vec<PaperWorkingOrder>,
    chart_markers: Vec<PaperChartMarker>,
    positions: Vec<PaperPosition>,
    fee_entries: Vec<PaperFeeEntry>,
    summary: PaperAccountSummary,
}

impl FoldedPaperState {
    fn is_bracket_child(&self, order: &PaperWorkingOrder) -> bool {
        order.reduce_only
            && bracket_fill_id(order.oco_group.as_deref())
                .is_some_and(|id| self.bracket_lots.contains_key(&id))
    }

    fn plan_remark(&self, quote: &PaperMarketQuote) -> Result<Remark, PaperError> {
        let overflow = || PaperError::InvalidOrder("account pnl overflow".to_owned());
        let mut position = None;
        let mut others = 0i64;
        let mut marked = 0i64;
        let mut others_e8 = 0i128;
        let mut marked_e8 = 0i128;
        let mut marked_unrealized_e8 = None;
        for (index, p) in self.positions.iter().enumerate() {
            if p.instrument == quote.instrument {
                let (value, upnl, total) = mark_position(
                    p.instrument,
                    p.side,
                    p.abs_qty,
                    p.open_cost_cents,
                    p.net_realized_pnl_cents,
                    Some(quote.mark),
                )?;
                position = Some((index, quote.mark, value, upnl, total));
                marked = upnl;
                let cost_e8 = self
                    .open_cost_e8
                    .get(&p.instrument)
                    .copied()
                    .unwrap_or_else(|| i128::from(p.open_cost_cents) * SUB_CENT_PER_CENT);
                let upnl_e8 =
                    mark_position_e8(p.instrument, p.side, p.abs_qty, cost_e8, Some(quote.mark))?;
                marked_e8 = upnl_e8;
                marked_unrealized_e8 = Some(upnl_e8);
            } else {
                others = others
                    .checked_add(p.unrealized_pnl_cents)
                    .ok_or_else(overflow)?;
                let other_e8 = self
                    .position_unrealized_e8
                    .get(&p.instrument)
                    .copied()
                    .unwrap_or_else(|| i128::from(p.unrealized_pnl_cents) * SUB_CENT_PER_CENT);
                others_e8 = others_e8.checked_add(other_e8).ok_or_else(overflow)?;
            }
        }
        let unrealized = others.checked_add(marked).ok_or_else(overflow)?;
        let unrealized_pnl_e8 = others_e8.checked_add(marked_e8).ok_or_else(overflow)?;
        let sub_cent = self.summary.sub_cent.unwrap_or_default();
        Ok(Remark {
            position,
            instrument: quote.instrument,
            unrealized_excluding_instrument: others,
            unrealized_pnl_cents: unrealized,
            total_net_pnl_cents: self
                .summary
                .net_realized_pnl_cents
                .checked_add(unrealized)
                .ok_or_else(overflow)?,
            equity_cents: self
                .summary
                .cash_balance_cents
                .checked_add(unrealized)
                .ok_or_else(overflow)?,
            marked_unrealized_e8,
            unrealized_pnl_e8,
            total_net_pnl_e8: sub_cent
                .net_realized_pnl_e8
                .checked_add(unrealized_pnl_e8)
                .ok_or_else(overflow)?,
            equity_e8: sub_cent
                .cash_balance_e8
                .checked_add(unrealized_pnl_e8)
                .ok_or_else(overflow)?,
            as_of: self.summary.as_of.max(quote.as_of),
        })
    }

    fn apply_remark(&mut self, remark: Remark) {
        if let Some((index, mark, value, upnl, total)) = remark.position
            && let Some(p) = self.positions.get_mut(index)
        {
            p.mark_price = Some(mark);
            p.mark_value_cents = value;
            p.unrealized_pnl_cents = upnl;
            p.total_pnl_cents = total;
        }
        if let Some(upnl_e8) = remark.marked_unrealized_e8 {
            self.position_unrealized_e8
                .insert(remark.instrument, upnl_e8);
        }
        self.summary.unrealized_pnl_cents = remark.unrealized_pnl_cents;
        self.summary.total_net_pnl_cents = remark.total_net_pnl_cents;
        self.summary.equity_cents = remark.equity_cents;
        if let Some(sub) = self.summary.sub_cent.as_mut() {
            sub.unrealized_pnl_e8 = remark.unrealized_pnl_e8;
            sub.total_net_pnl_e8 = remark.total_net_pnl_e8;
            sub.equity_e8 = remark.equity_e8;
        }
        self.summary.as_of = remark.as_of;
    }
}

struct PositionAccum {
    instrument: InstrumentId,
    signed_qty_units: i64,
    open_cost_cents: i64,
    open_cost_e8: i128,
    gross_realized_pnl_cents: i64,
    gross_realized_pnl_e8: i128,
    fees_paid_cents: i64,
    fees_paid_e8: i128,
    funding_paid_cents: i64,
    funding_paid_e8: i128,
    fill_count: u64,
    source_ledger_events: Vec<u64>,
}

struct TicketAccum {
    order_id: u64,
    instrument: InstrumentId,
    side: PaperOrderSide,
    order_type: PaperOrderType,
    time_in_force: PaperTimeInForce,
    status: PaperTicketStatus,
    submitted_qty: Qty,
    filled_qty: Qty,
    remaining_qty: Qty,
    submitted_price: Price,
    weighted_price_qty_sum: i128,
    notional_cents: i64,
    fee_cents: i64,
    gross_realized_pnl_cents: i64,
    submitted_at: UnixMs,
    effective_at: UnixMs,
    last_event_at: UnixMs,
    reduce_only: bool,
    post_only: bool,
    oco_group: Option<String>,
    replaces_order_id: Option<u64>,
    replaced_by_order_id: Option<u64>,
    rejection_reason: Option<String>,
    cancel_reason: Option<String>,
    client_tag: Option<String>,
    paper_label: PaperLabel,
    transport: PaperTransportMode,
    source_ledger_events: Vec<u64>,
}

struct TriggeredOrder {
    order: PaperWorkingOrder,
    fill_price: Price,
    liquidity: PaperLiquidityRole,
    /// Set when trades working through the queue filled this much.
    queue_units: Option<i64>,
}

struct FillTransition {
    effect: PaperPositionEffect,
    gross_realized_pnl_cents: i64,
    new_signed_qty_units: i64,
    new_open_cost_cents: i64,
}

fn is_reduce_only_valid(current_signed_qty: i64, side: PaperOrderSide) -> bool {
    match side {
        PaperOrderSide::Buy => current_signed_qty < 0,
        PaperOrderSide::Sell => current_signed_qty > 0,
    }
}

fn round_div_half_away(num: i128, den: i128) -> Result<i64, PaperError> {
    if den <= 0 {
        return Err(PaperError::InvalidConfig(
            "division denominator must be positive".to_owned(),
        ));
    }
    let abs_num = num.unsigned_abs();
    let abs_den = den as u128;
    let quot = (abs_num + (abs_den / 2)) / abs_den;
    let signed = if num < 0 {
        -(quot as i128)
    } else {
        quot as i128
    };
    i64::try_from(signed)
        .map_err(|_| PaperError::InvalidOrder("monetary calculation overflowed i64".to_owned()))
}

fn validate_contract_size(cs: f64) -> Result<i128, PaperError> {
    if !cs.is_finite() || cs <= 0.0 {
        return Err(PaperError::InvalidConfig(
            "contract_size must be positive and finite".to_owned(),
        ));
    }
    let scaled_f = (cs * CONTRACT_SCALE as f64).round();
    if !scaled_f.is_finite() || scaled_f <= 0.0 || scaled_f >= (i128::MAX as f64) {
        return Err(PaperError::InvalidConfig(
            "contract_size out of supported range".to_owned(),
        ));
    }
    Ok(scaled_f as i128)
}

fn notional_cents(price: Price, qty: Qty, contract_size: Option<f64>) -> Result<i64, PaperError> {
    if price.units < 0 || qty.units < 0 {
        return Err(PaperError::InvalidOrder(
            "price and qty must be non-negative".to_owned(),
        ));
    }
    match contract_size {
        None => {
            let raw = i128::from(price.units)
                .checked_mul(i128::from(qty.units))
                .ok_or_else(|| {
                    PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                })?;
            round_div_half_away(raw, CENT_DIVISOR_NO_CS)
        }
        Some(cs) => {
            let cs_scaled = validate_contract_size(cs)?;
            if (cs - 1.0).abs() <= f64::EPSILON {
                let raw = i128::from(price.units)
                    .checked_mul(i128::from(qty.units))
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                round_div_half_away(raw, CENT_DIVISOR_NO_CS)
            } else {
                let raw = i128::from(price.units)
                    .checked_mul(i128::from(qty.units))
                    .and_then(|v| v.checked_mul(cs_scaled))
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                round_div_half_away(raw, CENT_DIVISOR_WITH_CS)
            }
        }
    }
}

/// Half-away-from-zero fixed-point division returning `i128` without cent truncation.
pub fn round_div_half_away_i128(num: i128, den: i128) -> Result<i128, PaperError> {
    if den <= 0 {
        return Err(PaperError::InvalidConfig(
            "division denominator must be positive".to_owned(),
        ));
    }
    let abs_num = num.unsigned_abs();
    let abs_den = den as u128;
    let quot = (abs_num + (abs_den / 2)) / abs_den;
    if num < 0 {
        i128::try_from(quot)
            .ok()
            .and_then(|v| v.checked_neg())
            .ok_or_else(|| {
                PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
            })
    } else {
        i128::try_from(quot).map_err(|_| {
            PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
        })
    }
}

/// Computes exact notional in sub-cent (`1e-8` quote) fixed-point units.
pub fn notional_e8(price: Price, qty: Qty, contract_size: Option<f64>) -> Result<i128, PaperError> {
    if price.units < 0 || qty.units < 0 {
        return Err(PaperError::InvalidOrder(
            "price and qty must be non-negative".to_owned(),
        ));
    }
    match contract_size {
        None => {
            let raw = i128::from(price.units)
                .checked_mul(i128::from(qty.units))
                .ok_or_else(|| {
                    PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                })?;
            round_div_half_away_i128(raw, SUB_CENT_DIVISOR_NO_CS)
        }
        Some(cs) => {
            let cs_scaled = validate_contract_size(cs)?;
            if (cs - 1.0).abs() <= f64::EPSILON {
                let raw = i128::from(price.units)
                    .checked_mul(i128::from(qty.units))
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                round_div_half_away_i128(raw, SUB_CENT_DIVISOR_NO_CS)
            } else {
                let raw = i128::from(price.units)
                    .checked_mul(i128::from(qty.units))
                    .and_then(|v| v.checked_mul(cs_scaled))
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                round_div_half_away_i128(raw, SUB_CENT_DIVISOR_WITH_CS)
            }
        }
    }
}

/// Computes exact fee in sub-cent (`1e-8` quote) fixed-point units from `notional_e8` and `fee_bps`.
pub fn fee_e8_from_notional(notional_e8: i128, fee_bps: u32) -> Result<i128, PaperError> {
    let raw = notional_e8
        .abs()
        .checked_mul(i128::from(fee_bps))
        .ok_or_else(|| PaperError::InvalidOrder("fee calculation overflowed i128".to_owned()))?;
    round_div_half_away_i128(raw, 10_000)
}

/// Computes exact funding `(notional_e8, funding_e8)` in `1e-8` quote units.
/// Funding is positive when the holder pays, negative when received.
pub fn funding_e8(
    instrument: InstrumentId,
    signed_qty_units: i64,
    mark_price: Price,
    rate_e10: i64,
) -> Result<(i128, i128), PaperError> {
    if mark_price.units <= 0 {
        return Err(PaperError::InvalidOrder(
            "funding mark price must be positive".to_owned(),
        ));
    }
    let contract_size = instrument.contract_size.map(|cs| cs.as_f64());
    let qty = Qty::from_units(signed_qty_units.abs());
    let notional = notional_e8(mark_price, qty, contract_size)?;
    let paid = notional
        .checked_mul(i128::from(rate_e10))
        .and_then(|product| product.checked_mul(i128::from(signed_qty_units.signum())))
        .ok_or_else(|| PaperError::InvalidOrder("funding overflow".to_owned()))?;
    Ok((
        notional,
        round_div_half_away_i128(paid, FUNDING_RATE_SCALE)?,
    ))
}

fn mark_position_e8(
    instrument: InstrumentId,
    side: PaperPositionSide,
    abs_qty: Qty,
    open_cost_e8: i128,
    mark_price: Option<Price>,
) -> Result<i128, PaperError> {
    if side == PaperPositionSide::Flat {
        return Ok(0);
    }
    let Some(mp) = mark_price else {
        return Ok(0);
    };
    let contract_size = instrument.contract_size.map(|cs| cs.as_f64());
    let mv_e8 = notional_e8(mp, abs_qty, contract_size)?;
    Ok(match side {
        PaperPositionSide::Long => mv_e8 - open_cost_e8,
        PaperPositionSide::Short => open_cost_e8 - mv_e8,
        PaperPositionSide::Flat => 0,
    })
}

struct FillTransitionE8 {
    gross_realized_pnl_e8: i128,
    new_signed_qty_units: i64,
    new_open_cost_e8: i128,
}

fn apply_fill_to_position_e8(
    signed_qty_units: i64,
    open_cost_e8: i128,
    side: PaperOrderSide,
    fill_qty: Qty,
    notional_e8: i128,
) -> Result<FillTransitionE8, PaperError> {
    let fill_abs = fill_qty.units;
    if fill_abs <= 0 {
        return Err(PaperError::InvalidOrder(
            "fill_qty must be positive".to_owned(),
        ));
    }
    let fill_signed = side
        .signed_multiplier()
        .checked_mul(fill_abs)
        .ok_or_else(|| PaperError::InvalidOrder("fill quantity overflow".to_owned()))?;

    if signed_qty_units == 0 {
        return Ok(FillTransitionE8 {
            gross_realized_pnl_e8: 0,
            new_signed_qty_units: fill_signed,
            new_open_cost_e8: notional_e8,
        });
    }

    let same_direction =
        (signed_qty_units > 0 && fill_signed > 0) || (signed_qty_units < 0 && fill_signed < 0);
    if same_direction {
        let new_signed = signed_qty_units
            .checked_add(fill_signed)
            .ok_or_else(|| PaperError::InvalidOrder("position qty overflow".to_owned()))?;
        let new_cost = open_cost_e8
            .checked_add(notional_e8)
            .ok_or_else(|| PaperError::InvalidOrder("position cost overflow".to_owned()))?;
        return Ok(FillTransitionE8 {
            gross_realized_pnl_e8: 0,
            new_signed_qty_units: new_signed,
            new_open_cost_e8: new_cost,
        });
    }

    let open_abs = signed_qty_units.abs();
    let new_signed = signed_qty_units + fill_signed;
    let is_long = signed_qty_units > 0;

    if fill_abs < open_abs {
        let closed_cost = round_div_half_away_i128(
            open_cost_e8
                .checked_mul(i128::from(fill_abs))
                .ok_or_else(|| PaperError::InvalidOrder("position cost overflow".to_owned()))?,
            i128::from(open_abs),
        )?;
        let gross_realized = if is_long {
            notional_e8 - closed_cost
        } else {
            closed_cost - notional_e8
        };
        Ok(FillTransitionE8 {
            gross_realized_pnl_e8: gross_realized,
            new_signed_qty_units: new_signed,
            new_open_cost_e8: open_cost_e8 - closed_cost,
        })
    } else if fill_abs == open_abs {
        let gross_realized = if is_long {
            notional_e8 - open_cost_e8
        } else {
            open_cost_e8 - notional_e8
        };
        Ok(FillTransitionE8 {
            gross_realized_pnl_e8: gross_realized,
            new_signed_qty_units: 0,
            new_open_cost_e8: 0,
        })
    } else {
        let close_notional = round_div_half_away_i128(
            notional_e8
                .checked_mul(i128::from(open_abs))
                .ok_or_else(|| PaperError::InvalidOrder("position notional overflow".to_owned()))?,
            i128::from(fill_abs),
        )?;
        let open_notional = notional_e8 - close_notional;
        let gross_realized = if is_long {
            close_notional - open_cost_e8
        } else {
            open_cost_e8 - close_notional
        };
        Ok(FillTransitionE8 {
            gross_realized_pnl_e8: gross_realized,
            new_signed_qty_units: new_signed,
            new_open_cost_e8: open_notional,
        })
    }
}

fn fee_cents_from_notional(notional_cents: i64, fee_bps: u32) -> Result<i64, PaperError> {
    let raw = i128::from(notional_cents).abs() * i128::from(fee_bps);
    round_div_half_away(raw, 10_000)
}

fn price_from_cost_and_qty(
    open_cost_cents: i64,
    abs_qty_units: i64,
    contract_size: Option<f64>,
) -> Result<Option<Price>, PaperError> {
    if abs_qty_units <= 0 {
        return Ok(None);
    }
    let price_units = match contract_size {
        None => {
            let num = i128::from(open_cost_cents)
                .checked_mul(CENT_DIVISOR_NO_CS)
                .ok_or_else(|| {
                    PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                })?;
            round_div_half_away(num, i128::from(abs_qty_units))?
        }
        Some(cs) => {
            let cs_scaled = validate_contract_size(cs)?;
            if (cs - 1.0).abs() <= f64::EPSILON {
                let num = i128::from(open_cost_cents)
                    .checked_mul(CENT_DIVISOR_NO_CS)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                round_div_half_away(num, i128::from(abs_qty_units))?
            } else {
                let num = i128::from(open_cost_cents)
                    .checked_mul(CENT_DIVISOR_WITH_CS)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                let den = i128::from(abs_qty_units)
                    .checked_mul(cs_scaled)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("monetary calculation overflowed i128".to_owned())
                    })?;
                round_div_half_away(num, den)?
            }
        }
    };
    Ok(Some(Price::from_units(price_units)))
}

fn apply_fill_to_position(
    signed_qty_units: i64,
    open_cost_cents: i64,
    side: PaperOrderSide,
    fill_qty: Qty,
    notional_cents: i64,
) -> Result<FillTransition, PaperError> {
    let fill_abs = fill_qty.units;
    if fill_abs <= 0 {
        return Err(PaperError::InvalidOrder(
            "fill_qty must be positive".to_owned(),
        ));
    }
    let fill_signed = side
        .signed_multiplier()
        .checked_mul(fill_abs)
        .ok_or_else(|| PaperError::InvalidOrder("fill quantity overflow".to_owned()))?;

    if signed_qty_units == 0 {
        return Ok(FillTransition {
            effect: PaperPositionEffect::Open,
            gross_realized_pnl_cents: 0,
            new_signed_qty_units: fill_signed,
            new_open_cost_cents: notional_cents,
        });
    }

    let same_direction =
        (signed_qty_units > 0 && fill_signed > 0) || (signed_qty_units < 0 && fill_signed < 0);
    if same_direction {
        let new_signed = signed_qty_units
            .checked_add(fill_signed)
            .ok_or_else(|| PaperError::InvalidOrder("position qty overflow".to_owned()))?;
        let new_cost = open_cost_cents
            .checked_add(notional_cents)
            .ok_or_else(|| PaperError::InvalidOrder("position cost overflow".to_owned()))?;
        return Ok(FillTransition {
            effect: PaperPositionEffect::Increase,
            gross_realized_pnl_cents: 0,
            new_signed_qty_units: new_signed,
            new_open_cost_cents: new_cost,
        });
    }

    let open_abs = signed_qty_units.abs();
    let new_signed = signed_qty_units + fill_signed;
    let is_long = signed_qty_units > 0;

    if fill_abs < open_abs {
        let closed_cost = round_div_half_away(
            i128::from(open_cost_cents) * i128::from(fill_abs),
            i128::from(open_abs),
        )?;
        let gross_realized = if is_long {
            notional_cents - closed_cost
        } else {
            closed_cost - notional_cents
        };
        Ok(FillTransition {
            effect: PaperPositionEffect::Reduce,
            gross_realized_pnl_cents: gross_realized,
            new_signed_qty_units: new_signed,
            new_open_cost_cents: open_cost_cents - closed_cost,
        })
    } else if fill_abs == open_abs {
        let closed_cost = open_cost_cents;
        let gross_realized = if is_long {
            notional_cents - closed_cost
        } else {
            closed_cost - notional_cents
        };
        Ok(FillTransition {
            effect: PaperPositionEffect::Close,
            gross_realized_pnl_cents: gross_realized,
            new_signed_qty_units: 0,
            new_open_cost_cents: 0,
        })
    } else {
        let close_notional = round_div_half_away(
            i128::from(notional_cents) * i128::from(open_abs),
            i128::from(fill_abs),
        )?;
        let open_notional = notional_cents - close_notional;
        let closed_cost = open_cost_cents;
        let gross_realized = if is_long {
            close_notional - closed_cost
        } else {
            closed_cost - close_notional
        };
        Ok(FillTransition {
            effect: PaperPositionEffect::Flip,
            gross_realized_pnl_cents: gross_realized,
            new_signed_qty_units: new_signed,
            new_open_cost_cents: open_notional,
        })
    }
}

fn apply_half_spread(
    price: Price,
    side: PaperOrderSide,
    spread_bps: u32,
    step: Option<PriceStep>,
) -> Price {
    if spread_bps == 0 {
        return price;
    }
    let factor = match side {
        PaperOrderSide::Buy => 20_000_i128 + i128::from(spread_bps),
        PaperOrderSide::Sell => (20_000_i128 - i128::from(spread_bps)).max(0),
    };
    let units = ((i128::from(price.units) * factor + 10_000) / 20_000) as i64;
    let adjusted = Price::from_units(units);
    match step {
        Some(s) => adjusted.round_to_step(s),
        None => adjusted,
    }
}

fn effective_quote_bid_ask(
    quote: &PaperMarketQuote,
    spread_bps: u32,
) -> (Option<Price>, Option<Price>) {
    if spread_bps == 0 {
        return (quote.bid, quote.ask);
    }
    let mid = match (quote.bid, quote.ask) {
        (Some(b), Some(a)) => Price::from_units(b.units.saturating_add(a.units) / 2),
        _ => quote.last.unwrap_or(quote.mark),
    };
    let syn_bid = apply_half_spread(mid, PaperOrderSide::Sell, spread_bps, quote.price_step);
    let syn_ask = apply_half_spread(mid, PaperOrderSide::Buy, spread_bps, quote.price_step);
    let eff_bid = Some(quote.bid.map_or(syn_bid, |b| b.min(syn_bid)));
    let eff_ask = Some(quote.ask.map_or(syn_ask, |a| a.max(syn_ask)));
    (eff_bid, eff_ask)
}

fn quote_taker_base_price(
    quote: &PaperMarketQuote,
    side: PaperOrderSide,
    spread_bps: u32,
) -> Price {
    let (eff_bid, eff_ask) = effective_quote_bid_ask(quote, spread_bps);
    match side {
        PaperOrderSide::Buy => eff_ask.or(quote.last).unwrap_or(quote.mark),
        PaperOrderSide::Sell => eff_bid.or(quote.last).unwrap_or(quote.mark),
    }
}

fn apply_slippage(
    price: Price,
    side: PaperOrderSide,
    slippage_bps: u32,
    step: Option<PriceStep>,
) -> Price {
    if slippage_bps == 0 {
        return price;
    }
    let factor = match side {
        PaperOrderSide::Buy => 10_000_i128 + i128::from(slippage_bps),
        PaperOrderSide::Sell => (10_000_i128 - i128::from(slippage_bps)).max(0),
    };
    let units = ((i128::from(price.units) * factor + 5_000) / 10_000) as i64;
    let slipped = Price::from_units(units);
    match step {
        Some(s) => slipped.round_to_step(s),
        None => slipped,
    }
}

fn is_post_only_crossing(
    side: PaperOrderSide,
    limit_price: Price,
    quote: &PaperMarketQuote,
    spread_bps: u32,
) -> bool {
    // Only check L1 book cross when explicit L1 quotes exist (never invent L1 from candle bars).
    if quote.bid.is_none() && quote.ask.is_none() {
        return false;
    }
    let (eff_bid, eff_ask) = effective_quote_bid_ask(quote, spread_bps);
    match side {
        PaperOrderSide::Buy => eff_ask.is_some_and(|a| a <= limit_price),
        PaperOrderSide::Sell => eff_bid.is_some_and(|b| b >= limit_price),
    }
}

fn available_l1_fill_cap(
    config: &PaperConfig,
    quote: &PaperMarketQuote,
    side: PaperOrderSide,
) -> Option<Qty> {
    let side_cap = match side {
        PaperOrderSide::Buy => quote.available_ask_qty,
        PaperOrderSide::Sell => quote.available_bid_qty,
    };
    match (side_cap, config.max_fill_qty_per_quote) {
        (Some(a), Some(b)) => Some(Qty::from_units(a.units.min(b.units))),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn bar_fill_cap(config: &PaperConfig, quote: &PaperMarketQuote) -> Result<Option<Qty>, PaperError> {
    let Some(vol) = quote.bar_volume else {
        return Ok(None);
    };
    if vol.units < 0 {
        return Err(PaperError::InvalidOrder(
            "bar_volume cannot be negative".to_owned(),
        ));
    }
    match config.max_bar_participation_bps {
        Some(bps) => {
            let units = round_div_half_away(i128::from(vol.units) * i128::from(bps), 10_000)?;
            Ok(Some(Qty::from_units(units)))
        }
        None => Ok(Some(vol)),
    }
}

fn consume_quote_side_liquidity(quote: &mut PaperMarketQuote, side: PaperOrderSide, filled: Qty) {
    match side {
        PaperOrderSide::Buy => {
            if let Some(avail) = quote.available_ask_qty {
                quote.available_ask_qty =
                    Some(Qty::from_units((avail.units - filled.units).max(0)));
            }
        }
        PaperOrderSide::Sell => {
            if let Some(avail) = quote.available_bid_qty {
                quote.available_bid_qty =
                    Some(Qty::from_units((avail.units - filled.units).max(0)));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_risk_rejection(
    config: &PaperConfig,
    current_signed_qty: i64,
    total_open_cost_cents: i64,
    cash_balance_cents: i64,
    side: PaperOrderSide,
    qty: Qty,
    est_price: Price,
    reduce_only: bool,
    protective_exit: bool,
    contract_size: Option<f64>,
) -> Result<Option<String>, PaperError> {
    // Estimate notional only for a configured monetary gate that needs it.
    // Computing it unconditionally made resting huge-qty/huge-price orders
    // fail at submit instead of failing atomically at fill time, where the
    // actual fill_price/fill_qty notional is evaluated on planned state.
    if let Some(max_notional) = config.max_order_notional_cents
        && !protective_exit
    {
        let est_notional = notional_cents(est_price, qty, contract_size)?;
        if est_notional > max_notional {
            return Ok(Some(format!(
                "order notional {est_notional} cents exceeds max_order_notional_cents {max_notional}"
            )));
        }
    }

    let delta_signed = side
        .signed_multiplier()
        .checked_mul(qty.units)
        .ok_or_else(|| PaperError::InvalidOrder("order qty overflow".to_owned()))?;
    let projected_signed = current_signed_qty
        .checked_add(delta_signed)
        .ok_or_else(|| PaperError::InvalidOrder("projected position overflow".to_owned()))?;

    if !config.allow_short && !reduce_only && projected_signed < 0 {
        return Ok(Some(
            "short selling is disabled by paper configuration".to_owned(),
        ));
    }

    let current_abs = current_signed_qty.abs();
    let projected_abs = projected_signed.abs();
    // A reversal opens new exposure even when the resulting position is smaller.
    let flips = current_signed_qty != 0
        && projected_signed != 0
        && projected_signed.signum() != current_signed_qty.signum();
    let increases_exposure = projected_abs > current_abs || flips;

    if let Some(max_pos) = config.max_position_abs_qty
        && increases_exposure
        && projected_abs > max_pos.units
    {
        return Ok(Some(format!(
            "projected position qty {} exceeds max_position_abs_qty {}",
            projected_abs, max_pos.units
        )));
    }

    if config.enforce_cash_balance && !reduce_only && increases_exposure {
        let est_notional = notional_cents(est_price, qty, contract_size)?;
        let est_fee = fee_cents_from_notional(est_notional, config.taker_fee_bps)?;
        let available_cash = cash_balance_cents.saturating_sub(total_open_cost_cents);
        let required_cash = est_notional
            .checked_add(est_fee)
            .ok_or_else(|| PaperError::InvalidOrder("required cash overflow".to_owned()))?;
        if required_cash > available_cash {
            return Ok(Some(format!(
                "insufficient paper cash balance: required {required_cash} cents, available {available_cash} cents"
            )));
        }
    }

    Ok(None)
}

/// Whether an order only shrinks an open position: opposite side and no larger.
fn is_strict_reduction(current_signed_qty: i64, side: PaperOrderSide, qty: Qty) -> bool {
    is_reduce_only_valid(current_signed_qty, side)
        && qty.units.unsigned_abs() <= current_signed_qty.unsigned_abs()
}

struct LimitCheck<'a> {
    limits: &'a RiskLimits,
    lock: Option<&'a RiskLock>,
    as_of: UnixMs,
    /// Not reduce-only and not a strict reduction; a reversal counts.
    increases: bool,
    current_signed_qty: i64,
    instrument_open_cost_cents: i64,
    total_open_cost_cents: i64,
    open_positions: usize,
    qty: Qty,
    price: Price,
    contract_size: Option<f64>,
}

/// Lock and account-limit checks, applied at submit and again at fill time.
fn evaluate_limit_rejection(check: &LimitCheck<'_>) -> Result<Option<String>, PaperError> {
    if !check.increases {
        return Ok(None);
    }
    if let Some(lock) = check.lock {
        return Ok(Some(format!(
            "risk locked ({:?}): {}",
            lock.reason, lock.detail
        )));
    }
    let limits = check.limits;
    if let Some(hours) = limits.trading_hours
        && !hours.contains(check.as_of)
    {
        return Ok(Some(format!(
            "outside trading hours {}-{} New York",
            crate::risk::format_clock_minutes(hours.start_min),
            crate::risk::format_clock_minutes(hours.end_min)
        )));
    }
    if let Some(max) = limits.max_open_positions
        && check.current_signed_qty == 0
        && check.open_positions as u64 >= u64::from(max)
    {
        return Ok(Some(format!("max_open_positions {max} reached")));
    }
    if limits.max_gross_exposure_cents.is_none() && limits.max_symbol_exposure_cents.is_none() {
        return Ok(None);
    }
    let notional = notional_cents(check.price, check.qty, check.contract_size)?;
    for (name, max, held) in [
        (
            "max_gross_exposure_cents",
            limits.max_gross_exposure_cents,
            check.total_open_cost_cents,
        ),
        (
            "max_symbol_exposure_cents",
            limits.max_symbol_exposure_cents,
            check.instrument_open_cost_cents,
        ),
    ] {
        if let Some(max) = max {
            let exposure = held.saturating_add(notional);
            if exposure > max {
                return Ok(Some(format!(
                    "exposure {exposure} cents exceeds {name} {max}"
                )));
            }
        }
    }
    Ok(None)
}

fn risk_per_trade_rejection(
    limits: &RiskLimits,
    equity_cents: i64,
    bracket: Bracket,
    entry: Price,
    qty: Qty,
    contract_size: Option<f64>,
) -> Result<Option<String>, PaperError> {
    let Some(bps) = limits.max_risk_per_trade_bps else {
        return Ok(None);
    };
    let Some(stop) = bracket.stop else {
        return Ok(Some(
            "max_risk_per_trade_bps requires a bracket stop".to_owned(),
        ));
    };
    let loss = notional_cents(entry, qty, contract_size)?
        .saturating_sub(notional_cents(stop, qty, contract_size)?)
        .saturating_abs();
    let budget = i128::from(equity_cents.max(0)) * i128::from(bps) / 10_000;
    Ok((i128::from(loss) > budget)
        .then(|| format!("loss at stop {loss} cents exceeds the per-trade budget {budget} cents")))
}

fn is_limit_touch_without_fill(
    side: PaperOrderSide,
    limit_price: Price,
    quote: PaperMarketQuote,
) -> bool {
    if quote.bar_high.is_some() || quote.bar_low.is_some() {
        let l1_cross = match side {
            PaperOrderSide::Buy => quote.ask.is_some_and(|a| a <= limit_price),
            PaperOrderSide::Sell => quote.bid.is_some_and(|b| b >= limit_price),
        };
        if l1_cross {
            return false;
        }
        return match side {
            PaperOrderSide::Buy => quote.bar_low == Some(limit_price),
            PaperOrderSide::Sell => quote.bar_high == Some(limit_price),
        };
    }
    if quote.bid.is_none() && quote.ask.is_none() {
        return quote.last == Some(limit_price);
    }
    false
}

fn evaluate_immediate_fill(
    order_type: PaperOrderType,
    side: PaperOrderSide,
    quote: PaperMarketQuote,
    spread_bps: u32,
    slippage_bps: u32,
) -> Option<(Price, PaperLiquidityRole)> {
    match order_type {
        PaperOrderType::Market => {
            let base = quote_taker_base_price(&quote, side, spread_bps);
            let fill_price = apply_slippage(base, side, slippage_bps, quote.price_step);
            Some((fill_price, PaperLiquidityRole::Taker))
        }
        PaperOrderType::Limit { limit_price } => {
            let (eff_bid, eff_ask) = effective_quote_bid_ask(&quote, spread_bps);
            match side {
                PaperOrderSide::Buy => {
                    let ask = eff_ask?;
                    if ask <= limit_price {
                        let slipped = apply_slippage(ask, side, slippage_bps, quote.price_step)
                            .min(limit_price);
                        Some((slipped, PaperLiquidityRole::Taker))
                    } else {
                        None
                    }
                }
                PaperOrderSide::Sell => {
                    let bid = eff_bid?;
                    if bid >= limit_price {
                        let slipped = apply_slippage(bid, side, slippage_bps, quote.price_step)
                            .max(limit_price);
                        Some((slipped, PaperLiquidityRole::Taker))
                    } else {
                        None
                    }
                }
            }
        }
        PaperOrderType::StopMarket { stop_price } => {
            evaluate_stop_fill(stop_price, side, quote, spread_bps, slippage_bps)
        }
    }
}

fn evaluate_resting_fill(
    order_type: PaperOrderType,
    side: PaperOrderSide,
    quote: PaperMarketQuote,
    spread_bps: u32,
    slippage_bps: u32,
) -> Option<(Price, PaperLiquidityRole)> {
    match order_type {
        PaperOrderType::Market => {
            let base = quote_taker_base_price(&quote, side, spread_bps);
            let fill_price = apply_slippage(base, side, slippage_bps, quote.price_step);
            Some((fill_price, PaperLiquidityRole::Taker))
        }
        PaperOrderType::Limit { limit_price } => {
            let has_bar = quote.bar_high.is_some() || quote.bar_low.is_some();
            // Never infer queue fill from candle touch (`==`) or candle close (`quote.last`).
            match side {
                PaperOrderSide::Buy => {
                    let ask_cross = quote.ask.is_some_and(|a| a <= limit_price);
                    let bar_cross = quote.bar_low.is_some_and(|l| l < limit_price);
                    let trade_cross = !has_bar
                        && quote.ask.is_none()
                        && quote.last.is_some_and(|p| p < limit_price);
                    if ask_cross || bar_cross || trade_cross {
                        Some((limit_price, PaperLiquidityRole::Maker))
                    } else {
                        None
                    }
                }
                PaperOrderSide::Sell => {
                    let bid_cross = quote.bid.is_some_and(|b| b >= limit_price);
                    let bar_cross = quote.bar_high.is_some_and(|h| h > limit_price);
                    let trade_cross = !has_bar
                        && quote.bid.is_none()
                        && quote.last.is_some_and(|p| p > limit_price);
                    if bid_cross || bar_cross || trade_cross {
                        Some((limit_price, PaperLiquidityRole::Maker))
                    } else {
                        None
                    }
                }
            }
        }
        PaperOrderType::StopMarket { stop_price } => {
            evaluate_stop_fill(stop_price, side, quote, spread_bps, slippage_bps)
        }
    }
}

fn evaluate_stop_fill(
    stop_price: Price,
    side: PaperOrderSide,
    quote: PaperMarketQuote,
    spread_bps: u32,
    slippage_bps: u32,
) -> Option<(Price, PaperLiquidityRole)> {
    let (eff_bid, eff_ask) = if quote.bid.is_some() || quote.ask.is_some() {
        effective_quote_bid_ask(&quote, spread_bps)
    } else {
        (None, None)
    };
    match side {
        PaperOrderSide::Buy => {
            let triggered = eff_ask.is_some_and(|a| a >= stop_price)
                || quote.bar_high.is_some_and(|h| h >= stop_price)
                || quote.last.is_some_and(|p| p >= stop_price);
            if triggered {
                let stop_with_spread =
                    apply_half_spread(stop_price, side, spread_bps, quote.price_step);
                let base = eff_ask
                    .unwrap_or(stop_with_spread)
                    .max(stop_with_spread)
                    .max(stop_price);
                Some((
                    apply_slippage(base, side, slippage_bps, quote.price_step),
                    PaperLiquidityRole::Taker,
                ))
            } else {
                None
            }
        }
        PaperOrderSide::Sell => {
            let triggered = eff_bid.is_some_and(|b| b <= stop_price)
                || quote.bar_low.is_some_and(|l| l <= stop_price)
                || quote.last.is_some_and(|p| p <= stop_price);
            if triggered {
                let stop_with_spread =
                    apply_half_spread(stop_price, side, spread_bps, quote.price_step);
                let base = eff_bid
                    .unwrap_or(stop_with_spread)
                    .min(stop_with_spread)
                    .min(stop_price);
                Some((
                    apply_slippage(base, side, slippage_bps, quote.price_step),
                    PaperLiquidityRole::Taker,
                ))
            } else {
                None
            }
        }
    }
}

fn detect_bar_ambiguity(triggered: &[TriggeredOrder], current_signed_qty: i64) -> bool {
    if triggered.len() < 2 {
        return false;
    }
    let has_stop = triggered
        .iter()
        .any(|t| matches!(t.order.order_type, PaperOrderType::StopMarket { .. }));
    let has_limit = triggered
        .iter()
        .any(|t| matches!(t.order.order_type, PaperOrderType::Limit { .. }));
    if has_stop && has_limit {
        return true;
    }

    let has_buy = triggered
        .iter()
        .any(|t| t.order.side == PaperOrderSide::Buy);
    let has_sell = triggered
        .iter()
        .any(|t| t.order.side == PaperOrderSide::Sell);
    if has_buy && has_sell {
        return true;
    }

    // Multiple closing/exit orders competing for the same open position
    if current_signed_qty != 0 {
        let closing_side = if current_signed_qty > 0 {
            PaperOrderSide::Sell
        } else {
            PaperOrderSide::Buy
        };
        let exit_orders: Vec<&TriggeredOrder> = triggered
            .iter()
            .filter(|t| t.order.side == closing_side)
            .collect();
        if exit_orders.len() >= 2 {
            let total_exit_qty: i128 = exit_orders
                .iter()
                .map(|t| i128::from(t.order.remaining_qty.units))
                .sum();
            if total_exit_qty > i128::from(current_signed_qty.abs()) {
                return true;
            }
        }
    }

    false
}

fn sort_triggered_orders_pessimistic(triggered: &mut [TriggeredOrder], current_signed_qty: i64) {
    triggered.sort_by(|a, b| {
        let rank = |t: &TriggeredOrder| -> u8 {
            match t.order.order_type {
                PaperOrderType::StopMarket { .. } => 0,
                PaperOrderType::Market => 1,
                PaperOrderType::Limit { .. } => 2,
            }
        };
        let ra = rank(a);
        let rb = rank(b);
        if ra != rb {
            return ra.cmp(&rb);
        }
        // Within the same order-type tier on an exit side, evaluate worse fill price first.
        if current_signed_qty > 0
            && a.order.side == PaperOrderSide::Sell
            && b.order.side == PaperOrderSide::Sell
        {
            let cmp = a.fill_price.units.cmp(&b.fill_price.units);
            if cmp != std::cmp::Ordering::Equal {
                return cmp;
            }
        } else if current_signed_qty < 0
            && a.order.side == PaperOrderSide::Buy
            && b.order.side == PaperOrderSide::Buy
        {
            let cmp = b.fill_price.units.cmp(&a.fill_price.units);
            if cmp != std::cmp::Ordering::Equal {
                return cmp;
            }
        }
        a.order.order_id.cmp(&b.order.order_id)
    });
}

fn fold_ledger(
    ledger: &PaperLedger,
    market_marks: &BTreeMap<InstrumentId, PaperMarketQuote>,
) -> Result<FoldedPaperState, PaperError> {
    ledger.verify_integrity()?;

    let mut initialized = false;
    let mut initial_cash_cents = 0i64;
    let mut maker_fee_bps = 0u32;
    let mut taker_fee_bps = 0u32;
    let mut configured_tie_break = PaperBarTieBreak::StopFirstPessimistic;
    let mut ambiguous_bar_count = 0u64;
    let mut tickets_by_id: BTreeMap<u64, TicketAccum> = BTreeMap::new();
    let mut seen_fill_ids: BTreeSet<u64> = BTreeSet::new();
    let mut seen_delivery_keys: BTreeSet<String> = BTreeSet::new();
    let mut positions_by_inst: BTreeMap<InstrumentId, PositionAccum> = BTreeMap::new();
    let mut chart_markers: Vec<PaperChartMarker> = Vec::new();
    let mut fee_entries: Vec<PaperFeeEntry> = Vec::new();
    let mut last_ts = UnixMs::ZERO;
    let mut brackets: BTreeMap<u64, Bracket> = BTreeMap::new();
    let mut bracket_lots: BTreeMap<u64, BracketLot> = BTreeMap::new();
    let mut last_flat: BTreeMap<InstrumentId, u64> = BTreeMap::new();
    let mut open_episodes: BTreeMap<InstrumentId, u64> = BTreeMap::new();
    let mut holdings: BTreeMap<InstrumentId, Vec<(UnixMs, i64)>> = BTreeMap::new();
    let mut last_funding: BTreeMap<InstrumentId, UnixMs> = BTreeMap::new();

    for entry in &ledger.entries {
        last_ts = entry.timestamp;
        match &entry.kind {
            PaperLedgerEventKind::AccountInitialized {
                initial_cash_cents: init_cash,
                maker_fee_bps: maker_bps,
                taker_fee_bps: taker_bps,
                slippage_bps,
                spread_bps,
                order_latency_ms: _,
                ambiguous_bar_tie_break,
            } => {
                if initialized || entry.index != 0 {
                    return Err(PaperError::LedgerIntegrity(
                        "unexpected AccountInitialized entry".to_owned(),
                    ));
                }
                if *init_cash < 0 {
                    return Err(PaperError::InvalidConfig(
                        "initial_cash_cents cannot be negative".to_owned(),
                    ));
                }
                if *maker_bps > 10_000
                    || *taker_bps > 10_000
                    || *slippage_bps > 10_000
                    || *spread_bps > 10_000
                {
                    return Err(PaperError::InvalidConfig(
                        "fee_bps, slippage_bps, and spread_bps cannot exceed 10_000 bps (100%)"
                            .to_owned(),
                    ));
                }
                initialized = true;
                initial_cash_cents = *init_cash;
                maker_fee_bps = *maker_bps;
                taker_fee_bps = *taker_bps;
                configured_tie_break = *ambiguous_bar_tie_break;
            }
            PaperLedgerEventKind::OrderSubmitted {
                order_id,
                instrument,
                side,
                order_type,
                qty,
                time_in_force,
                reduce_only,
                submitted_price,
                client_tag,
                effective_at,
                post_only,
                oco_group,
                replaces_order_id,
            } => {
                if !initialized {
                    return Err(PaperError::LedgerIntegrity(
                        "OrderSubmitted before AccountInitialized".to_owned(),
                    ));
                }
                if tickets_by_id.contains_key(order_id) {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "duplicate order_id {order_id}"
                    )));
                }
                if let Some(cs) = instrument.contract_size {
                    validate_contract_size(cs.as_f64())?;
                }
                if qty.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "order qty must be positive".to_owned(),
                    ));
                }
                let eff_at = effective_at.unwrap_or(entry.timestamp);
                if eff_at < entry.timestamp {
                    return Err(PaperError::InvalidOrder(
                        "order effective_at cannot precede submission timestamp".to_owned(),
                    ));
                }
                if let Some(old_id) = replaces_order_id {
                    let old_ticket = tickets_by_id.get_mut(old_id).ok_or_else(|| {
                        PaperError::LedgerIntegrity(format!(
                            "replaces_order_id references unknown order_id {old_id}"
                        ))
                    })?;
                    if old_ticket.status != PaperTicketStatus::Cancelled {
                        return Err(PaperError::LedgerIntegrity(format!(
                            "replaced order_id {old_id} was not cancelled before replacement"
                        )));
                    }
                    if old_ticket.replaced_by_order_id.is_some() {
                        return Err(PaperError::LedgerIntegrity(format!(
                            "order_id {old_id} was already replaced"
                        )));
                    }
                    old_ticket.replaced_by_order_id = Some(*order_id);
                }
                let expected_submitted_price = match order_type {
                    PaperOrderType::Market => {
                        let Some(px) = *submitted_price else {
                            return Err(PaperError::ReconciliationMismatch {
                                field: format!("ledger[{}].submitted_price", entry.index),
                                expected: 1,
                                actual: 0,
                            });
                        };
                        if px.units <= 0 {
                            return Err(PaperError::InvalidOrder(
                                "submitted price must be positive".to_owned(),
                            ));
                        }
                        px
                    }
                    PaperOrderType::Limit { limit_price } => {
                        if limit_price.units <= 0 {
                            return Err(PaperError::InvalidOrder(
                                "limit price must be positive".to_owned(),
                            ));
                        }
                        check_eq_opt_price(
                            &format!("ledger[{}].submitted_price", entry.index),
                            Some(*limit_price),
                            *submitted_price,
                        )?;
                        *limit_price
                    }
                    PaperOrderType::StopMarket { stop_price } => {
                        if stop_price.units <= 0 {
                            return Err(PaperError::InvalidOrder(
                                "stop price must be positive".to_owned(),
                            ));
                        }
                        check_eq_opt_price(
                            &format!("ledger[{}].submitted_price", entry.index),
                            Some(*stop_price),
                            *submitted_price,
                        )?;
                        *stop_price
                    }
                };
                tickets_by_id.insert(
                    *order_id,
                    TicketAccum {
                        order_id: *order_id,
                        instrument: *instrument,
                        side: *side,
                        order_type: *order_type,
                        time_in_force: *time_in_force,
                        status: PaperTicketStatus::Working,
                        submitted_qty: *qty,
                        filled_qty: Qty::ZERO,
                        remaining_qty: *qty,
                        submitted_price: expected_submitted_price,
                        weighted_price_qty_sum: 0,
                        notional_cents: 0,
                        fee_cents: 0,
                        gross_realized_pnl_cents: 0,
                        submitted_at: entry.timestamp,
                        effective_at: eff_at,
                        last_event_at: entry.timestamp,
                        reduce_only: *reduce_only,
                        post_only: *post_only,
                        oco_group: oco_group.clone(),
                        replaces_order_id: *replaces_order_id,
                        replaced_by_order_id: None,
                        rejection_reason: None,
                        cancel_reason: None,
                        client_tag: client_tag.clone(),
                        paper_label: entry.paper_label.clone(),
                        transport: entry.transport,
                        source_ledger_events: vec![entry.index],
                    },
                );
                let marker_price = expected_submitted_price;
                chart_markers.push(PaperChartMarker {
                    marker_id: chart_markers.len() as u64,
                    ledger_event_index: entry.index,
                    order_id: *order_id,
                    fill_id: None,
                    instrument: *instrument,
                    time: entry.timestamp,
                    price: marker_price,
                    side: *side,
                    qty: *qty,
                    fee_cents: 0,
                    gross_realized_pnl_cents: 0,
                    net_realized_pnl_cents: 0,
                    kind: PaperMarkerKind::OrderSubmitted,
                    paper_label: entry.paper_label.clone(),
                    label_text: format!(
                        "{} SUBMIT {} {:.4} @ {:.2}",
                        entry.paper_label,
                        side,
                        qty.to_f64(),
                        marker_price.to_f64()
                    ),
                });
            }
            PaperLedgerEventKind::OrderFilled {
                order_id,
                fill_id,
                instrument,
                side,
                liquidity,
                fill_qty,
                fill_price,
                notional_cents: event_notional,
                fee_bps,
                fee_cents,
                gross_realized_pnl_cents,
                position_effect,
                delivery_key,
            } => {
                if !seen_fill_ids.insert(*fill_id) {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "duplicate fill_id {fill_id}"
                    )));
                }
                if let Some(key) = delivery_key {
                    if key.trim().is_empty() {
                        return Err(PaperError::LedgerIntegrity(format!(
                            "empty fill delivery_key on fill_id {fill_id}"
                        )));
                    }
                    if !seen_delivery_keys.insert(key.clone()) {
                        return Err(PaperError::LedgerIntegrity(format!(
                            "duplicate fill delivery_key {key:?}"
                        )));
                    }
                }
                let ticket = tickets_by_id.get_mut(order_id).ok_or_else(|| {
                    PaperError::LedgerIntegrity(format!(
                        "OrderFilled references unknown order_id {order_id}"
                    ))
                })?;
                if ticket.instrument != *instrument {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderFilled instrument mismatch on order_id {order_id}"
                    )));
                }
                if ticket.side != *side {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderFilled side mismatch on order_id {order_id}"
                    )));
                }
                if !matches!(
                    ticket.status,
                    PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
                ) {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderFilled for non-working order_id {order_id}"
                    )));
                }
                if entry.timestamp < ticket.effective_at {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderFilled for order_id {order_id} at {} before effective_at {}",
                        entry.timestamp, ticket.effective_at
                    )));
                }
                if fill_qty.units <= 0 || fill_qty.units > ticket.remaining_qty.units {
                    return Err(PaperError::InvalidOrder(format!(
                        "OrderFilled invalid fill_qty {} for order_id {order_id} remaining {}",
                        fill_qty.units, ticket.remaining_qty.units
                    )));
                }
                if fill_price.units <= 0 {
                    return Err(PaperError::InvalidOrder(
                        "fill_price must be positive".to_owned(),
                    ));
                }

                // Recompute derived event fields from canonical price, qty, contract_size, and ledger fee config.
                let contract_size = instrument.contract_size.map(|cs| cs.as_f64());
                let expected_notional = notional_cents(*fill_price, *fill_qty, contract_size)?;
                check_eq_i128(
                    &format!("ledger[{}].notional_cents", entry.index),
                    i128::from(expected_notional),
                    i128::from(*event_notional),
                )?;

                let expected_fee_bps = match liquidity {
                    PaperLiquidityRole::Maker => maker_fee_bps,
                    PaperLiquidityRole::Taker => taker_fee_bps,
                };
                check_eq_i128(
                    &format!("ledger[{}].fee_bps", entry.index),
                    i128::from(expected_fee_bps),
                    i128::from(*fee_bps),
                )?;

                let expected_fee_cents =
                    fee_cents_from_notional(expected_notional, expected_fee_bps)?;
                check_eq_i128(
                    &format!("ledger[{}].fee_cents", entry.index),
                    i128::from(expected_fee_cents),
                    i128::from(*fee_cents),
                )?;

                let pos = positions_by_inst
                    .entry(*instrument)
                    .or_insert_with(|| PositionAccum {
                        instrument: *instrument,
                        signed_qty_units: 0,
                        open_cost_cents: 0,
                        open_cost_e8: 0,
                        gross_realized_pnl_cents: 0,
                        gross_realized_pnl_e8: 0,
                        fees_paid_cents: 0,
                        fees_paid_e8: 0,
                        funding_paid_cents: 0,
                        funding_paid_e8: 0,
                        fill_count: 0,
                        source_ledger_events: Vec::new(),
                    });
                let expected_notional_e8 = notional_e8(*fill_price, *fill_qty, contract_size)?;
                let expected_fee_e8 = fee_e8_from_notional(expected_notional_e8, expected_fee_bps)?;
                let transition_e8 = apply_fill_to_position_e8(
                    pos.signed_qty_units,
                    pos.open_cost_e8,
                    *side,
                    *fill_qty,
                    expected_notional_e8,
                )?;
                let transition = apply_fill_to_position(
                    pos.signed_qty_units,
                    pos.open_cost_cents,
                    *side,
                    *fill_qty,
                    expected_notional,
                )?;
                if transition.effect != *position_effect {
                    return Err(PaperError::ReconciliationMismatch {
                        field: format!("ledger[{}].position_effect", entry.index),
                        expected: transition.effect as i128,
                        actual: *position_effect as i128,
                    });
                }
                check_eq_i128(
                    &format!("ledger[{}].gross_realized_pnl_cents", entry.index),
                    i128::from(transition.gross_realized_pnl_cents),
                    i128::from(*gross_realized_pnl_cents),
                )?;
                if ticket.reduce_only
                    && !matches!(
                        transition.effect,
                        PaperPositionEffect::Reduce | PaperPositionEffect::Close
                    )
                {
                    return Err(PaperError::InvalidOrder(format!(
                        "reduce_only order {order_id} cannot {:?}",
                        transition.effect
                    )));
                }

                let new_filled_units = ticket
                    .filled_qty
                    .units
                    .checked_add(fill_qty.units)
                    .ok_or_else(|| PaperError::InvalidOrder("filled qty overflow".to_owned()))?;
                let new_remaining_units = ticket
                    .submitted_qty
                    .units
                    .checked_sub(new_filled_units)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("remaining qty underflow".to_owned())
                    })?;
                let weighted_delta = i128::from(fill_price.units)
                    .checked_mul(i128::from(fill_qty.units))
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("weighted price overflow".to_owned())
                    })?;
                ticket.weighted_price_qty_sum = ticket
                    .weighted_price_qty_sum
                    .checked_add(weighted_delta)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("weighted price sum overflow".to_owned())
                    })?;
                ticket.filled_qty = Qty::from_units(new_filled_units);
                ticket.remaining_qty = Qty::from_units(new_remaining_units);
                ticket.notional_cents = ticket
                    .notional_cents
                    .checked_add(expected_notional)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("ticket notional overflow".to_owned())
                    })?;
                ticket.fee_cents = ticket
                    .fee_cents
                    .checked_add(expected_fee_cents)
                    .ok_or_else(|| PaperError::InvalidOrder("ticket fee overflow".to_owned()))?;
                ticket.gross_realized_pnl_cents = ticket
                    .gross_realized_pnl_cents
                    .checked_add(transition.gross_realized_pnl_cents)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("ticket realized pnl overflow".to_owned())
                    })?;
                ticket.last_event_at = entry.timestamp;
                ticket.source_ledger_events.push(entry.index);
                ticket.status = if ticket.remaining_qty.units == 0 {
                    PaperTicketStatus::Filled
                } else {
                    PaperTicketStatus::PartiallyFilled
                };

                pos.signed_qty_units = transition.new_signed_qty_units;
                pos.open_cost_cents = transition.new_open_cost_cents;
                pos.open_cost_e8 = transition_e8.new_open_cost_e8;
                holdings
                    .entry(*instrument)
                    .or_default()
                    .push((entry.timestamp, transition.new_signed_qty_units));
                match transition.effect {
                    PaperPositionEffect::Open => {
                        open_episodes.insert(*instrument, entry.index);
                    }
                    PaperPositionEffect::Flip => {
                        open_episodes.insert(*instrument, entry.index);
                        last_flat.insert(*instrument, entry.index);
                    }
                    PaperPositionEffect::Close => {
                        open_episodes.remove(instrument);
                        last_flat.insert(*instrument, entry.index);
                    }
                    PaperPositionEffect::Increase | PaperPositionEffect::Reduce => {}
                }
                if brackets.contains_key(order_id) {
                    let opened = match transition.effect {
                        PaperPositionEffect::Open | PaperPositionEffect::Increase => fill_qty.units,
                        PaperPositionEffect::Flip => transition.new_signed_qty_units.abs(),
                        PaperPositionEffect::Reduce | PaperPositionEffect::Close => 0,
                    };
                    if opened > 0 {
                        bracket_lots.insert(
                            *fill_id,
                            BracketLot {
                                parent_order_id: *order_id,
                                instrument: *instrument,
                                exit_side: side.opposite(),
                                qty: Qty::from_units(opened),
                                ledger_index: entry.index,
                            },
                        );
                    }
                }
                pos.gross_realized_pnl_cents = pos
                    .gross_realized_pnl_cents
                    .checked_add(transition.gross_realized_pnl_cents)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("position realized pnl overflow".to_owned())
                    })?;
                pos.gross_realized_pnl_e8 = pos
                    .gross_realized_pnl_e8
                    .checked_add(transition_e8.gross_realized_pnl_e8)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("position realized pnl e8 overflow".to_owned())
                    })?;
                pos.fees_paid_cents = pos
                    .fees_paid_cents
                    .checked_add(expected_fee_cents)
                    .ok_or_else(|| PaperError::InvalidOrder("position fees overflow".to_owned()))?;
                pos.fees_paid_e8 =
                    pos.fees_paid_e8
                        .checked_add(expected_fee_e8)
                        .ok_or_else(|| {
                            PaperError::InvalidOrder("position fees e8 overflow".to_owned())
                        })?;
                pos.fill_count += 1;
                pos.source_ledger_events.push(entry.index);

                fee_entries.push(PaperFeeEntry {
                    ledger_event_index: entry.index,
                    timestamp: entry.timestamp,
                    order_id: *order_id,
                    fill_id: *fill_id,
                    instrument: *instrument,
                    side: *side,
                    liquidity: *liquidity,
                    notional_cents: expected_notional,
                    fee_bps: expected_fee_bps,
                    fee_cents: expected_fee_cents,
                    paper_label: entry.paper_label.clone(),
                });

                let marker_kind = match transition.effect {
                    PaperPositionEffect::Open => PaperMarkerKind::FillEntry,
                    PaperPositionEffect::Increase => PaperMarkerKind::FillIncrease,
                    PaperPositionEffect::Reduce => PaperMarkerKind::FillReduce,
                    PaperPositionEffect::Close => PaperMarkerKind::FillClose,
                    PaperPositionEffect::Flip => PaperMarkerKind::FillFlip,
                };
                chart_markers.push(PaperChartMarker {
                    marker_id: chart_markers.len() as u64,
                    ledger_event_index: entry.index,
                    order_id: *order_id,
                    fill_id: Some(*fill_id),
                    instrument: *instrument,
                    time: entry.timestamp,
                    price: *fill_price,
                    side: *side,
                    qty: *fill_qty,
                    fee_cents: expected_fee_cents,
                    gross_realized_pnl_cents: transition.gross_realized_pnl_cents,
                    net_realized_pnl_cents: transition.gross_realized_pnl_cents
                        - expected_fee_cents,
                    kind: marker_kind,
                    paper_label: entry.paper_label.clone(),
                    label_text: format!(
                        "{} FILL({marker_kind:?}) {} {:.4} @ {:.2}",
                        entry.paper_label,
                        side,
                        fill_qty.to_f64(),
                        fill_price.to_f64()
                    ),
                });
            }
            PaperLedgerEventKind::OrderCancelled {
                order_id,
                instrument,
                cancelled_qty,
                reason,
            } => {
                let ticket = tickets_by_id.get_mut(order_id).ok_or_else(|| {
                    PaperError::LedgerIntegrity(format!(
                        "OrderCancelled references unknown order_id {order_id}"
                    ))
                })?;
                if ticket.instrument != *instrument {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderCancelled instrument mismatch on order_id {order_id}"
                    )));
                }
                if !matches!(
                    ticket.status,
                    PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
                ) {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderCancelled for non-working order_id {order_id}"
                    )));
                }
                if *cancelled_qty != ticket.remaining_qty {
                    return Err(PaperError::ReconciliationMismatch {
                        field: format!("ledger[{}].cancelled_qty", entry.index),
                        expected: i128::from(ticket.remaining_qty.units),
                        actual: i128::from(cancelled_qty.units),
                    });
                }
                ticket.status = PaperTicketStatus::Cancelled;
                ticket.remaining_qty = Qty::ZERO;
                ticket.last_event_at = entry.timestamp;
                ticket.cancel_reason = Some(reason.clone());
                ticket.source_ledger_events.push(entry.index);
                let marker_price = ticket.submitted_price;
                chart_markers.push(PaperChartMarker {
                    marker_id: chart_markers.len() as u64,
                    ledger_event_index: entry.index,
                    order_id: *order_id,
                    fill_id: None,
                    instrument: *instrument,
                    time: entry.timestamp,
                    price: marker_price,
                    side: ticket.side,
                    qty: *cancelled_qty,
                    fee_cents: 0,
                    gross_realized_pnl_cents: 0,
                    net_realized_pnl_cents: 0,
                    kind: PaperMarkerKind::OrderCancelled,
                    paper_label: entry.paper_label.clone(),
                    label_text: format!(
                        "{} CANCEL {} {:.4}",
                        entry.paper_label,
                        ticket.side,
                        cancelled_qty.to_f64()
                    ),
                });
            }
            PaperLedgerEventKind::OrderRejected {
                order_id,
                instrument,
                reason,
            } => {
                let ticket = tickets_by_id.get_mut(order_id).ok_or_else(|| {
                    PaperError::LedgerIntegrity(format!(
                        "OrderRejected references unknown order_id {order_id}"
                    ))
                })?;
                if ticket.instrument != *instrument {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderRejected instrument mismatch on order_id {order_id}"
                    )));
                }
                if !matches!(
                    ticket.status,
                    PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
                ) {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "OrderRejected for non-working order_id {order_id}"
                    )));
                }
                ticket.status = PaperTicketStatus::Rejected;
                ticket.remaining_qty = Qty::ZERO;
                ticket.last_event_at = entry.timestamp;
                ticket.rejection_reason = Some(reason.clone());
                ticket.source_ledger_events.push(entry.index);
                let marker_price = ticket.submitted_price;
                chart_markers.push(PaperChartMarker {
                    marker_id: chart_markers.len() as u64,
                    ledger_event_index: entry.index,
                    order_id: *order_id,
                    fill_id: None,
                    instrument: *instrument,
                    time: entry.timestamp,
                    price: marker_price,
                    side: ticket.side,
                    qty: ticket.submitted_qty,
                    fee_cents: 0,
                    gross_realized_pnl_cents: 0,
                    net_realized_pnl_cents: 0,
                    kind: PaperMarkerKind::OrderRejected,
                    paper_label: entry.paper_label.clone(),
                    label_text: format!("{} REJECT {}", entry.paper_label, ticket.side),
                });
            }
            PaperLedgerEventKind::AmbiguousBarEvaluated {
                instrument: _,
                bar_high,
                bar_low,
                tie_break,
                competing_order_ids,
                resolved_order_id,
            } => {
                if !initialized {
                    return Err(PaperError::LedgerIntegrity(
                        "AmbiguousBarEvaluated before AccountInitialized".to_owned(),
                    ));
                }
                if *tie_break != configured_tie_break {
                    return Err(PaperError::ReconciliationMismatch {
                        field: format!("ledger[{}].tie_break", entry.index),
                        expected: 1,
                        actual: 0,
                    });
                }
                if bar_low > bar_high || competing_order_ids.len() < 2 {
                    return Err(PaperError::LedgerIntegrity(
                        "invalid AmbiguousBarEvaluated bar range or competing orders".to_owned(),
                    ));
                }
                if let Some(resolved_id) = resolved_order_id
                    && !competing_order_ids.contains(resolved_id)
                {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "resolved_order_id {resolved_id} missing from competing_order_ids"
                    )));
                }
                ambiguous_bar_count = ambiguous_bar_count.saturating_add(1);
            }
            PaperLedgerEventKind::BracketAttached {
                parent_order_id,
                stop_price,
                target_price,
            } => {
                if !tickets_by_id.contains_key(parent_order_id) {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "BracketAttached references unknown order_id {parent_order_id}"
                    )));
                }
                let prices = [stop_price, target_price];
                if prices.iter().all(|p| p.is_none())
                    || prices.iter().any(|p| p.is_some_and(|p| p.units <= 0))
                {
                    return Err(PaperError::LedgerIntegrity(
                        "BracketAttached needs positive protective prices".to_owned(),
                    ));
                }
                let bracket = Bracket {
                    stop: *stop_price,
                    target: *target_price,
                };
                if brackets.insert(*parent_order_id, bracket).is_some() {
                    return Err(PaperError::LedgerIntegrity(format!(
                        "order_id {parent_order_id} has two brackets"
                    )));
                }
            }
            PaperLedgerEventKind::FundingApplied {
                instrument,
                settled_at,
                rate_e10,
                signed_qty_units,
                mark_price,
                notional_cents: event_notional,
                funding_cents,
            } => {
                let invalid = |what: &str| {
                    PaperError::LedgerIntegrity(format!("ledger[{}] funding {what}", entry.index))
                };
                if *settled_at > entry.timestamp {
                    return Err(invalid("recorded before it settled"));
                }
                if last_funding
                    .insert(*instrument, *settled_at)
                    .is_some_and(|previous| *settled_at <= previous)
                {
                    return Err(invalid("settled twice or out of order"));
                }
                let held = held_before(&holdings, instrument, *settled_at);
                check_eq_i128(
                    &format!("ledger[{}].signed_qty_units", entry.index),
                    i128::from(held),
                    i128::from(*signed_qty_units),
                )?;
                let pos = positions_by_inst
                    .get_mut(instrument)
                    .filter(|_| held != 0)
                    .ok_or_else(|| invalid("without a position"))?;
                let (notional, funding) =
                    funding_amounts(*instrument, held, *mark_price, *rate_e10)?;
                check_eq_i128(
                    &format!("ledger[{}].notional_cents", entry.index),
                    i128::from(notional),
                    i128::from(*event_notional),
                )?;
                check_eq_i128(
                    &format!("ledger[{}].funding_cents", entry.index),
                    i128::from(funding),
                    i128::from(*funding_cents),
                )?;
                let (_, funding_e8_amt) = funding_e8(*instrument, held, *mark_price, *rate_e10)?;
                pos.funding_paid_cents = pos
                    .funding_paid_cents
                    .checked_add(funding)
                    .ok_or_else(|| invalid("overflow"))?;
                pos.funding_paid_e8 = pos
                    .funding_paid_e8
                    .checked_add(funding_e8_amt)
                    .ok_or_else(|| invalid("e8 overflow"))?;
                pos.source_ledger_events.push(entry.index);
            }
        }
    }

    let mut tickets = Vec::with_capacity(tickets_by_id.len());
    let mut working_orders = Vec::new();
    for acc in tickets_by_id.into_values() {
        let avg_fill_price = if acc.filled_qty.units > 0 {
            let units =
                round_div_half_away(acc.weighted_price_qty_sum, i128::from(acc.filled_qty.units))?;
            Some(Price::from_units(units))
        } else {
            None
        };
        if matches!(
            acc.status,
            PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
        ) {
            working_orders.push(PaperWorkingOrder {
                order_id: acc.order_id,
                instrument: acc.instrument,
                side: acc.side,
                order_type: acc.order_type,
                time_in_force: acc.time_in_force,
                submitted_qty: acc.submitted_qty,
                filled_qty: acc.filled_qty,
                remaining_qty: acc.remaining_qty,
                trigger_or_limit_price: Some(acc.submitted_price),
                reduce_only: acc.reduce_only,
                post_only: acc.post_only,
                oco_group: acc.oco_group.clone(),
                submitted_at: acc.submitted_at,
                effective_at: acc.effective_at,
                paper_label: acc.paper_label.clone(),
                transport: acc.transport,
                source_ledger_events: acc.source_ledger_events.clone(),
            });
        }
        tickets.push(PaperTicket {
            order_id: acc.order_id,
            instrument: acc.instrument,
            side: acc.side,
            order_type: acc.order_type,
            status: acc.status,
            submitted_qty: acc.submitted_qty,
            filled_qty: acc.filled_qty,
            remaining_qty: acc.remaining_qty,
            submitted_price: Some(acc.submitted_price),
            avg_fill_price,
            notional_cents: acc.notional_cents,
            fee_cents: acc.fee_cents,
            gross_realized_pnl_cents: acc.gross_realized_pnl_cents,
            net_realized_pnl_cents: acc.gross_realized_pnl_cents - acc.fee_cents,
            submitted_at: acc.submitted_at,
            effective_at: acc.effective_at,
            last_event_at: acc.last_event_at,
            post_only: acc.post_only,
            oco_group: acc.oco_group,
            replaces_order_id: acc.replaces_order_id,
            replaced_by_order_id: acc.replaced_by_order_id,
            rejection_reason: acc.rejection_reason,
            cancel_reason: acc.cancel_reason,
            client_tag: acc.client_tag,
            paper_label: acc.paper_label,
            transport: acc.transport,
            source_ledger_events: acc.source_ledger_events,
        });
    }

    let mut positions = Vec::with_capacity(positions_by_inst.len());
    let mut open_cost_e8_map: BTreeMap<InstrumentId, i128> = BTreeMap::new();
    let mut position_unrealized_e8_map: BTreeMap<InstrumentId, i128> = BTreeMap::new();
    let mut total_gross_realized_pnl_cents = 0i64;
    let mut total_fees_cents = 0i64;
    let mut total_funding_cents = 0i64;
    let mut total_unrealized_pnl_cents = 0i64;
    let mut total_gross_realized_pnl_e8 = 0i128;
    let mut total_fees_e8 = 0i128;
    let mut total_funding_e8 = 0i128;
    let mut total_unrealized_pnl_e8 = 0i128;
    let mut open_position_count = 0usize;

    for acc in positions_by_inst.into_values() {
        let side = if acc.signed_qty_units > 0 {
            PaperPositionSide::Long
        } else if acc.signed_qty_units < 0 {
            PaperPositionSide::Short
        } else {
            PaperPositionSide::Flat
        };
        let abs_qty = Qty::from_units(acc.signed_qty_units.abs());
        let contract_size = acc.instrument.contract_size.map(|cs| cs.as_f64());
        let avg_entry_price =
            price_from_cost_and_qty(acc.open_cost_cents, abs_qty.units, contract_size)?;
        let mark_price = market_marks.get(&acc.instrument).map(|q| q.mark);

        if side != PaperPositionSide::Flat {
            open_position_count += 1;
        }
        let net_realized_pnl_cents = acc
            .gross_realized_pnl_cents
            .checked_sub(acc.fees_paid_cents)
            .and_then(|net| net.checked_sub(acc.funding_paid_cents))
            .ok_or_else(|| PaperError::InvalidOrder("net realized pnl overflow".to_owned()))?;
        let (mark_value_cents, unrealized_pnl_cents, total_pnl_cents) = mark_position(
            acc.instrument,
            side,
            abs_qty,
            acc.open_cost_cents,
            net_realized_pnl_cents,
            mark_price,
        )?;
        let unrealized_pnl_e8 =
            mark_position_e8(acc.instrument, side, abs_qty, acc.open_cost_e8, mark_price)?;
        open_cost_e8_map.insert(acc.instrument, acc.open_cost_e8);
        position_unrealized_e8_map.insert(acc.instrument, unrealized_pnl_e8);

        total_gross_realized_pnl_cents = total_gross_realized_pnl_cents
            .checked_add(acc.gross_realized_pnl_cents)
            .ok_or_else(|| {
                PaperError::InvalidOrder("total gross realized pnl overflow".to_owned())
            })?;
        total_fees_cents = total_fees_cents
            .checked_add(acc.fees_paid_cents)
            .ok_or_else(|| PaperError::InvalidOrder("total fees overflow".to_owned()))?;
        total_funding_cents = total_funding_cents
            .checked_add(acc.funding_paid_cents)
            .ok_or_else(|| PaperError::InvalidOrder("total funding overflow".to_owned()))?;
        total_unrealized_pnl_cents = total_unrealized_pnl_cents
            .checked_add(unrealized_pnl_cents)
            .ok_or_else(|| PaperError::InvalidOrder("total unrealized pnl overflow".to_owned()))?;
        total_gross_realized_pnl_e8 = total_gross_realized_pnl_e8
            .checked_add(acc.gross_realized_pnl_e8)
            .ok_or_else(|| {
                PaperError::InvalidOrder("total gross realized pnl e8 overflow".to_owned())
            })?;
        total_fees_e8 = total_fees_e8
            .checked_add(acc.fees_paid_e8)
            .ok_or_else(|| PaperError::InvalidOrder("total fees e8 overflow".to_owned()))?;
        total_funding_e8 = total_funding_e8
            .checked_add(acc.funding_paid_e8)
            .ok_or_else(|| PaperError::InvalidOrder("total funding e8 overflow".to_owned()))?;
        total_unrealized_pnl_e8 = total_unrealized_pnl_e8
            .checked_add(unrealized_pnl_e8)
            .ok_or_else(|| {
                PaperError::InvalidOrder("total unrealized pnl e8 overflow".to_owned())
            })?;

        positions.push(PaperPosition {
            instrument: acc.instrument,
            side,
            signed_qty_units: acc.signed_qty_units,
            abs_qty,
            avg_entry_price,
            open_cost_cents: acc.open_cost_cents,
            mark_price,
            mark_value_cents,
            gross_realized_pnl_cents: acc.gross_realized_pnl_cents,
            fees_paid_cents: acc.fees_paid_cents,
            funding_paid_cents: acc.funding_paid_cents,
            net_realized_pnl_cents,
            unrealized_pnl_cents,
            total_pnl_cents,
            fill_count: acc.fill_count,
            paper_label: ledger.paper_label.clone(),
            transport: ledger.transport,
            source_ledger_events: acc.source_ledger_events,
        });
    }

    let net_realized_pnl_cents = total_gross_realized_pnl_cents
        .checked_sub(total_fees_cents)
        .and_then(|net| net.checked_sub(total_funding_cents))
        .ok_or_else(|| PaperError::InvalidOrder("account net realized pnl overflow".to_owned()))?;
    let total_net_pnl_cents = net_realized_pnl_cents
        .checked_add(total_unrealized_pnl_cents)
        .ok_or_else(|| PaperError::InvalidOrder("account total net pnl overflow".to_owned()))?;
    let cash_balance_cents = initial_cash_cents
        .checked_add(net_realized_pnl_cents)
        .ok_or_else(|| PaperError::InvalidOrder("cash balance overflow".to_owned()))?;
    let equity_cents = cash_balance_cents
        .checked_add(total_unrealized_pnl_cents)
        .ok_or_else(|| PaperError::InvalidOrder("equity overflow".to_owned()))?;

    let max_mark_ts = market_marks
        .values()
        .map(|q| q.as_of)
        .max()
        .unwrap_or(UnixMs::ZERO);
    let summary_as_of = last_ts.max(max_mark_ts);

    let initial_cash_e8 = i128::from(initial_cash_cents) * SUB_CENT_PER_CENT;
    let net_realized_pnl_e8 = total_gross_realized_pnl_e8
        .checked_sub(total_fees_e8)
        .and_then(|net| net.checked_sub(total_funding_e8))
        .ok_or_else(|| {
            PaperError::InvalidOrder("account net realized pnl e8 overflow".to_owned())
        })?;
    let total_net_pnl_e8 = net_realized_pnl_e8
        .checked_add(total_unrealized_pnl_e8)
        .ok_or_else(|| PaperError::InvalidOrder("account total net pnl e8 overflow".to_owned()))?;
    let cash_balance_e8 = initial_cash_e8
        .checked_add(net_realized_pnl_e8)
        .ok_or_else(|| PaperError::InvalidOrder("cash balance e8 overflow".to_owned()))?;
    let equity_e8 = cash_balance_e8
        .checked_add(total_unrealized_pnl_e8)
        .ok_or_else(|| PaperError::InvalidOrder("equity e8 overflow".to_owned()))?;
    let sub_cent = PaperSubCentSummary {
        initial_cash_e8,
        gross_realized_pnl_e8: total_gross_realized_pnl_e8,
        total_fees_e8,
        total_funding_e8,
        net_realized_pnl_e8,
        unrealized_pnl_e8: total_unrealized_pnl_e8,
        total_net_pnl_e8,
        cash_balance_e8,
        equity_e8,
    };

    let summary = PaperAccountSummary {
        account_id: ledger.account_id.clone(),
        paper_label: ledger.paper_label.clone(),
        transport: ledger.transport,
        as_of: summary_as_of,
        initial_cash_cents,
        gross_realized_pnl_cents: total_gross_realized_pnl_cents,
        total_fees_cents,
        total_funding_cents,
        net_realized_pnl_cents,
        unrealized_pnl_cents: total_unrealized_pnl_cents,
        total_net_pnl_cents,
        cash_balance_cents,
        equity_cents,
        open_position_count,
        working_order_count: working_orders.len(),
        ticket_count: tickets.len(),
        fill_count: fee_entries.len(),
        ledger_event_count: ledger.entries.len(),
        ambiguous_bar_tie_break: configured_tie_break,
        ambiguous_bar_count,
        sub_cent: Some(sub_cent),
    };

    Ok(FoldedPaperState {
        brackets,
        bracket_lots,
        last_flat,
        open_episodes,
        holdings,
        last_funding,
        open_cost_e8: open_cost_e8_map,
        position_unrealized_e8: position_unrealized_e8_map,
        tickets,
        working_orders,
        chart_markers,
        positions,
        fee_entries,
        summary,
    })
}

fn check_eq_i128(field: &str, expected: i128, actual: i128) -> Result<(), PaperError> {
    if expected != actual {
        return Err(PaperError::ReconciliationMismatch {
            field: field.to_owned(),
            expected,
            actual,
        });
    }
    Ok(())
}

fn check_eq_field<T: PartialEq>(field: &str, expected: &T, actual: &T) -> Result<(), PaperError> {
    if expected != actual {
        return Err(PaperError::ReconciliationMismatch {
            field: field.to_owned(),
            expected: 1,
            actual: 0,
        });
    }
    Ok(())
}

fn check_eq_opt_price(
    field: &str,
    expected: Option<Price>,
    actual: Option<Price>,
) -> Result<(), PaperError> {
    match (expected, actual) {
        (None, None) => Ok(()),
        (Some(e), Some(a)) if e.units == a.units => Ok(()),
        (Some(e), Some(a)) => Err(PaperError::ReconciliationMismatch {
            field: field.to_owned(),
            expected: i128::from(e.units),
            actual: i128::from(a.units),
        }),
        (Some(e), None) => Err(PaperError::ReconciliationMismatch {
            field: field.to_owned(),
            expected: i128::from(e.units),
            actual: 0,
        }),
        (None, Some(a)) => Err(PaperError::ReconciliationMismatch {
            field: field.to_owned(),
            expected: 0,
            actual: i128::from(a.units),
        }),
    }
}

fn compute_paper_ledger_seed(
    schema_version: u32,
    account_id: &str,
    paper_label: &PaperLabel,
    transport: PaperTransportMode,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-paper-ledger-v1");
    h.write_u32(schema_version);
    h.write_str(account_id);
    h.write_str(paper_label.as_str());
    h.write_str(transport.label());
    h.finish_u64()
}

fn hash_bytes(h: &mut CanonicalHasher, bytes: &[u8]) {
    h.write_u64(bytes.len() as u64);
    h.update(bytes);
}

fn compute_paper_entry_checksum(
    prev_checksum: u64,
    index: u64,
    timestamp: UnixMs,
    paper_label: &PaperLabel,
    transport: PaperTransportMode,
    kind: &PaperLedgerEventKind,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-paper-entry-v1");
    h.write_u64(prev_checksum);
    h.write_u64(index);
    h.write_u64(timestamp.as_u64());
    h.write_str(paper_label.as_str());
    h.write_str(transport.label());
    let kind_bytes = serde_json::to_vec(kind).unwrap_or_default();
    hash_bytes(&mut h, &kind_bytes);
    h.finish_u64()
}

#[allow(clippy::too_many_arguments)]
fn compute_paper_snapshot_checksum(
    schema_version: u32,
    account_id: &str,
    paper_label: &PaperLabel,
    transport: PaperTransportMode,
    ledger: &PaperLedger,
    as_of: UnixMs,
    summary: &PaperAccountSummary,
    tickets: &[PaperTicket],
    working_orders: &[PaperWorkingOrder],
    chart_markers: &[PaperChartMarker],
    positions: &[PaperPosition],
    fee_entries: &[PaperFeeEntry],
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-paper-snapshot-v1");
    h.write_u32(schema_version);
    h.write_str(account_id);
    h.write_str(paper_label.as_str());
    h.write_str(transport.label());
    h.write_u64(ledger.ledger_checksum);
    h.write_u64(as_of.as_u64());
    hash_bytes(&mut h, &serde_json::to_vec(summary).unwrap_or_default());
    hash_bytes(&mut h, &serde_json::to_vec(tickets).unwrap_or_default());
    hash_bytes(
        &mut h,
        &serde_json::to_vec(working_orders).unwrap_or_default(),
    );
    hash_bytes(
        &mut h,
        &serde_json::to_vec(chart_markers).unwrap_or_default(),
    );
    hash_bytes(&mut h, &serde_json::to_vec(positions).unwrap_or_default());
    hash_bytes(&mut h, &serde_json::to_vec(fee_entries).unwrap_or_default());
    h.finish_u64()
}

fn compute_paper_journal_checksum(journal: &PaperPersistedJournal) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-paper-journal-v1");
    h.write_u32(journal.schema_version);
    h.write_str(&journal.account_id);
    h.write_str(journal.paper_label.as_str());
    h.write_str(journal.transport.label());
    h.write_u64(journal.ledger.ledger_checksum);
    hash_bytes(
        &mut h,
        &serde_json::to_vec(&journal.config).unwrap_or_default(),
    );
    hash_bytes(
        &mut h,
        &serde_json::to_vec(&journal.client_order_state).unwrap_or_default(),
    );
    if !journal.companion.is_default() {
        h.write_str("companion");
        hash_bytes(
            &mut h,
            &serde_json::to_vec(&journal.companion).unwrap_or_default(),
        );
    }
    h.finish_u64()
}

/// Best bid (highest) and ask (lowest) with a non-zero quantity.
fn depth_best_bid_ask<'a>(
    bids: impl Iterator<Item = (&'a Price, &'a Qty)>,
    asks: impl Iterator<Item = (&'a Price, &'a Qty)>,
) -> (Option<Price>, Option<Price>) {
    let bid = bids.filter(|(_, q)| q.units > 0).map(|(p, _)| *p).max();
    let ask = asks.filter(|(_, q)| q.units > 0).map(|(p, _)| *p).min();
    (bid, ask)
}

fn snapshot_best_bid_ask(snapshot: &ReplayPlayerSnapshot) -> (Option<Price>, Option<Price>) {
    let bids = snapshot.raw_bids.iter().map(|l| (&l.price, &l.qty));
    let asks = snapshot.raw_asks.iter().map(|l| (&l.price, &l.qty));
    depth_best_bid_ask(bids, asks)
}

/// The newest trade, unless it is no newer than the gap's end.
fn latest_trade_after_gap(
    snapshot: &ReplayPlayerSnapshot,
    gap_end: Option<UnixMs>,
) -> Option<Trade> {
    snapshot
        .trades
        .last()
        .copied()
        .filter(|t| gap_end.is_none_or(|end| t.time > end))
}

/// The bar with the latest timestamp among confirmed and chart bars.
fn latest_replay_bar(snapshot: &ReplayPlayerSnapshot) -> Option<(UnixMs, ReplayKline)> {
    snapshot
        .confirmed_bars
        .iter()
        .map(|b| (b.availability_time, b.kline))
        .chain(
            snapshot
                .chart_series
                .values()
                .flat_map(|bars| bars.iter().map(|b| (b.kline.time, b.kline))),
        )
        .max_by_key(|(ts, _)| *ts)
}

fn compute_replay_snapshot_fingerprint(
    snapshot: &ReplayPlayerSnapshot,
    bid: Option<Price>,
    ask: Option<Price>,
    latest_trade: Option<Trade>,
    latest_bar: Option<(UnixMs, crate::replay::ReplayKline)>,
) -> u64 {
    let mut h = CanonicalHasher::new();
    h.write_str("flowsurface-paper-replay-snapshot-v1");
    h.write_u64(snapshot.as_of.as_u64());
    h.write_u64(snapshot.trades.len() as u64);
    hash_bytes(
        &mut h,
        &serde_json::to_vec(&snapshot.instrument).unwrap_or_default(),
    );
    hash_bytes(&mut h, &serde_json::to_vec(&bid).unwrap_or_default());
    hash_bytes(&mut h, &serde_json::to_vec(&ask).unwrap_or_default());
    hash_bytes(
        &mut h,
        &serde_json::to_vec(&latest_trade).unwrap_or_default(),
    );
    if let Some(end) = snapshot.open_gap {
        h.write_str("open_gap");
        h.write_u64(end.as_u64());
    }
    match latest_bar {
        Some((bar_ts, bar)) => {
            h.write_u32(1);
            h.write_u64(bar_ts.as_u64());
            h.write_u64(bar.time.as_u64());
            h.write_i64(bar.open.units);
            h.write_i64(bar.high.units);
            h.write_i64(bar.low.units);
            h.write_i64(bar.close.units);
            h.write_i64(exchange::Volume::from(bar.volume).total().units);
        }
        None => {
            h.write_u32(0);
        }
    }
    h.finish_u64()
}

fn build_client_order_sync_maps(
    ledger: &PaperLedger,
    folded: &FoldedPaperState,
) -> (
    BTreeMap<u64, PaperClientOrderRecord>,
    BTreeMap<u64, PaperAppliedFillRecord>,
    BTreeMap<String, PaperAppliedFillRecord>,
) {
    let submitted: BTreeMap<u64, (PaperTimeInForce, bool)> = ledger
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            PaperLedgerEventKind::OrderSubmitted {
                order_id,
                time_in_force,
                reduce_only,
                ..
            } => Some((*order_id, (*time_in_force, *reduce_only))),
            _ => None,
        })
        .collect();
    let mut orders = BTreeMap::new();
    for ticket in &folded.tickets {
        let (time_in_force, reduce_only) =
            submitted.get(&ticket.order_id).copied().unwrap_or_default();
        orders.insert(
            ticket.order_id,
            PaperClientOrderRecord {
                order_id: ticket.order_id,
                instrument: ticket.instrument,
                side: ticket.side,
                order_type: ticket.order_type,
                time_in_force,
                status: ticket.status,
                submitted_qty: ticket.submitted_qty,
                filled_qty: ticket.filled_qty,
                remaining_qty: ticket.remaining_qty,
                notional_cents: ticket.notional_cents,
                fee_cents: ticket.fee_cents,
                gross_realized_pnl_cents: ticket.gross_realized_pnl_cents,
                submitted_at: ticket.submitted_at,
                effective_at: ticket.effective_at,
                last_event_at: ticket.last_event_at,
                reduce_only,
                post_only: ticket.post_only,
                oco_group: ticket.oco_group.clone(),
                replaces_order_id: ticket.replaces_order_id,
                replaced_by_order_id: ticket.replaced_by_order_id,
                client_tag: ticket.client_tag.clone(),
                cancel_reason: ticket.cancel_reason.clone(),
                rejection_reason: ticket.rejection_reason.clone(),
            },
        );
    }

    let mut fills_by_id = BTreeMap::new();
    let mut fills_by_key = BTreeMap::new();
    for entry in &ledger.entries {
        if let PaperLedgerEventKind::OrderFilled {
            order_id,
            fill_id,
            instrument,
            side,
            liquidity,
            fill_qty,
            fill_price,
            notional_cents,
            fee_cents,
            delivery_key,
            ..
        } = &entry.kind
        {
            let record = PaperAppliedFillRecord {
                order_id: *order_id,
                fill_id: *fill_id,
                instrument: *instrument,
                side: *side,
                liquidity: *liquidity,
                fill_qty: *fill_qty,
                fill_price: *fill_price,
                notional_cents: *notional_cents,
                fee_cents: *fee_cents,
                delivery_key: delivery_key.clone(),
            };
            fills_by_id.insert(*fill_id, record.clone());
            if let Some(key) = delivery_key {
                fills_by_key.insert(key.clone(), record);
            }
        }
    }

    (orders, fills_by_id, fills_by_key)
}

fn check_applied_fill_matches_delivery(
    existing: &PaperAppliedFillRecord,
    delivery: &PaperFillDelivery,
) -> Result<(), PaperError> {
    if existing.order_id != delivery.order_id
        || existing.instrument != delivery.instrument
        || existing.side != delivery.side
        || existing.liquidity != delivery.liquidity
        || existing.fill_qty != delivery.fill_qty
        || existing.fill_price != delivery.fill_price
    {
        return Err(PaperError::LedgerIntegrity(format!(
            "conflicting duplicate fill delivery {:?} for fill_id {}",
            delivery.external_fill_id, existing.fill_id
        )));
    }
    Ok(())
}

fn verify_persisted_journal_against_fold(
    journal: &PaperPersistedJournal,
    folded: &FoldedPaperState,
) -> Result<(), PaperError> {
    let PaperLedgerEventKind::AccountInitialized {
        initial_cash_cents,
        maker_fee_bps,
        taker_fee_bps,
        slippage_bps,
        spread_bps,
        order_latency_ms,
        ambiguous_bar_tie_break,
    } = journal.ledger.entries[0].kind
    else {
        return Err(PaperError::LedgerIntegrity(
            "first ledger entry must be AccountInitialized".to_owned(),
        ));
    };

    check_eq_i128(
        "journal.config.initial_cash_cents",
        i128::from(initial_cash_cents),
        i128::from(journal.config.initial_cash_cents),
    )?;
    check_eq_i128(
        "journal.config.maker_fee_bps",
        i128::from(maker_fee_bps),
        i128::from(journal.config.maker_fee_bps),
    )?;
    check_eq_i128(
        "journal.config.taker_fee_bps",
        i128::from(taker_fee_bps),
        i128::from(journal.config.taker_fee_bps),
    )?;
    check_eq_i128(
        "journal.config.slippage_bps",
        i128::from(slippage_bps),
        i128::from(journal.config.slippage_bps),
    )?;
    check_eq_i128(
        "journal.config.spread_bps",
        i128::from(spread_bps),
        i128::from(journal.config.spread_bps),
    )?;
    check_eq_i128(
        "journal.config.order_latency_ms",
        i128::from(order_latency_ms),
        i128::from(journal.config.order_latency_ms),
    )?;
    check_eq_field(
        "journal.config.ambiguous_bar_tie_break",
        &ambiguous_bar_tie_break,
        &journal.config.ambiguous_bar_tie_break,
    )?;

    let state = &journal.client_order_state;
    let last_ledger_ts = journal
        .ledger
        .entries
        .last()
        .map_or(UnixMs::ZERO, |e| e.timestamp);
    if state.clock < last_ledger_ts {
        return Err(PaperError::ClockRegression {
            current: last_ledger_ts,
            requested: state.clock,
        });
    }

    let max_order_id = folded.tickets.iter().map(|t| t.order_id).max().unwrap_or(0);
    if state.next_order_id <= max_order_id {
        return Err(PaperError::LedgerIntegrity(format!(
            "rewound client next_order_id {} <= max ledger order_id {max_order_id}",
            state.next_order_id
        )));
    }

    let max_fill_id = journal
        .ledger
        .entries
        .iter()
        .filter_map(|e| match e.kind {
            PaperLedgerEventKind::OrderFilled { fill_id, .. } => Some(fill_id),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    if state.next_fill_id <= max_fill_id {
        return Err(PaperError::LedgerIntegrity(format!(
            "rewound client next_fill_id {} <= max ledger fill_id {max_fill_id}",
            state.next_fill_id
        )));
    }

    let (expected_orders, expected_fills_by_id, expected_fills_by_key) =
        build_client_order_sync_maps(&journal.ledger, folded);

    check_eq_i128(
        "client_order_state.orders.len",
        expected_orders.len() as i128,
        state.orders.len() as i128,
    )?;
    for (order_id, exp) in &expected_orders {
        let Some(act) = state.orders.get(order_id) else {
            return Err(PaperError::ReconciliationMismatch {
                field: format!("client_order_state.orders[{order_id}]"),
                expected: 1,
                actual: 0,
            });
        };
        if exp != act {
            return Err(PaperError::ReconciliationMismatch {
                field: format!("client_order_state.orders[{order_id}]"),
                expected: i128::from(exp.filled_qty.units),
                actual: i128::from(act.filled_qty.units),
            });
        }
    }

    if state.applied_fills_by_id != expected_fills_by_id {
        return Err(PaperError::LedgerIntegrity(
            "client_order_state.applied_fills_by_id diverges from ledger fills".to_owned(),
        ));
    }
    if state.applied_fills_by_key != expected_fills_by_key {
        return Err(PaperError::LedgerIntegrity(
            "client_order_state.applied_fills_by_key diverges from ledger delivery keys".to_owned(),
        ));
    }

    for (client_key, order_id) in &state.client_order_keys {
        if client_key.trim().is_empty() || !state.orders.contains_key(order_id) {
            return Err(PaperError::LedgerIntegrity(format!(
                "invalid client_order_keys entry {client_key:?} -> {order_id}"
            )));
        }
    }

    for quote in state.market_marks.values() {
        if let Some(cs) = quote.instrument.contract_size {
            validate_contract_size(cs.as_f64())?;
        }
        if quote.mark.units <= 0 {
            return Err(PaperError::InvalidOrder(
                "persisted market quote mark price must be positive".to_owned(),
            ));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{
        HistoryKind, NormalizedEvent, ReplayPlayerConfig, ReplayRecorder, ReplayRecorderConfig,
        ReplayStream,
    };
    use crate::scanner::OrderBlockConfig;
    use exchange::{Ticker, TickerInfo, Timeframe, UpdateCoverage, UpdateMeta, adapter::Exchange};

    fn test_ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    #[test]
    fn submit_fill_and_close_paper_trade_reconciles_to_the_cent() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        // 100,000.00 USD starting cash, distinct maker (5 bps) vs taker (15 bps) fees
        let cfg = PaperConfig::new(10_000_000, 10)
            .expect("paper config")
            .with_fees(5, 15)
            .expect("distinct maker/taker fees");
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).expect("paper engine");

        assert_eq!(engine.paper_label().as_str(), PAPER_MODE_BADGE);
        assert!(!engine.transport().is_live());
        assert!(!engine.transport().can_instantiate_live_transport());

        // A quote above the limit, so the buy is tested on submit and rests.
        engine
            .on_market_quote(PaperMarketQuote::mid_or_mark(
                instrument,
                UnixMs::from_millis(1_050),
                Price::from_f64(50_100.0),
                Price::from_f64(50_200.0),
            ))
            .expect("pre-submit quote");

        // 1. Submit a working limit buy: 1.0 BTC @ $50,000.00
        let buy_order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                )
                .with_client_tag("m5-entry"),
                UnixMs::from_millis(1_100),
            )
            .expect("submit buy limit");

        let working = engine.working_orders().expect("working orders");
        assert_eq!(working.len(), 1);
        assert_eq!(working[0].order_id, buy_order_id);
        assert_eq!(working[0].paper_label.as_str(), PAPER_MODE_BADGE);

        let buy_ticket_pending = engine
            .ticket(buy_order_id)
            .expect("tickets")
            .expect("pending ticket");
        assert_eq!(buy_ticket_pending.status, PaperTicketStatus::Working);
        assert_eq!(buy_ticket_pending.filled_qty, Qty::ZERO);
        assert_eq!(buy_ticket_pending.fee_cents, 0);
        assert_eq!(buy_ticket_pending.paper_label.as_str(), PAPER_MODE_BADGE);

        let markers_after_submit = engine.chart_markers().expect("markers");
        assert_eq!(markers_after_submit.len(), 1);
        assert_eq!(
            markers_after_submit[0].kind,
            PaperMarkerKind::OrderSubmitted
        );
        assert!(
            markers_after_submit[0]
                .label_text
                .contains(PAPER_MODE_BADGE)
        );
        assert!(engine.fee_entries().expect("fees").is_empty());
        assert!(engine.positions().expect("positions").is_empty());

        // 2. Market crosses limit price -> fills 1.0 BTC @ $50,000.00 as Maker ($50,000.00 * 5 bps = $25.00 = 2_500 cents)
        let fill_events = engine
            .on_market_quote(PaperMarketQuote::mid_or_mark(
                instrument,
                UnixMs::from_millis(2_000),
                Price::from_f64(49_999.0),
                Price::from_f64(50_000.0),
            ))
            .expect("fill buy limit");
        assert_eq!(fill_events.len(), 1);
        let entry_fill_ledger_idx = fill_events[0].index;

        assert!(engine.working_orders().expect("working orders").is_empty());
        let buy_ticket_filled = engine
            .ticket(buy_order_id)
            .expect("tickets")
            .expect("filled ticket");
        assert_eq!(buy_ticket_filled.status, PaperTicketStatus::Filled);
        assert_eq!(buy_ticket_filled.filled_qty, Qty::from_f64(1.0));
        assert_eq!(buy_ticket_filled.notional_cents, 5_000_000);
        assert_eq!(buy_ticket_filled.fee_cents, 2_500);
        assert_eq!(buy_ticket_filled.gross_realized_pnl_cents, 0);
        assert!(
            buy_ticket_filled
                .source_ledger_events
                .contains(&entry_fill_ledger_idx)
        );

        let open_pos = engine
            .position(instrument)
            .expect("positions")
            .expect("open long position");
        assert_eq!(open_pos.side, PaperPositionSide::Long);
        assert_eq!(open_pos.abs_qty, Qty::from_f64(1.0));
        assert_eq!(open_pos.open_cost_cents, 5_000_000);
        assert_eq!(open_pos.fees_paid_cents, 2_500);
        assert_eq!(open_pos.gross_realized_pnl_cents, 0);
        assert_eq!(open_pos.net_realized_pnl_cents, -2_500);
        // Quote mid mark is $49,999.50 vs $50,000.00 limit fill -> -$0.50 (-50 cents) unrealized
        assert_eq!(open_pos.unrealized_pnl_cents, -50);

        // Move mark price up to $51,234.56 -> unrealized PnL = +$1,234.56 = +123_456 cents
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(2_500),
                Price::from_f64(51_234.56),
            ))
            .expect("mark update");

        let marked_pos = engine
            .position(instrument)
            .expect("positions")
            .expect("marked long position");
        assert_eq!(marked_pos.unrealized_pnl_cents, 123_456);
        assert_eq!(marked_pos.total_pnl_cents, 120_956); // 123,456 - 2,500 maker fee

        let mid_summary = engine.summary().expect("mid summary");
        assert_eq!(mid_summary.unrealized_pnl_cents, 123_456);
        assert_eq!(mid_summary.total_fees_cents, 2_500);
        assert_eq!(mid_summary.cash_balance_cents, 9_997_500);
        assert_eq!(mid_summary.equity_cents, 10_120_956);
        engine.reconcile().expect("mid-trade reconciliation");

        // 3. Close the paper position at $51,234.56 as Taker (15 bps)
        // Notional = 5_123_456 cents; 15 bps fee = round_half_away(76_851_840 / 10_000) = 7_685 cents
        // Gross realized PnL = +123_456 cents; Total fees = 2_500 + 7_685 = 10_185 cents; Net PnL = 113_271 cents
        let close_order_id = engine
            .close_position(
                instrument,
                UnixMs::from_millis(3_000),
                Some("m5-close".to_owned()),
            )
            .expect("close position");

        let close_ticket = engine
            .ticket(close_order_id)
            .expect("tickets")
            .expect("close ticket");
        assert_eq!(close_ticket.status, PaperTicketStatus::Filled);
        assert_eq!(close_ticket.side, PaperOrderSide::Sell);
        assert_eq!(close_ticket.notional_cents, 5_123_456);
        assert_eq!(close_ticket.fee_cents, 7_685);
        assert_eq!(close_ticket.gross_realized_pnl_cents, 123_456);
        assert_eq!(close_ticket.net_realized_pnl_cents, 115_771);

        let closed_pos = engine
            .position(instrument)
            .expect("positions")
            .expect("closed position record");
        assert_eq!(closed_pos.side, PaperPositionSide::Flat);
        assert_eq!(closed_pos.signed_qty_units, 0);
        assert_eq!(closed_pos.abs_qty, Qty::ZERO);
        assert_eq!(closed_pos.open_cost_cents, 0);
        assert_eq!(closed_pos.gross_realized_pnl_cents, 123_456);
        assert_eq!(closed_pos.fees_paid_cents, 10_185);
        assert_eq!(closed_pos.net_realized_pnl_cents, 113_271);
        assert_eq!(closed_pos.unrealized_pnl_cents, 0);
        assert_eq!(closed_pos.total_pnl_cents, 113_271);

        // Verify ticket, marker, position, and fee entries all derive from the exact same ledger events
        let fee_entries = engine.fee_entries().expect("fee entries");
        assert_eq!(fee_entries.len(), 2);
        assert_eq!(fee_entries[0].liquidity, PaperLiquidityRole::Maker);
        assert_eq!(fee_entries[0].fee_bps, 5);
        assert_eq!(fee_entries[0].fee_cents, 2_500);
        assert_eq!(fee_entries[1].liquidity, PaperLiquidityRole::Taker);
        assert_eq!(fee_entries[1].fee_bps, 15);
        assert_eq!(fee_entries[1].fee_cents, 7_685);

        let tickets = engine.tickets().expect("tickets");
        let fee_sum_from_entries: i64 = fee_entries.iter().map(|f| f.fee_cents).sum();
        let fee_sum_from_tickets: i64 = tickets.iter().map(|t| t.fee_cents).sum();
        let markers = engine.chart_markers().expect("markers");
        let fee_sum_from_markers: i64 = markers.iter().map(|m| m.fee_cents).sum();
        let realized_from_markers: i64 = markers.iter().map(|m| m.gross_realized_pnl_cents).sum();
        let realized_from_tickets: i64 = tickets.iter().map(|t| t.gross_realized_pnl_cents).sum();

        assert_eq!(fee_sum_from_entries, 10_185);
        assert_eq!(fee_sum_from_tickets, 10_185);
        assert_eq!(fee_sum_from_markers, 10_185);
        assert_eq!(closed_pos.fees_paid_cents, 10_185);
        assert_eq!(realized_from_markers, 123_456);
        assert_eq!(realized_from_tickets, 123_456);

        // Verify marker kinds & ledger index linkage
        assert_eq!(markers.len(), 4);
        assert_eq!(markers[0].kind, PaperMarkerKind::OrderSubmitted);
        assert_eq!(markers[1].kind, PaperMarkerKind::FillEntry);
        assert_eq!(markers[2].kind, PaperMarkerKind::OrderSubmitted);
        assert_eq!(markers[3].kind, PaperMarkerKind::FillClose);
        for marker in &markers {
            assert_eq!(marker.paper_label.as_str(), PAPER_MODE_BADGE);
            assert!(marker.label_text.contains(PAPER_MODE_BADGE));
            assert!(
                engine
                    .ledger()
                    .entries
                    .iter()
                    .any(|e| e.index == marker.ledger_event_index)
            );
        }

        let final_summary = engine.summary().expect("final summary");
        assert_eq!(final_summary.gross_realized_pnl_cents, 123_456);
        assert_eq!(final_summary.total_fees_cents, 10_185);
        assert_eq!(final_summary.net_realized_pnl_cents, 113_271);
        assert_eq!(final_summary.unrealized_pnl_cents, 0);
        assert_eq!(final_summary.cash_balance_cents, 10_113_271);
        assert_eq!(final_summary.equity_cents, 10_113_271);

        let report = engine.reconcile().expect("final reconciliation");
        assert_eq!(report.max_cent_discrepancy, 0);
        assert_eq!(report.equity_cents, 10_113_271);
    }

    #[test]
    fn partial_fills_scaling_and_flip_reconcile_to_the_cent() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10).expect("cfg");
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).expect("engine");

        // Scale in Long 0.3 @ $60,000.00 ($18,000.00) and 0.7 @ $60,100.00 ($42,070.00)
        // Total entry cost = $60,070.00 = 6_007_000 cents
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(60_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.3)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(2_000),
                Price::from_f64(60_100.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.7)),
                UnixMs::from_millis(2_000),
            )
            .unwrap();

        let pos = engine.position(instrument).unwrap().unwrap();
        assert_eq!(pos.side, PaperPositionSide::Long);
        assert_eq!(pos.abs_qty, Qty::from_f64(1.0));
        assert_eq!(pos.open_cost_cents, 6_007_000);

        // Partial close 0.33333333 @ $61,000.00 (odd fraction!)
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(3_000),
                Price::from_f64(61_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.33333333),
                ),
                UnixMs::from_millis(3_000),
            )
            .unwrap();
        engine.reconcile().expect("partial close reconcile");

        // Flip Long 0.66666667 -> Short 0.5 by selling 1.16666667 @ $61,500.00
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(4_000),
                Price::from_f64(61_500.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.16666667),
                ),
                UnixMs::from_millis(4_000),
            )
            .unwrap();

        let flipped = engine.position(instrument).unwrap().unwrap();
        assert_eq!(flipped.side, PaperPositionSide::Short);
        assert_eq!(flipped.abs_qty, Qty::from_f64(0.5));
        engine.reconcile().expect("flip reconcile");

        // Close remaining Short 0.5 @ $60,500.00
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(5_000),
                Price::from_f64(60_500.0),
            ))
            .unwrap();
        engine
            .close_position(instrument, UnixMs::from_millis(5_000), None)
            .unwrap();

        let flat = engine.position(instrument).unwrap().unwrap();
        assert_eq!(flat.side, PaperPositionSide::Flat);
        assert_eq!(flat.open_cost_cents, 0);

        let total_buy_notional: i64 = engine
            .ledger()
            .entries
            .iter()
            .filter_map(|e| match &e.kind {
                PaperLedgerEventKind::OrderFilled {
                    side: PaperOrderSide::Buy,
                    notional_cents,
                    ..
                } => Some(*notional_cents),
                _ => None,
            })
            .sum();
        let total_sell_notional: i64 = engine
            .ledger()
            .entries
            .iter()
            .filter_map(|e| match &e.kind {
                PaperLedgerEventKind::OrderFilled {
                    side: PaperOrderSide::Sell,
                    notional_cents,
                    ..
                } => Some(*notional_cents),
                _ => None,
            })
            .sum();
        assert_eq!(
            flat.gross_realized_pnl_cents,
            total_sell_notional - total_buy_notional
        );
        let report = engine.reconcile().expect("final flip reconcile");
        assert_eq!(report.max_cent_discrepancy, 0);
    }

    #[test]
    fn replay_player_drives_paper_orders_and_unrealized_pnl() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");

        rec.record(NormalizedEvent::trade(
            instrument,
            UpdateMeta::new(
                1,
                ticker,
                UnixMs::from_millis(1_000),
                UnixMs::from_millis(1_000),
                Some(1),
                None,
                UpdateCoverage::Complete,
            ),
            Trade::native(
                UnixMs::from_millis(1_000),
                false,
                Price::from_f64(50_000.0),
                Qty::from_f64(0.5),
            ),
            Some(UnixMs::from_millis(1_000)),
        ))
        .unwrap();

        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(60_000),
                50_000.0,
                50_500.0,
                49_500.0,
                50_400.0,
                exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
                exchange::unit::MinTicksize::from(0.1),
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .unwrap();

        let seg = rec.finish_segment();
        let stream = ReplayStream::from_segments(vec![seg]).expect("replay stream");
        let mut player = ReplayPlayer::new(
            stream,
            ReplayPlayerConfig {
                instrument,
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: crate::replay::ReplayStepMode::Event,
                initial_speed: crate::replay::ReplaySpeed::X1,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .expect("replay player");

        let mut paper = PaperEngine::new(
            PaperConfig::new(5_000_000, 10).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();

        // Submit resting buy limit at 49,800 before replay advances
        paper
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.5),
                    Price::from_f64(49_800.0),
                ),
                UnixMs::from_millis(900),
            )
            .unwrap();

        // Step 1: trade at 50,000 -> limit at 49,800 remains working
        let ev1 = paper.step_replay(&mut player).unwrap();
        assert!(ev1.is_empty());
        assert_eq!(paper.working_orders().unwrap().len(), 1);

        // Step 2: completed bar low 49,500..high 50,500, close 50,400 -> fills buy limit @ 49,800 and marks @ 50,400
        let ev2 = paper.step_replay(&mut player).unwrap();
        assert_eq!(ev2.len(), 1);
        assert!(paper.working_orders().unwrap().is_empty());

        let pos = paper.position(instrument).unwrap().unwrap();
        assert_eq!(pos.side, PaperPositionSide::Long);
        assert_eq!(pos.open_cost_cents, 2_490_000); // 0.5 * 49,800
        // Mark is bar close 50,400 => mark value 2_520_000 => unrealized +30_000 cents ($300)
        assert_eq!(pos.unrealized_pnl_cents, 30_000);
        paper.reconcile().expect("replay paper reconcile");
    }

    #[test]
    fn paper_label_persists_across_views_and_rejects_tampering() {
        assert!(PaperLabel::new("").is_err());
        assert!(PaperLabel::new("LIVE").is_err());
        assert!(PaperLabel::new("PRODUCTION").is_err());
        assert!(PaperLabel::new("PAPER-LIVE-MIXED").is_err());
        assert!(PaperLabel::new("PAPER").is_ok());

        let err: Result<PaperLabel, _> = serde_json::from_str("\"LIVE_BROKER\"");
        assert!(err.is_err());
    }

    #[test]
    fn negative_live_broker_client_and_live_transport_forbidden() {
        let live_req = PaperEngine::try_request_transport(RequestedExecutionTransport::LiveBroker);
        assert!(matches!(
            live_req,
            Err(PaperError::LiveTransportForbidden(_))
        ));

        let sim_req =
            PaperEngine::try_request_transport(RequestedExecutionTransport::SimulatedPaper);
        assert_eq!(sim_req, Ok(PaperTransportMode::SimulatedLedgerOnly));

        assert!(matches!(
            PaperTransportMode::try_from_mode_str("live"),
            Err(PaperError::LiveTransportForbidden(_))
        ));
        assert!(matches!(
            PaperTransportMode::try_from_mode_str("broker"),
            Err(PaperError::LiveTransportForbidden(_))
        ));
        assert_eq!(
            PaperTransportMode::try_from_mode_str("paper"),
            Ok(PaperTransportMode::SimulatedLedgerOnly)
        );

        // Verify product code in paper.rs has zero live transport/broker client symbols
        let full_src = include_str!("paper.rs");
        let product_src = full_src
            .split("\n#[cfg(test)]")
            .next()
            .expect("product section before #[cfg(test)]");
        for forbidden in [
            "AdapterHandles",
            "spawn_venues",
            "reqwest",
            "tokio",
            "TcpStream",
            "UdpSocket",
            "WebSocket",
            "BinanceHandle",
            "BybitHandle",
            "HyperliquidHandle",
            "OkexHandle",
            "MexcHandle",
        ] {
            assert!(
                !product_src.contains(forbidden),
                "paper product code must not reference live transport symbol `{forbidden}`"
            );
        }
    }

    fn recompute_ledger_checksums(ledger: &mut PaperLedger) {
        let mut running = compute_paper_ledger_seed(
            ledger.schema_version,
            &ledger.account_id,
            &ledger.paper_label,
            ledger.transport,
        );
        for entry in &mut ledger.entries {
            let cs = compute_paper_entry_checksum(
                running,
                entry.index,
                entry.timestamp,
                &entry.paper_label,
                entry.transport,
                &entry.kind,
            );
            entry.entry_checksum = cs;
            running = cs;
        }
        ledger.ledger_checksum = running;
    }

    #[test]
    fn negative_position_totals_disagreeing_with_ledger_sums_fails_reconciliation() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut engine = PaperEngine::new(
            PaperConfig::new(1_000_000, 10)
                .unwrap()
                .with_fees(5, 15)
                .unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(10_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_500),
                Price::from_f64(10_250.0),
            ))
            .unwrap();

        // Open marked position snapshot covers avg_entry_price, mark_price, mark_value_cents, unrealized_pnl_cents
        let open_snapshot = engine.snapshot().unwrap();
        open_snapshot
            .reconcile_with_ledger(engine.ledger(), engine.market_marks())
            .expect("untampered open snapshot reconciles");

        // Tamper: avg_entry_price + 1 tick
        let mut bad_avg_entry = open_snapshot.clone();
        let tick = PriceStep::from(ticker.min_ticksize).units;
        bad_avg_entry.positions[0].avg_entry_price = bad_avg_entry.positions[0]
            .avg_entry_price
            .map(|p| Price::from_units(p.units + tick));
        assert!(matches!(
            bad_avg_entry.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: mark_value_cents off by 1 cent
        let mut bad_mark_value = open_snapshot.clone();
        bad_mark_value.positions[0].mark_value_cents += 1;
        assert!(matches!(
            bad_mark_value.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: mark_price + 1 tick
        let mut bad_mark_price = open_snapshot.clone();
        bad_mark_price.positions[0].mark_price = bad_mark_price.positions[0]
            .mark_price
            .map(|p| Price::from_units(p.units + tick));
        assert!(matches!(
            bad_mark_price.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: position open_cost_cents, unrealized_pnl_cents, total_pnl_cents
        let mut bad_open_cost = open_snapshot.clone();
        bad_open_cost.positions[0].open_cost_cents += 1;
        assert!(matches!(
            bad_open_cost.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_upnl = open_snapshot.clone();
        bad_upnl.positions[0].unrealized_pnl_cents += 1;
        assert!(matches!(
            bad_upnl.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_total_pnl = open_snapshot.clone();
        bad_total_pnl.positions[0].total_pnl_cents += 1;
        assert!(matches!(
            bad_total_pnl.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: snapshot_checksum
        let mut bad_snapshot_cs = open_snapshot.clone();
        bad_snapshot_cs.snapshot_checksum ^= 1;
        assert!(matches!(
            bad_snapshot_cs.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: schema_version
        let mut bad_schema = open_snapshot.clone();
        bad_schema.schema_version += 1;
        assert!(matches!(
            bad_schema.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: account_id on snapshot and summary
        let mut bad_account = open_snapshot.clone();
        bad_account.account_id = "wrong-account".to_owned();
        assert!(matches!(
            bad_account.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_summary_account = open_snapshot.clone();
        bad_summary_account.summary.account_id = "wrong-account".to_owned();
        assert!(matches!(
            bad_summary_account.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: as_of backward (and forward) and summary.as_of
        let mut bad_as_of_back = open_snapshot.clone();
        bad_as_of_back.as_of = UnixMs::from_millis(bad_as_of_back.as_of.as_u64() - 1);
        assert!(matches!(
            bad_as_of_back.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_as_of_fwd = open_snapshot.clone();
        bad_as_of_fwd.as_of = UnixMs::from_millis(bad_as_of_fwd.as_of.as_u64() + 1);
        assert!(matches!(
            bad_as_of_fwd.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_as_of_fwd_recomputed = open_snapshot.clone();
        bad_as_of_fwd_recomputed.as_of =
            UnixMs::from_millis(bad_as_of_fwd_recomputed.as_of.as_u64() + 1);
        bad_as_of_fwd_recomputed.snapshot_checksum = compute_paper_snapshot_checksum(
            bad_as_of_fwd_recomputed.schema_version,
            &bad_as_of_fwd_recomputed.account_id,
            &bad_as_of_fwd_recomputed.paper_label,
            bad_as_of_fwd_recomputed.transport,
            engine.ledger(),
            bad_as_of_fwd_recomputed.as_of,
            &bad_as_of_fwd_recomputed.summary,
            &bad_as_of_fwd_recomputed.tickets,
            &bad_as_of_fwd_recomputed.working_orders,
            &bad_as_of_fwd_recomputed.chart_markers,
            &bad_as_of_fwd_recomputed.positions,
            &bad_as_of_fwd_recomputed.fee_entries,
        );
        assert!(matches!(
            bad_as_of_fwd_recomputed.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_summary_as_of = open_snapshot.clone();
        bad_summary_as_of.summary.as_of =
            UnixMs::from_millis(bad_summary_as_of.summary.as_of.as_u64() + 1);
        assert!(matches!(
            bad_summary_as_of.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: ticket fields (avg_fill_price + 1 tick, side, status, remaining_qty, net_realized_pnl_cents)
        let mut bad_ticket_avg = open_snapshot.clone();
        bad_ticket_avg.tickets[0].avg_fill_price = bad_ticket_avg.tickets[0]
            .avg_fill_price
            .map(|p| Price::from_units(p.units + tick));
        assert!(matches!(
            bad_ticket_avg.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_ticket_side = open_snapshot.clone();
        bad_ticket_side.tickets[0].side = bad_ticket_side.tickets[0].side.opposite();
        assert!(matches!(
            bad_ticket_side.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_ticket_status = open_snapshot.clone();
        bad_ticket_status.tickets[0].status = PaperTicketStatus::Cancelled;
        assert!(matches!(
            bad_ticket_status.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_ticket_rem = open_snapshot.clone();
        bad_ticket_rem.tickets[0].remaining_qty = Qty::from_units(1);
        assert!(matches!(
            bad_ticket_rem.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_ticket_net = open_snapshot.clone();
        bad_ticket_net.tickets[0].net_realized_pnl_cents += 1;
        assert!(matches!(
            bad_ticket_net.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: marker fields (kind, price, qty, ledger_event_index)
        let mut bad_marker_kind = open_snapshot.clone();
        bad_marker_kind.chart_markers[1].kind = PaperMarkerKind::FillClose;
        assert!(matches!(
            bad_marker_kind.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_marker_price = open_snapshot.clone();
        bad_marker_price.chart_markers[1].price =
            Price::from_units(bad_marker_price.chart_markers[1].price.units + tick);
        assert!(matches!(
            bad_marker_price.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_marker_qty = open_snapshot.clone();
        bad_marker_qty.chart_markers[1].qty =
            Qty::from_units(bad_marker_qty.chart_markers[1].qty.units + 1);
        assert!(matches!(
            bad_marker_qty.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_marker_link = open_snapshot.clone();
        bad_marker_link.chart_markers[1].ledger_event_index = 999;
        assert!(matches!(
            bad_marker_link.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper: fee_entries fields (order_id, liquidity kind, fee_bps)
        let mut bad_fee_order = open_snapshot.clone();
        bad_fee_order.fee_entries[0].order_id = 999;
        assert!(matches!(
            bad_fee_order.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_fee_kind = open_snapshot.clone();
        bad_fee_kind.fee_entries[0].liquidity = PaperLiquidityRole::Maker;
        assert!(matches!(
            bad_fee_kind.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_fee_bps = open_snapshot;
        bad_fee_bps.fee_entries[0].fee_bps += 1;
        assert!(matches!(
            bad_fee_bps.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Close position and verify closed-position tamper checks too
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(2_000),
                Price::from_f64(10_500.0),
            ))
            .unwrap();
        engine
            .close_position(instrument, UnixMs::from_millis(2_000), None)
            .unwrap();

        let valid_snapshot = engine.snapshot().unwrap();
        valid_snapshot
            .reconcile_with_ledger(engine.ledger(), engine.market_marks())
            .expect("untampered snapshot reconciles");

        // Tamper 1: position gross_realized_pnl_cents off by 1 cent
        let mut bad_pnl = valid_snapshot.clone();
        bad_pnl.positions[0].gross_realized_pnl_cents += 1;
        assert!(matches!(
            bad_pnl.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper 2: position signed_qty_units disagrees with ledger fills
        let mut bad_qty = valid_snapshot.clone();
        bad_qty.positions[0].signed_qty_units += 1;
        assert!(matches!(
            bad_qty.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper 3: position fees_paid_cents off by 1 cent
        let mut bad_fee = valid_snapshot.clone();
        bad_fee.positions[0].fees_paid_cents += 1;
        assert!(matches!(
            bad_fee.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Tamper 4: summary cash balance & equity off by 1 cent
        let mut bad_cash = valid_snapshot.clone();
        bad_cash.summary.cash_balance_cents -= 1;
        assert!(matches!(
            bad_cash.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut bad_equity = valid_snapshot;
        bad_equity.summary.equity_cents += 1;
        assert!(matches!(
            bad_equity.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Explicit NaN / Infinity rejection
        assert!(matches!(
            notional_cents(Price::from_f64(100.0), Qty::from_f64(1.0), Some(f64::NAN)),
            Err(PaperError::InvalidConfig(_))
        ));
        assert!(matches!(
            notional_cents(
                Price::from_f64(100.0),
                Qty::from_f64(1.0),
                Some(f64::INFINITY)
            ),
            Err(PaperError::InvalidConfig(_))
        ));
        assert!(matches!(
            price_from_cost_and_qty(10_000, 100_000_000, Some(f64::NAN)),
            Err(PaperError::InvalidConfig(_))
        ));
        assert!(matches!(
            price_from_cost_and_qty(10_000, 100_000_000, Some(f64::INFINITY)),
            Err(PaperError::InvalidConfig(_))
        ));
    }

    #[test]
    fn cancel_working_order_updates_ticket_marker_and_leaves_position_unchanged() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut engine = PaperEngine::new(
            PaperConfig::new(1_000_000, 10).unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();

        let id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.25),
                    Price::from_f64(40_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        assert_eq!(engine.working_orders().unwrap().len(), 1);

        engine
            .cancel_order(id, UnixMs::from_millis(1_200), "user cancelled")
            .unwrap();

        assert!(engine.working_orders().unwrap().is_empty());
        let ticket = engine.ticket(id).unwrap().unwrap();
        assert_eq!(ticket.status, PaperTicketStatus::Cancelled);
        assert_eq!(ticket.remaining_qty, Qty::ZERO);
        assert!(engine.positions().unwrap().is_empty());
        assert!(engine.fee_entries().unwrap().is_empty());

        let markers = engine.chart_markers().unwrap();
        assert_eq!(markers.len(), 2);
        assert_eq!(markers[0].kind, PaperMarkerKind::OrderSubmitted);
        assert_eq!(markers[1].kind, PaperMarkerKind::OrderCancelled);
        engine.reconcile().expect("cancel reconciliation");
    }

    #[test]
    fn export_json_csv_and_jsonl_derive_from_ledger_and_reconcile() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut engine = PaperEngine::new(
            PaperConfig::new(2_000_000, 10).unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(20_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(2_000),
                Price::from_f64(21_000.0),
            ))
            .unwrap();
        engine
            .close_position(instrument, UnixMs::from_millis(2_000), None)
            .unwrap();

        let json = engine.export_json().expect("export json");
        let bundle: PaperExportBundle = serde_json::from_str(&json).expect("decode bundle");
        assert_eq!(bundle.paper_label.as_str(), PAPER_MODE_BADGE);
        assert_eq!(bundle.transport, PaperTransportMode::SimulatedLedgerOnly);
        bundle.ledger.verify_integrity().expect("ledger verify");
        bundle
            .snapshot
            .reconcile_with_ledger(&bundle.ledger, engine.market_marks())
            .expect("bundle reconcile");

        let csv = engine.export_csv().expect("export csv");
        assert!(csv.contains("PAPER"));
        assert!(csv.contains("SUMMARY"));
        assert!(csv.contains("POSITION"));
        assert!(csv.contains("FEE"));

        let jsonl = engine.export_ledger_jsonl().expect("export jsonl");
        assert_eq!(jsonl.lines().count(), engine.ledger().entries.len());
        assert!(jsonl.contains(PAPER_MODE_BADGE));
    }

    #[test]
    fn from_json_verified_recomputes_derived_fields_and_rejects_tampered_checksum_chains() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(4, 12)
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        // A quote above the limit, so the buy is tested on submit and rests as maker.
        engine
            .on_market_quote(PaperMarketQuote::mid_or_mark(
                instrument,
                UnixMs::from_millis(1_050),
                Price::from_f64(50_100.0),
                Price::from_f64(50_200.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        engine
            .on_market_quote(PaperMarketQuote::mid_or_mark(
                instrument,
                UnixMs::from_millis(2_000),
                Price::from_f64(49_999.0),
                Price::from_f64(50_000.0),
            ))
            .unwrap();
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(2_500),
                Price::from_f64(51_000.0),
            ))
            .unwrap();
        engine
            .close_position(instrument, UnixMs::from_millis(3_000), None)
            .unwrap();

        // Valid JSON round-trip passes
        let valid_json = serde_json::to_string(engine.ledger()).unwrap();
        let decoded =
            PaperLedger::from_json_verified(&valid_json).expect("valid ledger round-trip");
        assert_eq!(&decoded, engine.ledger());

        // Find the first OrderFilled entry index
        let fill_idx = decoded
            .entries
            .iter()
            .position(|e| matches!(e.kind, PaperLedgerEventKind::OrderFilled { .. }))
            .expect("fill entry");

        // 1. Tamper fee_cents and recompute the ENTIRE checksum chain -> must still REJECT
        let mut bad_fee_ledger = decoded.clone();
        if let PaperLedgerEventKind::OrderFilled {
            ref mut fee_cents, ..
        } = bad_fee_ledger.entries[fill_idx].kind
        {
            *fee_cents += 1;
        }
        recompute_ledger_checksums(&mut bad_fee_ledger);
        bad_fee_ledger
            .verify_integrity()
            .expect("checksum chain itself was recomputed");
        let bad_fee_json = serde_json::to_string(&bad_fee_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_fee_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // 2. Tamper fee_bps (swap maker/taker bps) and recompute checksum chain -> must REJECT
        let mut bad_bps_ledger = decoded.clone();
        if let PaperLedgerEventKind::OrderFilled {
            ref mut fee_bps, ..
        } = bad_bps_ledger.entries[fill_idx].kind
        {
            *fee_bps = 12;
        }
        recompute_ledger_checksums(&mut bad_bps_ledger);
        let bad_bps_json = serde_json::to_string(&bad_bps_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_bps_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // 3. Tamper notional_cents and recompute checksum chain -> must REJECT
        let mut bad_notional_ledger = decoded.clone();
        if let PaperLedgerEventKind::OrderFilled {
            ref mut notional_cents,
            ..
        } = bad_notional_ledger.entries[fill_idx].kind
        {
            *notional_cents += 1;
        }
        recompute_ledger_checksums(&mut bad_notional_ledger);
        let bad_notional_json = serde_json::to_string(&bad_notional_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_notional_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // 4. Tamper position_effect and recompute checksum chain -> must REJECT
        let mut bad_effect_ledger = decoded.clone();
        if let PaperLedgerEventKind::OrderFilled {
            ref mut position_effect,
            ..
        } = bad_effect_ledger.entries[fill_idx].kind
        {
            *position_effect = PaperPositionEffect::Increase;
        }
        recompute_ledger_checksums(&mut bad_effect_ledger);
        let bad_effect_json = serde_json::to_string(&bad_effect_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_effect_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // 5. Tamper submitted_price = None for a limit order and recompute checksum chain -> must REJECT
        let limit_submit_idx = decoded
            .entries
            .iter()
            .position(|e| {
                matches!(
                    e.kind,
                    PaperLedgerEventKind::OrderSubmitted {
                        order_type: PaperOrderType::Limit { .. },
                        ..
                    }
                )
            })
            .expect("limit submit entry");
        let mut bad_limit_none_ledger = decoded.clone();
        if let PaperLedgerEventKind::OrderSubmitted {
            ref mut submitted_price,
            ..
        } = bad_limit_none_ledger.entries[limit_submit_idx].kind
        {
            *submitted_price = None;
        }
        recompute_ledger_checksums(&mut bad_limit_none_ledger);
        let bad_limit_none_json = serde_json::to_string(&bad_limit_none_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_limit_none_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // 6. Tamper submitted_price = wrong limit price and recompute checksum chain -> must REJECT
        let mut bad_limit_price_ledger = decoded.clone();
        if let PaperLedgerEventKind::OrderSubmitted {
            ref mut submitted_price,
            ..
        } = bad_limit_price_ledger.entries[limit_submit_idx].kind
        {
            *submitted_price = Some(Price::from_f64(49_000.0));
        }
        recompute_ledger_checksums(&mut bad_limit_price_ledger);
        let bad_limit_price_json = serde_json::to_string(&bad_limit_price_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_limit_price_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // 7. Tamper submitted_price = None for a market order and recompute checksum chain -> must REJECT
        let market_submit_idx = decoded
            .entries
            .iter()
            .position(|e| {
                matches!(
                    e.kind,
                    PaperLedgerEventKind::OrderSubmitted {
                        order_type: PaperOrderType::Market,
                        ..
                    }
                )
            })
            .expect("market submit entry");
        let mut bad_market_none_ledger = decoded;
        if let PaperLedgerEventKind::OrderSubmitted {
            ref mut submitted_price,
            ..
        } = bad_market_none_ledger.entries[market_submit_idx].kind
        {
            *submitted_price = None;
        }
        recompute_ledger_checksums(&mut bad_market_none_ledger);
        let bad_market_none_json = serde_json::to_string(&bad_market_none_ledger).unwrap();
        assert!(matches!(
            PaperLedger::from_json_verified(&bad_market_none_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));
    }

    #[test]
    fn contract_size_instrument_notional_and_reconciliation_to_the_cent() {
        // Branch 1: fractional contract_size = Some(0.01)
        let small_cs_ticker = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::MexcLinear),
            0.1,
            1.0,
            Some(0.01),
        );
        let small_inst = small_cs_ticker.instrument_id();

        // Branch 2: multiplier contract_size = Some(10.0)
        let large_cs_ticker = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::OkexLinear),
            0.01,
            1.0,
            Some(10.0),
        );
        let large_inst = large_cs_ticker.instrument_id();

        // Branch 3: unit contract_size = Some(1.0)
        let unit_cs_ticker = TickerInfo::new(
            Ticker::new("SOLUSDT", Exchange::BinanceLinear),
            0.01,
            1.0,
            Some(1.0),
        );
        let unit_inst = unit_cs_ticker.instrument_id();

        let cfg = PaperConfig::new(50_000_000, 10)
            .unwrap()
            .with_fees(5, 10)
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        // 250 contracts * 0.01 * $50,123.45 = $125,308.625 -> half-away = 12_530_863 cents
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                small_inst,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_123.45),
            ))
            .unwrap();
        let small_buy_id = engine
            .submit_order(
                PaperOrderRequest::market(small_inst, PaperOrderSide::Buy, Qty::from_f64(250.0)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let small_ticket = engine.ticket(small_buy_id).unwrap().unwrap();
        assert_eq!(small_ticket.notional_cents, 12_530_863);
        assert_eq!(small_ticket.fee_cents, 12_531); // round_half_away(12_530_863 * 10 / 10_000)

        // Mark @ $51,000.00 -> 250 * 0.01 * 51,000 = $127,500.00 = 12_750_000 cents
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                small_inst,
                UnixMs::from_millis(1_500),
                Price::from_f64(51_000.0),
            ))
            .unwrap();
        let small_pos = engine.position(small_inst).unwrap().unwrap();
        assert_eq!(small_pos.mark_value_cents, 12_750_000);
        assert_eq!(small_pos.unrealized_pnl_cents, 12_750_000 - 12_530_863);
        assert!(small_pos.avg_entry_price.is_some());

        // 2 contracts * 10.0 * $100.005 = $2,000.10 = 200_010 cents
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                large_inst,
                UnixMs::from_millis(2_000),
                Price::from_f64(100.005),
            ))
            .unwrap();
        let large_buy_id = engine
            .submit_order(
                PaperOrderRequest::market(large_inst, PaperOrderSide::Buy, Qty::from_f64(2.0)),
                UnixMs::from_millis(2_000),
            )
            .unwrap();
        let large_ticket = engine.ticket(large_buy_id).unwrap().unwrap();
        assert_eq!(large_ticket.notional_cents, 200_010);
        assert_eq!(large_ticket.fee_cents, 200);

        // 3 contracts * 1.0 * $100.005 = $300.015 -> half-away = 30_002 cents
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                unit_inst,
                UnixMs::from_millis(2_500),
                Price::from_f64(100.005),
            ))
            .unwrap();
        let unit_buy_id = engine
            .submit_order(
                PaperOrderRequest::market(unit_inst, PaperOrderSide::Buy, Qty::from_f64(3.0)),
                UnixMs::from_millis(2_500),
            )
            .unwrap();
        let unit_ticket = engine.ticket(unit_buy_id).unwrap().unwrap();
        assert_eq!(unit_ticket.notional_cents, 30_002);
        assert_eq!(unit_ticket.fee_cents, 30);

        // Close small_inst @ $51,000.00 -> realized = 12_750_000 - 12_530_863 = 219_137 cents
        engine
            .close_position(small_inst, UnixMs::from_millis(3_000), None)
            .unwrap();
        let small_closed = engine.position(small_inst).unwrap().unwrap();
        assert_eq!(small_closed.side, PaperPositionSide::Flat);
        assert_eq!(small_closed.gross_realized_pnl_cents, 219_137);

        let report = engine.reconcile().expect("contract size reconciliation");
        assert_eq!(report.max_cent_discrepancy, 0);
    }

    #[test]
    fn corrupt_ledger_view_access_returns_err_without_panic() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut engine = PaperEngine::new(
            PaperConfig::new(2_000_000, 10).unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(20_000.0),
            ))
            .unwrap();
        let filled_id = engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let _working_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.1),
                    Price::from_f64(19_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();

        // Corrupt ledger checksum -> every view accessor must return Err(PaperError::LedgerIntegrity)
        engine.ledger.entries[1].entry_checksum ^= 1;

        assert!(matches!(
            engine.working_orders(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.tickets(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.ticket(filled_id),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.chart_markers(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.positions(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.position(instrument),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.fee_entries(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.summary(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.snapshot(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.reconcile(),
            Err(PaperError::LedgerIntegrity(_))
        ));
        assert!(matches!(
            engine.export_bundle(),
            Err(PaperError::LedgerIntegrity(_))
        ));
    }

    #[test]
    fn invalid_submit_order_leaves_state_byte_identical() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let other_instrument = TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        )
        .instrument_id();

        let mut engine = PaperEngine::new(
            PaperConfig::new(5_000_000, 10).unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(25_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5)),
                UnixMs::from_millis(1_200),
            )
            .unwrap();

        let before_clock = engine.clock();
        let before_ledger = serde_json::to_vec(engine.ledger()).unwrap();
        let before_snapshot = serde_json::to_vec(&engine.snapshot().unwrap()).unwrap();

        let invalid_requests = [
            (
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::ZERO),
                UnixMs::from_millis(2_000),
            ),
            (
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.1),
                    Price::from_units(0),
                ),
                UnixMs::from_millis(2_100),
            ),
            (
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.1),
                    Price::from_units(-5),
                ),
                UnixMs::from_millis(2_200),
            ),
            (
                PaperOrderRequest::market(
                    other_instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                ),
                UnixMs::from_millis(2_300),
            ),
            (
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.1))
                    .with_reduce_only(true),
                UnixMs::from_millis(2_400),
            ),
            (
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(0.1)),
                UnixMs::from_millis(900),
            ),
        ];

        for (req, ts) in invalid_requests {
            assert!(engine.submit_order(req, ts).is_err());
            assert_eq!(engine.clock(), before_clock);
            assert_eq!(serde_json::to_vec(engine.ledger()).unwrap(), before_ledger);
            assert_eq!(
                serde_json::to_vec(&engine.snapshot().unwrap()).unwrap(),
                before_snapshot
            );
        }
    }

    #[test]
    fn failing_quote_fill_leaves_engine_state_byte_identical() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 10).unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5)),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        // Working order 1: would normally succeed at 49,500
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.1),
                    Price::from_f64(49_500.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .unwrap();
        // Working order 2: Buy StopMarket above market that overflows notional_cents when triggered
        engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_units(i64::MAX / 2),
                    Price::from_units(i64::MAX / 2),
                ),
                UnixMs::from_millis(1_300),
            )
            .unwrap();

        let before_clock = engine.clock();
        let before_next_fill_id = engine.next_fill_id;
        let before_marks = engine.market_marks().clone();
        let before_ledger = serde_json::to_vec(engine.ledger()).unwrap();
        let before_positions = serde_json::to_vec(&engine.positions().unwrap()).unwrap();
        let before_working = serde_json::to_vec(&engine.working_orders().unwrap()).unwrap();
        let before_snapshot = serde_json::to_vec(&engine.snapshot().unwrap()).unwrap();

        let mut trigger_quote = PaperMarketQuote::last_only(
            instrument,
            UnixMs::from_millis(2_000),
            Price::from_f64(49_000.0),
        );
        trigger_quote.bar_low = Some(Price::from_f64(49_000.0));
        trigger_quote.bar_high = Some(Price::from_units(i64::MAX / 2));
        let err = engine.on_market_quote(trigger_quote);
        assert!(err.is_err());

        assert_eq!(engine.clock(), before_clock);
        assert_eq!(engine.next_fill_id, before_next_fill_id);
        assert_eq!(engine.market_marks(), &before_marks);
        assert_eq!(serde_json::to_vec(engine.ledger()).unwrap(), before_ledger);
        assert_eq!(
            serde_json::to_vec(&engine.positions().unwrap()).unwrap(),
            before_positions
        );
        assert_eq!(
            serde_json::to_vec(&engine.working_orders().unwrap()).unwrap(),
            before_working
        );
        assert_eq!(
            serde_json::to_vec(&engine.snapshot().unwrap()).unwrap(),
            before_snapshot
        );
        engine.reconcile().expect("state remains reconcilable");

        // Also test 100%-slippage Sell StopMarket hitting fill_price == 0
        let mut slip_engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 10)
                .unwrap()
                .with_slippage_bps(10_000)
                .unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();
        slip_engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.1),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        let slip_before_clock = slip_engine.clock();
        let slip_before_marks = slip_engine.market_marks().clone();
        let slip_before_ledger = serde_json::to_vec(slip_engine.ledger()).unwrap();
        assert!(matches!(
            slip_engine.on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(2_000),
                Price::from_f64(49_000.0),
            )),
            Err(PaperError::InvalidOrder(_))
        ));
        assert_eq!(slip_engine.clock(), slip_before_clock);
        assert_eq!(slip_engine.market_marks(), &slip_before_marks);
        assert_eq!(
            serde_json::to_vec(slip_engine.ledger()).unwrap(),
            slip_before_ledger
        );
    }

    #[test]
    fn failing_replay_sync_leaves_counters_and_state_unchanged() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");
        rec.record(NormalizedEvent::trade(
            instrument,
            UpdateMeta::new(
                1,
                ticker,
                UnixMs::from_millis(1_000),
                UnixMs::from_millis(1_000),
                Some(1),
                None,
                UpdateCoverage::Complete,
            ),
            Trade::native(
                UnixMs::from_millis(1_000),
                false,
                Price::from_f64(50_000.0),
                Qty::from_f64(0.5),
            ),
            Some(UnixMs::from_millis(1_000)),
        ))
        .unwrap();
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(60_000),
                50_000.0,
                50_500.0,
                49_500.0,
                50_400.0,
                // Volume must not bind below the huge order qty below: M5.2
                // caps bar fills at bar volume, and a 10-coin cap would shrink
                // the fill so its notional fits i64 instead of overflowing.
                exchange::Volume::TotalOnly(Qty::from_units(i64::MAX / 2)),
                exchange::unit::MinTicksize::from(0.1),
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .unwrap();

        let seg = rec.finish_segment();
        let stream = ReplayStream::from_segments(vec![seg]).expect("replay stream");
        let mut player = ReplayPlayer::new(
            stream,
            ReplayPlayerConfig {
                instrument,
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: crate::replay::ReplayStepMode::Event,
                initial_speed: crate::replay::ReplaySpeed::X1,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .expect("replay player");
        player.step().unwrap();
        player.step().unwrap();
        let replay_snapshot = player.snapshot();
        assert!(!replay_snapshot.trades.is_empty());
        assert!(!replay_snapshot.confirmed_bars.is_empty());

        let mut paper = PaperEngine::new(
            PaperConfig::new(5_000_000, 10).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();
        // Order whose fill overflows notional_cents once triggered by replay snapshot quote
        paper
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_units(i64::MAX / 2),
                    Price::from_units(i64::MAX / 2),
                ),
                UnixMs::from_millis(900),
            )
            .unwrap();

        let before_trade_counts = paper.last_replay_trade_count.clone();
        let before_bar_times = paper.last_replay_bar_time.clone();
        let before_clock = paper.clock();
        let before_marks = paper.market_marks().clone();
        let before_ledger = serde_json::to_vec(paper.ledger()).unwrap();
        let before_positions = serde_json::to_vec(&paper.positions().unwrap()).unwrap();
        let before_snapshot = serde_json::to_vec(&paper.snapshot().unwrap()).unwrap();

        assert!(paper.sync_from_replay_snapshot(&replay_snapshot).is_err());

        assert_eq!(paper.last_replay_trade_count, before_trade_counts);
        assert_eq!(paper.last_replay_bar_time, before_bar_times);
        assert_eq!(paper.clock(), before_clock);
        assert_eq!(paper.market_marks(), &before_marks);
        assert_eq!(serde_json::to_vec(paper.ledger()).unwrap(), before_ledger);
        assert_eq!(
            serde_json::to_vec(&paper.positions().unwrap()).unwrap(),
            before_positions
        );
        assert_eq!(
            serde_json::to_vec(&paper.snapshot().unwrap()).unwrap(),
            before_snapshot
        );
        paper.reconcile().expect("state remains reconcilable");
    }

    #[test]
    fn m5_2_touch_vs_cross_distinguishes_bar_and_trade_touch_from_strict_cross_without_queue_priority()
     {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .expect("cfg")
            .with_fees(5, 15)
            .expect("fees");
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).expect("engine");

        // Resting Buy Limit @ 50,000.0 and resting Sell Limit @ 52,000.0
        let buy_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.5),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .expect("submit buy limit");
        let sell_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.5),
                    Price::from_f64(52_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .expect("submit sell limit");

        // Fixture bar 1: ONLY TOUCHES both limits (low == 50,000, high == 52,000, close == 50,000, huge volume)
        // Must produce ZERO fills — cannot infer queue priority from candle touch or volume!
        let touch_bar = Kline::new(
            UnixMs::from_millis(2_000),
            51_000.0,
            52_000.0,
            50_000.0,
            50_000.0,
            exchange::Volume::TotalOnly(Qty::from_f64(1_000_000.0)),
            ticker.min_ticksize,
        );
        let touch_events = engine
            .on_bar(instrument, touch_bar, UnixMs::from_millis(2_000))
            .expect("touch bar");
        assert!(
            touch_events.is_empty(),
            "touching bar must not fill resting limits"
        );
        assert_eq!(engine.working_orders().unwrap().len(), 2);
        assert!(engine.fee_entries().unwrap().is_empty());
        assert!(engine.positions().unwrap().is_empty());
        assert_eq!(engine.touch_no_fill_count(), 2);

        // Single trade print at exact limit price 50,000.0 is also a touch (no queue priority inferred) -> NO fill
        let trade_touch = Trade::native(
            UnixMs::from_millis(2_500),
            false,
            Price::from_f64(50_000.0),
            Qty::from_f64(100.0),
        );
        let trade_events = engine
            .on_trade(instrument, trade_touch, UnixMs::from_millis(2_500))
            .expect("trade touch");
        assert!(
            trade_events.is_empty(),
            "trade print at exact limit price must not fill without cross"
        );
        assert_eq!(engine.working_orders().unwrap().len(), 2);

        // Fixture bar 2: strictly crosses Buy Limit (low = 49,999.9 < 50,000.0), only touches Sell Limit (high = 52,000.0)
        let cross_buy_bar = Kline::new(
            UnixMs::from_millis(3_000),
            51_000.0,
            52_000.0,
            49_999.9,
            51_000.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        let buy_fill_events = engine
            .on_bar(instrument, cross_buy_bar, UnixMs::from_millis(3_000))
            .expect("cross buy bar");
        assert_eq!(buy_fill_events.len(), 1);
        assert_eq!(
            engine.ticket(buy_id).unwrap().unwrap().status,
            PaperTicketStatus::Filled
        );
        assert_eq!(
            engine.ticket(sell_id).unwrap().unwrap().status,
            PaperTicketStatus::Working
        );

        // Fixture bar 3: strictly crosses Sell Limit (high = 52,000.1 > 52,000.0)
        let cross_sell_bar = Kline::new(
            UnixMs::from_millis(4_000),
            51_000.0,
            52_000.1,
            50_800.0,
            51_800.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        let sell_fill_events = engine
            .on_bar(instrument, cross_sell_bar, UnixMs::from_millis(4_000))
            .expect("cross sell bar");
        assert_eq!(sell_fill_events.len(), 1);
        assert_eq!(
            engine.ticket(sell_id).unwrap().unwrap().status,
            PaperTicketStatus::Filled
        );
        assert!(engine.working_orders().unwrap().is_empty());
        engine.reconcile().expect("touch vs cross reconcile");
    }

    #[test]
    fn m5_2_simultaneous_stop_and_target_exits_never_resolve_optimistically_and_expose_tie_break() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();

        // 1. Default tie-break: StopFirstPessimistic (Long position)
        let cfg = PaperConfig::new(10_000_000, 10)
            .expect("cfg")
            .with_fees(5, 10)
            .expect("fees");
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).expect("engine");
        assert_eq!(
            engine.ambiguous_bar_tie_break(),
            PaperBarTieBreak::StopFirstPessimistic
        );
        assert_eq!(engine.ambiguous_bar_count().unwrap(), 0);

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(1.0)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();

        // Submit TARGET Limit FIRST (lower order_id) and STOP SECOND (higher order_id)
        // to prove order_id ordering does NOT silently resolve target optimistically!
        let target_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(52_000.0),
                )
                .with_reduce_only(true),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        let stop_id = engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(49_000.0),
                )
                .with_reduce_only(true),
                UnixMs::from_millis(1_100),
            )
            .unwrap();

        // Ambiguous bar hits BOTH stop (low 48,500 <= 49,000) and target (high 52,500 > 52,000)
        let ambiguous_bar = Kline::new(
            UnixMs::from_millis(2_000),
            50_500.0,
            52_500.0,
            48_500.0,
            51_500.0,
            exchange::Volume::TotalOnly(Qty::from_f64(50.0)),
            ticker.min_ticksize,
        );
        engine
            .on_bar(instrument, ambiguous_bar, UnixMs::from_millis(2_000))
            .expect("ambiguous bar processed with pessimistic tie-break");

        assert_eq!(engine.ambiguous_bar_count().unwrap(), 1);
        let summary = engine.summary().unwrap();
        assert_eq!(summary.ambiguous_bar_count, 1);
        assert_eq!(
            summary.ambiguous_bar_tie_break,
            PaperBarTieBreak::StopFirstPessimistic
        );

        let stop_ticket = engine.ticket(stop_id).unwrap().unwrap();
        let target_ticket = engine.ticket(target_id).unwrap().unwrap();
        assert_eq!(stop_ticket.status, PaperTicketStatus::Filled);
        assert_eq!(target_ticket.status, PaperTicketStatus::Rejected);
        // Long @ 50,000 stopped out @ 49,000 -> -100,000 cents gross loss (never +200,000 target profit!)
        assert_eq!(stop_ticket.gross_realized_pnl_cents, -100_000);
        let pos = engine.position(instrument).unwrap().unwrap();
        assert_eq!(pos.side, PaperPositionSide::Flat);
        assert_eq!(pos.gross_realized_pnl_cents, -100_000);

        let report = engine.reconcile().expect("ambiguous bar reconcile");
        assert_eq!(report.ambiguous_bar_count, 1);
        assert_eq!(
            report.ambiguous_bar_tie_break,
            PaperBarTieBreak::StopFirstPessimistic
        );

        // 2. Mirror Short case with OCO group: Target submitted first, Stop second
        let mut short_engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 10)
                .unwrap()
                .with_fees(5, 10)
                .unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();
        short_engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();
        short_engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(1.0)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let short_target = short_engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(48_000.0),
                )
                .with_oco_group("short-exit"),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        let short_stop = short_engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(51_000.0),
                )
                .with_oco_group("short-exit"),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        short_engine
            .on_bar(
                instrument,
                Kline::new(
                    UnixMs::from_millis(2_000),
                    49_500.0,
                    51_500.0,
                    47_500.0,
                    48_200.0,
                    exchange::Volume::TotalOnly(Qty::from_f64(25.0)),
                    ticker.min_ticksize,
                ),
                UnixMs::from_millis(2_000),
            )
            .unwrap();
        assert_eq!(short_engine.ambiguous_bar_count().unwrap(), 1);
        assert_eq!(
            short_engine.ticket(short_stop).unwrap().unwrap().status,
            PaperTicketStatus::Filled
        );
        assert_eq!(
            short_engine.ticket(short_target).unwrap().unwrap().status,
            PaperTicketStatus::Cancelled
        );
        assert_eq!(
            short_engine
                .position(instrument)
                .unwrap()
                .unwrap()
                .gross_realized_pnl_cents,
            -100_000
        );
        short_engine.reconcile().unwrap();

        // 3. CancelAmbiguousExits & RejectBarOnAmbiguity modes
        let mut cancel_engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 10)
                .unwrap()
                .with_ambiguous_bar_tie_break(PaperBarTieBreak::CancelAmbiguousExits)
                .unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();
        cancel_engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();
        cancel_engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(1.0)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let c_target = cancel_engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(52_000.0),
                )
                .with_reduce_only(true),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        let c_stop = cancel_engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(49_000.0),
                )
                .with_reduce_only(true),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        cancel_engine
            .on_bar(instrument, ambiguous_bar, UnixMs::from_millis(2_000))
            .unwrap();
        assert_eq!(cancel_engine.ambiguous_bar_count().unwrap(), 1);
        assert_eq!(
            cancel_engine.ticket(c_target).unwrap().unwrap().status,
            PaperTicketStatus::Cancelled
        );
        assert_eq!(
            cancel_engine.ticket(c_stop).unwrap().unwrap().status,
            PaperTicketStatus::Cancelled
        );
        cancel_engine.reconcile().unwrap();

        let mut reject_engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 10)
                .unwrap()
                .with_ambiguous_bar_tie_break(PaperBarTieBreak::RejectBarOnAmbiguity)
                .unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();
        reject_engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();
        reject_engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(1.0)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        reject_engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(52_000.0),
                )
                .with_reduce_only(true),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        reject_engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(49_000.0),
                )
                .with_reduce_only(true),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        assert!(matches!(
            reject_engine.on_bar(instrument, ambiguous_bar, UnixMs::from_millis(2_000)),
            Err(PaperError::AmbiguousBar { .. })
        ));
    }

    #[test]
    fn m5_2_latency_delays_market_limit_and_stop_execution_until_effective_time() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_latency_ms(500);
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();

        // Market order submitted at t=1_000 with 500ms latency -> effective_at=1_500
        let mkt_id = engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let pending_mkt = engine.ticket(mkt_id).unwrap().unwrap();
        assert_eq!(pending_mkt.status, PaperTicketStatus::Working);
        assert_eq!(pending_mkt.effective_at, UnixMs::from_millis(1_500));

        // Quote at t=1_250 (< 1_500) must NOT fill
        let ev_early = engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_250),
                Price::from_f64(50_100.0),
            ))
            .unwrap();
        assert!(ev_early.is_empty());
        assert_eq!(
            engine.ticket(mkt_id).unwrap().unwrap().status,
            PaperTicketStatus::Working
        );

        // Quote at t=1_500 (>= 1_500) fills at the 1_500 price (50_200.0)
        let ev_ready = engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_500),
                Price::from_f64(50_200.0),
            ))
            .unwrap();
        assert_eq!(ev_ready.len(), 1);
        let filled_mkt = engine.ticket(mkt_id).unwrap().unwrap();
        assert_eq!(filled_mkt.status, PaperTicketStatus::Filled);
        assert_eq!(filled_mkt.avg_fill_price, Some(Price::from_f64(50_200.0)));

        // Resting Limit submitted at t=2_000 with 500ms latency -> crossing bar at t=2_400 ignored, t=2_500 fills
        let lim_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.5),
                    Price::from_f64(50_500.0),
                ),
                UnixMs::from_millis(2_000),
            )
            .unwrap();
        let early_cross_bar = Kline::new(
            UnixMs::from_millis(2_400),
            50_200.0,
            51_000.0,
            50_100.0,
            50_800.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        assert!(
            engine
                .on_bar(instrument, early_cross_bar, UnixMs::from_millis(2_400))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            engine.ticket(lim_id).unwrap().unwrap().status,
            PaperTicketStatus::Working
        );

        let ready_cross_bar = Kline::new(
            UnixMs::from_millis(2_500),
            50_800.0,
            51_000.0,
            50_400.0,
            50_700.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        let lim_events = engine
            .on_bar(instrument, ready_cross_bar, UnixMs::from_millis(2_500))
            .unwrap();
        assert_eq!(lim_events.len(), 1);
        assert_eq!(
            engine.ticket(lim_id).unwrap().unwrap().status,
            PaperTicketStatus::Filled
        );
        engine.reconcile().unwrap();
    }

    #[test]
    fn m5_2_spread_and_slippage_model_bid_ask_and_adverse_execution() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        // 20 bps spread (10 bps half-spread per side) + 10 bps slippage
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_spread_bps(20)
            .unwrap()
            .with_slippage_bps(10)
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        // Quote mid = 50,000.0 (no explicit bid/ask)
        // Effective ask = 50,000 * (20_020 / 20_000) = 50,050.0; + 10 bps slippage = 50,100.05
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument,
                UnixMs::from_millis(1_000),
                Price::from_f64(50_000.0),
            ))
            .unwrap();

        let buy_id = engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(1.0)),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let buy_ticket = engine.ticket(buy_id).unwrap().unwrap();
        assert_eq!(buy_ticket.avg_fill_price, Some(Price::from_f64(50_100.05)));

        // Buy Limit at 50,000.0 must NOT immediately fill as Taker when effective ask is 50,050.0
        let resting_lim_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.5),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_050),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(resting_lim_id).unwrap().unwrap().status,
            PaperTicketStatus::Working
        );
        engine
            .cancel_order(resting_lim_id, UnixMs::from_millis(1_060), "cleanup")
            .unwrap();

        // Sell Market at mid = 50,000.0:
        // Effective bid = 50,000 * (19_980 / 20_000) = 49,950.0; - 10 bps slippage = 49,900.05
        let sell_id = engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(1.0)),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        let sell_ticket = engine.ticket(sell_id).unwrap().unwrap();
        assert_eq!(sell_ticket.avg_fill_price, Some(Price::from_f64(49_900.05)));

        // StopMarket Sell @ 49,000.0 triggered by bar -> pays half-spread (10 bps) + slippage (10 bps)
        let stop_id = engine
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.5),
                    Price::from_f64(49_000.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .unwrap();
        engine
            .on_bar(
                instrument,
                Kline::new(
                    UnixMs::from_millis(2_000),
                    49_500.0,
                    49_600.0,
                    48_900.0,
                    49_000.0,
                    exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
                    ticker.min_ticksize,
                ),
                UnixMs::from_millis(2_000),
            )
            .unwrap();
        let stop_ticket = engine.ticket(stop_id).unwrap().unwrap();
        assert_eq!(stop_ticket.status, PaperTicketStatus::Filled);
        assert!(stop_ticket.avg_fill_price.unwrap() < Price::from_f64(49_000.0));
        engine.reconcile().unwrap();
    }

    #[test]
    fn m5_2_partial_fills_accumulate_across_quotes_and_bars_to_the_cent() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(5, 10)
            .unwrap()
            .with_max_bar_participation_bps(Some(3_000))
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        // Quote has 0.4 available ask liquidity
        engine
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    instrument,
                    UnixMs::from_millis(1_000),
                    Price::from_f64(49_999.0),
                    Price::from_f64(50_000.0),
                )
                .with_available_liquidity(Some(Qty::from_f64(0.4)), Some(Qty::from_f64(0.4))),
            )
            .unwrap();

        // GTC Buy Limit 1.0 @ 50,000.0 -> fills 0.4 immediately, leaves 0.6 Working/PartiallyFilled
        let gtc_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let t1 = engine.ticket(gtc_id).unwrap().unwrap();
        assert_eq!(t1.status, PaperTicketStatus::PartiallyFilled);
        assert_eq!(t1.filled_qty, Qty::from_f64(0.4));
        assert_eq!(t1.remaining_qty, Qty::from_f64(0.6));
        assert_eq!(engine.working_orders().unwrap().len(), 1);

        // Bar 1: volume 1.0, participation 30% -> fills 0.3, total filled 0.7, remaining 0.3
        let bar1 = Kline::new(
            UnixMs::from_millis(2_000),
            50_100.0,
            50_200.0,
            49_800.0,
            50_050.0,
            exchange::Volume::TotalOnly(Qty::from_f64(1.0)),
            ticker.min_ticksize,
        );
        engine
            .on_bar(instrument, bar1, UnixMs::from_millis(2_000))
            .unwrap();
        let t2 = engine.ticket(gtc_id).unwrap().unwrap();
        assert_eq!(t2.status, PaperTicketStatus::PartiallyFilled);
        assert_eq!(t2.filled_qty, Qty::from_f64(0.7));
        assert_eq!(t2.remaining_qty, Qty::from_f64(0.3));

        // Bar 2: volume 2.0, participation 30% (0.6 cap >= 0.3 remaining) -> fills remaining 0.3
        let bar2 = Kline::new(
            UnixMs::from_millis(3_000),
            50_050.0,
            50_150.0,
            49_700.0,
            50_100.0,
            exchange::Volume::TotalOnly(Qty::from_f64(2.0)),
            ticker.min_ticksize,
        );
        engine
            .on_bar(instrument, bar2, UnixMs::from_millis(3_000))
            .unwrap();
        let t3 = engine.ticket(gtc_id).unwrap().unwrap();
        assert_eq!(t3.status, PaperTicketStatus::Filled);
        assert_eq!(t3.filled_qty, Qty::from_f64(1.0));
        assert_eq!(t3.remaining_qty, Qty::ZERO);
        assert!(engine.working_orders().unwrap().is_empty());

        // IOC Market Sell 0.5 against available_bid_qty = 0.2 -> fills 0.2, cancels 0.3
        engine
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    instrument,
                    UnixMs::from_millis(3_500),
                    Price::from_f64(50_100.0),
                    Price::from_f64(50_101.0),
                )
                .with_available_liquidity(Some(Qty::from_f64(0.2)), Some(Qty::from_f64(0.2))),
            )
            .unwrap();
        let ioc_id = engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(0.5)),
                UnixMs::from_millis(3_500),
            )
            .unwrap();
        let ioc_ticket = engine.ticket(ioc_id).unwrap().unwrap();
        assert_eq!(ioc_ticket.status, PaperTicketStatus::Cancelled);
        assert_eq!(ioc_ticket.filled_qty, Qty::from_f64(0.2));
        assert_eq!(ioc_ticket.remaining_qty, Qty::ZERO);
        engine.reconcile().unwrap();
    }

    #[test]
    fn m5_2_rejections_record_ledger_events_and_reject_risk_post_only_and_fok() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(1_000_000, 10) // $10,000 cash
            .unwrap()
            .with_max_order_notional_cents(Some(2_500_000)) // $25,000 max order
            .unwrap()
            .with_max_position_abs_qty(Some(Qty::from_f64(0.3)))
            .unwrap()
            .with_enforce_cash_balance(true)
            .with_allow_short(false);
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        engine
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    instrument,
                    UnixMs::from_millis(1_000),
                    Price::from_f64(49_999.0),
                    Price::from_f64(50_000.0),
                )
                .with_available_liquidity(Some(Qty::from_f64(0.1)), Some(Qty::from_f64(0.1))),
            )
            .unwrap();

        // 1. Short disallowed when flat
        let rej_short = engine
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(0.1)),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(rej_short).unwrap().unwrap().status,
            PaperTicketStatus::Rejected
        );

        // 2. Insufficient cash (0.25 BTC @ 50k = $12,500 > $10,000 cash)
        let rej_cash = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.25),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(rej_cash).unwrap().unwrap().status,
            PaperTicketStatus::Rejected
        );

        // 3. Max order notional exceeded (1.0 BTC @ 50k = $50k > $25k)
        let rej_notional = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(30_000.0), // $30,000 > $25,000
                ),
                UnixMs::from_millis(1_300),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(rej_notional).unwrap().unwrap().status,
            PaperTicketStatus::Rejected
        );

        // 4. Max position exceeded (0.4 BTC > 0.3 max)
        let rej_pos = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.4),
                    Price::from_f64(20_000.0),
                ),
                UnixMs::from_millis(1_400),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(rej_pos).unwrap().unwrap().status,
            PaperTicketStatus::Rejected
        );

        // 5. PostOnly crossing the ask (ask = 50,000, buy limit = 50,000) -> Rejected
        let rej_post_only = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.1),
                    Price::from_f64(50_000.0),
                )
                .with_post_only(true),
                UnixMs::from_millis(1_500),
            )
            .unwrap();
        let post_only_ticket = engine.ticket(rej_post_only).unwrap().unwrap();
        assert_eq!(post_only_ticket.status, PaperTicketStatus::Rejected);
        assert!(post_only_ticket.rejection_reason.is_some());

        // 6. FillOrKill with insufficient available ask liquidity (wants 0.15, available 0.1) -> Rejected
        let rej_fok = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.15),
                    Price::from_f64(50_000.0),
                )
                .with_time_in_force(PaperTimeInForce::FillOrKill),
                UnixMs::from_millis(1_600),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(rej_fok).unwrap().unwrap().status,
            PaperTicketStatus::Rejected
        );

        assert!(engine.working_orders().unwrap().is_empty());
        assert!(engine.positions().unwrap().is_empty());
        engine.reconcile().unwrap();
    }

    #[test]
    fn m5_2_cancel_and_replace_updates_price_qty_latency_and_reconciles() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(5, 10)
            .unwrap()
            .with_latency_ms(200);
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        let id1 = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(49_000.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .unwrap();

        // Partial fill 0.4 @ 49,000.0 via L1 quote after latency
        engine
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    instrument,
                    UnixMs::from_millis(1_300),
                    Price::from_f64(48_999.0),
                    Price::from_f64(49_000.0),
                )
                .with_available_liquidity(Some(Qty::from_f64(0.4)), Some(Qty::from_f64(0.4))),
            )
            .unwrap();
        assert_eq!(
            engine.ticket(id1).unwrap().unwrap().status,
            PaperTicketStatus::PartiallyFilled
        );

        // Invalid replace (zero qty) must error atomically leaving id1 intact
        assert!(
            engine
                .replace_order(
                    id1,
                    PaperOrderReplace::qty(Qty::ZERO),
                    UnixMs::from_millis(1_400)
                )
                .is_err()
        );
        assert_eq!(
            engine.ticket(id1).unwrap().unwrap().status,
            PaperTicketStatus::PartiallyFilled
        );

        // Valid cancel & replace at t=1_500 -> new effective_at = 1_700, new price 49,500, new qty 0.8
        let id2 = engine
            .cancel_and_replace(
                id1,
                Some(Qty::from_f64(0.8)),
                Some(Price::from_f64(49_500.0)),
                UnixMs::from_millis(1_500),
                "reprice higher",
            )
            .unwrap();

        let old_ticket = engine.ticket(id1).unwrap().unwrap();
        assert_eq!(old_ticket.status, PaperTicketStatus::Cancelled);
        assert_eq!(old_ticket.filled_qty, Qty::from_f64(0.4));
        assert_eq!(old_ticket.remaining_qty, Qty::ZERO);
        assert_eq!(old_ticket.replaced_by_order_id, Some(id2));

        let new_ticket = engine.ticket(id2).unwrap().unwrap();
        assert_eq!(new_ticket.status, PaperTicketStatus::Working);
        assert_eq!(new_ticket.submitted_qty, Qty::from_f64(0.8));
        assert_eq!(new_ticket.submitted_price, Some(Price::from_f64(49_500.0)));
        assert_eq!(new_ticket.effective_at, UnixMs::from_millis(1_700));
        assert_eq!(new_ticket.replaces_order_id, Some(id1));

        // Bar at t=1_600 (< 1_700) does not fill id2 due to replace latency
        let early_bar = Kline::new(
            UnixMs::from_millis(1_600),
            49_600.0,
            49_700.0,
            49_200.0,
            49_600.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        assert!(
            engine
                .on_bar(instrument, early_bar, UnixMs::from_millis(1_600))
                .unwrap()
                .is_empty()
        );

        // Bar at t=1_700 (>= 1_700) strictly crosses 49,500 -> fills id2 (0.8 @ 49,500)
        let ready_bar = Kline::new(
            UnixMs::from_millis(1_700),
            49_600.0,
            49_700.0,
            49_400.0,
            49_600.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        engine
            .on_bar(instrument, ready_bar, UnixMs::from_millis(1_700))
            .unwrap();
        assert_eq!(
            engine.ticket(id2).unwrap().unwrap().status,
            PaperTicketStatus::Filled
        );
        let pos = engine.position(instrument).unwrap().unwrap();
        assert_eq!(pos.abs_qty, Qty::from_f64(1.2));
        engine.reconcile().unwrap();
    }

    #[test]
    fn m5_2_negative_guards_touch_not_cross_no_queue_priority_no_optimistic_exit() {
        let full_src = include_str!("paper.rs");
        let product_src = full_src
            .split("\n#[cfg(test)]")
            .next()
            .expect("product section before #[cfg(test)]");

        for forbidden in [
            "queue_priority",
            "queue_position",
            "infer_queue",
            "TargetFirst",
            "Optimistic",
        ] {
            assert!(
                !product_src.contains(forbidden),
                "paper product code must not contain forbidden heuristic symbol `{forbidden}`"
            );
        }

        // Verify a fixture bar touching limit_price with open == low == close == limit_price produces NO fill
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut engine = PaperEngine::new(
            PaperConfig::new(10_000_000, 10).unwrap(),
            UnixMs::from_millis(1_000),
        )
        .unwrap();
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        let flat_touch_bar = Kline::new(
            UnixMs::from_millis(2_000),
            50_000.0,
            50_500.0,
            50_000.0,
            50_000.0,
            exchange::Volume::TotalOnly(Qty::from_f64(999_999.0)),
            ticker.min_ticksize,
        );
        let ev = engine
            .on_bar(instrument, flat_touch_bar, UnixMs::from_millis(2_000))
            .unwrap();
        assert!(ev.is_empty());
        assert_eq!(engine.working_orders().unwrap().len(), 1);
    }

    #[test]
    fn m5_4_replay_partial_fill_cancel_remainder_duplicate_fill_and_restart_reconciles_once() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(60_000),
                50_100.0,
                50_200.0,
                49_800.0,
                50_050.0,
                exchange::Volume::TotalOnly(Qty::from_f64(1.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .unwrap();
        let seg = rec.finish_segment();
        let stream = ReplayStream::from_segments(vec![seg]).expect("replay stream");
        let mut player = ReplayPlayer::new(
            stream.clone(),
            ReplayPlayerConfig {
                instrument,
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: crate::replay::ReplayStepMode::Event,
                initial_speed: crate::replay::ReplaySpeed::X1,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .expect("replay player");

        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(5, 15)
            .unwrap()
            .with_max_bar_participation_bps(Some(4_000))
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        // 1. Submit GTC Buy Limit 1.0 @ $50,000.00
        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                )
                .with_client_tag("m5-4-partial"),
                UnixMs::from_millis(1_500),
            )
            .unwrap();

        // 2. Replay bar -> 40% participation on 1.0 vol = 0.4 BTC partial fill @ $50,000.00
        // Notional = 2_000_000 cents, Maker fee 5 bps = 1_000 cents
        let fill_entries = engine.step_replay(&mut player).unwrap();
        assert_eq!(fill_entries.len(), 1);
        let partial_fill_entry = fill_entries[0].clone();
        let partial_ticket = engine.ticket(order_id).unwrap().unwrap();
        assert_eq!(partial_ticket.status, PaperTicketStatus::PartiallyFilled);
        assert_eq!(partial_ticket.filled_qty, Qty::from_f64(0.4));
        assert_eq!(partial_ticket.remaining_qty, Qty::from_f64(0.6));
        assert_eq!(partial_ticket.fee_cents, 1_000);

        // 3. Cancel remainder (0.6 BTC)
        engine
            .cancel_order(order_id, UnixMs::from_millis(121_000), "cancel remainder")
            .unwrap();
        let cancelled_ticket = engine.ticket(order_id).unwrap().unwrap();
        assert_eq!(cancelled_ticket.status, PaperTicketStatus::Cancelled);
        assert_eq!(cancelled_ticket.filled_qty, Qty::from_f64(0.4));
        assert_eq!(cancelled_ticket.remaining_qty, Qty::ZERO);
        assert!(engine.working_orders().unwrap().is_empty());

        // 4. Deliver the same fill twice (before restart) -> suppressed!
        let dup_delivery = PaperFillDelivery::from_ledger_entry(&partial_fill_entry).unwrap();
        assert!(matches!(
            engine.deliver_fill(dup_delivery.clone()).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert!(matches!(
            engine.deliver_fill(dup_delivery.clone()).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert!(matches!(
            engine.replay_fill_entry(&partial_fill_entry).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert_eq!(engine.suppressed_duplicate_fills(), 3);

        // 5. Persist versioned journal + client-side order state to disk and restart app
        let temp_dir = std::env::temp_dir().join(format!(
            "flowsurface_m5_4_restart_{}_{}",
            std::process::id(),
            partial_fill_entry.timestamp.as_u64()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let journal_path = temp_dir.join("paper_journal.json");
        engine.save_journal_to_path(&journal_path).unwrap();

        let before_ledger = engine.ledger().clone();
        let before_snapshot = engine.snapshot().unwrap();

        let mut restarted = PaperEngine::load_journal_from_path(&journal_path).unwrap();
        assert_eq!(restarted.ledger(), &before_ledger);
        assert_eq!(restarted.snapshot().unwrap(), before_snapshot);
        assert_eq!(restarted.clock(), UnixMs::from_millis(121_000));
        assert_eq!(restarted.suppressed_duplicate_fills(), 3);
        let restored_state = restarted.client_order_state();
        let restored_order = restored_state.orders.get(&order_id).unwrap();
        assert_eq!(restored_order.status, PaperTicketStatus::Cancelled);
        assert_eq!(restored_order.filled_qty, Qty::from_f64(0.4));
        assert_eq!(restored_order.remaining_qty, Qty::ZERO);

        // 6. Deliver the same fill again AFTER restart -> still suppressed!
        assert!(matches!(
            restarted.deliver_fill(dup_delivery).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert!(matches!(
            restarted.replay_fill_entry(&partial_fill_entry).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert_eq!(restarted.suppressed_duplicate_fills(), 5);

        // 7. Rewound replay after restart must fail ClockRegression without rewinding journal
        let mut rewound_player = ReplayPlayer::new(
            stream,
            ReplayPlayerConfig {
                instrument,
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: crate::replay::ReplayStepMode::Event,
                initial_speed: crate::replay::ReplaySpeed::X1,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .unwrap();
        rewound_player.step().unwrap();
        let rewound_snap = rewound_player.snapshot();
        assert!(matches!(
            restarted.sync_from_replay_snapshot(&rewound_snap),
            Err(PaperError::ClockRegression { .. })
        ));
        assert_eq!(restarted.ledger(), &before_ledger);

        // 8. Later crossing bar must NOT fill cancelled remainder
        let later_bar = Kline::new(
            UnixMs::from_millis(180_000),
            50_000.0,
            50_100.0,
            49_500.0,
            49_900.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            ticker.min_ticksize,
        );
        let later_ev = restarted
            .on_bar(instrument, later_bar, UnixMs::from_millis(180_000))
            .unwrap();
        assert!(later_ev.is_empty());

        // 9. Exact-once reconciliation of positions and fees after restart
        let positions = restarted.positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].side, PaperPositionSide::Long);
        assert_eq!(positions[0].abs_qty, Qty::from_f64(0.4));
        assert_eq!(positions[0].fill_count, 1);
        assert_eq!(positions[0].fees_paid_cents, 1_000);
        let fees = restarted.fee_entries().unwrap();
        assert_eq!(fees.len(), 1);
        assert_eq!(fees[0].fee_cents, 1_000);
        let summary = restarted.summary().unwrap();
        assert_eq!(summary.fill_count, 1);
        assert_eq!(summary.total_fees_cents, 1_000);
        let report = restarted.reconcile().unwrap();
        assert_eq!(report.max_cent_discrepancy, 0);
        assert_eq!(report.total_fees_cents, 1_000);

        // 10. Subsequent order after restart continues monotonic order_id/fill_id sequence
        let next_id = restarted
            .submit_order(
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(0.4)),
                UnixMs::from_millis(181_000),
            )
            .unwrap();
        assert_eq!(next_id, order_id + 1);
        assert_eq!(
            restarted.position(instrument).unwrap().unwrap().side,
            PaperPositionSide::Flat
        );
        restarted.reconcile().unwrap();

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn m5_4_explicit_deliver_fill_partial_cancel_duplicate_twice_and_restart() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(5, 15)
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();

        let partial_fill = PaperFillDelivery {
            order_id,
            external_fill_id: "exec-partial-1".to_owned(),
            instrument,
            side: PaperOrderSide::Buy,
            liquidity: PaperLiquidityRole::Maker,
            fill_qty: Qty::from_f64(0.4),
            fill_price: Price::from_f64(50_000.0),
            timestamp: UnixMs::from_millis(2_000),
            source_fill_id: None,
        };
        assert!(matches!(
            engine.deliver_fill(partial_fill.clone()).unwrap(),
            PaperFillDeliveryOutcome::Applied { .. }
        ));

        engine
            .cancel_order(order_id, UnixMs::from_millis(2_500), "cancel remainder")
            .unwrap();

        // Deliver the exact same fill twice before restart
        assert!(matches!(
            engine.deliver_fill(partial_fill.clone()).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert!(matches!(
            engine.deliver_fill(partial_fill.clone()).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));

        let journal_json = engine.to_journal_json().unwrap();
        let mut restarted = PaperEngine::from_journal_json(&journal_json).unwrap();

        // Deliver the exact same fill again after restart -> suppressed!
        assert!(matches!(
            restarted.deliver_fill(partial_fill.clone()).unwrap(),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));

        // Conflicting fill under same external_fill_id must fail without mutating state
        let mut conflicting = partial_fill;
        conflicting.fill_qty = Qty::from_f64(0.6);
        assert!(matches!(
            restarted.deliver_fill(conflicting),
            Err(PaperError::LedgerIntegrity(_))
        ));

        // New fill id against already-cancelled order must fail OrderNotWorking
        let extra_fill = PaperFillDelivery {
            order_id,
            external_fill_id: "exec-extra-2".to_owned(),
            instrument,
            side: PaperOrderSide::Buy,
            liquidity: PaperLiquidityRole::Maker,
            fill_qty: Qty::from_f64(0.6),
            fill_price: Price::from_f64(50_000.0),
            timestamp: UnixMs::from_millis(3_000),
            source_fill_id: None,
        };
        assert!(matches!(
            restarted.deliver_fill(extra_fill),
            Err(PaperError::OrderNotWorking(_))
        ));

        let positions = restarted.positions().unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].abs_qty, Qty::from_f64(0.4));
        assert_eq!(positions[0].fill_count, 1);
        assert_eq!(positions[0].fees_paid_cents, 1_000);
        assert_eq!(restarted.fee_entries().unwrap().len(), 1);
        assert_eq!(restarted.suppressed_duplicate_fills(), 3);
        restarted.reconcile().unwrap();
    }

    #[test]
    fn m5_4_duplicate_replay_snapshot_and_idempotent_client_order_survive_restart() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let units = ticker.tick_lot_units();

        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(60_000),
                50_100.0,
                50_200.0,
                49_800.0,
                50_050.0,
                exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .unwrap();
        let seg = rec.finish_segment();
        let stream = ReplayStream::from_segments(vec![seg]).expect("replay stream");
        let mut player = ReplayPlayer::new(
            stream,
            ReplayPlayerConfig {
                instrument,
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: crate::replay::ReplayStepMode::Event,
                initial_speed: crate::replay::ReplaySpeed::X1,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .unwrap();
        player.step().unwrap();
        let snap = player.snapshot();

        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(5, 15)
            .unwrap()
            .with_max_fill_qty_per_quote(Some(Qty::from_f64(0.4)))
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        let sub1 = engine
            .submit_order_idempotent(
                "client-key-alpha",
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        assert_eq!(sub1.status, PaperIdempotentOrderStatus::Submitted);

        // Retrying same client_order_key returns existing order without creating a second order
        let sub_retry = engine
            .submit_order_idempotent(
                "client-key-alpha",
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .unwrap();
        assert_eq!(
            sub_retry.status,
            PaperIdempotentOrderStatus::DuplicateSuppressed
        );
        assert_eq!(sub_retry.order_id, sub1.order_id);
        assert_eq!(engine.tickets().unwrap().len(), 1);

        // A replay in feed quantities limits the fill by the converted bar volume.
        let mut converted = engine.clone();
        let quarter = Qty::from_f64(0.25);
        let events = converted
            .sync_from_replay_snapshot_with(&snap, |_, _| quarter)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(converted.tickets().unwrap()[0].filled_qty, quarter);

        // Sync snapshot once -> partial fill 0.4; sync exact same snapshot again -> suppressed!
        let ev1 = engine.sync_from_replay_snapshot(&snap).unwrap();
        assert_eq!(ev1.len(), 1);
        let ev_dup = engine.sync_from_replay_snapshot(&snap).unwrap();
        assert!(ev_dup.is_empty());
        assert_eq!(engine.suppressed_duplicate_replays(), 1);

        // Restart and retry both client order key and duplicate replay snapshot
        let journal_json = engine.to_journal_json().unwrap();
        let mut restarted = PaperEngine::from_journal_json(&journal_json).unwrap();

        let sub_after_restart = restarted
            .submit_order_idempotent(
                "client-key-alpha",
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(121_000),
            )
            .unwrap();
        assert_eq!(
            sub_after_restart.status,
            PaperIdempotentOrderStatus::DuplicateSuppressed
        );
        assert_eq!(sub_after_restart.order_id, sub1.order_id);

        let ev_after_restart = restarted.sync_from_replay_snapshot(&snap).unwrap();
        assert!(ev_after_restart.is_empty());
        assert_eq!(restarted.suppressed_duplicate_replays(), 2);

        let pos = restarted.position(instrument).unwrap().unwrap();
        assert_eq!(pos.abs_qty, Qty::from_f64(0.4));
        assert_eq!(pos.fill_count, 1);
        assert_eq!(pos.fees_paid_cents, 1_000);
        restarted.reconcile().unwrap();
    }

    #[test]
    fn m5_4_negative_double_counted_fills_fees_second_position_and_rewound_state_fail() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let cfg = PaperConfig::new(10_000_000, 10)
            .unwrap()
            .with_fees(5, 15)
            .unwrap();
        let mut engine = PaperEngine::new(cfg, UnixMs::from_millis(1_000)).unwrap();

        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .unwrap();
        engine
            .deliver_fill(PaperFillDelivery {
                order_id,
                external_fill_id: "exec-1".to_owned(),
                instrument,
                side: PaperOrderSide::Buy,
                liquidity: PaperLiquidityRole::Maker,
                fill_qty: Qty::from_f64(0.4),
                fill_price: Price::from_f64(50_000.0),
                timestamp: UnixMs::from_millis(2_000),
                source_fill_id: None,
            })
            .unwrap();
        engine
            .cancel_order(order_id, UnixMs::from_millis(2_500), "cancel remainder")
            .unwrap();

        let snapshot = engine.snapshot().unwrap();

        // Negative 1: duplicate fill creating a second position must fail reconciliation
        let mut two_positions = snapshot.clone();
        two_positions
            .positions
            .push(two_positions.positions[0].clone());
        assert!(matches!(
            two_positions.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Negative 2: double-counted fee entry or summary fee must fail reconciliation
        let mut double_fee_entry = snapshot.clone();
        double_fee_entry
            .fee_entries
            .push(double_fee_entry.fee_entries[0].clone());
        assert!(matches!(
            double_fee_entry.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));
        let mut double_summary_fee = snapshot;
        double_summary_fee.summary.total_fees_cents *= 2;
        assert!(matches!(
            double_summary_fee.reconcile_with_ledger(engine.ledger(), engine.market_marks()),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        // Negative 3: persisted journal with rewound client-side order state must fail restart
        let valid_journal = engine.persisted_journal().unwrap();

        let mut bad_version = valid_journal.clone();
        bad_version.schema_version = PAPER_JOURNAL_SCHEMA_VERSION + 1;
        let bad_version_json = serde_json::to_string(&bad_version).unwrap();
        assert!(matches!(
            PaperEngine::from_journal_json(&bad_version_json),
            Err(PaperError::LedgerIntegrity(_))
        ));

        let mut rewound_clock = valid_journal.clone();
        rewound_clock.client_order_state.clock = UnixMs::from_millis(1_500);
        rewound_clock.journal_checksum = compute_paper_journal_checksum(&rewound_clock);
        let rewound_clock_json = serde_json::to_string(&rewound_clock).unwrap();
        assert!(matches!(
            PaperEngine::from_journal_json(&rewound_clock_json),
            Err(PaperError::ClockRegression { .. })
        ));

        let mut rewound_status = valid_journal.clone();
        rewound_status
            .client_order_state
            .orders
            .get_mut(&order_id)
            .unwrap()
            .status = PaperTicketStatus::Working;
        rewound_status.journal_checksum = compute_paper_journal_checksum(&rewound_status);
        let rewound_status_json = serde_json::to_string(&rewound_status).unwrap();
        assert!(matches!(
            PaperEngine::from_journal_json(&rewound_status_json),
            Err(PaperError::ReconciliationMismatch { .. })
        ));

        let mut missing_fill_dedup = valid_journal.clone();
        missing_fill_dedup
            .client_order_state
            .applied_fills_by_id
            .clear();
        missing_fill_dedup.journal_checksum = compute_paper_journal_checksum(&missing_fill_dedup);
        let missing_fill_json = serde_json::to_string(&missing_fill_dedup).unwrap();
        assert!(matches!(
            PaperEngine::from_journal_json(&missing_fill_json),
            Err(PaperError::LedgerIntegrity(_))
        ));

        // Negative 4: duplicate fill injected into ledger even with recomputed checksums fails
        let mut dup_ledger_journal = valid_journal;
        let fill_entry = dup_ledger_journal
            .ledger
            .entries
            .iter()
            .find(|e| matches!(e.kind, PaperLedgerEventKind::OrderFilled { .. }))
            .unwrap()
            .clone();
        let mut forged_kind = fill_entry.kind;
        if let PaperLedgerEventKind::OrderFilled {
            ref mut fill_id, ..
        } = forged_kind
        {
            *fill_id = 99;
        }
        dup_ledger_journal
            .ledger
            .push(UnixMs::from_millis(2_600), forged_kind);
        recompute_ledger_checksums(&mut dup_ledger_journal.ledger);
        dup_ledger_journal.journal_checksum = compute_paper_journal_checksum(&dup_ledger_journal);
        let dup_ledger_json = serde_json::to_string(&dup_ledger_journal).unwrap();
        assert!(PaperEngine::from_journal_json(&dup_ledger_json).is_err());
    }
}

#[cfg(test)]
mod idempotent_owner_tests {
    use super::*;
    use crate::replay::{
        HistoryKind, NormalizedEvent, ReplayPlayerConfig, ReplayRecorder, ReplayRecorderConfig,
        ReplayStream,
    };
    use crate::scanner::OrderBlockConfig;
    use exchange::{Ticker, TickerInfo, Timeframe, UpdateCoverage, UpdateMeta, adapter::Exchange};

    const PREFIX: &str = "sig1|EmaTrend|";

    fn test_ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn instrument() -> InstrumentId {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
        .instrument_id()
    }

    fn engine_with(config: PaperConfig) -> PaperEngine {
        PaperEngine::new(config, UnixMs::from_millis(1_000)).expect("engine")
    }

    fn engine() -> PaperEngine {
        engine_with(PaperConfig::new(10_000_000, 0).expect("config"))
    }

    fn quote(engine: &mut PaperEngine, price: f64, at_ms: u64) {
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument(),
                UnixMs::from_millis(at_ms),
                Price::from_f64(price),
            ))
            .expect("quote");
    }

    fn buy(qty: f64) -> PaperOrderRequest {
        PaperOrderRequest::market(instrument(), PaperOrderSide::Buy, Qty::from_f64(qty))
    }

    fn sell(qty: f64) -> PaperOrderRequest {
        PaperOrderRequest::market(instrument(), PaperOrderSide::Sell, Qty::from_f64(qty))
    }

    fn restart(engine: &PaperEngine, name: &str) -> PaperEngine {
        let dir = std::env::temp_dir().join(format!(
            "flowsurface_idempotent_owner_{name}_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("journal.json");
        engine.save_journal_to_path(&path).expect("save");
        let loaded = PaperEngine::load_journal_from_path(&path).expect("load");
        let _ = std::fs::remove_dir_all(&dir);
        loaded
    }

    #[test]
    fn client_order_id_reports_the_recorded_key() {
        let mut engine = engine();
        assert_eq!(engine.client_order_id("sig1|EmaTrend|a"), None);
        quote(&mut engine, 100.0, 1_100);
        let submitted = engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.1), UnixMs::from_millis(1_200))
            .expect("submit");
        assert_eq!(
            engine.client_order_id("sig1|EmaTrend|a"),
            Some(submitted.order_id)
        );
    }

    #[test]
    fn duplicate_bracket_is_suppressed_and_conflicting_bracket_is_refused() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        let first = engine
            .submit_bracket_idempotent(
                "k1",
                buy(0.1),
                Some(Price::from_f64(90.0)),
                None,
                UnixMs::from_millis(1_200),
            )
            .expect("first");
        assert_eq!(first.status, PaperIdempotentOrderStatus::Submitted);
        let orders_before = engine.ledger().entries.len();

        let again = engine
            .submit_bracket_idempotent(
                "k1",
                buy(0.1),
                Some(Price::from_f64(90.0)),
                None,
                UnixMs::from_millis(1_300),
            )
            .expect("retry");
        assert_eq!(again.order_id, first.order_id);
        assert_eq!(
            again.status,
            PaperIdempotentOrderStatus::DuplicateSuppressed
        );
        assert_eq!(engine.ledger().entries.len(), orders_before);

        let moved_stop = engine.submit_bracket_idempotent(
            "k1",
            buy(0.1),
            Some(Price::from_f64(80.0)),
            None,
            UnixMs::from_millis(1_400),
        );
        assert!(matches!(moved_stop, Err(PaperError::LedgerIntegrity(_))));
        let no_stop = engine.submit_bracket_idempotent(
            "k1",
            buy(0.1),
            None,
            Some(Price::from_f64(120.0)),
            UnixMs::from_millis(1_400),
        );
        assert!(matches!(no_stop, Err(PaperError::LedgerIntegrity(_))));
    }

    #[test]
    fn bracket_with_invalid_prices_records_no_key() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        let wrong_side = engine.submit_bracket_idempotent(
            "k-bad",
            buy(0.1),
            Some(Price::from_f64(110.0)),
            None,
            UnixMs::from_millis(1_200),
        );
        assert!(matches!(wrong_side, Err(PaperError::InvalidOrder(_))));
        assert_eq!(engine.client_order_id("k-bad"), None);
    }

    #[test]
    fn rejected_order_keeps_its_key_and_is_never_resubmitted() {
        let config = PaperConfig::new(1_000, 0)
            .expect("config")
            .with_enforce_cash_balance(true);
        let mut engine = engine_with(config);
        quote(&mut engine, 100.0, 1_100);
        let rejected = engine
            .submit_order_idempotent("k-rej", buy(1.0), UnixMs::from_millis(1_200))
            .expect("rejected orders are recorded, not returned as errors");
        assert_eq!(
            engine.client_order_state().orders[&rejected.order_id].status,
            PaperTicketStatus::Rejected
        );
        let orders_before = engine.ledger().entries.len();

        let retry = engine
            .submit_order_idempotent("k-rej", buy(1.0), UnixMs::from_millis(1_300))
            .expect("retry");
        assert_eq!(retry.order_id, rejected.order_id);
        assert_eq!(
            retry.status,
            PaperIdempotentOrderStatus::DuplicateSuppressed
        );
        assert_eq!(engine.ledger().entries.len(), orders_before);
    }

    #[test]
    fn close_position_idempotent_is_not_stopped_by_the_order_cap() {
        let config = PaperConfig::new(10_000_000, 0)
            .expect("config")
            .with_max_order_notional_cents(Some(10_000))
            .expect("cap");
        let mut engine = engine_with(config);
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order(buy(1.0), UnixMs::from_millis(1_200))
            .expect("open at the cap");
        quote(&mut engine, 102.0, 1_300);
        // The close is worth 10,200 cents, above the cap, and must still go through.
        engine
            .close_position_idempotent("close-cap", instrument(), UnixMs::from_millis(1_400), None)
            .expect("exit");
        assert!(
            engine
                .positions()
                .expect("positions")
                .iter()
                .all(|p| p.side == PaperPositionSide::Flat)
        );
    }

    #[test]
    fn close_position_idempotent_is_not_stopped_by_the_kill_switch() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order(buy(1.0), UnixMs::from_millis(1_200))
            .expect("open");
        engine.engage_kill_switch(UnixMs::from_millis(1_300));
        engine
            .close_position_idempotent("close-kill", instrument(), UnixMs::from_millis(1_400), None)
            .expect("exit while the kill switch is on");
        assert!(
            engine
                .positions()
                .expect("positions")
                .iter()
                .all(|p| p.side == PaperPositionSide::Flat)
        );
    }

    #[test]
    fn rejected_close_keeps_no_key_so_the_same_key_can_close_again() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order(buy(1.0), UnixMs::from_millis(1_200))
            .expect("open");
        // Only 0.4 can trade now, so a fill-or-kill close of 1.0 is rejected.
        engine
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    instrument(),
                    UnixMs::from_millis(1_300),
                    Price::from_f64(99.9),
                    Price::from_f64(100.1),
                )
                .with_available_liquidity(Some(Qty::from_f64(0.4)), Some(Qty::from_f64(0.4))),
            )
            .expect("quote");
        let rejected = engine
            .submit_idempotent(
                "close-1",
                |_, _| true,
                |e| {
                    let request = e
                        .close_request(instrument(), None)?
                        .with_time_in_force(PaperTimeInForce::FillOrKill);
                    e.submit_order_internal(
                        request,
                        UnixMs::from_millis(1_400),
                        None,
                        None,
                        SubmitIntent::EXIT,
                    )
                },
                false,
            )
            .expect("a rejected order is recorded");
        assert_eq!(
            engine.client_order_state().orders[&rejected.order_id].status,
            PaperTicketStatus::Rejected
        );
        assert_eq!(engine.client_order_id("close-1"), None);

        let retry = engine
            .close_position_idempotent("close-1", instrument(), UnixMs::from_millis(1_500), None)
            .expect("the same key closes again");
        assert_eq!(retry.status, PaperIdempotentOrderStatus::Submitted);
        assert_ne!(retry.order_id, rejected.order_id);
        assert_eq!(engine.client_order_id("close-1"), Some(retry.order_id));
    }

    #[test]
    fn market_entry_price_is_the_ask_for_buys_and_the_bid_for_sells() {
        let mut engine = engine();
        assert_eq!(
            engine.market_entry_price(instrument(), PaperOrderSide::Buy),
            None
        );
        engine
            .on_market_quote(PaperMarketQuote::mid_or_mark(
                instrument(),
                UnixMs::from_millis(1_100),
                Price::from_f64(99.9),
                Price::from_f64(100.1),
            ))
            .expect("quote");
        assert_eq!(
            engine.market_entry_price(instrument(), PaperOrderSide::Buy),
            Some(Price::from_f64(100.1))
        );
        assert_eq!(
            engine.market_entry_price(instrument(), PaperOrderSide::Sell),
            Some(Price::from_f64(99.9))
        );
    }

    #[test]
    fn close_position_retry_after_close_returns_the_first_close() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order(buy(0.5), UnixMs::from_millis(1_200))
            .expect("open");
        quote(&mut engine, 101.0, 1_300);
        let close = engine
            .close_position_idempotent("close-1", instrument(), UnixMs::from_millis(1_400), None)
            .expect("close");
        assert_eq!(close.status, PaperIdempotentOrderStatus::Submitted);
        assert!(
            engine
                .positions()
                .expect("positions")
                .iter()
                .all(|p| p.side == PaperPositionSide::Flat)
        );

        let retry = engine
            .close_position_idempotent("close-1", instrument(), UnixMs::from_millis(1_500), None)
            .expect("retry after close");
        assert_eq!(retry.order_id, close.order_id);
        assert_eq!(
            retry.status,
            PaperIdempotentOrderStatus::DuplicateSuppressed
        );

        let new_key = engine.close_position_idempotent(
            "close-2",
            instrument(),
            UnixMs::from_millis(1_600),
            None,
        );
        assert!(matches!(new_key, Err(PaperError::NoOpenPosition(_))));
        assert_eq!(engine.client_order_id("close-2"), None);
    }

    #[test]
    fn idempotent_keys_survive_journal_restart() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        let first = engine
            .submit_order_idempotent("sig1|EmaTrend|r", buy(0.1), UnixMs::from_millis(1_200))
            .expect("first");
        let mut restarted = restart(&engine, "keys");
        let again = restarted
            .submit_order_idempotent("sig1|EmaTrend|r", buy(0.1), UnixMs::from_millis(1_300))
            .expect("retry after restart");
        assert_eq!(again.order_id, first.order_id);
        assert_eq!(
            again.status,
            PaperIdempotentOrderStatus::DuplicateSuppressed
        );
    }

    #[test]
    fn owner_is_flat_until_a_fill_opens_a_position() {
        let mut engine = engine();
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Flat
        );
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.1), UnixMs::from_millis(1_200))
            .expect("open");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Keyed {
                order_key: "sig1|EmaTrend|a".to_owned()
            }
        );
    }

    #[test]
    fn keyed_adds_and_keyed_reduces_stay_keyed() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.2), UnixMs::from_millis(1_200))
            .expect("open");
        engine
            .submit_order_idempotent("sig1|EmaTrend|b", buy(0.1), UnixMs::from_millis(1_300))
            .expect("add");
        engine
            .submit_order_idempotent("sig1|EmaTrend|c", sell(0.1), UnixMs::from_millis(1_400))
            .expect("reduce");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Keyed {
                order_key: "sig1|EmaTrend|a".to_owned()
            }
        );
    }

    #[test]
    fn unkeyed_fill_turns_keyed_position_mixed() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.2), UnixMs::from_millis(1_200))
            .expect("open");
        engine
            .submit_order(sell(0.05), UnixMs::from_millis(1_300))
            .expect("manual");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Mixed {
                order_key: "sig1|EmaTrend|a".to_owned()
            }
        );
    }

    #[test]
    fn unkeyed_opening_is_other_even_after_keyed_adds() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order(buy(0.2), UnixMs::from_millis(1_200))
            .expect("manual open");
        engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.1), UnixMs::from_millis(1_300))
            .expect("keyed add");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Other
        );
    }

    #[test]
    fn foreign_key_opening_is_mixed() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent("sig1|OtherStrategy|a", buy(0.1), UnixMs::from_millis(1_200))
            .expect("open");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Mixed {
                order_key: "sig1|OtherStrategy|a".to_owned()
            }
        );
    }

    #[test]
    fn strategy_prefix_must_end_at_a_separator() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent(
                "sig1|EmaTrendFollowing|a",
                buy(0.1),
                UnixMs::from_millis(1_200),
            )
            .expect("open");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with("sig1|EmaTrend|")),
            PositionOwner::Mixed {
                order_key: "sig1|EmaTrendFollowing|a".to_owned()
            }
        );
    }

    #[test]
    fn flip_is_a_new_opening_and_flat_resets_ownership() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.1), UnixMs::from_millis(1_200))
            .expect("open long");
        // Manual sell of 0.3 flips to a short opened without a key.
        engine
            .submit_order(sell(0.3), UnixMs::from_millis(1_300))
            .expect("flip");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Other
        );

        engine
            .close_position_idempotent("close-x", instrument(), UnixMs::from_millis(1_400), None)
            .expect("close");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Flat
        );

        engine
            .submit_order_idempotent("sig1|EmaTrend|b", sell(0.1), UnixMs::from_millis(1_500))
            .expect("keyed short");
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Keyed {
                order_key: "sig1|EmaTrend|b".to_owned()
            }
        );
    }

    #[test]
    fn keyed_bracket_children_count_as_the_strategy() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_bracket_idempotent(
                "sig1|EmaTrend|a",
                buy(0.2),
                Some(Price::from_f64(90.0)),
                None,
                UnixMs::from_millis(1_200),
            )
            .expect("bracket entry");
        engine
            .submit_order_idempotent("sig1|EmaTrend|b", buy(0.1), UnixMs::from_millis(1_300))
            .expect("keyed add");
        // The stop of the first lot fills and leaves the second lot open.
        quote(&mut engine, 89.0, 1_400);
        assert_eq!(
            engine
                .position(instrument())
                .expect("position")
                .map(|p| p.abs_qty),
            Some(Qty::from_f64(0.1))
        );
        assert_eq!(
            engine.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Keyed {
                order_key: "sig1|EmaTrend|a".to_owned()
            }
        );
    }

    #[test]
    fn owner_survives_journal_restart() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_100);
        engine
            .submit_order_idempotent("sig1|EmaTrend|a", buy(0.2), UnixMs::from_millis(1_200))
            .expect("open");
        engine
            .submit_order(sell(0.05), UnixMs::from_millis(1_300))
            .expect("manual");
        let restarted = restart(&engine, "owner");
        assert_eq!(
            restarted.position_key_owner(instrument(), |key| key.starts_with(PREFIX)),
            PositionOwner::Mixed {
                order_key: "sig1|EmaTrend|a".to_owned()
            }
        );
    }

    #[test]
    fn trade_prints_queue_and_partial_fill_arithmetic() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_000);
        let limit_price = Price::from_f64(99.0);
        let order_qty = Qty::from_units(3);
        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(instrument(), PaperOrderSide::Buy, order_qty, limit_price),
                UnixMs::from_millis(1_100),
            )
            .expect("limit order");
        engine.queues.insert(
            order_id,
            QueueSpot {
                ahead_units: 5,
                book_time: UnixMs::from_millis(1_100),
            },
        );

        let mk_trade = |units: i64, ms: u64| {
            Trade::native(
                UnixMs::from_millis(ms),
                true,
                limit_price,
                Qty::from_units(units),
            )
        };

        // Print 4: ahead goes 5 -> 1, cumulative fill = 0
        engine
            .on_trade_prints(
                instrument(),
                &[mk_trade(4, 1_200)],
                UnixMs::from_millis(1_200),
            )
            .expect("print 4");
        assert_eq!(
            engine
                .position(instrument())
                .expect("pos")
                .map_or(0, |p| p.abs_qty.units),
            0
        );

        // Print 3 (cumulative 7): 1 ahead + 2 fill, cumulative fill = 2
        engine
            .on_trade_prints(
                instrument(),
                &[mk_trade(3, 1_300)],
                UnixMs::from_millis(1_300),
            )
            .expect("print 3");
        assert_eq!(
            engine
                .position(instrument())
                .expect("pos")
                .map_or(0, |p| p.abs_qty.units),
            2
        );

        // Print 2 (cumulative 9): remaining 1 fills, cumulative fill = 3
        engine
            .on_trade_prints(
                instrument(),
                &[mk_trade(2, 1_400)],
                UnixMs::from_millis(1_400),
            )
            .expect("print 2");
        assert_eq!(
            engine
                .position(instrument())
                .expect("pos")
                .map_or(0, |p| p.abs_qty.units),
            3
        );
    }

    #[test]
    fn trade_through_caps_fill_by_printed_quantity() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_000);
        let limit_price = Price::from_f64(99.0);
        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_units(3),
                    limit_price,
                ),
                UnixMs::from_millis(1_100),
            )
            .expect("limit order");
        engine.queues.insert(
            order_id,
            QueueSpot {
                ahead_units: 5,
                book_time: UnixMs::from_millis(1_100),
            },
        );

        // Trade-through print at 98.0 with qty = 1 should fill 1, NOT 3.
        let trade_through = Trade::native(
            UnixMs::from_millis(1_200),
            true,
            Price::from_f64(98.0),
            Qty::from_units(1),
        );
        engine
            .on_trade_prints(instrument(), &[trade_through], UnixMs::from_millis(1_200))
            .expect("trade-through");
        assert_eq!(
            engine
                .position(instrument())
                .expect("pos")
                .map_or(0, |p| p.abs_qty.units),
            1
        );
        // Residual 2 units remain resting.
        assert_eq!(engine.cache.working_orders.len(), 1);
        assert_eq!(engine.cache.working_orders[0].remaining_qty.units, 2);
    }

    fn book(engine: &mut PaperEngine, at_ms: u64, bid: f64, ask: f64) -> Vec<PaperLedgerEntry> {
        engine
            .on_market_quote(PaperMarketQuote::mid_or_mark(
                instrument(),
                UnixMs::from_millis(at_ms),
                Price::from_f64(bid),
                Price::from_f64(ask),
            ))
            .expect("book quote")
    }

    /// (price, liquidity, units) of each fill in `entries`.
    fn fills_of(entries: &[PaperLedgerEntry]) -> Vec<(Price, PaperLiquidityRole, i64)> {
        entries
            .iter()
            .filter_map(|e| match &e.kind {
                PaperLedgerEventKind::OrderFilled {
                    fill_price,
                    liquidity,
                    fill_qty,
                    ..
                } => Some((*fill_price, *liquidity, fill_qty.units)),
                _ => None,
            })
            .collect()
    }

    fn costed_engine() -> PaperEngine {
        engine_with(costed_engine_config())
    }

    #[test]
    fn freeze_marketable_limit_fills_taker() {
        let mut engine = costed_engine();
        engine.set_feed_coverage(instrument(), UpdateCoverage::Gapped);
        book(&mut engine, 1_100, 99.5, 100.0);
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(101.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .expect("submit");
        assert_eq!(engine.working_orders().expect("working").len(), 1);

        engine.set_feed_coverage(instrument(), UpdateCoverage::Complete);
        let entries = book(&mut engine, 1_300, 99.5, 100.0);
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(100.05),
                PaperLiquidityRole::Taker,
                Qty::from_f64(1.0).units
            )]
        );
        assert!(engine.arrival_untested.is_empty());
    }

    #[test]
    fn passive_limit_fills_maker_later() {
        let mut engine = costed_engine();
        engine.set_feed_coverage(instrument(), UpdateCoverage::Gapped);
        book(&mut engine, 1_100, 99.5, 100.0);
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(99.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .expect("submit");
        engine.set_feed_coverage(instrument(), UpdateCoverage::Complete);
        assert!(fills_of(&book(&mut engine, 1_300, 99.5, 100.0)).is_empty());
        assert_eq!(engine.working_orders().expect("working").len(), 1);

        let entries = book(&mut engine, 1_400, 98.4, 98.9);
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(99.0),
                PaperLiquidityRole::Maker,
                Qty::from_f64(1.0).units
            )]
        );
    }

    #[test]
    fn latency_marketable_limit_taker() {
        let cfg = costed_engine_config().with_latency_ms(200);
        let mut engine = engine_with(cfg);
        book(&mut engine, 1_000, 99.5, 100.0);
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(101.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .expect("submit");
        assert_eq!(engine.working_orders().expect("working").len(), 1);
        let entries = book(&mut engine, 1_200, 99.5, 100.0);
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(100.05),
                PaperLiquidityRole::Taker,
                Qty::from_f64(1.0).units
            )]
        );
    }

    #[test]
    fn no_quote_then_quote_taker() {
        let mut engine = costed_engine();
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(101.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .expect("submit");
        assert_eq!(engine.working_orders().expect("working").len(), 1);
        let entries = book(&mut engine, 1_200, 99.5, 100.0);
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(100.05),
                PaperLiquidityRole::Taker,
                Qty::from_f64(1.0).units
            )]
        );
    }

    #[test]
    fn post_only_crossing_rejected() {
        let mut engine = costed_engine();
        engine.set_feed_coverage(instrument(), UpdateCoverage::Gapped);
        book(&mut engine, 1_100, 99.5, 100.0);
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(101.0),
                )
                .with_post_only(true),
                UnixMs::from_millis(1_200),
            )
            .expect("submit");
        engine.set_feed_coverage(instrument(), UpdateCoverage::Complete);
        let entries = book(&mut engine, 1_300, 99.5, 100.0);
        assert!(entries.iter().any(|e| matches!(
            &e.kind,
            PaperLedgerEventKind::OrderRejected { reason, .. }
                if reason == "post-only order would take liquidity"
        )));
        assert!(engine.working_orders().expect("working").is_empty());
        assert!(engine.arrival_untested.is_empty());
    }

    #[test]
    fn cancel_clears_untested_flag() {
        let mut engine = costed_engine();
        engine.set_feed_coverage(instrument(), UpdateCoverage::Gapped);
        book(&mut engine, 1_100, 99.5, 100.0);
        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(101.0),
                ),
                UnixMs::from_millis(1_200),
            )
            .expect("submit");
        assert!(engine.arrival_untested.contains(&order_id));
        engine
            .cancel_order(order_id, UnixMs::from_millis(1_300), "test cancel")
            .expect("cancel");
        assert!(engine.arrival_untested.is_empty());
    }

    #[test]
    fn partial_cap_keeps_remainder_working() {
        let mut engine = costed_engine();
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(101.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .expect("submit");
        let entries = engine
            .on_market_quote(
                PaperMarketQuote::mid_or_mark(
                    instrument(),
                    UnixMs::from_millis(1_200),
                    Price::from_f64(99.5),
                    Price::from_f64(100.0),
                )
                .with_available_liquidity(None, Some(Qty::from_f64(0.4))),
            )
            .expect("quote");
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(100.05),
                PaperLiquidityRole::Taker,
                Qty::from_f64(0.4).units
            )]
        );
        let working = engine.working_orders().expect("working");
        assert_eq!(working.len(), 1);
        assert_eq!(working[0].remaining_qty.units, Qty::from_f64(0.6).units);
        assert!(engine.arrival_untested.is_empty());
    }

    #[test]
    fn feed_gapped_then_complete_drops_queue_spot() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_000);
        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_units(3),
                    Price::from_f64(99.0),
                ),
                UnixMs::from_millis(1_100),
            )
            .expect("limit order");
        engine.queues.insert(
            order_id,
            QueueSpot {
                ahead_units: 5,
                book_time: UnixMs::from_millis(1_100),
            },
        );
        engine.set_feed_gapped(instrument(), true, UnixMs::from_millis(1_150));
        assert!(engine.queues.contains_key(&order_id));
        engine.set_feed_gapped(instrument(), false, UnixMs::from_millis(1_200));
        assert!(!engine.queues.contains_key(&order_id));
        assert_eq!(
            engine
                .feed_resumes
                .get(&instrument())
                .map(|r| r.first_quote),
            Some(true)
        );
    }

    #[test]
    fn untested_order_is_not_filled_by_trade_print() {
        let cfg = PaperConfig::new(10_000_000, 0)
            .expect("config")
            .with_latency_ms(200);
        let mut engine = engine_with(cfg);
        quote(&mut engine, 100.0, 1_000);
        let order_id = engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_units(3),
                    Price::from_f64(99.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .expect("limit order");
        assert!(engine.arrival_untested.contains(&order_id));
        engine.queues.insert(
            order_id,
            QueueSpot {
                ahead_units: 0,
                book_time: UnixMs::from_millis(1_000),
            },
        );
        let trade = Trade::native(
            UnixMs::from_millis(1_300),
            true,
            Price::from_f64(98.0),
            Qty::from_units(5),
        );
        let entries = engine
            .on_trade_prints(instrument(), &[trade], UnixMs::from_millis(1_300))
            .expect("trade print");
        assert!(entries.is_empty());
        assert_eq!(engine.working_orders().expect("working").len(), 1);
        assert!(engine.arrival_untested.contains(&order_id));
    }

    #[test]
    fn bar_started_before_resume_does_not_fill_from_its_low() {
        let mut engine = engine();
        quote(&mut engine, 100.0, 1_000);
        engine
            .submit_order(
                PaperOrderRequest::limit(
                    instrument(),
                    PaperOrderSide::Buy,
                    Qty::from_units(3),
                    Price::from_f64(95.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .expect("limit order");
        engine.set_feed_gapped(instrument(), true, UnixMs::from_millis(1_100));
        engine.set_feed_gapped(instrument(), false, UnixMs::from_millis(1_500));
        let bar = Kline::new(
            UnixMs::from_millis(1_200),
            100.0,
            100.0,
            94.0,
            99.0,
            exchange::Volume::TotalOnly(Qty::from_f64(10.0)),
            exchange::unit::MinTicksize::from(0.1),
        );
        let entries = engine
            .on_bar(instrument(), bar, UnixMs::from_millis(1_600))
            .expect("bar");
        assert!(fills_of(&entries).is_empty());
        assert_eq!(engine.working_orders().expect("working").len(), 1);
    }

    fn replay_meta(ticker: TickerInfo, ms: u64, seq: u64) -> UpdateMeta {
        UpdateMeta::new(
            1,
            ticker,
            UnixMs::from_millis(ms),
            UnixMs::from_millis(ms),
            Some(seq),
            None,
            UpdateCoverage::Complete,
        )
    }

    fn replay_depth(
        ticker: TickerInfo,
        ms: u64,
        seq: u64,
        bids: &[(f64, f64)],
        asks: &[(f64, f64)],
    ) -> NormalizedEvent {
        let level = |(p, q): &(f64, f64)| (Price::from_f64(*p), Qty::from_f64(*q));
        let depth = exchange::depth::Depth {
            bids: bids.iter().map(level).collect(),
            asks: asks.iter().map(level).collect(),
        };
        NormalizedEvent::depth_snapshot(
            ticker.instrument_id(),
            replay_meta(ticker, ms, seq),
            &depth,
            Some(UnixMs::from_millis(ms)),
        )
    }

    fn replay_trade(ticker: TickerInfo, ms: u64, seq: u64, price: f64) -> NormalizedEvent {
        NormalizedEvent::trade(
            ticker.instrument_id(),
            replay_meta(ticker, ms, seq),
            Trade::native(
                UnixMs::from_millis(ms),
                false,
                Price::from_f64(price),
                Qty::from_f64(1.0),
            ),
            Some(UnixMs::from_millis(ms)),
        )
    }

    fn replay_gap(ticker: TickerInfo, ms: u64) -> NormalizedEvent {
        let marker = crate::replay::GapMarker {
            segment_id: 1,
            instrument: ticker.instrument_id(),
            from_sequence: None,
            to_sequence: None,
            from_availability_time: Some(UnixMs::from_millis(ms)),
            to_availability_time: Some(UnixMs::from_millis(ms)),
            reason: crate::replay::GapReason::UpstreamCoverageGap,
        };
        NormalizedEvent::gap(
            marker,
            ticker.tick_lot_units(),
            UnixMs::from_millis(ms),
            UnixMs::from_millis(ms),
        )
    }

    fn replay_player_of(
        ticker: TickerInfo,
        history: HistoryKind,
        events: Vec<NormalizedEvent>,
    ) -> ReplayPlayer {
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            ticker.instrument_id(),
            history,
        ))
        .expect("recorder");
        for ev in events {
            rec.record(ev).expect("record");
        }
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");
        ReplayPlayer::new(
            stream,
            ReplayPlayerConfig {
                instrument: ticker.instrument_id(),
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: crate::replay::ReplayStepMode::Event,
                initial_speed: crate::replay::ReplaySpeed::X1,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .expect("replay player")
    }

    #[test]
    fn gap_then_depth_snapshot_then_fill() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut player = replay_player_of(
            ticker,
            HistoryKind::FullDepthAndTrades,
            vec![
                replay_depth(ticker, 1_000, 1, &[(99.0, 2.0)], &[(101.0, 2.0)]),
                replay_gap(ticker, 1_100),
                replay_depth(ticker, 2_000, 3, &[(99.0, 2.0)], &[(100.0, 1.0)]),
            ],
        );
        let mut paper = PaperEngine::new(
            PaperConfig::new(10_000_000, 0).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();

        paper.step_replay(&mut player).unwrap();
        paper.step_replay(&mut player).unwrap();
        assert_eq!(player.open_gap(), Some(UnixMs::from_millis(1_100)));
        assert_eq!(player.completeness(), ReplayCompleteness::Gapped);

        // Accepted while frozen: no match test at submit.
        paper
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(100.0),
                ),
                UnixMs::from_millis(1_500),
            )
            .unwrap();
        assert_eq!(paper.working_orders().unwrap().len(), 1);

        let entries = paper.step_replay(&mut player).unwrap();
        assert_eq!(player.open_gap(), None);
        // The label stays as the run's history: a gap still makes the run Gapped.
        assert_eq!(player.completeness(), ReplayCompleteness::Gapped);
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(100.0),
                PaperLiquidityRole::Taker,
                Qty::from_f64(1.0).units
            )]
        );
    }

    #[test]
    fn stop_jump_in_gap_fills_at_resumed_price() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut player = replay_player_of(
            ticker,
            HistoryKind::FullDepthAndTrades,
            vec![
                replay_depth(ticker, 1_000, 1, &[(100.0, 2.0)], &[(100.5, 2.0)]),
                replay_gap(ticker, 1_100),
                replay_depth(ticker, 2_000, 3, &[(97.0, 2.0)], &[(97.5, 2.0)]),
            ],
        );
        let mut paper = PaperEngine::new(
            PaperConfig::new(10_000_000, 0).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();
        paper.step_replay(&mut player).unwrap();
        paper
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(99.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        paper.step_replay(&mut player).unwrap();
        let entries = paper.step_replay(&mut player).unwrap();
        assert_eq!(
            fills_of(&entries),
            vec![(
                Price::from_f64(97.0),
                PaperLiquidityRole::Taker,
                Qty::from_f64(1.0).units
            )]
        );
    }

    #[test]
    fn trades_only_resumes_on_first_trade_after_gap() {
        let ticker = test_ticker();
        let instrument = ticker.instrument_id();
        let mut player = replay_player_of(
            ticker,
            HistoryKind::TradesAndBars,
            vec![
                replay_trade(ticker, 1_000, 1, 100.0),
                replay_gap(ticker, 1_100),
                replay_trade(ticker, 1_500, 3, 100.0),
                replay_trade(ticker, 1_600, 4, 97.0),
            ],
        );
        let mut paper = PaperEngine::new(
            PaperConfig::new(10_000_000, 0).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();
        paper.step_replay(&mut player).unwrap();
        paper
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(99.0),
                ),
                UnixMs::from_millis(1_000),
            )
            .unwrap();
        paper.step_replay(&mut player).unwrap();
        assert_eq!(player.open_gap(), Some(UnixMs::from_millis(1_100)));
        paper.step_replay(&mut player).unwrap();
        assert_eq!(player.open_gap(), None);
        let entries = paper.step_replay(&mut player).unwrap();
        assert_eq!(fills_of(&entries).len(), 1);
        assert!(paper.working_orders().unwrap().is_empty());
    }

    fn costed_engine_config() -> PaperConfig {
        PaperConfig::new(10_000_000, 0)
            .expect("config")
            .with_fees(5, 10)
            .expect("fees")
            .with_slippage_bps(5)
            .expect("slippage")
    }
}

#[cfg(test)]
mod replay_batch_tests {
    use super::*;
    use crate::replay::{
        GapMarker, GapReason, HistoryKind, NormalizedEvent, PlaybackState, ReplayPlayerConfig,
        ReplayRecorder, ReplayRecorderConfig, ReplaySpeed, ReplayStepMode, ReplayStream,
        ReplayTick,
    };
    use crate::scanner::OrderBlockConfig;
    use exchange::{
        Ticker, TickerInfo, Timeframe, Trade, UpdateCoverage, UpdateMeta, adapter::Exchange,
    };

    fn ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    /// Trades `(ms, price)` in time order, with gaps `(from_ms, to_ms)` recorded
    /// before the first trade at or after `from_ms`.
    fn stream(ticker: TickerInfo, trades: &[(u64, f64)], gaps: &[(u64, u64)]) -> ReplayStream {
        let instrument = ticker.instrument_id();
        let mut rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            1,
            instrument,
            HistoryKind::FullDepthAndTrades,
        ))
        .expect("recorder");
        let mut pending = gaps.to_vec();
        pending.sort();
        for &(ms, price) in trades {
            while let Some(&(from, to)) = pending.first()
                && from <= ms
            {
                pending.remove(0);
                let marker = GapMarker {
                    segment_id: 1,
                    instrument,
                    from_sequence: None,
                    to_sequence: None,
                    from_availability_time: Some(UnixMs::from_millis(from)),
                    to_availability_time: Some(UnixMs::from_millis(to)),
                    reason: GapReason::UpstreamCoverageGap,
                };
                rec.record(NormalizedEvent::gap(
                    marker,
                    ticker.tick_lot_units(),
                    UnixMs::from_millis(from),
                    UnixMs::from_millis(from),
                ))
                .expect("gap");
            }
            rec.record(NormalizedEvent::trade(
                instrument,
                UpdateMeta::new(
                    1,
                    ticker,
                    UnixMs::from_millis(ms),
                    UnixMs::from_millis(ms),
                    Some(ms),
                    None,
                    UpdateCoverage::Complete,
                ),
                Trade::native(
                    UnixMs::from_millis(ms),
                    false,
                    Price::from_f64(price),
                    Qty::from_f64(0.5),
                ),
                Some(UnixMs::from_millis(ms)),
            ))
            .expect("trade");
        }
        ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream")
    }

    fn player(ticker: TickerInfo, stream: ReplayStream, speed: ReplaySpeed) -> ReplayPlayer {
        let mut player = ReplayPlayer::new(
            stream,
            ReplayPlayerConfig {
                instrument: ticker.instrument_id(),
                ticker_info: ticker,
                default_timeframe: Timeframe::M1,
                price_step: PriceStep::from(ticker.min_ticksize),
                scanner_config: OrderBlockConfig::default(),
                step_mode: ReplayStepMode::Event,
                initial_speed: speed,
                size_unit: exchange::SizeUnit::default(),
            },
        )
        .expect("player");
        player.play();
        player
    }

    /// A practice account with a resting buy limit at 49,800 and a sell stop at 49,700.
    fn account_with_orders(ticker: TickerInfo) -> PaperEngine {
        let instrument = ticker.instrument_id();
        let mut paper = PaperEngine::new(
            PaperConfig::new(5_000_000, 10).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();
        paper
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(0.5),
                    Price::from_f64(49_800.0),
                ),
                UnixMs::from_millis(900),
            )
            .unwrap();
        paper
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.5),
                    Price::from_f64(49_700.0),
                ),
                UnixMs::from_millis(900),
            )
            .unwrap();
        paper
    }

    fn feed(paper: &mut PaperEngine, tick: ReplayTick<'_>, first_error: &mut Option<PaperError>) {
        if first_error.is_some() {
            return;
        }
        if let Err(err) = paper.on_replay_tick(tick, |qty, _| qty) {
            *first_error = Some(err);
        }
    }

    /// Plays like the dashboard: `wall_ms` per tick call, or single steps when
    /// `None`. Each batch feeds the account per event, then finishes once.
    fn play(
        ticker: TickerInfo,
        stream: ReplayStream,
        mut paper: PaperEngine,
        speed: ReplaySpeed,
        wall_ms: Option<u64>,
    ) -> (PaperEngine, ReplayPlayer) {
        let mut player = player(ticker, stream, speed);
        for _ in 0..100_000 {
            let mut first_error = None;
            let applied = match wall_ms {
                Some(ms) => player
                    .tick_with(ms, |tick| feed(&mut paper, tick, &mut first_error))
                    .expect("tick"),
                None => player
                    .step_with(|tick| feed(&mut paper, tick, &mut first_error))
                    .expect("step"),
            };
            if let Some(err) = first_error {
                panic!("paper error during replay: {err}");
            }
            if applied > 0 {
                paper
                    .finish_replay_tick(&player.snapshot())
                    .expect("finish");
            }
            let done = match wall_ms {
                Some(_) => player.state() != PlaybackState::Playing,
                None => applied == 0,
            };
            if done {
                break;
            }
        }
        (paper, player)
    }

    fn fill_count(paper: &PaperEngine) -> usize {
        paper
            .ledger()
            .entries
            .iter()
            .filter(|e| matches!(e.kind, PaperLedgerEventKind::OrderFilled { .. }))
            .count()
    }

    const TRADES: [(u64, f64); 6] = [
        (1_000, 50_000.0),
        (2_000, 49_600.0),
        (3_000, 50_500.0),
        (4_000, 49_000.0),
        (5_000, 50_200.0),
        (6_000, 50_100.0),
    ];

    #[test]
    fn ledger_checksum_equal_across_speeds_and_steps() {
        let t = ticker();
        let runs = [
            (ReplaySpeed::X1, Some(100)),
            (ReplaySpeed::X4, Some(100)),
            (ReplaySpeed::X16, Some(100)),
            (ReplaySpeed::X16, Some(7)),
            (ReplaySpeed::X1, None),
        ];
        let mut sums = Vec::new();
        for (speed, wall) in runs {
            let (paper, _) = play(
                t,
                stream(t, &TRADES, &[(3_500, 4_500)]),
                account_with_orders(t),
                speed,
                wall,
            );
            assert!(fill_count(&paper) >= 2, "limit and stop should both fill");
            sums.push(paper.ledger().ledger_checksum);
        }
        assert!(sums.iter().all(|s| *s == sums[0]), "checksums {sums:?}");
    }

    #[test]
    fn stop_hit_and_recovered_in_one_tick() {
        let t = ticker();
        let instrument = t.instrument_id();
        let mut paper = PaperEngine::new(
            PaperConfig::new(5_000_000, 10).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();
        paper
            .submit_order(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(0.5),
                    Price::from_f64(49_900.0),
                ),
                UnixMs::from_millis(900),
            )
            .unwrap();
        // One tick at 16x covers all three trades: the stop must see the dip.
        let trades = [(1_000, 50_500.0), (2_000, 49_800.0), (3_000, 50_200.0)];
        let (paper, _) = play(
            t,
            stream(t, &trades, &[]),
            paper,
            ReplaySpeed::X16,
            Some(10_000),
        );
        assert_eq!(fill_count(&paper), 1);
        let pos = paper.position(instrument).unwrap().expect("short position");
        assert_eq!(pos.side, PaperPositionSide::Short);
    }

    #[test]
    fn visitor_sees_every_event_in_order() {
        let t = ticker();
        let mut p = player(t, stream(t, &TRADES, &[]), ReplaySpeed::X16);
        let mut seen = Vec::new();
        let applied = p
            .tick_with(10_000, |tick| seen.push(tick.as_of))
            .expect("tick");
        assert_eq!(seen.len(), applied);
        assert_eq!(applied, TRADES.len());
        assert!(seen.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn fast_path_keeps_only_the_newest_quote_until_finish() {
        let t = ticker();
        let instrument = t.instrument_id();
        let mut paper = PaperEngine::new(
            PaperConfig::new(5_000_000, 10).unwrap(),
            UnixMs::from_millis(500),
        )
        .unwrap();
        let mut p = player(t, stream(t, &TRADES, &[]), ReplaySpeed::X16);
        let mut first_error = None;
        p.tick_with(10_000, |tick| feed(&mut paper, tick, &mut first_error))
            .expect("tick");
        assert!(first_error.is_none());
        let (quote, _) = paper.pending_replay_quote.expect("pending quote");
        assert_eq!(quote.last, Some(Price::from_f64(50_100.0)));
        assert!(!paper.market_marks.contains_key(&instrument));
        paper.finish_replay_tick(&p.snapshot()).expect("finish");
        assert_eq!(
            paper.market_marks.get(&instrument).and_then(|q| q.last),
            Some(Price::from_f64(50_100.0))
        );
    }

    #[test]
    fn sync_right_after_finish_is_a_suppressed_duplicate() {
        let t = ticker();
        let (mut paper, player) = play(
            t,
            stream(t, &TRADES, &[]),
            account_with_orders(t),
            ReplaySpeed::X16,
            Some(10_000),
        );
        let fills = fill_count(&paper);
        let entries = paper.ledger().entries.len();
        let before = paper.suppressed_duplicate_replays();
        let emitted = paper
            .sync_from_replay_snapshot(&player.snapshot())
            .expect("sync");
        assert!(emitted.is_empty());
        assert_eq!(fill_count(&paper), fills);
        assert_eq!(paper.ledger().entries.len(), entries);
        assert_eq!(paper.suppressed_duplicate_replays(), before + 1);
    }

    #[test]
    fn two_gaps_in_one_tick_are_both_counted() {
        let t = ticker();
        let mut p = player(
            t,
            stream(t, &TRADES, &[(1_500, 1_600), (2_500, 2_600)]),
            ReplaySpeed::X16,
        );
        let before = p.gap_event_count();
        p.tick_with(10_000, |_| {}).expect("tick");
        // The pause itself is the dashboard's rule; the player must count both.
        assert_eq!(p.gap_event_count() - before, 2);
    }
}

#[cfg(test)]
mod money_management_tests {
    use super::*;
    use crate::risk::TradingHours;
    use exchange::{Ticker, TickerInfo, adapter::Exchange};

    const DAY_MS: u64 = 86_400_000;
    /// Day 10 of the epoch, 01:00 UTC.
    const T0: u64 = 10 * DAY_MS + 3_600_000;
    const NEXT_MIDNIGHT: u64 = 11 * DAY_MS;
    const INITIAL_CASH: i64 = 10_000_000;

    fn ms(t: u64) -> UnixMs {
        UnixMs::from_millis(t)
    }

    fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> u64 {
        let at = chrono::NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, minute, 0))
            .expect("valid date");
        at.and_utc().timestamp_millis() as u64
    }

    fn inst(symbol: &str) -> InstrumentId {
        TickerInfo::new(
            Ticker::new(symbol, Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
        .instrument_id()
    }

    fn engine_at(limits: RiskLimits, started_at: u64) -> PaperEngine {
        let cfg = PaperConfig::new(INITIAL_CASH, 0)
            .expect("config")
            .with_risk_limits(limits)
            .expect("risk limits");
        PaperEngine::new(cfg, ms(started_at)).expect("engine")
    }

    fn engine_with(limits: RiskLimits) -> PaperEngine {
        engine_at(limits, T0)
    }

    fn quote(instrument: InstrumentId, t: u64, price: f64) -> PaperMarketQuote {
        PaperMarketQuote::mid_or_mark(
            instrument,
            ms(t),
            Price::from_f64(price),
            Price::from_f64(price),
        )
    }

    fn market(instrument: InstrumentId, side: PaperOrderSide, qty: f64) -> PaperOrderRequest {
        PaperOrderRequest::market(instrument, side, Qty::from_f64(qty))
    }

    fn status(e: &PaperEngine, id: u64) -> PaperTicketStatus {
        e.ticket(id).expect("query").expect("ticket").status
    }

    fn rejection(e: &PaperEngine, id: u64) -> String {
        e.ticket(id)
            .expect("query")
            .expect("ticket")
            .rejection_reason
            .unwrap_or_default()
    }

    fn signed_units(e: &PaperEngine, instrument: InstrumentId) -> i64 {
        e.positions()
            .expect("positions")
            .iter()
            .find(|p| p.instrument == instrument)
            .map_or(0, |p| p.signed_qty_units)
    }

    fn risk_exit_tickets(e: &PaperEngine) -> usize {
        e.tickets()
            .expect("tickets")
            .iter()
            .filter(|t| t.client_tag.as_deref() == Some("risk-exit"))
            .count()
    }

    #[test]
    fn position_loss_closes_one_symbol_once_then_pauses_new_exposure() {
        let (btc, eth) = (inst("BTCUSDT"), inst("ETHUSDT"));
        let limits = RiskLimits {
            max_position_loss_cents: Some(50_000),
            position_pause_ms: Some(60_000),
            ..RiskLimits::default()
        };
        let mut e = engine_with(limits);
        e.on_market_quote(quote(btc, T0, 50_000.0)).expect("btc");
        e.on_market_quote(quote(eth, T0, 3_000.0)).expect("eth");
        let btc_entry = e
            .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0))
            .expect("btc entry");
        let eth_entry = e
            .submit_order(market(eth, PaperOrderSide::Buy, 1.0), ms(T0))
            .expect("eth entry");
        assert_eq!(status(&e, btc_entry), PaperTicketStatus::Filled);
        assert_eq!(status(&e, eth_entry), PaperTicketStatus::Filled);
        assert_eq!(e.enforce_risk_exits(ms(T0)).expect("no loss yet"), 0);

        // BTC marked $600 lower: open loss past the $500 limit. The quote has no
        // bid size, so the exit rests instead of filling.
        let thin = PaperMarketQuote::mid_or_mark(
            btc,
            ms(T0 + 1_000),
            Price::from_f64(49_400.0),
            Price::from_f64(49_400.0),
        )
        .with_available_liquidity(Some(Qty::from_units(0)), Some(Qty::from_units(0)));
        e.on_market_quote(thin).expect("loss quote");
        assert_eq!(e.enforce_risk_exits(ms(T0 + 1_000)).expect("exit"), 1);
        assert_eq!(e.enforce_risk_exits(ms(T0 + 1_100)).expect("again"), 0);
        assert_eq!(
            risk_exit_tickets(&e),
            1,
            "one exit order, not one per quote"
        );
        assert_eq!(signed_units(&e, eth), units_of(1.0), "eth is not closed");

        // The next quote with size fills the resting exit.
        let liquid = PaperMarketQuote::mid_or_mark(
            btc,
            ms(T0 + 2_000),
            Price::from_f64(49_400.0),
            Price::from_f64(49_400.0),
        );
        e.on_market_quote(liquid).expect("liquid quote");
        assert_eq!(signed_units(&e, btc), 0);

        // The pause blocks new exposure on every symbol until it ends.
        e.on_market_quote(quote(btc, T0 + 30_000, 49_400.0))
            .expect("quote");
        let blocked = e
            .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 30_000))
            .expect("submit");
        assert_eq!(status(&e, blocked), PaperTicketStatus::Rejected);
        assert!(
            rejection(&e, blocked).contains("PositionLimit"),
            "{}",
            rejection(&e, blocked)
        );
        let status_now = e.risk_status();
        assert_eq!(status_now.locks[0].until, Some(ms(T0 + 61_000)));

        e.on_market_quote(quote(eth, T0 + 61_000, 3_000.0))
            .expect("quote");
        let allowed = e
            .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 61_000))
            .expect("submit");
        assert_eq!(status(&e, allowed), PaperTicketStatus::Filled);
    }

    fn units_of(v: f64) -> i64 {
        Qty::from_f64(v).units
    }

    #[test]
    fn flatten_on_lock_closes_every_position_and_only_when_asked() {
        let (btc, eth) = (inst("BTCUSDT"), inst("ETHUSDT"));
        for flatten in [true, false] {
            let limits = RiskLimits {
                max_daily_loss_cents: Some(100_000),
                flatten_on_lock: flatten,
                ..RiskLimits::default()
            };
            let mut e = engine_with(limits);
            e.on_market_quote(quote(btc, T0, 50_000.0)).expect("btc");
            e.on_market_quote(quote(eth, T0, 3_000.0)).expect("eth");
            e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0))
                .expect("btc");
            e.submit_order(market(eth, PaperOrderSide::Buy, 1.0), ms(T0))
                .expect("eth");
            // Both marks fall: equity loses $2,000 against a $1,000 limit.
            e.on_market_quote(quote(btc, T0 + 1_000, 48_000.0))
                .expect("btc");
            e.on_market_quote(quote(eth, T0 + 1_000, 2_000.0))
                .expect("eth");
            assert!(
                e.risk_status()
                    .locks
                    .iter()
                    .any(|l| l.reason == RiskLockReason::DailyLoss)
            );
            let closed = e.enforce_risk_exits(ms(T0 + 1_000)).expect("exits");
            if flatten {
                assert_eq!(closed, 2);
                assert_eq!(signed_units(&e, btc), 0);
                assert_eq!(signed_units(&e, eth), 0);
            } else {
                assert_eq!(closed, 0);
                assert_eq!(signed_units(&e, btc), units_of(1.0));
                assert_eq!(signed_units(&e, eth), units_of(1.0));
            }
        }
    }

    #[test]
    fn daily_profit_lock_refuses_new_exposure() {
        let btc = inst("BTCUSDT");
        let limits = RiskLimits {
            max_daily_profit_cents: Some(100_000),
            ..RiskLimits::default()
        };
        let mut e = engine_with(limits);
        e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
        e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0))
            .expect("entry");
        e.on_market_quote(quote(btc, T0 + 1_000, 51_100.0))
            .expect("quote");
        assert_eq!(e.risk_status().daily_profit_left_cents, Some(0));
        let id = e
            .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
            .expect("submit");
        assert_eq!(status(&e, id), PaperTicketStatus::Rejected);
        assert!(rejection(&e, id).contains("DailyProfit"));
    }

    #[test]
    fn trailing_loss_counts_from_the_day_peak_and_resets_next_day() {
        let btc = inst("BTCUSDT");
        let limits = RiskLimits {
            max_trailing_loss_cents: Some(50_000),
            ..RiskLimits::default()
        };
        let mut e = engine_with(limits);
        e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
        e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0))
            .expect("entry");
        e.on_market_quote(quote(btc, T0 + 1_000, 51_000.0))
            .expect("up");
        e.on_market_quote(quote(btc, T0 + 2_000, 50_400.0))
            .expect("down");
        // Peak equity $101,000.00, now $100,400.00: $600 off the peak.
        assert!(
            e.risk_status()
                .locks
                .iter()
                .any(|l| l.reason == RiskLockReason::TrailingLoss)
        );
        let id = e
            .submit_order(market(btc, PaperOrderSide::Sell, 0.5), ms(T0 + 2_000))
            .expect("reduce");
        assert_eq!(
            status(&e, id),
            PaperTicketStatus::Filled,
            "reducing is allowed"
        );

        e.on_market_quote(quote(btc, NEXT_MIDNIGHT + 1_000, 50_400.0))
            .expect("next day");
        assert!(e.risk_status().locks.is_empty());
        let fresh = e
            .submit_order(
                market(btc, PaperOrderSide::Buy, 0.5),
                ms(NEXT_MIDNIGHT + 1_000),
            )
            .expect("submit");
        assert_eq!(status(&e, fresh), PaperTicketStatus::Filled);
    }

    #[test]
    fn trading_hours_refuse_entries_outside_and_allow_closing() {
        let btc = inst("BTCUSDT");
        let limits = RiskLimits {
            trading_hours: Some(TradingHours {
                start_min: 9 * 60 + 30,
                end_min: 16 * 60,
            }),
            ..RiskLimits::default()
        };
        // 2024-03-11 is in EDT: 14:00 UTC is 10:00 New York.
        let mut e = engine_at(limits, utc(2024, 3, 11, 14, 0));
        e.on_market_quote(quote(btc, utc(2024, 3, 11, 14, 0), 50_000.0))
            .expect("open");
        assert!(!e.risk_status().outside_trading_hours);
        let entry = e
            .submit_order(
                market(btc, PaperOrderSide::Buy, 1.0),
                ms(utc(2024, 3, 11, 14, 0)),
            )
            .expect("entry");
        assert_eq!(status(&e, entry), PaperTicketStatus::Filled);

        // 21:00 UTC is 17:00 New York, after the close.
        e.on_market_quote(quote(btc, utc(2024, 3, 11, 21, 0), 50_000.0))
            .expect("close");
        assert!(e.risk_status().outside_trading_hours);
        let late_entry = e
            .submit_order(
                market(btc, PaperOrderSide::Buy, 1.0),
                ms(utc(2024, 3, 11, 21, 0)),
            )
            .expect("submit");
        assert_eq!(status(&e, late_entry), PaperTicketStatus::Rejected);
        assert!(rejection(&e, late_entry).contains("outside trading hours 09:30-16:00 New York"));
        let exit = e
            .submit_order(
                market(btc, PaperOrderSide::Sell, 1.0).with_reduce_only(true),
                ms(utc(2024, 3, 11, 21, 0)),
            )
            .expect("exit");
        assert_eq!(status(&e, exit), PaperTicketStatus::Filled);
    }

    #[test]
    fn trading_hours_follow_the_new_york_clock_across_the_dst_change() {
        let btc = inst("BTCUSDT");
        let limits = RiskLimits {
            trading_hours: Some(TradingHours {
                start_min: 9 * 60 + 30,
                end_min: 16 * 60,
            }),
            ..RiskLimits::default()
        };
        // 2024-03-09 is EST: 14:29 UTC is 09:29 New York, one minute early.
        let mut e = engine_at(limits, utc(2024, 3, 9, 14, 29));
        e.on_market_quote(quote(btc, utc(2024, 3, 9, 14, 29), 50_000.0))
            .expect("early");
        let early = e
            .submit_order(
                market(btc, PaperOrderSide::Buy, 1.0),
                ms(utc(2024, 3, 9, 14, 29)),
            )
            .expect("submit");
        assert_eq!(status(&e, early), PaperTicketStatus::Rejected);
        e.on_market_quote(quote(btc, utc(2024, 3, 9, 14, 30), 50_000.0))
            .expect("open");
        let open = e
            .submit_order(
                market(btc, PaperOrderSide::Buy, 1.0),
                ms(utc(2024, 3, 9, 14, 30)),
            )
            .expect("submit");
        assert_eq!(status(&e, open), PaperTicketStatus::Filled);
        // 2024-03-10 is EDT: 13:30 UTC is 09:30 New York.
        e.on_market_quote(quote(btc, utc(2024, 3, 10, 13, 30), 50_000.0))
            .expect("dst");
        assert!(!e.risk_status().outside_trading_hours);
    }

    #[test]
    fn frozen_limits_refuse_changes_until_next_utc_midnight() {
        let btc = inst("BTCUSDT");
        let mut e = engine_with(RiskLimits::default());
        e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
        e.freeze_risk_limits();
        assert_eq!(e.risk_status().limits_frozen_until, Some(ms(NEXT_MIDNIGHT)));
        let limits = RiskLimits {
            max_daily_loss_cents: Some(1_000),
            ..RiskLimits::default()
        };
        let err = e.set_risk_limits(limits).expect_err("frozen");
        assert!(
            err.to_string().contains("frozen until the next session"),
            "{err}"
        );
        assert!(
            e.set_max_position_abs_qty(Some(Qty::from_f64(1.0)))
                .is_err()
        );
        assert!(e.set_max_order_notional_cents(Some(1_000)).is_err());

        e.on_market_quote(quote(btc, NEXT_MIDNIGHT, 50_000.0))
            .expect("next day");
        assert_eq!(e.risk_status().limits_frozen_until, None);
        e.set_risk_limits(limits).expect("unfrozen");
    }

    #[test]
    fn default_journal_carries_no_money_management_fields() {
        let btc = inst("BTCUSDT");
        let mut e = engine_with(RiskLimits::default());
        e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
        e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0))
            .expect("entry");
        let json = e.to_journal_json().expect("journal");
        for field in [
            "max_daily_profit_cents",
            "max_trailing_loss_cents",
            "max_position_loss_cents",
            "max_position_profit_cents",
            "position_pause_ms",
            "trading_hours",
            "flatten_on_lock",
            "day_peak_equity_cents",
            "limits_frozen_until",
        ] {
            assert!(!json.contains(field), "{field} is written by default");
        }
        let reopened = PaperEngine::from_journal_json(&json).expect("old-shape journal opens");
        assert_eq!(reopened.ledger(), e.ledger());
    }
}
