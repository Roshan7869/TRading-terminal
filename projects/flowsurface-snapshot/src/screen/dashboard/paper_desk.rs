//! Paper risk desk, bracket/size ticket inputs and trade journal.
//!
//! Everything shown here is derived from the session's [`PaperEngine`]: risk
//! figures and locks come from `risk_status`, trade statistics from
//! `data::journal` over the ledger. Actions go through the engine and then the
//! same provenance path the ticket uses (`observe_new_fills_with_position` and
//! `push_paper_markers_to_charts`). Money is integer cents; dollar, percent and
//! quantity text is parsed as exact decimals, never through floats.

use super::orders::{FillSelection, ReplayPosition, TicketOrderKind};
use super::{Dashboard, Message as DashboardMessage};
use crate::style;
use data::journal::{
    EquityPoint, PerformanceStats, TradeEpisode, UNTAGGED_SETUP, equity_curve, excursion_for,
    export_episodes_csv, max_drawdown_bps, max_drawdown_cents, stats, stats_by_instrument,
    stats_by_session_hour_utc, stats_by_setup,
};
use data::live_signals::episodes_with_strategy;
use data::paper::{
    ExitCosts, PaperConfig, PaperEngine, PaperMarketQuote, PaperOrderSide, PaperPositionSide,
    RiskLimits, RiskLockReason, RiskStatus, risk_based_qty,
};
use data::replay::ReplayPlayer;
use data::risk::{TradingHours, format_clock_minutes};
use exchange::{
    InstrumentId, UnixMs,
    unit::{Price, Qty},
};
use iced::{
    Alignment, Element, Length, Point, Rectangle, Renderer, Theme, mouse,
    widget::{button, canvas, checkbox, column, row, text, text_input},
};
use std::sync::{Arc, Mutex, PoisonError, atomic::AtomicU64, atomic::Ordering};

/// Trades listed in the journal; the rest are counted in the note.
const MAX_TRADE_ROWS: usize = 50;

/// Messages of the paper desk, wrapped as `Message::PaperDesk` in the dashboard.
#[derive(Debug, Clone)]
pub enum Message {
    StopChanged(String),
    TargetChanged(String),
    SetupChanged(String),
    RiskPctChanged(String),
    SizeFromRisk,
    ClosePosition(InstrumentId),
    NewPracticeAccount,
    CancelAll,
    FlattenAll,
    KillSwitch,
    ResumeManual,
    ClearDrawdownLock,
    ToggleLimits,
    LimitChanged(LimitField, String),
    RequireLiquidityToggled(bool),
    FlattenOnLockToggled(bool),
    ApplyLimits,
    ApplyAndFreezeLimits,
    SelectTrade(u64),
    GroupingChanged(Grouping),
    EntryReasonChanged(String),
    ExitReasonChanged(String),
    TradeSetupChanged(String),
    MistakeChanged(String),
    AddMistakeTag,
    SaveTradeNote,
    ExportTradesCsv,
}

/// Risk limit form fields, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitField {
    DailyLoss,
    DailyProfit,
    TrailingLoss,
    Drawdown,
    PositionLoss,
    PositionProfit,
    PositionPause,
    HoursStart,
    HoursEnd,
    OpenPositions,
    Exposure,
    PerSymbol,
    Order,
    PositionQty,
    RiskPerTrade,
    QuoteAge,
    DuplicateWindow,
}

impl LimitField {
    pub const ALL: [LimitField; 17] = [
        Self::DailyLoss,
        Self::DailyProfit,
        Self::TrailingLoss,
        Self::Drawdown,
        Self::PositionLoss,
        Self::PositionProfit,
        Self::PositionPause,
        Self::HoursStart,
        Self::HoursEnd,
        Self::OpenPositions,
        Self::Exposure,
        Self::PerSymbol,
        Self::Order,
        Self::PositionQty,
        Self::RiskPerTrade,
        Self::QuoteAge,
        Self::DuplicateWindow,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::DailyLoss => "Daily loss limit $",
            Self::DailyProfit => "Daily profit limit $",
            Self::TrailingLoss => "Trailing loss limit $",
            Self::Drawdown => "Max drawdown %",
            Self::PositionLoss => "Position loss limit $",
            Self::PositionProfit => "Position profit limit $",
            Self::PositionPause => "Pause after limit (min)",
            Self::HoursStart => "From (New York HH:MM)",
            Self::HoursEnd => "Until (New York HH:MM)",
            Self::OpenPositions => "Max open positions",
            Self::Exposure => "Max exposure $",
            Self::PerSymbol => "Max per symbol $",
            Self::Order => "Max order $",
            Self::PositionQty => "Max position qty",
            Self::RiskPerTrade => "Max risk per trade %",
            Self::QuoteAge => "Max quote age (s)",
            Self::DuplicateWindow => "Duplicate window (s)",
        }
    }
}

/// The form's groups, in display order, with the fields of each.
const LIMIT_GROUPS: [(&str, &[LimitField]); 5] = [
    (
        "Daily limits",
        &[
            LimitField::DailyLoss,
            LimitField::DailyProfit,
            LimitField::TrailingLoss,
            LimitField::Drawdown,
        ],
    ),
    (
        "One position",
        &[
            LimitField::PositionLoss,
            LimitField::PositionProfit,
            LimitField::PositionPause,
        ],
    ),
    (
        "Trading hours",
        &[LimitField::HoursStart, LimitField::HoursEnd],
    ),
    (
        "Size",
        &[
            LimitField::OpenPositions,
            LimitField::Exposure,
            LimitField::PerSymbol,
            LimitField::Order,
            LimitField::PositionQty,
            LimitField::RiskPerTrade,
        ],
    ),
    (
        "Order checks",
        &[LimitField::QuoteAge, LimitField::DuplicateWindow],
    ),
];

/// Journal grouping for the statistics table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Grouping {
    #[default]
    All,
    Setup,
    Instrument,
    Hour,
}

impl Grouping {
    const ALL: [Grouping; 4] = [Self::All, Self::Setup, Self::Instrument, Self::Hour];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Setup => "Setup",
            Self::Instrument => "Instrument",
            Self::Hour => "Hour (UTC)",
        }
    }
}

/// Raw text of the risk limit form. Empty means the limit is off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LimitInputs {
    max_daily_loss: String,
    max_daily_profit: String,
    max_trailing_loss: String,
    max_drawdown: String,
    position_loss: String,
    position_profit: String,
    position_pause: String,
    hours_start: String,
    hours_end: String,
    max_open_positions: String,
    max_exposure: String,
    max_per_symbol: String,
    max_order: String,
    max_position_qty: String,
    max_risk_per_trade: String,
    max_quote_age: String,
    duplicate_window: String,
    require_liquidity: bool,
    flatten_on_lock: bool,
}

impl LimitInputs {
    fn get(&self, field: LimitField) -> &str {
        match field {
            LimitField::DailyLoss => &self.max_daily_loss,
            LimitField::DailyProfit => &self.max_daily_profit,
            LimitField::TrailingLoss => &self.max_trailing_loss,
            LimitField::Drawdown => &self.max_drawdown,
            LimitField::PositionLoss => &self.position_loss,
            LimitField::PositionProfit => &self.position_profit,
            LimitField::PositionPause => &self.position_pause,
            LimitField::HoursStart => &self.hours_start,
            LimitField::HoursEnd => &self.hours_end,
            LimitField::OpenPositions => &self.max_open_positions,
            LimitField::Exposure => &self.max_exposure,
            LimitField::PerSymbol => &self.max_per_symbol,
            LimitField::Order => &self.max_order,
            LimitField::PositionQty => &self.max_position_qty,
            LimitField::RiskPerTrade => &self.max_risk_per_trade,
            LimitField::QuoteAge => &self.max_quote_age,
            LimitField::DuplicateWindow => &self.duplicate_window,
        }
    }

    fn set(&mut self, field: LimitField, value: String) {
        let slot = match field {
            LimitField::DailyLoss => &mut self.max_daily_loss,
            LimitField::DailyProfit => &mut self.max_daily_profit,
            LimitField::TrailingLoss => &mut self.max_trailing_loss,
            LimitField::Drawdown => &mut self.max_drawdown,
            LimitField::PositionLoss => &mut self.position_loss,
            LimitField::PositionProfit => &mut self.position_profit,
            LimitField::PositionPause => &mut self.position_pause,
            LimitField::HoursStart => &mut self.hours_start,
            LimitField::HoursEnd => &mut self.hours_end,
            LimitField::OpenPositions => &mut self.max_open_positions,
            LimitField::Exposure => &mut self.max_exposure,
            LimitField::PerSymbol => &mut self.max_per_symbol,
            LimitField::Order => &mut self.max_order,
            LimitField::PositionQty => &mut self.max_position_qty,
            LimitField::RiskPerTrade => &mut self.max_risk_per_trade,
            LimitField::QuoteAge => &mut self.max_quote_age,
            LimitField::DuplicateWindow => &mut self.duplicate_window,
        };
        *slot = value;
    }
}

/// A row of the trade list: the episode's open ledger index and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeRow {
    pub index: u64,
    pub line: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalKey {
    entries: usize,
    checksum: u64,
    notes: u64,
    grouping: Grouping,
}

/// Journal figures computed from the ledger, cached until the key changes.
#[derive(Debug)]
pub struct JournalCache {
    key: JournalKey,
    pub(super) episodes: Vec<TradeEpisode>,
    equity: Vec<EquityPoint>,
    overall: PerformanceStats,
    max_drawdown_cents: i64,
    max_drawdown_bps: i64,
    groups: Vec<(String, PerformanceStats)>,
    trades: Vec<TradeRow>,
    trade_total: usize,
}

/// Fill rows of the paper journal list, cached like [`JournalCache`].
#[derive(Debug)]
pub struct RenderedRows {
    pub review_line: String,
    pub rows: Result<Vec<(FillSelection, String)>, String>,
}

/// Ledger identity of a cached [`RenderedRows`]: entry count, checksum and
/// the number of linked fills.
pub type RowsKey = (usize, u64, usize);

/// Paper desk state kept inside [`PaperSession`].
#[derive(Debug, Default)]
pub struct DeskState {
    stop_input: String,
    target_input: String,
    setup_input: String,
    risk_pct_input: String,
    limits_open: bool,
    limits: LimitInputs,
    selected_trade: Option<u64>,
    grouping: Grouping,
    entry_reason_input: String,
    exit_reason_input: String,
    trade_setup_input: String,
    mistake_input: String,
    status: Option<String>,
    /// Journal note edits; annotations carry no counter of their own.
    note_edits: u64,
    journal: Mutex<Option<Arc<JournalCache>>>,
    rows: Mutex<Option<(RowsKey, Arc<RenderedRows>)>>,
    journal_computes: AtomicU64,
    /// Exact cost totals, keyed like the journal cache (entries, checksum).
    costs: Mutex<Option<(CostKey, Arc<CostBlock>)>>,
    cost_computes: AtomicU64,
    /// Chart snapshots of closed trades (see `trade_snapshots`).
    pub(super) snapshots: super::trade_snapshots::SnapshotState,
}

impl DeskState {
    /// Sets the one-line status shown on the desk.
    pub(super) fn set_status(&mut self, text: String) {
        self.status = Some(text);
    }

    /// Setup label for the next ticket, from the Setup input.
    pub(super) fn setup_tag(&self) -> Option<String> {
        let tag = self.setup_input.trim();
        (!tag.is_empty()).then(|| tag.to_owned())
    }

    /// Stop and target are prices of one symbol, so they go when the symbol changes.
    pub(super) fn clear_ticket_levels(&mut self) {
        self.stop_input = String::new();
        self.target_input = String::new();
    }

    /// Copies what the trader typed for the next order, and the shown limits.
    pub(super) fn carry_inputs_from(&mut self, old: &Self) {
        self.stop_input = old.stop_input.clone();
        self.target_input = old.target_input.clone();
        self.setup_input = old.setup_input.clone();
        self.risk_pct_input = old.risk_pct_input.clone();
        self.limits = old.limits.clone();
        self.limits_open = old.limits_open;
        self.grouping = old.grouping;
    }

    /// Stop and target levels from the ticket inputs; `None` when blank.
    pub(super) fn bracket_levels(&self) -> Result<(Option<Price>, Option<Price>), String> {
        let stop = parse_price(&self.stop_input).map_err(|e| format!("Stop: {e}"))?;
        let target = parse_price(&self.target_input).map_err(|e| format!("Target: {e}"))?;
        Ok((stop, target))
    }

    /// Cached rendered journal rows for `key`, recomputed only when it changes.
    pub(super) fn cached_rows(
        &self,
        key: RowsKey,
        compute: impl FnOnce() -> RenderedRows,
    ) -> Arc<RenderedRows> {
        let mut slot = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_key, rows)) = slot.as_ref()
            && *cached_key == key
        {
            return Arc::clone(rows);
        }
        let rows = Arc::new(compute());
        *slot = Some((key, Arc::clone(&rows)));
        rows
    }

    /// Drops the cached rows; used after fill links change without a ledger entry.
    #[cfg(test)]
    pub(super) fn invalidate_rows(&self) {
        *self.rows.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// How many times the journal cache has been recomputed.
    #[cfg(test)]
    pub(super) fn journal_computes(&self) -> u64 {
        self.journal_computes.load(Ordering::Relaxed)
    }

    /// Journal figures for the engine's current ledger, recomputed only when
    /// the entry count, checksum, note edits or grouping change.
    fn journal(&self, engine: &PaperEngine) -> Arc<JournalCache> {
        let key = JournalKey {
            entries: engine.ledger().entries.len(),
            checksum: engine.ledger().ledger_checksum,
            notes: self.note_edits,
            grouping: self.grouping,
        };
        let mut slot = self.journal.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cache) = slot.as_ref()
            && cache.key == key
        {
            return Arc::clone(cache);
        }
        let cache = Arc::new(compute_journal(engine, key));
        self.journal_computes.fetch_add(1, Ordering::Relaxed);
        *slot = Some(Arc::clone(&cache));
        cache
    }

    /// How many times the cost totals have been recomputed.
    #[cfg(test)]
    pub(super) fn cost_computes(&self) -> u64 {
        self.cost_computes.load(Ordering::Relaxed)
    }

    /// Exact cost totals for the engine's ledger. The ledger walk is O(n), so
    /// the result is kept until the entry count or checksum changes.
    pub(super) fn costs(&self, engine: &PaperEngine) -> Result<Arc<CostBlock>, String> {
        let key = (
            engine.ledger().entries.len(),
            engine.ledger().ledger_checksum,
        );
        let mut slot = self.costs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((cached_key, block)) = slot.as_ref()
            && *cached_key == key
        {
            return Ok(Arc::clone(block));
        }
        let sub = engine.sub_cent_summary().map_err(|e| e.to_string())?;
        let base = engine
            .no_passive_fill_baseline()
            .map_err(|e| e.to_string())?;
        let block = Arc::new(CostBlock {
            fees_e8: sub.total_fees_e8,
            funding_e8: sub.total_funding_e8,
            net_e8: sub.net_realized_pnl_e8,
            taker_only_net_e8: base.baseline_net_pnl_e8,
            difference_e8: base.net_pnl_advantage_e8,
            passive_fill_share_bps: base.passive_fill_share_bps,
            fills: base.maker_fill_count + base.taker_fill_count,
        });
        self.cost_computes.fetch_add(1, Ordering::Relaxed);
        *slot = Some((key, Arc::clone(&block)));
        Ok(block)
    }
}

/// Ledger entry count and checksum, the cache key for [`CostBlock`].
type CostKey = (usize, u64);

/// Exact totals in `1e-8` quote units, and the taker-only comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CostBlock {
    pub fees_e8: i128,
    pub funding_e8: i128,
    /// Realised net after fees and funding.
    pub net_e8: i128,
    /// Net if every fill had been a taker fill.
    pub taker_only_net_e8: i128,
    /// Actual net minus taker-only net; positive when passive fills helped.
    pub difference_e8: i128,
    pub passive_fill_share_bps: u32,
    pub fills: u64,
}

/// Exact `1e-8` quote amount as dollars with four decimals, rounded half away.
pub(super) fn format_e8(value_e8: i128) -> String {
    let negative = value_e8 < 0;
    let q = (value_e8.unsigned_abs() + 5_000) / 10_000;
    let sign = if negative && q > 0 { "-" } else { "" };
    format!("{sign}{}.{:04}", q / 10_000, q % 10_000)
}

/// Lines of the cost block, or the error text. Plain text, so tests can read it.
pub(super) fn cost_lines(costs: &Result<Arc<CostBlock>, String>) -> Vec<String> {
    let block = match costs {
        Ok(block) => block,
        Err(err) => return vec![format!("Costs unavailable: {err}")],
    };
    if block.fills == 0 {
        return vec!["No fills yet".to_owned()];
    }
    let verdict = match block.difference_e8.cmp(&0) {
        std::cmp::Ordering::Greater => "passive fills saved",
        std::cmp::Ordering::Less => "passive fills cost",
        std::cmp::Ordering::Equal => "no difference",
    };
    let share = block.passive_fill_share_bps;
    vec![
        format!("Fees {}", format_e8(block.fees_e8)),
        format!("Funding {}", format_e8(block.funding_e8)),
        format!("Realised net (exact) {}", format_e8(block.net_e8)),
        format!(
            "If every fill was taker: net {}, difference {} ({verdict})",
            format_e8(block.taker_only_net_e8),
            format_e8(block.difference_e8)
        ),
        format!("Passive fills {}.{:02}%", share / 100, share % 100),
    ]
}

/// Fee and slippage rates a risk-sized order is assumed to pay. Both legs pay
/// the taker fee: the exit is a stop, and a crossing limit is a taker fill.
/// A resting limit has no entry slippage, as in the engine.
fn size_costs(config: &PaperConfig, kind: TicketOrderKind, crosses: bool) -> ExitCosts {
    let entry_slip_bps = match kind {
        TicketOrderKind::Limit if !crosses => 0,
        _ => config.slippage_bps,
    };
    ExitCosts {
        entry_fee_bps: config.taker_fee_bps,
        exit_fee_bps: config.taker_fee_bps,
        entry_slip_bps,
        exit_slip_bps: config.slippage_bps,
    }
}

/// Whether a limit sent now would fill at once. With no quote, assume it does.
fn limit_crosses(quote: Option<&PaperMarketQuote>, side: PaperOrderSide, limit: Price) -> bool {
    let Some(quote) = quote else {
        return true;
    };
    match side {
        PaperOrderSide::Buy => quote.ask.is_none_or(|ask| ask <= limit),
        PaperOrderSide::Sell => quote.bid.is_none_or(|bid| bid >= limit),
    }
}

// --- Parsing and formatting (exact decimal arithmetic) ---

/// Parses a non-negative decimal into an integer scaled by `10^decimals`.
/// Blank is `None`. Signs, exponents, separators, NaN and infinity are
/// rejected, as are more fractional digits than `decimals`.
pub fn parse_scaled(raw: &str, decimals: u32) -> Result<Option<i64>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if text.starts_with('-') {
        return Err(format!("must not be negative, got '{text}'"));
    }
    let mut parts = text.split('.');
    let whole = parts.next().unwrap_or_default();
    let frac = parts.next().unwrap_or_default();
    if parts.next().is_some() {
        return Err(format!("'{text}' is not a number"));
    }
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if (whole.is_empty() && frac.is_empty()) || !digits(whole) || !digits(frac) {
        return Err(format!("'{text}' is not a number"));
    }
    let places = decimals as usize;
    if frac.len() > places {
        return Err(format!("at most {decimals} decimal places, got '{text}'"));
    }
    let mut value: i64 = 0;
    let padding = std::iter::repeat_n(b'0', places - frac.len());
    for byte in whole.bytes().chain(frac.bytes()).chain(padding) {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(i64::from(byte - b'0')))
            .ok_or_else(|| format!("'{text}' is too large"))?;
    }
    Ok(Some(value))
}

/// Dollars with up to two decimals (an optional leading `$`) to cents.
pub fn parse_dollars(raw: &str) -> Result<Option<i64>, String> {
    let text = raw.trim();
    let Some(stripped) = text.strip_prefix('$') else {
        return parse_scaled(text, 2);
    };
    if stripped.trim().is_empty() {
        return Err("no amount after '$'".to_owned());
    }
    parse_scaled(stripped, 2)
}

/// Percent with up to two decimals (an optional trailing `%`) to basis points.
pub fn parse_percent_bps(raw: &str) -> Result<Option<u32>, String> {
    let text = raw.trim();
    let stripped = text.strip_suffix('%').unwrap_or(text);
    let Some(hundredths) = parse_scaled(stripped, 2)? else {
        return Ok(None);
    };
    match u32::try_from(hundredths) {
        Ok(bps) if (1..=10_000).contains(&bps) => Ok(Some(bps)),
        _ => Err(format!("must be above 0% and at most 100%, got '{text}'")),
    }
}

/// Quantity with up to eight decimals to atomic units.
pub fn parse_qty(raw: &str) -> Result<Option<Qty>, String> {
    Ok(parse_scaled(raw, 8)?.map(Qty::from_units))
}

/// Seconds with up to three decimals to milliseconds.
pub fn parse_seconds_ms(raw: &str) -> Result<Option<u64>, String> {
    Ok(parse_scaled(raw, 3)?.map(|ms| u64::try_from(ms).unwrap_or(0)))
}

/// Whole count, digits only.
pub fn parse_count(raw: &str) -> Result<Option<u32>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("must be a whole number, got '{text}'"));
    }
    text.parse::<u32>()
        .map(Some)
        .map_err(|_| format!("'{text}' is too large"))
}

/// Positive price from a decimal string; blank is `None`.
pub fn parse_price(raw: &str) -> Result<Option<Price>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let value: f64 = text
        .parse()
        .map_err(|_| format!("'{text}' is not a number"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("must be a positive price, got '{text}'"));
    }
    let price = Price::from_f64(value);
    if price.units <= 0 {
        return Err(format!("'{text}' is below one unit"));
    }
    Ok(Some(price))
}

/// `HH:MM` on the New York clock to minutes past midnight; blank is `None`.
pub fn parse_clock_minutes(raw: &str) -> Result<Option<u16>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let part = |digits: &str, max: u16| -> Option<u16> {
        let ok = (1..=2).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit());
        digits.parse::<u16>().ok().filter(|v| ok && *v < max)
    };
    let (hours, minutes) = text
        .split_once(':')
        .ok_or_else(|| format!("must be HH:MM, got '{text}'"))?;
    match (part(hours, 24), part(minutes, 60)) {
        (Some(h), Some(m)) => Ok(Some(h * 60 + m)),
        _ => Err(format!("must be HH:MM, 00-23 and 00-59, got '{text}'")),
    }
}

/// Minutes with up to three decimals to milliseconds; blank is `None`.
pub fn parse_pause_ms(raw: &str) -> Result<Option<u64>, String> {
    let Some(thousandths) = parse_scaled(raw, 3)? else {
        return Ok(None);
    };
    // One minute is 1 000 thousandths and 60 000 ms, so each thousandth is 60 ms.
    let ms = thousandths
        .checked_mul(60)
        .ok_or_else(|| format!("'{}' is too large", raw.trim()))?;
    Ok(Some(u64::try_from(ms).unwrap_or(0)))
}

/// Dollars from cents with thousands separators, for example `-$50.00`.
pub fn format_dollars(cents: i64) -> String {
    let sign = if cents < 0 { "-" } else { "" };
    let abs = cents.unsigned_abs();
    format!("{sign}${}.{:02}", group_thousands(abs / 100), abs % 100)
}

fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Basis points as a percent with two decimals, for example `0.10%`.
pub fn format_bps(bps: i64) -> String {
    let sign = if bps < 0 { "-" } else { "" };
    let abs = bps.unsigned_abs();
    format!("{sign}{}.{:02}%", abs / 100, abs % 100)
}

/// Quantity in atomic units as an exact decimal, trailing zeros trimmed.
pub fn format_qty_units(units: i64) -> String {
    let sign = if units < 0 { "-" } else { "" };
    let abs = units.unsigned_abs();
    let whole = abs / 100_000_000;
    let frac = format!("{:08}", abs % 100_000_000);
    let frac = frac.trim_end_matches('0');
    if frac.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{frac}")
    }
}

/// Plain decimal dollars (no `$`), used to fill the limit form.
fn plain_cents(cents: i64) -> String {
    format!("{}.{:02}", cents / 100, cents % 100)
}

/// Validated risk limits and the account caps that live beside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLimits {
    pub risk: RiskLimits,
    pub max_order_notional_cents: Option<i64>,
    pub max_position_qty: Option<Qty>,
}

/// Parses the whole form. Any bad field fails the whole form, and the error
/// names the field.
pub fn parse_limits(input: &LimitInputs) -> Result<ParsedLimits, String> {
    let named = |field: LimitField, err: String| format!("{}: {err}", field.label());
    let positive_cents = |field: LimitField| -> Result<Option<i64>, String> {
        match parse_dollars(input.get(field)).map_err(|e| named(field, e))? {
            Some(cents) if cents <= 0 => Err(named(field, "must be greater than $0.00".into())),
            other => Ok(other),
        }
    };
    let bps = |field: LimitField| -> Result<Option<u32>, String> {
        parse_percent_bps(input.get(field)).map_err(|e| named(field, e))
    };
    let count = |field: LimitField| -> Result<Option<u32>, String> {
        match parse_count(input.get(field)).map_err(|e| named(field, e))? {
            Some(0) => Err(named(field, "must be at least 1".into())),
            other => Ok(other),
        }
    };
    let millis = |field: LimitField| -> Result<Option<u64>, String> {
        match parse_seconds_ms(input.get(field)).map_err(|e| named(field, e))? {
            Some(0) => Err(named(field, "must be greater than 0 s".into())),
            other => Ok(other),
        }
    };
    let pause = |field: LimitField| -> Result<Option<u64>, String> {
        match parse_pause_ms(input.get(field)).map_err(|e| named(field, e))? {
            Some(0) => Err(named(field, "must be greater than 0 min".into())),
            other => Ok(other),
        }
    };
    let clock = |field: LimitField| -> Result<Option<u16>, String> {
        parse_clock_minutes(input.get(field)).map_err(|e| named(field, e))
    };
    let trading_hours = match (clock(LimitField::HoursStart)?, clock(LimitField::HoursEnd)?) {
        (None, None) => None,
        (Some(start_min), Some(end_min)) if start_min == end_min => {
            return Err(named(
                LimitField::HoursEnd,
                "must differ from the start time".into(),
            ));
        }
        (Some(start_min), Some(end_min)) => Some(TradingHours { start_min, end_min }),
        (Some(_), None) => {
            return Err(named(
                LimitField::HoursEnd,
                "set both trading hours or neither".into(),
            ));
        }
        (None, Some(_)) => {
            return Err(named(
                LimitField::HoursStart,
                "set both trading hours or neither".into(),
            ));
        }
    };

    let risk = RiskLimits {
        max_daily_loss_cents: positive_cents(LimitField::DailyLoss)?,
        max_daily_profit_cents: positive_cents(LimitField::DailyProfit)?,
        max_trailing_loss_cents: positive_cents(LimitField::TrailingLoss)?,
        max_drawdown_bps: bps(LimitField::Drawdown)?,
        max_position_loss_cents: positive_cents(LimitField::PositionLoss)?,
        max_position_profit_cents: positive_cents(LimitField::PositionProfit)?,
        position_pause_ms: pause(LimitField::PositionPause)?,
        trading_hours,
        flatten_on_lock: input.flatten_on_lock,
        max_open_positions: count(LimitField::OpenPositions)?,
        max_gross_exposure_cents: positive_cents(LimitField::Exposure)?,
        max_symbol_exposure_cents: positive_cents(LimitField::PerSymbol)?,
        max_risk_per_trade_bps: bps(LimitField::RiskPerTrade)?,
        max_quote_age_ms: millis(LimitField::QuoteAge)?,
        duplicate_window_ms: millis(LimitField::DuplicateWindow)?,
        require_displayed_liquidity: input.require_liquidity,
    };
    risk.validate().map_err(|e| format!("Limits: {e}"))?;

    let max_order_notional_cents = positive_cents(LimitField::Order)?;
    let max_position_qty = match parse_qty(input.get(LimitField::PositionQty))
        .map_err(|e| named(LimitField::PositionQty, e))?
    {
        Some(qty) if qty.units <= 0 => {
            return Err(named(LimitField::PositionQty, "must be positive".into()));
        }
        other => other,
    };
    Ok(ParsedLimits {
        risk,
        max_order_notional_cents,
        max_position_qty,
    })
}

/// Form text for the limits currently set on `engine`.
fn limit_inputs_from(engine: &PaperEngine) -> LimitInputs {
    let config = engine.config();
    let risk = &config.risk;
    let count = |n: Option<u32>| n.map(|n| n.to_string()).unwrap_or_default();
    let cents = |c: Option<i64>| c.map(plain_cents).unwrap_or_default();
    let bps = |b: Option<u32>| {
        b.map(|b| format!("{}.{:02}", b / 100, b % 100))
            .unwrap_or_default()
    };
    let ms = |m: Option<u64>| {
        m.map(|m| format!("{}.{:03}", m / 1000, m % 1000))
            .unwrap_or_default()
    };
    // Minutes with three decimals, from milliseconds.
    let minutes = |m: Option<u64>| {
        m.map(|m| {
            let thousandths = m / 60;
            format!("{}.{:03}", thousandths / 1000, thousandths % 1000)
        })
        .unwrap_or_default()
    };
    let (hours_start, hours_end) = match risk.trading_hours {
        Some(hours) => (
            format_clock_minutes(hours.start_min),
            format_clock_minutes(hours.end_min),
        ),
        None => (String::new(), String::new()),
    };
    LimitInputs {
        max_daily_loss: cents(risk.max_daily_loss_cents),
        max_daily_profit: cents(risk.max_daily_profit_cents),
        max_trailing_loss: cents(risk.max_trailing_loss_cents),
        max_drawdown: bps(risk.max_drawdown_bps),
        position_loss: cents(risk.max_position_loss_cents),
        position_profit: cents(risk.max_position_profit_cents),
        position_pause: minutes(risk.position_pause_ms),
        hours_start,
        hours_end,
        flatten_on_lock: risk.flatten_on_lock,
        max_open_positions: count(risk.max_open_positions),
        max_exposure: cents(risk.max_gross_exposure_cents),
        max_per_symbol: cents(risk.max_symbol_exposure_cents),
        max_order: cents(config.max_order_notional_cents),
        max_position_qty: config
            .max_position_abs_qty
            .map(|q| format_qty_units(q.units))
            .unwrap_or_default(),
        max_risk_per_trade: bps(risk.max_risk_per_trade_bps),
        max_quote_age: ms(risk.max_quote_age_ms),
        duplicate_window: ms(risk.duplicate_window_ms),
        require_liquidity: risk.require_displayed_liquidity,
    }
}

/// The state word that opens the risk section, from the locks active at `as_of`.
pub fn risk_state_line(status: &RiskStatus, as_of: UnixMs) -> String {
    if status.locks.iter().any(|lock| lock.until.is_none()) {
        return "Locked".to_owned();
    }
    if let Some(resumes) = status.locks.iter().filter_map(|lock| lock.until).max() {
        let left_ms = resumes.as_u64().saturating_sub(as_of.as_u64());
        return format!("Paused, resumes in {}", countdown(left_ms));
    }
    if status.outside_trading_hours {
        return "Outside trading hours".to_owned();
    }
    "Trading".to_owned()
}

/// Time left as `1h 05m`, `4m 32s` or `45s`, rounded up to the second.
fn countdown(ms: u64) -> String {
    let secs = ms.div_ceil(1_000);
    if secs >= 3_600 {
        format!("{}h {:02}m", secs / 3_600, secs % 3_600 / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// One line of account risk figures, in dollars.
pub fn risk_status_line(status: &RiskStatus, limits: &RiskLimits) -> String {
    let today = match (limits.max_daily_loss_cents, status.daily_loss_left_cents) {
        (Some(limit), Some(left)) => format!(
            "Today {} (limit {}, {} left)",
            format_dollars(status.daily_pnl_cents),
            format_dollars(limit),
            format_dollars(left)
        ),
        _ => format!(
            "Today {} (no daily limit)",
            format_dollars(status.daily_pnl_cents)
        ),
    };
    format!(
        "Equity {} · {} · Drawdown {} · Open {} · Exposure {}",
        format_dollars(status.equity_cents),
        today,
        format_bps(i64::from(status.drawdown_bps)),
        status.open_positions,
        format_dollars(status.gross_exposure_cents),
    )
}

fn lock_line(lock: &data::paper::RiskLock) -> String {
    let reason = match lock.reason {
        RiskLockReason::DailyLoss => "Daily loss lock",
        RiskLockReason::DailyProfit => "Daily profit lock",
        RiskLockReason::TrailingLoss => "Trailing loss lock",
        RiskLockReason::Drawdown => "Drawdown lock",
        RiskLockReason::PositionLimit => "Position limit pause",
        RiskLockReason::Manual => "Kill switch",
    };
    let until = match lock.until {
        Some(until) => until
            .format_utc("until %Y-%m-%d %H:%M UTC")
            .unwrap_or_else(|| "until an unknown time".to_owned()),
        None => "until cleared".to_owned(),
    };
    format!("LOCK {reason}: {} · {until}", lock.detail)
}

fn utc_minute(time: UnixMs) -> String {
    time.format_utc("%Y-%m-%d %H:%M")
        .unwrap_or_else(|| "?".to_owned())
}

fn pct_from_bps(bps: i64) -> String {
    format!("{}.{:02}%", bps / 100, bps % 100)
}

fn profit_factor_text(milli: Option<i64>) -> String {
    match milli {
        Some(m) => format!("{}.{:03}", m / 1000, m % 1000),
        None => "n/a".to_owned(),
    }
}

fn write_csv(path: &std::path::Path, csv: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, csv).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

// --- Journal computation (runs only when the cache key changes) ---

fn compute_journal(engine: &PaperEngine, key: JournalKey) -> JournalCache {
    let ledger = engine.ledger();
    let mut episodes = episodes_with_strategy(engine);
    engine
        .companion()
        .annotations
        .apply_setup_overrides(&mut episodes);
    let initial_cash = engine.config().initial_cash_cents;
    let equity = equity_curve(ledger, initial_cash);
    let overall = stats(&episodes);
    let groups: Vec<(String, PerformanceStats)> = match key.grouping {
        Grouping::All => Vec::new(),
        Grouping::Setup => stats_by_setup(&episodes).into_iter().collect(),
        Grouping::Instrument => stats_by_instrument(&episodes).into_iter().collect(),
        Grouping::Hour => stats_by_session_hour_utc(&episodes)
            .into_iter()
            .filter(|(_, s)| s.trade_count > 0)
            .collect(),
    };

    let mut newest: Vec<&TradeEpisode> = episodes.iter().collect();
    newest.sort_by(|a, b| {
        b.open_time
            .as_u64()
            .cmp(&a.open_time.as_u64())
            .then(b.open_ledger_index.cmp(&a.open_ledger_index))
    });
    let trade_total = newest.len();
    let trades = newest
        .into_iter()
        .take(MAX_TRADE_ROWS)
        .map(|episode| TradeRow {
            index: episode.open_ledger_index,
            line: trade_line(engine, episode),
        })
        .collect();

    JournalCache {
        key,
        max_drawdown_cents: max_drawdown_cents(&equity),
        max_drawdown_bps: max_drawdown_bps(&equity),
        episodes,
        equity,
        overall,
        groups,
        trades,
        trade_total,
    }
}

fn trade_line(engine: &PaperEngine, episode: &TradeEpisode) -> String {
    let index = episode.open_ledger_index;
    let side = match episode.side {
        PaperPositionSide::Long => "long",
        PaperPositionSide::Short => "short",
        PaperPositionSide::Flat => "flat",
    };
    let (exit, net) = match (episode.close_time, episode.avg_exit_price) {
        (Some(_), Some(price)) => (
            price.to_f64().to_string(),
            format_dollars(episode.net_pnl_cents),
        ),
        _ => ("open".to_owned(), "open".to_owned()),
    };
    let (mae, mfe) = match engine.companion().excursions.get(&index) {
        Some(range) => {
            let excursion = excursion_for(episode, range);
            (
                format_dollars(excursion.mae_cents),
                format_dollars(excursion.mfe_cents),
            )
        }
        None => ("n/a".to_owned(), "n/a".to_owned()),
    };
    let notes = engine.companion().annotations.get(index);
    let mistakes = notes
        .map(|n| n.mistake_tags.join(", "))
        .filter(|tags| !tags.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    let setup = episode.setup.as_deref().unwrap_or(UNTAGGED_SETUP);
    let funding = match episode.funding_cents {
        0 => String::new(),
        cents => format!(" (after {})", super::orders::funding_text(cents)),
    };
    format!(
        "{} {} {side} qty {} in {} out {exit} net {net}{funding} MAE {mae} MFE {mfe} setup {setup} mistakes {mistakes}",
        utc_minute(episode.open_time),
        episode.instrument,
        format_qty_units(episode.entry_qty.units),
        episode.avg_entry_price.to_f64(),
    )
}

/// Equity curve drawn as one polyline; no labels, so nothing overlaps.
struct EquityCurve {
    cache: Arc<JournalCache>,
}

impl<M> canvas::Program<M> for EquityCurve {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let points = &self.cache.equity;
        if points.len() < 2 || bounds.width <= 0.0 || bounds.height <= 0.0 {
            return Vec::new();
        }
        let (low, high) = points
            .iter()
            .fold((i64::MAX, i64::MIN), |(lo, hi), &(_, v)| {
                (lo.min(v), hi.max(v))
            });
        let span = high.saturating_sub(low).max(1) as f32;
        let steps = (points.len() - 1) as f32;
        let mut builder = canvas::path::Builder::new();
        for (i, &(_, value)) in points.iter().enumerate() {
            let x = bounds.width * i as f32 / steps;
            let y = 2.0 + (bounds.height - 4.0) * (1.0 - value.saturating_sub(low) as f32 / span);
            if i == 0 {
                builder.move_to(Point::new(x, y));
            } else {
                builder.line_to(Point::new(x, y));
            }
        }
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        frame.stroke(
            &builder.build(),
            canvas::Stroke::default()
                .with_color(theme.extended_palette().primary.strong.color)
                .with_width(1.5),
        );
        vec![frame.into_geometry()]
    }
}

fn wrap(message: Message) -> DashboardMessage {
    DashboardMessage::PaperDesk(message)
}

fn action(label: &'static str, message: Message) -> Element<'static, DashboardMessage> {
    button(text(label).size(style::text_size::SMALL))
        .on_press(wrap(message))
        .into()
}

fn left_open_error(left_open: &[String]) -> Result<(), String> {
    if left_open.is_empty() {
        return Ok(());
    }
    Err(format!(
        "still open: {}. Open a chart for each and flatten again",
        left_open.join("; ")
    ))
}

impl Dashboard {
    /// Routes one desk message. The paper session's error line shows the
    /// latest result; on error, inputs are left as the user typed them.
    pub(super) fn paper_desk_update(&mut self, message: Message) {
        let result = match message {
            Message::StopChanged(value) => {
                self.paper.desk.stop_input = value;
                Ok(())
            }
            Message::TargetChanged(value) => {
                self.paper.desk.target_input = value;
                Ok(())
            }
            Message::SetupChanged(value) => {
                self.paper.desk.setup_input = value;
                Ok(())
            }
            Message::RiskPctChanged(value) => {
                self.paper.desk.risk_pct_input = value;
                Ok(())
            }
            Message::SizeFromRisk => {
                self.with_practice_run_at_replay_time(Self::desk_size_from_risk)
            }
            Message::ClosePosition(instrument) => self.desk_close_position(instrument),
            Message::NewPracticeAccount => {
                self.restart_practice_account();
                Ok(())
            }
            Message::CancelAll => self.desk_cancel_all(),
            Message::FlattenAll => self.desk_flatten_all(),
            Message::KillSwitch => self.desk_kill_switch(),
            Message::ResumeManual => self.desk_clear_lock(RiskLockReason::Manual),
            Message::ClearDrawdownLock => self.desk_clear_lock(RiskLockReason::Drawdown),
            Message::ToggleLimits => self.desk_toggle_limits(),
            Message::LimitChanged(field, value) => {
                self.paper.desk.limits.set(field, value);
                Ok(())
            }
            Message::RequireLiquidityToggled(value) => {
                self.paper.desk.limits.require_liquidity = value;
                Ok(())
            }
            Message::FlattenOnLockToggled(value) => {
                self.paper.desk.limits.flatten_on_lock = value;
                Ok(())
            }
            Message::ApplyLimits => self.desk_apply_limits(false),
            Message::ApplyAndFreezeLimits => self.desk_apply_limits(true),
            Message::SelectTrade(index) => self.desk_select_trade(index),
            Message::GroupingChanged(grouping) => {
                self.paper.desk.grouping = grouping;
                Ok(())
            }
            Message::EntryReasonChanged(value) => {
                self.paper.desk.entry_reason_input = value;
                Ok(())
            }
            Message::ExitReasonChanged(value) => {
                self.paper.desk.exit_reason_input = value;
                Ok(())
            }
            Message::TradeSetupChanged(value) => {
                self.paper.desk.trade_setup_input = value;
                Ok(())
            }
            Message::MistakeChanged(value) => {
                self.paper.desk.mistake_input = value;
                Ok(())
            }
            Message::AddMistakeTag => self.desk_add_mistake(),
            Message::SaveTradeNote => self.desk_save_note(),
            Message::ExportTradesCsv => self.desk_export_trades(),
        };
        match result {
            Ok(()) => self.paper.clear_error(),
            Err(err) => self.paper.set_error(err),
        }
    }

    /// Action time: the shared paper clock, never behind the engine clock.
    fn desk_time(&self) -> Result<UnixMs, String> {
        let engine = self
            .paper
            .engine()
            .ok_or_else(|| "paper session not started".to_string())?;
        Ok(self.paper_action_time().max(engine.clock()))
    }

    /// Provenance after an action that can fill or cancel: links new fills to
    /// the scanner zone of `instrument` (when given) and the replay position,
    /// then refreshes the chart markers.
    fn desk_after_action(&mut self, instrument: Option<InstrumentId>) {
        let as_of = self.paper_action_time();
        let scanner = instrument.and_then(|id| self.paper_scanner_snapshot(id));
        let replay = if self.replay_session().is_active() {
            let snapshot = self
                .replay_session()
                .player()
                .map(ReplayPlayer::snapshot)
                .or_else(|| self.replay_session().snapshot().cloned());
            Some(match snapshot {
                Some(snap) => ReplayPosition::from_snapshot(&snap),
                None => ReplayPosition::from_clock(as_of),
            })
        } else {
            None
        };
        self.paper
            .observe_new_fills_with_position(scanner.as_ref(), replay);
        self.push_paper_markers_to_charts();
    }

    /// Closes every open position that has a current price. Returns how many
    /// closing orders were placed and why the others were left open.
    fn desk_close_all(&mut self, as_of: UnixMs) -> Result<(usize, Vec<String>), String> {
        let open: Vec<InstrumentId> = self
            .paper
            .live_positions()
            .iter()
            .filter(|p| p.signed_qty_units != 0)
            .map(|p| p.instrument)
            .collect();
        let mut left_open = Vec::new();
        let mut priced = Vec::new();
        for instrument in open {
            match self.paper.stale_price(instrument, as_of) {
                Some(reason) => left_open.push(reason),
                None => priced.push(instrument),
            }
        }
        let engine = self.paper.engine_mut()?;
        if left_open.is_empty() {
            let closed = engine.flatten_all(as_of).map_err(|e| e.to_string())?;
            return Ok((closed, left_open));
        }
        engine.cancel_all_orders(as_of);
        for instrument in &priced {
            engine
                .close_position(*instrument, as_of, Some("flatten".to_owned()))
                .map_err(|e| e.to_string())?;
        }
        Ok((priced.len(), left_open))
    }

    pub(super) fn desk_journal(&self) -> Result<Arc<JournalCache>, String> {
        let engine = self
            .paper
            .engine()
            .ok_or_else(|| "paper session not started".to_string())?;
        Ok(self.paper.desk.journal(engine))
    }

    fn desk_size_from_risk(&mut self) -> Result<(), String> {
        self.sync_ticket_symbol();
        let ticker = self
            .paper_ticket_instrument()
            .ok_or("no instrument selected for the paper ticket")?;
        let risk_bps = parse_percent_bps(&self.paper.desk.risk_pct_input)?
            .ok_or("enter Risk % to size the order")?;
        let stop =
            parse_price(&self.paper.desk.stop_input)?.ok_or("enter a Stop to size the order")?;
        let kind = self.paper.kind();
        let side = self.paper.side();
        let price_input = self.paper.price_input().to_owned();
        if !self.replay_session().is_active() {
            let scanner = self.paper_scanner_snapshot(ticker.instrument_id());
            self.seed_paper_quote_from_charts(ticker, scanner.as_ref(), None);
        }
        let now = self.desk_time()?;
        if kind == TicketOrderKind::Market
            && let Some(reason) = self.paper.stale_price(ticker.instrument_id(), now)
        {
            return Err(reason);
        }
        let engine = self.paper.engine().ok_or("paper session not started")?;
        let entry = match kind {
            TicketOrderKind::Market => engine
                .market_marks()
                .get(&ticker.instrument_id())
                .map(|quote| {
                    // A market order pays the far side of the book, not the mark.
                    let far = match side {
                        PaperOrderSide::Buy => quote.ask,
                        PaperOrderSide::Sell => quote.bid,
                    };
                    far.unwrap_or(quote.mark)
                })
                .ok_or("no mark price for the instrument yet")?,
            TicketOrderKind::Limit | TicketOrderKind::StopMarket => {
                parse_price(&price_input)?.ok_or("enter a Price to size a limit or stop order")?
            }
        };
        let equity = engine.live_summary().equity_cents;
        let lot = Qty::from_units(Qty::min_qty_units(ticker.min_qty));
        let crosses = kind == TicketOrderKind::Limit
            && limit_crosses(
                engine.market_marks().get(&ticker.instrument_id()),
                side,
                entry,
            );
        let costs = size_costs(engine.config(), kind, crosses);
        let qty = risk_based_qty(
            equity,
            risk_bps,
            side,
            entry,
            stop,
            ticker.contract_size.map(|size| size.as_f64()),
            Some(lot),
            costs,
        )?;
        self.paper.set_qty_input(format_qty_units(qty.units));
        self.paper.desk.status = Some(format!(
            "Size set to {} (risk {} of equity, fees and slippage included)",
            format_qty_units(qty.units),
            format_bps(i64::from(risk_bps))
        ));
        Ok(())
    }

    fn desk_close_position(&mut self, instrument: InstrumentId) -> Result<(), String> {
        let as_of = self.desk_time()?;
        if let Some(reason) = self.paper.stale_price(instrument, as_of) {
            return Err(format!("{reason}; open a chart for it before closing"));
        }
        let placed = self
            .paper
            .engine_mut()?
            .close_position(instrument, as_of, None)
            .map_err(|e| e.to_string());
        self.desk_after_action(Some(instrument));
        let order_id = placed?;
        if let Some(reason) = self.paper.rejection_reason(order_id) {
            return Err(reason);
        }
        self.paper.desk.status = Some(format!("Close order #{order_id} submitted"));
        Ok(())
    }

    fn desk_cancel_all(&mut self) -> Result<(), String> {
        let as_of = self.desk_time()?;
        let cancelled = self.paper.engine_mut()?.cancel_all_orders(as_of);
        self.desk_after_action(None);
        self.paper.desk.status = Some(format!("Cancelled {cancelled} working orders"));
        Ok(())
    }

    fn desk_flatten_all(&mut self) -> Result<(), String> {
        let as_of = self.desk_time()?;
        let result = self.desk_close_all(as_of);
        self.paper.mark_edited();
        self.desk_after_action(None);
        let (closed, left_open) = result?;
        self.paper.desk.status = Some(format!("Flatten: {closed} closing orders submitted"));
        left_open_error(&left_open)
    }

    fn desk_kill_switch(&mut self) -> Result<(), String> {
        let as_of = self.desk_time()?;
        let engine = self.paper.engine_mut()?;
        let cancelled = engine.engage_kill_switch(as_of);
        let flattened = self.desk_close_all(as_of);
        self.paper.mark_edited();
        self.desk_after_action(None);
        let (closed, left_open) = flattened?;
        self.paper.desk.status = Some(format!(
            "Kill switch engaged: {cancelled} working orders cancelled, {closed} closing orders submitted"
        ));
        left_open_error(&left_open)
    }

    fn desk_clear_lock(&mut self, reason: RiskLockReason) -> Result<(), String> {
        let as_of = self.desk_time()?;
        self.paper
            .engine_mut()?
            .clear_lock(reason, as_of)
            .map_err(|e| e.to_string())?;
        self.paper.mark_edited();
        self.desk_after_action(None);
        self.paper.desk.status = Some(match reason {
            RiskLockReason::Manual => "Kill switch cleared".to_owned(),
            RiskLockReason::Drawdown => "Drawdown lock cleared; peak equity rebased".to_owned(),
            RiskLockReason::DailyLoss => "Daily loss lock cleared".to_owned(),
            RiskLockReason::DailyProfit => "Daily profit lock cleared".to_owned(),
            RiskLockReason::TrailingLoss => "Trailing loss lock cleared".to_owned(),
            RiskLockReason::PositionLimit => "Position limit pause cleared".to_owned(),
        });
        Ok(())
    }

    fn desk_toggle_limits(&mut self) -> Result<(), String> {
        let open = !self.paper.desk.limits_open;
        if open {
            let inputs = limit_inputs_from(self.paper.engine().ok_or("paper session not started")?);
            self.paper.desk.limits = inputs;
        }
        self.paper.desk.limits_open = open;
        Ok(())
    }

    /// Applies the whole form or nothing: the change is staged on a copy of
    /// the engine and swapped in only when every field is valid.
    /// With `freeze`, the applied limits are then locked until the next UTC
    /// midnight, in the same staged copy.
    fn desk_apply_limits(&mut self, freeze: bool) -> Result<(), String> {
        let parsed = parse_limits(&self.paper.desk.limits)?;
        if freeze
            && parsed.risk.is_unset()
            && parsed.max_order_notional_cents.is_none()
            && parsed.max_position_qty.is_none()
        {
            return Err("set at least one limit before locking them".to_owned());
        }
        let engine = self.paper.engine_mut()?;
        let mut staged = engine.clone();
        staged
            .set_risk_limits(parsed.risk)
            .map_err(|e| e.to_string())?;
        staged
            .set_max_order_notional_cents(parsed.max_order_notional_cents)
            .map_err(|e| e.to_string())?;
        staged
            .set_max_position_abs_qty(parsed.max_position_qty)
            .map_err(|e| e.to_string())?;
        if freeze {
            staged.freeze_risk_limits();
        }
        *engine = staged;
        self.paper.mark_edited();
        self.desk_after_action(None);
        self.paper.desk.status = Some(if freeze {
            "Risk limits applied and locked until the next session".to_owned()
        } else {
            "Risk limits applied".to_owned()
        });
        Ok(())
    }

    fn desk_select_trade(&mut self, index: u64) -> Result<(), String> {
        let cache = self.desk_journal()?;
        if !cache.episodes.iter().any(|e| e.open_ledger_index == index) {
            return Err(format!("trade #{index} not found in the journal"));
        }
        let notes = self
            .paper
            .engine()
            .and_then(|engine| engine.companion().annotations.get(index).cloned())
            .unwrap_or_default();
        let desk = &mut self.paper.desk;
        desk.selected_trade = Some(index);
        desk.entry_reason_input = notes.entry_reason.unwrap_or_default();
        desk.exit_reason_input = notes.exit_reason.unwrap_or_default();
        desk.trade_setup_input = notes.setup_override.unwrap_or_default();
        desk.mistake_input.clear();
        let dir = self.trade_snapshot_dir();
        self.select_trade_chart(index, dir.as_deref());
        Ok(())
    }

    fn selected_trade_index(&self) -> Result<u64, String> {
        self.paper
            .desk
            .selected_trade
            .ok_or_else(|| "select a trade first".to_owned())
    }

    fn desk_save_note(&mut self) -> Result<(), String> {
        let index = self.selected_trade_index()?;
        let entry = self.paper.desk.entry_reason_input.trim().to_owned();
        let exit = self.paper.desk.exit_reason_input.trim().to_owned();
        let setup = self.paper.desk.trade_setup_input.trim().to_owned();
        let engine = self.paper.engine_mut()?;
        let notes = engine.annotations_mut();
        if entry.is_empty() {
            notes.episodes.entry(index).or_default().entry_reason = None;
        } else {
            notes.set_entry_reason(index, entry);
        }
        if exit.is_empty() {
            notes.episodes.entry(index).or_default().exit_reason = None;
        } else {
            notes.set_exit_reason(index, exit);
        }
        notes.set_setup_override(index, (!setup.is_empty()).then_some(setup));
        self.paper.desk.note_edits += 1;
        self.paper.mark_edited();
        self.paper.desk.status = Some(format!("Note saved for trade #{index}"));
        Ok(())
    }

    fn desk_add_mistake(&mut self) -> Result<(), String> {
        let index = self.selected_trade_index()?;
        let tag = self.paper.desk.mistake_input.trim().to_owned();
        if tag.is_empty() {
            return Err("enter a mistake tag to add".to_owned());
        }
        self.paper
            .engine_mut()?
            .annotations_mut()
            .add_mistake_tag(index, tag);
        self.paper.desk.mistake_input.clear();
        self.paper.desk.note_edits += 1;
        self.paper.mark_edited();
        self.paper.desk.status = Some(format!("Mistake tag added to trade #{index}"));
        Ok(())
    }

    fn desk_export_trades(&mut self) -> Result<(), String> {
        let cache = self.desk_journal()?;
        let csv = export_episodes_csv(&cache.episodes);
        let name = format!("paper-trades-{}.csv", UnixMs::now().as_u64());
        let path = data::data_path(Some(&name));
        write_csv(&path, &csv)?;
        self.paper.desk.status = Some(format!("Trades CSV written to {}", path.display()));
        Ok(())
    }

    /// Write the fill journal to a CSV file. It also stays on screen.
    pub(super) fn export_paper_journal(&mut self) -> Result<(), String> {
        let csv = self.paper.export_validated_journal_csv()?;
        let name = format!("paper-journal-{}.csv", UnixMs::now().as_u64());
        let path = data::data_path(Some(&name));
        write_csv(&path, &csv)?;
        self.paper.desk.status = Some(format!("Journal CSV written to {}", path.display()));
        Ok(())
    }

    // --- Views ---

    /// Risk section: status, locks, kill switch and the collapsible limits form.
    pub(super) fn paper_desk_risk_view(&self) -> Element<'_, DashboardMessage> {
        let Some(engine) = self.paper.engine() else {
            return column![].into();
        };
        let status = engine.risk_status();
        let desk = &self.paper.desk;
        let mut section = column![
            text(risk_state_line(&status, engine.clock())).size(style::text_size::SMALL),
            text(risk_status_line(&status, &engine.config().risk)).size(style::text_size::SMALL),
        ]
        .spacing(4);
        for lock in &status.locks {
            section = section.push(text(lock_line(lock)).size(style::text_size::SMALL));
        }
        let mut actions = row![
            action("Cancel all", Message::CancelAll),
            action("Flatten all", Message::FlattenAll),
            action("Kill switch", Message::KillSwitch),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        if status
            .locks
            .iter()
            .any(|lock| lock.reason == RiskLockReason::Manual)
        {
            actions = actions.push(action("Resume", Message::ResumeManual));
        }
        if status
            .locks
            .iter()
            .any(|lock| lock.reason == RiskLockReason::Drawdown)
        {
            actions = actions.push(action("Clear drawdown lock", Message::ClearDrawdownLock));
        }
        if !self.paper.is_live_account() {
            actions = actions.push(action("New practice account", Message::NewPracticeAccount));
        }
        let toggle = if desk.limits_open {
            "Hide risk limits"
        } else {
            "Risk limits"
        };
        actions = actions.push(action(toggle, Message::ToggleLimits));
        section = section.push(actions);
        if let Some(status_line) = &desk.status {
            section = section.push(text(status_line.clone()).size(style::text_size::SMALL));
        }
        if desk.limits_open {
            section = section.push(self.paper_desk_limits_form(status.limits_frozen_until));
        }
        section.into()
    }

    /// The grouped limit form, then its buttons. While the limits are frozen
    /// the inputs are read-only and both buttons are disabled.
    fn paper_desk_limits_form(&self, frozen: Option<UnixMs>) -> Element<'_, DashboardMessage> {
        let limits = &self.paper.desk.limits;
        let editable = frozen.is_none();
        // One column per group, side by side, so the whole form is in view.
        let mut groups = row![].spacing(20);
        for (title, fields) in LIMIT_GROUPS {
            let mut form = column![text(title).size(style::text_size::BODY)]
                .spacing(4)
                .width(Length::Fixed(270.0));
            for &field in fields {
                let input = text_input("off", limits.get(field))
                    .size(style::text_size::SMALL)
                    .width(Length::Fixed(100.0));
                let input = if editable {
                    input.on_input(move |value| wrap(Message::LimitChanged(field, value)))
                } else {
                    input
                };
                form = form.push(
                    row![
                        text(field.label())
                            .size(style::text_size::SMALL)
                            .width(Length::Fixed(164.0)),
                        input,
                    ]
                    .align_y(Alignment::Center)
                    .spacing(6),
                );
            }
            if title == "Daily limits" {
                let flatten = checkbox(limits.flatten_on_lock)
                    .label("Close positions when a daily limit is hit")
                    .size(style::text_size::SMALL);
                let flatten = if editable {
                    flatten.on_toggle(|value| wrap(Message::FlattenOnLockToggled(value)))
                } else {
                    flatten
                };
                form = form.push(flatten);
            }
            if title == "Order checks" {
                let liquidity = checkbox(limits.require_liquidity)
                    .label("Require displayed liquidity")
                    .size(style::text_size::SMALL);
                let liquidity = if editable {
                    liquidity.on_toggle(|value| wrap(Message::RequireLiquidityToggled(value)))
                } else {
                    liquidity
                };
                form = form.push(liquidity);
            }
            groups = groups.push(form);
        }

        let apply = |label: &'static str, message: Message| -> Element<'static, DashboardMessage> {
            if editable {
                action(label, message)
            } else {
                button(text(label).size(style::text_size::SMALL)).into()
            }
        };
        let buttons = row![
            apply("Apply limits", Message::ApplyLimits),
            apply(
                "Apply and lock until next session",
                Message::ApplyAndFreezeLimits
            ),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        let mut body = column![buttons].spacing(8);
        if let Some(until) = frozen {
            body = body.push(
                text(format!("Limits locked until {} UTC", utc_minute(until)))
                    .size(style::text_size::SMALL),
            );
        }
        body.push(groups.wrap().vertical_spacing(10)).into()
    }

    /// Stop, target, setup and risk % inputs with the Size button.
    pub(super) fn paper_desk_ticket_inputs(&self) -> Element<'_, DashboardMessage> {
        let desk = &self.paper.desk;
        row![
            text("Bracket and size").size(style::text_size::SMALL),
            text_input("Stop", &desk.stop_input)
                .on_input(|value| wrap(Message::StopChanged(value)))
                .size(style::text_size::SMALL)
                .width(Length::Fixed(100.0)),
            text_input("Target", &desk.target_input)
                .on_input(|value| wrap(Message::TargetChanged(value)))
                .size(style::text_size::SMALL)
                .width(Length::Fixed(100.0)),
            text_input("Setup", &desk.setup_input)
                .on_input(|value| wrap(Message::SetupChanged(value)))
                .size(style::text_size::SMALL)
                .width(Length::Fixed(140.0)),
            text_input("Risk %", &desk.risk_pct_input)
                .on_input(|value| wrap(Message::RiskPctChanged(value)))
                .size(style::text_size::SMALL)
                .width(Length::Fixed(80.0)),
            action("Size", Message::SizeFromRisk),
        ]
        .align_y(Alignment::Center)
        .spacing(6)
        .into()
    }

    /// Exact fee, funding and passive-fill totals, from the cached cost block.
    fn paper_desk_costs_view(&self) -> Element<'_, DashboardMessage> {
        let Some(engine) = self.paper.engine() else {
            return column![].into();
        };
        let costs = self.paper.desk.costs(engine);
        let mut block = column![text("Costs (exact)").size(style::text_size::SMALL)].spacing(2);
        for line in cost_lines(&costs) {
            block = block.push(text(line).size(style::text_size::TINY));
        }
        block.into()
    }

    /// Journal performance, equity curve, trade list and note editor.
    pub(super) fn paper_desk_journal_view(&self) -> Element<'_, DashboardMessage> {
        let costs = self.paper_desk_costs_view();
        let Ok(cache) = self.desk_journal() else {
            return column![costs].into();
        };
        let desk = &self.paper.desk;
        let s = &cache.overall;
        let mut section = column![
            costs,
            text("Performance (closed trades, net of fees and funding)")
                .size(style::text_size::SMALL)
        ]
        .spacing(4);

        let mut grouping_row = row![].spacing(6).align_y(Alignment::Center);
        for grouping in Grouping::ALL {
            let selected = desk.grouping == grouping;
            grouping_row = grouping_row.push(
                button(text(grouping.label()).size(style::text_size::SMALL))
                    .style(move |theme, status| style::button::menu_body(theme, status, selected))
                    .on_press(wrap(Message::GroupingChanged(grouping))),
            );
        }
        section = section.push(grouping_row);

        section = section.push(
            text(format!(
                "Trades {} · Win rate {} · Net P&L {} · Profit factor {} · Expectancy {}",
                s.trade_count,
                pct_from_bps(s.win_rate_bps),
                format_dollars(s.net_pnl),
                profit_factor_text(s.profit_factor_milli),
                format_dollars(s.expectancy_cents),
            ))
            .size(style::text_size::SMALL),
        );
        section = section.push(
            text(format!(
                "Avg win {} · Avg loss {} · Max drawdown {} ({}) · Longest losing streak {}",
                format_dollars(s.avg_win),
                format_dollars(s.avg_loss),
                format_dollars(cache.max_drawdown_cents),
                pct_from_bps(cache.max_drawdown_bps),
                s.max_consecutive_losses,
            ))
            .size(style::text_size::SMALL),
        );
        for (name, group) in &cache.groups {
            let label = if desk.grouping == Grouping::Hour {
                format!("{name}:00 UTC")
            } else {
                name.clone()
            };
            section = section.push(
                text(format!(
                    "{label} · trades {} · win {} · net {}",
                    group.trade_count,
                    pct_from_bps(group.win_rate_bps),
                    format_dollars(group.net_pnl),
                ))
                .size(style::text_size::SMALL),
            );
        }

        if cache.equity.len() >= 2 {
            section = section.push(
                canvas(EquityCurve {
                    cache: Arc::clone(&cache),
                })
                .width(Length::Fill)
                .height(Length::Fixed(80.0)),
            );
        }

        section = section.push(
            text(format!(
                "Trades, newest first · showing {} of {}",
                cache.trades.len(),
                cache.trade_total
            ))
            .size(style::text_size::SMALL),
        );
        for trade in &cache.trades {
            let is_selected = desk.selected_trade == Some(trade.index);
            let index = trade.index;
            section = section.push(
                button(text(trade.line.clone()).size(style::text_size::TINY))
                    .style(move |theme, status| {
                        style::button::menu_body(theme, status, is_selected)
                    })
                    .on_press(wrap(Message::SelectTrade(index))),
            );
        }

        if let Some(index) = desk.selected_trade {
            let notes = self
                .paper
                .engine()
                .and_then(|engine| engine.companion().annotations.get(index).cloned())
                .unwrap_or_default();
            let mistakes = if notes.mistake_tags.is_empty() {
                "none".to_owned()
            } else {
                notes.mistake_tags.join(", ")
            };
            section = section.push(
                column![
                    text(format!("Selected trade #{index} · mistakes: {mistakes}"))
                        .size(style::text_size::SMALL),
                    text_input("Entry reason", &desk.entry_reason_input)
                        .on_input(|value| wrap(Message::EntryReasonChanged(value)))
                        .size(style::text_size::SMALL),
                    text_input("Exit reason", &desk.exit_reason_input)
                        .on_input(|value| wrap(Message::ExitReasonChanged(value)))
                        .size(style::text_size::SMALL),
                    text_input("Setup (overrides the order tag)", &desk.trade_setup_input)
                        .on_input(|value| wrap(Message::TradeSetupChanged(value)))
                        .size(style::text_size::SMALL),
                    action("Save note", Message::SaveTradeNote),
                    row![
                        text_input("Mistake tag", &desk.mistake_input)
                            .on_input(|value| wrap(Message::MistakeChanged(value)))
                            .size(style::text_size::SMALL)
                            .width(Length::Fixed(160.0)),
                        action("Add mistake", Message::AddMistakeTag),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                ]
                .spacing(4),
            );
        }

        if let Some(index) = desk.selected_trade {
            section = section.push(self.trade_chart_view(index));
        }

        let mut export = row![action("Export trades CSV", Message::ExportTradesCsv)]
            .spacing(6)
            .align_y(Alignment::Center);
        if let Some(status_line) = &desk.status {
            export = export.push(text(status_line.clone()).size(style::text_size::TINY));
        }
        section.push(export).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::paper::{PaperConfig, PaperMarketQuote, PaperOrderSide, PaperTicketStatus};
    use exchange::{Ticker, adapter::Exchange, unit::Price as P};

    fn btc() -> exchange::TickerInfo {
        exchange::TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn quote(bid: f64, ask: f64, at: u64) -> PaperMarketQuote {
        PaperMarketQuote::mid_or_mark(
            btc().instrument_id(),
            UnixMs::new(at),
            P::from_f64(bid),
            P::from_f64(ask),
        )
    }

    const T0: u64 = 1_700_000_000_000;

    fn dash_with_session(cash_cents: i64) -> Dashboard {
        let mut dash = Dashboard::blank();
        dash.init_paper_session(
            PaperConfig::new(cash_cents, 5).expect("config"),
            UnixMs::new(T0),
        )
        .expect("init paper");
        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash
    }

    fn feed(dash: &mut Dashboard, bid: f64, ask: f64, at: u64) {
        dash.paper
            .on_market_quote(quote(bid, ask, at), None, None)
            .expect("quote");
    }

    fn market(dash: &mut Dashboard, side: PaperOrderSide, qty: &str) -> Result<u64, String> {
        dash.paper.set_side(side);
        dash.paper.set_qty_input(qty.to_owned());
        dash.submit_paper_ticket()
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("paper-desk-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn dollars_format_with_separators_and_sign() {
        assert_eq!(format_dollars(0), "$0.00");
        assert_eq!(format_dollars(5), "$0.05");
        assert_eq!(format_dollars(-5_000), "-$50.00");
        assert_eq!(format_dollars(99_999_500), "$999,995.00");
        assert_eq!(format_dollars(-100_000_000), "-$1,000,000.00");
        // Must not overflow on the most negative value.
        assert!(format_dollars(i64::MIN).starts_with("-$"));
    }

    #[test]
    fn dollar_parsing_is_exact_and_strict() {
        assert_eq!(parse_dollars("500"), Ok(Some(50_000)));
        assert_eq!(parse_dollars("$1234.5"), Ok(Some(123_450)));
        assert_eq!(parse_dollars("0.01"), Ok(Some(1)));
        assert_eq!(parse_dollars("  "), Ok(None));
        assert!(parse_dollars("12.345").is_err());
        assert!(parse_dollars("-1").unwrap_err().contains("negative"));
        assert!(parse_dollars("NaN").is_err());
        assert!(parse_dollars("inf").is_err());
        assert!(parse_dollars("1e3").is_err());
        assert!(parse_dollars("1,000").is_err());
        assert!(parse_dollars("$").is_err());
        assert!(parse_dollars("1.2.3").is_err());
        assert!(parse_dollars("99999999999999999999").is_err());
    }

    #[test]
    fn percent_and_quantity_parsing() {
        assert_eq!(parse_percent_bps("1.5%"), Ok(Some(150)));
        assert_eq!(parse_percent_bps("0.01"), Ok(Some(1)));
        assert_eq!(parse_percent_bps("100"), Ok(Some(10_000)));
        assert!(parse_percent_bps("0").is_err());
        assert!(parse_percent_bps("100.01").is_err());
        assert!(parse_percent_bps("-1").is_err());
        assert!(parse_percent_bps("1.234").is_err());
        assert_eq!(parse_qty("0.5"), Ok(Some(Qty::from_units(50_000_000))));
        assert!(parse_qty("0.123456789").is_err());
        assert_eq!(parse_seconds_ms("1.5"), Ok(Some(1_500)));
        assert_eq!(parse_count("3"), Ok(Some(3)));
        assert!(parse_count("-3").is_err());
        assert!(parse_count("3.0").is_err());
        assert!(parse_price("NaN").is_err());
        assert!(parse_price("-5").is_err());
        assert_eq!(parse_price(""), Ok(None));
    }

    #[test]
    fn formatting_round_trips_through_parsing() {
        assert_eq!(format_bps(10), "0.10%");
        assert_eq!(format_bps(150), "1.50%");
        assert_eq!(format_qty_units(50_000_000), "0.5");
        assert_eq!(format_qty_units(100_000_000), "1");
        assert_eq!(format_qty_units(1), "0.00000001");
        assert_eq!(
            parse_qty(&format_qty_units(123_456_789)),
            Ok(Some(Qty::from_units(123_456_789)))
        );
        assert_eq!(plain_cents(50_000), "500.00");
    }

    #[test]
    fn limits_form_names_the_bad_field() {
        let mut input = LimitInputs::default();
        input.set(LimitField::Drawdown, "1.5".to_owned());
        input.set(LimitField::OpenPositions, "0".to_owned());
        let err = parse_limits(&input).unwrap_err();
        assert!(err.starts_with("Max open positions"), "{err}");

        let mut input = LimitInputs::default();
        input.set(LimitField::Exposure, "-3".to_owned());
        assert!(
            parse_limits(&input)
                .unwrap_err()
                .starts_with("Max exposure")
        );
        let empty = parse_limits(&LimitInputs::default()).expect("all off");
        assert!(empty.risk.is_unset());
    }

    #[test]
    fn apply_is_all_or_nothing_and_survives_save_and_load() {
        let dir = temp_dir("apply");
        let path = dir.join("journal.json");
        let mut dash = dash_with_session(100_000_000);

        // One bad field: nothing is applied.
        dash.paper
            .desk
            .limits
            .set(LimitField::DailyLoss, "500".to_owned());
        dash.paper
            .desk
            .limits
            .set(LimitField::Order, "2.00".to_owned());
        dash.paper
            .desk
            .limits
            .set(LimitField::OpenPositions, "x".to_owned());
        dash.paper_desk_update(Message::ApplyLimits);
        assert!(dash.paper.error().unwrap().contains("Max open positions"));
        let config = dash.paper.engine().expect("engine").config().clone();
        assert_eq!(config.risk, RiskLimits::default());
        assert_eq!(config.max_order_notional_cents, None);

        // Valid form: everything applies at once.
        dash.paper
            .desk
            .limits
            .set(LimitField::OpenPositions, "2".to_owned());
        dash.paper
            .desk
            .limits
            .set(LimitField::PositionQty, "1.5".to_owned());
        dash.paper_desk_update(Message::ApplyLimits);
        assert_eq!(dash.paper.error(), None);
        let config = dash.paper.engine().expect("engine").config().clone();
        assert_eq!(config.risk.max_daily_loss_cents, Some(50_000));
        assert_eq!(config.risk.max_open_positions, Some(2));
        assert_eq!(config.max_order_notional_cents, Some(200));
        assert_eq!(
            config.max_position_abs_qty,
            Some(Qty::from_units(150_000_000))
        );

        dash.save_paper_journal_to_path(&path).expect("save");
        let mut reloaded = Dashboard::blank();
        reloaded.load_paper_journal_from_path(&path).expect("load");
        let loaded = reloaded.paper.engine().expect("engine").config().clone();
        assert_eq!(loaded.risk, config.risk);
        assert_eq!(loaded.max_order_notional_cents, Some(200));
        assert_eq!(loaded.max_position_abs_qty, config.max_position_abs_qty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocked_order_shows_its_reason() {
        let mut dash = dash_with_session(100_000_000);
        // Max order $0.50 blocks any real BTC order.
        dash.paper
            .desk
            .limits
            .set(LimitField::Order, "0.50".to_owned());
        dash.paper_desk_update(Message::ApplyLimits);
        assert_eq!(dash.paper.error(), None);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);

        dash.paper.set_qty_input("1".to_owned());
        dash.paper.set_side(PaperOrderSide::Buy);
        let order_id = dash
            .submit_paper_ticket()
            .expect("engine records rejection");
        let error = dash.paper.error().expect("reason shown").to_owned();
        let ticket = dash
            .paper
            .engine()
            .expect("engine")
            .ticket(order_id)
            .expect("ticket")
            .expect("present");
        assert_eq!(ticket.status, PaperTicketStatus::Rejected);
        assert_eq!(Some(error.as_str()), ticket.rejection_reason.as_deref());
    }

    #[test]
    fn ticket_with_stop_and_target_creates_two_children_after_fill() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        dash.paper.desk.stop_input = "100".to_owned();
        dash.paper.desk.target_input = "150".to_owned();
        dash.paper.desk.setup_input = "breakout".to_owned();
        market(&mut dash, PaperOrderSide::Buy, "0.5").expect("submit bracket");

        let engine = dash.paper.engine().expect("engine");
        let children: Vec<_> = engine
            .working_orders()
            .expect("working")
            .into_iter()
            .filter(|o| o.reduce_only)
            .collect();
        assert_eq!(children.len(), 2, "stop and target children");
        assert!(children.iter().all(|o| o.oco_group.is_some()));
        assert_eq!(
            engine.positions().expect("positions")[0].abs_qty,
            Qty::from_units(50_000_000)
        );
        let ticket = engine.ticket(1).expect("ticket").expect("present");
        assert_eq!(ticket.client_tag.as_deref(), Some("breakout"));
    }

    #[test]
    fn size_never_exceeds_the_risk_budget() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 99.5, 100.5, T0 + 1_000);
        dash.paper.desk.risk_pct_input = "1".to_owned();
        dash.paper.desk.stop_input = "95".to_owned();
        dash.paper_desk_update(Message::SizeFromRisk);
        assert_eq!(dash.paper.error(), None);

        // Budget: 1% of $1,000,000 = $10,000. A market buy pays the ask, so the
        // price loss is $5.50 per unit; fees and slippage come on top.
        let qty: f64 = dash.paper.qty_input().parse().expect("qty");
        assert!(qty > 1_700.0 && qty < 10_000.0 / 5.5, "got {qty}");
        let engine = dash.paper.engine().expect("engine");
        let costs = size_costs(engine.config(), TicketOrderKind::Market, false);
        let loss_of = |q: Qty| {
            data::paper::loss_at_stop_cents(
                PaperOrderSide::Buy,
                P::from_f64(100.5),
                P::from_f64(95.0),
                q,
                None,
                costs,
            )
            .expect("loss")
        };
        assert!(loss_of(Qty::from_f64(qty)) <= 1_000_000);
        assert!(loss_of(Qty::from_f64(qty + 0.001)) > 1_000_000);
    }

    #[test]
    fn kill_switch_flattens_locks_and_resume_clears() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        assert_eq!(dash.paper.engine().unwrap().live_positions().len(), 1);

        dash.paper_desk_update(Message::KillSwitch);
        assert_eq!(dash.paper.error(), None);
        let engine = dash.paper.engine().expect("engine");
        assert!(
            engine
                .live_positions()
                .iter()
                .all(|p| p.signed_qty_units == 0)
        );
        let locks = engine.risk_status().locks;
        assert!(locks.iter().any(|l| l.reason == RiskLockReason::Manual));

        dash.paper_desk_update(Message::ResumeManual);
        assert_eq!(dash.paper.error(), None);
        let locks = dash.paper.engine().unwrap().risk_status().locks;
        assert!(!locks.iter().any(|l| l.reason == RiskLockReason::Manual));
    }

    #[test]
    fn close_button_closes_the_position() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        feed(&mut dash, 121.0, 123.0, T0 + 2_000);
        dash.paper_desk_update(Message::ClosePosition(btc().instrument_id()));
        assert_eq!(dash.paper.error(), None);
        let engine = dash.paper.engine().expect("engine");
        assert!(
            engine
                .live_positions()
                .iter()
                .all(|p| p.signed_qty_units == 0)
        );
    }

    #[test]
    fn notes_survive_save_and_load_and_change_setup_grouping() {
        let dir = temp_dir("notes");
        let path = dir.join("journal.json");
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        dash.paper.desk.setup_input = "breakout".to_owned();
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        feed(&mut dash, 130.0, 131.0, T0 + 2_000);
        dash.paper.desk.setup_input.clear();
        market(&mut dash, PaperOrderSide::Sell, "1").expect("sell");

        let index = dash.paper.journal_rows().expect("rows")[0]
            .selection
            .ledger_event_index;
        dash.paper_desk_update(Message::SelectTrade(index));
        assert_eq!(dash.paper.error(), None);
        dash.paper.desk.entry_reason_input = "retest held".to_owned();
        dash.paper.desk.trade_setup_input = "pullback".to_owned();
        dash.paper_desk_update(Message::SaveTradeNote);
        dash.paper_desk_update(Message::MistakeChanged("late exit".to_owned()));
        dash.paper_desk_update(Message::AddMistakeTag);

        dash.paper_desk_update(Message::GroupingChanged(Grouping::Setup));
        let cache = dash.desk_journal().expect("journal");
        let labels: Vec<&str> = cache.groups.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(labels, vec!["pullback"], "override replaces the order tag");

        dash.save_paper_journal_to_path(&path).expect("save");
        let mut reloaded = Dashboard::blank();
        reloaded.load_paper_journal_from_path(&path).expect("load");
        reloaded.paper_desk_update(Message::GroupingChanged(Grouping::Setup));
        let cache = reloaded.desk_journal().expect("journal");
        assert_eq!(cache.groups[0].0, "pullback");
        let notes = reloaded
            .paper
            .engine()
            .unwrap()
            .companion()
            .annotations
            .get(index)
            .cloned()
            .expect("notes");
        assert_eq!(notes.entry_reason.as_deref(), Some("retest held"));
        assert_eq!(notes.mistake_tags, vec!["late exit".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn costs_cached_by_ledger_length() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");

        let _ = dash.paper_desk_journal_view();
        let _ = dash.paper_desk_journal_view();
        assert_eq!(dash.paper.desk.cost_computes(), 1);

        feed(&mut dash, 121.0, 123.0, T0 + 2_000);
        market(&mut dash, PaperOrderSide::Sell, "1").expect("sell");
        let _ = dash.paper_desk_journal_view();
        assert_eq!(dash.paper.desk.cost_computes(), 2);
    }

    #[test]
    fn format_e8_four_decimals() {
        assert_eq!(format_e8(12_345_678_900), "123.4568");
        assert_eq!(format_e8(-5_000), "-0.0001");
        assert_eq!(format_e8(0), "0.0000");
    }

    #[test]
    fn cost_block_matches_engine_comparison() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        let engine = dash.paper.engine().expect("engine");
        let base = engine.no_passive_fill_baseline().expect("baseline");
        let sub = engine.sub_cent_summary().expect("sub-cent");
        let block = dash.paper.desk.costs(engine).expect("costs");
        assert_eq!(block.difference_e8, base.net_pnl_advantage_e8);
        assert_eq!(block.taker_only_net_e8, base.baseline_net_pnl_e8);
        assert_eq!(block.net_e8, sub.net_realized_pnl_e8);
    }

    #[test]
    fn empty_ledger_says_no_fills() {
        let dash = dash_with_session(100_000_000);
        let lines = cost_lines(&dash.paper.desk.costs(dash.paper.engine().expect("engine")));
        assert_eq!(lines, vec!["No fills yet".to_owned()]);
        assert!(!lines.iter().any(|l| l.contains('%')));
    }

    #[test]
    fn cost_error_shows_text_and_no_numbers() {
        let lines = cost_lines(&Err("ledger check failed".to_owned()));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("ledger check failed"));
        assert!(!lines.iter().any(|l| l.starts_with("Fees")));
    }

    #[test]
    fn desk_sizing_uses_engine_rates_and_limit_crossing() {
        let mut cfg = PaperConfig::new(1_000_000, 0).expect("config");
        cfg.taker_fee_bps = 10;
        cfg.maker_fee_bps = 0;
        cfg.slippage_bps = 5;
        let size = |kind, crosses| {
            risk_based_qty(
                1_000_000,
                100,
                PaperOrderSide::Buy,
                P::from_f64(100.0),
                P::from_f64(99.0),
                None,
                Some(Qty::from_f64(1.0)),
                size_costs(&cfg, kind, crosses),
            )
            .expect("size")
        };
        assert_eq!(size(TicketOrderKind::Market, false), Qty::from_f64(77.0));
        assert_eq!(size(TicketOrderKind::Limit, false), Qty::from_f64(80.0));
        assert_eq!(size(TicketOrderKind::Limit, true), Qty::from_f64(77.0));
        assert_eq!(
            size(TicketOrderKind::StopMarket, false),
            Qty::from_f64(77.0)
        );
    }

    #[test]
    fn journal_cache_recomputes_after_a_fill_and_not_otherwise() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");

        let _ = dash.paper_desk_journal_view();
        let after_first = dash.paper.desk.journal_computes();
        let _ = dash.paper_desk_journal_view();
        let _ = dash.orders_drawer_content(super::super::DrawerKind::Journal);
        let _ = dash.orders_drawer_render_lines(super::super::DrawerKind::Journal);
        assert_eq!(
            dash.paper.desk.journal_computes(),
            after_first,
            "no recompute without change"
        );

        feed(&mut dash, 121.0, 123.0, T0 + 2_000);
        market(&mut dash, PaperOrderSide::Sell, "1").expect("sell");
        let _ = dash.paper_desk_journal_view();
        assert_eq!(dash.paper.desk.journal_computes(), after_first + 1);
        let _ = dash.paper_desk_journal_view();
        assert_eq!(dash.paper.desk.journal_computes(), after_first + 1);
    }

    #[test]
    fn fill_rows_cache_follows_the_ledger() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        let before = dash.orders_drawer_render_lines(super::super::DrawerKind::Journal);
        assert!(before.iter().any(|l| l.contains("PAPER REVIEW")));
        assert_eq!(
            before,
            dash.orders_drawer_render_lines(super::super::DrawerKind::Journal),
            "cached rows render identically"
        );
        feed(&mut dash, 121.0, 123.0, T0 + 2_000);
        market(&mut dash, PaperOrderSide::Sell, "1").expect("sell");
        let after = dash.orders_drawer_render_lines(super::super::DrawerKind::Journal);
        assert!(
            after
                .iter()
                .filter(|l| l.contains("FILL") || l.contains("fill #"))
                .count()
                >= 2
        );
    }

    #[test]
    fn export_writes_trades_csv_to_a_temp_dir() {
        let dir = temp_dir("export");
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        feed(&mut dash, 130.0, 131.0, T0 + 2_000);
        market(&mut dash, PaperOrderSide::Sell, "1").expect("sell");
        let cache = dash.desk_journal().expect("journal");
        let csv = export_episodes_csv(&cache.episodes);
        let path = dir.join("paper-trades-test.csv");
        write_csv(&path, &csv).expect("write");
        let written = std::fs::read_to_string(&path).expect("read");
        assert!(written.starts_with("open_ledger_index,instrument,"));
        assert_eq!(written.lines().count(), 2, "header and one closed trade");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drawer_views_build_in_every_state() {
        use super::super::DrawerKind;
        // No session.
        let dash = Dashboard::blank();
        for kind in [
            DrawerKind::PaperOrders,
            DrawerKind::Positions,
            DrawerKind::Journal,
        ] {
            let _ = dash.orders_drawer_content(kind);
        }
        // Empty session.
        let mut dash = dash_with_session(100_000_000);
        for kind in [
            DrawerKind::PaperOrders,
            DrawerKind::Positions,
            DrawerKind::Journal,
        ] {
            let _ = dash.orders_drawer_content(kind);
        }
        // With trades.
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        feed(&mut dash, 130.0, 131.0, T0 + 2_000);
        market(&mut dash, PaperOrderSide::Sell, "1").expect("sell");
        dash.paper_desk_update(Message::GroupingChanged(Grouping::Hour));
        dash.paper_desk_update(Message::ToggleLimits);
        for kind in [
            DrawerKind::PaperOrders,
            DrawerKind::Positions,
            DrawerKind::Journal,
        ] {
            let _ = dash.orders_drawer_content(kind);
        }
        // Locked.
        dash.paper_desk_update(Message::KillSwitch);
        for kind in [
            DrawerKind::PaperOrders,
            DrawerKind::Positions,
            DrawerKind::Journal,
        ] {
            let _ = dash.orders_drawer_content(kind);
        }
    }

    #[test]
    fn kill_switch_lock_is_visible_in_the_risk_lines() {
        let mut dash = dash_with_session(100_000_000);
        dash.paper_desk_update(Message::KillSwitch);
        let engine = dash.paper.engine().expect("engine");
        let status = engine.risk_status();
        let line = risk_status_line(&status, &engine.config().risk);
        assert!(
            line.starts_with("Equity $1,000,000.00 · Today $0.00 (no daily limit)"),
            "{line}"
        );
        assert!(
            status
                .locks
                .iter()
                .any(|l| lock_line(l).starts_with("LOCK Kill switch"))
        );
    }

    #[test]
    fn money_management_fields_parse_and_hours_name_the_bad_field() {
        let mut input = LimitInputs::default();
        input.set(LimitField::DailyProfit, "500".to_owned());
        input.set(LimitField::TrailingLoss, "250.50".to_owned());
        input.set(LimitField::PositionLoss, "100".to_owned());
        input.set(LimitField::PositionProfit, "200".to_owned());
        input.set(LimitField::PositionPause, "1.5".to_owned());
        input.set(LimitField::HoursStart, "09:30".to_owned());
        input.set(LimitField::HoursEnd, "16:00".to_owned());
        input.flatten_on_lock = true;
        let parsed = parse_limits(&input).expect("parses").risk;
        assert_eq!(parsed.max_daily_profit_cents, Some(50_000));
        assert_eq!(parsed.max_trailing_loss_cents, Some(25_050));
        assert_eq!(parsed.max_position_loss_cents, Some(10_000));
        assert_eq!(parsed.max_position_profit_cents, Some(20_000));
        assert_eq!(parsed.position_pause_ms, Some(90_000));
        assert_eq!(
            parsed.trading_hours,
            Some(TradingHours {
                start_min: 9 * 60 + 30,
                end_min: 16 * 60
            })
        );
        assert!(parsed.flatten_on_lock);

        // A window that wraps past midnight is valid.
        let mut wrap = input.clone();
        wrap.set(LimitField::HoursStart, "22:00".to_owned());
        wrap.set(LimitField::HoursEnd, "4:00".to_owned());
        assert!(parse_limits(&wrap).is_ok());

        let mut only_end = input.clone();
        only_end.set(LimitField::HoursStart, String::new());
        assert!(
            parse_limits(&only_end)
                .unwrap_err()
                .starts_with("From (New York")
        );
        let mut only_start = input.clone();
        only_start.set(LimitField::HoursEnd, String::new());
        assert!(
            parse_limits(&only_start)
                .unwrap_err()
                .starts_with("Until (New York")
        );
        let mut midnight_start = input.clone();
        midnight_start.set(LimitField::HoursStart, "25:00".to_owned());
        assert!(
            parse_limits(&midnight_start)
                .unwrap_err()
                .starts_with("From (New York")
        );
        let mut same = input.clone();
        same.set(LimitField::HoursEnd, "09:30".to_owned());
        assert!(
            parse_limits(&same)
                .unwrap_err()
                .starts_with("Until (New York")
        );
        let mut no_colon = input.clone();
        no_colon.set(LimitField::HoursStart, "0930".to_owned());
        assert!(
            parse_limits(&no_colon)
                .unwrap_err()
                .starts_with("From (New York")
        );

        let mut zero_pause = input.clone();
        zero_pause.set(LimitField::PositionPause, "0".to_owned());
        assert!(
            parse_limits(&zero_pause)
                .unwrap_err()
                .starts_with("Pause after")
        );
        let mut negative_pause = input;
        negative_pause.set(LimitField::PositionPause, "-1".to_owned());
        assert!(
            parse_limits(&negative_pause)
                .unwrap_err()
                .starts_with("Pause after")
        );
    }

    #[test]
    fn an_empty_form_cannot_be_locked_until_the_next_session() {
        let mut dash = dash_with_session(100_000_000);
        assert!(dash.desk_apply_limits(true).is_err());
        let status = dash.paper.engine().unwrap().risk_status();
        assert!(status.limits_frozen_until.is_none());
    }

    #[test]
    fn risk_state_word_follows_the_locks_and_the_frozen_form_builds() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        dash.paper_desk_update(Message::ToggleLimits);
        dash.paper_desk_update(Message::LimitChanged(
            LimitField::DailyLoss,
            "1.00".to_owned(),
        ));
        dash.paper_desk_update(Message::ApplyAndFreezeLimits);
        assert_eq!(dash.paper.error(), None);
        let engine = dash.paper.engine().expect("engine");
        assert!(engine.risk_status().limits_frozen_until.is_some());
        assert_eq!(state_word(&dash), "Trading");
        let _ = dash.paper_desk_risk_view();

        // A loss past $1.00 locks entries until the next UTC midnight.
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");
        feed(&mut dash, 100.0, 101.0, T0 + 2_000);
        assert!(
            state_word(&dash).starts_with("Paused, resumes in "),
            "{}",
            state_word(&dash)
        );
        let _ = dash.paper_desk_risk_view();
        let _ = dash.orders_drawer_content(super::super::DrawerKind::Positions);

        dash.paper_desk_update(Message::KillSwitch);
        assert_eq!(state_word(&dash), "Locked");
        let _ = dash.paper_desk_risk_view();
    }

    fn state_word(dash: &Dashboard) -> String {
        let engine = dash.paper.engine().expect("engine");
        risk_state_line(&engine.risk_status(), engine.clock())
    }

    #[test]
    fn position_limit_closes_on_the_quote_path_and_pauses_entries() {
        let mut dash = dash_with_session(100_000_000);
        feed(&mut dash, 121.0, 123.0, T0 + 1_000);
        dash.paper_desk_update(Message::ToggleLimits);
        dash.paper_desk_update(Message::LimitChanged(
            LimitField::PositionLoss,
            "1.00".to_owned(),
        ));
        dash.paper_desk_update(Message::LimitChanged(
            LimitField::PositionPause,
            "1".to_owned(),
        ));
        dash.paper_desk_update(Message::ApplyLimits);
        assert_eq!(dash.paper.error(), None);
        market(&mut dash, PaperOrderSide::Buy, "1").expect("buy");

        // Open loss of $22.50 on one unit: the position closes on this quote.
        feed(&mut dash, 100.0, 101.0, T0 + 2_000);
        let engine = dash.paper.engine().expect("engine");
        assert!(
            engine
                .live_positions()
                .iter()
                .all(|p| p.signed_qty_units == 0)
        );
        assert!(
            engine
                .risk_status()
                .locks
                .iter()
                .any(|l| l.reason == RiskLockReason::PositionLimit)
        );
        assert!(
            state_word(&dash).starts_with("Paused, resumes in 1m"),
            "{}",
            state_word(&dash)
        );
        let blocked = market(&mut dash, PaperOrderSide::Buy, "1").expect("submitted");
        let engine = dash.paper.engine().expect("engine");
        let ticket = engine.ticket(blocked).expect("query").expect("ticket");
        assert_eq!(ticket.status, PaperTicketStatus::Rejected);
    }
}
