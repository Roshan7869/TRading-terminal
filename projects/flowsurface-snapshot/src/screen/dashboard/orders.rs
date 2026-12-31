//! Paper-ticket, working-orders, positions and journal drawer (M5.3–M5.5).
//!
//! Every row shown here is derived from the single append-only
//! `data::paper::PaperLedger` of the session's [`PaperEngine`]: tickets,
//! working orders, positions, fee entries and chart markers all come from
//! one [`PaperSnapshot`] fold, and the journal export is generated from
//! the same fold, so exported rows cannot diverge from the on-screen
//! positions/journal. Each fill additionally records the scanner snapshot
//! and replay position that were current when the fill was created
//! ([`FillLink`]), keyed by the fill's exact ledger identity
//! (ledger event index + fill id + order id) — never by row position —
//! together with ambiguous-bar flags and the assumed tie-break when
//! applicable. Paper state is persistently labelled (`PAPER` /
//! `PAPER_SIMULATED_LEDGER_ONLY`) distinct from `REPLAY` and any live state.

use super::{
    Dashboard, DrawerKind, Message, pane,
    pane::{ZoneHighlight, ZoneSelection},
    paper_desk,
};
use crate::{style, window};
use data::layout::pane::LinkGroup;
use data::paper::{
    FundingCharge, PAPER_MODE_BADGE, PaperAccountSummary, PaperBarTieBreak, PaperChartMarker,
    PaperConfig, PaperEngine, PaperFeeEntry, PaperFillDelivery, PaperFillDeliveryOutcome,
    PaperLabel, PaperLedgerEntry, PaperLedgerEventKind, PaperLiquidityRole, PaperMarketQuote,
    PaperOrderRequest, PaperOrderSide, PaperOrderType, PaperPersistedJournal, PaperPosition,
    PaperTicket, PaperTicketStatus, PaperTransportMode, PaperWorkingOrder,
};
use data::replay::{ReplayPlayer, ReplayPlayerSnapshot, ReplayTick};
use data::scanner::OrderBlockState;
use exchange::adapter::MarketKind;
use exchange::depth::Depth;
use exchange::funding::{FundingSettlement, supports_funding};
use exchange::{
    InstrumentId, Kline, SizeUnit, TickerInfo, Timeframe, Trade, UnixMs, Volume,
    unit::{Price, Qty, qty::volume_size_unit},
};
use iced::{
    Alignment, Element, Length,
    widget::{button, column, container, row, rule, scrollable, text, text_input},
};
use paper_desk::{DeskState, RenderedRows, RowsKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Order type chosen on the paper ticket form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TicketOrderKind {
    #[default]
    Market,
    Limit,
    StopMarket,
}

impl TicketOrderKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Market => "Market",
            Self::Limit => "Limit",
            Self::StopMarket => "Stop",
        }
    }
}

/// Exact ledger identity of one fill. Selection is keyed by this triple,
/// never by journal row index, so a re-sort or a wrong fill id can never
/// resolve to a different fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillSelection {
    pub ledger_event_index: u64,
    pub fill_id: u64,
    pub order_id: u64,
}

/// Scanner snapshot captured when a fill was created: the selected zone's
/// identity and exact bounds at that moment, plus the pane and link group
/// it came from. Bounds are a snapshot — a later rescan moving the zone
/// does not rewrite where this fill originated.
#[derive(Debug, Clone, PartialEq)]
pub struct ScannerSnapshot {
    pub highlight: ZoneHighlight,
    pub pane_uuid: Option<uuid::Uuid>,
    pub link_group: Option<LinkGroup>,
}

impl ScannerSnapshot {
    pub fn from_highlight(highlight: ZoneHighlight) -> Self {
        Self {
            highlight,
            pane_uuid: None,
            link_group: None,
        }
    }

    pub fn selection(&self) -> ZoneSelection {
        self.highlight.selection()
    }

    pub fn reference_label(&self) -> String {
        let mut label = format!(
            "zone={} tf={} [{:.8}..{:.8}]",
            self.highlight.zone_id,
            self.highlight.timeframe,
            self.highlight.lower.to_f64(),
            self.highlight.upper.to_f64(),
        );
        if let Some(group) = self.link_group {
            label.push_str(&format!(" link={group:?}"));
        }
        if let Some(pane_uuid) = self.pane_uuid {
            label.push_str(&format!(" pane={pane_uuid}"));
        }
        label
    }
}

/// Replay stream position captured when a paper fill occurred under replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayPosition {
    pub as_of: UnixMs,
    pub applied_event_count: Option<u64>,
    pub last_sequence: Option<u64>,
    pub snapshot_checksum: Option<u64>,
}

impl ReplayPosition {
    pub fn from_snapshot(snapshot: &ReplayPlayerSnapshot) -> Self {
        Self {
            as_of: snapshot.as_of,
            applied_event_count: Some(snapshot.applied_event_count),
            last_sequence: snapshot.last_sequence,
            snapshot_checksum: Some(snapshot.snapshot_checksum),
        }
    }

    pub fn from_clock(as_of: UnixMs) -> Self {
        Self {
            as_of,
            applied_event_count: None,
            last_sequence: None,
            snapshot_checksum: None,
        }
    }

    pub fn label(&self) -> String {
        let mut out = format!("@{}ms", self.as_of.as_u64());
        if let Some(events) = self.applied_event_count {
            out.push_str(&format!(" events={events}"));
        }
        if let Some(seq) = self.last_sequence {
            out.push_str(&format!(" seq={seq}"));
        }
        if let Some(chk) = self.snapshot_checksum {
            out.push_str(&format!(" chk={chk:#018x}"));
        }
        out
    }
}

/// Ambiguous-bar metadata joined from the ledger's `AmbiguousBarEvaluated`
/// event on the same bar timestamp as a competing exit fill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbiguousBarDetail {
    pub ledger_event_index: u64,
    pub bar_low: Price,
    pub bar_high: Price,
    pub tie_break: PaperBarTieBreak,
    pub competing_order_ids: Vec<u64>,
    pub resolved_order_id: Option<u64>,
}

/// Provenance of one journal fill, captured when the fill first appeared
/// in the ledger. `scanner` is `Some` only when the captured scanner
/// snapshot was for the fill's own instrument; a snapshot for another
/// instrument is discarded rather than linked to the wrong zone.
#[derive(Debug, Clone, PartialEq)]
pub struct FillLink {
    pub selection: FillSelection,
    pub instrument: InstrumentId,
    pub fill_price: Price,
    pub fill_qty: Qty,
    pub ledger_time: UnixMs,
    /// Replay clock when the fill was created, if replay was driving the
    /// paper clock then. `None` for fills created outside replay.
    pub replay_time: Option<UnixMs>,
    /// Full replay stream position when the fill was created under replay.
    pub replay_position: Option<ReplayPosition>,
    pub scanner: Option<ScannerSnapshot>,
}

impl FillLink {
    /// Timestamp the linked chart/replay should jump to for this fill:
    /// the captured replay position when there is one, otherwise the
    /// fill's own ledger timestamp.
    pub fn replay_target(&self) -> UnixMs {
        self.replay_position
            .map(|pos| pos.as_of)
            .or(self.replay_time)
            .unwrap_or(self.ledger_time)
    }
}

/// One journal row: a single `OrderFilled` ledger event joined with its
/// chart marker, fee entry, scanner snapshot reference, replay position,
/// ambiguous-bar metadata, and persistent paper label.
#[derive(Debug, Clone, PartialEq)]
pub struct JournalRow {
    pub selection: FillSelection,
    pub paper_label: PaperLabel,
    pub transport: PaperTransportMode,
    pub timestamp: UnixMs,
    pub instrument: InstrumentId,
    pub side: PaperOrderSide,
    pub liquidity: PaperLiquidityRole,
    pub fill_qty: Qty,
    pub fill_price: Price,
    pub notional_cents: i64,
    pub fee_bps: u32,
    pub fee_cents: i64,
    pub gross_realized_pnl_cents: i64,
    pub net_realized_pnl_cents: i64,
    pub marker_id: Option<u64>,
    pub scanner_snapshot: Option<ScannerSnapshot>,
    pub replay_position: Option<ReplayPosition>,
    pub ambiguous_bar: bool,
    pub assumed_tie_break: Option<PaperBarTieBreak>,
    pub ambiguous_bar_detail: Option<AmbiguousBarDetail>,
}

impl JournalRow {
    pub fn fee_line(&self) -> String {
        format!(
            "fee {}c ({}bps {:?} on {}c)",
            self.fee_cents, self.fee_bps, self.liquidity, self.notional_cents
        )
    }

    pub fn snapshot_ref(&self) -> Option<String> {
        self.scanner_snapshot
            .as_ref()
            .map(ScannerSnapshot::reference_label)
    }

    pub fn replay_position_label(&self) -> Option<String> {
        self.replay_position.map(|pos| pos.label())
    }

    /// Structural (persistence) validation: persistent PAPER label
    /// distinct from replay/live, non-live transport, chart-marker
    /// presence, fee calculation, `net == gross - fee`, ambiguous-bar
    /// tie-break consistency, and paper row text. This is the bar a
    /// journal must meet to be persisted/reloaded — including fills
    /// created outside replay (live kline / ticket paths) or before a
    /// scanner zone was linked, which legitimately have no replay
    /// position or scanner snapshot yet may still be structurally sound.
    pub fn validate_structure(&self) -> Result<(), String> {
        validate_paper_label_distinct(&self.paper_label)?;
        if self.transport.is_live() || self.transport.can_instantiate_live_transport() {
            return Err(format!(
                "fill #{} has non-paper transport {}",
                self.selection.fill_id, self.transport
            ));
        }
        if self.ambiguous_bar && self.assumed_tie_break.is_none() {
            return Err(format!(
                "ambiguous fill #{} (order #{}) is missing the assumed tie-break flag",
                self.selection.fill_id, self.selection.order_id
            ));
        }
        if !self.ambiguous_bar && self.assumed_tie_break.is_some() {
            return Err(format!(
                "non-ambiguous fill #{} (order #{}) unexpectedly carries a tie-break flag",
                self.selection.fill_id, self.selection.order_id
            ));
        }
        if self.marker_id.is_none() {
            return Err(format!(
                "fill #{} (order #{}) is missing a chart marker link",
                self.selection.fill_id, self.selection.order_id
            ));
        }
        let expected_fee = expected_fee_cents(self.notional_cents, self.fee_bps)?;
        if self.fee_cents != expected_fee {
            return Err(format!(
                "fill #{} fee mismatch: actual {}c != expected {}c ({}bps on {}c)",
                self.selection.fill_id,
                self.fee_cents,
                expected_fee,
                self.fee_bps,
                self.notional_cents
            ));
        }
        let expected_net = self
            .gross_realized_pnl_cents
            .checked_sub(self.fee_cents)
            .ok_or_else(|| {
                format!(
                    "fill #{} fee/pnl overflow: gross {} - fee {}",
                    self.selection.fill_id, self.gross_realized_pnl_cents, self.fee_cents
                )
            })?;
        if self.net_realized_pnl_cents != expected_net {
            return Err(format!(
                "fill #{} fee/pnl mismatch: net {} != gross {} - fee {}",
                self.selection.fill_id,
                self.net_realized_pnl_cents,
                self.gross_realized_pnl_cents,
                self.fee_cents
            ));
        }
        validate_paper_row_text(&self.line())?;
        Ok(())
    }

    /// M5.5 review-completeness provenance: the fill must trace to a
    /// valid scanner snapshot for its own instrument and to a replay
    /// position. Kept separate from [`JournalRow::validate_structure`]
    /// so structurally sound live/outside-replay fills can persist
    /// while still failing strict review/export.
    pub fn validate_review_provenance(&self) -> Result<(), String> {
        let Some(scanner) = &self.scanner_snapshot else {
            return Err(format!(
                "fill #{} (order #{}) is missing a scanner snapshot link",
                self.selection.fill_id, self.selection.order_id
            ));
        };
        if scanner.highlight.instrument != self.instrument || !scanner.highlight.is_valid() {
            return Err(format!(
                "fill #{} (order #{}) has invalid or mismatched scanner snapshot",
                self.selection.fill_id, self.selection.order_id
            ));
        }
        if self.replay_position.is_none() {
            return Err(format!(
                "fill #{} (order #{}) is missing a replay position link",
                self.selection.fill_id, self.selection.order_id
            ));
        }
        Ok(())
    }

    /// Strict M5.5 review validation: structural validity plus scanner
    /// snapshot and replay position provenance.
    pub fn validate_review(&self) -> Result<(), String> {
        self.validate_structure()?;
        self.validate_review_provenance()
    }

    pub fn line(&self) -> String {
        let snapshot_text = self
            .snapshot_ref()
            .map_or_else(|| "MISSING".to_string(), |s| format!("[{s}]"));
        let replay_text = self
            .replay_position_label()
            .map_or_else(|| "MISSING".to_string(), |r| format!("[{r}]"));
        let ambiguity_text = if self.ambiguous_bar {
            let tie_break = self
                .assumed_tie_break
                .map_or_else(|| "MISSING".to_string(), |tb| format!("{tb:?}"));
            let detail = self
                .ambiguous_bar_detail
                .as_ref()
                .map_or_else(String::new, |d| {
                    format!(
                        " bar=[{:.8}..{:.8}] competing={:?}",
                        d.bar_low.to_f64(),
                        d.bar_high.to_f64(),
                        d.competing_order_ids
                    )
                });
            format!("ambiguous_bar=true tie_break={tie_break}{detail}")
        } else {
            "ambiguous_bar=false".to_string()
        };
        format!(
            "[{} · {}] fill #{} order #{} ledger #{} @{}ms {} {} {:.8} @ {:.8} {} pnl {}c (net {}c){} · snapshot={} · replay_pos={} · {}",
            self.paper_label,
            self.transport.label(),
            self.selection.fill_id,
            self.selection.order_id,
            self.selection.ledger_event_index,
            self.timestamp.as_u64(),
            self.instrument,
            self.side,
            self.fill_qty.to_f64(),
            self.fill_price.to_f64(),
            self.fee_line(),
            self.gross_realized_pnl_cents,
            self.net_realized_pnl_cents,
            self.marker_id
                .map_or(String::new(), |id| format!(" marker #{id}")),
            snapshot_text,
            replay_text,
            ambiguity_text,
        )
    }
}

fn validate_paper_label_distinct(label: &PaperLabel) -> Result<(), String> {
    label.validate().map_err(|e| e.to_string())?;
    let upper = label.as_str().to_ascii_uppercase();
    if upper.contains("REPLAY") {
        return Err(format!(
            "paper label {:?} must be distinct from REPLAY",
            label.as_str()
        ));
    }
    Ok(())
}

/// Validate that a rendered paper row label carries `PAPER` and is never
/// labelled as `LIVE` or conflated with `REPLAY` as its execution mode.
/// Live/replay markers are checked only in the label segment (the text
/// before ` fill #` in a rendered row, or the whole string when there
/// is no fill segment): provenance text later in the row — scanner
/// zone ids such as `live-bar-zone`, instrument names, pane ids —
/// must not false-positive as a live-mode label.
pub fn validate_paper_row_text(row_text: &str) -> Result<(), String> {
    let trimmed = row_text.trim();
    let upper = trimmed.to_ascii_uppercase();
    if !upper.contains(PAPER_MODE_BADGE) {
        return Err(format!(
            "paper row {trimmed:?} must persistently include {PAPER_MODE_BADGE:?}"
        ));
    }
    let label_upper = upper.split(" FILL #").next().unwrap_or(upper.as_str());
    for forbidden in ["LIVE", "PRODUCTION", "REAL_MONEY", "BROKER"] {
        if label_upper.contains(forbidden) {
            return Err(format!(
                "paper row {trimmed:?} cannot be labelled with live marker {forbidden:?}"
            ));
        }
    }
    if label_upper.starts_with("REPLAY ")
        || label_upper.contains("[REPLAY]")
        || label_upper.contains("MODE=REPLAY")
        || upper.starts_with("REPLAY ")
    {
        return Err(format!(
            "paper row {trimmed:?} must remain distinct from REPLAY mode"
        ));
    }
    Ok(())
}

fn expected_fee_cents(notional_cents: i64, fee_bps: u32) -> Result<i64, String> {
    let raw = i128::from(notional_cents).unsigned_abs() * u128::from(fee_bps);
    let rounded = (raw + 5_000) / 10_000;
    i64::try_from(rounded).map_err(|_| "fee calculation overflowed i64".to_string())
}

/// Paper trading session behind the bottom drawer: the simulated engine,
/// the ticket form state, the selected journal fill, per-fill provenance
/// links, and the last generated journal export.
pub struct PaperSession {
    engine: Option<PaperEngine>,
    /// Follow the focused chart, or stay on one pinned symbol.
    ticket_target: TicketTarget,
    /// Symbol the ticket form was last cleared for.
    ticket_shown: Option<InstrumentId>,
    qty_input: String,
    price_input: String,
    side: PaperOrderSide,
    kind: TicketOrderKind,
    error: Option<String>,
    selected_fill: Option<FillSelection>,
    fill_links: Vec<FillLink>,
    /// Ledger entries already checked for new fills (the ledger only grows).
    links_scanned: usize,
    last_export: Option<String>,
    account_kind: AccountKind,
    practice_source: Option<PriceSource>,
    live: LiveFeed,
    autosave: Autosave,
    /// Paper risk desk and journal state (see `paper_desk`).
    pub(super) desk: DeskState,
}

/// A live kline stream's last seen bar, used to tell new price action from
/// the part of the bar that was already there.
#[derive(Debug, Clone, Copy)]
struct SeenBar {
    bar_time: UnixMs,
    high: Price,
    low: Price,
    seen_at: UnixMs,
}

/// Best bid and ask with their displayed quantities.
#[derive(Debug, Clone, Copy)]
struct BookTop {
    received_at: UnixMs,
    bid: (Price, Qty),
    ask: (Price, Qty),
}

/// Tallest the paper drawer may grow before it scrolls.
const DRAWER_MAX_HEIGHT: f32 = 340.0;

/// `paper-practice-<ms>.json` beside the live journal. A counter is added when
/// the name exists or was already handed out, so two runs in one ms differ.
fn unused_practice_path(live_path: &std::path::Path, ms: u64) -> std::path::PathBuf {
    static ISSUED: std::sync::Mutex<BTreeSet<std::path::PathBuf>> =
        std::sync::Mutex::new(BTreeSet::new());
    let mut issued = ISSUED.lock().unwrap_or_else(|e| e.into_inner());
    let mut n = 0u32;
    loop {
        let name = if n == 0 {
            format!("paper-practice-{ms}.json")
        } else {
            format!("paper-practice-{ms}-{n}.json")
        };
        let path = live_path.with_file_name(name);
        if !path.exists() && issued.insert(path.clone()) {
            return path;
        }
        n += 1;
    }
}

/// Fill rows drawn in the journal; the export has all of them.
const MAX_FILL_ROWS: usize = 200;

/// How long a book update stays usable as the live execution quote.
const BOOK_FRESH_MS: u64 = 3_000;
/// Minimum spacing of book quotes sent to the engine.
const BOOK_QUOTE_INTERVAL_MS: u64 = 250;

#[derive(Debug, Default)]
struct LiveFeed {
    /// Orders outside replay are stamped with the wall clock.
    wall_clock: bool,
    bars: BTreeMap<(InstrumentId, Timeframe), SeenBar>,
    books: BTreeMap<InstrumentId, BookTop>,
    /// Receive time of the last book quote given to the engine.
    last_book_quote: BTreeMap<InstrumentId, UnixMs>,
    funding: BTreeMap<InstrumentId, FundingCheck>,
    /// Instruments the engine has frozen for a broken feed (see `sync_paper_feed`).
    gapped: BTreeSet<InstrumentId>,
}

/// Progress of looking up published funding for one instrument.
#[derive(Debug, Clone, Default)]
struct FundingCheck {
    /// Settlements up to here are in the ledger or known not to exist.
    checked_through: UnixMs,
    next_request: Option<std::time::Instant>,
    error: Option<String>,
}

const FUNDING_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(300);
/// A venue may publish a settlement late, so the latest hour stays open.
const FUNDING_PUBLISH_DELAY_MS: u64 = 3_600_000;

/// Without a price for this long, an instrument is treated as not streaming.
const STALE_PRICE_MS: u64 = 60_000;

/// Explicit account kind of a [`PaperSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum AccountKind {
    Live,
    #[default]
    Practice,
}

/// Where the prices in the workspace come from. Only live prices may touch the
/// live account; replay and demo data trade a separate practice account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PriceSource {
    #[default]
    Live,
    Replay,
    Demo,
}

/// The live account while practice data is on screen, and the strategy link
/// of the app session. Neither is swapped with the accounts.
#[derive(Default)]
pub(super) struct PaperAccounts {
    parked_live: Option<Box<PaperSession>>,
    practice_source: PriceSource,
    pub(super) strategies: super::strategy_link::StrategyLink,
}

/// The paper account and the strategy link, handed over together to another layout.
pub struct PaperHandover {
    session: PaperSession,
    strategies: super::strategy_link::StrategyLink,
}

#[derive(Debug, Default)]
struct Autosave {
    /// Where the journal is kept; `None` disables saving.
    path: Option<std::path::PathBuf>,
    saved: Option<(usize, u64, usize)>,
    /// A save running on its own thread, so the UI never waits for the disk.
    running: Option<std::thread::JoinHandle<Result<(), String>>>,
    error: Option<String>,
    /// Bumped by edits that do not add a ledger entry (limits, locks, notes).
    edits: u64,
    last_attempt: Option<std::time::Instant>,
}

const AUTOSAVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Equity high-water marks move without ledger entries; keep them recent too.
const AUTOSAVE_IDLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Which symbol the paper ticket trades: the focused chart's, or a pinned one.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum TicketTarget {
    #[default]
    Follow,
    Pinned(TickerInfo),
}

impl Default for PaperSession {
    fn default() -> Self {
        Self {
            engine: None,
            ticket_target: TicketTarget::Follow,
            ticket_shown: None,
            qty_input: String::new(),
            price_input: String::new(),
            side: PaperOrderSide::Buy,
            kind: TicketOrderKind::Market,
            error: None,
            selected_fill: None,
            fill_links: Vec::new(),
            links_scanned: 0,
            last_export: None,
            account_kind: AccountKind::default(),
            practice_source: None,
            live: LiveFeed::default(),
            autosave: Autosave::default(),
            desk: DeskState::default(),
        }
    }
}

/// Turns feed quantities into order quantities. Live feeds report the value in
/// the quote currency or the coin amount, depending on a setting, while orders
/// are in coins, or in contracts where the instrument has a contract size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeedUnits {
    in_quote: bool,
    contract_size: f64,
}

impl FeedUnits {
    /// Quantities that already are order quantities.
    const ORDER: Self = Self {
        in_quote: false,
        contract_size: 1.0,
    };

    /// Demo sizes follow the same setting as a live feed, but are never in
    /// contracts.
    fn new(ticker: &TickerInfo, demo: bool, unit: SizeUnit) -> Self {
        Self {
            in_quote: unit == SizeUnit::Quote,
            contract_size: ticker
                .contract_size
                .filter(|_| !demo)
                .map_or(1.0, |size| size.as_f64()),
        }
    }

    fn order_qty(self, qty: Qty, price: Price) -> Qty {
        let per_unit = if self.in_quote { price.to_f64() } else { 1.0 } * self.contract_size;
        if per_unit == 1.0 {
            qty
        } else if per_unit > 0.0 {
            Qty::from_f64(qty.to_f64() / per_unit)
        } else {
            Qty::ZERO
        }
    }
}

/// The instrument whose fills a live stream gates. Kline streams gate nothing.
fn gated_instrument(stream: &exchange::adapter::StreamKind) -> Option<InstrumentId> {
    match stream {
        exchange::adapter::StreamKind::Trades { ticker_info }
        | exchange::adapter::StreamKind::Depth { ticker_info, .. } => {
            Some(ticker_info.instrument_id())
        }
        exchange::adapter::StreamKind::Kline { .. } => None,
    }
}

/// Ticket note shown while fills for the ticket's instrument are paused.
fn feed_gap_label(feed_down: bool) -> Option<&'static str> {
    feed_down.then_some("FEED GAP, fills paused")
}

/// Whether settled funding can be looked up for `instrument`.
fn charges_funding(instrument: &InstrumentId) -> bool {
    instrument.market_kind == MarketKind::LinearPerps && supports_funding(instrument.venue)
}

pub(super) fn funding_text(paid_cents: i64) -> String {
    if paid_cents < 0 {
        format!(
            "funding received {}",
            paper_desk::format_dollars(-paid_cents)
        )
    } else {
        format!("funding paid {}", paper_desk::format_dollars(paid_cents))
    }
}

/// Size shown at `price`, or `None` beyond the last level of a partial book.
fn displayed_at(depth: &Depth, side: PaperOrderSide, price: Price) -> Option<Qty> {
    let (level, visible) = match side {
        PaperOrderSide::Buy => (
            depth.bids.get(&price),
            depth
                .bids
                .first_key_value()
                .is_some_and(|(p, _)| price >= *p),
        ),
        PaperOrderSide::Sell => (
            depth.asks.get(&price),
            depth
                .asks
                .last_key_value()
                .is_some_and(|(p, _)| price <= *p),
        ),
    };
    visible.then(|| level.copied().unwrap_or(Qty::ZERO))
}

impl LiveFeed {
    fn fresh_book(&self, instrument: InstrumentId, as_of: UnixMs) -> Option<BookTop> {
        self.books
            .get(&instrument)
            .copied()
            .filter(|top| as_of.saturating_diff(top.received_at) <= BOOK_FRESH_MS)
    }
}

impl PaperSession {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_initialized(&self) -> bool {
        self.engine.is_some()
    }

    pub fn engine(&self) -> Option<&PaperEngine> {
        self.engine.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(crate) fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    pub(super) fn clear_error(&mut self) {
        self.error = None;
    }

    pub(super) fn ticket_target(&self) -> TicketTarget {
        self.ticket_target
    }

    pub(super) fn ticket_shown(&self) -> Option<InstrumentId> {
        self.ticket_shown
    }

    pub(super) fn set_ticket_shown(&mut self, shown: Option<InstrumentId>) {
        self.ticket_shown = shown;
    }

    /// Pin button: the ticket stays on `ticker` whatever chart is focused.
    pub(super) fn pin_ticket(&mut self, ticker: TickerInfo) {
        self.ticket_target = TicketTarget::Pinned(ticker);
        self.ticket_shown = Some(ticker.instrument_id());
    }

    /// Unpin button: the ticket follows the focused chart again.
    pub(super) fn follow_focused_chart(&mut self) {
        self.ticket_target = TicketTarget::Follow;
    }

    /// Test helper: `Some` pins the ticket, `None` makes it follow the focus.
    #[cfg(test)]
    pub fn set_ticket_ticker(&mut self, ticker: Option<TickerInfo>) {
        match ticker {
            Some(ticker) => self.pin_ticket(ticker),
            None => self.follow_focused_chart(),
        }
    }

    /// Clears the typed size and price; side, kind and levels are kept.
    pub(super) fn clear_ticket_inputs(&mut self) {
        self.qty_input.clear();
        self.price_input.clear();
    }

    pub fn qty_input(&self) -> &str {
        &self.qty_input
    }

    pub fn price_input(&self) -> &str {
        &self.price_input
    }

    pub fn side(&self) -> PaperOrderSide {
        self.side
    }

    pub fn kind(&self) -> TicketOrderKind {
        self.kind
    }

    pub fn set_qty_input(&mut self, value: String) {
        self.qty_input = value;
    }

    pub fn set_price_input(&mut self, value: String) {
        self.price_input = value;
    }

    pub fn set_side(&mut self, side: PaperOrderSide) {
        self.side = side;
    }

    pub fn set_kind(&mut self, kind: TicketOrderKind) {
        self.kind = kind;
    }

    pub fn selected_fill(&self) -> Option<FillSelection> {
        self.selected_fill
    }

    pub fn last_export(&self) -> Option<&str> {
        self.last_export.as_deref()
    }

    /// Cached account summary (no ledger refold); see `PaperEngine::live_summary`.
    pub fn live_summary(&self) -> Option<&PaperAccountSummary> {
        self.engine.as_ref().map(|engine| engine.live_summary())
    }

    /// Cached positions (no ledger refold).
    pub fn live_positions(&self) -> &[PaperPosition] {
        self.engine
            .as_ref()
            .map_or(&[], |engine| engine.live_positions())
    }

    /// Cached working orders (no ledger refold).
    pub fn live_working_orders(&self) -> &[PaperWorkingOrder] {
        self.engine
            .as_ref()
            .map_or(&[], |engine| engine.live_working_orders())
    }

    /// Why the engine rejected `order_id`, if it did. Rejections are recorded
    /// in the ledger, so submit calls return `Ok` for them.
    pub(super) fn rejection_reason(&self, order_id: u64) -> Option<String> {
        let ticket = self.engine.as_ref()?.ticket(order_id).ok()??;
        (ticket.status == PaperTicketStatus::Rejected).then(|| {
            ticket
                .rejection_reason
                .unwrap_or_else(|| "order rejected by the paper engine".to_owned())
        })
    }

    /// Key of the cached journal rows: ledger entry count, checksum and linked fills.
    fn render_key(&self) -> RowsKey {
        self.engine.as_ref().map_or((0, 0, 0), |engine| {
            (
                engine.ledger().entries.len(),
                engine.ledger().ledger_checksum,
                self.fill_links.len(),
            )
        })
    }

    pub(super) fn engine_mut(&mut self) -> Result<&mut PaperEngine, String> {
        self.engine
            .as_mut()
            .ok_or_else(|| "paper session not started".to_string())
    }

    fn engine_ref(&self) -> Result<&PaperEngine, String> {
        self.engine
            .as_ref()
            .ok_or_else(|| "paper session not started".to_string())
    }

    /// Start the simulated engine. Refuses to replace a running session
    /// (the ledger is append-only; starting over is a new session object).
    pub fn init(&mut self, config: PaperConfig, started_at: UnixMs) -> Result<(), String> {
        if self.engine.is_some() {
            return Err("paper session already started (simulated ledger only)".to_string());
        }
        let engine = PaperEngine::new(config, started_at).map_err(|e| e.to_string())?;
        self.engine = Some(engine);
        self.error = None;
        self.selected_fill = None;
        self.fill_links.clear();
        self.links_scanned = 0;
        self.last_export = None;
        Ok(())
    }

    /// Starts a fresh engine at `as_of` on this account, keeping its file.
    pub(super) fn restart_engine_at(
        &mut self,
        config: PaperConfig,
        as_of: UnixMs,
    ) -> Result<(), String> {
        let engine = PaperEngine::new(config, as_of).map_err(|e| e.to_string())?;
        self.engine = Some(engine);
        self.error = None;
        self.selected_fill = None;
        self.fill_links.clear();
        self.links_scanned = 0;
        self.last_export = None;
        Ok(())
    }

    /// Copies the ticket settings of `old`: symbol, side, order kind, quantity.
    pub(super) fn carry_ticket_from(&mut self, old: &PaperSession) {
        self.ticket_target = old.ticket_target;
        self.ticket_shown = old.ticket_shown;
        self.side = old.side;
        self.kind = old.kind;
        self.qty_input = old.qty_input.clone();
        self.price_input = old.price_input.clone();
        self.desk.carry_inputs_from(&old.desk);
    }

    /// Start with the drawer's default simulated account ($1,000,000
    /// paper cash, 5 bps taker/maker) at `started_at`.
    pub fn start_default(&mut self, started_at: UnixMs) -> Result<(), String> {
        let config = PaperConfig::new(100_000_000, 5).map_err(|e| e.to_string())?;
        self.init(config, started_at)
    }

    /// Feed one simulated quote; returns how many new fills it created.
    pub fn on_market_quote(
        &mut self,
        quote: PaperMarketQuote,
        scanner: Option<&ScannerSnapshot>,
        replay_time: Option<UnixMs>,
    ) -> Result<usize, String> {
        self.on_market_quote_with_position(
            quote,
            scanner,
            replay_time.map(ReplayPosition::from_clock),
        )
    }

    pub fn on_market_quote_with_position(
        &mut self,
        quote: PaperMarketQuote,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<usize, String> {
        let as_of = quote.as_of;
        let result = self
            .engine_mut()?
            .on_market_quote(quote)
            .map_err(|e| e.to_string());
        match result {
            Ok(_) => {
                self.error = None;
                let exits = self.enforce_risk_exits(as_of);
                if exits > 0 {
                    self.mark_edited();
                }
                Ok(self.observe_new_fills_with_position(scanner, replay_position))
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Closes what the risk limits call for at `as_of`. A failure is logged
    /// and does not fail the quote that caused it. Returns the closing orders.
    fn enforce_risk_exits(&mut self, as_of: UnixMs) -> usize {
        let result = self
            .engine_mut()
            .and_then(|engine| engine.enforce_risk_exits(as_of).map_err(|e| e.to_string()));
        match result {
            Ok(count) => count,
            Err(err) => {
                log::warn!("Paper risk exits not enforced: {err}");
                0
            }
        }
    }

    /// Feed one completed bar at `availability_time`; returns how many
    /// new fills it created.
    pub fn on_bar(
        &mut self,
        instrument: InstrumentId,
        bar: Kline,
        availability_time: UnixMs,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<usize, String> {
        let result = self
            .engine_mut()?
            .on_bar(instrument, bar, availability_time)
            .map_err(|e| e.to_string());
        match result {
            Ok(_) => {
                self.error = None;
                Ok(self.observe_new_fills_with_position(scanner, replay_position))
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Sync the paper clock/quotes from a replay snapshot (the replay
    /// session's own clock). Returns how many new fills were created.
    /// A snapshot behind the paper clock (replay rewound to inspect an
    /// older fill) is skipped, never rewinding the append-only ledger.
    pub fn sync_from_replay(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
        units: FeedUnits,
        scanner: Option<&ScannerSnapshot>,
    ) -> Result<usize, String> {
        let Some(engine) = self.engine.as_ref() else {
            return Ok(0);
        };
        if snapshot.as_of < engine.clock() {
            return Ok(0);
        }
        let result = self
            .engine_mut()?
            .sync_from_replay_snapshot_with(snapshot, |qty, price| units.order_qty(qty, price))
            .map_err(|e| e.to_string());
        match result {
            Ok(_) => {
                self.error = None;
                Ok(self.observe_new_fills_with_position(
                    scanner,
                    Some(ReplayPosition::from_snapshot(snapshot)),
                ))
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Step a [`ReplayPlayer`] once. Every applied event goes to the account
    /// in order, then the batch is finished once, with fills observed.
    pub fn step_replay(
        &mut self,
        player: &mut ReplayPlayer,
        units: FeedUnits,
        scanner: Option<&ScannerSnapshot>,
    ) -> Result<usize, String> {
        let mut first_error = None;
        player
            .step_with(|tick| self.feed_replay_tick(tick, units, &mut first_error))
            .map_err(|e| e.to_string())?;
        let snapshot = player.snapshot();
        self.finish_batch(&snapshot, scanner, first_error)
    }

    /// Passes one replayed event to the account. Keeps the first error and
    /// skips the rest of the batch. An event behind the account clock is
    /// skipped silently, as `sync_from_replay` skips a stale snapshot.
    pub(super) fn feed_replay_tick(
        &mut self,
        tick: ReplayTick<'_>,
        units: FeedUnits,
        first_error: &mut Option<String>,
    ) {
        if first_error.is_some() || self.engine().is_none_or(|e| tick.as_of < e.clock()) {
            return;
        }
        if let Err(err) = self.on_replay_tick(tick, units) {
            *first_error = Some(err);
        }
    }

    pub(super) fn on_replay_tick(
        &mut self,
        tick: ReplayTick<'_>,
        units: FeedUnits,
    ) -> Result<(), String> {
        let result = self
            .engine_mut()?
            .on_replay_tick(tick, |qty, price| units.order_qty(qty, price))
            .map(|_| ())
            .map_err(|e| e.to_string());
        match &result {
            Ok(()) => self.error = None,
            Err(err) => self.error = Some(err.clone()),
        }
        result
    }

    /// Ends a replay batch on the account and observes its new fills with
    /// the batch's position. A snapshot behind the account clock is skipped.
    pub(super) fn finish_replay_tick(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
        scanner: Option<&ScannerSnapshot>,
    ) -> Result<usize, String> {
        if self.engine().is_none_or(|e| snapshot.as_of < e.clock()) {
            return Ok(0);
        }
        let result = self
            .engine_mut()?
            .finish_replay_tick(snapshot)
            .map(|_| ())
            .map_err(|e| e.to_string());
        match result {
            Ok(()) => {
                self.error = None;
                Ok(self.observe_new_fills_with_position(
                    scanner,
                    Some(ReplayPosition::from_snapshot(snapshot)),
                ))
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Finishes a batch whose events were fed by [`Self::feed_replay_tick`].
    /// The first feed error, if any, wins and stays the account error.
    pub(super) fn finish_batch(
        &mut self,
        snapshot: &ReplayPlayerSnapshot,
        scanner: Option<&ScannerSnapshot>,
        first_error: Option<String>,
    ) -> Result<usize, String> {
        let finished = self.finish_replay_tick(snapshot, scanner);
        match first_error {
            Some(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
            None => finished,
        }
    }

    /// Deliver an external fill idempotently, linking any newly applied
    /// fill to `scanner` and `replay_position`.
    pub fn deliver_fill(
        &mut self,
        delivery: PaperFillDelivery,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<PaperFillDeliveryOutcome, String> {
        let result = self
            .engine_mut()?
            .deliver_fill(delivery)
            .map_err(|e| e.to_string());
        match result {
            Ok(outcome) => {
                self.error = None;
                if matches!(outcome, PaperFillDeliveryOutcome::Applied { .. }) {
                    self.observe_new_fills_with_position(scanner, replay_position);
                }
                Ok(outcome)
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Replay a ledger `OrderFilled` entry idempotently, linking any
    /// newly applied fill to `scanner` and `replay_position`.
    pub fn replay_fill_entry(
        &mut self,
        entry: &PaperLedgerEntry,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<PaperFillDeliveryOutcome, String> {
        let result = self
            .engine_mut()?
            .replay_fill_entry(entry)
            .map_err(|e| e.to_string());
        match result {
            Ok(outcome) => {
                self.error = None;
                if matches!(outcome, PaperFillDeliveryOutcome::Applied { .. }) {
                    self.observe_new_fills_with_position(scanner, replay_position);
                }
                Ok(outcome)
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Submit the ticket form as a simulated order at `as_of`, capturing
    /// `scanner`/`replay_time` as the provenance of any fill it creates
    /// immediately. Returns the new order id. Bad form input is rejected
    /// before the engine is touched, so the ledger is unchanged.
    pub fn submit_ticket(
        &mut self,
        ticker: TickerInfo,
        as_of: UnixMs,
        scanner: Option<&ScannerSnapshot>,
        replay_time: Option<UnixMs>,
    ) -> Result<u64, String> {
        self.submit_ticket_with_replay_position(
            ticker,
            as_of,
            scanner,
            replay_time.map(ReplayPosition::from_clock),
        )
    }

    pub fn submit_ticket_with_replay_position(
        &mut self,
        ticker: TickerInfo,
        as_of: UnixMs,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<u64, String> {
        let qty = parse_positive_qty(&self.qty_input)?;
        let request = match self.kind {
            TicketOrderKind::Market => {
                PaperOrderRequest::market(ticker.instrument_id(), self.side, qty)
            }
            TicketOrderKind::Limit => PaperOrderRequest::limit(
                ticker.instrument_id(),
                self.side,
                qty,
                parse_positive_price(&self.price_input)?,
            ),
            TicketOrderKind::StopMarket => PaperOrderRequest::stop_market(
                ticker.instrument_id(),
                self.side,
                qty,
                parse_positive_price(&self.price_input)?,
            ),
        };
        let request = match self.desk.setup_tag() {
            Some(tag) => request.with_client_tag(tag),
            None => request,
        };
        let (stop, target) = self.desk.bracket_levels()?;
        if stop.is_some() || target.is_some() {
            return self.submit_bracket_with_replay_position(
                request,
                stop,
                target,
                as_of,
                scanner,
                replay_position,
            );
        }
        self.submit_order_with_replay_position(request, as_of, scanner, replay_position)
    }

    /// Submit an explicit order request (used by tests and the position
    /// close path), with the same provenance capture as `submit_ticket`.
    pub fn submit_order(
        &mut self,
        request: PaperOrderRequest,
        as_of: UnixMs,
        scanner: Option<&ScannerSnapshot>,
        replay_time: Option<UnixMs>,
    ) -> Result<u64, String> {
        self.submit_order_with_replay_position(
            request,
            as_of,
            scanner,
            replay_time.map(ReplayPosition::from_clock),
        )
    }

    pub fn submit_order_with_replay_position(
        &mut self,
        request: PaperOrderRequest,
        as_of: UnixMs,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<u64, String> {
        let result = self
            .engine_mut()?
            .submit_order(request, as_of)
            .map_err(|e| e.to_string());
        self.record_submit(result, scanner, replay_position)
    }

    /// Submits an entry with a stop and/or target (one OCO child pair per fill).
    pub fn submit_bracket_with_replay_position(
        &mut self,
        entry: PaperOrderRequest,
        stop: Option<Price>,
        target: Option<Price>,
        as_of: UnixMs,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<u64, String> {
        let result = self
            .engine_mut()?
            .submit_bracket(entry, stop, target, as_of)
            .map_err(|e| e.to_string());
        self.record_submit(result, scanner, replay_position)
    }

    /// Shared tail of every submit: clears or sets the error line, links the
    /// fills the submit created, and reports an engine rejection as the error.
    pub(super) fn record_submit(
        &mut self,
        result: Result<u64, String>,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> Result<u64, String> {
        match result {
            Ok(order_id) => {
                self.error = None;
                self.observe_new_fills_with_position(scanner, replay_position);
                if let Some(reason) = self.rejection_reason(order_id) {
                    self.error = Some(reason);
                }
                Ok(order_id)
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Records that persisted state changed without a new ledger entry.
    pub(super) fn mark_edited(&mut self) {
        self.autosave.edits = self.autosave.edits.wrapping_add(1);
    }

    /// Saves the journal when it changed, at most once per second, so a crash
    /// loses no more than the last moment of trading.
    pub(super) fn autosave(&mut self, now: std::time::Instant) {
        if self
            .autosave
            .running
            .as_ref()
            .is_some_and(|save| !save.is_finished())
        {
            return;
        }
        self.finish_autosave();
        let (Some(path), Some(engine)) = (self.autosave.path.clone(), self.engine.as_ref()) else {
            return;
        };
        let revision = (
            engine.ledger().entries.len(),
            self.autosave.edits,
            engine.companion().risk.locks.len(),
        );
        let interval = if self.autosave.saved == Some(revision) {
            AUTOSAVE_IDLE_INTERVAL
        } else {
            AUTOSAVE_INTERVAL
        };
        if self
            .autosave
            .last_attempt
            .is_some_and(|last| now.saturating_duration_since(last) < interval)
        {
            return;
        }
        let copy = Self {
            engine: Some(engine.clone()),
            fill_links: self.fill_links.clone(),
            ..Self::default()
        };
        self.autosave.last_attempt = Some(now);
        self.autosave.saved = Some(revision);
        self.autosave.running = Some(std::thread::spawn(move || copy.save_journal_to_path(&path)));
    }

    /// Waits for a running save and records how it ended.
    fn finish_autosave(&mut self) {
        let Some(save) = self.autosave.running.take() else {
            return;
        };
        let result = save
            .join()
            .unwrap_or_else(|_| Err("the save thread stopped".to_owned()));
        self.autosave.error = result.err().map(|err| {
            log::error!("Paper journal save failed: {err}");
            self.autosave.saved = None;
            format!("PAPER journal not saved: {err}")
        });
    }

    /// Saves now, on this thread. Does nothing without a session and a file.
    pub(super) fn flush(&mut self) -> Result<(), String> {
        self.finish_autosave();
        match (self.autosave.path.clone(), self.engine.is_some()) {
            (Some(path), true) => self.save_journal_to_path(&path),
            _ => Ok(()),
        }
    }

    pub(super) fn save_error(&self) -> Option<&str> {
        self.autosave.error.as_deref()
    }

    fn fresh_live_account() -> Self {
        let mut session = Self {
            account_kind: AccountKind::Live,
            practice_source: None,
            ..Self::default()
        };
        session.live.wall_clock = true;
        session
    }

    /// Whether this is the live account, as opposed to a practice one.
    pub(super) fn is_live_account(&self) -> bool {
        self.account_kind == AccountKind::Live
    }

    /// Whether this session is an active practice account bound to replay or demo data.
    pub(super) fn is_practice_account(&self) -> bool {
        self.account_kind == AccountKind::Practice && self.practice_source.is_some()
    }

    /// Why orders in `instrument` cannot be priced now, if they cannot. A
    /// practice account's clock moves only with its data, so it never is.
    pub(super) fn stale_price(&self, instrument: InstrumentId, now: UnixMs) -> Option<String> {
        if !self.live.wall_clock {
            return None;
        }
        let mark = self.engine.as_ref()?.market_marks().get(&instrument);
        match mark.map(|quote| now.saturating_diff(quote.as_of)) {
            Some(age) if age <= STALE_PRICE_MS => None,
            Some(age) => Some(format!(
                "no price for {instrument} for {} min",
                age / 60_000
            )),
            None => Some(format!("no price for {instrument} yet")),
        }
    }

    /// Instruments with a position or a working order that get no prices.
    pub(super) fn unwatched_instruments(&self, now: UnixMs) -> Vec<String> {
        let held = self
            .live_positions()
            .iter()
            .filter(|p| p.signed_qty_units != 0)
            .map(|p| p.instrument);
        let ordered = self.live_working_orders().iter().map(|o| o.instrument);
        held.chain(ordered)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter_map(|instrument| self.stale_price(instrument, now))
            .collect()
    }

    /// Where the journal is kept, if it is saved at all.
    pub(super) fn journal_path(&self) -> Option<&std::path::Path> {
        self.autosave.path.as_deref()
    }

    /// Instruments whose published funding should be looked up now, with the
    /// time to look from. Works for settlements missed while the app was closed.
    fn due_funding(&mut self, now: std::time::Instant) -> Vec<(InstrumentId, UnixMs)> {
        if !self.live.wall_clock {
            return Vec::new();
        }
        let Some(engine) = self.engine.as_mut() else {
            return Vec::new();
        };
        if engine.start_funding(UnixMs::now()) {
            self.autosave.edits = self.autosave.edits.wrapping_add(1);
        }
        let mut due = Vec::new();
        for position in engine.live_positions() {
            let instrument = position.instrument;
            if !charges_funding(&instrument) {
                continue;
            }
            let check = self.live.funding.entry(instrument).or_default();
            if check.next_request.is_some_and(|at| now < at) {
                continue;
            }
            if let Some(since) = engine.funding_missing_since(&instrument, check.checked_through) {
                check.next_request = Some(now + FUNDING_POLL_INTERVAL);
                due.push((instrument, since));
            }
        }
        due
    }

    /// Charges the settlements a lookup started at `asked_at` returned.
    fn on_funding(
        &mut self,
        instrument: InstrumentId,
        asked_at: UnixMs,
        result: Result<Vec<FundingSettlement>, String>,
    ) {
        let applied = result.and_then(|settlements| {
            // Charges go in order, so a settlement without a price holds back
            // the ones after it.
            let charges: Vec<_> = settlements
                .iter()
                .map_while(|s| {
                    Some(FundingCharge {
                        settled_at: s.settled_at,
                        rate_e10: s.rate_e10,
                        mark_price: s.mark_price?,
                    })
                })
                .collect();
            self.engine_mut()?
                .apply_funding(instrument, &charges, UnixMs::now())
                .map_err(|err| err.to_string())?;
            if charges.len() < settlements.len() {
                return Err("the price at a settlement is not published yet".to_owned());
            }
            Ok(())
        });
        let check = self.live.funding.entry(instrument).or_default();
        match applied {
            Ok(()) => {
                let through = asked_at.as_u64().saturating_sub(FUNDING_PUBLISH_DELAY_MS);
                check.checked_through = check.checked_through.max(UnixMs::from_millis(through));
                check.error = None;
            }
            Err(err) => {
                log::warn!("Paper funding for {instrument} not updated: {err}");
                check.error = Some(err);
            }
        }
    }

    /// Held perpetuals whose funding is missing from the account, and why.
    fn funding_gaps(&self) -> Vec<String> {
        if !self.live.wall_clock {
            return Vec::new();
        }
        self.live_positions()
            .iter()
            .filter(|p| p.instrument.market_kind == MarketKind::LinearPerps)
            .filter_map(|p| {
                let instrument = p.instrument;
                if !charges_funding(&instrument) {
                    return (p.signed_qty_units != 0).then(|| {
                        format!(
                            "Funding is not charged for {instrument}: {} history is not supported.",
                            instrument.venue
                        )
                    });
                }
                let error = self.live.funding.get(&instrument)?.error.as_ref()?;
                Some(format!(
                    "Funding for {instrument} is not up to date, retrying: {error}"
                ))
            })
            .collect()
    }

    /// Lets live trades work through the queue ahead of resting limit orders.
    fn on_live_trades(
        &mut self,
        instrument: InstrumentId,
        trades: &[Trade],
        received_at: UnixMs,
        scanner: impl FnOnce() -> Option<ScannerSnapshot>,
    ) -> Result<usize, String> {
        let Some(engine) = self.engine.as_mut() else {
            return Ok(0);
        };
        let fills = engine
            .on_trade_prints(instrument, trades, received_at)
            .map_err(|err| err.to_string())?;
        if fills.is_empty() {
            return Ok(0);
        }
        Ok(self.observe_new_fills_with_position(scanner().as_ref(), None))
    }

    /// Feeds a live kline update. Only price action that is new since the
    /// previous update of this stream may fill an order: the bar's running
    /// high and low can predate the order.
    fn on_live_kline(
        &mut self,
        instrument: InstrumentId,
        timeframe: Timeframe,
        kline: Kline,
        received_at: UnixMs,
        scanner: Option<&ScannerSnapshot>,
    ) -> Result<usize, String> {
        let Some(engine) = self.engine.as_ref() else {
            return Ok(0);
        };
        let as_of = received_at.max(engine.clock());
        let seen = self.live.bars.insert(
            (instrument, timeframe),
            SeenBar {
                bar_time: kline.time,
                high: kline.high,
                low: kline.low,
                seen_at: as_of,
            },
        );
        if let Some(seen) = seen
            && kline.time < seen.bar_time
        {
            // A late correction of an older bar is not a current price.
            self.live.bars.insert((instrument, timeframe), seen);
            return Ok(0);
        }
        if self
            .live
            .last_book_quote
            .get(&instrument)
            .is_some_and(|quoted| as_of.saturating_diff(*quoted) <= BOOK_FRESH_MS)
        {
            return Ok(0);
        }

        // Start of the period covered by extremes that count as new. The engine
        // hides them from any order placed after it.
        let (since, high, low) = match seen {
            Some(seen) if seen.bar_time == kline.time => (
                seen.seen_at,
                (kline.high > seen.high).then_some(kline.high),
                (kline.low < seen.low).then_some(kline.low),
            ),
            _ => (kline.time, Some(kline.high), Some(kline.low)),
        };
        let mut update = kline;
        update.time = since;
        update.open = kline.close;
        update.high = high.unwrap_or(kline.close);
        update.low = low.unwrap_or(kline.close);
        self.on_bar(instrument, update, as_of, scanner, None)
    }

    /// Records the live top of book and, when the account has something at
    /// stake in the instrument, quotes the engine with it.
    fn on_live_book(
        &mut self,
        instrument: InstrumentId,
        top: BookTop,
        scanner: impl FnOnce() -> Option<ScannerSnapshot>,
    ) -> Result<usize, String> {
        self.live.books.insert(instrument, top);
        let Some(engine) = self.engine.as_ref() else {
            return Ok(0);
        };
        let at_stake = engine
            .live_working_orders()
            .iter()
            .any(|order| order.instrument == instrument)
            || engine
                .live_positions()
                .iter()
                .any(|p| p.instrument == instrument && p.signed_qty_units != 0);
        let throttled = self
            .live
            .last_book_quote
            .get(&instrument)
            .is_some_and(|last| {
                // A clock that stepped back must not silence the book.
                *last <= top.received_at
                    && top.received_at.saturating_diff(*last) < BOOK_QUOTE_INTERVAL_MS
            });
        if !at_stake || throttled {
            return Ok(0);
        }
        self.quote_from_book(instrument, top, top.received_at, scanner().as_ref())
    }

    fn quote_from_book(
        &mut self,
        instrument: InstrumentId,
        top: BookTop,
        as_of: UnixMs,
        scanner: Option<&ScannerSnapshot>,
    ) -> Result<usize, String> {
        self.live
            .last_book_quote
            .insert(instrument, top.received_at);
        let as_of = as_of.max(self.engine_ref()?.clock());
        let quote = PaperMarketQuote::mid_or_mark(instrument, as_of, top.bid.0, top.ask.0)
            .with_available_liquidity(Some(top.bid.1), Some(top.ask.1));
        self.on_market_quote_with_position(quote, scanner, None)
    }

    pub fn cancel_order(&mut self, order_id: u64, as_of: UnixMs) -> Result<(), String> {
        let result = self
            .engine_mut()?
            .cancel_order(order_id, as_of, "cancelled from paper drawer")
            .map_err(|e| e.to_string());
        match result {
            Ok(()) => {
                self.error = None;
                Ok(())
            }
            Err(err) => {
                self.error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Capture provenance for every ledger fill not linked yet. A fill
    /// only links to `scanner` when the snapshot's instrument is the
    /// fill's instrument and its bounds are valid.
    pub fn observe_new_fills(
        &mut self,
        scanner: Option<&ScannerSnapshot>,
        replay_time: Option<UnixMs>,
    ) -> usize {
        self.observe_new_fills_with_position(scanner, replay_time.map(ReplayPosition::from_clock))
    }

    pub fn observe_new_fills_with_position(
        &mut self,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> usize {
        let Some(engine) = self.engine.as_ref() else {
            return 0;
        };
        let mut created = 0usize;
        let entries = &engine.ledger().entries;
        let unscanned = entries.get(self.links_scanned..).unwrap_or_default();
        self.links_scanned = entries.len();
        for entry in unscanned {
            let PaperLedgerEventKind::OrderFilled {
                order_id,
                fill_id,
                instrument,
                fill_qty,
                fill_price,
                ..
            } = entry.kind
            else {
                continue;
            };
            let selection = FillSelection {
                ledger_event_index: entry.index,
                fill_id,
                order_id,
            };
            if self
                .fill_links
                .iter()
                .any(|link| link.selection == selection)
            {
                continue;
            }
            let snapshot = scanner.filter(|snapshot| {
                snapshot.highlight.instrument == instrument && snapshot.highlight.is_valid()
            });
            self.fill_links.push(FillLink {
                selection,
                instrument,
                fill_price,
                fill_qty,
                ledger_time: entry.timestamp,
                replay_time: replay_position.map(|pos| pos.as_of),
                replay_position,
                scanner: snapshot.cloned(),
            });
            created += 1;
        }
        created
    }

    /// Serialize the persisted paper engine journal together with all
    /// captured fill provenance links for crash/restart recovery.
    /// Persistence requires structural validity only (paper labels,
    /// fees, marker/ledger reconciliation, ambiguous tie-breaks,
    /// checksums via the engine journal): a fill created outside
    /// replay or without a linked scanner zone still persists, while
    /// `validate_journal_review` / validated export continue to flag
    /// it as review-incomplete. This keeps the shutdown save in
    /// `main.rs` from silently dropping live-path journals.
    pub fn to_journal_json(&self) -> Result<String, String> {
        let engine = self.engine_ref()?;
        let rows = self.validate_journal_structure()?;
        if self.fill_links.len() != rows.len() {
            return Err(format!(
                "cannot persist journal: fill_links count {} != fill rows {}",
                self.fill_links.len(),
                rows.len()
            ));
        }
        for row in &rows {
            if self.fill_link(row.selection).is_none() {
                return Err(format!(
                    "cannot persist unlinked fill #{} (order #{})",
                    row.selection.fill_id, row.selection.order_id
                ));
            }
        }
        for link in &self.fill_links {
            if !rows.iter().any(|row| row.selection == link.selection) {
                return Err(format!(
                    "cannot persist orphan fill link {:?}",
                    link.selection
                ));
            }
        }
        let journal = engine.persisted_journal().map_err(|e| e.to_string())?;
        let bundle = PersistedPaperSessionJournal {
            journal,
            fill_links: self
                .fill_links
                .iter()
                .map(PersistedFillLink::from)
                .collect(),
        };
        serde_json::to_string(&bundle).map_err(|e| e.to_string())
    }

    /// Restore a `PaperSession` from persisted JSON, verifying both the
    /// ledger/client-order-state integrity (including its checksum,
    /// in the engine journal) and every persisted fill link against
    /// the ledger. Loads structurally sound journals even when a fill
    /// lacks scanner/replay provenance; call `validate_journal_review`
    /// for strict M5.5 completeness.
    pub fn from_journal_json(json: &str) -> Result<Self, String> {
        let bundle: PersistedPaperSessionJournal =
            serde_json::from_str(json).map_err(|e| e.to_string())?;
        let engine =
            PaperEngine::from_persisted_journal(bundle.journal).map_err(|e| e.to_string())?;
        validate_paper_label_distinct(engine.paper_label())?;
        let mut fill_links: Vec<FillLink> = Vec::with_capacity(bundle.fill_links.len());
        for persisted in bundle.fill_links {
            let link = FillLink::try_from(persisted)?;
            if let (Some(rt), Some(rp)) = (link.replay_time, link.replay_position)
                && rt != rp.as_of
            {
                return Err(format!(
                    "persisted fill link {:?} replay_time {} != replay_position {}",
                    link.selection,
                    rt.as_u64(),
                    rp.as_of.as_u64()
                ));
            }
            if fill_links
                .iter()
                .any(|existing| existing.selection == link.selection)
            {
                return Err(format!(
                    "duplicate persisted fill link {:?}",
                    link.selection
                ));
            }
            let matches_ledger = engine.ledger().entries.iter().any(|entry| {
                entry.index == link.selection.ledger_event_index
                    && entry.timestamp == link.ledger_time
                    && matches!(
                        entry.kind,
                        PaperLedgerEventKind::OrderFilled {
                            order_id,
                            fill_id,
                            instrument,
                            fill_qty,
                            fill_price,
                            ..
                        } if order_id == link.selection.order_id
                            && fill_id == link.selection.fill_id
                            && instrument == link.instrument
                            && fill_qty == link.fill_qty
                            && fill_price == link.fill_price
                    )
            });
            if !matches_ledger {
                return Err(format!(
                    "persisted fill link {:?} does not match ledger",
                    link.selection
                ));
            }
            fill_links.push(link);
        }
        let session = Self {
            engine: Some(engine),
            fill_links,
            ..Self::default()
        };
        let _ = session.validate_journal_structure()?;
        Ok(session)
    }

    pub fn save_journal_to_path(&self, path: &std::path::Path) -> Result<(), String> {
        let json = self.to_journal_json()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create session journal dir: {e}"))?;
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
            return Err(format!("write session journal: {e}"));
        }
        Ok(())
    }

    pub fn load_journal_from_path(path: &std::path::Path) -> Result<Self, String> {
        let json =
            std::fs::read_to_string(path).map_err(|e| format!("read session journal: {e}"))?;
        Self::from_journal_json(&json)
    }

    pub fn tickets(&self) -> Result<Vec<PaperTicket>, String> {
        self.engine_ref()?.tickets().map_err(|e| e.to_string())
    }

    pub fn working_orders(&self) -> Result<Vec<PaperWorkingOrder>, String> {
        self.engine_ref()?
            .working_orders()
            .map_err(|e| e.to_string())
    }

    pub fn positions(&self) -> Result<Vec<PaperPosition>, String> {
        self.engine_ref()?.positions().map_err(|e| e.to_string())
    }

    pub fn chart_markers(&self) -> Result<Vec<PaperChartMarker>, String> {
        self.engine_ref()?
            .chart_markers()
            .map_err(|e| e.to_string())
    }

    pub fn fee_entries(&self) -> Result<Vec<PaperFeeEntry>, String> {
        self.engine_ref()?.fee_entries().map_err(|e| e.to_string())
    }

    pub fn summary(&self) -> Result<PaperAccountSummary, String> {
        self.engine_ref()?.summary().map_err(|e| e.to_string())
    }

    pub fn ledger_entries(&self) -> Vec<PaperLedgerEntry> {
        self.engine
            .as_ref()
            .map(|engine| engine.ledger().entries.clone())
            .unwrap_or_default()
    }

    /// Journal rows derived from the ledger's `OrderFilled` events,
    /// joined with chart markers, fee entries, ambiguous-bar events,
    /// scanner snapshots, and replay positions.
    pub fn journal_rows(&self) -> Result<Vec<JournalRow>, String> {
        let engine = self.engine_ref()?;
        validate_paper_label_distinct(engine.paper_label())?;
        if engine.transport().is_live() || engine.transport().can_instantiate_live_transport() {
            return Err("paper engine cannot run on a live transport".to_string());
        }
        let markers = engine.chart_markers().map_err(|e| e.to_string())?;
        let fee_entries = engine.fee_entries().map_err(|e| e.to_string())?;
        let mut ambiguous_events: Vec<(UnixMs, InstrumentId, AmbiguousBarDetail)> = Vec::new();
        let mut rows = Vec::new();

        for entry in &engine.ledger().entries {
            match &entry.kind {
                PaperLedgerEventKind::AmbiguousBarEvaluated {
                    instrument,
                    bar_high,
                    bar_low,
                    tie_break,
                    competing_order_ids,
                    resolved_order_id,
                } => {
                    ambiguous_events.push((
                        entry.timestamp,
                        *instrument,
                        AmbiguousBarDetail {
                            ledger_event_index: entry.index,
                            bar_low: *bar_low,
                            bar_high: *bar_high,
                            tie_break: *tie_break,
                            competing_order_ids: competing_order_ids.clone(),
                            resolved_order_id: *resolved_order_id,
                        },
                    ));
                }
                PaperLedgerEventKind::OrderFilled {
                    order_id,
                    fill_id,
                    instrument,
                    side,
                    liquidity,
                    fill_qty,
                    fill_price,
                    notional_cents,
                    fee_bps,
                    fee_cents,
                    gross_realized_pnl_cents,
                    ..
                } => {
                    validate_paper_label_distinct(&entry.paper_label)?;
                    if entry.transport.is_live() {
                        return Err(format!(
                            "ledger entry #{} has non-paper transport {}",
                            entry.index, entry.transport
                        ));
                    }
                    let selection = FillSelection {
                        ledger_event_index: entry.index,
                        fill_id: *fill_id,
                        order_id: *order_id,
                    };
                    let marker = markers
                        .iter()
                        .find(|marker| {
                            marker.ledger_event_index == entry.index
                                && marker.fill_id == Some(*fill_id)
                                && marker.order_id == *order_id
                        })
                        .ok_or_else(|| {
                            format!(
                                "missing chart marker for fill #{fill_id} (order #{order_id}, ledger #{})",
                                entry.index
                            )
                        })?;
                    validate_paper_label_distinct(&marker.paper_label)?;
                    let fee = fee_entries
                        .iter()
                        .find(|fee| {
                            fee.ledger_event_index == entry.index
                                && fee.fill_id == *fill_id
                                && fee.order_id == *order_id
                        })
                        .ok_or_else(|| {
                            format!(
                                "missing fee entry for fill #{fill_id} (order #{order_id}, ledger #{})",
                                entry.index
                            )
                        })?;
                    validate_paper_label_distinct(&fee.paper_label)?;
                    if fee.instrument != *instrument
                        || fee.side != *side
                        || fee.liquidity != *liquidity
                        || fee.notional_cents != *notional_cents
                        || fee.fee_bps != *fee_bps
                        || fee.fee_cents != *fee_cents
                    {
                        return Err(format!(
                            "fee entry mismatch on fill #{fill_id} ledger #{}",
                            entry.index
                        ));
                    }
                    let computed_fee = expected_fee_cents(*notional_cents, *fee_bps)?;
                    if fee.fee_cents != computed_fee {
                        return Err(format!(
                            "fee calculation mismatch on fill #{fill_id} ledger #{}: recorded {}c != expected {}c",
                            entry.index, fee.fee_cents, computed_fee
                        ));
                    }
                    // Verify the marker against the ledger/fee entries
                    // instead of trusting it: net must be exactly
                    // ledger gross minus the fee entry's fee.
                    let expected_net_cents = gross_realized_pnl_cents
                        .checked_sub(fee.fee_cents)
                        .ok_or_else(|| {
                            format!(
                                "fee/pnl overflow on fill #{fill_id} ledger #{}",
                                entry.index
                            )
                        })?;
                    if marker.fee_cents != fee.fee_cents
                        || marker.gross_realized_pnl_cents != *gross_realized_pnl_cents
                        || marker.net_realized_pnl_cents != expected_net_cents
                        || marker.instrument != *instrument
                        || marker.time != entry.timestamp
                        || marker.price != *fill_price
                        || marker.side != *side
                        || marker.qty != *fill_qty
                    {
                        return Err(format!(
                            "chart marker mismatch on fill #{fill_id} ledger #{}: marker (fee={}, gross={}, net={}, instrument={}, time={}, price={}, side={}, qty={}) != ledger/fee (fee={}, gross={}, net={expected_net_cents}, instrument={instrument}, time={}, price={}, side={side}, qty={})",
                            entry.index,
                            marker.fee_cents,
                            marker.gross_realized_pnl_cents,
                            marker.net_realized_pnl_cents,
                            marker.instrument,
                            marker.time.as_u64(),
                            marker.price.to_f64(),
                            marker.side,
                            marker.qty.to_f64(),
                            fee.fee_cents,
                            gross_realized_pnl_cents,
                            entry.timestamp.as_u64(),
                            fill_price.to_f64(),
                            fill_qty.to_f64(),
                        ));
                    }
                    let link = self.fill_link(selection);
                    let scanner_snapshot = link.and_then(|l| l.scanner.clone());
                    let replay_position = link.and_then(|l| {
                        l.replay_position
                            .or_else(|| l.replay_time.map(ReplayPosition::from_clock))
                    });
                    let ambiguous_bar_detail = ambiguous_events
                        .iter()
                        .rev()
                        .find(|(ts, inst, detail)| {
                            *ts == entry.timestamp
                                && *inst == *instrument
                                && detail.ledger_event_index < entry.index
                                && (detail.resolved_order_id == Some(*order_id)
                                    || detail.competing_order_ids.contains(order_id))
                        })
                        .map(|(_, _, detail)| detail.clone());
                    let ambiguous_bar = ambiguous_bar_detail.is_some();
                    let assumed_tie_break = ambiguous_bar_detail.as_ref().map(|d| d.tie_break);

                    rows.push(JournalRow {
                        selection,
                        paper_label: entry.paper_label.clone(),
                        transport: entry.transport,
                        timestamp: entry.timestamp,
                        instrument: *instrument,
                        side: *side,
                        liquidity: *liquidity,
                        fill_qty: *fill_qty,
                        fill_price: *fill_price,
                        notional_cents: *notional_cents,
                        fee_bps: fee.fee_bps,
                        fee_cents: fee.fee_cents,
                        gross_realized_pnl_cents: *gross_realized_pnl_cents,
                        net_realized_pnl_cents: expected_net_cents,
                        marker_id: Some(marker.marker_id),
                        scanner_snapshot,
                        replay_position,
                        ambiguous_bar,
                        assumed_tie_break,
                        ambiguous_bar_detail,
                    });
                }
                _ => {}
            }
        }
        Ok(rows)
    }

    /// Structural journal validation (the persistence bar): persistent
    /// PAPER labels distinct from replay/live, non-live transports,
    /// marker/fee/ledger reconciliation (including
    /// `net == gross - fee` and fee calculation), configured fee bps,
    /// summary fee/P&L totals, and resolved ambiguous bars carrying
    /// their assumed tie-break. Scanner/replay provenance is *not*
    /// required here, so fills from the live kline/ticket paths
    /// persist and reload; see `validate_journal_review`.
    pub fn validate_journal_structure(&self) -> Result<Vec<JournalRow>, String> {
        let engine = self.engine_ref()?;
        let summary = self.summary()?;
        validate_paper_label_distinct(&summary.paper_label)?;
        if summary.transport.is_live() {
            return Err("summary transport cannot be live".to_string());
        }
        for order in self.working_orders()? {
            validate_paper_label_distinct(&order.paper_label)?;
            if order.transport.is_live() {
                return Err(format!(
                    "working order #{} has live transport",
                    order.order_id
                ));
            }
        }
        for pos in self.positions()? {
            validate_paper_label_distinct(&pos.paper_label)?;
            if pos.transport.is_live() {
                return Err(format!("position {} has live transport", pos.instrument));
            }
        }

        let rows = self.journal_rows()?;
        let fee_entries = self.fee_entries()?;
        if fee_entries.len() != rows.len() {
            return Err(format!(
                "fee entry count {} != journal fill count {}",
                fee_entries.len(),
                rows.len()
            ));
        }
        let config = engine.config();
        let mut total_fees_cents = 0i64;
        let mut total_gross_pnl_cents = 0i64;
        let mut total_net_pnl_cents = 0i64;
        for row in &rows {
            row.validate_structure()?;
            let expected_bps = match row.liquidity {
                PaperLiquidityRole::Maker => config.maker_fee_bps,
                PaperLiquidityRole::Taker => config.taker_fee_bps,
            };
            if row.fee_bps != expected_bps {
                return Err(format!(
                    "fill #{} fee_bps {} != configured {:?} fee_bps {}",
                    row.selection.fill_id, row.fee_bps, row.liquidity, expected_bps
                ));
            }
            total_fees_cents = total_fees_cents
                .checked_add(row.fee_cents)
                .ok_or_else(|| "journal total fee overflow".to_string())?;
            total_gross_pnl_cents = total_gross_pnl_cents
                .checked_add(row.gross_realized_pnl_cents)
                .ok_or_else(|| "journal gross pnl overflow".to_string())?;
            total_net_pnl_cents = total_net_pnl_cents
                .checked_add(row.net_realized_pnl_cents)
                .ok_or_else(|| "journal net pnl overflow".to_string())?;
        }
        // Funding belongs to a position, not to a fill.
        total_net_pnl_cents = total_net_pnl_cents
            .checked_sub(summary.total_funding_cents)
            .ok_or_else(|| "journal net pnl overflow".to_string())?;
        if total_fees_cents != summary.total_fees_cents
            || total_gross_pnl_cents != summary.gross_realized_pnl_cents
            || total_net_pnl_cents != summary.net_realized_pnl_cents
        {
            return Err(format!(
                "journal/summary P&L or fee reconciliation mismatch: journal (fees={total_fees_cents}, gross={total_gross_pnl_cents}, net={total_net_pnl_cents}) != summary (fees={}, gross={}, net={})",
                summary.total_fees_cents,
                summary.gross_realized_pnl_cents,
                summary.net_realized_pnl_cents
            ));
        }

        // Every resolved ambiguous bar in the ledger must appear in the
        // journal with `ambiguous_bar == true` and `assumed_tie_break == Some(...)`.
        for entry in &engine.ledger().entries {
            if let PaperLedgerEventKind::AmbiguousBarEvaluated {
                instrument,
                tie_break,
                resolved_order_id: Some(resolved_id),
                ..
            } = entry.kind
            {
                let matched = rows.iter().find(|row| {
                    row.timestamp == entry.timestamp
                        && row.instrument == instrument
                        && row.selection.order_id == resolved_id
                });
                let Some(row) = matched else {
                    return Err(format!(
                        "resolved ambiguous bar at {}ms order #{resolved_id} missing from journal",
                        entry.timestamp.as_u64()
                    ));
                };
                if !row.ambiguous_bar || row.assumed_tie_break != Some(tie_break) {
                    return Err(format!(
                        "ambiguous fill #{} lacks tie-break flag {tie_break:?}",
                        row.selection.fill_id
                    ));
                }
            }
        }

        Ok(rows)
    }

    /// Strict M5.5 review/export completeness: structural validity
    /// plus, for every fill, a valid scanner snapshot link and a
    /// replay position link (ambiguous tie-breaks are already
    /// enforced structurally and re-checked per row). Drives the
    /// review line on screen and `REVIEW_STATUS` in the journal CSV.
    pub fn validate_journal_review(&self) -> Result<Vec<JournalRow>, String> {
        let rows = self.validate_journal_structure()?;
        for row in &rows {
            row.validate_review()?;
        }
        Ok(rows)
    }

    pub fn journal_lines(&self) -> Vec<String> {
        match self.journal_rows() {
            Ok(rows) => rows.iter().map(JournalRow::line).collect(),
            Err(err) => vec![format!("Journal unavailable: {err}")],
        }
    }

    pub fn fill_link(&self, selection: FillSelection) -> Option<&FillLink> {
        self.fill_links
            .iter()
            .find(|link| link.selection == selection)
    }

    #[cfg(test)]
    pub(super) fn set_fill_link_scanner_for_test(
        &mut self,
        selection: FillSelection,
        scanner: Option<ScannerSnapshot>,
    ) {
        if let Some(link) = self
            .fill_links
            .iter_mut()
            .find(|link| link.selection == selection)
        {
            link.scanner = scanner;
        }
        self.desk.invalidate_rows();
    }

    /// Select a journal fill by exact ledger identity. A selection that
    /// does not match any journal row (wrong fill/order/ledger index)
    /// is an error and leaves the current selection untouched.
    pub fn select_fill(&mut self, selection: FillSelection) -> Result<FillLink, String> {
        let rows = self.journal_rows()?;
        let row = rows
            .iter()
            .find(|row| row.selection == selection)
            .ok_or_else(|| {
                format!(
                    "journal fill ledger #{} fill #{} order #{} not found",
                    selection.ledger_event_index, selection.fill_id, selection.order_id
                )
            })?;
        self.selected_fill = Some(selection);
        Ok(self.fill_link(selection).cloned().unwrap_or(FillLink {
            selection,
            instrument: row.instrument,
            fill_price: row.fill_price,
            fill_qty: row.fill_qty,
            ledger_time: row.timestamp,
            replay_time: row.replay_position.map(|pos| pos.as_of),
            replay_position: row.replay_position,
            scanner: row.scanner_snapshot.clone(),
        }))
    }

    /// CSV journal + positions export generated from the same ledger
    /// fold as the on-screen rows: every FILL row carries the exact
    /// ledger_event_index/fill_id/order_id shown on screen, fee line,
    /// scanner snapshot reference, replay position, ambiguous-bar flag,
    /// assumed tie-break, and persistent PAPER label; every POSITION row
    /// carries the on-screen position's signed quantity and P&L cents.
    pub fn export_journal_csv(&mut self) -> Result<String, String> {
        let rows = self.journal_rows()?;
        let positions = self.positions()?;
        let summary = self.summary()?;
        let engine = self.engine_ref()?;
        validate_paper_label_distinct(&summary.paper_label)?;
        let review_status = match self.validate_journal_review() {
            Ok(_) => "PASS".to_string(),
            Err(err) => format!("FAIL:{}", csv_escape(&err)),
        };
        let mut out = String::new();
        out.push_str(&format!(
            "# MODE=PAPER,LABEL={},TRANSPORT={},ACCOUNT={},LEDGER_CHECKSUM={:#018x},AS_OF={},DEFAULT_TIE_BREAK={:?},AMBIGUOUS_BAR_COUNT={},REVIEW_STATUS={}\n",
            csv_escape(summary.paper_label.as_str()),
            summary.transport.label(),
            csv_escape(&engine.ledger().account_id),
            engine.ledger().ledger_checksum,
            summary.as_of.as_u64(),
            summary.ambiguous_bar_tie_break,
            summary.ambiguous_bar_count,
            review_status,
        ));
        // Comment lines, like the MODE line above, so row readers skip them.
        match self.desk.costs(engine) {
            Ok(costs) => {
                out.push_str(
                    "# COSTS_FIELDS,FEES_E8,FUNDING_E8,NET_E8,TAKER_ONLY_NET_E8,DIFFERENCE_E8,FILLS,PASSIVE_SHARE_BPS\n",
                );
                out.push_str(&format!(
                    "# COSTS,{},{},{},{},{},{},{}\n",
                    costs.fees_e8,
                    costs.funding_e8,
                    costs.net_e8,
                    costs.taker_only_net_e8,
                    costs.difference_e8,
                    costs.fills,
                    costs.passive_fill_share_bps,
                ));
            }
            Err(err) => out.push_str(&format!("# COSTS,FAIL,{}\n", csv_escape(&err))),
        }
        out.push_str(
            "RECORD_TYPE,LEDGER_EVENT_INDEX,FILL_ID,ORDER_ID,MODE,TIME_MS,INSTRUMENT,SIDE,QTY,PRICE,NOTIONAL_CENTS,FEE_CENTS,GROSS_REALIZED_PNL_CENTS,SIGNED_QTY_UNITS,UNREALIZED_PNL_CENTS,TOTAL_PNL_CENTS,TRANSPORT,LIQUIDITY,FEE_BPS,NET_REALIZED_PNL_CENTS,SCANNER_ZONE_ID,SCANNER_TIMEFRAME,SCANNER_LOWER,SCANNER_UPPER,SCANNER_LINK_GROUP,SCANNER_PANE_UUID,REPLAY_TIME_MS,REPLAY_EVENT_COUNT,REPLAY_SEQUENCE,REPLAY_SNAPSHOT_CHECKSUM,AMBIGUOUS_BAR,ASSUMED_TIE_BREAK,AMBIGUOUS_COMPETING_ORDERS,REVIEW_STATUS\n",
        );
        for row in &rows {
            let (zone_id, tf, lower, upper, link_group, pane_uuid) = match &row.scanner_snapshot {
                Some(snap) => (
                    csv_escape(&snap.highlight.zone_id),
                    snap.highlight.timeframe.to_string(),
                    format!("{:.8}", snap.highlight.lower.to_f64()),
                    format!("{:.8}", snap.highlight.upper.to_f64()),
                    snap.link_group
                        .map_or_else(String::new, |g| format!("{g:?}")),
                    snap.pane_uuid.map_or_else(String::new, |u| u.to_string()),
                ),
                None => (
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                ),
            };
            let (rp_time, rp_events, rp_seq, rp_chk) = match row.replay_position {
                Some(pos) => (
                    pos.as_of.as_u64().to_string(),
                    pos.applied_event_count
                        .map_or_else(String::new, |c| c.to_string()),
                    pos.last_sequence
                        .map_or_else(String::new, |s| s.to_string()),
                    pos.snapshot_checksum
                        .map_or_else(String::new, |c| format!("{c:#018x}")),
                ),
                None => (
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                    "MISSING".to_string(),
                ),
            };
            let tie_break = match row.assumed_tie_break {
                Some(tb) => format!("{tb:?}"),
                None if row.ambiguous_bar => "MISSING".to_string(),
                None => String::new(),
            };
            let competing = row
                .ambiguous_bar_detail
                .as_ref()
                .map_or_else(String::new, |d| {
                    d.competing_order_ids
                        .iter()
                        .map(u64::to_string)
                        .collect::<Vec<_>>()
                        .join(";")
                });
            let row_review = match row.validate_review() {
                Ok(()) => "OK".to_string(),
                Err(err) => csv_escape(&format!("FAIL:{err}")),
            };
            out.push_str(&format!(
                "FILL,{},{},{},{},{},{},{},{:.8},{:.8},{},{},{},,,,{},{:?},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                row.selection.ledger_event_index,
                row.selection.fill_id,
                row.selection.order_id,
                csv_escape(row.paper_label.as_str()),
                row.timestamp.as_u64(),
                csv_escape(&row.instrument.to_string()),
                row.side,
                row.fill_qty.to_f64(),
                row.fill_price.to_f64(),
                row.notional_cents,
                row.fee_cents,
                row.gross_realized_pnl_cents,
                row.transport.label(),
                row.liquidity,
                row.fee_bps,
                row.net_realized_pnl_cents,
                zone_id,
                tf,
                lower,
                upper,
                link_group,
                pane_uuid,
                rp_time,
                rp_events,
                rp_seq,
                rp_chk,
                row.ambiguous_bar,
                tie_break,
                csv_escape(&competing),
                row_review,
            ));
        }
        for position in &positions {
            out.push_str(&format!(
                "POSITION,,,,{},{},{},{:?},{:.8},{:.8},{},{},{},{},{},{},{},,,,,,,,,,,,,,,,OK\n",
                csv_escape(position.paper_label.as_str()),
                summary.as_of.as_u64(),
                csv_escape(&position.instrument.to_string()),
                position.side,
                position.abs_qty.to_f64(),
                position.avg_entry_price.map_or(0.0, |price| price.to_f64()),
                position.open_cost_cents,
                position.fees_paid_cents,
                position.gross_realized_pnl_cents,
                position.signed_qty_units,
                position.unrealized_pnl_cents,
                position.total_pnl_cents,
                position.transport.label(),
            ));
        }
        for entry in &engine.ledger().entries {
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
                out.push_str(&format!(
                    "FUNDING,{},,,{},{},{},{},{:.8},{:.8},{notional_cents},0,0,{signed_qty_units},0,{},{},,,,,,,,,,,,,,,,,OK\n",
                    entry.index,
                    csv_escape(entry.paper_label.as_str()),
                    settled_at.as_u64(),
                    csv_escape(&instrument.to_string()),
                    if *signed_qty_units > 0 { "Long" } else { "Short" },
                    Qty::from_units(signed_qty_units.abs()).to_f64(),
                    mark_price.to_f64(),
                    -funding_cents,
                    entry.transport.label(),
                ));
            }
        }
        self.last_export = Some(out.clone());
        self.error = None;
        Ok(out)
    }

    /// CSV export behind the journal button. Label, fee, P&L and tie-break
    /// errors reject it. A fill without a scanner snapshot or replay position,
    /// which is normal for live trading, is exported and flagged `MISSING`
    /// with a failed `REVIEW_STATUS`.
    pub fn export_validated_journal_csv(&mut self) -> Result<String, String> {
        self.validate_journal_structure()?;
        self.export_journal_csv()
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedScannerSnapshot {
    zone_id: String,
    instrument: InstrumentId,
    timeframe: Timeframe,
    lower: Price,
    upper: Price,
    pane_uuid: Option<uuid::Uuid>,
    link_group: Option<LinkGroup>,
}

impl From<&ScannerSnapshot> for PersistedScannerSnapshot {
    fn from(snap: &ScannerSnapshot) -> Self {
        Self {
            zone_id: snap.highlight.zone_id.clone(),
            instrument: snap.highlight.instrument,
            timeframe: snap.highlight.timeframe,
            lower: snap.highlight.lower,
            upper: snap.highlight.upper,
            pane_uuid: snap.pane_uuid,
            link_group: snap.link_group,
        }
    }
}

impl TryFrom<PersistedScannerSnapshot> for ScannerSnapshot {
    type Error = String;

    fn try_from(persisted: PersistedScannerSnapshot) -> Result<Self, Self::Error> {
        let highlight = ZoneHighlight {
            zone_id: persisted.zone_id,
            instrument: persisted.instrument,
            timeframe: persisted.timeframe,
            lower: persisted.lower,
            upper: persisted.upper,
        };
        if !highlight.is_valid() {
            return Err("persisted scanner snapshot has invalid price bounds".to_string());
        }
        Ok(Self {
            highlight,
            pane_uuid: persisted.pane_uuid,
            link_group: persisted.link_group,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedFillLink {
    ledger_event_index: u64,
    fill_id: u64,
    order_id: u64,
    instrument: InstrumentId,
    fill_price: Price,
    fill_qty: Qty,
    ledger_time: UnixMs,
    replay_time: Option<UnixMs>,
    replay_position: Option<ReplayPosition>,
    scanner: Option<PersistedScannerSnapshot>,
}

impl From<&FillLink> for PersistedFillLink {
    fn from(link: &FillLink) -> Self {
        Self {
            ledger_event_index: link.selection.ledger_event_index,
            fill_id: link.selection.fill_id,
            order_id: link.selection.order_id,
            instrument: link.instrument,
            fill_price: link.fill_price,
            fill_qty: link.fill_qty,
            ledger_time: link.ledger_time,
            replay_time: link.replay_time,
            replay_position: link.replay_position,
            scanner: link.scanner.as_ref().map(PersistedScannerSnapshot::from),
        }
    }
}

impl TryFrom<PersistedFillLink> for FillLink {
    type Error = String;

    fn try_from(persisted: PersistedFillLink) -> Result<Self, Self::Error> {
        // Scanner/replay provenance may legitimately be absent for
        // fills created outside replay or without a linked scanner;
        // structural persistence keeps them, strict M5.5 review
        // (`validate_journal_review`) rejects them. When present,
        // both must be internally consistent and match the fill.
        let scanner = match persisted.scanner {
            Some(persisted_scanner) => {
                let snapshot = ScannerSnapshot::try_from(persisted_scanner)?;
                if snapshot.highlight.instrument != persisted.instrument {
                    return Err("persisted fill link scanner instrument mismatch".to_string());
                }
                Some(snapshot)
            }
            None => None,
        };
        let replay_position = persisted.replay_position;
        if let (Some(rt), Some(rp)) = (persisted.replay_time, replay_position)
            && rt != rp.as_of
        {
            return Err("persisted fill link replay_time != replay_position".to_string());
        }
        Ok(Self {
            selection: FillSelection {
                ledger_event_index: persisted.ledger_event_index,
                fill_id: persisted.fill_id,
                order_id: persisted.order_id,
            },
            instrument: persisted.instrument,
            fill_price: persisted.fill_price,
            fill_qty: persisted.fill_qty,
            ledger_time: persisted.ledger_time,
            replay_time: persisted
                .replay_time
                .or_else(|| replay_position.map(|pos| pos.as_of)),
            replay_position,
            scanner,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedPaperSessionJournal {
    journal: PaperPersistedJournal,
    fill_links: Vec<PersistedFillLink>,
}

impl Dashboard {
    pub const PAPER_JOURNAL_FILE_NAME: &str = "paper-journal.json";

    pub fn default_paper_journal_path() -> std::path::PathBuf {
        data::data_path(Some(Self::PAPER_JOURNAL_FILE_NAME))
    }

    pub fn paper_session(&self) -> &PaperSession {
        &self.paper
    }

    pub fn save_paper_journal_to_path(&self, path: &std::path::Path) -> Result<(), String> {
        self.paper.save_journal_to_path(path)
    }

    /// Saves every account of this dashboard; used at exit.
    pub fn save_paper_journal(&mut self) -> Result<(), String> {
        let live = match self.paper_accounts.parked_live.as_mut() {
            Some(live) => live.flush(),
            None => Ok(()),
        };
        self.paper.flush().and(live)
    }

    pub fn load_paper_journal_from_path(&mut self, path: &std::path::Path) -> Result<(), String> {
        let session = PaperSession::load_journal_from_path(path)?;
        self.paper = session;
        self.push_paper_markers_to_charts();
        Ok(())
    }

    /// Loads the saved journal, if any, and keeps it saved from then on.
    pub fn load_paper_journal_if_present(&mut self) -> Result<bool, String> {
        self.attach_paper_journal(Self::default_paper_journal_path())
    }

    /// A journal that cannot be read is moved aside, never overwritten.
    fn attach_paper_journal(&mut self, path: std::path::PathBuf) -> Result<bool, String> {
        let mut loaded = false;
        let mut problem = None;
        if path.exists() {
            match self.load_paper_journal_from_path(&path) {
                Ok(()) => loaded = true,
                Err(err) => {
                    let kept =
                        path.with_extension(format!("unreadable-{}.json", UnixMs::now().as_u64()));
                    if let Err(e) = std::fs::rename(&path, &kept) {
                        // Without a safe copy, saving would destroy the file.
                        return Err(format!(
                            "{err}; could not move it aside ({e}), so this session will not be saved"
                        ));
                    }
                    problem = Some(format!("{err}; the file was kept as {}", kept.display()));
                }
            }
        }
        self.paper.autosave.path = Some(path);
        self.paper.account_kind = AccountKind::Live;
        self.paper.practice_source = None;
        self.paper.live.wall_clock = true;
        problem.map_or(Ok(loaded), Err)
    }

    pub fn holds_paper_account(&self) -> bool {
        self.paper.is_live_account() || self.paper_accounts.parked_live.is_some()
    }

    /// Hands the paper account and its strategy link to another layout's
    /// dashboard. There is one account and one journal file, whichever layout
    /// is active.
    pub fn take_paper_session(&mut self) -> PaperHandover {
        let strategies = std::mem::take(&mut self.paper_accounts.strategies);
        let session = match self.paper_accounts.parked_live.take() {
            Some(live) => *live,
            None => std::mem::take(&mut self.paper),
        };
        PaperHandover {
            session,
            strategies,
        }
    }

    pub fn adopt_paper_session(&mut self, handover: PaperHandover) {
        let PaperHandover {
            session,
            strategies,
        } = handover;
        self.paper_accounts.strategies = strategies;
        if self.paper_price_source() != PriceSource::Live && self.paper.is_initialized() {
            // A practice account is in use here; the live one waits.
            self.paper_accounts.parked_live = Some(Box::new(session));
            return;
        }
        self.paper = session;
        self.push_paper_markers_to_charts();
    }

    pub(super) fn paper_price_source(&self) -> PriceSource {
        if self.replay_session().is_active() {
            PriceSource::Replay
        } else if self.is_demo_active() {
            PriceSource::Demo
        } else {
            PriceSource::Live
        }
    }

    /// Puts the account that belongs to the prices on screen in use: the live
    /// one for live data, a fresh practice one for each replay or demo.
    pub(super) fn sync_paper_account(&mut self) {
        let source = self.paper_price_source();
        if source == PriceSource::Live {
            if let Some(live) = self.paper_accounts.parked_live.take() {
                if let Err(err) = self.paper.flush() {
                    log::error!("Practice journal not saved: {err}");
                }
                self.paper = *live;
                self.paper_accounts.practice_source = PriceSource::Live;
                self.push_paper_markers_to_charts();
                self.sync_paper_feed();
            } else if self.paper.is_practice_account() {
                if let Err(err) = self.paper.flush() {
                    log::error!("Practice journal not saved: {err}");
                }
                self.paper = PaperSession::fresh_live_account();
                self.paper_accounts.practice_source = PriceSource::Live;
                self.paper_accounts.strategies.practice_reset();
                self.push_paper_markers_to_charts();
                self.sync_paper_feed();
            }
            return;
        }
        if self.paper.is_live_account() {
            if let Err(err) = self.paper.flush() {
                log::error!("Paper journal not saved: {err}");
            }
            let practice = self.new_practice_account(self.paper.autosave.path.as_deref(), source);
            let live = std::mem::replace(&mut self.paper, practice);
            self.paper_accounts.parked_live = Some(Box::new(live));
            self.paper_accounts.practice_source = source;
            self.paper_accounts.strategies.practice_reset();
            self.push_paper_markers_to_charts();
        } else if self.paper.practice_source != Some(source) {
            if self.paper.practice_source.is_none() && !self.paper.is_initialized() {
                self.paper.account_kind = AccountKind::Practice;
                self.paper.practice_source = Some(source);
                self.paper_accounts.practice_source = source;
            } else {
                self.restart_practice_account();
            }
        }
    }

    /// Practice accounts keep their own file beside the live journal.
    fn new_practice_account(
        &self,
        live_path: Option<&std::path::Path>,
        source: PriceSource,
    ) -> PaperSession {
        let mut session = PaperSession {
            account_kind: AccountKind::Practice,
            practice_source: Some(source),
            ..PaperSession::default()
        };
        session.autosave.path =
            live_path.map(|path| unused_practice_path(path, UnixMs::now().as_u64()));
        session
    }

    /// Ends the practice account, keeping its file, and offers a new one.
    pub(super) fn restart_practice_account(&mut self) {
        if self.paper.is_live_account() {
            return;
        }
        let source = self.paper_price_source();
        if source == PriceSource::Live {
            return;
        }
        let live_path = self
            .paper_accounts
            .parked_live
            .as_ref()
            .and_then(|live| live.autosave.path.as_deref());
        let practice = self.new_practice_account(live_path, source);
        self.install_practice_account(practice, source);
    }

    /// Saves the account in use and makes `next` the one in use.
    fn install_practice_account(&mut self, next: PaperSession, source: PriceSource) {
        if let Err(err) = self.paper.flush() {
            log::error!("Practice journal not saved: {err}");
        }
        self.paper = next;
        self.paper_accounts.practice_source = source;
        self.paper_accounts.strategies.practice_reset();
        self.push_paper_markers_to_charts();
    }

    /// Runs `act` on a practice account at the replay time. When the replay was
    /// sought back before the account's clock, `act` gets a new run: a ledger
    /// is never rewound, and the old run keeps its file. Seeking alone starts
    /// nothing, so the journal stays open for review. A failed `act` puts the
    /// old run back.
    pub(super) fn with_practice_run_at_replay_time<T>(
        &mut self,
        act: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let Some(old) = self.start_practice_run_if_behind()? else {
            return act(self);
        };
        match act(self) {
            Ok(value) => {
                self.paper_accounts.strategies.practice_reset();
                self.paper.desk.set_status(
                    "New practice run from the replay time. The previous run is saved.".to_owned(),
                );
                self.push_paper_markers_to_charts();
                Ok(value)
            }
            Err(err) => {
                self.paper = *old;
                self.push_paper_markers_to_charts();
                Err(err)
            }
        }
    }

    /// Returns the replaced session when a new run was started.
    fn start_practice_run_if_behind(&mut self) -> Result<Option<Box<PaperSession>>, String> {
        let source = self.paper_price_source();
        if source != PriceSource::Replay || self.paper.is_live_account() {
            return Ok(None);
        }
        let Some(snapshot) = self.replay_session().player().map(ReplayPlayer::snapshot) else {
            return Ok(None);
        };
        let Some(engine) = self.paper.engine() else {
            return Ok(None);
        };
        if engine.clock() <= snapshot.as_of {
            return Ok(None);
        }
        let config = engine.config().clone();
        let old = if engine.ledger().entries.is_empty() {
            self.paper.restart_engine_at(config, snapshot.as_of)?;
            None
        } else {
            let live_path = self
                .paper_accounts
                .parked_live
                .as_ref()
                .and_then(|live| live.autosave.path.as_deref());
            let mut next = self.new_practice_account(live_path, source);
            next.init(config, snapshot.as_of)?;
            next.carry_ticket_from(&self.paper);
            if let Err(err) = self.paper.flush() {
                log::error!("Practice journal not saved: {err}");
            }
            Some(Box::new(std::mem::replace(&mut self.paper, next)))
        };
        // Gives the new run the price at the replay time.
        self.sync_paper_from_replay_snapshot(&snapshot);
        Ok(old)
    }

    /// Notices about the account itself, shown above everything else.
    pub(super) fn paper_account_notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if self.paper_accounts.parked_live.is_some() || self.paper.is_practice_account() {
            notices.push(
                "PRACTICE account for replay or demo data, without funding. Your live-data account is untouched."
                    .to_owned(),
            );
        }
        if let Some(err) = self.paper.save_error() {
            notices.push(err.to_owned());
        }
        notices.extend(self.paper.funding_gaps());
        for missing in self.paper.unwatched_instruments(self.paper_action_time()) {
            notices.push(format!(
                "Warning: {missing}. Its stop, target and orders are not checked until a chart or ladder for it is open."
            ));
        }
        notices
    }

    pub(super) fn autosave_paper_journal(&mut self, now: std::time::Instant) {
        self.sync_paper_account();
        self.paper.autosave(now);
    }

    /// Time for a paper action: the replay clock in replay, otherwise the wall
    /// clock, never behind the ledger.
    pub(super) fn paper_action_time(&self) -> UnixMs {
        let clock = self.paper.engine().map(|engine| engine.clock());
        if self.replay_session().is_active()
            && let Some(replay) = self.replay_session().clock()
        {
            return replay;
        }
        match clock {
            Some(clock) if self.paper.live.wall_clock => UnixMs::now().max(clock),
            Some(clock) => clock,
            None => UnixMs::now(),
        }
    }

    /// Tests: the paper account on live data, whose decided keys are kept in the settings file.
    #[cfg(test)]
    pub(super) fn use_live_account_for_tests(&mut self) {
        self.paper.account_kind = AccountKind::Live;
        self.paper.practice_source = None;
        self.paper.live.wall_clock = true;
    }

    /// Start (or refuse to restart) the simulated paper session at a
    /// deterministic clock in tests.
    #[cfg(test)]
    pub(crate) fn init_paper_session(
        &mut self,
        config: PaperConfig,
        started_at: UnixMs,
    ) -> Result<(), String> {
        self.paper.init(config, started_at)
    }

    /// Start the default simulated session at the replay clock when
    /// replay is driving the workspace, otherwise at wall-clock now.
    pub fn start_paper_session(&mut self) -> Result<(), String> {
        self.sync_paper_account();
        let source = self.paper_price_source();
        let started_at = match source {
            PriceSource::Demo => UnixMs::from_millis(self.demo.anchor_ms()),
            _ => self.replay_session().clock().unwrap_or_else(UnixMs::now),
        };
        self.paper.start_default(started_at)?;
        if source == PriceSource::Live {
            self.paper.account_kind = AccountKind::Live;
            self.paper.practice_source = None;
            self.paper.live.wall_clock = true;
        } else {
            self.paper.account_kind = AccountKind::Practice;
            self.paper.practice_source = Some(source);
            self.paper.live.wall_clock = false;
        }
        if let Some(snapshot) = self
            .replay_session()
            .player()
            .map(ReplayPlayer::snapshot)
            .or_else(|| self.replay_session().snapshot().cloned())
        {
            self.sync_paper_from_replay_snapshot(&snapshot);
        }
        Ok(())
    }

    /// Instrument for the paper ticket: the pinned ticker, else the focused
    /// chart's, else the last focused chart's, else the first candlestick
    /// pane's ticker, else any pane's ticker.
    pub(super) fn paper_ticket_instrument(&self) -> Option<TickerInfo> {
        if let TicketTarget::Pinned(ticker) = self.paper.ticket_target() {
            return Some(ticker);
        }
        if let Some(ticker) = self.focused_ticker().or_else(|| self.last_focused_ticker()) {
            return Some(ticker);
        }
        let mut fallback = None;
        for state in self.iter_all_pane_states() {
            let Some(ticker) = state.stream_pair() else {
                continue;
            };
            if matches!(state.content, pane::Content::Kline { .. }) {
                return Some(ticker);
            }
            fallback.get_or_insert(ticker);
        }
        fallback
    }

    /// Clears the ticket form when the symbol it shows changes. The first
    /// symbol seen is only stored: nothing typed was for another symbol.
    pub(super) fn sync_ticket_symbol(&mut self) {
        let Some(now) = self.paper_ticket_instrument().map(|t| t.instrument_id()) else {
            return;
        };
        if self.paper.ticket_shown().is_some_and(|shown| shown != now) {
            self.paper.clear_ticket_inputs();
            self.paper.desk.clear_ticket_levels();
        }
        self.paper.set_ticket_shown(Some(now));
    }

    /// Pin button: pins the symbol shown now, or goes back to the focused chart.
    pub(super) fn toggle_ticket_pin(&mut self) {
        self.sync_ticket_symbol();
        match self.paper.ticket_target() {
            TicketTarget::Follow => {
                if let Some(ticker) = self.paper_ticket_instrument() {
                    self.paper.pin_ticket(ticker);
                }
            }
            TicketTarget::Pinned(_) => self.paper.follow_focused_chart(),
        }
        self.sync_ticket_symbol();
    }

    /// Current scanner snapshot for `instrument`: the selected zone of
    /// a linked scanner pane carrying that instrument (last such pane
    /// wins, mirroring `sync_scanner_zone_highlights`), falling back to
    /// a linked chart's active zone highlight, an active replay worker
    /// scan order block, or a linked scanner pane's top ranked row for
    /// that instrument. Unlinked scanners (`link_group == None`) and
    /// selections for a different instrument never produce a snapshot.
    pub(super) fn paper_scanner_snapshot(
        &self,
        instrument: InstrumentId,
    ) -> Option<ScannerSnapshot> {
        let mut selected_snapshot = None;
        let mut chart_snapshot = None;
        let mut ranked_snapshot = None;
        for state in self.iter_all_pane_states() {
            let Some(group) = state.link_group else {
                continue;
            };
            match &state.content {
                pane::Content::Scanner(Some(panel)) => {
                    if let Some(highlight) = panel.selected_highlight()
                        && highlight.instrument == instrument
                        && highlight.is_valid()
                    {
                        selected_snapshot = Some(ScannerSnapshot {
                            highlight,
                            pane_uuid: Some(state.unique_id()),
                            link_group: Some(group),
                        });
                    } else if let Some(row) = panel
                        .cached_ranked_rows()
                        .iter()
                        .find(|row| row.instrument == instrument && row.lower < row.upper)
                    {
                        ranked_snapshot = Some(ScannerSnapshot {
                            highlight: ZoneHighlight {
                                zone_id: row.zone_id.clone(),
                                instrument: row.instrument,
                                timeframe: row.timeframe,
                                lower: row.lower,
                                upper: row.upper,
                            },
                            pane_uuid: Some(state.unique_id()),
                            link_group: Some(group),
                        });
                    }
                }
                pane::Content::Kline {
                    chart: Some(chart), ..
                } => {
                    if let Some(highlight) = chart.scanner_zone_highlight()
                        && highlight.instrument == instrument
                        && highlight.is_valid()
                    {
                        chart_snapshot = Some(ScannerSnapshot {
                            highlight: highlight.clone(),
                            pane_uuid: Some(state.unique_id()),
                            link_group: Some(group),
                        });
                    }
                }
                _ => {}
            }
        }
        if selected_snapshot.is_some() {
            return selected_snapshot;
        }
        if chart_snapshot.is_some() {
            return chart_snapshot;
        }
        if self.replay_session().is_active()
            && self
                .replay_session()
                .ticker_info()
                .is_some_and(|ticker| ticker.instrument_id() == instrument)
        {
            let worker_scan = self
                .replay_session()
                .player()
                .and_then(|player| player.painted_worker_scan())
                .or_else(|| self.replay_session().painted_worker_scan());
            if let Some(scan) = worker_scan {
                let block = scan
                    .series_scans
                    .iter()
                    .flat_map(|(tf, series)| {
                        series
                            .order_blocks
                            .iter()
                            .filter(|ob| {
                                ob.low_price < ob.high_price
                                    && matches!(
                                        ob.state,
                                        OrderBlockState::Fresh | OrderBlockState::Touched
                                    )
                            })
                            .map(move |ob| (*tf, ob))
                    })
                    .next()
                    .or_else(|| {
                        scan.series_scans
                            .iter()
                            .flat_map(|(tf, series)| {
                                series
                                    .order_blocks
                                    .iter()
                                    .filter(|ob| ob.low_price < ob.high_price)
                                    .map(move |ob| (*tf, ob))
                            })
                            .next()
                    });
                if let Some((timeframe, ob)) = block {
                    return Some(ScannerSnapshot {
                        highlight: ZoneHighlight {
                            zone_id: format!("replay-ob-{}-{}", timeframe, ob.id),
                            instrument,
                            timeframe,
                            lower: ob.low_price,
                            upper: ob.high_price,
                        },
                        pane_uuid: None,
                        link_group: self.replay_session().link_group(),
                    });
                }
            }
        }
        ranked_snapshot
    }

    /// Seed one simulated quote from a chart's latest bar so a market
    /// ticket can fill outside replay, forwarding `scanner` and
    /// `replay_position` provenance so any resting working order filled
    /// by this quote records its originating scanner zone. Skipped when
    /// the chart's latest time is behind the paper clock (the ledger
    /// never rewinds). Returns how many new fills were created.
    pub(super) fn seed_paper_quote_from_charts(
        &mut self,
        ticker: TickerInfo,
        scanner: Option<&ScannerSnapshot>,
        replay_position: Option<ReplayPosition>,
    ) -> usize {
        let instrument = ticker.instrument_id();
        let Some(clock) = self.paper.engine().map(|engine| engine.clock()) else {
            return 0;
        };
        let now = self.paper_action_time();
        if let Some(top) = self.paper.live.fresh_book(instrument, now) {
            return self
                .paper
                .quote_from_book(instrument, top, top.received_at, scanner)
                .unwrap_or(0);
        }
        let mut quote = None;
        for state in self.iter_all_pane_states() {
            let pane::Content::Kline {
                chart: Some(chart), ..
            } = &state.content
            else {
                continue;
            };
            let snap = chart.snapshot();
            if snap.series_instruments.contains(&instrument)
                && let (Some(price), Some(time)) = (snap.latest_price, snap.latest_time)
                && time >= clock
            {
                quote = Some(PaperMarketQuote::last_only(instrument, time, price));
                break;
            }
        }
        if let Some(quote) = quote {
            self.paper
                .on_market_quote_with_position(quote, scanner, replay_position)
                .unwrap_or(0)
        } else {
            0
        }
    }

    /// Forward a live kline update into the simulated paper session when paper
    /// trading is initialized outside replay, linking any fill to the current
    /// scanner snapshot for that instrument.
    pub(super) fn on_paper_live_kline(
        &mut self,
        ticker: TickerInfo,
        timeframe: Timeframe,
        kline: Kline,
        received_at: UnixMs,
    ) {
        if !self.paper.is_initialized() || !self.accepts_paper_prices() {
            return;
        }
        let instrument = ticker.instrument_id();
        let volume = self
            .feed_units(&ticker)
            .order_qty(kline.volume.total(), kline.close);
        let kline = Kline {
            volume: Volume::TotalOnly(volume),
            ..kline
        };
        let scanner = self.paper_scanner_snapshot(instrument);
        let result =
            self.paper
                .on_live_kline(instrument, timeframe, kline, received_at, scanner.as_ref());
        self.finish_live_paper_update(result);
    }

    /// Forward live trades into the simulated paper session.
    pub(super) fn on_paper_live_trades(
        &mut self,
        ticker: TickerInfo,
        trades: &[Trade],
        received_at: UnixMs,
    ) {
        if !self.paper.is_initialized() || !self.accepts_paper_prices() {
            return;
        }
        let instrument = ticker.instrument_id();
        let mut paper = std::mem::take(&mut self.paper);
        let resting = paper
            .live_working_orders()
            .iter()
            .any(|order| order.instrument == instrument);
        if !resting {
            self.paper = paper;
            return;
        }
        let units = self.feed_units(&ticker);
        let trades: Vec<Trade> = trades
            .iter()
            .map(|trade| Trade {
                qty: units.order_qty(trade.qty, trade.price),
                ..*trade
            })
            .collect();
        let result = paper.on_live_trades(instrument, &trades, received_at, || {
            self.paper_scanner_snapshot(instrument)
        });
        self.paper = paper;
        self.finish_live_paper_update(result);
    }

    /// Looks up published funding for the live account's perpetuals.
    pub(super) fn poll_paper_funding(
        &mut self,
        now: std::time::Instant,
        client: &reqwest::Client,
    ) -> Vec<iced::Task<Message>> {
        let asked_at = UnixMs::now();
        self.paper
            .due_funding(now)
            .into_iter()
            .map(|(instrument, since)| {
                let client = client.clone();
                iced::Task::perform(
                    async move {
                        exchange::funding::fetch_settled_funding(&client, instrument.ticker, since)
                            .await
                            .map_err(|err| err.to_string())
                    },
                    move |result| Message::PaperFunding(instrument, asked_at, result),
                )
            })
            .collect()
    }

    pub(super) fn on_paper_funding(
        &mut self,
        instrument: InstrumentId,
        asked_at: UnixMs,
        result: Result<Vec<FundingSettlement>, String>,
    ) {
        // A practice account may have taken over since; the live one asks again.
        if self.paper.is_live_account() && self.paper.is_initialized() {
            self.paper.on_funding(instrument, asked_at, result);
        }
    }

    /// Forward the live top of book into the simulated paper session.
    pub(super) fn on_paper_live_depth(
        &mut self,
        ticker: TickerInfo,
        book_time: UnixMs,
        grouped: bool,
        depth: &Depth,
        received_at: UnixMs,
    ) {
        if !self.paper.is_initialized() || !self.accepts_paper_prices() {
            return;
        }
        let (Some((&bid, &bid_qty)), Some((&ask, &ask_qty))) =
            (depth.bids.last_key_value(), depth.asks.first_key_value())
        else {
            return;
        };
        if bid.units <= 0 || ask <= bid {
            return;
        }
        let instrument = ticker.instrument_id();
        let units = self.feed_units(&ticker);
        let top = BookTop {
            received_at,
            bid: (bid, units.order_qty(bid_qty, bid)),
            ask: (ask, units.order_qty(ask_qty, ask)),
        };
        let mut paper = std::mem::take(&mut self.paper);
        // A book grouped by the venue cannot tell the size at one price.
        if !grouped && let Some(engine) = paper.engine.as_mut() {
            engine.observe_queue_book(instrument, book_time, received_at, |side, price| {
                displayed_at(depth, side, price).map(|qty| units.order_qty(qty, price))
            });
        }
        let result =
            paper.on_live_book(instrument, top, || self.paper_scanner_snapshot(instrument));
        self.paper = paper;
        self.finish_live_paper_update(result);
    }

    fn feed_units(&self, ticker: &TickerInfo) -> FeedUnits {
        let demo = self.active_dispatch_source == Some(super::demo::FeedSource::Demo);
        FeedUnits::new(ticker, demo, volume_size_unit())
    }

    /// Units of the active replay. A recording holds sizes as the feed sent
    /// them, read with the current size setting like the charts do; the demo
    /// fixture and unlabelled streams are written in order quantities.
    pub(super) fn replay_units(&self) -> FeedUnits {
        let replay = self.replay_session();
        let recorded = replay
            .source_label()
            .is_some_and(|label| label != super::DEMO_FIXTURE_LABEL);
        match replay.ticker_info() {
            Some(ticker) if recorded => FeedUnits::new(&ticker, false, volume_size_unit()),
            _ => FeedUnits::ORDER,
        }
    }

    /// Whether a broken live stream of `instrument` pauses its fills.
    pub(super) fn paper_feed_is_down(&self, instrument: InstrumentId) -> bool {
        self.paper_price_source() == PriceSource::Live
            && self
                .paper_feed_down
                .iter()
                .any(|stream| gated_instrument(stream) == Some(instrument))
    }

    /// Tells the live account's engine which instruments have a broken feed.
    /// Cheap when no feed is down and none was frozen.
    pub(super) fn sync_paper_feed(&mut self) {
        if self.paper_feed_down.is_empty() && self.paper.live.gapped.is_empty() {
            return;
        }
        if !self.paper.is_initialized()
            || !self.paper.is_live_account()
            || self.paper_price_source() != PriceSource::Live
        {
            return;
        }
        let at = self.paper_action_time();
        let mut instruments = self.paper.live.gapped.clone();
        instruments.extend(self.paper_feed_down.iter().filter_map(gated_instrument));
        for instrument in instruments {
            let down = self
                .paper_feed_down
                .iter()
                .any(|stream| gated_instrument(stream) == Some(instrument));
            let Ok(engine) = self.paper.engine_mut() else {
                return;
            };
            if engine.is_fills_frozen(&instrument) != down {
                engine.set_feed_gapped(instrument, down, at);
            }
            if down {
                self.paper.live.gapped.insert(instrument);
            } else {
                self.paper.live.gapped.remove(&instrument);
            }
        }
    }

    /// Demo prices reach only a practice account and live prices only the live
    /// one, even when a workspace mixes demo and live panes.
    fn accepts_paper_prices(&mut self) -> bool {
        self.sync_paper_account();
        // An account opened during an outage learns of it here.
        self.sync_paper_feed();
        let demo_data = self.active_dispatch_source == Some(super::demo::FeedSource::Demo);
        match self.paper_price_source() {
            PriceSource::Replay => false,
            PriceSource::Demo => demo_data,
            PriceSource::Live => !demo_data,
        }
    }

    fn finish_live_paper_update(&mut self, result: Result<usize, String>) {
        match result {
            Ok(fills) if fills > 0 => self.push_paper_markers_to_charts(),
            Ok(_) => {}
            Err(err) => self.paper.set_error(err),
        }
    }

    /// Push the ledger's chart markers to every candlestick chart.
    /// Charts keep only markers for instruments they carry.
    pub(super) fn push_paper_markers_to_charts(&mut self) {
        let markers = self.paper.chart_markers().unwrap_or_default();
        for state in self.panes.iter_mut().map(|(_, state)| state).chain(
            self.popout
                .values_mut()
                .flat_map(|(panes, _)| panes.iter_mut().map(|(_, state)| state)),
        ) {
            if let pane::Content::Kline {
                chart: Some(chart), ..
            } = &mut state.content
            {
                chart.set_paper_chart_markers(&markers);
            }
        }
    }

    /// Sync paper quotes/fills from a replay snapshot after replay
    /// panes have been updated. No-op without a paper session, and
    /// skipped when the replay clock has rewound behind the paper
    /// clock (inspecting an older fill must not rewrite the ledger).
    pub(super) fn sync_paper_from_replay_snapshot(&mut self, snapshot: &ReplayPlayerSnapshot) {
        self.sync_paper_account();
        if !self.paper.is_initialized() {
            return;
        }
        let scanner = self.paper_scanner_snapshot(snapshot.instrument);
        let units = self.replay_units();
        if let Err(err) = self
            .paper
            .sync_from_replay(snapshot, units, scanner.as_ref())
        {
            self.paper.set_error(err);
        }
        self.push_paper_markers_to_charts();
    }

    /// Submit the drawer ticket form. The order's fill (if any) captures
    /// the current scanner snapshot for its instrument and, while
    /// replay is active, the live replay stream position as its provenance.
    #[cfg(test)]
    pub(super) fn submit_paper_ticket(&mut self) -> Result<u64, String> {
        self.submit_paper_ticket_shown(None)
    }

    /// Submit for the symbol the row showed (`shown`). Refuses, sending
    /// nothing, when the ticket now shows another symbol.
    pub(super) fn submit_paper_ticket_shown(
        &mut self,
        shown: Option<InstrumentId>,
    ) -> Result<u64, String> {
        self.sync_paper_feed();
        self.sync_ticket_symbol();
        let ticker = self
            .paper_ticket_instrument()
            .ok_or_else(|| "no instrument selected for the paper ticket".to_string())?;
        if let Some(shown) = shown
            && shown != ticker.instrument_id()
        {
            return Err(format!(
                "the ticket now shows {}; check the price and size and press Submit again",
                ticker.instrument_id()
            ));
        }
        if ticker.market_type() == MarketKind::InversePerps {
            return Err(
                "coin-margined contracts are not supported: their profit is paid in the coin"
                    .to_owned(),
            );
        }
        if self.paper.kind() == TicketOrderKind::Market
            && self.paper_feed_is_down(ticker.instrument_id())
        {
            return Err("price feed is down; try again when it is back".to_owned());
        }
        self.with_practice_run_at_replay_time(|dashboard| dashboard.submit_ticket_for(ticker))
    }

    fn submit_ticket_for(&mut self, ticker: TickerInfo) -> Result<u64, String> {
        let replay_active = self.replay_session().is_active();
        let live_snapshot = if replay_active {
            self.replay_session()
                .player()
                .map(ReplayPlayer::snapshot)
                .or_else(|| self.replay_session().snapshot().cloned())
        } else {
            None
        };
        let as_of = live_snapshot
            .as_ref()
            .map(|snap| snap.as_of)
            .unwrap_or_else(|| self.paper_action_time());
        let replay_position = if replay_active {
            match live_snapshot.as_ref() {
                Some(snap) if snap.as_of == as_of => Some(ReplayPosition::from_snapshot(snap)),
                _ => Some(ReplayPosition::from_clock(as_of)),
            }
        } else {
            None
        };
        let scanner = self.paper_scanner_snapshot(ticker.instrument_id());
        let seeded_fills = if !replay_active {
            self.seed_paper_quote_from_charts(ticker, scanner.as_ref(), replay_position)
        } else {
            0
        };
        // Seeding a quote can move the ledger clock past the time read above.
        let as_of = match self.paper.engine() {
            Some(engine) if !replay_active => as_of.max(engine.clock()),
            _ => as_of,
        };
        if self.paper.kind() == TicketOrderKind::Market
            && let Some(reason) = self.paper.stale_price(ticker.instrument_id(), as_of)
        {
            return Err(format!("{reason}; open a chart for it first"));
        }
        if self
            .paper
            .engine()
            .is_some_and(|engine| replay_active && as_of < engine.clock())
        {
            return Err(
                "the replay is earlier than this practice account; press \"New practice account\""
                    .to_owned(),
            );
        }
        let result = self.paper.submit_ticket_with_replay_position(
            ticker,
            as_of,
            scanner.as_ref(),
            replay_position,
        );
        if seeded_fills > 0 || result.is_ok() {
            self.push_paper_markers_to_charts();
        }
        result
    }

    pub(super) fn cancel_paper_order(&mut self, order_id: u64) -> Result<(), String> {
        let as_of = self.paper_action_time();
        self.paper.cancel_order(order_id, as_of)?;
        self.push_paper_markers_to_charts();
        Ok(())
    }

    /// Clicking a journal fill: validate its exact ledger identity,
    /// seek replay to the fill's captured replay position, highlight
    /// its originating scanner zone (fill-time snapshot bounds) and the
    /// fill itself on the linked charts, and focus the first chart
    /// that accepted the zone highlight. A wrong fill identity changes
    /// nothing.
    pub(super) fn select_paper_journal_fill(
        &mut self,
        main_window: window::Id,
        selection: FillSelection,
    ) -> Result<FillLink, String> {
        let link = self.paper.select_fill(selection)?;

        if self.replay_session().is_active() {
            self.replay_seek(link.replay_target());
        }

        let fill_highlight = pane::PaperFillHighlight {
            ledger_event_index: link.selection.ledger_event_index,
            fill_id: link.selection.fill_id,
            order_id: link.selection.order_id,
            instrument: link.instrument,
            fill_price: link.fill_price,
            ledger_time: link.ledger_time,
            replay_time: link.replay_time,
        };
        let scanner = link.scanner.as_ref();
        let replay_active = self.replay_session().is_active();
        let targets: Vec<(window::Id, iced::widget::pane_grid::Pane)> = self
            .iter_all_panes(main_window)
            .map(|(window, pane_id, _)| (window, pane_id))
            .collect();
        let mut focus_target = None;
        for (target_window, target_pane) in targets {
            let in_scope = {
                let Some(state) = self.get_pane(main_window, target_window, target_pane) else {
                    continue;
                };
                match scanner {
                    Some(snapshot) => {
                        snapshot.link_group.is_some() && state.link_group == snapshot.link_group
                    }
                    None if replay_active => self.replay_session().drives_pane(state),
                    None => true,
                }
            };
            let Some(state) = self.get_mut_pane(main_window, target_window, target_pane) else {
                continue;
            };
            let pane::Content::Kline {
                chart: Some(chart), ..
            } = &mut state.content
            else {
                continue;
            };
            if !in_scope {
                chart.set_paper_fill_highlight(None);
                continue;
            }
            if let Some(snapshot) = scanner
                && chart.accepts_scanner_zone_highlight(&snapshot.highlight)
            {
                chart.set_scanner_zone_highlight(Some(snapshot.highlight.clone()));
                focus_target.get_or_insert((target_window, target_pane));
            }
            if chart.accepts_paper_fill_highlight(&fill_highlight) {
                focus_target.get_or_insert((target_window, target_pane));
            }
            chart.set_paper_fill_highlight(Some(fill_highlight.clone()));
        }
        if let Some((target_window, target_pane)) = focus_target {
            self.set_focus(target_window, target_pane);
        }
        Ok(link)
    }

    fn paper_summary_line(&self) -> Option<String> {
        let summary = self.paper.live_summary()?;
        Some(format!(
            "{} [{}] · account {} · cash {} · equity {} · fees {} · {} · {} working · {} fills · {} ledger events · tie-break {:?} · ambiguous bars {}",
            summary.paper_label,
            summary.transport.label(),
            summary.account_id,
            paper_desk::format_dollars(summary.cash_balance_cents),
            paper_desk::format_dollars(summary.equity_cents),
            paper_desk::format_dollars(summary.total_fees_cents),
            funding_text(summary.total_funding_cents),
            summary.working_order_count,
            summary.fill_count,
            summary.ledger_event_count,
            summary.ambiguous_bar_tie_break,
            summary.ambiguous_bar_count,
        ))
    }

    fn paper_working_order_items(&self) -> Vec<(u64, String)> {
        self.paper
            .live_working_orders()
            .iter()
            .map(|order| {
                let kind = match order.order_type {
                    PaperOrderType::Market => "Market",
                    PaperOrderType::Limit { .. } => "Limit",
                    PaperOrderType::StopMarket { .. } => "Stop",
                };
                let line = format!(
                    "[{}] #{} {} {:?} {kind} {} of {} left @ {}{}{}",
                    order.paper_label,
                    order.order_id,
                    order.instrument,
                    order.side,
                    order.remaining_qty.to_f64(),
                    order.submitted_qty.to_f64(),
                    order
                        .trigger_or_limit_price
                        .map_or_else(|| "market".to_string(), |price| price.to_f64().to_string()),
                    if order.reduce_only {
                        " · closes only"
                    } else {
                        ""
                    },
                    self.paper
                        .engine()
                        .and_then(|engine| engine.queue_ahead(order.order_id))
                        .map_or_else(String::new, |ahead| match ahead.units {
                            0 => " · first in queue".to_owned(),
                            _ => format!(" · about {} ahead in queue", ahead.to_f64()),
                        }),
                );
                (order.order_id, line)
            })
            .collect()
    }

    fn paper_position_lines(&self) -> Vec<String> {
        self.paper
            .live_positions()
            .iter()
            .map(|position| {
                let Some(entry) = position
                    .avg_entry_price
                    .filter(|_| position.signed_qty_units != 0)
                else {
                    return format!(
                        "[{}] {} flat · realized {}",
                        position.paper_label,
                        position.instrument,
                        paper_desk::format_dollars(position.net_realized_pnl_cents),
                    );
                };
                format!(
                    "[{}] {} {:?} {} @ {} · unrealized {}{} · total {}",
                    position.paper_label,
                    position.instrument,
                    position.side,
                    position.abs_qty.to_f64(),
                    entry.to_f64(),
                    paper_desk::format_dollars(position.unrealized_pnl_cents),
                    if position.funding_paid_cents == 0 {
                        String::new()
                    } else {
                        format!(" · {}", funding_text(position.funding_paid_cents))
                    },
                    paper_desk::format_dollars(position.total_pnl_cents),
                )
            })
            .collect()
    }

    /// Review line and fill rows of the journal list. Cached by ledger
    /// identity: the ledger is folded again only when it changes.
    fn paper_journal_render_data(&self) -> Arc<RenderedRows> {
        self.paper.desk.cached_rows(self.paper.render_key(), || {
            let review_line = match self.paper.validate_journal_review() {
                Ok(rows) => format!("PAPER REVIEW: OK ({} verified fills)", rows.len()),
                Err(err) if self.paper.validate_journal_structure().is_ok() => format!(
                    "PAPER REVIEW_FAIL: {err} · amounts and fees are verified, only the audit link is missing"
                ),
                Err(err) => format!("PAPER REVIEW_FAIL: {err}"),
            };
            let rows = self.paper.journal_rows().map(|rows| {
                rows.into_iter()
                    .map(|row| {
                        let mut label = row.line();
                        if let Err(err) = row.validate_review() {
                            label.push_str(&format!(" · REVIEW_WARN={err}"));
                        }
                        (row.selection, label)
                    })
                    .collect()
            });
            RenderedRows { review_line, rows }
        })
    }

    /// Plain-text lines rendered by `orders_drawer_content` for `kind`,
    /// sharing the exact formatting and `validate_journal_review()` status.
    pub(super) fn orders_drawer_render_lines(&self, kind: DrawerKind) -> Vec<String> {
        if !self.paper.is_initialized() {
            let mut lines = vec![
                "PAPER (simulated) — start a paper session to enter simulated orders. Nothing is sent to a broker."
                    .to_string(),
            ];
            if let Some(err) = self.paper.error() {
                lines.push(err.to_string());
            }
            return lines;
        }
        let mut lines = Vec::new();
        if let Some(summary) = self.paper_summary_line() {
            lines.push(summary);
        }
        if kind == DrawerKind::PaperOrders {
            let instrument = self.paper_ticket_instrument().map_or_else(
                || "—".to_string(),
                |ticker| ticker.instrument_id().to_string(),
            );
            lines.push(format!("PAPER ticket · {instrument}"));
            lines.push("Working orders (PAPER)".to_string());
            let items = self.paper_working_order_items();
            if items.is_empty() {
                lines.push("No working orders".to_string());
            } else {
                lines.extend(items.into_iter().map(|(_, line)| line));
            }
        }
        if matches!(kind, DrawerKind::PaperOrders | DrawerKind::Positions) {
            lines.push("Positions (PAPER)".to_string());
            let pos_lines = self.paper_position_lines();
            if pos_lines.is_empty() {
                lines.push("No positions".to_string());
            } else {
                lines.extend(pos_lines);
            }
        }
        if kind == DrawerKind::Journal {
            lines.push(
                "Journal (PAPER · simulated ledger, distinct from REPLAY) — click a fill to trace its scanner snapshot, replay position, fee line, and tie-break"
                    .to_string(),
            );
            let rendered = self.paper_journal_render_data();
            lines.push(rendered.review_line.clone());
            match &rendered.rows {
                Ok(items) if items.is_empty() => lines.push("No fills yet".to_string()),
                Ok(items) => lines.extend(items.iter().map(|(_, line)| line.clone())),
                Err(err) => lines.push(err.clone()),
            }
            if let Some(export) = self.paper.last_export() {
                lines.push(export.to_string());
            }
        }
        if let Some(err) = self.paper.error() {
            lines.push(err.to_string());
        }
        lines
    }

    /// The drawer content in a bounded, scrollable area, so a long journal or
    /// the limits form never pushes the charts off a small screen.
    pub(super) fn orders_drawer_content<'a>(&'a self, kind: DrawerKind) -> Element<'a, Message> {
        container(
            scrollable(
                container(self.orders_drawer_body(kind)).padding(iced::Padding {
                    right: 14.0,
                    ..iced::Padding::ZERO
                }),
            )
            .width(Length::Fill),
        )
        .max_height(DRAWER_MAX_HEIGHT)
        .into()
    }

    /// Bottom-drawer content for the Paper orders / Positions / Journal
    /// tabs, rendered from `orders_drawer_render_lines`: the summary,
    /// uninitialized notice, journal header/review status and export
    /// text are taken from those lines, while interactive widgets
    /// (ticket form, cancel and journal-fill buttons) are built from
    /// the same ledger-fold helpers that produce the lines
    /// (`paper_working_order_items`, `paper_journal_render_data`), so
    /// the widget tree and the plain-text lines cannot diverge.
    fn orders_drawer_body<'a>(&'a self, kind: DrawerKind) -> Element<'a, Message> {
        let lines = self.orders_drawer_render_lines(kind);
        if !self.paper.is_initialized() {
            let mut notices = column![].spacing(4);
            for notice in self.paper_account_notices() {
                notices = notices.push(text(notice).size(style::text_size::SMALL));
            }
            let mut body = column![
                notices,
                text(lines.first().cloned().unwrap_or_else(|| {
                    "PAPER (simulated) — start a paper session to enter simulated orders. \
                             Nothing is sent to a broker."
                        .to_string()
                }))
                .size(style::text_size::SMALL),
                button(text("Start paper session").size(style::text_size::SMALL))
                    .on_press(Message::PaperStartSession),
            ]
            .spacing(4);
            if let Some(err_line) = lines.get(1) {
                body = body.push(text(err_line.clone()).size(style::text_size::SMALL));
            }
            if kind == DrawerKind::PaperOrders {
                body = body.push(self.strategy_link_view());
            }
            return body.into();
        }

        let mut body = column![].spacing(4);
        for notice in self.paper_account_notices() {
            body = body.push(text(notice).size(style::text_size::SMALL));
        }
        if self.paper_summary_line().is_some()
            && let Some(summary_line) = lines.first()
        {
            body = body.push(text(summary_line.clone()).size(style::text_size::SMALL));
        }
        if kind != DrawerKind::Journal {
            body = body.push(self.paper_desk_risk_view());
        }

        if kind == DrawerKind::PaperOrders {
            body = body.push(self.paper_ticket_row());
            body = body.push(self.paper_desk_ticket_inputs());
            body = body.push(self.paper_working_orders());
            body = body.push(self.strategy_link_view());
        }
        if matches!(kind, DrawerKind::PaperOrders | DrawerKind::Positions) {
            body = body.push(self.paper_positions_section());
        }
        if kind == DrawerKind::Journal {
            body = body.push(self.paper_journal_section(&lines));
        }
        if let Some(err) = self.paper.error() {
            body = body.push(text(err).size(style::text_size::SMALL));
        }
        body.into()
    }

    fn paper_ticket_row<'a>(&'a self) -> Element<'a, Message> {
        let shown = self
            .paper_ticket_instrument()
            .map(|ticker| ticker.instrument_id());
        let instrument = shown.map_or_else(|| "—".to_string(), |id| id.to_string());
        let pin_label = match self.paper.ticket_target() {
            TicketTarget::Follow => "Pin",
            TicketTarget::Pinned(_) => "Unpin",
        };
        let side_btn = |side: PaperOrderSide, label: &'static str| {
            let selected = self.paper.side() == side;
            button(text(label).size(style::text_size::SMALL))
                .style(move |theme, status| style::button::menu_body(theme, status, selected))
                .on_press(Message::PaperSideChanged(side))
        };
        let kind_btn = |kind: TicketOrderKind| {
            let selected = self.paper.kind() == kind;
            button(text(kind.label()).size(style::text_size::SMALL))
                .style(move |theme, status| style::button::menu_body(theme, status, selected))
                .on_press(Message::PaperKindChanged(kind))
        };
        let pin_btn = button(text(pin_label).size(style::text_size::SMALL))
            .on_press(Message::PaperToggleTicketPin);
        let mut form = row![
            text("PAPER ticket ·").size(style::text_size::SMALL),
            text(instrument).size(style::text_size::EMPHASIS),
            pin_btn,
            side_btn(PaperOrderSide::Buy, "Buy"),
            side_btn(PaperOrderSide::Sell, "Sell"),
            kind_btn(TicketOrderKind::Market),
            kind_btn(TicketOrderKind::Limit),
            kind_btn(TicketOrderKind::StopMarket),
            text_input("Qty", self.paper.qty_input())
                .on_input(Message::PaperQtyChanged)
                .size(style::text_size::SMALL)
                .width(Length::Fixed(90.0)),
        ]
        .align_y(Alignment::Center)
        .spacing(6);
        if self.paper.kind() != TicketOrderKind::Market {
            form = form.push(
                text_input("Price", self.paper.price_input())
                    .on_input(Message::PaperPriceChanged)
                    .size(style::text_size::SMALL)
                    .width(Length::Fixed(110.0)),
            );
        }
        let feed_down = shown.is_some_and(|id| self.paper_feed_is_down(id));
        if let Some(label) = feed_gap_label(feed_down) {
            form = form.push(text(label).size(style::text_size::SMALL));
        }
        form = form.push(
            button(text("Submit PAPER order").size(style::text_size::SMALL))
                .on_press(Message::PaperSubmitTicket(shown)),
        );
        form.into()
    }

    fn paper_working_orders<'a>(&'a self) -> Element<'a, Message> {
        let mut section =
            column![text("Working orders (PAPER)").size(style::text_size::SMALL)].spacing(2);
        let orders = self.paper_working_order_items();
        if orders.is_empty() {
            section = section.push(text("No working orders").size(style::text_size::SMALL));
        }
        for (order_id, line) in orders {
            section = section.push(
                row![
                    text(line).size(style::text_size::SMALL),
                    button(text("Cancel").size(style::text_size::TINY))
                        .on_press(Message::PaperCancelOrder(order_id)),
                ]
                .align_y(Alignment::Center)
                .spacing(6),
            );
        }
        section.into()
    }

    fn paper_positions_section<'a>(&'a self) -> Element<'a, Message> {
        let mut section =
            column![text("Positions (PAPER)").size(style::text_size::SMALL)].spacing(2);
        let positions = self.paper.live_positions();
        if positions.is_empty() {
            section = section.push(text("No positions").size(style::text_size::SMALL));
        }
        for (position, line) in positions.iter().zip(self.paper_position_lines()) {
            let close = (position.signed_qty_units != 0).then(|| {
                button(text("Close").size(style::text_size::TINY)).on_press(Message::PaperDesk(
                    paper_desk::Message::ClosePosition(position.instrument),
                ))
            });
            section = section.push(
                row![text(line).size(style::text_size::SMALL)]
                    .push(close)
                    .align_y(Alignment::Center)
                    .spacing(6),
            );
        }
        section.into()
    }

    fn paper_journal_section<'a>(&'a self, lines: &[String]) -> Element<'a, Message> {
        let rendered = self.paper_journal_render_data();
        let header_line = lines
            .iter()
            .find(|line| line.starts_with("Journal (PAPER"))
            .cloned()
            .unwrap_or_else(|| {
                "Journal (PAPER · simulated ledger, distinct from REPLAY) — click a fill to trace its scanner snapshot, replay position, fee line, and tie-break"
                    .to_string()
            });
        let review_line = lines
            .iter()
            .find(|line| line.starts_with("PAPER REVIEW"))
            .cloned()
            .unwrap_or_else(|| rendered.review_line.clone());
        let mut section = column![
            row![
                text(header_line).size(style::text_size::SMALL),
                button(text("Export journal CSV").size(style::text_size::TINY))
                    .on_press(Message::PaperExportJournal),
            ]
            .align_y(Alignment::Center)
            .spacing(8),
            text(review_line).size(style::text_size::SMALL),
            rule::horizontal(1.0),
            self.paper_desk_journal_view(),
        ]
        .spacing(4);
        match &rendered.rows {
            Ok(rows) if rows.is_empty() => {
                section = section.push(text("No fills yet").size(style::text_size::SMALL));
            }
            Ok(rows) => {
                let selected = self.paper.selected_fill();
                let hidden = rows.len().saturating_sub(MAX_FILL_ROWS);
                if hidden > 0 {
                    section = section.push(
                        text(format!(
                            "Showing the latest {MAX_FILL_ROWS} of {} fills",
                            rows.len()
                        ))
                        .size(style::text_size::SMALL),
                    );
                }
                for (selection, label) in rows.iter().skip(hidden) {
                    let is_selected = selected == Some(*selection);
                    let selection = *selection;
                    section = section.push(
                        button(text(label.clone()).size(style::text_size::SMALL))
                            .style(move |theme, status| {
                                style::button::menu_body(theme, status, is_selected)
                            })
                            .on_press(Message::PaperJournalFillSelected(selection)),
                    );
                }
            }
            Err(err) => {
                section = section.push(text(err.clone()).size(style::text_size::SMALL));
            }
        }
        let export_line = lines
            .iter()
            .find(|line| line.starts_with("# MODE=PAPER"))
            .cloned()
            .or_else(|| self.paper.last_export().map(ToString::to_string));
        if let Some(export) = export_line {
            section = section.push(
                scrollable(
                    container(text(export).size(style::text_size::TINY))
                        .height(Length::Fixed(120.0)),
                )
                .height(Length::Fixed(120.0)),
            );
        }
        section.into()
    }
}

fn parse_positive_f64(raw: &str, field: &str) -> Result<f64, String> {
    let value: f64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid paper {field} '{raw}'"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("paper {field} must be positive, got '{raw}'"));
    }
    Ok(value)
}

fn parse_positive_qty(raw: &str) -> Result<Qty, String> {
    let qty = Qty::from_f64(parse_positive_f64(raw, "quantity")?);
    if qty.units <= 0 {
        return Err(format!("paper quantity is below one lot unit: '{raw}'"));
    }
    Ok(qty)
}

fn parse_positive_price(raw: &str) -> Result<Price, String> {
    let price = Price::from_f64(parse_positive_f64(raw, "price")?);
    if price.units <= 0 {
        return Err(format!("paper price is below one tick unit: '{raw}'"));
    }
    Ok(price)
}

fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::paper::{PaperConfig, PaperMarketQuote, PaperOrderSide};
    use exchange::{
        Ticker, Timeframe,
        adapter::Exchange,
        unit::{Price, Qty},
    };

    fn btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn eth() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            0.01,
            0.001,
            None,
        )
    }

    fn zone(id: &str, ticker: TickerInfo, lower: f64, upper: f64) -> ScannerSnapshot {
        ScannerSnapshot {
            highlight: ZoneHighlight {
                zone_id: id.to_string(),
                instrument: ticker.instrument_id(),
                timeframe: Timeframe::M5,
                lower: Price::from_f64(lower),
                upper: Price::from_f64(upper),
            },
            pane_uuid: Some(uuid::Uuid::from_u128(7)),
            link_group: Some(LinkGroup::A),
        }
    }

    fn quote(ticker: TickerInfo, as_of: u64, bid: f64, ask: f64) -> PaperMarketQuote {
        PaperMarketQuote::mid_or_mark(
            ticker.instrument_id(),
            UnixMs::new(as_of),
            Price::from_f64(bid),
            Price::from_f64(ask),
        )
    }

    fn started_session(ticker: TickerInfo, started_at: u64) -> PaperSession {
        let mut session = PaperSession::new();
        session.set_ticket_ticker(Some(ticker));
        session
            .init(
                PaperConfig::new(100_000_000, 5).expect("config"),
                UnixMs::new(started_at),
            )
            .expect("init");
        session
    }

    #[test]
    fn m53_ticket_fill_links_exact_scanner_zone_and_replay_time() {
        let t0 = 1_700_000_000_000u64;
        let t1 = t0 + 60_000;
        let t2 = t0 + 120_000;
        let ticker = btc();
        let mut session = started_session(ticker, t0);
        session
            .on_market_quote(quote(ticker, t1, 64_001.0, 64_003.0), None, None)
            .expect("quote");

        // Market buy with the BTC scanner zone selected and replay at t1.
        session.set_qty_input("0.5".to_string());
        session.set_side(PaperOrderSide::Buy);
        session.set_kind(TicketOrderKind::Market);
        let mid = zone("mid", ticker, 63_990.0, 64_010.0);
        let order_id = session
            .submit_ticket(ticker, UnixMs::new(t1), Some(&mid), Some(UnixMs::new(t1)))
            .expect("market buy fills");

        let rows = session.journal_rows().expect("journal");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.selection.order_id, order_id);
        assert_eq!(row.timestamp, UnixMs::new(t1));

        let link = session.fill_link(row.selection).expect("fill linked");
        let scanner = link.scanner.as_ref().expect("scanner snapshot linked");
        assert_eq!(scanner.selection().zone_id, "mid");
        assert_eq!(scanner.highlight.lower, Price::from_f64(63_990.0));
        assert_eq!(scanner.highlight.upper, Price::from_f64(64_010.0));
        assert_eq!(link.replay_time, Some(UnixMs::new(t1)));
        assert_eq!(link.replay_target(), UnixMs::new(t1));
        assert_eq!(link.ledger_time, UnixMs::new(t1));

        // A later fill whose current scanner zone is for ETH must not
        // link the BTC fill to the ETH zone.
        session
            .on_market_quote(quote(ticker, t2, 64_010.0, 64_012.0), None, None)
            .expect("quote2");
        let eth_zone = zone("eth-zone", eth(), 3_000.0, 3_010.0);
        session
            .submit_ticket(
                ticker,
                UnixMs::new(t2),
                Some(&eth_zone),
                Some(UnixMs::new(t2)),
            )
            .expect("second buy fills");
        let rows = session.journal_rows().expect("journal2");
        assert_eq!(rows.len(), 2);
        let link2 = session.fill_link(rows[1].selection).expect("link2");
        assert!(
            link2.scanner.is_none(),
            "a BTC fill must never link to the ETH scanner zone: {link2:?}"
        );
        assert_eq!(link2.replay_target(), UnixMs::new(t2));

        // Selecting the first fill resolves to the first fill's exact
        // link, not the second fill's (row position / wrong timestamp).
        let selected = session
            .select_fill(rows[0].selection)
            .expect("select first");
        assert_eq!(selected.selection, rows[0].selection);
        assert_eq!(selected.replay_target(), UnixMs::new(t1));
        assert_eq!(
            selected.scanner.as_ref().expect("zone").selection().zone_id,
            "mid"
        );

        // A tampered fill id is rejected and keeps the prior selection.
        let mut wrong = rows[0].selection;
        wrong.fill_id += 999;
        assert!(session.select_fill(wrong).is_err());
        assert_eq!(session.selected_fill(), Some(rows[0].selection));
    }

    #[test]
    fn m53_working_limit_fill_captures_scanner_and_replay_at_fill_time() {
        let t0 = 1_700_000_000_000u64;
        let t1 = t0 + 60_000;
        let t2 = t0 + 180_000;
        let ticker = btc();
        let mut session = started_session(ticker, t0);
        session
            .on_market_quote(quote(ticker, t1, 64_001.0, 64_003.0), None, None)
            .expect("quote");

        session.set_qty_input("1".to_string());
        session.set_price_input("64000".to_string());
        session.set_side(PaperOrderSide::Buy);
        session.set_kind(TicketOrderKind::Limit);
        let at_submit = zone("at-submit", ticker, 63_900.0, 64_100.0);
        let order_id = session
            .submit_ticket(
                ticker,
                UnixMs::new(t1),
                Some(&at_submit),
                Some(UnixMs::new(t1)),
            )
            .expect("limit accepted");
        assert_eq!(session.working_orders().expect("working").len(), 1);
        assert!(session.journal_rows().expect("journal").is_empty());

        // Price drops through the limit at t2 with a different zone
        // selected: the fill must link to the t2 snapshot and t2 replay
        // clock, not the submit-time ones.
        let at_fill = zone("at-fill", ticker, 63_990.0, 64_000.5);
        let created = session
            .on_market_quote(
                quote(ticker, t2, 63_999.0, 64_000.0),
                Some(&at_fill),
                Some(UnixMs::new(t2)),
            )
            .expect("crossing quote");
        assert_eq!(created, 1);
        assert!(session.working_orders().expect("working").is_empty());

        let rows = session.journal_rows().expect("journal");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].selection.order_id, order_id);
        assert_eq!(rows[0].timestamp, UnixMs::new(t2));
        let link = session.fill_link(rows[0].selection).expect("link");
        assert_eq!(
            link.scanner.as_ref().expect("zone").selection().zone_id,
            "at-fill"
        );
        assert_eq!(link.replay_target(), UnixMs::new(t2));
    }

    #[test]
    fn m53_export_contains_same_ledger_ids_as_journal_and_positions() {
        let t0 = 1_700_000_000_000u64;
        let ticker = btc();
        let mut session = started_session(ticker, t0);
        session
            .on_market_quote(quote(ticker, t0 + 1_000, 64_001.0, 64_003.0), None, None)
            .expect("quote");
        session.set_qty_input("0.5".to_string());
        session.set_side(PaperOrderSide::Buy);
        session.set_kind(TicketOrderKind::Market);
        session
            .submit_ticket(ticker, UnixMs::new(t0 + 1_000), None, None)
            .expect("buy");

        let rows = session.journal_rows().expect("journal");
        let positions = session.positions().expect("positions");
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].signed_qty_units, Qty::from_f64(0.5).units);

        let export = session.export_journal_csv().expect("export");
        for row in &rows {
            let expected = format!(
                "FILL,{},{}",
                row.selection.ledger_event_index, row.selection.fill_id
            );
            assert!(
                export.contains(&expected),
                "export missing journal identity {expected}:\n{export}"
            );
            assert!(
                export.contains(&format!(
                    "{},{},{},PAPER,",
                    row.selection.ledger_event_index, row.selection.fill_id, row.selection.order_id
                )),
                "export missing order id:\n{export}"
            );
        }
        let position_line = export
            .lines()
            .find(|line| line.starts_with("POSITION,"))
            .expect("position row exported");
        assert!(
            position_line.contains(&positions[0].signed_qty_units.to_string()),
            "exported position diverges from on-screen {positions:?}:\n{position_line}"
        );
        assert!(
            position_line.contains(&positions[0].total_pnl_cents.to_string()),
            "exported position pnl diverges:\n{position_line}"
        );

        // After a sell, a regenerated export must reflect the new
        // ledger, not replay the first export's stale rows.
        session.set_side(PaperOrderSide::Sell);
        session
            .on_market_quote(quote(ticker, t0 + 2_000, 64_005.0, 64_007.0), None, None)
            .expect("quote2");
        // Sell submitted at t0+2000 needs its quote already on the clock:
        // (clock is t0+2000 after the quote above)
        session
            .submit_ticket(ticker, UnixMs::new(t0 + 2_000), None, None)
            .expect("sell closes");
        let rows2 = session.journal_rows().expect("journal2");
        assert_eq!(rows2.len(), 2);
        let export2 = session.export_journal_csv().expect("export2");
        let fill_rows = export2.lines().filter(|l| l.starts_with("FILL,")).count();
        assert_eq!(
            fill_rows,
            rows2.len(),
            "export fill rows track journal:\n{export2}"
        );
        assert_ne!(export, export2);
    }

    #[test]
    fn m53_ticket_rejects_uninitialized_and_bad_inputs_without_touching_ledger() {
        let t0 = 1_700_000_000_000u64;
        let ticker = btc();
        let mut session = PaperSession::new();
        session.set_ticket_ticker(Some(ticker));
        session.set_qty_input("1".to_string());
        assert!(
            session
                .submit_ticket(ticker, UnixMs::new(t0), None, None)
                .is_err()
        );

        session
            .init(
                PaperConfig::new(100_000_000, 5).expect("config"),
                UnixMs::new(t0),
            )
            .expect("init");
        let entries_before = session.ledger_entries().len();
        assert_eq!(entries_before, 1, "only AccountInitialized");

        for bad_qty in ["", "0", "-1", "abc"] {
            session.set_qty_input(bad_qty.to_string());
            session.set_kind(TicketOrderKind::Market);
            assert!(
                session
                    .submit_ticket(ticker, UnixMs::new(t0 + 1_000), None, None)
                    .is_err(),
                "qty {bad_qty:?} must be rejected"
            );
        }
        session.set_qty_input("1".to_string());
        session.set_kind(TicketOrderKind::Limit);
        session.set_price_input("not-a-price".to_string());
        assert!(
            session
                .submit_ticket(ticker, UnixMs::new(t0 + 1_000), None, None)
                .is_err()
        );
        session.set_price_input("0".to_string());
        assert!(
            session
                .submit_ticket(ticker, UnixMs::new(t0 + 1_000), None, None)
                .is_err()
        );

        assert_eq!(
            session.ledger_entries().len(),
            entries_before,
            "rejected tickets must not append ledger events"
        );

        // Re-init is refused: the append-only ledger is never replaced.
        assert!(
            session
                .init(PaperConfig::new(1, 5).expect("config"), UnixMs::new(t0))
                .is_err()
        );
    }

    fn m54_replay_player(
        ticker: TickerInfo,
    ) -> (
        data::replay::ReplayPlayer,
        data::replay::ReplayPlayerSnapshot,
        data::replay::ReplayPlayerSnapshot,
    ) {
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayPlayer, ReplayPlayerConfig, ReplayRecorder,
            ReplayRecorderConfig, ReplaySpeed, ReplayStepMode, ReplayStream,
        };
        use data::scanner::OrderBlockConfig;
        use exchange::{Kline, UpdateCoverage, Volume, unit::PriceStep};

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
                Volume::TotalOnly(Qty::from_f64(1.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .expect("bar1");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(120_000),
                50_050.0,
                50_100.0,
                49_500.0,
                49_900.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(180_000)),
        ))
        .expect("bar2");

        let seg = rec.finish_segment();
        let stream = ReplayStream::from_segments(vec![seg]).expect("replay stream");
        let player_cfg = ReplayPlayerConfig {
            instrument,
            ticker_info: ticker,
            default_timeframe: Timeframe::M1,
            price_step: PriceStep::from(ticker.min_ticksize),
            scanner_config: OrderBlockConfig::default(),
            step_mode: ReplayStepMode::Event,
            initial_speed: ReplaySpeed::X1,
            size_unit: exchange::SizeUnit::default(),
        };
        let player = ReplayPlayer::new(stream.clone(), player_cfg.clone()).expect("replay player");

        let mut probe = ReplayPlayer::new(stream, player_cfg).expect("probe player");
        probe.step().expect("step 1");
        let snap1 = probe.snapshot();
        probe.step().expect("step 2");
        let snap2 = probe.snapshot();
        (player, snap1, snap2)
    }

    #[test]
    fn m55_journal_review_after_m54_sequence_traces_snapshot_replay_fee_and_paper_labels() {
        use data::paper::{
            PAPER_MODE_BADGE, PaperFillDelivery, PaperFillDeliveryOutcome, PaperLiquidityRole,
            PaperTransportMode,
        };

        let ticker = btc();
        let instrument = ticker.instrument_id();
        let (mut player, snap1, snap2) = m54_replay_player(ticker);

        let cfg = PaperConfig::new(10_000_000, 10)
            .expect("config")
            .with_fees(5, 15)
            .expect("fees")
            .with_max_bar_participation_bps(Some(4_000))
            .expect("participation");
        let mut session = PaperSession::new();
        session.set_ticket_ticker(Some(ticker));
        session.init(cfg, UnixMs::from_millis(1_000)).expect("init");

        // 1. Submit GTC Buy Limit 1.0 @ $50,000.00
        let entry_order_id = session
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(50_000.0),
                )
                .with_client_tag("m5-4-partial"),
                UnixMs::from_millis(1_500),
                None,
                None,
            )
            .expect("limit submitted");

        // 2. Replay bar 1 with linked scanner snapshot -> 0.4 BTC partial fill @ $50,000.00 (5 bps maker = 1,000c)
        let entry_zone = zone("m54-entry-ob", ticker, 49_800.0, 50_200.0);
        let fills_step1 = session
            .step_replay(&mut player, FeedUnits::ORDER, Some(&entry_zone))
            .expect("step replay 1");
        assert_eq!(fills_step1, 1);

        // 3. Cancel remainder (0.6 BTC)
        session
            .cancel_order(entry_order_id, UnixMs::from_millis(121_000))
            .expect("cancel remainder");

        // 4. Duplicate fill delivery before restart -> suppressed
        let partial_fill_entry = session
            .ledger_entries()
            .into_iter()
            .find(|e| matches!(e.kind, PaperLedgerEventKind::OrderFilled { .. }))
            .expect("partial fill ledger entry");
        let dup_delivery =
            PaperFillDelivery::from_ledger_entry(&partial_fill_entry).expect("delivery");
        assert!(matches!(
            session
                .deliver_fill(dup_delivery.clone(), Some(&entry_zone), None)
                .expect("dup 1"),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));
        assert!(matches!(
            session
                .replay_fill_entry(&partial_fill_entry, Some(&entry_zone), None)
                .expect("dup 2"),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));

        // 5. Persist versioned session journal to disk and restart
        let temp_dir = std::env::temp_dir().join(format!(
            "flowsurface_m5_5_journal_restart_{}_{}",
            std::process::id(),
            partial_fill_entry.timestamp.as_u64()
        ));
        std::fs::create_dir_all(&temp_dir).expect("temp dir");
        let journal_path = temp_dir.join("paper_session_journal.json");
        session
            .save_journal_to_path(&journal_path)
            .expect("save session journal");

        let mut restarted =
            PaperSession::load_journal_from_path(&journal_path).expect("reload session journal");

        // 6. Duplicate fill after restart -> still suppressed
        assert!(matches!(
            restarted
                .deliver_fill(dup_delivery, Some(&entry_zone), None)
                .expect("dup after restart"),
            PaperFillDeliveryOutcome::SuppressedDuplicate { .. }
        ));

        // 7. Advance replay to bar 2 -> cancelled remainder does NOT fill; then market sell closes
        let exit_zone = zone("m54-exit-ob", ticker, 49_500.0, 50_100.0);
        let fills_step2 = restarted
            .step_replay(&mut player, FeedUnits::ORDER, Some(&exit_zone))
            .expect("step replay 2");
        assert_eq!(fills_step2, 0, "cancelled remainder must not fill");

        let exit_pos = ReplayPosition::from_snapshot(&snap2);
        let exit_order_id = restarted
            .submit_order_with_replay_position(
                PaperOrderRequest::market(instrument, PaperOrderSide::Sell, Qty::from_f64(0.4)),
                UnixMs::from_millis(181_000),
                Some(&exit_zone),
                Some(exit_pos),
            )
            .expect("closing market sell");

        // 8. Open journal and trace every fill to snapshot, replay position, fee line, and PAPER label
        let rows = restarted
            .validate_journal_review()
            .expect("M5.5 journal review validation passes");
        assert_eq!(rows.len(), 2);

        let r0 = &rows[0];
        assert_eq!(r0.selection.order_id, entry_order_id);
        assert_eq!(r0.paper_label.as_str(), PAPER_MODE_BADGE);
        assert_eq!(r0.transport, PaperTransportMode::SimulatedLedgerOnly);
        assert_eq!(r0.liquidity, PaperLiquidityRole::Maker);
        assert_eq!(r0.fee_bps, 5);
        assert_eq!(r0.fee_cents, 1_000);
        assert_eq!(r0.notional_cents, 2_000_000);
        assert_eq!(
            r0.scanner_snapshot
                .as_ref()
                .expect("r0 snapshot")
                .highlight
                .zone_id,
            "m54-entry-ob"
        );
        assert_eq!(
            r0.replay_position,
            Some(ReplayPosition::from_snapshot(&snap1))
        );
        assert!(!r0.ambiguous_bar);
        assert_eq!(r0.assumed_tie_break, None);

        let r1 = &rows[1];
        assert_eq!(r1.selection.order_id, exit_order_id);
        assert_eq!(r1.paper_label.as_str(), PAPER_MODE_BADGE);
        assert_eq!(r1.transport, PaperTransportMode::SimulatedLedgerOnly);
        assert_eq!(r1.liquidity, PaperLiquidityRole::Taker);
        assert_eq!(r1.fee_bps, 15);
        assert!(r1.fee_cents > 0);
        assert_eq!(
            r1.scanner_snapshot
                .as_ref()
                .expect("r1 snapshot")
                .highlight
                .zone_id,
            "m54-exit-ob"
        );
        assert_eq!(r1.replay_position, Some(exit_pos));
        assert!(!r1.ambiguous_bar);
        assert_eq!(r1.assumed_tie_break, None);

        let lines = restarted.journal_lines();
        assert_eq!(lines.len(), 2);
        for (idx, line) in lines.iter().enumerate() {
            assert!(line.contains("PAPER"), "line {idx} missing PAPER: {line}");
            assert!(
                !line.to_ascii_uppercase().contains("LIVE"),
                "line {idx} must never contain LIVE: {line}"
            );
            assert!(line.contains("fee "), "line {idx} missing fee line: {line}");
            assert!(
                line.contains("replay_pos="),
                "line {idx} missing replay position: {line}"
            );
            assert!(
                !line.contains("MISSING"),
                "line {idx} must not have MISSING provenance: {line}"
            );
        }
        assert!(lines[0].contains("m54-entry-ob"));
        assert!(lines[0].contains("5bps Maker"));
        assert!(lines[0].contains(&format!("@{}ms", snap1.as_of.as_u64())));
        assert!(lines[1].contains("m54-exit-ob"));
        assert!(lines[1].contains("15bps Taker"));
        assert!(lines[1].contains(&format!("@{}ms", snap2.as_of.as_u64())));

        let csv = restarted.export_journal_csv().expect("export csv");
        assert!(csv.contains("# MODE=PAPER,"));
        let cost_line = csv
            .lines()
            .find(|l| l.starts_with("# COSTS,"))
            .expect("costs line");
        let sub = restarted
            .engine()
            .expect("engine")
            .sub_cent_summary()
            .expect("sub-cent summary");
        assert_eq!(
            cost_line.split(',').nth(1),
            Some(sub.total_fees_e8.to_string().as_str())
        );
        assert!(!csv.to_ascii_uppercase().contains("LIVE"));
        let fill_csv_lines: Vec<&str> = csv.lines().filter(|l| l.starts_with("FILL,")).collect();
        assert_eq!(fill_csv_lines.len(), 2);
        assert!(fill_csv_lines[0].contains("m54-entry-ob"));
        assert!(fill_csv_lines[0].contains("PAPER_SIMULATED_LEDGER_ONLY"));
        assert!(fill_csv_lines[0].contains(&snap1.as_of.as_u64().to_string()));
        assert!(fill_csv_lines[1].contains("m54-exit-ob"));
        assert!(fill_csv_lines[1].contains(&snap2.as_of.as_u64().to_string()));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    fn setup_replay_dashboard_with_scanner(
        ticker: TickerInfo,
        stream: data::replay::ReplayStream,
        zones: &[(&str, f64, f64)],
    ) -> (
        Dashboard,
        window::Id,
        iced::widget::pane_grid::Pane,
        iced::widget::pane_grid::Pane,
    ) {
        use crate::screen::dashboard::pane::{SeededZone, ZoneSelection};
        use data::layout::pane::ContentKind;
        use data::replay::{ReplayPlayerConfig, ReplaySpeed, ReplayStepMode};
        use data::scanner::OrderBlockConfig;
        use exchange::unit::PriceStep;

        let mut dash = Dashboard::blank();
        let client = reqwest::Client::new();
        let ds = crate::screen::dashboard::DataSources {
            api_http: client.clone(),
            exchange: exchange::adapter::AdapterHandles::spawn_venues(
                &client,
                std::iter::empty::<exchange::adapter::Venue>(),
                None,
            ),
            server: None,
        };
        let main = window::Id::unique();
        let panes: Vec<_> = dash.panes.iter().map(|(pane, _)| *pane).collect();
        let (scanner_pane, linked_chart) = (panes[0], panes[1]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);

        dash.set_focus(main, scanner_pane);
        let _ = dash.init_focused_pane(&ds, main, ticker, ContentKind::Scanner);
        dash.set_focus(main, linked_chart);
        let _ = dash.init_focused_pane(&ds, main, ticker, ContentKind::CandlestickChart);

        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("expected scanner pane");
            };
            for (zone_id, lower, upper) in zones {
                let mut z = SeededZone::new(
                    *zone_id,
                    ticker,
                    Timeframe::M1,
                    Price::from_f64(*lower),
                    Price::from_f64(*upper),
                );
                z.last_price = Some(Price::from_f64((*lower + *upper) * 0.5));
                z.last_seen_ms = Some(UnixMs::new(10_000));
                z.observed_flow_units = Some(100_000);
                panel.seed_zone(z).expect("seed zone");
            }
            panel.pump_until_idle();
            if let Some((first_id, _, _)) = zones.first() {
                let sel = ZoneSelection::from_row(
                    panel
                        .cached_ranked_rows()
                        .iter()
                        .find(|r| r.zone_id == *first_id)
                        .expect("first zone ranked"),
                );
                let _ = panel.select_zone(sel);
            }
        }

        let player_cfg = ReplayPlayerConfig {
            instrument: ticker.instrument_id(),
            ticker_info: ticker,
            default_timeframe: Timeframe::M1,
            price_step: PriceStep::from(ticker.min_ticksize),
            scanner_config: OrderBlockConfig::default(),
            step_mode: ReplayStepMode::Event,
            initial_speed: ReplaySpeed::X1,
            size_unit: exchange::SizeUnit::default(),
        };
        dash.set_focus(main, linked_chart);
        dash.load_replay_stream(main, stream, player_cfg)
            .expect("load replay stream");
        (dash, main, scanner_pane, linked_chart)
    }

    #[test]
    fn practice_file_names_differ_within_one_ms() {
        let live = std::path::Path::new("/tmp/flowsurface-o02/paper.json");
        let first = unused_practice_path(live, 4_242);
        let second = unused_practice_path(live, 4_242);
        assert_ne!(first, second);
    }

    #[test]
    fn seek_back_starts_a_practice_run_and_accepts_orders() {
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplayStream,
        };
        use exchange::{Kline, UpdateCoverage, Volume};

        let ticker = btc();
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
                50_000.0,
                50_200.0,
                49_800.0,
                50_050.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .expect("bar1");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(120_000),
                50_050.0,
                50_400.0,
                49_900.0,
                50_300.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(180_000)),
        ))
        .expect("bar2");
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");
        let (mut dash, _main, _scanner, _chart) = setup_replay_dashboard_with_scanner(
            ticker,
            stream,
            &[("seek-zone", 49_900.0, 50_100.0)],
        );

        dash.replay_seek(UnixMs::from_millis(170_000));
        dash.sync_paper_account();
        let cfg = PaperConfig::new(10_000_000, 10).expect("cfg");
        dash.init_paper_session(cfg, UnixMs::from_millis(170_000))
            .expect("init");
        dash.paper.set_ticket_ticker(Some(ticker));
        // A resting order makes the run non-empty, so the seek back must start a new run.
        dash.paper
            .submit_order(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                    Price::from_f64(40_000.0),
                ),
                UnixMs::from_millis(170_000),
                None,
                None,
            )
            .expect("resting order");

        let checksum = |dash: &Dashboard| {
            let ledger = dash.paper.engine().expect("engine").ledger();
            (ledger.entries.len(), ledger.ledger_checksum)
        };
        let old_run = checksum(&dash);

        // Seeking back only reviews: the run and its journal stay.
        dash.replay_seek(UnixMs::from_millis(130_000));
        assert_eq!(checksum(&dash), old_run);

        // A refused order puts the old run back.
        dash.paper.set_qty_input("not a number".to_string());
        assert!(dash.submit_paper_ticket().is_err());
        assert_eq!(checksum(&dash), old_run);

        dash.paper.set_qty_input("1".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.submit_paper_ticket()
            .expect("order after a seek back is accepted");
        let engine = dash.paper.engine().expect("engine");
        assert_eq!(engine.clock(), UnixMs::from_millis(130_000));
        assert!(
            engine
                .ledger()
                .entries
                .iter()
                .any(|e| matches!(e.kind, PaperLedgerEventKind::OrderFilled { .. }))
        );
    }

    #[test]
    fn m55_ambiguous_bar_fill_shows_assumed_tie_break_and_ambiguous_flag() {
        use data::paper::PaperBarTieBreak;
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplayStream,
        };
        use exchange::{Kline, UpdateCoverage, Volume};

        let ticker = btc();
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
                50_000.0,
                50_200.0,
                49_800.0,
                50_000.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .expect("bar1");
        rec.record(NormalizedEvent::completed_bar(
            instrument,
            units,
            Timeframe::M1,
            Kline::new(
                UnixMs::from_millis(120_000),
                50_500.0,
                52_500.0,
                48_500.0,
                51_500.0,
                Volume::TotalOnly(Qty::from_f64(50.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(180_000)),
        ))
        .expect("ambiguous bar2");
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");

        let (mut dash, _main, scanner_pane, _chart) = setup_replay_dashboard_with_scanner(
            ticker,
            stream,
            &[
                ("ambig-entry", 49_900.0, 50_100.0),
                ("ambig-stop", 48_500.0, 49_100.0),
            ],
        );
        let cfg = PaperConfig::new(10_000_000, 10)
            .expect("cfg")
            .with_fees(5, 10)
            .expect("fees")
            .with_ambiguous_bar_tie_break(PaperBarTieBreak::StopFirstPessimistic)
            .expect("tie break");
        // Production opens the replay account through sync_paper_account first.
        dash.sync_paper_account();
        dash.init_paper_session(cfg, UnixMs::from_millis(1_000))
            .expect("init");
        dash.paper.set_ticket_ticker(Some(ticker));

        // Step 1 via production Dashboard::replay_step -> PaperSession::step_replay.
        dash.replay_step();
        let snap1 = dash.replay_session().player().expect("player").snapshot();
        let expected_pos1 = ReplayPosition::from_snapshot(&snap1);

        // Submit market buy via production ticket path.
        dash.paper.set_qty_input("1".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.submit_paper_ticket().expect("long entry");

        // Target Limit submitted BEFORE StopMarket so order_id ordering cannot resolve target first.
        let as_of = dash.replay_session().clock().expect("clock");
        let _target_id = dash
            .paper
            .submit_order_with_replay_position(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(52_000.0),
                )
                .with_reduce_only(true),
                as_of,
                None,
                Some(expected_pos1),
            )
            .expect("target limit");
        let stop_id = dash
            .paper
            .submit_order_with_replay_position(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(49_000.0),
                )
                .with_reduce_only(true),
                as_of,
                None,
                Some(expected_pos1),
            )
            .expect("stop market");

        // Switch scanner selection to the stop zone before stepping onto the ambiguous bar.
        {
            use crate::screen::dashboard::pane::ZoneSelection;
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("scanner pane");
            };
            let sel = ZoneSelection::from_row(
                panel
                    .cached_ranked_rows()
                    .iter()
                    .find(|r| r.zone_id == "ambig-stop")
                    .expect("stop zone ranked"),
            );
            let _ = panel.select_zone(sel);
        }

        // Step 2 via production Dashboard::replay_step -> PaperSession::step_replay processes ambiguous bar2.
        dash.replay_step();
        let snap2 = dash.replay_session().player().expect("player").snapshot();
        let expected_pos2 = ReplayPosition::from_snapshot(&snap2);
        assert!(expected_pos2.applied_event_count.is_some());
        assert!(expected_pos2.snapshot_checksum.is_some());

        let rows = dash
            .paper
            .validate_journal_review()
            .expect("ambiguous journal passes review");
        assert_eq!(rows.len(), 2);

        assert!(!rows[0].ambiguous_bar);
        assert_eq!(rows[0].assumed_tie_break, None);
        assert_eq!(rows[0].replay_position, Some(expected_pos1));

        let ambig_row = &rows[1];
        assert_eq!(ambig_row.selection.order_id, stop_id);
        assert!(ambig_row.ambiguous_bar);
        assert_eq!(
            ambig_row.assumed_tie_break,
            Some(PaperBarTieBreak::StopFirstPessimistic)
        );
        assert_eq!(ambig_row.replay_position, Some(expected_pos2));
        let detail = ambig_row
            .ambiguous_bar_detail
            .as_ref()
            .expect("ambiguous bar detail");
        assert_eq!(detail.resolved_order_id, Some(stop_id));
        assert_eq!(detail.competing_order_ids.len(), 2);

        let line = ambig_row.line();
        assert!(line.contains("ambiguous_bar=true"), "{line}");
        assert!(line.contains("tie_break=StopFirstPessimistic"), "{line}");
        assert!(line.contains("ambig-stop"), "{line}");
        assert!(
            line.contains(&format!("@{}ms", snap2.as_of.as_u64())),
            "{line}"
        );
        assert!(line.contains("PAPER"), "{line}");
        assert!(!line.to_ascii_uppercase().contains("LIVE"), "{line}");

        let drawer_lines = dash.orders_drawer_render_lines(DrawerKind::Journal);
        assert!(
            drawer_lines
                .iter()
                .any(|l| l.contains("PAPER REVIEW: OK (2 verified fills)")),
            "{drawer_lines:?}"
        );
        assert!(
            drawer_lines
                .iter()
                .any(|l| l.contains("ambiguous_bar=true") && l.contains("ambig-stop")),
            "{drawer_lines:?}"
        );

        let csv = dash
            .paper
            .export_validated_journal_csv()
            .expect("strict validated csv");
        assert!(csv.contains("REVIEW_STATUS=PASS"), "{csv}");
        let ambig_csv = csv
            .lines()
            .filter(|l| l.starts_with("FILL,"))
            .nth(1)
            .expect("second fill csv");
        assert!(
            ambig_csv.contains("true,StopFirstPessimistic"),
            "{ambig_csv}"
        );
        assert!(ambig_csv.ends_with(",OK"), "{ambig_csv}");
    }

    #[test]
    fn m55_negative_missing_snapshot_or_replay_ambiguous_without_tie_break_or_live_label_fails() {
        use data::paper::{PaperBarTieBreak, PaperLabel};
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplayStream,
        };
        use exchange::{Kline, UpdateCoverage, Volume};

        let t0 = 1_700_000_000_000u64;
        let t1 = t0 + 60_000;
        let ticker = btc();
        let instrument = ticker.instrument_id();

        // Negative 1: Unlinked fill (missing scanner snapshot) driven through Dashboard
        // fails review (but persists and exports), and is explicitly flagged in CSV and drawer UI.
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
                64_000.0,
                64_010.0,
                63_990.0,
                64_002.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .expect("bar");
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");
        let (mut no_snap_dash, _main, scanner_pane, _chart) =
            setup_replay_dashboard_with_scanner(ticker, stream.clone(), &[]);
        // Unlink scanner so no snapshot is captured.
        no_snap_dash.panes.get_mut(scanner_pane).unwrap().link_group = None;
        no_snap_dash.sync_paper_account();
        no_snap_dash
            .init_paper_session(
                PaperConfig::new(10_000_000, 5).expect("cfg"),
                UnixMs::from_millis(1_000),
            )
            .expect("init");
        no_snap_dash.replay_step();
        no_snap_dash.paper.set_ticket_ticker(Some(ticker));
        no_snap_dash.paper.set_qty_input("0.5".to_string());
        no_snap_dash
            .submit_paper_ticket()
            .expect("fill without snapshot");

        let err = no_snap_dash
            .paper
            .validate_journal_review()
            .expect_err("fill with no snapshot must fail");
        assert!(err.contains("snapshot"), "{err}");
        assert!(
            no_snap_dash
                .paper
                .export_validated_journal_csv()
                .is_ok_and(|csv| csv.contains("REVIEW_STATUS=FAIL:"))
        );
        // Structural persistence still succeeds (labels/fees/checksums
        // are sound); only the strict review rejects the missing
        // scanner link, before and after a save/reload round-trip.
        let no_snap_json = no_snap_dash
            .paper
            .to_journal_json()
            .expect("structurally sound journal without scanner link persists");
        let no_snap_reloaded =
            PaperSession::from_journal_json(&no_snap_json).expect("reload without scanner link");
        assert!(no_snap_reloaded.validate_journal_review().is_err());
        let flagged_csv = no_snap_dash
            .paper
            .export_journal_csv()
            .expect("flagged csv");
        assert!(flagged_csv.contains("REVIEW_STATUS=FAIL:"), "{flagged_csv}");
        let csv_fill = flagged_csv
            .lines()
            .find(|l| l.starts_with("FILL,"))
            .expect("fill");
        assert!(
            csv_fill.contains(",MISSING,MISSING,MISSING,MISSING,"),
            "{csv_fill}"
        );
        assert!(csv_fill.contains("FAIL:"), "{csv_fill}");
        let drawer_lines = no_snap_dash.orders_drawer_render_lines(DrawerKind::Journal);
        assert!(
            drawer_lines
                .iter()
                .any(|l| l.contains("PAPER REVIEW_FAIL:")),
            "{drawer_lines:?}"
        );
        assert!(
            drawer_lines
                .iter()
                .any(|l| l.contains("snapshot=MISSING") && l.contains("REVIEW_WARN=")),
            "{drawer_lines:?}"
        );

        // Negative 2: Fill with no replay position driven through Dashboard outside replay
        // fails review (but persists and exports), and flags MISSING in CSV and drawer.
        let mut no_replay_dash = Dashboard::blank();
        no_replay_dash
            .init_paper_session(
                PaperConfig::new(10_000_000, 5).expect("cfg"),
                UnixMs::new(t0),
            )
            .expect("init");
        no_replay_dash
            .paper
            .on_market_quote(quote(ticker, t1, 64_001.0, 64_003.0), None, None)
            .expect("quote");
        let snap_zone = zone("neg-zone", ticker, 63_990.0, 64_010.0);
        no_replay_dash.paper.set_ticket_ticker(Some(ticker));
        no_replay_dash.paper.set_qty_input("0.5".to_string());
        no_replay_dash
            .paper
            .submit_ticket(ticker, UnixMs::new(t1), Some(&snap_zone), None)
            .expect("fill without replay");
        let err = no_replay_dash
            .paper
            .validate_journal_review()
            .expect_err("fill with no replay link must fail");
        assert!(err.contains("replay"), "{err}");
        assert!(
            no_replay_dash
                .paper
                .export_validated_journal_csv()
                .is_ok_and(|csv| csv.contains("REVIEW_STATUS=FAIL:"))
        );
        // No-replay (live-path) fills still persist structurally so the
        // shutdown save in main.rs is not dropped; review keeps failing.
        let no_replay_json = no_replay_dash
            .paper
            .to_journal_json()
            .expect("structurally sound journal without replay link persists");
        let no_replay_reloaded =
            PaperSession::from_journal_json(&no_replay_json).expect("reload without replay link");
        assert!(
            no_replay_reloaded
                .validate_journal_review()
                .is_err_and(|e| e.contains("replay"))
        );
        let flagged_csv2 = no_replay_dash
            .paper
            .export_journal_csv()
            .expect("flagged csv2");
        assert!(
            flagged_csv2.contains("REVIEW_STATUS=FAIL:"),
            "{flagged_csv2}"
        );
        let csv_fill2 = flagged_csv2
            .lines()
            .find(|l| l.starts_with("FILL,"))
            .expect("fill2");
        assert!(
            csv_fill2.contains(",MISSING,MISSING,MISSING,MISSING,"),
            "{csv_fill2}"
        );
        let drawer_lines2 = no_replay_dash.orders_drawer_render_lines(DrawerKind::Journal);
        assert!(
            drawer_lines2
                .iter()
                .any(|l| l.contains("replay_pos=MISSING") && l.contains("REVIEW_WARN=")),
            "{drawer_lines2:?}"
        );

        // Negative 3: Ambiguous bar without tie-break resolution (`RejectBarOnAmbiguity`)
        // refuses to emit an unflagged ambiguous fill on the real ReplayPlayer path; and
        // persisted JSON with `scanner: null` or `replay_position: null` is rejected.
        let mut ambig_rec = ReplayRecorder::new(ReplayRecorderConfig::new(
            2,
            instrument,
            HistoryKind::TradesAndBars,
        ))
        .expect("recorder2");
        ambig_rec
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                Kline::new(
                    UnixMs::from_millis(60_000),
                    50_000.0,
                    50_100.0,
                    49_900.0,
                    50_000.0,
                    Volume::TotalOnly(Qty::from_f64(10.0)),
                    ticker.min_ticksize,
                ),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(120_000)),
            ))
            .expect("b1");
        ambig_rec
            .record(NormalizedEvent::completed_bar(
                instrument,
                units,
                Timeframe::M1,
                Kline::new(
                    UnixMs::from_millis(120_000),
                    50_500.0,
                    52_500.0,
                    48_500.0,
                    51_500.0,
                    Volume::TotalOnly(Qty::from_f64(50.0)),
                    ticker.min_ticksize,
                ),
                UpdateCoverage::Complete,
                Some(UnixMs::from_millis(180_000)),
            ))
            .expect("b2");
        let ambig_stream =
            ReplayStream::from_segments(vec![ambig_rec.finish_segment()]).expect("stream");
        let (mut reject_dash, _m, _sp, _ch) = setup_replay_dashboard_with_scanner(
            ticker,
            ambig_stream,
            &[("reject-zone", 49_900.0, 50_100.0)],
        );
        let reject_cfg = PaperConfig::new(10_000_000, 5)
            .expect("cfg")
            .with_ambiguous_bar_tie_break(PaperBarTieBreak::RejectBarOnAmbiguity)
            .expect("reject tie-break");
        reject_dash
            .init_paper_session(reject_cfg, UnixMs::from_millis(1_000))
            .expect("init");
        reject_dash.replay_step();
        reject_dash.paper.set_ticket_ticker(Some(ticker));
        reject_dash.paper.set_qty_input("1".to_string());
        reject_dash.submit_paper_ticket().expect("entry");
        let snap_now = reject_dash.replay_session().player().unwrap().snapshot();
        let pos_now = ReplayPosition::from_snapshot(&snap_now);
        reject_dash
            .paper
            .submit_order_with_replay_position(
                PaperOrderRequest::limit(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(52_000.0),
                )
                .with_reduce_only(true),
                snap_now.as_of,
                None,
                Some(pos_now),
            )
            .expect("target");
        reject_dash
            .paper
            .submit_order_with_replay_position(
                PaperOrderRequest::stop_market(
                    instrument,
                    PaperOrderSide::Sell,
                    Qty::from_f64(1.0),
                    Price::from_f64(49_000.0),
                )
                .with_reduce_only(true),
                snap_now.as_of,
                None,
                Some(pos_now),
            )
            .expect("stop");
        reject_dash.replay_step();
        assert!(
            reject_dash
                .paper
                .error()
                .is_some_and(|e| e.contains("ambiguous bar")),
            "ambiguous bar without tie-break must error: {:?}",
            reject_dash.paper.error()
        );
        assert_eq!(
            reject_dash.paper.journal_rows().expect("rows").len(),
            1,
            "rejected ambiguous bar must not create an unflagged fill"
        );

        // Negative 4: Paper label conflating PAPER with REPLAY or LIVE fails on real session
        // through journal_rows(), validate_journal_review(), export_journal_csv(), and persistence.
        for bad_label in ["LIVE", "PAPER LIVE", "BROKER", "REAL_MONEY"] {
            assert!(
                PaperLabel::new(bad_label).is_err(),
                "PaperLabel must reject {bad_label:?}"
            );
        }
        let mut conflated_cfg = PaperConfig::new(10_000_000, 5).expect("cfg");
        conflated_cfg.paper_label = PaperLabel::new("PAPER REPLAY").expect("constructed");
        let mut conflated_session = PaperSession::new();
        conflated_session.set_ticket_ticker(Some(ticker));
        conflated_session
            .init(conflated_cfg, UnixMs::new(t0))
            .expect("init");
        conflated_session
            .on_market_quote(quote(ticker, t1, 64_001.0, 64_003.0), None, None)
            .expect("quote");
        conflated_session.set_qty_input("0.5".to_string());
        conflated_session
            .submit_ticket(
                ticker,
                UnixMs::new(t1),
                Some(&snap_zone),
                Some(UnixMs::new(t1)),
            )
            .expect("fill");
        assert!(
            conflated_session.journal_rows().is_err(),
            "journal_rows must reject PAPER REPLAY label"
        );
        assert!(
            conflated_session.validate_journal_review().is_err(),
            "validate_journal_review must reject PAPER REPLAY label"
        );
        assert!(
            conflated_session.export_journal_csv().is_err(),
            "export_journal_csv must reject PAPER REPLAY label"
        );
        assert!(
            conflated_session.to_journal_json().is_err(),
            "to_journal_json must reject PAPER REPLAY label"
        );

        // Negative 5: Persisted JSON tampered with LIVE label/transport fails
        // structurally; None scanner/replay links load structurally but fail
        // strict review; a row whose net != gross - fee fails structure.
        let (mut valid_dash, _m, _sp, _ch) = setup_replay_dashboard_with_scanner(
            ticker,
            stream,
            &[("valid-zone", 63_990.0, 64_010.0)],
        );
        valid_dash
            .init_paper_session(
                PaperConfig::new(10_000_000, 5).expect("cfg"),
                UnixMs::from_millis(1_000),
            )
            .expect("init");
        valid_dash.replay_step();
        valid_dash.paper.set_ticket_ticker(Some(ticker));
        valid_dash.paper.set_qty_input("0.5".to_string());
        valid_dash.submit_paper_ticket().expect("valid fill");
        let valid_json = valid_dash.paper.to_journal_json().expect("valid json");
        let mut parsed: serde_json::Value = serde_json::from_str(&valid_json).expect("json");
        parsed["fill_links"][0]["scanner"] = serde_json::Value::Null;
        let no_scanner_loaded = PaperSession::from_journal_json(&parsed.to_string())
            .expect("structural load keeps fill without scanner link");
        assert!(
            no_scanner_loaded
                .validate_journal_review()
                .is_err_and(|e| e.contains("snapshot")),
            "review must reject None scanner link"
        );
        let mut parsed2: serde_json::Value = serde_json::from_str(&valid_json).expect("json");
        parsed2["fill_links"][0]["replay_position"] = serde_json::Value::Null;
        parsed2["fill_links"][0]["replay_time"] = serde_json::Value::Null;
        let no_replay_loaded = PaperSession::from_journal_json(&parsed2.to_string())
            .expect("structural load keeps fill without replay link");
        assert!(
            no_replay_loaded
                .validate_journal_review()
                .is_err_and(|e| e.contains("replay")),
            "review must reject None replay_position link"
        );
        let tampered_live = valid_json.replace("\"PAPER\"", "\"LIVE\"");
        assert!(
            PaperSession::from_journal_json(&tampered_live).is_err(),
            "from_journal_json must reject LIVE label"
        );
        let tampered_transport = valid_json.replace("SimulatedLedgerOnly", "Live");
        assert!(
            PaperSession::from_journal_json(&tampered_transport).is_err(),
            "from_journal_json must reject Live transport"
        );
        // Row-level marker/net verification: net must equal gross - fee
        // from the ledger/fee entries, not whatever a marker claims.
        let valid_rows = valid_dash.paper.journal_rows().expect("valid rows");
        let mut tampered_net_row = valid_rows[0].clone();
        tampered_net_row.net_realized_pnl_cents =
            tampered_net_row.gross_realized_pnl_cents - tampered_net_row.fee_cents + 1;
        assert!(
            tampered_net_row
                .validate_structure()
                .is_err_and(|e| e.contains("net")),
            "net != gross - fee must fail structural validation"
        );
        assert!(tampered_net_row.validate_review().is_err());
        for bad_row_text in [
            "LIVE fill #1 order #1 @1000ms BTCUSDT",
            "PAPER LIVE fill #1 order #1 @1000ms BTCUSDT",
            "REPLAY fill #1 order #1 @1000ms BTCUSDT",
        ] {
            assert!(
                validate_paper_row_text(bad_row_text).is_err(),
                "row text {bad_row_text:?} must fail paper label validation"
            );
        }
    }

    #[test]
    fn m55_journal_drawer_view_builds_with_traceable_rows() {
        use data::paper::PaperBarTieBreak;
        use data::replay::{
            HistoryKind, NormalizedEvent, ReplayRecorder, ReplayRecorderConfig, ReplayStream,
        };
        use exchange::{Kline, UpdateCoverage, Volume};

        let ticker = btc();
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
                64_000.0,
                64_010.0,
                63_990.0,
                64_003.0,
                Volume::TotalOnly(Qty::from_f64(10.0)),
                ticker.min_ticksize,
            ),
            UpdateCoverage::Complete,
            Some(UnixMs::from_millis(120_000)),
        ))
        .expect("bar");
        let stream = ReplayStream::from_segments(vec![rec.finish_segment()]).expect("stream");

        let (mut dash, _main, _scanner_pane, linked_chart) = setup_replay_dashboard_with_scanner(
            ticker,
            stream,
            &[("drawer-zone", 63_990.0, 64_010.0)],
        );
        let cfg = PaperConfig::new(10_000_000, 10)
            .expect("cfg")
            .with_ambiguous_bar_tie_break(PaperBarTieBreak::StopFirstPessimistic)
            .expect("tie break");
        dash.sync_paper_account();
        dash.init_paper_session(cfg, UnixMs::from_millis(1_000))
            .expect("init");
        dash.replay_step();
        let snap = dash.replay_session().player().expect("player").snapshot();
        dash.paper.set_ticket_ticker(Some(ticker));
        dash.paper.set_qty_input("0.5".to_string());
        dash.submit_paper_ticket().expect("buy");

        // Save and reload via Dashboard persistence API.
        let temp_dir = std::env::temp_dir().join(format!(
            "flowsurface_m55_drawer_persist_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&temp_dir).expect("temp dir");
        let journal_path = temp_dir.join("paper_journal.json");
        dash.save_paper_journal_to_path(&journal_path)
            .expect("save journal");
        dash.load_paper_journal_from_path(&journal_path)
            .expect("load journal");
        let _ = std::fs::remove_dir_all(&temp_dir);

        // Chart markers were pushed on reload.
        if let pane::Content::Kline {
            chart: Some(chart), ..
        } = &dash.panes.get(linked_chart).unwrap().content
        {
            assert!(!chart.paper_chart_markers().is_empty());
        } else {
            panic!("linked chart expected");
        }

        // Inspect rendered drawer lines AND exercise the iced Element widget tree.
        let lines = dash.orders_drawer_render_lines(DrawerKind::Journal);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("PAPER [PAPER_SIMULATED_LEDGER_ONLY]")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("PAPER REVIEW: OK (1 verified fills)")),
            "{lines:?}"
        );
        let fill_line = lines
            .iter()
            .find(|l| l.contains("fill #1"))
            .expect("rendered fill line");
        assert!(fill_line.contains("drawer-zone"), "{fill_line}");
        assert!(
            fill_line.contains(&format!("@{}ms", snap.as_of.as_u64())),
            "{fill_line}"
        );
        assert!(fill_line.contains("events="), "{fill_line}");
        assert!(fill_line.contains("chk="), "{fill_line}");
        assert!(fill_line.contains("fee "), "{fill_line}");
        assert!(fill_line.contains("ambiguous_bar=false"), "{fill_line}");
        assert!(!fill_line.contains("MISSING"), "{fill_line}");
        assert!(!fill_line.contains("REVIEW_WARN"), "{fill_line}");
        assert!(
            !fill_line.to_ascii_uppercase().contains("LIVE"),
            "{fill_line}"
        );

        let element = dash.orders_drawer_content(DrawerKind::Journal);
        let size_hint = element.as_widget().size_hint();
        assert!(size_hint.width != iced::Length::Fixed(0.0));
        let rows = dash.paper.validate_journal_review().expect("valid review");
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn m55_production_live_kline_on_bar_links_scanner_and_pushes_markers() {
        use crate::screen::dashboard::pane::{SeededZone, ZoneSelection};
        use data::layout::pane::ContentKind;
        use exchange::{UpdateCoverage, UpdateMeta, Volume, adapter::StreamKind};

        let ticker = btc();
        let mut dash = Dashboard::blank();
        let client = reqwest::Client::new();
        let ds = crate::screen::dashboard::DataSources {
            api_http: client.clone(),
            exchange: exchange::adapter::AdapterHandles::spawn_venues(
                &client,
                std::iter::empty::<exchange::adapter::Venue>(),
                None,
            ),
            server: None,
        };
        let main = window::Id::unique();
        let panes: Vec<_> = dash.panes.iter().map(|(pane, _)| *pane).collect();
        let (scanner_pane, linked_chart) = (panes[0], panes[1]);
        dash.panes.get_mut(scanner_pane).unwrap().link_group = Some(LinkGroup::A);
        dash.panes.get_mut(linked_chart).unwrap().link_group = Some(LinkGroup::A);
        dash.set_focus(main, scanner_pane);
        let _ = dash.init_focused_pane(&ds, main, ticker, ContentKind::Scanner);
        dash.set_focus(main, linked_chart);
        let _ = dash.init_focused_pane(&ds, main, ticker, ContentKind::CandlestickChart);

        {
            let state = dash.panes.get_mut(scanner_pane).unwrap();
            let pane::Content::Scanner(Some(panel)) = &mut state.content else {
                panic!("scanner pane");
            };
            let mut z = SeededZone::new(
                "live-bar-zone",
                ticker,
                Timeframe::M5,
                Price::from_f64(63_900.0),
                Price::from_f64(64_100.0),
            );
            z.last_price = Some(Price::from_f64(64_000.0));
            z.last_seen_ms = Some(UnixMs::new(10_000));
            z.observed_flow_units = Some(100_000);
            panel.seed_zone(z).expect("seed");
            panel.pump_until_idle();
            let sel = ZoneSelection::from_row(&panel.cached_ranked_rows()[0]);
            let _ = panel.select_zone(sel);
        }

        let t0 = 1_700_000_000_000u64;
        let t1 = t0 + 300_000;
        let t2 = t0 + 600_000;
        dash.init_paper_session(
            PaperConfig::new(10_000_000, 5).expect("cfg"),
            UnixMs::new(t0),
        )
        .expect("init");
        dash.paper
            .on_market_quote(quote(ticker, t1, 64_500.0, 64_505.0), None, None)
            .expect("quote");
        dash.paper.set_ticket_ticker(Some(ticker));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_price_input("64000".to_string());
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Limit);
        let limit_id = dash.submit_paper_ticket().expect("resting limit");
        assert!(dash.paper.journal_rows().expect("empty").is_empty());

        let stream = dash
            .panes
            .get(linked_chart)
            .unwrap()
            .streams
            .ready_iter()
            .expect("ready streams")
            .find(|s| matches!(s, StreamKind::Kline { ticker_info, .. } if *ticker_info == ticker))
            .copied()
            .expect("kline stream");
        let generation = dash
            .panes
            .get(linked_chart)
            .unwrap()
            .subscription_generation;
        let bar = Kline::new(
            UnixMs::new(t2),
            64_400.0,
            64_450.0,
            63_950.0,
            64_050.0,
            Volume::TotalOnly(Qty::from_f64(25.0)),
            ticker.min_ticksize,
        );
        let _ = dash.ingest_live_kline(
            &stream,
            &bar,
            UpdateMeta::new(
                generation,
                ticker,
                UnixMs::new(t2),
                UnixMs::new(t2),
                Some(1),
                None,
                UpdateCoverage::Complete,
            ),
            main,
        );

        let rows = dash.paper.journal_rows().expect("journal after live bar");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].selection.order_id, limit_id);
        assert_eq!(
            rows[0]
                .scanner_snapshot
                .as_ref()
                .expect("scanner")
                .highlight
                .zone_id,
            "live-bar-zone"
        );
        assert_eq!(rows[0].timestamp, UnixMs::new(t2));
        assert!(rows[0].marker_id.is_some());
        // Live-path fill has no replay position: it must still persist
        // structurally (shutdown save must not drop it) while strict
        // M5.5 review/export continue to flag the missing replay link.
        assert_eq!(rows[0].replay_position, None);
        let live_json = dash
            .paper
            .to_journal_json()
            .expect("live fill persists structurally");
        let live_reloaded =
            PaperSession::from_journal_json(&live_json).expect("live journal reloads");
        assert!(live_reloaded.validate_journal_structure().is_ok());
        assert!(live_reloaded.validate_journal_review().is_err());
    }

    fn live_bar(time: u64, high: f64, low: f64, close: f64) -> Kline {
        Kline::new(
            UnixMs::new(time),
            close,
            high,
            low,
            close,
            exchange::Volume::TotalOnly(Qty::from_f64(1.0)),
            btc().min_ticksize,
        )
    }

    fn feed(session: &mut PaperSession, bar: Kline, at: u64) -> usize {
        session
            .on_live_kline(
                btc().instrument_id(),
                Timeframe::M5,
                bar,
                UnixMs::new(at),
                None,
            )
            .expect("live kline")
    }

    fn resting_buy(session: &mut PaperSession, limit: f64, at: u64) {
        let request = PaperOrderRequest::limit(
            btc().instrument_id(),
            PaperOrderSide::Buy,
            Qty::from_f64(0.5),
            Price::from_f64(limit),
        );
        session
            .submit_order(request, UnixMs::new(at), None, None)
            .expect("limit");
    }

    #[test]
    fn live_bar_range_from_before_an_order_cannot_fill_it() {
        let t0 = 1_700_000_100_000;
        let mut session = started_session(btc(), t0);
        // The bar already dipped to 63,000 before the order existed.
        assert_eq!(
            feed(
                &mut session,
                live_bar(t0, 64_100.0, 63_000.0, 64_000.0),
                t0 + 1_000
            ),
            0
        );
        resting_buy(&mut session, 63_500.0, t0 + 2_000);
        assert_eq!(
            feed(
                &mut session,
                live_bar(t0, 64_100.0, 63_000.0, 64_050.0),
                t0 + 3_000
            ),
            0
        );
        // A new low that predates nothing: trades through the limit now.
        assert_eq!(
            feed(
                &mut session,
                live_bar(t0, 64_100.0, 62_900.0, 63_800.0),
                t0 + 4_000
            ),
            1
        );
    }

    #[test]
    fn live_book_prices_fills_and_takes_over_from_bars() {
        let t0 = 1_700_000_100_000;
        let mut session = started_session(btc(), t0);
        let instrument = btc().instrument_id();
        let top = |at: u64, bid: f64, ask: f64| BookTop {
            received_at: UnixMs::new(at),
            bid: (Price::from_f64(bid), Qty::from_f64(2.0)),
            ask: (Price::from_f64(ask), Qty::from_f64(0.2)),
        };
        let book = |session: &mut PaperSession, at: u64, bid: f64, ask: f64| {
            session
                .on_live_book(instrument, top(at, bid, ask), || None)
                .expect("book")
        };
        resting_buy(&mut session, 63_500.0, t0);
        assert_eq!(book(&mut session, t0 + 100, 63_999.0, 64_001.0), 0);
        // While the book is fresh a bar update does not price anything.
        assert_eq!(
            feed(
                &mut session,
                live_bar(t0, 64_000.0, 63_000.0, 63_000.0),
                t0 + 200
            ),
            0
        );
        // Only the displayed 0.2 fills at first.
        assert_eq!(book(&mut session, t0 + 400, 63_398.0, 63_400.0), 1);
        let positions = session.positions().expect("positions");
        assert_eq!(positions[0].abs_qty, Qty::from_f64(0.2));
    }

    #[test]
    fn journal_autosaves_and_an_unreadable_file_is_kept() {
        let dir = std::env::temp_dir().join(format!("paper-journal-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("paper-journal.json");
        std::fs::write(&path, "not a journal").expect("write");

        let mut dash = Dashboard::blank();
        assert!(dash.attach_paper_journal(path.clone()).is_err());
        assert!(!path.exists());
        let kept: Vec<_> = std::fs::read_dir(&dir).expect("list").flatten().collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(
            std::fs::read_to_string(kept[0].path()).expect("kept"),
            "not a journal"
        );

        let t0 = 1_700_000_100_000;
        dash.init_paper_session(
            PaperConfig::new(10_000_000, 5).expect("cfg"),
            UnixMs::new(t0),
        )
        .expect("init");
        let now = std::time::Instant::now();
        dash.autosave_paper_journal(now);
        dash.paper.finish_autosave();
        resting_buy(&mut dash.paper, 63_500.0, t0);
        dash.autosave_paper_journal(now + AUTOSAVE_INTERVAL);

        dash.paper.finish_autosave();
        assert_eq!(dash.paper.save_error(), None);

        // Moving to another layout keeps the account and its file.
        let mut other = Dashboard::blank();
        other.adopt_paper_session(dash.take_paper_session());
        assert!(other.holds_paper_account() && !dash.holds_paper_account());

        let mut reloaded = Dashboard::blank();
        assert_eq!(reloaded.attach_paper_journal(path), Ok(true));
        assert_eq!(reloaded.paper.working_orders().expect("orders").len(), 1);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn interleaved_timeframes_still_trigger_an_older_stop_on_a_wick() {
        let t0 = 1_700_000_100_000;
        let mut session = started_session(btc(), t0);
        let instrument = btc().instrument_id();
        let feed_tf = |session: &mut PaperSession, tf, bar, at: u64| {
            session
                .on_live_kline(instrument, tf, bar, UnixMs::new(at), None)
                .expect("live kline")
        };
        feed_tf(
            &mut session,
            Timeframe::M1,
            live_bar(t0, 64_000.0, 64_000.0, 64_000.0),
            t0 + 100,
        );
        let entry = PaperOrderRequest::market(instrument, PaperOrderSide::Buy, Qty::from_f64(0.5));
        session
            .submit_bracket_with_replay_position(
                entry,
                Some(Price::from_f64(63_500.0)),
                None,
                UnixMs::new(t0 + 200),
                None,
                None,
            )
            .expect("entry with stop");
        for (tf, at) in [(Timeframe::M1, 300), (Timeframe::M5, 400)] {
            feed_tf(
                &mut session,
                tf,
                live_bar(t0, 64_000.0, 64_000.0, 64_000.0),
                t0 + at,
            );
        }
        // A newer unrelated order must not hide the wick from the stop.
        resting_buy(&mut session, 60_000.0, t0 + 450);
        let fills = feed_tf(
            &mut session,
            Timeframe::M1,
            live_bar(t0, 64_000.0, 63_400.0, 64_000.0),
            t0 + 500,
        );
        assert_eq!(fills, 1);
        assert!(
            session
                .positions()
                .expect("positions")
                .iter()
                .all(|p| p.signed_qty_units == 0)
        );
    }

    #[test]
    fn practice_data_never_touches_the_live_account() {
        let dir = std::env::temp_dir().join(format!("paper-accounts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let mut dash = Dashboard::blank();
        dash.attach_paper_journal(dir.join("paper-journal.json"))
            .expect("attach");
        dash.start_paper_session().expect("start");
        assert!(dash.paper.is_live_account());
        let started = dash.paper.engine().expect("engine").clock();
        resting_buy(&mut dash.paper, 63_500.0, started.as_u64());

        // Replay or demo on screen: a separate, empty account.
        let practice = dash.new_practice_account(None, PriceSource::Replay);
        let live = std::mem::replace(&mut dash.paper, practice);
        dash.paper_accounts.parked_live = Some(Box::new(live));
        dash.paper_accounts.practice_source = PriceSource::Replay;
        assert!(!dash.paper.is_initialized() && dash.holds_paper_account());
        assert!(dash.paper_account_notices()[0].starts_with("PRACTICE"));

        // Moving layouts takes the live account, not the practice one.
        let mut other = Dashboard::blank();
        other.adopt_paper_session(dash.take_paper_session());
        assert_eq!(other.paper.working_orders().expect("orders").len(), 1);
        dash.paper_accounts.parked_live = Some(Box::new(other.take_paper_session().session));

        // Back on live prices the live account returns, orders intact.
        dash.sync_paper_account();
        assert!(dash.paper.is_live_account());
        assert_eq!(dash.paper.working_orders().expect("orders").len(), 1);
        dash.active_dispatch_source = Some(crate::screen::dashboard::demo::FeedSource::Demo);
        assert!(!dash.accepts_paper_prices());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn market_orders_and_closes_refuse_an_old_price_and_the_drawer_warns() {
        let now = UnixMs::now().as_u64();
        let mut dash = Dashboard::blank();
        dash.paper = started_session(btc(), now - 600_000);
        dash.paper.live.wall_clock = true;
        dash.paper
            .on_market_quote(quote(btc(), now - 300_000, 63_999.0, 64_001.0), None, None)
            .expect("old quote");
        dash.paper.set_ticket_ticker(Some(btc()));
        dash.paper.set_qty_input("0.5".to_string());
        dash.paper.set_kind(TicketOrderKind::Market);
        let err = dash.submit_paper_ticket().expect_err("old price");
        assert!(err.contains("no price for"), "{err}");
        assert_eq!(
            dash.paper
                .engine()
                .expect("engine")
                .live_summary()
                .ticket_count,
            0
        );

        resting_buy(&mut dash.paper, 63_500.0, now);
        assert!(dash.paper_account_notices()[0].contains("not checked"));
        dash.paper
            .on_market_quote(
                quote(btc(), UnixMs::now().as_u64(), 63_999.0, 64_001.0),
                None,
                None,
            )
            .expect("fresh quote");
        assert!(dash.paper_account_notices().is_empty());
        dash.submit_paper_ticket()
            .expect("fills on a current price");

        // A book newer than the order's own time must not reject the order.
        let ahead = UnixMs::new(UnixMs::now().as_u64() + 1_000);
        let level = |price: f64| (Price::from_f64(price), Qty::from_f64(5.0));
        dash.paper.live.books.insert(
            btc().instrument_id(),
            BookTop {
                received_at: ahead,
                bid: level(63_999.0),
                ask: level(64_001.0),
            },
        );
        dash.submit_paper_ticket().expect("fills on the book");
    }

    #[test]
    fn practice_to_live_without_parked_live_flushes_and_resets() {
        let dir =
            std::env::temp_dir().join(format!("paper-practice-reset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let practice_path = dir.join("paper-practice-test.json");
        let mut dash = Dashboard::blank();
        dash.paper = dash.new_practice_account(None, PriceSource::Replay);
        dash.paper.autosave.path = Some(practice_path.clone());
        let started = UnixMs::new(1_700_000_000_000);
        dash.paper
            .init(PaperConfig::new(10_000_000, 5).expect("cfg"), started)
            .expect("init");
        resting_buy(&mut dash.paper, 63_500.0, started.as_u64());
        assert!(dash.paper.is_practice_account());
        assert!(!dash.paper.is_live_account());
        assert!(dash.paper_accounts.parked_live.is_none());

        dash.sync_paper_account();

        assert!(practice_path.exists(), "practice journal must be flushed");
        assert!(dash.paper.is_live_account());
        assert!(!dash.paper.is_practice_account());
        assert!(!dash.paper.is_initialized());
        assert_eq!(dash.paper.practice_source, None);
        assert!(dash.paper.autosave.path.is_none());
        assert_eq!(dash.paper_accounts.practice_source, PriceSource::Live);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    fn live_session_long_one(ticker: TickerInfo, opened: UnixMs) -> PaperSession {
        let mut session = PaperSession::default();
        session
            .init(PaperConfig::new(10_000_000, 0).unwrap(), opened)
            .unwrap();
        session.account_kind = AccountKind::Live;
        session.practice_source = None;
        session.live.wall_clock = true;
        let price = Price::from_f64(50_000.0);
        let quote = PaperMarketQuote::mid_or_mark(ticker.instrument_id(), opened, price, price);
        session.on_market_quote(quote, None, None).unwrap();
        session
            .submit_order(
                PaperOrderRequest::market(
                    ticker.instrument_id(),
                    PaperOrderSide::Buy,
                    Qty::from_f64(1.0),
                ),
                opened,
                None,
                None,
            )
            .unwrap();
        session
    }

    #[test]
    fn funding_is_looked_up_charged_and_retried() {
        let hour = 3_600_000;
        let now = UnixMs::now();
        let opened = UnixMs::from_millis(now.as_u64() - 3 * hour);
        let ticker = TickerInfo::new(
            exchange::Ticker::new("BTCUSDT", exchange::adapter::Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let instrument = ticker.instrument_id();
        let mut session = live_session_long_one(ticker, opened);
        session.engine_mut().unwrap().start_funding(opened);
        let start = std::time::Instant::now();

        assert_eq!(session.due_funding(start), [(instrument, opened)]);
        assert!(session.due_funding(start).is_empty(), "asked just now");

        session.on_funding(instrument, now, Err("offline".to_owned()));
        assert!(session.funding_gaps()[0].contains("offline"));

        let retry = start + FUNDING_POLL_INTERVAL;
        assert_eq!(session.due_funding(retry), [(instrument, opened)]);
        let settled = UnixMs::from_millis(now.as_u64() - 2 * hour);
        session.on_funding(
            instrument,
            now,
            Ok(vec![FundingSettlement {
                settled_at: settled,
                rate_e10: 1_000_000,
                mark_price: Some(Price::from_f64(50_000.0)),
            }]),
        );
        assert!(session.funding_gaps().is_empty());
        assert_eq!(session.live_summary().unwrap().total_funding_cents, 500);
        session.validate_journal_structure().unwrap();

        let csv = session.export_journal_csv().unwrap();
        let columns = |prefix: &str| {
            let line = csv.lines().find(|line| line.starts_with(prefix)).unwrap();
            line.matches(',').count()
        };
        assert_eq!(columns("FUNDING,"), columns("RECORD_TYPE,"));

        // The last hour stays open for late settlements.
        let through = UnixMs::from_millis(now.as_u64() - hour);
        assert_eq!(
            session.due_funding(retry + FUNDING_POLL_INTERVAL),
            [(instrument, through)]
        );
        session.live.wall_clock = false;
        assert!(
            session
                .due_funding(retry + 9 * FUNDING_POLL_INTERVAL)
                .is_empty()
        );
    }

    #[test]
    fn a_price_beyond_the_visible_book_has_no_known_size() {
        let level = |p: f64, q: f64| (Price::from_f64(p), Qty::from_f64(q));
        let depth = Depth {
            bids: [level(98.0, 3.0), level(100.0, 2.0)].into_iter().collect(),
            asks: [level(101.0, 4.0), level(103.0, 5.0)].into_iter().collect(),
        };
        let shown = |side, p| displayed_at(&depth, side, Price::from_f64(p)).map(|q| q.to_f64());
        assert_eq!(shown(PaperOrderSide::Buy, 100.0), Some(2.0));
        assert_eq!(shown(PaperOrderSide::Buy, 99.0), Some(0.0));
        assert_eq!(shown(PaperOrderSide::Buy, 97.0), None);
        assert_eq!(shown(PaperOrderSide::Sell, 102.0), Some(0.0));
        assert_eq!(shown(PaperOrderSide::Sell, 104.0), None);
    }

    #[test]
    fn coin_margined_contracts_are_refused_on_the_ticket() {
        let mut dash = Dashboard::blank();
        dash.start_paper_session().unwrap();
        let ticker =
            exchange::Ticker::new("BTCUSD_PERP", exchange::adapter::Exchange::BinanceInverse);
        dash.paper
            .set_ticket_ticker(Some(TickerInfo::new(ticker, 0.1, 1.0, Some(100.0))));
        dash.paper.set_qty_input("1".to_owned());
        let err = dash.submit_paper_ticket().unwrap_err();
        assert!(err.contains("coin-margined"), "{err}");
        assert!(dash.paper.live_working_orders().is_empty());
    }

    #[test]
    fn feed_sizes_become_order_quantities() {
        let ticker = |contract_size| {
            let ticker =
                exchange::Ticker::new("BTC-USDT-SWAP", exchange::adapter::Exchange::OkexLinear);
            TickerInfo::new(ticker, 0.1, 0.01, contract_size)
        };
        let convert = |contract_size, demo, unit, qty| {
            FeedUnits::new(&ticker(contract_size), demo, unit)
                .order_qty(Qty::from_f64(qty), Price::from_f64(50_000.0))
                .to_f64()
        };
        assert_eq!(convert(None, false, SizeUnit::Quote, 100_000.0), 2.0);
        assert_eq!(convert(None, false, SizeUnit::Base, 2.0), 2.0);
        // 0.01 BTC per contract.
        assert_eq!(
            convert(Some(0.01), false, SizeUnit::Quote, 100_000.0),
            200.0
        );
        assert_eq!(convert(Some(0.01), false, SizeUnit::Base, 2.0), 200.0);
        // Demo sizes follow the setting and are never in contracts.
        assert_eq!(convert(Some(0.01), true, SizeUnit::Quote, 100_000.0), 2.0);
        assert_eq!(convert(Some(0.01), true, SizeUnit::Base, 2.0), 2.0);
    }

    #[test]
    fn demo_sizes_reach_paper_trading_as_order_quantities() {
        let price = Price::from_f64(64_000.0);
        let units = FeedUnits::new(&super::super::demo::demo_ticker(), true, volume_size_unit());
        let sent = super::super::demo::demo_qty(2.5, price.to_f64());
        assert!((units.order_qty(sent, price).to_f64() - 2.5).abs() < 1e-6);
    }

    #[test]
    fn feed_gap_label_shows_only_while_fills_are_paused() {
        assert_eq!(feed_gap_label(true), Some("FEED GAP, fills paused"));
        assert_eq!(feed_gap_label(false), None);
    }

    #[test]
    fn only_a_recording_is_read_in_feed_units() {
        let main = crate::window::Id::unique();
        let mut dash = Dashboard::orderflow();
        assert_eq!(dash.replay_units(), FeedUnits::ORDER);
        dash.load_demo_replay_fixture(main).expect("fixture");
        assert_eq!(dash.replay_units(), FeedUnits::ORDER);

        let ticker = dash.replay_session().ticker_info().expect("ticker");
        dash.replay
            .set_source_label("Source: 1 local JSONL file".to_owned());
        assert_eq!(
            dash.replay_units(),
            FeedUnits::new(&ticker, false, volume_size_unit())
        );
    }
}
