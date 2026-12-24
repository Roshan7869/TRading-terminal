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

use crate::replay::{CanonicalHasher, ReplayError, ReplayPlayer, ReplayPlayerSnapshot};
use exchange::{
    InstrumentId, Kline, Trade, UnixMs,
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
const CENT_DIVISOR_WITH_CS: i128 = 10_000_000_000_000_000_000_000_000; // 10^17 * 10^8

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
    pub net_realized_pnl_cents: i64,
    pub unrealized_pnl_cents: i64,
    pub total_pnl_cents: i64,
    pub fill_count: u64,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub source_ledger_events: Vec<u64>,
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
}

impl PaperEngine {
    pub fn new(config: PaperConfig, started_at: UnixMs) -> Result<Self, PaperError> {
        config.validate()?;
        let ledger = PaperLedger::new(&config, started_at);
        Ok(Self {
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
        let engine = Self {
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

    fn sync_client_order_state_from_fold(
        &mut self,
        ledger: &PaperLedger,
        folded: &FoldedPaperState,
    ) {
        let (orders, fills_by_id, fills_by_key) = build_client_order_sync_maps(ledger, folded);
        self.orders = orders;
        self.applied_fills_by_id = fills_by_id;
        self.applied_fills_by_key = fills_by_key;
    }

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
        self.submit_order_internal(request, as_of, None, None)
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
            if existing.instrument != request.instrument
                || existing.side != request.side
                || existing.order_type != request.order_type
                || existing.time_in_force != request.time_in_force
                || existing.submitted_qty != request.qty
                || existing.reduce_only != request.reduce_only
                || existing.post_only != request.post_only
                || existing.oco_group != request.oco_group
            {
                return Err(PaperError::LedgerIntegrity(format!(
                    "conflicting order request for duplicate client_order_key {key:?}"
                )));
            }
            return Ok(PaperIdempotentOrderSubmission {
                order_id: existing_id,
                status: PaperIdempotentOrderStatus::DuplicateSuppressed,
            });
        }
        let order_id = self.submit_order(request, as_of)?;
        self.client_order_keys.insert(key, order_id);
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
        let folded = self.fold()?;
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

        self.submit_order_internal(
            new_req,
            as_of,
            Some(order_id),
            Some((order_id, wo.instrument, wo.remaining_qty, replace.reason)),
        )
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

        let folded = self.fold()?;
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

        let est_price = submitted_price.expect("validated positive submitted_price");
        let risk_rejection = evaluate_risk_rejection(
            &self.config,
            current_signed_qty,
            total_open_cost_cents,
            folded.summary.cash_balance_cents,
            request.side,
            request.qty,
            est_price,
            request.reduce_only,
            contract_size,
        )?;

        let outcome = if let Some(reason) = risk_rejection {
            SubmitOutcome::Reject { reason }
        } else if effective_at > as_of {
            // Latency prevents immediate matching until `effective_at`.
            SubmitOutcome::Working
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

        // Commit state only after all validation, folding, and arithmetic succeed.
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
                    let post_fold = fold_ledger(&staged_ledger, &staged_marks)?;
                    for wo in post_fold.working_orders {
                        if wo.instrument == request.instrument
                            && wo.oco_group.as_deref() == Some(group.as_str())
                        {
                            staged_ledger.push(
                                as_of,
                                PaperLedgerEventKind::OrderCancelled {
                                    order_id: wo.order_id,
                                    instrument: wo.instrument,
                                    cancelled_qty: wo.remaining_qty,
                                    reason: "OCO sibling filled".to_owned(),
                                },
                            );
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

        let post_fold = fold_ledger(&staged_ledger, &staged_marks)?;
        self.clock = as_of;
        self.next_order_id = order_id.saturating_add(1);
        self.next_fill_id = next_fill_id;
        self.sync_client_order_state_from_fold(&staged_ledger, &post_fold);
        self.ledger = staged_ledger;
        self.market_marks = staged_marks;

        Ok(order_id)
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
        let folded = self.fold()?;
        let Some(ticket) = folded.tickets.iter().find(|t| t.order_id == order_id) else {
            return Err(PaperError::OrderNotFound(order_id));
        };
        if !matches!(
            ticket.status,
            PaperTicketStatus::Working | PaperTicketStatus::PartiallyFilled
        ) {
            return Err(PaperError::OrderNotWorking(order_id));
        }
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
        let post_fold = fold_ledger(&staged_ledger, &self.market_marks)?;
        self.clock = as_of;
        self.sync_client_order_state_from_fold(&staged_ledger, &post_fold);
        self.ledger = staged_ledger;
        Ok(())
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

        let folded = self.fold()?;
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
            contract_size,
        )? {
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
            let mid_fold = fold_ledger(&staged_ledger, &self.market_marks)?;
            for sibling in mid_fold.working_orders {
                if sibling.instrument == delivery.instrument
                    && sibling.oco_group.as_deref() == Some(group.as_str())
                {
                    staged_ledger.push(
                        delivery.timestamp,
                        PaperLedgerEventKind::OrderCancelled {
                            order_id: sibling.order_id,
                            instrument: sibling.instrument,
                            cancelled_qty: sibling.remaining_qty,
                            reason: "OCO sibling filled".to_owned(),
                        },
                    );
                }
            }
        }

        let post_fold = fold_ledger(&staged_ledger, &self.market_marks)?;
        self.clock = delivery.timestamp;
        self.next_fill_id = fill_id.saturating_add(1);
        self.sync_client_order_state_from_fold(&staged_ledger, &post_fold);
        self.ledger = staged_ledger;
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
        let pos = self
            .position(instrument)?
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
        self.submit_order(req, as_of)
    }

    pub fn on_market_quote(
        &mut self,
        quote: PaperMarketQuote,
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

        let folded = self.fold()?;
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
        let mut running_cash_balance_cents = folded.summary.cash_balance_cents;

        let mut touch_no_fill_delta = 0u64;
        let mut eligible_orders: Vec<PaperWorkingOrder> = Vec::new();
        for order in folded.working_orders {
            if order.instrument == quote.instrument && quote.as_of >= order.effective_at {
                eligible_orders.push(order);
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

        for order in &eligible_orders {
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

            if let Some((fill_price, liquidity)) = evaluate_resting_fill(
                order.order_type,
                order.side,
                quote,
                self.config.spread_bps,
                self.config.slippage_bps,
            ) {
                triggered_fills.push(TriggeredOrder {
                    order: order.clone(),
                    fill_price,
                    liquidity,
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
                    order.remaining_qty.units.min(current_signed_qty.abs())
                } else {
                    order.remaining_qty.units
                };

                let mut available_units = desired_units;
                if is_bar {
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
                    contract_size,
                )? {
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

                if is_bar {
                    if let Some(ref mut cap) = rem_bar_cap {
                        *cap = (*cap - fill_qty.units).max(0);
                    }
                } else {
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

        let mut staged_marks = self.market_marks.clone();
        staged_marks.insert(quote.instrument, stored_quote);

        if planned_events.is_empty() {
            fold_ledger(&self.ledger, &staged_marks)?;
            self.clock = quote.as_of;
            self.market_marks = staged_marks;
            self.touch_no_fill_count = self.touch_no_fill_count.saturating_add(touch_no_fill_delta);
            return Ok(Vec::new());
        }

        let mut staged_ledger = self.ledger.clone();
        let mut emitted = Vec::with_capacity(planned_events.len());
        for kind in planned_events {
            emitted.push(staged_ledger.push(quote.as_of, kind));
        }
        let post_fold = fold_ledger(&staged_ledger, &staged_marks)?;

        self.clock = quote.as_of;
        self.market_marks = staged_marks;
        self.sync_client_order_state_from_fold(&staged_ledger, &post_fold);
        self.ledger = staged_ledger;
        self.next_fill_id = planned_next_fill_id;
        self.touch_no_fill_count = self.touch_no_fill_count.saturating_add(touch_no_fill_delta);
        Ok(emitted)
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
        self.on_market_quote(quote)
    }

    pub fn sync_from_replay_snapshot(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
    ) -> Result<Vec<PaperLedgerEntry>, PaperError> {
        if snapshot.as_of < self.clock {
            return Err(PaperError::ClockRegression {
                current: self.clock,
                requested: snapshot.as_of,
            });
        }
        let _ = self.fold()?;

        let instrument = snapshot.instrument;
        let bid = snapshot
            .raw_bids
            .iter()
            .filter(|l| l.qty.units > 0)
            .map(|l| l.price)
            .max();
        let ask = snapshot
            .raw_asks
            .iter()
            .filter(|l| l.qty.units > 0)
            .map(|l| l.price)
            .min();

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

        let latest_trade = snapshot.trades.last().copied();

        let latest_bar = snapshot
            .confirmed_bars
            .iter()
            .map(|b| (b.availability_time, b.kline))
            .chain(
                snapshot
                    .chart_series
                    .values()
                    .flat_map(|bars| bars.iter().map(|b| (b.kline.time, b.kline))),
            )
            .max_by_key(|(ts, _)| *ts);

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

        let mark = match (bid, ask, latest_trade, latest_bar) {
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
                self.last_replay_trade_count
                    .insert(instrument, snapshot.trades.len());
                self.last_replay_snapshot_fingerprint
                    .insert(instrument, snapshot_fp);
                return Ok(Vec::new());
            }
        };

        let bar_volume = match latest_bar {
            Some((_, bar)) if next_bar_time.is_some() => {
                Some(exchange::Volume::from(bar.volume).total())
            }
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
        let emitted = self.on_market_quote(quote)?;
        self.last_replay_trade_count
            .insert(instrument, snapshot.trades.len());
        if let Some(bar_ts) = next_bar_time {
            self.last_replay_bar_time.insert(instrument, bar_ts);
        }
        self.last_replay_snapshot_fingerprint
            .insert(instrument, snapshot_fp);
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

    pub fn position(&self, instrument: InstrumentId) -> Result<Option<PaperPosition>, PaperError> {
        Ok(self
            .positions()?
            .into_iter()
            .find(|p| p.instrument == instrument))
    }

    pub fn fee_entries(&self) -> Result<Vec<PaperFeeEntry>, PaperError> {
        Ok(self.fold()?.fee_entries)
    }

    pub fn summary(&self) -> Result<PaperAccountSummary, PaperError> {
        Ok(self.fold()?.summary)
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

struct FoldedPaperState {
    tickets: Vec<PaperTicket>,
    working_orders: Vec<PaperWorkingOrder>,
    chart_markers: Vec<PaperChartMarker>,
    positions: Vec<PaperPosition>,
    fee_entries: Vec<PaperFeeEntry>,
    summary: PaperAccountSummary,
}

struct PositionAccum {
    instrument: InstrumentId,
    signed_qty_units: i64,
    open_cost_cents: i64,
    gross_realized_pnl_cents: i64,
    fees_paid_cents: i64,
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
    contract_size: Option<f64>,
) -> Result<Option<String>, PaperError> {
    // Estimate notional only for a configured monetary gate that needs it.
    // Computing it unconditionally made resting huge-qty/huge-price orders
    // fail at submit instead of failing atomically at fill time, where the
    // actual fill_price/fill_qty notional is evaluated on planned state.
    if let Some(max_notional) = config.max_order_notional_cents {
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
    let increases_exposure = projected_abs > current_abs;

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
                        gross_realized_pnl_cents: 0,
                        fees_paid_cents: 0,
                        fill_count: 0,
                        source_ledger_events: Vec::new(),
                    });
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
                pos.gross_realized_pnl_cents = pos
                    .gross_realized_pnl_cents
                    .checked_add(transition.gross_realized_pnl_cents)
                    .ok_or_else(|| {
                        PaperError::InvalidOrder("position realized pnl overflow".to_owned())
                    })?;
                pos.fees_paid_cents = pos
                    .fees_paid_cents
                    .checked_add(expected_fee_cents)
                    .ok_or_else(|| PaperError::InvalidOrder("position fees overflow".to_owned()))?;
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
    let mut total_gross_realized_pnl_cents = 0i64;
    let mut total_fees_cents = 0i64;
    let mut total_unrealized_pnl_cents = 0i64;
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

        let (mark_value_cents, unrealized_pnl_cents) = if side == PaperPositionSide::Flat {
            (0, 0)
        } else if let Some(mp) = mark_price {
            let mv = notional_cents(mp, abs_qty, contract_size)?;
            let upnl = match side {
                PaperPositionSide::Long => mv - acc.open_cost_cents,
                PaperPositionSide::Short => acc.open_cost_cents - mv,
                PaperPositionSide::Flat => 0,
            };
            (mv, upnl)
        } else {
            (acc.open_cost_cents, 0)
        };

        if side != PaperPositionSide::Flat {
            open_position_count += 1;
        }
        let net_realized_pnl_cents = acc
            .gross_realized_pnl_cents
            .checked_sub(acc.fees_paid_cents)
            .ok_or_else(|| PaperError::InvalidOrder("net realized pnl overflow".to_owned()))?;
        let total_pnl_cents = net_realized_pnl_cents
            .checked_add(unrealized_pnl_cents)
            .ok_or_else(|| PaperError::InvalidOrder("total pnl overflow".to_owned()))?;

        total_gross_realized_pnl_cents = total_gross_realized_pnl_cents
            .checked_add(acc.gross_realized_pnl_cents)
            .ok_or_else(|| {
                PaperError::InvalidOrder("total gross realized pnl overflow".to_owned())
            })?;
        total_fees_cents = total_fees_cents
            .checked_add(acc.fees_paid_cents)
            .ok_or_else(|| PaperError::InvalidOrder("total fees overflow".to_owned()))?;
        total_unrealized_pnl_cents = total_unrealized_pnl_cents
            .checked_add(unrealized_pnl_cents)
            .ok_or_else(|| PaperError::InvalidOrder("total unrealized pnl overflow".to_owned()))?;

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

    let summary = PaperAccountSummary {
        account_id: ledger.account_id.clone(),
        paper_label: ledger.paper_label.clone(),
        transport: ledger.transport,
        as_of: summary_as_of,
        initial_cash_cents,
        gross_realized_pnl_cents: total_gross_realized_pnl_cents,
        total_fees_cents,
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
    };

    Ok(FoldedPaperState {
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
    h.finish_u64()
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
    let mut orders = BTreeMap::new();
    for ticket in &folded.tickets {
        let time_in_force = ledger
            .entries
            .iter()
            .find_map(|entry| match &entry.kind {
                PaperLedgerEventKind::OrderSubmitted {
                    order_id,
                    time_in_force,
                    ..
                } if *order_id == ticket.order_id => Some(*time_in_force),
                _ => None,
            })
            .unwrap_or_default();
        let reduce_only = ledger.entries.iter().any(|entry| {
            matches!(
                &entry.kind,
                PaperLedgerEventKind::OrderSubmitted {
                    order_id,
                    reduce_only: true,
                    ..
                } if *order_id == ticket.order_id
            )
        });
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
