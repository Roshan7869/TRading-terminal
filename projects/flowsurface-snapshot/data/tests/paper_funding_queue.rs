//! Funding settlements and queue position of resting limit orders in the
//! paper engine, through the public API only.

use exchange::adapter::Exchange;
use exchange::unit::{Price, Qty};
use exchange::{InstrumentId, Ticker, TickerInfo, Trade, UnixMs, UpdateCoverage};
use flowsurface_data::journal::{build_episodes, equity_curve};
use flowsurface_data::paper::{
    FundingCharge, PaperConfig, PaperEngine, PaperLedgerEntry, PaperLedgerEventKind,
    PaperLiquidityRole, PaperMarketQuote, PaperNoPassiveFillBaseline, PaperOrderRequest,
    PaperOrderSide, SUB_CENT_PER_CENT, SUB_CENT_SCALE, fee_e8_from_notional, funding_e8,
    notional_e8,
};

const T0: u64 = 1_700_000_000_000;
const HOUR: u64 = 3_600_000;
const CASH: i64 = 10_000_000;

fn ms(t: u64) -> UnixMs {
    UnixMs::from_millis(T0 + t)
}

fn btc() -> InstrumentId {
    let ticker = Ticker::new("BTCUSDT", Exchange::BinanceLinear);
    TickerInfo::new(ticker, 0.1, 0.001, None).instrument_id()
}

fn engine() -> PaperEngine {
    PaperEngine::new(PaperConfig::new(CASH, 0).unwrap(), ms(0)).unwrap()
}

fn quote(e: &mut PaperEngine, t: u64, bid: f64, ask: f64) {
    let (bid, ask) = (Price::from_f64(bid), Price::from_f64(ask));
    e.on_market_quote(PaperMarketQuote::mid_or_mark(btc(), ms(t), bid, ask))
        .unwrap();
}

fn market(e: &mut PaperEngine, t: u64, side: PaperOrderSide, qty: f64) {
    let order = PaperOrderRequest::market(btc(), side, Qty::from_f64(qty));
    e.submit_order(order, ms(t)).unwrap();
}

fn limit(e: &mut PaperEngine, t: u64, side: PaperOrderSide, qty: f64, price: f64) -> u64 {
    let order = PaperOrderRequest::limit(btc(), side, Qty::from_f64(qty), Price::from_f64(price));
    e.submit_order(order, ms(t)).unwrap()
}

fn charge(t: u64, rate_e10: i64, mark: f64) -> FundingCharge {
    FundingCharge {
        settled_at: ms(t),
        rate_e10,
        mark_price: Price::from_f64(mark),
    }
}

/// One basis point per interval.
const BP: i64 = 1_000_000;

#[test]
fn longs_pay_and_shorts_receive_a_positive_rate() {
    for (side, expected) in [(PaperOrderSide::Buy, 500), (PaperOrderSide::Sell, -500)] {
        let mut e = engine();
        quote(&mut e, 1, 50_000.0, 50_000.0);
        market(&mut e, 2, side, 1.0);
        let n = e
            .apply_funding(btc(), &[charge(HOUR, BP, 50_000.0)], ms(HOUR + 5))
            .unwrap();
        assert_eq!(n, 1);
        let summary = e.summary().unwrap();
        assert_eq!(summary.total_funding_cents, expected);
        assert_eq!(summary.net_realized_pnl_cents, -expected);
        assert_eq!(summary.cash_balance_cents, CASH - expected);
        e.reconcile().unwrap();
        assert!(e.export_csv().unwrap().contains("\nFUNDING,"));
    }
}

#[test]
fn late_funding_uses_what_was_held_at_settlement_and_goes_to_that_trade() {
    let mut e = engine();
    quote(&mut e, 1, 50_000.0, 50_000.0);
    market(&mut e, 2, PaperOrderSide::Buy, 2.0);
    // Closed, then reopened short, before the rate is looked up.
    market(&mut e, 2 * HOUR, PaperOrderSide::Sell, 2.0);
    market(&mut e, 4 * HOUR, PaperOrderSide::Sell, 1.0);
    let rates = [
        charge(HOUR, BP, 40_000.0),
        charge(3 * HOUR, BP, 40_000.0), // flat
        charge(5 * HOUR, 2 * BP, 60_000.0),
        charge(7 * HOUR, BP, 60_000.0), // not settled yet
    ];
    assert_eq!(e.apply_funding(btc(), &rates, ms(6 * HOUR)).unwrap(), 2);
    let episodes = build_episodes(e.ledger());
    let funding: Vec<i64> = episodes.iter().map(|ep| ep.funding_cents).collect();
    assert_eq!(funding, [800, -1200]);
    let net: i64 = episodes.iter().map(|ep| ep.net_pnl_cents).sum();
    let summary = e.summary().unwrap();
    assert_eq!(net, summary.net_realized_pnl_cents);
    assert_eq!(
        equity_curve(e.ledger(), CASH).last().unwrap().1,
        summary.cash_balance_cents
    );
}

#[test]
fn the_same_settlement_is_charged_once_even_after_a_restart() {
    let mut e = engine();
    quote(&mut e, 1, 50_000.0, 50_000.0);
    assert_eq!(e.funding_missing_since(&btc(), ms(0)), None);
    market(&mut e, 2, PaperOrderSide::Buy, 1.0);
    assert_eq!(e.funding_missing_since(&btc(), ms(0)), Some(ms(2)));
    let rates = [charge(HOUR, BP, 50_000.0), charge(2 * HOUR, -BP, 50_000.0)];
    e.apply_funding(btc(), &rates[..1], ms(3 * HOUR)).unwrap();
    let mut e = PaperEngine::from_journal_json(&e.to_journal_json().unwrap()).unwrap();
    assert_eq!(e.funding_missing_since(&btc(), ms(0)), Some(ms(HOUR)));
    assert_eq!(e.apply_funding(btc(), &rates, ms(3 * HOUR)).unwrap(), 1);
    assert_eq!(e.apply_funding(btc(), &rates, ms(3 * HOUR)).unwrap(), 0);
    assert_eq!(e.summary().unwrap().total_funding_cents, 0);
    market(&mut e, 4 * HOUR, PaperOrderSide::Sell, 1.0);
    assert_eq!(
        e.funding_missing_since(&btc(), ms(3 * HOUR)),
        Some(ms(3 * HOUR))
    );
    assert_eq!(e.funding_missing_since(&btc(), ms(5 * HOUR)), None);
}

#[test]
fn an_edited_funding_entry_is_refused() {
    let mut e = engine();
    quote(&mut e, 1, 50_000.0, 50_000.0);
    market(&mut e, 2, PaperOrderSide::Buy, 1.0);
    e.apply_funding(btc(), &[charge(HOUR, BP, 50_000.0)], ms(HOUR))
        .unwrap();
    let json = e.to_journal_json().unwrap();
    let edited = json.replace("\"funding_cents\":500", "\"funding_cents\":-500");
    assert_ne!(json, edited);
    assert!(PaperEngine::from_journal_json(&edited).is_err());
}

// --- Queue ---

fn book(e: &mut PaperEngine, t: u64, shown: f64) {
    e.observe_queue_book(btc(), ms(t), ms(t), |_, _| Some(Qty::from_f64(shown)));
}

fn print(
    e: &mut PaperEngine,
    t: u64,
    is_sell: bool,
    price: f64,
    qty: f64,
) -> Vec<PaperLedgerEntry> {
    let trade = Trade::native(ms(t), is_sell, Price::from_f64(price), Qty::from_f64(qty));
    e.on_trade_prints(btc(), &[trade], ms(t)).unwrap()
}

fn filled(entries: &[PaperLedgerEntry]) -> f64 {
    entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            PaperLedgerEventKind::OrderFilled {
                fill_qty,
                liquidity,
                ..
            } => {
                assert_eq!(*liquidity, PaperLiquidityRole::Maker);
                Some(fill_qty.to_f64())
            }
            _ => None,
        })
        .sum()
}

fn ahead(e: &PaperEngine, id: u64) -> Option<f64> {
    e.queue_ahead(id).map(|q| q.to_f64())
}

#[test]
fn trades_must_clear_the_queue_before_the_order_fills() {
    let mut e = engine();
    quote(&mut e, 1, 100.0, 101.0);
    let id = limit(&mut e, 2, PaperOrderSide::Buy, 2.0, 100.0);
    assert_eq!(ahead(&e, id), None);
    assert!(
        print(&mut e, 3, true, 100.0, 50.0).is_empty(),
        "no book yet"
    );
    book(&mut e, 4, 10.0);
    assert!(
        print(&mut e, 4, true, 100.0, 50.0).is_empty(),
        "already in the book"
    );
    assert!(
        print(&mut e, 5, false, 100.0, 50.0).is_empty(),
        "wrong side"
    );
    assert!(print(&mut e, 6, true, 100.0, 7.0).is_empty());
    assert_eq!(ahead(&e, id), Some(3.0));
    // An older, larger book does not push the order back.
    book(&mut e, 6, 9.0);
    assert_eq!(ahead(&e, id), Some(3.0));
    // 3 ahead, then 1.5 for the order.
    assert_eq!(filled(&print(&mut e, 7, true, 100.0, 4.5)), 1.5);
    assert_eq!(ahead(&e, id), Some(0.0));
    assert_eq!(filled(&print(&mut e, 8, true, 100.0, 4.0)), 0.5);
    assert!(e.live_working_orders().is_empty());
    e.reconcile().unwrap();
}

#[test]
fn a_shrinking_level_and_a_trade_through_the_price() {
    let mut e = engine();
    quote(&mut e, 1, 100.0, 101.0);
    let id = limit(&mut e, 2, PaperOrderSide::Sell, 2.0, 101.0);
    book(&mut e, 3, 10.0);
    book(&mut e, 4, 4.0);
    assert_eq!(ahead(&e, id), Some(4.0));
    assert_eq!(filled(&print(&mut e, 5, false, 101.1, 0.1)), 0.1);
}

#[test]
fn own_orders_at_one_price_share_the_volume() {
    let mut e = engine();
    quote(&mut e, 1, 100.0, 101.0);
    limit(&mut e, 2, PaperOrderSide::Buy, 2.0, 100.0);
    limit(&mut e, 2, PaperOrderSide::Buy, 2.0, 100.0);
    book(&mut e, 3, 5.0);
    assert_eq!(filled(&print(&mut e, 4, true, 100.0, 8.0)), 3.0);
}

#[test]
fn a_queue_fill_leaves_other_orders_and_the_quote_age_alone() {
    let mut e = engine();
    quote(&mut e, 1, 100.0, 101.0);
    limit(&mut e, 2, PaperOrderSide::Buy, 1.0, 100.0);
    let other = limit(&mut e, 2, PaperOrderSide::Buy, 1.0, 99.0);
    book(&mut e, 3, 0.0);
    assert_eq!(filled(&print(&mut e, 90_000, true, 100.0, 1.0)), 1.0);
    let left: Vec<u64> = e.live_working_orders().iter().map(|o| o.order_id).collect();
    assert_eq!(left, [other]);
    assert_eq!(e.market_marks()[&btc()].as_of, ms(1));
}

#[test]
fn a_bracket_child_filled_from_the_queue_cancels_its_stop() {
    let mut e = engine();
    quote(&mut e, 1, 100.0, 100.0);
    let entry = PaperOrderRequest::market(btc(), PaperOrderSide::Buy, Qty::from_f64(1.0));
    e.submit_bracket(
        entry,
        Some(Price::from_f64(95.0)),
        Some(Price::from_f64(105.0)),
        ms(2),
    )
    .unwrap();
    assert_eq!(e.live_working_orders().len(), 2);
    book(&mut e, 3, 0.0);
    assert_eq!(filled(&print(&mut e, 4, false, 105.0, 3.0)), 1.0);
    assert!(e.live_working_orders().is_empty());
    assert_eq!(e.position(btc()).unwrap().unwrap().signed_qty_units, 0);
}

#[test]
fn an_account_from_before_funding_existed_is_not_charged_for_the_past() {
    let mut e = engine();
    quote(&mut e, 1, 50_000.0, 50_000.0);
    market(&mut e, 2, PaperOrderSide::Buy, 1.0);
    assert!(e.start_funding(ms(2 * HOUR)));
    let mut e = PaperEngine::from_journal_json(&e.to_journal_json().unwrap()).unwrap();
    assert!(
        !e.start_funding(ms(9 * HOUR)),
        "only the first start counts"
    );
    assert_eq!(e.funding_missing_since(&btc(), ms(0)), Some(ms(2 * HOUR)));
    let rates = [charge(HOUR, BP, 50_000.0), charge(3 * HOUR, BP, 50_000.0)];
    assert_eq!(e.apply_funding(btc(), &rates, ms(4 * HOUR)).unwrap(), 1);
}

// --- Sub-cent accounting, feed-gap freeze, and no-passive-fill baseline ---

#[test]
fn sub_cent_accounting_preserves_exact_gross_fees_and_net_without_cent_truncation() {
    // 0.1% == 10 bps
    let cfg = PaperConfig::new(100_000, 10).unwrap(); // $1,000.00
    let mut e = PaperEngine::new(cfg, ms(0)).unwrap();

    // buy 2 @ 100 (notional 200.0, fee 0.200)
    quote(&mut e, 1, 100.0, 100.0);
    market(&mut e, 2, PaperOrderSide::Buy, 2.0);
    // sell 1 @ 103 (notional 103.0, fee 0.103 — cent rounding would lose 0.003)
    quote(&mut e, 3, 103.0, 103.0);
    market(&mut e, 4, PaperOrderSide::Sell, 1.0);
    // sell 1 @ 99 (notional 99.0, fee 0.099 — cent rounding would add 0.001)
    quote(&mut e, 5, 99.0, 99.0);
    market(&mut e, 6, PaperOrderSide::Sell, 1.0);

    // Direct helper precision checks
    let n_buy = notional_e8(Price::from_f64(100.0), Qty::from_f64(2.0), None).unwrap();
    let n_sell_1 = notional_e8(Price::from_f64(103.0), Qty::from_f64(1.0), None).unwrap();
    let n_sell_2 = notional_e8(Price::from_f64(99.0), Qty::from_f64(1.0), None).unwrap();
    assert_eq!(fee_e8_from_notional(n_buy, 10).unwrap(), 20_000_000); // 0.200
    assert_eq!(fee_e8_from_notional(n_sell_1, 10).unwrap(), 10_300_000); // 0.103
    assert_eq!(fee_e8_from_notional(n_sell_2, 10).unwrap(), 9_900_000); // 0.099

    let sub = e.sub_cent_summary().unwrap();
    assert_eq!(sub.gross_realized_pnl_e8, 2 * SUB_CENT_SCALE); // 2.0
    assert_eq!(sub.total_fees_e8, 40_200_000); // 0.402
    assert_eq!(sub.total_funding_e8, 0);
    assert_eq!(sub.net_realized_pnl_e8, 159_800_000); // 1.598
    assert_eq!(
        sub.gross_realized_pnl_e8 - sub.total_fees_e8 - sub.total_funding_e8,
        sub.net_realized_pnl_e8
    );
    assert_eq!(
        sub.cash_balance_e8,
        100_000 * SUB_CENT_PER_CENT + 159_800_000
    );
    assert_eq!(sub.equity_e8, sub.cash_balance_e8);
    assert!((sub.gross_realized_pnl_f64() - 2.0).abs() < 1e-12);
    assert!((sub.total_fees_f64() - 0.402).abs() < 1e-12);
    assert!((sub.net_realized_pnl_f64() - 1.598).abs() < 1e-12);

    // Summary cache matches full ledger fold and cent reconciliation passes.
    let summary = e.summary().unwrap();
    assert_eq!(summary.sub_cent, Some(sub));
    assert_eq!(e.live_summary(), &summary);
    // Contrast with cent-rounded accounting (0.20 + 0.10 + 0.10 = 0.40 vs exact 0.402)
    assert_eq!(summary.total_fees_cents, 40);
    assert_eq!(summary.net_realized_pnl_cents, 160);
    e.reconcile().unwrap();

    // Small funding settlement also preserves sub-cent precision.
    let (_, small_fund) = funding_e8(
        btc(),
        Qty::from_f64(1.0).units,
        Price::from_f64(103.0),
        1_000_000, // 1 bp
    )
    .unwrap();
    assert_eq!(small_fund, 1_030_000); // 0.0103 quote units (1.03 cents)
}

#[test]
fn fills_freeze_when_feed_is_gapped_or_disconnected() {
    let mut e = engine();
    quote(&mut e, 1, 100.0, 101.0);
    let buy_id = limit(&mut e, 2, PaperOrderSide::Buy, 1.0, 100.0);
    book(&mut e, 3, 0.0);

    // Gapped quote crossing the limit must NOT fill.
    let gapped_quote =
        PaperMarketQuote::mid_or_mark(btc(), ms(4), Price::from_f64(98.0), Price::from_f64(99.0));
    let entries = e
        .on_market_quote_with_coverage(gapped_quote, UpdateCoverage::Gapped)
        .unwrap();
    assert!(entries.is_empty());
    assert!(e.is_fills_frozen(&btc()));
    assert_eq!(e.live_working_orders().len(), 1);
    assert_eq!(e.live_working_orders()[0].order_id, buy_id);

    // Trade prints while gapped must NOT fill or advance queue.
    assert!(print(&mut e, 5, true, 99.0, 10.0).is_empty());
    assert_eq!(ahead(&e, buy_id), Some(0.0));

    // Market order submitted while gapped must NOT fill.
    market(&mut e, 6, PaperOrderSide::Buy, 1.0);
    assert!(e.position(btc()).unwrap().is_none());

    // Recover coverage, then disconnect: fills stay frozen while disconnected.
    e.set_feed_coverage(btc(), UpdateCoverage::Complete);
    e.set_feed_connected(false);
    assert!(e.is_fills_frozen(&btc()));
    let crossing =
        PaperMarketQuote::mid_or_mark(btc(), ms(7), Price::from_f64(98.0), Price::from_f64(99.0));
    assert!(e.on_market_quote(crossing).unwrap().is_empty());
    assert!(print(&mut e, 8, true, 99.0, 10.0).is_empty());
    assert!(e.position(btc()).unwrap().is_none());

    // Reconnect: normal crossing quote now fills the resting order.
    e.set_feed_connected(true);
    assert!(!e.is_fills_frozen(&btc()));
    let recovered =
        PaperMarketQuote::mid_or_mark(btc(), ms(9), Price::from_f64(98.0), Price::from_f64(99.0));
    let fill_entries = e.on_market_quote(recovered).unwrap();
    assert_eq!(filled(&fill_entries), 1.0);
    assert!(e.live_working_orders().is_empty());
    e.reconcile().unwrap();
}

#[test]
fn no_passive_fill_baseline_compares_fifo_maker_fills_against_taker_only_sweep() {
    let cfg = PaperConfig::new(100_000, 10)
        .unwrap()
        .with_fees(2, 10)
        .unwrap()
        .with_spread_bps(10)
        .unwrap()
        .with_slippage_bps(5)
        .unwrap();
    let mut e = PaperEngine::new(cfg, ms(0)).unwrap();

    // Passive buy fill at 100.0 (maker, 2 bps)
    quote(&mut e, 1, 100.0, 101.0);
    limit(&mut e, 2, PaperOrderSide::Buy, 1.0, 100.0);
    book(&mut e, 3, 0.0);
    assert_eq!(filled(&print(&mut e, 4, true, 100.0, 1.0)), 1.0);

    // Passive sell fill at 105.0 (maker, 2 bps)
    quote(&mut e, 5, 104.0, 105.0);
    limit(&mut e, 6, PaperOrderSide::Sell, 1.0, 105.0);
    book(&mut e, 7, 0.0);
    assert_eq!(filled(&print(&mut e, 8, false, 105.0, 1.0)), 1.0);

    let sub = e.sub_cent_summary().unwrap();
    let baseline = e.no_passive_fill_baseline().unwrap();
    assert_eq!(baseline.maker_fill_count, 2);
    assert_eq!(baseline.taker_fill_count, 0);
    assert_eq!(baseline.passive_fill_share_bps, 10_000);
    assert_eq!(baseline.actual_gross_pnl_e8, 5 * SUB_CENT_SCALE);
    assert_eq!(baseline.actual_fees_e8, 4_100_000); // (100 + 105) * 2 bps = 0.041
    assert_eq!(baseline.actual_net_pnl_e8, sub.net_realized_pnl_e8);
    assert!(baseline.baseline_fees_e8 > baseline.actual_fees_e8);
    assert!(baseline.baseline_gross_pnl_e8 < baseline.actual_gross_pnl_e8);
    assert!(baseline.baseline_net_pnl_e8 < baseline.actual_net_pnl_e8);
    assert_eq!(
        baseline.fee_savings_e8,
        baseline.baseline_fees_e8 - baseline.actual_fees_e8
    );
    assert_eq!(
        baseline.gross_pnl_advantage_e8,
        baseline.actual_gross_pnl_e8 - baseline.baseline_gross_pnl_e8
    );
    assert_eq!(
        baseline.net_pnl_advantage_e8,
        baseline.actual_net_pnl_e8 - baseline.baseline_net_pnl_e8
    );

    // Fee-only baseline (0 spread, 0 slippage, 10 bps taker fee) matches exact 5x fee delta.
    let fee_only =
        PaperNoPassiveFillBaseline::from_ledger_with_assumptions(e.ledger(), 10, 0, 0).unwrap();
    assert_eq!(fee_only.baseline_gross_pnl_e8, 5 * SUB_CENT_SCALE);
    assert_eq!(fee_only.baseline_fees_e8, 20_500_000); // (100 + 105) * 10 bps = 0.205
    assert_eq!(fee_only.fee_savings_e8, 16_400_000); // 0.205 - 0.041 = 0.164
    assert_eq!(fee_only.net_pnl_advantage_e8, 16_400_000);
    e.reconcile().unwrap();
}
