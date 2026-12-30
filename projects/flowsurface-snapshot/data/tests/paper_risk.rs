//! Integration tests for paper-engine risk limits, risk locks, and bracket
//! orders, driven through the public API only.
//!
//! Money is i64 cents. Prices and quantities use the crate's fixed-point
//! units; `units(x)` gives the raw units of a quantity for comparisons.

use std::time::Instant;

use exchange::adapter::Exchange;
use exchange::unit::{Price, Qty};
use exchange::{InstrumentId, Kline, Ticker, TickerInfo, UnixMs, Volume};
use flowsurface_data::paper::{
    PaperAccountSummary, PaperConfig, PaperEngine, PaperFillDelivery, PaperFillDeliveryOutcome,
    PaperLedgerEventKind, PaperLiquidityRole, PaperMarketQuote, PaperOrderReplace,
    PaperOrderRequest, PaperOrderSide, PaperOrderType, PaperPersistedJournal, PaperPositionEffect,
    PaperTicket, PaperTicketStatus, PaperWorkingOrder,
};
use flowsurface_data::risk::{
    ExitCosts, RiskLimits, RiskLockReason, loss_at_stop_cents, risk_based_qty,
};

const DAY_MS: u64 = 86_400_000;
/// Day 10 of the epoch, 01:00 UTC.
const T0: u64 = 10 * DAY_MS + 3_600_000;
/// The next UTC midnight after `T0`.
const NEXT_MIDNIGHT: u64 = 11 * DAY_MS;
/// $100,000.00
const INITIAL_CASH: i64 = 10_000_000;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn ms(t: u64) -> UnixMs {
    UnixMs::from_millis(t)
}

fn btc() -> InstrumentId {
    TickerInfo::new(
        Ticker::new("BTCUSDT", Exchange::BinanceLinear),
        0.1,
        0.001,
        None,
    )
    .instrument_id()
}

fn eth() -> InstrumentId {
    TickerInfo::new(
        Ticker::new("ETHUSDT", Exchange::BinanceLinear),
        0.01,
        0.001,
        None,
    )
    .instrument_id()
}

fn px(v: f64) -> Price {
    Price::from_f64(v)
}

fn qty(v: f64) -> Qty {
    Qty::from_f64(v)
}

fn units(v: f64) -> i64 {
    Qty::from_f64(v).units
}

fn engine_with(limits: RiskLimits) -> PaperEngine {
    let cfg = PaperConfig::new(INITIAL_CASH, 0)
        .expect("paper config")
        .with_risk_limits(limits)
        .expect("risk limits");
    PaperEngine::new(cfg, ms(T0)).expect("paper engine")
}

fn engine() -> PaperEngine {
    engine_with(RiskLimits::default())
}

/// A quote with bid and ask both at `price` and no displayed size.
fn quote(inst: InstrumentId, t: u64, price: f64) -> PaperMarketQuote {
    PaperMarketQuote::mid_or_mark(inst, ms(t), px(price), px(price))
}

/// A quote with bid and ask both at `price` and the given displayed sizes.
fn quote_sized(
    inst: InstrumentId,
    t: u64,
    price: f64,
    bid_qty: Option<f64>,
    ask_qty: Option<f64>,
) -> PaperMarketQuote {
    quote(inst, t, price).with_available_liquidity(bid_qty.map(qty), ask_qty.map(qty))
}

fn market(inst: InstrumentId, side: PaperOrderSide, q: f64) -> PaperOrderRequest {
    PaperOrderRequest::market(inst, side, qty(q))
}

fn limit(inst: InstrumentId, side: PaperOrderSide, q: f64, price: f64) -> PaperOrderRequest {
    PaperOrderRequest::limit(inst, side, qty(q), px(price))
}

fn ticket(e: &PaperEngine, id: u64) -> PaperTicket {
    e.ticket(id).expect("ticket query").expect("ticket exists")
}

fn rejection_reason(e: &PaperEngine, id: u64) -> String {
    ticket(e, id).rejection_reason.unwrap_or_default()
}

fn signed_units(e: &PaperEngine, inst: InstrumentId) -> i64 {
    e.positions()
        .expect("positions")
        .iter()
        .find(|p| p.instrument == inst)
        .map_or(0, |p| p.signed_qty_units)
}

fn working(e: &PaperEngine) -> Vec<PaperWorkingOrder> {
    e.working_orders().expect("working orders")
}

fn is_bracket_child(o: &PaperWorkingOrder) -> bool {
    o.reduce_only
        && o.oco_group
            .as_deref()
            .is_some_and(|g| g.starts_with("bracket-"))
}

fn bracket_children(e: &PaperEngine) -> Vec<PaperWorkingOrder> {
    working(e).into_iter().filter(is_bracket_child).collect()
}

fn stop_children(e: &PaperEngine) -> Vec<PaperWorkingOrder> {
    bracket_children(e)
        .into_iter()
        .filter(|o| matches!(o.order_type, PaperOrderType::StopMarket { .. }))
        .collect()
}

fn target_children(e: &PaperEngine) -> Vec<PaperWorkingOrder> {
    bracket_children(e)
        .into_iter()
        .filter(|o| matches!(o.order_type, PaperOrderType::Limit { .. }))
        .collect()
}

fn count_events(e: &PaperEngine, pred: impl Fn(&PaperLedgerEventKind) -> bool) -> usize {
    e.ledger()
        .entries
        .iter()
        .filter(|entry| pred(&entry.kind))
        .count()
}

fn fill_count(e: &PaperEngine) -> usize {
    count_events(e, |k| matches!(k, PaperLedgerEventKind::OrderFilled { .. }))
}

fn cancel_count(e: &PaperEngine, reason: &str) -> usize {
    count_events(
        e,
        |k| matches!(k, PaperLedgerEventKind::OrderCancelled { reason: r, .. } if r == reason),
    )
}

fn lock_reasons(e: &PaperEngine) -> Vec<RiskLockReason> {
    e.risk_status().locks.iter().map(|l| l.reason).collect()
}

fn daily_loss_limit(cents: i64) -> RiskLimits {
    RiskLimits {
        max_daily_loss_cents: Some(cents),
        ..RiskLimits::default()
    }
}

// ---------------------------------------------------------------------------
// Rule 1: daily loss lock
// ---------------------------------------------------------------------------

#[test]
fn rule01_daily_loss_lock_blocks_entries_allows_reducing_and_survives_reload() {
    let btc = btc();
    // Limit of $1,000 loss on a $100,000 account.
    let mut e = engine_with(daily_loss_limit(100_000));
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let entry = e
        .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("entry");
    assert_eq!(ticket(&e, entry).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), units(1.0));
    assert!(e.risk_status().locks.is_empty(), "no lock before a loss");

    // One BTC marked $1,000 lower: equity 99,000.00 against 100,000.00 at day start.
    e.on_market_quote(quote(btc, T0 + 2_000, 49_000.0))
        .expect("loss quote");
    let status = e.risk_status();
    assert_eq!(status.equity_cents, 9_900_000);
    assert_eq!(status.locks.len(), 1);
    assert_eq!(status.locks[0].reason, RiskLockReason::DailyLoss);
    assert_eq!(status.locks[0].until, Some(ms(NEXT_MIDNIGHT)));
    assert_eq!(status.daily_loss_left_cents, Some(0));

    // A new entry is rejected in the ledger, not with Err.
    let blocked = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 3_000),
        )
        .expect("rejection is a ledger event");
    assert_eq!(ticket(&e, blocked).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, blocked).contains("risk locked"));
    assert!(working(&e).is_empty());

    // A reducing sell passes.
    let reduce = e
        .submit_order(market(btc, PaperOrderSide::Sell, 0.5), ms(T0 + 4_000))
        .expect("reduce");
    assert_eq!(ticket(&e, reduce).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), units(0.5));

    // Selling 1.0 against a long 0.5 would flip: rejected.
    let flip = e
        .submit_order(market(btc, PaperOrderSide::Sell, 1.0), ms(T0 + 5_000))
        .expect("flip is a ledger event");
    assert_eq!(ticket(&e, flip).status, PaperTicketStatus::Rejected);
    assert_eq!(signed_units(&e, btc), units(0.5));

    // The lock survives save and reload.
    let json = e.to_journal_json().expect("journal");
    let mut reloaded = PaperEngine::from_journal_json(&json).expect("reload");
    assert_eq!(reloaded.risk_status().locks, e.risk_status().locks);
    let after_reload = reloaded
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 6_000),
        )
        .expect("entry after reload");
    assert_eq!(
        ticket(&reloaded, after_reload).status,
        PaperTicketStatus::Rejected
    );

    // Removing the limit does not clear the lock.
    reloaded
        .set_risk_limits(RiskLimits::default())
        .expect("remove limit");
    assert_eq!(lock_reasons(&reloaded), vec![RiskLockReason::DailyLoss]);

    // Still locked one millisecond before the next UTC midnight.
    let late = reloaded
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(NEXT_MIDNIGHT - 1),
        )
        .expect("late entry");
    assert_eq!(ticket(&reloaded, late).status, PaperTicketStatus::Rejected);

    // Allowed exactly at midnight, with the day starting from the last equity.
    let next_day = reloaded
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(NEXT_MIDNIGHT),
        )
        .expect("entry at midnight");
    assert_eq!(
        ticket(&reloaded, next_day).status,
        PaperTicketStatus::Working
    );
    let status = reloaded.risk_status();
    assert!(status.locks.is_empty());
    assert_eq!(status.day_start_equity_cents, 9_900_000);
}

// ---------------------------------------------------------------------------
// Rule 2: resting entry that triggers while locked
// ---------------------------------------------------------------------------

#[test]
fn rule02_resting_entry_triggering_while_locked_is_rejected_at_fill() {
    let btc = btc();
    let mut e = engine_with(daily_loss_limit(100_000));
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("entry");

    // Placed while still unlocked; far enough below to rest.
    let resting = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.2, 48_000.0),
            ms(T0 + 2_000),
        )
        .expect("resting entry");
    assert_eq!(ticket(&e, resting).status, PaperTicketStatus::Working);

    // Mark falls to 49,000: lock set, resting order not yet triggered.
    e.on_market_quote(quote(btc, T0 + 3_000, 49_000.0))
        .expect("loss quote");
    assert_eq!(lock_reasons(&e), vec![RiskLockReason::DailyLoss]);
    assert_eq!(ticket(&e, resting).status, PaperTicketStatus::Working);

    // Ask trades through 48,000: the resting buy must be rejected, not filled.
    let events = e
        .on_market_quote(quote(btc, T0 + 4_000, 47_900.0))
        .expect("trigger quote");
    let resting_ticket = ticket(&e, resting);
    assert_eq!(resting_ticket.status, PaperTicketStatus::Rejected);
    assert_eq!(resting_ticket.filled_qty, Qty::ZERO);
    assert!(rejection_reason(&e, resting).contains("risk locked"));
    assert!(events.iter().any(|entry| matches!(
        &entry.kind,
        PaperLedgerEventKind::OrderRejected { order_id, .. } if *order_id == resting
    )));
    assert_eq!(signed_units(&e, btc), units(1.0), "position unchanged");
    assert!(working(&e).is_empty());
}

// ---------------------------------------------------------------------------
// Rule 3: kill switch, flatten, clear rules, drawdown
// ---------------------------------------------------------------------------

#[test]
fn rule03_kill_switch_cancels_all_working_orders_and_blocks_entries() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("entry");
    let protective = e
        .submit_order(
            limit(btc, PaperOrderSide::Sell, 1.0, 55_000.0),
            ms(T0 + 2_000),
        )
        .expect("protective sell");
    let add = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.5, 45_000.0),
            ms(T0 + 3_000),
        )
        .expect("resting add");
    assert_eq!(working(&e).len(), 2);

    let cancelled = e.engage_kill_switch(ms(T0 + 4_000));
    assert_eq!(cancelled, 2, "both working orders cancelled");
    assert!(working(&e).is_empty());
    assert!(e.live_working_orders().is_empty());
    assert_eq!(ticket(&e, protective).status, PaperTicketStatus::Cancelled);
    assert_eq!(ticket(&e, add).status, PaperTicketStatus::Cancelled);
    assert_eq!(lock_reasons(&e), vec![RiskLockReason::Manual]);

    let blocked = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 45_000.0),
            ms(T0 + 5_000),
        )
        .expect("blocked entry");
    assert_eq!(ticket(&e, blocked).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, blocked).contains("Manual"));

    // Reducing still passes while the kill switch is on.
    let reduce = e
        .submit_order(market(btc, PaperOrderSide::Sell, 0.4), ms(T0 + 6_000))
        .expect("reduce");
    assert_eq!(ticket(&e, reduce).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), units(0.6));
}

#[test]
fn rule03_flatten_all_works_while_locked_and_leaves_every_position_flat() {
    let btc = btc();
    let eth = eth();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0))
        .expect("btc quote");
    e.on_market_quote(quote(eth, T0, 3_000.0))
        .expect("eth quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("btc entry");
    e.submit_order(market(eth, PaperOrderSide::Sell, 2.0), ms(T0 + 2_000))
        .expect("eth short");
    e.submit_order(
        limit(btc, PaperOrderSide::Sell, 1.0, 60_000.0),
        ms(T0 + 3_000),
    )
    .expect("resting exit");
    e.engage_kill_switch(ms(T0 + 4_000));
    assert_eq!(lock_reasons(&e), vec![RiskLockReason::Manual]);

    let closed = e.flatten_all(ms(T0 + 5_000)).expect("flatten while locked");
    assert_eq!(closed, 2, "one closing order per open position");
    assert_eq!(signed_units(&e, btc), 0);
    assert_eq!(signed_units(&e, eth), 0);
    assert!(
        e.positions()
            .expect("positions")
            .iter()
            .all(|p| p.signed_qty_units == 0)
    );
    assert!(working(&e).is_empty());
    assert_eq!(e.live_summary().open_position_count, 0);
}

#[test]
fn rule03_clear_manual_allows_entries_again() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    assert_eq!(e.engage_kill_switch(ms(T0 + 1_000)), 0);
    let blocked = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 2_000),
        )
        .expect("blocked");
    assert_eq!(ticket(&e, blocked).status, PaperTicketStatus::Rejected);

    e.clear_lock(RiskLockReason::Manual, ms(T0 + 3_000))
        .expect("clear manual");
    assert!(e.risk_status().locks.is_empty());
    let allowed = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 4_000),
        )
        .expect("entry");
    assert_eq!(ticket(&e, allowed).status, PaperTicketStatus::Working);
}

#[test]
fn rule03_daily_loss_cannot_be_cleared_and_kill_does_not_shorten_it() {
    let btc = btc();
    let mut e = engine_with(daily_loss_limit(100_000));
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("entry");
    e.on_market_quote(quote(btc, T0 + 2_000, 49_000.0))
        .expect("loss quote");

    assert!(
        e.clear_lock(RiskLockReason::DailyLoss, ms(T0 + 3_000))
            .is_err(),
        "daily loss lock cannot be cleared before midnight"
    );
    assert_eq!(lock_reasons(&e), vec![RiskLockReason::DailyLoss]);

    // Kill switch on top, then cleared: the daily lock must still apply.
    e.engage_kill_switch(ms(T0 + 4_000));
    assert!(
        e.clear_lock(RiskLockReason::DailyLoss, ms(T0 + 4_500))
            .is_err(),
        "still refused while a manual lock is also set"
    );
    e.clear_lock(RiskLockReason::Manual, ms(T0 + 5_000))
        .expect("clear manual");
    let status = e.risk_status();
    assert_eq!(
        status.locks.iter().map(|l| l.reason).collect::<Vec<_>>(),
        vec![RiskLockReason::DailyLoss]
    );
    assert_eq!(status.locks[0].until, Some(ms(NEXT_MIDNIGHT)));
    let blocked = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 6_000),
        )
        .expect("entry");
    assert_eq!(ticket(&e, blocked).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, blocked).contains("DailyLoss"));
}

#[test]
fn rule03_drawdown_lock_persists_until_cleared_and_clear_rebases_peak() {
    let btc = btc();
    let limits = RiskLimits {
        max_drawdown_bps: Some(500),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("entry");

    // 300 bps from peak: below the limit.
    e.on_market_quote(quote(btc, T0 + 2_000, 47_000.0))
        .expect("quote");
    assert!(e.risk_status().locks.is_empty());

    // 500 bps from peak: locked.
    e.on_market_quote(quote(btc, T0 + 3_000, 45_000.0))
        .expect("quote");
    let status = e.risk_status();
    assert_eq!(status.drawdown_bps, 500);
    assert_eq!(lock_reasons(&e), vec![RiskLockReason::Drawdown]);
    let blocked = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 4_000),
        )
        .expect("blocked");
    assert_eq!(ticket(&e, blocked).status, PaperTicketStatus::Rejected);

    // Recovery of the mark does not clear a drawdown lock.
    e.on_market_quote(quote(btc, T0 + 5_000, 50_000.0))
        .expect("quote");
    assert_eq!(lock_reasons(&e), vec![RiskLockReason::Drawdown]);

    // Mark back down to 45,000 and cleared: peak rebases to current equity.
    e.on_market_quote(quote(btc, T0 + 6_000, 45_000.0))
        .expect("quote");
    e.clear_lock(RiskLockReason::Drawdown, ms(T0 + 7_000))
        .expect("clear drawdown");
    let status = e.risk_status();
    assert!(status.locks.is_empty());
    assert_eq!(status.peak_equity_cents, status.equity_cents);
    assert_eq!(status.drawdown_bps, 0);
    let allowed = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 8_000),
        )
        .expect("entry");
    assert_eq!(ticket(&e, allowed).status, PaperTicketStatus::Working);
}

// ---------------------------------------------------------------------------
// Rule 4: position, exposure limits; closing never blocked
// ---------------------------------------------------------------------------

#[test]
fn rule04_max_open_positions_rejects_new_symbol_over_limit_and_accepts_under() {
    let btc = btc();
    let eth = eth();
    let limits = RiskLimits {
        max_open_positions: Some(1),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0))
        .expect("btc quote");
    e.on_market_quote(quote(eth, T0, 3_000.0))
        .expect("eth quote");
    let first = e
        .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("first");
    assert_eq!(ticket(&e, first).status, PaperTicketStatus::Filled);

    // Second symbol would be the second open position: over the limit.
    let over = e
        .submit_order(market(eth, PaperOrderSide::Buy, 1.0), ms(T0 + 2_000))
        .expect("over");
    assert_eq!(ticket(&e, over).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, over).contains("max_open_positions"));

    // Adding to the instrument already held is not a new position.
    let add = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.5), ms(T0 + 3_000))
        .expect("add");
    assert_eq!(ticket(&e, add).status, PaperTicketStatus::Filled);

    // Raising the limit to two accepts the second symbol.
    e.set_risk_limits(RiskLimits {
        max_open_positions: Some(2),
        ..RiskLimits::default()
    })
    .expect("raise limit");
    let under = e
        .submit_order(market(eth, PaperOrderSide::Buy, 1.0), ms(T0 + 4_000))
        .expect("under");
    assert_eq!(ticket(&e, under).status, PaperTicketStatus::Filled);
    assert_eq!(e.live_summary().open_position_count, 2);
}

#[test]
fn rule04_max_gross_exposure_rejects_over_and_accepts_under() {
    let btc = btc();
    let limits = RiskLimits {
        max_gross_exposure_cents: Some(6_000_000), // $60,000.00
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("open 5,000,000 cents");

    // 5,000,000 + 1,500,000 = 6,500,000 > 6,000,000.
    let over = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.3), ms(T0 + 2_000))
        .expect("over");
    assert_eq!(ticket(&e, over).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, over).contains("max_gross_exposure_cents"));
    assert_eq!(signed_units(&e, btc), units(1.0));

    // 5,000,000 + 1,000,000 = 6,000,000, not above the limit.
    let under = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.2), ms(T0 + 3_000))
        .expect("under");
    assert_eq!(ticket(&e, under).status, PaperTicketStatus::Filled);
    assert_eq!(e.live_summary().gross_realized_pnl_cents, 0);
    assert_eq!(signed_units(&e, btc), units(1.2));
}

#[test]
fn rule04_max_symbol_exposure_is_per_instrument() {
    let btc = btc();
    let eth = eth();
    let limits = RiskLimits {
        max_symbol_exposure_cents: Some(6_000_000),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0))
        .expect("btc quote");
    e.on_market_quote(quote(eth, T0, 3_000.0))
        .expect("eth quote");
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("btc open");

    let over = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.3), ms(T0 + 2_000))
        .expect("btc over");
    assert_eq!(ticket(&e, over).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, over).contains("max_symbol_exposure_cents"));

    // Another symbol has its own budget.
    let other = e
        .submit_order(market(eth, PaperOrderSide::Buy, 1.0), ms(T0 + 3_000))
        .expect("eth");
    assert_eq!(ticket(&e, other).status, PaperTicketStatus::Filled);

    let under = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.2), ms(T0 + 4_000))
        .expect("btc under");
    assert_eq!(ticket(&e, under).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), units(1.2));
}

#[test]
fn rule04_closing_is_never_blocked_by_exposure_limits() {
    let btc = btc();
    let limits = RiskLimits {
        max_open_positions: Some(1),
        max_gross_exposure_cents: Some(5_000_000),
        max_symbol_exposure_cents: Some(5_000_000),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let open = e
        .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1_000))
        .expect("open at the limit");
    assert_eq!(ticket(&e, open).status, PaperTicketStatus::Filled);
    let add = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.1), ms(T0 + 2_000))
        .expect("add");
    assert_eq!(ticket(&e, add).status, PaperTicketStatus::Rejected);

    // Partial close, a reduce_only close, and a full close all pass.
    let partial = e
        .submit_order(market(btc, PaperOrderSide::Sell, 0.5), ms(T0 + 3_000))
        .expect("partial");
    assert_eq!(ticket(&e, partial).status, PaperTicketStatus::Filled);
    let ro = e
        .submit_order(
            market(btc, PaperOrderSide::Sell, 0.25).with_reduce_only(true),
            ms(T0 + 4_000),
        )
        .expect("reduce only");
    assert_eq!(ticket(&e, ro).status, PaperTicketStatus::Filled);
    let full = e
        .close_position(btc, ms(T0 + 5_000), None)
        .expect("close_position");
    assert_eq!(ticket(&e, full).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), 0);
}

// ---------------------------------------------------------------------------
// Rule 5: duplicate window, quote age, displayed liquidity
// ---------------------------------------------------------------------------

#[test]
fn rule05_duplicate_window_rejects_repeat_inside_window_and_accepts_after() {
    let btc = btc();
    let limits = RiskLimits {
        duplicate_window_ms: Some(1_000),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");

    let first = e
        .submit_order(limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0), ms(T0 + 100))
        .expect("first");
    assert_eq!(ticket(&e, first).status, PaperTicketStatus::Working);

    let repeat = e
        .submit_order(limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0), ms(T0 + 600))
        .expect("repeat");
    assert_eq!(ticket(&e, repeat).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, repeat).contains("duplicate"));

    // Different quantity is not a duplicate.
    let other_qty = e
        .submit_order(limit(btc, PaperOrderSide::Buy, 0.2, 40_000.0), ms(T0 + 700))
        .expect("other qty");
    assert_eq!(ticket(&e, other_qty).status, PaperTicketStatus::Working);

    // 1,100 ms after the first (which is still working): outside the window.
    let after = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 1_200),
        )
        .expect("after window");
    assert_eq!(ticket(&e, after).status, PaperTicketStatus::Working);
}

#[test]
fn rule05_max_quote_age_rejects_exposure_increase_on_old_quote() {
    let btc = btc();
    let limits = RiskLimits {
        max_quote_age_ms: Some(1_000),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");

    let fresh = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.1), ms(T0 + 500))
        .expect("fresh");
    assert_eq!(ticket(&e, fresh).status, PaperTicketStatus::Filled);

    let stale = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 1_500),
        )
        .expect("stale");
    assert_eq!(ticket(&e, stale).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, stale).contains("1500 ms old"));

    // A reducing order is not subject to the stale-feed check.
    let reduce = e
        .submit_order(market(btc, PaperOrderSide::Sell, 0.1), ms(T0 + 1_600))
        .expect("reduce on stale feed");
    assert_eq!(ticket(&e, reduce).status, PaperTicketStatus::Filled);

    e.on_market_quote(quote(btc, T0 + 1_700, 50_000.0))
        .expect("fresh quote");
    let again = e
        .submit_order(
            limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0),
            ms(T0 + 1_800),
        )
        .expect("again");
    assert_eq!(ticket(&e, again).status, PaperTicketStatus::Working);
}

#[test]
fn rule05_require_displayed_liquidity_rejects_unknown_and_too_small() {
    let btc = btc();
    let limits = RiskLimits {
        require_displayed_liquidity: true,
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);

    // No displayed size at all.
    e.on_market_quote(quote_sized(btc, T0, 50_000.0, None, None))
        .expect("quote");
    let unknown = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.1), ms(T0 + 1))
        .expect("unknown");
    assert_eq!(ticket(&e, unknown).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, unknown).contains("unknown"));

    // A resting limit is a maker order and is not checked against displayed size.
    let maker = e
        .submit_order(limit(btc, PaperOrderSide::Buy, 0.1, 40_000.0), ms(T0 + 2))
        .expect("maker");
    assert_eq!(ticket(&e, maker).status, PaperTicketStatus::Working);

    // Displayed ask 0.5 against a market buy of 1.0: too small.
    e.on_market_quote(quote_sized(btc, T0 + 3, 50_000.0, None, Some(0.5)))
        .expect("quote");
    let small = e
        .submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 4))
        .expect("small");
    assert_eq!(ticket(&e, small).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, small).contains("smaller than the order"));

    // Displayed 0.5 covers a market buy of 0.5.
    let covered = e
        .submit_order(market(btc, PaperOrderSide::Buy, 0.5), ms(T0 + 5))
        .expect("covered");
    assert_eq!(ticket(&e, covered).status, PaperTicketStatus::Filled);
}

// ---------------------------------------------------------------------------
// Rule 6: brackets on a market entry, long and short, target and stop
// ---------------------------------------------------------------------------

#[test]
fn rule06_market_entry_long_bracket_target_hit_flattens_and_cancels_stop() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let id = e
        .submit_bracket(
            market(btc, PaperOrderSide::Buy, 1.0),
            Some(px(49_000.0)),
            Some(px(52_000.0)),
            ms(T0 + 1),
        )
        .expect("bracket");
    assert_eq!(ticket(&e, id).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), units(1.0));

    let children = bracket_children(&e);
    assert_eq!(children.len(), 2, "one stop and one target child");
    assert_eq!(stop_children(&e).len(), 1);
    assert_eq!(target_children(&e).len(), 1);
    for child in &children {
        assert_eq!(child.side, PaperOrderSide::Sell);
        assert_eq!(child.remaining_qty, qty(1.0));
    }

    e.on_market_quote(quote(btc, T0 + 2, 52_000.0))
        .expect("target quote");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty(), "stop cancelled with the target");
    // The stop is cancelled as the target's OCO sibling (or by the flat-position sweep).
    assert_eq!(
        cancel_count(&e, "OCO sibling filled") + cancel_count(&e, "position closed"),
        1
    );
    assert_eq!(e.live_summary().gross_realized_pnl_cents, 200_000);
}

#[test]
fn rule06_market_entry_long_bracket_stop_hit_flattens_and_cancels_target() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket");
    assert_eq!(bracket_children(&e).len(), 2);

    // Bid gaps to 48,000: the stop fills at the gapped bid.
    e.on_market_quote(quote(btc, T0 + 2, 48_000.0))
        .expect("stop quote");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty(), "target cancelled with the stop");
    assert_eq!(e.live_summary().gross_realized_pnl_cents, -200_000);
}

#[test]
fn rule06_market_entry_short_bracket_target_hit_flattens_and_cancels_stop() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let id = e
        .submit_bracket(
            market(btc, PaperOrderSide::Sell, 1.0),
            Some(px(51_000.0)),
            Some(px(48_000.0)),
            ms(T0 + 1),
        )
        .expect("short bracket");
    assert_eq!(ticket(&e, id).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), -units(1.0));
    for child in bracket_children(&e) {
        assert_eq!(child.side, PaperOrderSide::Buy);
    }
    assert_eq!(bracket_children(&e).len(), 2);

    e.on_market_quote(quote(btc, T0 + 2, 48_000.0))
        .expect("target quote");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty());
    assert_eq!(e.live_summary().gross_realized_pnl_cents, 200_000);
}

#[test]
fn rule06_market_entry_short_bracket_stop_hit_flattens_and_cancels_target() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Sell, 1.0),
        Some(px(51_000.0)),
        Some(px(48_000.0)),
        ms(T0 + 1),
    )
    .expect("short bracket");

    e.on_market_quote(quote(btc, T0 + 2, 51_000.0))
        .expect("stop quote");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty());
    assert_eq!(e.live_summary().gross_realized_pnl_cents, -100_000);
}

// ---------------------------------------------------------------------------
// Rule 7: bracket on a limit entry, filled later; filled in two partial fills
// ---------------------------------------------------------------------------

#[test]
fn rule07_bracket_on_limit_entry_fills_on_quote_then_target_exits() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let parent = e
        .submit_bracket(
            limit(btc, PaperOrderSide::Buy, 1.0, 49_000.0),
            Some(px(47_000.0)),
            Some(px(53_000.0)),
            ms(T0 + 1),
        )
        .expect("bracket on limit");
    assert_eq!(working(&e).len(), 1, "only the parent rests");
    assert!(bracket_children(&e).is_empty());

    // Ask at 50,000 does not reach 49,000.
    e.on_market_quote(quote(btc, T0 + 2, 50_000.0))
        .expect("no-fill quote");
    assert_eq!(ticket(&e, parent).status, PaperTicketStatus::Working);

    // Ask at 48,500 fills the limit at 49,000 and creates the children.
    e.on_market_quote(quote(btc, T0 + 3, 48_500.0))
        .expect("fill quote");
    assert_eq!(ticket(&e, parent).status, PaperTicketStatus::Filled);
    assert_eq!(ticket(&e, parent).avg_fill_price, Some(px(49_000.0)));
    assert_eq!(stop_children(&e).len(), 1);
    assert_eq!(target_children(&e).len(), 1);
    assert_eq!(
        stop_children(&e)[0].trigger_or_limit_price,
        Some(px(47_000.0))
    );
    assert_eq!(
        target_children(&e)[0].trigger_or_limit_price,
        Some(px(53_000.0))
    );

    e.on_market_quote(quote(btc, T0 + 4, 53_000.0))
        .expect("target quote");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty());
    assert_eq!(e.live_summary().gross_realized_pnl_cents, 400_000);
}

#[test]
fn rule07_bracket_limit_entry_in_two_partial_deliveries_protects_full_position() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let parent = e
        .submit_bracket(
            limit(btc, PaperOrderSide::Buy, 1.0, 49_000.0),
            Some(px(47_000.0)),
            Some(px(53_000.0)),
            ms(T0 + 1),
        )
        .expect("bracket");

    let first = e
        .deliver_fill(PaperFillDelivery {
            order_id: parent,
            external_fill_id: "fill-a".to_owned(),
            instrument: btc,
            side: PaperOrderSide::Buy,
            liquidity: PaperLiquidityRole::Maker,
            fill_qty: qty(0.4),
            fill_price: px(49_000.0),
            timestamp: ms(T0 + 2),
            source_fill_id: None,
        })
        .expect("first delivery");
    assert!(matches!(first, PaperFillDeliveryOutcome::Applied { .. }));
    assert_eq!(stop_children(&e).len(), 1);
    assert_eq!(stop_children(&e)[0].remaining_qty, qty(0.4));

    let second = e
        .deliver_fill(PaperFillDelivery {
            order_id: parent,
            external_fill_id: "fill-b".to_owned(),
            instrument: btc,
            side: PaperOrderSide::Buy,
            liquidity: PaperLiquidityRole::Maker,
            fill_qty: qty(0.6),
            fill_price: px(49_000.0),
            timestamp: ms(T0 + 3),
            source_fill_id: None,
        })
        .expect("second delivery");
    assert!(matches!(second, PaperFillDeliveryOutcome::Applied { .. }));
    assert_eq!(ticket(&e, parent).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), units(1.0));

    // Each fill has its own children; together they protect the whole position.
    let stops = stop_children(&e);
    let targets = target_children(&e);
    assert_eq!(stops.len(), 2);
    assert_eq!(targets.len(), 2);
    let protected_stop: i64 = stops.iter().map(|o| o.remaining_qty.units).sum();
    let protected_target: i64 = targets.iter().map(|o| o.remaining_qty.units).sum();
    assert_eq!(protected_stop, units(1.0));
    assert_eq!(protected_target, units(1.0));
    let mut groups: Vec<_> = bracket_children(&e)
        .iter()
        .filter_map(|o| o.oco_group.clone())
        .collect();
    groups.sort();
    groups.dedup();
    assert_eq!(groups.len(), 2, "one OCO group per fill");

    // Target hit closes both lots; the stops go with them.
    e.on_market_quote(quote(btc, T0 + 4, 53_000.0))
        .expect("target quote");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty());
    assert_eq!(fill_count(&e), 4, "two entry fills and two exit fills");
}

// ---------------------------------------------------------------------------
// Rule 8: manual close cancels children; later positions are untouched
// ---------------------------------------------------------------------------

#[test]
fn rule08_manual_close_cancels_children_and_opposite_position_is_untouched() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket");
    assert_eq!(bracket_children(&e).len(), 2);

    e.close_position(btc, ms(T0 + 2), None).expect("close");
    assert_eq!(signed_units(&e, btc), 0);
    assert!(working(&e).is_empty(), "children cancelled");
    assert_eq!(cancel_count(&e, "position closed"), 2);

    // Open a short, then move through the old stop and target levels.
    e.submit_order(market(btc, PaperOrderSide::Sell, 1.0), ms(T0 + 3))
        .expect("short");
    assert_eq!(signed_units(&e, btc), -units(1.0));
    e.on_market_quote(quote(btc, T0 + 4, 52_000.0))
        .expect("through target");
    e.on_market_quote(quote(btc, T0 + 5, 49_000.0))
        .expect("through stop");
    assert_eq!(signed_units(&e, btc), -units(1.0), "short untouched");
    assert!(working(&e).is_empty());
    assert_eq!(fill_count(&e), 3, "entry, manual close, short");
}

#[test]
fn rule08_manual_close_then_same_side_entry_not_touched_by_old_levels() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket");
    e.close_position(btc, ms(T0 + 2), None).expect("close");

    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 3))
        .expect("new long");
    e.on_market_quote(quote(btc, T0 + 4, 48_500.0))
        .expect("through old stop");
    e.on_market_quote(quote(btc, T0 + 5, 52_500.0))
        .expect("through old target");
    assert_eq!(signed_units(&e, btc), units(1.0), "new long untouched");
    assert!(working(&e).is_empty());
    assert_eq!(fill_count(&e), 3);
}

// ---------------------------------------------------------------------------
// Rule 9: a flip cancels the old children
// ---------------------------------------------------------------------------

#[test]
fn rule09_flip_cancels_old_children_and_they_never_act_on_the_new_position() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket");
    assert_eq!(bracket_children(&e).len(), 2);

    // Sell 2.0 against long 1.0: flips to short 1.0.
    let flip = e
        .submit_order(market(btc, PaperOrderSide::Sell, 2.0), ms(T0 + 2))
        .expect("flip");
    assert_eq!(ticket(&e, flip).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), -units(1.0));
    assert!(working(&e).is_empty(), "old children cancelled");
    assert_eq!(cancel_count(&e, "position closed"), 2);
    assert!(e.ledger().entries.iter().any(|entry| matches!(
        &entry.kind,
        PaperLedgerEventKind::OrderFilled { order_id, position_effect, .. }
            if *order_id == flip && *position_effect == PaperPositionEffect::Flip
    )));

    // Price moves through the old levels: the short is not touched.
    e.on_market_quote(quote(btc, T0 + 3, 52_000.0))
        .expect("through old target");
    e.on_market_quote(quote(btc, T0 + 4, 49_000.0))
        .expect("through old stop");
    assert_eq!(signed_units(&e, btc), -units(1.0));
    assert_eq!(fill_count(&e), 2, "entry and flip only");
}

// ---------------------------------------------------------------------------
// Rule 10: partial fills of a target shrink the stop; two brackets
// ---------------------------------------------------------------------------

#[test]
fn rule10_partial_target_fill_shrinks_stop_to_remaining_quantity() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket");

    // Only 0.4 is displayed on the bid at the target price.
    e.on_market_quote(quote_sized(btc, T0 + 2, 52_000.0, Some(0.4), None))
        .expect("partial quote");
    assert_eq!(signed_units(&e, btc), units(0.6));

    let targets = target_children(&e);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].filled_qty, qty(0.4));
    assert_eq!(targets[0].remaining_qty, qty(0.6));

    let stops = stop_children(&e);
    assert_eq!(stops.len(), 1, "stop resized, not duplicated");
    assert_eq!(stops[0].remaining_qty, qty(0.6));
    assert_eq!(stops[0].trigger_or_limit_price, Some(px(49_000.0)));
    assert_eq!(cancel_count(&e, "bracket protection resized"), 1);
}

#[test]
fn rule10_two_brackets_on_one_position_never_close_more_than_their_own_quantity() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket A");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 0.5),
        Some(px(49_500.0)),
        Some(px(52_500.0)),
        ms(T0 + 2),
    )
    .expect("bracket B");
    assert_eq!(signed_units(&e, btc), units(1.5));

    // A's target fills 0.4; A's stop shrinks to 0.6; B untouched.
    e.on_market_quote(quote_sized(btc, T0 + 3, 52_000.0, Some(0.4), None))
        .expect("partial A target");
    assert_eq!(signed_units(&e, btc), units(1.1));
    let stop_qtys: Vec<i64> = stop_children(&e)
        .iter()
        .map(|o| o.remaining_qty.units)
        .collect();
    let mut sorted = stop_qtys.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![units(0.5), units(0.6)]);

    // Both stops trigger on one quote; together they close exactly the 1.1 left.
    let events = e
        .on_market_quote(quote(btc, T0 + 4, 48_900.0))
        .expect("both stops");
    assert_eq!(signed_units(&e, btc), 0, "flat");
    assert!(working(&e).is_empty());
    let closed: Vec<i64> = events
        .iter()
        .filter_map(|entry| match &entry.kind {
            PaperLedgerEventKind::OrderFilled { fill_qty, side, .. }
                if *side == PaperOrderSide::Sell =>
            {
                Some(fill_qty.units)
            }
            _ => None,
        })
        .collect();
    let total: i64 = closed.iter().sum();
    assert_eq!(total, units(1.1), "closed exactly what remained");
    let mut each = closed.clone();
    each.sort_unstable();
    assert_eq!(
        each,
        vec![units(0.5), units(0.6)],
        "each bracket closed its own quantity"
    );
}

// ---------------------------------------------------------------------------
// Rule 11: journal survival; replace carries the bracket; cancel leaves none
// ---------------------------------------------------------------------------

#[test]
fn rule11_bracket_survives_journal_save_and_load_between_entry_and_exit() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    e.submit_bracket(
        market(btc, PaperOrderSide::Buy, 1.0),
        Some(px(49_000.0)),
        Some(px(52_000.0)),
        ms(T0 + 1),
    )
    .expect("bracket");
    let before = e.live_working_orders().to_vec();
    assert_eq!(before.len(), 2);

    let mut reloaded = PaperEngine::from_journal_json(&e.to_journal_json().expect("json"))
        .expect("reload from json");
    assert_eq!(reloaded.live_working_orders(), before.as_slice());
    assert!(
        reloaded
            .ledger()
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, PaperLedgerEventKind::BracketAttached { .. }))
    );

    // Same through a file on disk.
    let path = std::env::temp_dir().join(format!(
        "flowsurface-paper-risk-bracket-{}.json",
        std::process::id()
    ));
    reloaded.save_journal_to_path(&path).expect("save");
    let from_file = PaperEngine::load_journal_from_path(&path).expect("load");
    let _ = std::fs::remove_file(&path);
    assert_eq!(from_file.live_working_orders(), before.as_slice());

    reloaded
        .on_market_quote(quote(btc, T0 + 2, 52_000.0))
        .expect("exit on restored engine");
    assert_eq!(signed_units(&reloaded, btc), 0);
    assert!(working(&reloaded).is_empty());
}

#[test]
fn rule11_replace_of_working_bracket_parent_carries_the_bracket() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let parent = e
        .submit_bracket(
            limit(btc, PaperOrderSide::Buy, 1.0, 48_000.0),
            Some(px(47_000.0)),
            Some(px(53_000.0)),
            ms(T0 + 1),
        )
        .expect("bracket");

    let replacement = e
        .replace_order(parent, PaperOrderReplace::price(px(49_000.0)), ms(T0 + 2))
        .expect("replace");
    assert_eq!(ticket(&e, parent).status, PaperTicketStatus::Cancelled);
    assert_eq!(ticket(&e, replacement).replaces_order_id, Some(parent));
    assert_eq!(working(&e).len(), 1);

    // The replacement fills at 49,000 and carries the bracket prices.
    e.on_market_quote(quote(btc, T0 + 3, 48_900.0))
        .expect("fill replacement");
    assert_eq!(ticket(&e, replacement).status, PaperTicketStatus::Filled);
    assert_eq!(stop_children(&e).len(), 1);
    assert_eq!(target_children(&e).len(), 1);
    assert_eq!(
        stop_children(&e)[0].trigger_or_limit_price,
        Some(px(47_000.0))
    );
    assert_eq!(
        target_children(&e)[0].trigger_or_limit_price,
        Some(px(53_000.0))
    );
    assert_eq!(stop_children(&e)[0].remaining_qty, qty(1.0));
}

#[test]
fn rule11_cancelled_bracket_parent_never_creates_children() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let parent = e
        .submit_bracket(
            limit(btc, PaperOrderSide::Buy, 1.0, 48_000.0),
            Some(px(47_000.0)),
            Some(px(53_000.0)),
            ms(T0 + 1),
        )
        .expect("bracket");
    e.cancel_order(parent, ms(T0 + 2), "test cancel")
        .expect("cancel");

    // Price trades through the parent's limit; nothing may fill or protect.
    e.on_market_quote(quote(btc, T0 + 3, 47_500.0))
        .expect("quote");
    e.on_market_quote(quote(btc, T0 + 4, 53_500.0))
        .expect("quote");
    assert_eq!(fill_count(&e), 0);
    assert!(working(&e).is_empty());
    assert_eq!(signed_units(&e, btc), 0);
}

// ---------------------------------------------------------------------------
// Rule 12: max_risk_per_trade_bps
// ---------------------------------------------------------------------------

#[test]
fn rule12_max_risk_per_trade_rejects_too_much_loss_and_no_stop_and_accepts_sized() {
    let btc = btc();
    let limits = RiskLimits {
        max_risk_per_trade_bps: Some(100), // 1% of $100,000 = $1,000
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");

    // 1.0 BTC with stop at 48,000 loses $2,000 at the stop.
    let too_much = e
        .submit_bracket(
            market(btc, PaperOrderSide::Buy, 1.0),
            Some(px(48_000.0)),
            Some(px(53_000.0)),
            ms(T0 + 1),
        )
        .expect("ledger rejection");
    assert_eq!(ticket(&e, too_much).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, too_much).contains("per-trade budget"));

    // A target without a stop has no bounded loss.
    let no_stop = e
        .submit_bracket(
            market(btc, PaperOrderSide::Buy, 0.01),
            None,
            Some(px(53_000.0)),
            ms(T0 + 2),
        )
        .expect("ledger rejection");
    assert_eq!(ticket(&e, no_stop).status, PaperTicketStatus::Rejected);
    assert!(rejection_reason(&e, no_stop).contains("requires a bracket stop"));
    assert_eq!(signed_units(&e, btc), 0);

    // Sized at 99 bps so the loss stays under the 100 bps cap.
    let sized = risk_based_qty(
        INITIAL_CASH,
        99,
        PaperOrderSide::Buy,
        px(50_000.0),
        px(49_000.0),
        None,
        None,
        ExitCosts::ZERO,
    )
    .expect("sizing");
    // The ledger rounds each notional to a cent, so 489 more units still book $990.00.
    assert_eq!(sized, Qty::from_units(99_000_489));
    let ok = e
        .submit_bracket(
            PaperOrderRequest::market(btc, PaperOrderSide::Buy, sized),
            Some(px(49_000.0)),
            Some(px(53_000.0)),
            ms(T0 + 3),
        )
        .expect("sized bracket");
    assert_eq!(ticket(&e, ok).status, PaperTicketStatus::Filled);
    assert_eq!(signed_units(&e, btc), sized.units);
}

// ---------------------------------------------------------------------------
// Rule 13: wrong-side stop or target is Err and leaves state byte-identical
// ---------------------------------------------------------------------------

#[test]
fn rule13_wrong_side_or_invalid_bracket_is_err_and_leaves_journal_identical() {
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");
    let before = e.to_journal_json().expect("journal");

    // Long: stop above entry.
    assert!(
        e.submit_bracket(
            market(btc, PaperOrderSide::Buy, 1.0),
            Some(px(51_000.0)),
            None,
            ms(T0 + 1),
        )
        .is_err()
    );
    // Long: target below entry.
    assert!(
        e.submit_bracket(
            market(btc, PaperOrderSide::Buy, 1.0),
            None,
            Some(px(49_000.0)),
            ms(T0 + 1),
        )
        .is_err()
    );
    // Short: stop below entry.
    assert!(
        e.submit_bracket(
            market(btc, PaperOrderSide::Sell, 1.0),
            Some(px(49_000.0)),
            None,
            ms(T0 + 1),
        )
        .is_err()
    );
    // Limit long: stop above the limit price.
    assert!(
        e.submit_bracket(
            limit(btc, PaperOrderSide::Buy, 1.0, 49_000.0),
            Some(px(49_500.0)),
            None,
            ms(T0 + 1),
        )
        .is_err()
    );
    // Neither stop nor target.
    assert!(
        e.submit_bracket(
            market(btc, PaperOrderSide::Buy, 1.0),
            None,
            None,
            ms(T0 + 1)
        )
        .is_err()
    );
    // Entry marked reduce_only.
    assert!(
        e.submit_bracket(
            market(btc, PaperOrderSide::Buy, 1.0).with_reduce_only(true),
            Some(px(49_000.0)),
            None,
            ms(T0 + 1),
        )
        .is_err()
    );

    assert_eq!(e.to_journal_json().expect("journal"), before);
}

// ---------------------------------------------------------------------------
// Rule 14: the previous-version journal fixture still loads
// ---------------------------------------------------------------------------

#[test]
fn rule14_v1_journal_fixture_loads_and_reserializes_to_an_equal_ledger() {
    const FIXTURE: &str = include_str!("fixtures/paper-journal-v1.json");
    let original: PaperPersistedJournal =
        serde_json::from_str(FIXTURE).expect("fixture parses as a journal");

    let engine = PaperEngine::from_journal_json(FIXTURE).expect("fixture loads");
    let rewritten = engine.persisted_journal().expect("re-serialize");
    assert_eq!(rewritten.ledger, original.ledger);
    assert_eq!(rewritten.config, original.config);
    assert!(
        rewritten.companion.risk.locks.is_empty(),
        "v1 journal carries no locks"
    );

    // The round trip through JSON also loads and keeps the same ledger.
    let json = engine.to_journal_json().expect("json");
    let again = PaperEngine::from_journal_json(&json).expect("second load");
    assert_eq!(
        again.persisted_journal().expect("journal").ledger,
        original.ledger
    );
    assert_eq!(
        again.summary().expect("summary").fill_count,
        original
            .ledger
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, PaperLedgerEventKind::OrderFilled { .. }))
            .count()
    );
}

// ---------------------------------------------------------------------------
// Rule 15: seeded random run keeps live caches equal to full folds
// ---------------------------------------------------------------------------

struct XorShift(u64);

impl XorShift {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn unit(&mut self) -> f64 {
        self.below(1_000_000) as f64 / 1_000_000.0
    }
}

/// Engine state that a rejected call must leave byte-identical.
#[derive(Debug, PartialEq)]
struct Fingerprint {
    clock: UnixMs,
    ledger_len: usize,
    summary: PaperAccountSummary,
    working: Vec<PaperWorkingOrder>,
}

impl Fingerprint {
    fn of(e: &PaperEngine) -> Self {
        Self {
            clock: e.clock(),
            ledger_len: e.ledger().entries.len(),
            summary: e.live_summary().clone(),
            working: e.live_working_orders().to_vec(),
        }
    }
}

fn random_run(seed: u64, steps: usize) -> (usize, usize) {
    let btc = btc();
    let eth = eth();
    let instruments = [btc, eth];
    let limits = RiskLimits {
        max_open_positions: Some(3),
        max_gross_exposure_cents: Some(40_000_000),
        max_daily_loss_cents: Some(3_000_000),
        ..RiskLimits::default()
    };
    let mut e = engine_with(limits);
    let mut rng = XorShift(seed);
    let mut now = T0;
    let mut base = [50_000.0_f64, 3_000.0_f64];
    for (i, inst) in instruments.iter().enumerate() {
        e.on_market_quote(quote(*inst, now, base[i]))
            .expect("seed quote");
    }

    let mut ok_calls = 0usize;
    let mut err_calls = 0usize;
    for step in 0..steps {
        // Mostly short gaps; occasionally hours, so the UTC day rolls.
        now += if rng.chance(5) {
            rng.below(7_200_000)
        } else {
            1 + rng.below(500)
        };
        let idx = rng.below(2) as usize;
        let inst = instruments[idx];
        base[idx] *= 1.0 + (rng.below(401) as f64 - 200.0) / 10_000.0;
        let p = base[idx];
        let side = if rng.chance(50) {
            PaperOrderSide::Buy
        } else {
            PaperOrderSide::Sell
        };
        let q = (1 + rng.below(60)) as f64 * 0.01;

        let before = Fingerprint::of(&e);
        let outcome: Result<(), flowsurface_data::paper::PaperError> = match rng.below(12) {
            0..=2 => {
                let bid_qty = rng.chance(70).then(|| rng.unit());
                let ask_qty = rng.chance(70).then(|| rng.unit());
                let quote =
                    PaperMarketQuote::mid_or_mark(inst, ms(now), px(p * 0.9997), px(p * 1.0003))
                        .with_available_liquidity(bid_qty.map(qty), ask_qty.map(qty));
                e.on_market_quote(quote).map(|_| ())
            }
            3 => {
                let high = p * (1.0 + rng.unit() * 0.01);
                let low = p * (1.0 - rng.unit() * 0.01);
                let bar = Kline {
                    time: ms(now),
                    open: px(p),
                    high: px(high),
                    low: px(low),
                    close: px(p),
                    volume: Volume::TotalOnly(qty(rng.unit() * 2.0)),
                };
                e.on_bar(inst, bar, ms(now)).map(|_| ())
            }
            4 | 5 => e.submit_order(market(inst, side, q), ms(now)).map(|_| ()),
            6 => {
                let limit_px = if side == PaperOrderSide::Buy {
                    p * 0.995
                } else {
                    p * 1.005
                };
                e.submit_order(
                    PaperOrderRequest::limit(inst, side, qty(q), px(limit_px)).with_time_in_force(
                        flowsurface_data::paper::PaperTimeInForce::GoodTilCancelled,
                    ),
                    ms(now),
                )
                .map(|_| ())
            }
            7 => {
                let stop_px = if side == PaperOrderSide::Buy {
                    p * 1.01
                } else {
                    p * 0.99
                };
                e.submit_order(
                    PaperOrderRequest::stop_market(inst, side, qty(q), px(stop_px)),
                    ms(now),
                )
                .map(|_| ())
            }
            8 | 9 => {
                // Bracket: protective prices on the correct side of the entry.
                let (stop_px, target_px) = if side == PaperOrderSide::Buy {
                    (p * 0.98, p * 1.02)
                } else {
                    (p * 1.02, p * 0.98)
                };
                let entry = if rng.chance(50) {
                    market(inst, side, q)
                } else {
                    let limit_px = if side == PaperOrderSide::Buy {
                        p * 0.999
                    } else {
                        p * 1.001
                    };
                    limit(inst, side, q, limit_px)
                };
                let (stop, target) = match rng.below(3) {
                    0 => (Some(px(stop_px)), Some(px(target_px))),
                    1 => (Some(px(stop_px)), None),
                    _ => (None, Some(px(target_px))),
                };
                e.submit_bracket(entry, stop, target, ms(now)).map(|_| ())
            }
            10 => {
                let working = e.live_working_orders().to_vec();
                if working.is_empty() {
                    Ok(())
                } else {
                    let pick = &working[rng.below(working.len() as u64) as usize];
                    if rng.chance(50) {
                        e.cancel_order(pick.order_id, ms(now), "random cancel")
                    } else {
                        e.replace_order(
                            pick.order_id,
                            PaperOrderReplace::price(px(p * 1.001)),
                            ms(now),
                        )
                        .map(|_| ())
                    }
                }
            }
            _ => {
                if rng.chance(50) {
                    e.close_position(inst, ms(now), None).map(|_| ())
                } else {
                    e.submit_order(market(inst, side, q).with_reduce_only(true), ms(now))
                        .map(|_| ())
                }
            }
        };

        match &outcome {
            Ok(()) => ok_calls += 1,
            Err(_) => {
                err_calls += 1;
                assert_eq!(
                    Fingerprint::of(&e),
                    before,
                    "seed {seed:#x} step {step}: rejected call changed engine state"
                );
            }
        }

        // A full fold re-verifies the whole ledger, so compare every few steps.
        if step % 6 != 5 {
            continue;
        }
        // One full fold serves all three comparisons: `snapshot()` returns the
        // same `summary`, `positions` and `working_orders` that the individual
        // accessors return, from a single fold instead of three.
        let folded = e.snapshot().expect("snapshot");
        assert_eq!(
            e.live_summary(),
            &folded.summary,
            "seed {seed:#x} step {step}: live summary"
        );
        assert_eq!(
            e.live_positions(),
            folded.positions.as_slice(),
            "seed {seed:#x} step {step}: live positions"
        );
        assert_eq!(
            e.live_working_orders(),
            folded.working_orders.as_slice(),
            "seed {seed:#x} step {step}: live working orders"
        );
        // `reconcile` re-verifies every checksum, so it only runs periodically.
        if step % 60 == 59 {
            e.reconcile()
                .unwrap_or_else(|err| panic!("seed {seed:#x} step {step}: reconcile: {err}"));
        }
    }

    assert!(
        ok_calls > steps / 2,
        "most calls should succeed, got {ok_calls}"
    );
    (ok_calls, err_calls)
}

#[test]
fn rule15_seeded_random_run_keeps_live_caches_equal_to_full_folds() {
    let mut totals = (0usize, 0usize);
    for seed in [
        0x9E37_79B9_7F4A_7C15_u64,
        0xD1B5_4A32_D192_ED03_u64,
        0x2545_F491_4F6C_DD1D_u64,
    ] {
        let (ok, err) = random_run(seed, 400);
        totals.0 += ok;
        totals.1 += err;
    }
    println!("rule15: {} ok calls, {} rejected calls", totals.0, totals.1);
}

// ---------------------------------------------------------------------------
// Rule 16: speed (ignored; run in release)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "timing benchmark: cargo test --release -p flowsurface-data --test paper_risk -- --ignored --nocapture"]
fn rule16_speed_on_market_quote_with_2000_fills_and_one_open_position() {
    // 5,000 fills took 147 s to build in release; 2,000 keeps the build under a minute.
    const FILLS: usize = 2_000;
    const QUOTES: usize = 1_000;
    let btc = btc();
    let mut e = engine();
    e.on_market_quote(quote(btc, T0, 50_000.0)).expect("quote");

    let build = Instant::now();
    e.submit_order(market(btc, PaperOrderSide::Buy, 1.0), ms(T0 + 1))
        .expect("open");
    // Alternating 0.01 buys and sells: every order fills, the position
    // stays open (between 0.99 and 1.0 BTC).
    for i in 1..FILLS {
        let side = if i % 2 == 0 {
            PaperOrderSide::Buy
        } else {
            PaperOrderSide::Sell
        };
        e.submit_order(market(btc, side, 0.01), ms(T0 + 1 + i as u64))
            .expect("fill");
    }
    let build_elapsed = build.elapsed();
    assert_eq!(fill_count(&e), FILLS);
    assert_eq!(signed_units(&e, btc), units(0.99));

    // No working orders: each quote moves the mark but triggers nothing.
    let started = Instant::now();
    for i in 0..QUOTES {
        let price = 50_000.0 + (i % 7) as f64;
        let t = T0 + 10_000_000 + i as u64;
        e.on_market_quote(quote(btc, t, price)).expect("quote");
    }
    let elapsed = started.elapsed();
    assert_eq!(fill_count(&e), FILLS, "no quote triggered anything");
    assert_eq!(signed_units(&e, btc), units(0.99));

    let per_quote_us = elapsed.as_secs_f64() * 1e6 / QUOTES as f64;
    println!(
        "rule16: ledger with {FILLS} fills ({} entries), building took {:.1} ms; \
         {QUOTES} quotes took {:.1} ms; {per_quote_us:.2} us per on_market_quote",
        e.ledger().entries.len(),
        build_elapsed.as_secs_f64() * 1e3,
        elapsed.as_secs_f64() * 1e3,
    );
}

// ---------------------------------------------------------------------------
// Risk sizing with fees and slippage
// ---------------------------------------------------------------------------

/// Same generator as the sizing tests in `risk.rs`.
fn next_rand(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

fn costs(entry_fee: u32, exit_fee: u32, entry_slip: u32, exit_slip: u32) -> ExitCosts {
    ExitCosts {
        entry_fee_bps: entry_fee,
        exit_fee_bps: exit_fee,
        entry_slip_bps: entry_slip,
        exit_slip_bps: exit_slip,
    }
}

#[test]
fn sizing_counts_fees_and_slippage_example_80_units() {
    // Per unit: 1 + 0.10 (entry fee) + 0.099 (exit fee) + 0.0495 (exit slippage) = 1.2485.
    let sized = risk_based_qty(
        1_000_000,
        100,
        PaperOrderSide::Buy,
        px(100.0),
        px(99.0),
        None,
        Some(qty(1.0)),
        costs(10, 10, 0, 5),
    )
    .expect("sizing");
    assert_eq!(sized, qty(80.0));
}

#[test]
fn sizing_random_never_over_budget_20000_cases() {
    let mut seed = 0x2545_F491_4F6C_DD1D_u64;
    let mut sized = 0;
    for _ in 0..20_000 {
        let equity = 1 + (next_rand(&mut seed) % 5_000_000_000) as i64;
        let bps = 1 + (next_rand(&mut seed) % 10_000) as u32;
        let entry = 1 + (next_rand(&mut seed) % 10_000_000_000_000) as i64;
        let stop = 1 + (next_rand(&mut seed) % (2 * entry as u64)) as i64;
        if stop == entry {
            continue;
        }
        let side = if stop < entry {
            PaperOrderSide::Buy
        } else {
            PaperOrderSide::Sell
        };
        let cs = [None, Some(1.0), Some(0.001), Some(100.0)][(next_rand(&mut seed) % 4) as usize];
        let lot = [1_i64, 1_000, 100_000][(next_rand(&mut seed) % 3) as usize];
        let rate = |seed: &mut u64| (next_rand(seed) % 101) as u32;
        let c = costs(
            rate(&mut seed),
            rate(&mut seed),
            rate(&mut seed) / 2,
            rate(&mut seed) / 2,
        );
        let entry_px = Price::from_units(entry);
        let stop_px = Price::from_units(stop);
        let Ok(result) = risk_based_qty(
            equity,
            bps,
            side,
            entry_px,
            stop_px,
            cs,
            Some(Qty::from_units(lot)),
            c,
        ) else {
            continue;
        };
        sized += 1;
        let budget = i128::from(equity) * i128::from(bps) / 10_000;
        let loss_at = |q: Qty| loss_at_stop_cents(side, entry_px, stop_px, q, cs, c);
        let loss = i128::from(loss_at(result).expect("loss at the sized quantity"));
        assert!(
            loss <= budget,
            "loss {loss} above budget {budget} for {result:?}"
        );
        assert_eq!(result.units % lot, 0);
        // One more lot does not fit (an overflow error counts as not fitting).
        if let Ok(over) = loss_at(Qty::from_units(result.units + lot)) {
            assert!(i128::from(over) > budget, "one more lot still fits");
        }
    }
    assert!(sized > 10_000, "only {sized} cases sized");
}

#[test]
fn sizing_refuses_stop_on_the_winning_side_of_entry() {
    let err = risk_based_qty(
        10_000_000,
        100,
        PaperOrderSide::Buy,
        px(100.0),
        px(101.0),
        None,
        None,
        ExitCosts::ZERO,
    )
    .expect_err("wrong side");
    assert_eq!(err, "stop is on the winning side of entry");
}

#[test]
fn sizing_refuses_when_one_lot_exceeds_budget() {
    // Budget 100 bps of $10 = 10 cents; one unit loses $5 = 500 cents.
    let err = risk_based_qty(
        1_000,
        100,
        PaperOrderSide::Buy,
        px(50.0),
        px(45.0),
        None,
        Some(qty(1.0)),
        ExitCosts::ZERO,
    )
    .expect_err("one lot too big");
    assert_eq!(err, "one lot risks more than the budget");
}

#[test]
fn sizing_zero_costs_match_price_rule_within_a_cent() {
    // Exact price-distance rule, the size without fees or rounding.
    const CENT_DIVISOR_NO_CS: i128 = 100_000_000_000_000_000;
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut compared = 0;
    for _ in 0..1_000 {
        let equity = 1 + (next_rand(&mut seed) % 5_000_000_000) as i64;
        let bps = 1 + (next_rand(&mut seed) % 10_000) as u32;
        let entry = 1 + (next_rand(&mut seed) % 10_000_000_000_000) as i64;
        let stop = 1 + (next_rand(&mut seed) % (2 * entry as u64)) as i64;
        if stop == entry {
            continue;
        }
        let side = if stop < entry {
            PaperOrderSide::Buy
        } else {
            PaperOrderSide::Sell
        };
        let lot = [1_i64, 1_000, 100_000][(next_rand(&mut seed) % 3) as usize];
        let Ok(new) = risk_based_qty(
            equity,
            bps,
            side,
            Price::from_units(entry),
            Price::from_units(stop),
            None,
            Some(Qty::from_units(lot)),
            ExitCosts::ZERO,
        ) else {
            continue;
        };
        compared += 1;
        let budget = i128::from(equity) * i128::from(bps) / 10_000;
        let distance = i128::from(entry - stop).abs();
        let raw = budget * CENT_DIVISOR_NO_CS / distance;
        let old = raw - raw % i128::from(lot);
        let new = i128::from(new.units);
        // The engine rounds each notional to a cent, so the sized quantity may
        // differ from the exact floor by about a cent of loss, at most.
        assert!(
            (old - new).abs() * distance <= 2 * CENT_DIVISOR_NO_CS + i128::from(lot) * distance,
            "gap {} units too large (old {old}, new {new})",
            old - new
        );
    }
    assert!(compared > 900, "only {compared} compared");
}

#[test]
fn sizing_large_contract_does_not_panic() {
    let result = risk_based_qty(
        10_000_000,
        100,
        PaperOrderSide::Buy,
        px(1_000_000.0),
        px(999_000.0),
        Some(0.001),
        None,
        ExitCosts::ZERO,
    );
    match result {
        Ok(qty) => assert!(qty.units > 0),
        Err(err) => assert_eq!(err, "risk sizing overflow"),
    }
}

/// Engine with explicit taker fee and slippage; cash large enough for every case.
fn engine_with_rates(taker_bps: u32, slippage_bps: u32) -> PaperEngine {
    let mut cfg = PaperConfig::new(1_000_000_000_000, 0).expect("paper config");
    cfg.maker_fee_bps = taker_bps;
    cfg.taker_fee_bps = taker_bps;
    cfg.slippage_bps = slippage_bps;
    PaperEngine::new(cfg, ms(T0)).expect("paper engine")
}

#[test]
fn ledger_loss_at_stop_never_above_estimate_1000_cases() {
    let mut seed = 0x5DEE_CE66_D1CE_4E5B_u64;
    let mut worst_gap = i64::MIN;
    for case in 0..1_000 {
        let buy = next_rand(&mut seed).is_multiple_of(2);
        let contract_size = if next_rand(&mut seed).is_multiple_of(2) {
            Some(0.001 + (next_rand(&mut seed) % 100_000) as f32 / 1000.0)
        } else {
            None
        };
        let info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            contract_size,
        );
        let inst = info.instrument_id();
        let cs = info.contract_size.map(|c| c.as_f64());
        let fee = (next_rand(&mut seed) % 101) as u32;
        let slip = (next_rand(&mut seed) % 51) as u32;
        let price = 1_000.0 + (next_rand(&mut seed) % 90_000) as f64 + 0.37;
        let stop_frac = 0.01 + (next_rand(&mut seed) % 300) as f64 / 1000.0;
        let stop = if buy {
            price * (1.0 - stop_frac)
        } else {
            price * (1.0 + stop_frac)
        };
        let order_qty = qty(0.01 + (next_rand(&mut seed) % 1000) as f64 / 100.0);
        let side = if buy {
            PaperOrderSide::Buy
        } else {
            PaperOrderSide::Sell
        };

        let mut e = engine_with_rates(fee, slip);
        e.on_market_quote(quote(inst, T0, price)).expect("quote");
        let id = e
            .submit_bracket(
                PaperOrderRequest::market(inst, side, order_qty),
                Some(px(stop)),
                None,
                ms(T0 + 1),
            )
            .expect("bracket");
        assert_eq!(
            ticket(&e, id).status,
            PaperTicketStatus::Filled,
            "case {case}"
        );
        e.on_market_quote(quote(inst, T0 + 2, stop))
            .expect("stop quote");
        assert_eq!(signed_units(&e, inst), 0, "case {case} flat after stop");

        let ledger_loss = units_cash_loss(&e);
        let estimate = loss_at_stop_cents(
            side,
            px(price),
            px(stop),
            order_qty,
            cs,
            costs(fee, fee, slip, slip),
        )
        .expect("estimate");
        let gap = estimate - ledger_loss;
        assert!(
            gap >= 0,
            "case {case}: estimate {estimate} below ledger {ledger_loss}"
        );
        worst_gap = worst_gap.max(gap);
    }
    assert!(worst_gap <= 6, "largest gap {worst_gap} cents");
}

/// Realised loss of a flat account that started at the test's initial cash.
fn units_cash_loss(e: &PaperEngine) -> i64 {
    1_000_000_000_000 - e.live_summary().equity_cents
}
