//! Trade journal analytics for the paper-trading engine.
//!
//! Everything in this module is derived from the append-only [`PaperLedger`]:
//! trade episodes, equity curves, performance statistics and CSV exports are
//! pure functions of ledger entries plus optional, user-supplied annotations
//! and price paths. All results describe SIMULATED paper trading only; nothing
//! here is a record of live execution.
//!
//! Money is always integer cents (`i64`) and prices and quantities stay in
//! their fixed-point units; no floating point is used for money. Realized P&L
//! and costs reconcile to the cent with [`PaperLedger`]-level totals: the sum of
//! `net_pnl_cents` over all episodes equals the account's
//! `net_realized_pnl_cents`.

use crate::paper::{PaperLedger, PaperLedgerEventKind, PaperOrderSide, PaperPositionSide};
use exchange::{
    InstrumentId, UnixMs,
    unit::{Price, Qty},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// Fixed-point divisors that turn `price_units * qty_units` into cents, matching
// the paper engine's notional arithmetic.
const CENT_DIVISOR_NO_CS: i128 = 100_000_000_000_000_000; // 10^11 (price) * 10^8 (qty) / 10^2 (cents)
const CENT_DIVISOR_WITH_CS: i128 = 10_000_000_000_000_000_000_000_000; // 10^17 * 10^8
const CONTRACT_SCALE: f64 = 100_000_000.0; // 10^8
const BPS_DENOMINATOR: i128 = 10_000;
const MS_PER_HOUR: u64 = 3_600_000;
const CSV_HEADER: &str = "open_ledger_index,instrument,side,open_time_ms,close_time_ms,\
entry_qty_units,avg_entry_price_units,avg_exit_price_units,gross_pnl_cents,fees_cents,\
net_pnl_cents,fill_count,setup,ambiguity_flags,funding_cents,strategy";

/// Ambiguity flag set when an ambiguous bar was evaluated while the episode
/// was open on the same instrument.
pub const FLAG_AMBIGUOUS_BAR: &str = "ambiguous_bar";
/// Flag on the episode closed by the first half of a flip fill.
pub const FLAG_FLIP_CLOSE: &str = "flip_close";
/// Flag on the episode opened by the remainder of a flip fill.
pub const FLAG_FLIP_OPEN: &str = "flip_open";

/// Setup label used for statistics buckets when an episode has no setup.
pub const UNTAGGED_SETUP: &str = "untagged";

/// One round trip on one instrument: from a flat position to the next return
/// to flat (or, for a still-open episode, to the end of the ledger).
///
/// A flip fill (long to short or short to long in a single fill) closes one
/// episode and opens the next; the fill's quantity, gross P&L and fee are split
/// between the two proportionally.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TradeEpisode {
    /// Instrument traded.
    pub instrument: InstrumentId,
    /// Direction of the episode: `Long` or `Short`.
    pub side: PaperPositionSide,
    /// Ledger index of the fill that opened this episode. Stable across
    /// ledger appends, so it is the key used by [`JournalAnnotations`].
    pub open_ledger_index: u64,
    /// Timestamp of the opening fill.
    pub open_time: UnixMs,
    /// Timestamp of the fill that returned the position to flat, `None` while open.
    pub close_time: Option<UnixMs>,
    /// Total quantity added to the position by this episode's entry-side fills.
    pub entry_qty: Qty,
    /// Quantity-weighted average entry price.
    pub avg_entry_price: Price,
    /// Quantity-weighted average exit price, `None` if nothing has been closed.
    pub avg_exit_price: Option<Price>,
    /// Realized gross P&L attributed to this episode, before fees.
    pub gross_pnl_cents: i64,
    /// Fees attributed to this episode (entry and exit fills, flip fills split).
    pub fees_cents: i64,
    /// Net funding paid while it was open; negative when more was received.
    #[serde(default)]
    pub funding_cents: i64,
    /// `gross_pnl_cents - fees_cents - funding_cents`.
    pub net_pnl_cents: i64,
    /// Number of fills touching this episode. A flip fill counts toward both episodes.
    pub fill_count: u64,
    /// Client tag of the order that opened the episode.
    pub setup: Option<String>,
    /// Analytic flags such as [`FLAG_AMBIGUOUS_BAR`], [`FLAG_FLIP_CLOSE`] and [`FLAG_FLIP_OPEN`].
    pub ambiguity_flags: Vec<String>,
    /// Strategy that opened the episode, when its opening order carries a signal
    /// key. Filled by `live_signals::episodes_with_strategy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<String>,
}

impl TradeEpisode {
    /// Whether the episode has been returned to flat.
    pub fn is_closed(&self) -> bool {
        self.close_time.is_some()
    }
}

/// Per-episode user notes. Keyed by [`TradeEpisode::open_ledger_index`] inside
/// [`JournalAnnotations`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EpisodeAnnotation {
    /// Why the trader entered.
    pub entry_reason: Option<String>,
    /// Why the trader exited.
    pub exit_reason: Option<String>,
    /// Mistake labels, without duplicates.
    pub mistake_tags: Vec<String>,
    /// Setup label that replaces the order's client tag in statistics.
    pub setup_override: Option<String>,
}

/// Journal annotations keyed by episode open ledger index. Stored separately
/// from the ledger, which stays append-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JournalAnnotations {
    /// Notes keyed by [`TradeEpisode::open_ledger_index`].
    pub episodes: BTreeMap<u64, EpisodeAnnotation>,
}

impl JournalAnnotations {
    /// Returns the notes for the episode opened at `open_ledger_index`, if any.
    pub fn get(&self, open_ledger_index: u64) -> Option<&EpisodeAnnotation> {
        self.episodes.get(&open_ledger_index)
    }

    /// Sets the entry reason for an episode.
    pub fn set_entry_reason(&mut self, open_ledger_index: u64, reason: impl Into<String>) {
        self.entry_mut(open_ledger_index).entry_reason = Some(reason.into());
    }

    /// Sets the exit reason for an episode.
    pub fn set_exit_reason(&mut self, open_ledger_index: u64, reason: impl Into<String>) {
        self.entry_mut(open_ledger_index).exit_reason = Some(reason.into());
    }

    /// Adds a mistake tag to an episode. Duplicates are ignored.
    pub fn add_mistake_tag(&mut self, open_ledger_index: u64, tag: impl Into<String>) {
        let tag = tag.into();
        let notes = self.entry_mut(open_ledger_index);
        if !notes.mistake_tags.contains(&tag) {
            notes.mistake_tags.push(tag);
        }
    }

    /// Sets or clears the setup override for an episode.
    pub fn set_setup_override(&mut self, open_ledger_index: u64, setup: Option<String>) {
        self.entry_mut(open_ledger_index).setup_override = setup;
    }

    /// Copies each annotated setup override onto the matching episode's `setup`
    /// field, so that the `stats_by_*` functions use the overridden label.
    pub fn apply_setup_overrides(&self, episodes: &mut [TradeEpisode]) {
        for episode in episodes.iter_mut() {
            if let Some(Some(setup)) = self
                .episodes
                .get(&episode.open_ledger_index)
                .map(|notes| notes.setup_override.as_ref())
            {
                episode.setup = Some(setup.clone());
            }
        }
    }

    fn entry_mut(&mut self, open_ledger_index: u64) -> &mut EpisodeAnnotation {
        self.episodes.entry(open_ledger_index).or_default()
    }
}

/// Maximum adverse and favourable excursion of an episode, in cents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excursion {
    /// Worst unrealized P&L seen, `<= 0`.
    pub mae_cents: i64,
    /// Best unrealized P&L seen, `>= 0`.
    pub mfe_cents: i64,
}

/// Price range seen while an episode was open, as recorded by the paper engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeExcursion {
    pub low: Price,
    pub high: Price,
}

impl EpisodeExcursion {
    pub fn at(price: Price) -> Self {
        Self {
            low: price,
            high: price,
        }
    }

    pub fn include(&mut self, price: Price) {
        self.low = self.low.min(price);
        self.high = self.high.max(price);
    }
}

/// Summary statistics over a set of closed episodes. All P&L values are net of fees.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceStats {
    /// Number of closed episodes.
    pub trade_count: u64,
    /// Episodes with net P&L above zero.
    pub win_count: u64,
    /// Episodes with net P&L below zero.
    pub loss_count: u64,
    /// Winners as a share of all closed episodes, in basis points.
    pub win_rate_bps: i64,
    /// Sum of net P&L of winning episodes, `>= 0`.
    pub gross_profit: i64,
    /// Sum of net P&L of losing episodes, `<= 0`.
    pub gross_loss: i64,
    /// Sum of net P&L across all closed episodes.
    pub net_pnl: i64,
    /// `gross_profit / |gross_loss|` in thousandths. `None` when there are no losses.
    pub profit_factor_milli: Option<i64>,
    /// Average net P&L per closed episode.
    pub expectancy_cents: i64,
    /// Average net P&L of winning episodes (0 when none).
    pub avg_win: i64,
    /// Average net P&L of losing episodes, `<= 0` (0 when none).
    pub avg_loss: i64,
    /// Largest single net P&L (0 when none).
    pub best: i64,
    /// Smallest single net P&L (0 when none).
    pub worst: i64,
    /// Longest run of consecutive losing episodes, in input order. A
    /// non-losing episode ends the run.
    pub max_consecutive_losses: u64,
}

/// Realized-equity point, from [`equity_curve`].
pub type EquityPoint = (UnixMs, i64);

// --- Episode construction ---

#[derive(Debug, Clone, Copy)]
struct FillView {
    ledger_index: u64,
    ts: UnixMs,
    instrument: InstrumentId,
    side: PaperOrderSide,
    order_id: u64,
    qty: i64,
    price: i64,
    gross: i64,
    fee: i64,
}

#[derive(Debug, Clone)]
struct EpisodeBuilder {
    instrument: InstrumentId,
    side: PaperPositionSide,
    open_ledger_index: u64,
    open_time: UnixMs,
    close_time: Option<UnixMs>,
    entry_qty_units: i64,
    entry_value: i128,
    exit_qty_units: i64,
    exit_value: i128,
    gross_pnl_cents: i64,
    fees_cents: i64,
    funding_cents: i64,
    fill_count: u64,
    setup: Option<String>,
    flags: Vec<String>,
}

impl EpisodeBuilder {
    fn finish(self) -> TradeEpisode {
        let avg_entry_price =
            Price::from_units(average_units(self.entry_value, self.entry_qty_units));
        let avg_exit_price = (self.exit_qty_units > 0)
            .then(|| Price::from_units(average_units(self.exit_value, self.exit_qty_units)));
        TradeEpisode {
            instrument: self.instrument,
            side: self.side,
            open_ledger_index: self.open_ledger_index,
            open_time: self.open_time,
            close_time: self.close_time,
            entry_qty: Qty::from_units(self.entry_qty_units),
            avg_entry_price,
            avg_exit_price,
            gross_pnl_cents: self.gross_pnl_cents,
            fees_cents: self.fees_cents,
            funding_cents: self.funding_cents,
            net_pnl_cents: self
                .gross_pnl_cents
                .saturating_sub(self.fees_cents)
                .saturating_sub(self.funding_cents),
            fill_count: self.fill_count,
            setup: self.setup,
            ambiguity_flags: self.flags,
            strategy: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct InstrumentState {
    signed_qty: i64,
    current: Option<usize>,
}

#[derive(Default)]
struct EpisodeFolder {
    episodes: Vec<EpisodeBuilder>,
    instruments: BTreeMap<InstrumentId, InstrumentState>,
    order_tags: BTreeMap<u64, Option<String>>,
}

impl EpisodeFolder {
    fn on_fill(&mut self, fill: FillView) {
        let mut state = self
            .instruments
            .get(&fill.instrument)
            .copied()
            .unwrap_or_default();
        let delta = fill.side.signed_multiplier() * fill.qty;

        if state.signed_qty == 0 || state.current.is_none() {
            // Flat (or inconsistent state): open a fresh episode.
            state.current = Some(self.open_episode(&fill, fill.qty, fill.fee));
            state.signed_qty = delta;
        } else if let Some(idx) = state.current
            && state.signed_qty.signum() == delta.signum()
        {
            // Adding to the position.
            self.touch(idx, fill.qty, fill.price, fill.gross, fill.fee, false);
            state.signed_qty += delta;
        } else if let Some(idx) = state.current {
            let open_abs = state.signed_qty.abs();
            if fill.qty <= open_abs {
                // Reducing or closing.
                self.touch(idx, fill.qty, fill.price, fill.gross, fill.fee, true);
                state.signed_qty += delta;
                if state.signed_qty == 0 {
                    self.close(idx, fill.ts);
                    state.current = None;
                }
            } else {
                // Flip: close the open episode with `open_abs`, open the next with the rest.
                let close_fee = div_round(
                    i128::from(fill.fee) * i128::from(open_abs),
                    i128::from(fill.qty),
                );
                let open_fee = fill.fee - close_fee;
                self.touch(idx, open_abs, fill.price, fill.gross, close_fee, true);
                self.flag(idx, FLAG_FLIP_CLOSE);
                self.close(idx, fill.ts);

                let remainder = fill.qty - open_abs;
                let rest = FillView {
                    qty: remainder,
                    gross: 0,
                    ..fill
                };
                let new_idx = self.open_episode(&rest, remainder, open_fee);
                self.flag(new_idx, FLAG_FLIP_OPEN);
                state.current = Some(new_idx);
                state.signed_qty = fill.side.signed_multiplier() * remainder;
            }
        }

        self.instruments.insert(fill.instrument, state);
    }

    fn on_ambiguous_bar(&mut self, instrument: InstrumentId) {
        if let Some(idx) = self
            .instruments
            .get(&instrument)
            .and_then(|state| state.current)
        {
            self.flag(idx, FLAG_AMBIGUOUS_BAR);
        }
    }

    /// Charges funding to the trade that was open just before `settled_at`,
    /// which may have closed before the rate was published.
    fn on_funding(&mut self, instrument: InstrumentId, settled_at: UnixMs, cents: i64) {
        if let Some(episode) = self.episodes.iter_mut().rev().find(|e| {
            e.instrument == instrument
                && e.open_time < settled_at
                && e.close_time.is_none_or(|closed| closed >= settled_at)
        }) {
            episode.funding_cents += cents;
        }
    }

    fn open_episode(&mut self, fill: &FillView, qty: i64, fee: i64) -> usize {
        let setup = self.order_tags.get(&fill.order_id).cloned().flatten();
        let side = match fill.side {
            PaperOrderSide::Buy => PaperPositionSide::Long,
            PaperOrderSide::Sell => PaperPositionSide::Short,
        };
        self.episodes.push(EpisodeBuilder {
            instrument: fill.instrument,
            side,
            open_ledger_index: fill.ledger_index,
            open_time: fill.ts,
            close_time: None,
            entry_qty_units: qty,
            entry_value: i128::from(fill.price) * i128::from(qty),
            exit_qty_units: 0,
            exit_value: 0,
            gross_pnl_cents: 0,
            fees_cents: fee,
            funding_cents: 0,
            fill_count: 1,
            setup,
            flags: Vec::new(),
        });
        self.episodes.len() - 1
    }

    fn touch(&mut self, idx: usize, qty: i64, price: i64, gross: i64, fee: i64, exit: bool) {
        let episode = &mut self.episodes[idx];
        let value = i128::from(price) * i128::from(qty);
        if exit {
            episode.exit_qty_units += qty;
            episode.exit_value += value;
        } else {
            episode.entry_qty_units += qty;
            episode.entry_value += value;
        }
        episode.gross_pnl_cents += gross;
        episode.fees_cents += fee;
        episode.fill_count += 1;
    }

    fn close(&mut self, idx: usize, ts: UnixMs) {
        self.episodes[idx].close_time = Some(ts);
    }

    fn flag(&mut self, idx: usize, flag: &str) {
        let flags = &mut self.episodes[idx].flags;
        if !flags.iter().any(|existing| existing == flag) {
            flags.push(flag.to_owned());
        }
    }
}

/// Builds trade episodes from the ledger's fills, in the order they were opened.
///
/// The returned index of each episode is its position in the vector. Use
/// [`TradeEpisode::open_ledger_index`] as the stable key when attaching
/// annotations. Episodes still open at the end of the ledger have
/// `close_time == None` and are excluded from [`stats`] and the `stats_by_*`
/// functions.
pub fn build_episodes(ledger: &PaperLedger) -> Vec<TradeEpisode> {
    let mut folder = EpisodeFolder::default();

    for entry in &ledger.entries {
        match &entry.kind {
            PaperLedgerEventKind::OrderSubmitted {
                order_id,
                client_tag,
                ..
            } => {
                folder.order_tags.insert(*order_id, client_tag.clone());
            }
            PaperLedgerEventKind::OrderFilled {
                order_id,
                instrument,
                side,
                fill_qty,
                fill_price,
                fee_cents,
                gross_realized_pnl_cents,
                ..
            } => folder.on_fill(FillView {
                ledger_index: entry.index,
                ts: entry.timestamp,
                instrument: *instrument,
                side: *side,
                order_id: *order_id,
                qty: fill_qty.units,
                price: fill_price.units,
                gross: *gross_realized_pnl_cents,
                fee: *fee_cents,
            }),
            PaperLedgerEventKind::AmbiguousBarEvaluated { instrument, .. } => {
                folder.on_ambiguous_bar(*instrument);
            }
            PaperLedgerEventKind::FundingApplied {
                instrument,
                settled_at,
                funding_cents,
                ..
            } => folder.on_funding(*instrument, *settled_at, *funding_cents),
            _ => {}
        }
    }

    folder
        .episodes
        .into_iter()
        .map(EpisodeBuilder::finish)
        .collect()
}

// --- Equity and drawdown ---

/// Realized-equity curve: the starting cash, then one point per `OrderFilled`
/// or funding entry equal to `initial_cash_cents` plus the cumulative realized
/// P&L less fees and funding so far. Without the first point a loss on the first fill would not count
/// as drawdown.
pub fn equity_curve(ledger: &PaperLedger, initial_cash_cents: i64) -> Vec<EquityPoint> {
    let mut realized = 0i64;
    let mut curve: Vec<EquityPoint> = ledger
        .entries
        .first()
        .map(|entry| (entry.timestamp, initial_cash_cents))
        .into_iter()
        .collect();
    for entry in &ledger.entries {
        let change = match &entry.kind {
            PaperLedgerEventKind::OrderFilled {
                fee_cents,
                gross_realized_pnl_cents,
                ..
            } => gross_realized_pnl_cents - fee_cents,
            PaperLedgerEventKind::FundingApplied { funding_cents, .. } => -funding_cents,
            _ => continue,
        };
        realized = realized.saturating_add(change);
        curve.push((entry.timestamp, initial_cash_cents.saturating_add(realized)));
    }
    curve
}

/// Largest peak-to-trough decline of an equity curve, in cents, as a
/// non-negative magnitude. Returns 0 for curves that never decline.
pub fn max_drawdown_cents(curve: &[EquityPoint]) -> i64 {
    max_drawdown(curve).0
}

/// Largest peak-to-trough decline as basis points of the peak it fell from,
/// measured at the point of the largest cent drawdown. Returns 0 when the
/// peak is not positive.
pub fn max_drawdown_bps(curve: &[EquityPoint]) -> i64 {
    max_drawdown(curve).1
}

fn max_drawdown(curve: &[EquityPoint]) -> (i64, i64) {
    let mut peak: Option<i64> = None;
    let mut max_cents = 0i64;
    let mut max_bps = 0i64;
    for &(_, equity) in curve {
        let current_peak = match peak {
            Some(p) if p >= equity => p,
            _ => {
                peak = Some(equity);
                equity
            }
        };
        let drawdown = current_peak.saturating_sub(equity);
        if drawdown > max_cents {
            max_cents = drawdown;
            max_bps = if current_peak > 0 {
                div_round(
                    i128::from(drawdown) * BPS_DENOMINATOR,
                    i128::from(current_peak),
                )
            } else {
                0
            };
        }
    }
    (max_cents, max_bps)
}

// --- Statistics ---

/// Statistics over the closed episodes in `episodes`. Open episodes are ignored.
pub fn stats(episodes: &[TradeEpisode]) -> PerformanceStats {
    stats_over(episodes.iter())
}

/// Statistics grouped by instrument, keyed by the instrument's display string.
pub fn stats_by_instrument(episodes: &[TradeEpisode]) -> BTreeMap<String, PerformanceStats> {
    group_stats(episodes, |episode| episode.instrument.to_string())
}

/// Statistics grouped by setup. Episodes without a setup are grouped under
/// [`UNTAGGED_SETUP`]. Apply [`JournalAnnotations::apply_setup_overrides`] first
/// to honour overrides.
pub fn stats_by_setup(episodes: &[TradeEpisode]) -> BTreeMap<String, PerformanceStats> {
    group_stats(episodes, |episode| {
        episode
            .setup
            .clone()
            .unwrap_or_else(|| UNTAGGED_SETUP.to_owned())
    })
}

/// Statistics grouped by the UTC hour of the opening fill. Always returns the
/// 24 keys `"00"` through `"23"`, even when a bucket is empty.
pub fn stats_by_session_hour_utc(episodes: &[TradeEpisode]) -> BTreeMap<String, PerformanceStats> {
    let mut buckets: BTreeMap<String, Vec<&TradeEpisode>> = (0..24)
        .map(|hour| (format!("{hour:02}"), Vec::new()))
        .collect();
    for episode in episodes.iter().filter(|e| e.is_closed()) {
        let hour = (episode.open_time.as_u64() / MS_PER_HOUR) % 24;
        if let Some(bucket) = buckets.get_mut(&format!("{hour:02}")) {
            bucket.push(episode);
        }
    }
    buckets
        .into_iter()
        .map(|(key, group)| (key, stats_over(group.into_iter())))
        .collect()
}

fn group_stats(
    episodes: &[TradeEpisode],
    key: impl Fn(&TradeEpisode) -> String,
) -> BTreeMap<String, PerformanceStats> {
    let mut groups: BTreeMap<String, Vec<&TradeEpisode>> = BTreeMap::new();
    for episode in episodes.iter().filter(|e| e.is_closed()) {
        groups.entry(key(episode)).or_default().push(episode);
    }
    groups
        .into_iter()
        .map(|(k, group)| (k, stats_over(group.into_iter())))
        .collect()
}

fn stats_over<'a>(episodes: impl Iterator<Item = &'a TradeEpisode>) -> PerformanceStats {
    let nets: Vec<i64> = episodes
        .filter(|e| e.is_closed())
        .map(|e| e.net_pnl_cents)
        .collect();

    let mut out = PerformanceStats {
        trade_count: nets.len() as u64,
        best: nets.iter().copied().max().unwrap_or(0),
        worst: nets.iter().copied().min().unwrap_or(0),
        ..PerformanceStats::default()
    };

    let mut streak = 0u64;
    for &net in &nets {
        out.net_pnl = out.net_pnl.saturating_add(net);
        if net > 0 {
            out.win_count += 1;
            out.gross_profit = out.gross_profit.saturating_add(net);
            streak = 0;
        } else if net < 0 {
            out.loss_count += 1;
            out.gross_loss = out.gross_loss.saturating_add(net);
            streak += 1;
            out.max_consecutive_losses = out.max_consecutive_losses.max(streak);
        } else {
            streak = 0;
        }
    }

    if out.trade_count > 0 {
        let trades = i128::from(out.trade_count);
        out.win_rate_bps = div_round(i128::from(out.win_count) * BPS_DENOMINATOR, trades);
        out.expectancy_cents = div_round(i128::from(out.net_pnl), trades);
    }
    if out.win_count > 0 {
        out.avg_win = div_round(i128::from(out.gross_profit), i128::from(out.win_count));
    }
    if out.loss_count > 0 {
        out.avg_loss = div_round(i128::from(out.gross_loss), i128::from(out.loss_count));
    }
    if out.gross_loss < 0 {
        out.profit_factor_milli = Some(div_round(
            i128::from(out.gross_profit) * 1_000,
            i128::from(out.gross_loss).abs(),
        ));
    }
    out
}

// --- Excursions ---

/// Computes maximum adverse and favourable excursion for one episode from a
/// caller-supplied price path.
///
/// Only path points with `open_time <= t` (and `t <= close_time` when closed)
/// are used; the order of the path does not matter. Unrealized P&L is measured
/// against `avg_entry_price` for `entry_qty`, before fees, using the same
/// cent conversion as the ledger. For an episode that was scaled out, the
/// excursion is therefore expressed against its full entry size.
///
/// `contract_size` must be positive and finite when given; `None` (or 1.0)
/// means linear pricing. Returns `None` when the path has no points inside the
/// episode window, when the contract size is invalid, or when the episode is
/// flat.
pub fn compute_excursions(
    episode: &TradeEpisode,
    price_path: &[(UnixMs, Price)],
    contract_size: Option<f64>,
) -> Option<Excursion> {
    let direction: i64 = match episode.side {
        PaperPositionSide::Long => 1,
        PaperPositionSide::Short => -1,
        PaperPositionSide::Flat => return None,
    };
    let scale = contract_scale(contract_size)?;
    let qty = episode.entry_qty.units;
    let entry_cents = notional_cents(episode.avg_entry_price.units, qty, scale);

    let mut result: Option<Excursion> = None;
    for &(ts, price) in price_path {
        if ts < episode.open_time || episode.close_time.is_some_and(|close| ts > close) {
            continue;
        }
        let pnl = direction * (notional_cents(price.units, qty, scale) - entry_cents);
        let current = result.get_or_insert(Excursion {
            mae_cents: 0,
            mfe_cents: 0,
        });
        current.mae_cents = current.mae_cents.min(pnl);
        current.mfe_cents = current.mfe_cents.max(pnl);
    }
    result
}

/// Excursion in cents of a recorded price range, on the same basis as
/// [`compute_excursions`]. Zero when the episode or contract size is unusable.
pub fn excursion_for(episode: &TradeEpisode, range: &EpisodeExcursion) -> Excursion {
    let path = [
        (episode.open_time, range.low),
        (episode.open_time, range.high),
    ];
    let contract_size = episode.instrument.contract_size.map(|cs| cs.as_f64());
    compute_excursions(episode, &path, contract_size).unwrap_or(Excursion {
        mae_cents: 0,
        mfe_cents: 0,
    })
}

/// Returns `Some(None)` for linear pricing, `Some(Some(scale))` for a contract
/// size other than 1, and `None` for an invalid contract size.
fn contract_scale(contract_size: Option<f64>) -> Option<Option<i128>> {
    match contract_size {
        None => Some(None),
        Some(cs) if !cs.is_finite() || cs <= 0.0 => None,
        Some(cs) if (cs - 1.0).abs() <= f64::EPSILON => Some(None),
        Some(cs) => {
            let scaled = (cs * CONTRACT_SCALE).round();
            if !scaled.is_finite() || scaled <= 0.0 {
                None
            } else {
                Some(Some(scaled as i128))
            }
        }
    }
}

fn notional_cents(price_units: i64, qty_units: i64, scale: Option<i128>) -> i64 {
    let raw = i128::from(price_units) * i128::from(qty_units);
    match scale {
        None => div_round(raw, CENT_DIVISOR_NO_CS),
        Some(cs) => div_round(raw * cs, CENT_DIVISOR_WITH_CS),
    }
}

/// Net P&L of a closed episode in basis points of its entry notional, using the
/// same cent conversion as [`compute_excursions`]. `None` while the episode is
/// open, when its entry notional is not positive, or when its contract size is
/// invalid.
pub fn net_bps(episode: &TradeEpisode) -> Option<f64> {
    if !episode.is_closed() {
        return None;
    }
    let contract_size = episode.instrument.contract_size.map(|cs| cs.as_f64());
    let scale = contract_scale(contract_size)?;
    let notional = notional_cents(
        episode.avg_entry_price.units,
        episode.entry_qty.units,
        scale,
    );
    if notional <= 0 {
        return None;
    }
    Some(episode.net_pnl_cents as f64 / notional as f64 * BPS_DENOMINATOR as f64)
}

// --- CSV export ---

/// Exports episodes as CSV with a header row and one row per episode.
///
/// Fields containing commas, quotes or line breaks are quoted, with embedded
/// quotes doubled. Open episodes leave `close_time_ms` and `avg_exit_price_units`
/// empty. Prices are exported in fixed-point units. Analytic flags are joined
/// with `;`. Rows end with `\n`.
pub fn export_episodes_csv(episodes: &[TradeEpisode]) -> String {
    let mut out = String::with_capacity(CSV_HEADER.len() + 1 + episodes.len() * 96);
    out.push_str(CSV_HEADER);
    out.push('\n');
    for episode in episodes {
        let fields = [
            episode.open_ledger_index.to_string(),
            csv_field(&episode.instrument.to_string()),
            side_label(episode.side).to_owned(),
            episode.open_time.as_u64().to_string(),
            episode
                .close_time
                .map(|t| t.as_u64().to_string())
                .unwrap_or_default(),
            episode.entry_qty.units.to_string(),
            episode.avg_entry_price.units.to_string(),
            episode
                .avg_exit_price
                .map(|p| p.units.to_string())
                .unwrap_or_default(),
            episode.gross_pnl_cents.to_string(),
            episode.fees_cents.to_string(),
            episode.net_pnl_cents.to_string(),
            episode.fill_count.to_string(),
            episode.setup.as_deref().map(csv_field).unwrap_or_default(),
            csv_field(&episode.ambiguity_flags.join(";")),
            episode.funding_cents.to_string(),
            episode
                .strategy
                .as_deref()
                .map(csv_field)
                .unwrap_or_default(),
        ];
        out.push_str(&fields.join(","));
        out.push('\n');
    }
    out
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn side_label(side: PaperPositionSide) -> &'static str {
    match side {
        PaperPositionSide::Flat => "FLAT",
        PaperPositionSide::Long => "LONG",
        PaperPositionSide::Short => "SHORT",
    }
}

// --- Integer arithmetic helpers ---

/// Integer division rounding half away from zero, saturating into `i64`.
fn div_round(num: i128, den: i128) -> i64 {
    let den_abs = den.unsigned_abs();
    if den_abs == 0 {
        return 0;
    }
    let magnitude = (num.unsigned_abs() + den_abs / 2) / den_abs;
    let magnitude = i128::try_from(magnitude).unwrap_or(i128::MAX);
    let signed = if (num < 0) != (den < 0) {
        -magnitude
    } else {
        magnitude
    };
    i64::try_from(signed).unwrap_or(if signed < 0 { i64::MIN } else { i64::MAX })
}

fn average_units(weighted_value: i128, qty_units: i64) -> i64 {
    if qty_units <= 0 {
        return 0;
    }
    div_round(weighted_value, i128::from(qty_units))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::{
        PaperConfig, PaperEngine, PaperMarketQuote, PaperOrderRequest, PaperOrderSide,
    };
    use exchange::{Ticker, TickerInfo, adapter::Exchange};

    fn instrument() -> InstrumentId {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
        .instrument_id()
    }

    fn engine() -> PaperEngine {
        let cfg = PaperConfig::new(10_000_000, 10).expect("config");
        PaperEngine::new(cfg, UnixMs::from_millis(500)).expect("engine")
    }

    fn quote(engine: &mut PaperEngine, t: u64, price: f64) {
        engine
            .on_market_quote(PaperMarketQuote::last_only(
                instrument(),
                UnixMs::from_millis(t),
                Price::from_f64(price),
            ))
            .expect("quote");
    }

    fn market(engine: &mut PaperEngine, t: u64, side: PaperOrderSide, qty: f64, tag: Option<&str>) {
        let mut req = PaperOrderRequest::market(instrument(), side, Qty::from_f64(qty));
        if let Some(tag) = tag {
            req = req.with_client_tag(tag);
        }
        engine
            .submit_order(req, UnixMs::from_millis(t))
            .expect("submit");
    }

    fn round_trip(engine: &mut PaperEngine, t: u64, entry: f64, exit: f64, tag: Option<&str>) {
        quote(engine, t, entry);
        market(engine, t, PaperOrderSide::Buy, 1.0, tag);
        quote(engine, t + 1_000, exit);
        market(engine, t + 1_000, PaperOrderSide::Sell, 1.0, None);
    }

    #[test]
    fn episode_json_without_a_strategy_still_loads() {
        let episode = manual_episode(PaperPositionSide::Long, 100.0, 1.0);
        let json = serde_json::to_string(&episode).expect("json");
        assert!(!json.contains("strategy"));
        let loaded: TradeEpisode = serde_json::from_str(&json).expect("load");
        assert_eq!(loaded.strategy, None);

        let mut named = episode;
        named.strategy = Some("EmaTrendFollowing".to_owned());
        let json = serde_json::to_string(&named).expect("json");
        let loaded: TradeEpisode = serde_json::from_str(&json).expect("load");
        assert_eq!(loaded.strategy.as_deref(), Some("EmaTrendFollowing"));
    }

    fn manual_episode(side: PaperPositionSide, entry: f64, qty: f64) -> TradeEpisode {
        TradeEpisode {
            instrument: instrument(),
            side,
            open_ledger_index: 7,
            open_time: UnixMs::from_millis(1_000),
            close_time: None,
            entry_qty: Qty::from_f64(qty),
            avg_entry_price: Price::from_f64(entry),
            avg_exit_price: None,
            gross_pnl_cents: 0,
            fees_cents: 0,
            funding_cents: 0,
            net_pnl_cents: 0,
            fill_count: 1,
            setup: None,
            ambiguity_flags: Vec::new(),
            strategy: None,
        }
    }

    fn closed_with_net(mut episode: TradeEpisode, net_pnl_cents: i64) -> TradeEpisode {
        episode.close_time = Some(UnixMs::from_millis(2_000));
        episode.net_pnl_cents = net_pnl_cents;
        episode
    }

    fn instrument_with_contract_size(contract_size: Option<f32>) -> InstrumentId {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            contract_size,
        )
        .instrument_id()
    }

    #[test]
    fn net_bps_is_net_pnl_over_entry_notional() {
        // Entry notional 100.0 * 2.0 = 200.00 = 20_000 cents; 150 cents is 75 bps.
        let episode = closed_with_net(manual_episode(PaperPositionSide::Long, 100.0, 2.0), 150);
        let bps = net_bps(&episode).expect("bps");
        assert!((bps - 75.0).abs() < 1e-9);

        let losing = closed_with_net(manual_episode(PaperPositionSide::Short, 100.0, 2.0), -50);
        assert!((net_bps(&losing).expect("bps") + 25.0).abs() < 1e-9);
    }

    #[test]
    fn net_bps_uses_contract_size_in_notional() {
        // Contract size 10 multiplies notional to 200_000 cents; 150 cents is 7.5 bps.
        let mut episode = manual_episode(PaperPositionSide::Long, 100.0, 2.0);
        episode.instrument = instrument_with_contract_size(Some(10.0));
        let bps = net_bps(&closed_with_net(episode, 150)).expect("bps");
        assert!((bps - 7.5).abs() < 1e-9);
    }

    #[test]
    fn net_bps_is_none_for_open_or_zero_notional() {
        let open = manual_episode(PaperPositionSide::Long, 100.0, 2.0);
        assert_eq!(net_bps(&open), None);

        let no_qty = closed_with_net(manual_episode(PaperPositionSide::Long, 100.0, 0.0), 150);
        assert_eq!(net_bps(&no_qty), None);
    }

    #[test]
    fn long_round_trip_reconciles_to_account_net_realized_pnl() {
        let mut engine = engine();
        round_trip(&mut engine, 1_000, 100.0, 110.0, Some("breakout"));

        let episodes = build_episodes(engine.ledger());
        let summary = engine.summary().expect("summary");
        assert_eq!(episodes.len(), 1);
        let ep = &episodes[0];
        assert_eq!(ep.side, PaperPositionSide::Long);
        assert_eq!(ep.fill_count, 2);
        assert_eq!(ep.close_time, Some(UnixMs::from_millis(2_000)));
        assert_eq!(ep.gross_pnl_cents, 1_000);
        assert_eq!(ep.gross_pnl_cents, summary.gross_realized_pnl_cents);
        assert_eq!(ep.fees_cents, summary.total_fees_cents);
        assert_eq!(ep.net_pnl_cents, summary.net_realized_pnl_cents);
        assert_eq!(ep.setup.as_deref(), Some("breakout"));
        assert_eq!(ep.avg_entry_price, Price::from_f64(100.0));
        assert_eq!(ep.avg_exit_price, Some(Price::from_f64(110.0)));
    }

    #[test]
    fn flip_splits_fill_into_two_episodes() {
        let mut engine = engine();
        quote(&mut engine, 1_000, 100.0);
        market(
            &mut engine,
            1_000,
            PaperOrderSide::Buy,
            1.0,
            Some("long-entry"),
        );
        quote(&mut engine, 2_000, 110.0);
        market(&mut engine, 2_000, PaperOrderSide::Sell, 2.0, Some("flip"));

        let episodes = build_episodes(engine.ledger());
        let summary = engine.summary().expect("summary");
        assert_eq!(episodes.len(), 2);

        let closed = &episodes[0];
        assert_eq!(closed.side, PaperPositionSide::Long);
        assert_eq!(closed.close_time, Some(UnixMs::from_millis(2_000)));
        assert_eq!(closed.entry_qty, Qty::from_f64(1.0));
        assert_eq!(closed.gross_pnl_cents, 1_000);
        assert!(closed.ambiguity_flags.contains(&FLAG_FLIP_CLOSE.to_owned()));

        let open = &episodes[1];
        assert_eq!(open.side, PaperPositionSide::Short);
        assert_eq!(open.close_time, None);
        assert_eq!(open.entry_qty, Qty::from_f64(1.0));
        assert_eq!(open.avg_entry_price, Price::from_f64(110.0));
        assert_eq!(open.gross_pnl_cents, 0);
        assert_eq!(open.setup.as_deref(), Some("flip"));
        assert!(open.ambiguity_flags.contains(&FLAG_FLIP_OPEN.to_owned()));

        // Fee on the 2.0 @ 110 fill is 22 cents, split 11 / 11.
        assert_eq!(
            closed.fees_cents + open.fees_cents,
            summary.total_fees_cents
        );
        let total_net: i64 = episodes.iter().map(|e| e.net_pnl_cents).sum();
        assert_eq!(total_net, summary.net_realized_pnl_cents);
    }

    #[test]
    fn stats_by_setup_uses_client_tags() {
        let mut engine = engine();
        round_trip(&mut engine, 1_000, 100.0, 110.0, Some("breakout"));
        round_trip(&mut engine, 5_000, 100.0, 95.0, Some("reversal"));

        let episodes = build_episodes(engine.ledger());
        let by_setup = stats_by_setup(&episodes);
        assert_eq!(by_setup.len(), 2);
        assert_eq!(by_setup["breakout"].trade_count, 1);
        assert_eq!(by_setup["breakout"].win_count, 1);
        assert_eq!(by_setup["reversal"].loss_count, 1);

        let overall = stats(&episodes);
        assert_eq!(overall.trade_count, 2);
        assert_eq!(overall.win_rate_bps, 5_000);
        assert_eq!(overall.max_consecutive_losses, 1);
        assert_eq!(
            overall.net_pnl,
            engine.summary().expect("summary").net_realized_pnl_cents
        );
        assert_eq!(overall.best, by_setup["breakout"].best);
        assert_eq!(overall.worst, by_setup["reversal"].worst);

        let by_hour = stats_by_session_hour_utc(&episodes);
        assert_eq!(by_hour.len(), 24);
        assert_eq!(by_hour["00"].trade_count, 2);
        assert_eq!(by_hour["13"].trade_count, 0);

        let by_instrument = stats_by_instrument(&episodes);
        assert_eq!(by_instrument[&instrument().to_string()].trade_count, 2);
    }

    #[test]
    fn annotation_override_changes_setup_bucket() {
        let mut engine = engine();
        round_trip(&mut engine, 1_000, 100.0, 110.0, Some("breakout"));
        let mut episodes = build_episodes(engine.ledger());

        let mut notes = JournalAnnotations::default();
        notes.set_setup_override(episodes[0].open_ledger_index, Some("retest".to_owned()));
        notes.set_entry_reason(episodes[0].open_ledger_index, "retest of level");
        notes.add_mistake_tag(episodes[0].open_ledger_index, "early exit");
        notes.add_mistake_tag(episodes[0].open_ledger_index, "early exit");
        notes.apply_setup_overrides(&mut episodes);

        let by_setup = stats_by_setup(&episodes);
        assert!(by_setup.contains_key("retest"));
        assert!(!by_setup.contains_key("breakout"));
        assert_eq!(
            notes
                .get(episodes[0].open_ledger_index)
                .map(|n| n.mistake_tags.len()),
            Some(1)
        );
    }

    #[test]
    fn csv_has_header_and_one_row_per_episode() {
        let mut engine = engine();
        round_trip(&mut engine, 1_000, 100.0, 110.0, Some("breakout"));
        round_trip(&mut engine, 5_000, 100.0, 95.0, None);
        let episodes = build_episodes(engine.ledger());

        let csv = export_episodes_csv(&episodes);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), episodes.len() + 1);
        assert_eq!(lines[0], CSV_HEADER);
        assert!(lines[1].contains(",breakout,"));
        assert!(csv.ends_with('\n'));
    }

    #[test]
    fn csv_quotes_special_characters() {
        let mut ep = manual_episode(PaperPositionSide::Long, 100.0, 1.0);
        ep.setup = Some("a,\"b\"".to_owned());
        ep.ambiguity_flags = vec![FLAG_AMBIGUOUS_BAR.to_owned()];
        let csv = export_episodes_csv(&[ep]);
        let row = csv.lines().nth(1).expect("row");
        assert!(row.ends_with(",\"a,\"\"b\"\"\",ambiguous_bar,0,"));
        assert_eq!(csv.lines().count(), 2);
    }

    #[test]
    fn equity_curve_tracks_fills_and_drawdown_is_exact() {
        let mut engine = engine();
        round_trip(&mut engine, 1_000, 100.0, 110.0, None);
        round_trip(&mut engine, 5_000, 100.0, 95.0, None);

        let curve = equity_curve(engine.ledger(), 10_000_000);
        assert_eq!(curve.len(), 5);
        assert_eq!(curve[0].1, 10_000_000);
        let summary = engine.summary().expect("summary");
        assert_eq!(
            curve.last().map(|p| p.1),
            Some(10_000_000 + summary.net_realized_pnl_cents)
        );

        let known = [
            (UnixMs::from_millis(1), 100),
            (UnixMs::from_millis(2), 150),
            (UnixMs::from_millis(3), 120),
            (UnixMs::from_millis(4), 90),
            (UnixMs::from_millis(5), 200),
        ];
        assert_eq!(max_drawdown_cents(&known), 60);
        assert_eq!(max_drawdown_bps(&known), 4_000);
        assert_eq!(max_drawdown_cents(&[]), 0);
        assert_eq!(max_drawdown_bps(&known[..1]), 0);
    }

    #[test]
    fn open_episode_is_excluded_from_closed_stats() {
        let mut engine = engine();
        quote(&mut engine, 1_000, 100.0);
        market(&mut engine, 1_000, PaperOrderSide::Buy, 1.0, None);
        let episodes = build_episodes(engine.ledger());
        assert_eq!(episodes.len(), 1);
        assert!(episodes[0].close_time.is_none());
        assert_eq!(stats(&episodes).trade_count, 0);
    }

    #[test]
    fn excursions_for_long_episode() {
        let ep = manual_episode(PaperPositionSide::Long, 100.0, 1.0);
        let path = [
            (UnixMs::from_millis(500), Price::from_f64(50.0)),
            (UnixMs::from_millis(1_000), Price::from_f64(98.0)),
            (UnixMs::from_millis(1_500), Price::from_f64(105.0)),
            (UnixMs::from_millis(2_000), Price::from_f64(101.0)),
        ];
        let exc = compute_excursions(&ep, &path, None).expect("excursion");
        assert_eq!(exc.mae_cents, -200);
        assert_eq!(exc.mfe_cents, 500);
        assert_eq!(compute_excursions(&ep, &[], None), None);
    }

    #[test]
    fn excursions_for_short_episode() {
        let ep = manual_episode(PaperPositionSide::Short, 100.0, 1.0);
        let path = [
            (UnixMs::from_millis(1_000), Price::from_f64(105.0)),
            (UnixMs::from_millis(1_500), Price::from_f64(90.0)),
        ];
        let exc = compute_excursions(&ep, &path, None).expect("excursion");
        assert_eq!(exc.mae_cents, -500);
        assert_eq!(exc.mfe_cents, 1_000);
        assert_eq!(compute_excursions(&ep, &path, Some(0.0)), None);
    }
}
