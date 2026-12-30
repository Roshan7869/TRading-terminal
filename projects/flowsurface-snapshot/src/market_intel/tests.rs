//! State-level tests for the market intelligence hub. Nothing here touches the
//! network or sleeps: every time is passed in as a [`UnixMs`], and each test
//! persists to its own temporary directory.

use super::*;

use crate::screen::dashboard::DrawerKind;
use data::alerts::{
    AlertMetric, AlertOp, MAX_METRIC_ALERT_COOLDOWN_MS, MetricAlertStore, RuleStatus,
};
use data::chart::Basis;
use data::chart::kline::series::{KlineSeries, SeriesColor};
use data::market_scan::ScanMetric;
use exchange::adapter::Exchange;
use exchange::derivatives::{
    LIQUIDATION_VENUES, LiquidatedSide, Liquidation, LiquidationCoverage, LiquidationEvent,
    PerpSnapshot,
};
use exchange::options::OptionQuote;
use exchange::unit::{PriceStep, Qty};
use exchange::{Kline, OpenInterest, Volume};
use std::path::PathBuf;

const T0: u64 = 1_800_000_000_000;
const MINUTE: u64 = 60_000;
const MS_DRAWER: Option<DrawerKind> = Some(DrawerKind::MarketScan);

fn ms(value: u64) -> UnixMs {
    UnixMs::from_millis(value)
}

fn btc() -> Ticker {
    Ticker::new("BTCUSDT", Exchange::BinanceLinear)
}

fn eth() -> Ticker {
    Ticker::new("ETHUSDT", Exchange::BinanceLinear)
}

/// A temporary directory removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "flowsurface-market-intel-tests-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch directory");
        Self(dir)
    }

    fn file(&self) -> PathBuf {
        self.0.join("alerts.json")
    }

    fn backup(&self) -> PathBuf {
        self.0.join("alerts.backup.json")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn new_intel(scratch: &Scratch) -> MarketIntel {
    MarketIntel::new(reqwest::Client::new(), scratch.file())
}

fn run_tick(
    intel: &mut MarketIntel,
    at: u64,
    drawer: Option<DrawerKind>,
    demo: bool,
) -> TickOutput {
    let info = |ticker: &Ticker| Some(TickerInfo::new(*ticker, 0.1, 0.001, None));
    intel.tick(
        ms(at),
        &Context {
            drawer,
            demo,
            ticker_info: &info,
        },
    )
}

fn tick(intel: &mut MarketIntel, at: u64, drawer: Option<DrawerKind>) -> TickOutput {
    run_tick(intel, at, drawer, false)
}

fn snapshot_requests(out: &TickOutput) -> Vec<(Venue, u64)> {
    out.requests
        .iter()
        .filter_map(|request| match request {
            Request::Snapshots { venue, id } => Some((*venue, *id)),
            _ => None,
        })
        .collect()
}

fn ids_for(out: &TickOutput, venue: Venue) -> Vec<u64> {
    snapshot_requests(out)
        .into_iter()
        .filter(|(v, _)| *v == venue)
        .map(|(_, id)| id)
        .collect()
}

fn oi_requests(out: &TickOutput) -> Vec<(Ticker, u64)> {
    out.requests
        .iter()
        .filter_map(|request| match request {
            Request::OpenInterest { info, id } => Some((info.ticker, *id)),
            _ => None,
        })
        .collect()
}

fn bar_requests(out: &TickOutput) -> Vec<(Ticker, u64)> {
    out.requests
        .iter()
        .filter_map(|request| match request {
            Request::Bars { info, id } => Some((info.ticker, *id)),
            _ => None,
        })
        .collect()
}

fn option_requests(out: &TickOutput) -> Vec<(Currency, u64)> {
    out.requests
        .iter()
        .filter_map(|request| match request {
            Request::Options { currency, id } => Some((*currency, *id)),
            _ => None,
        })
        .collect()
}

fn save_requests(out: &TickOutput) -> Vec<(u64, String)> {
    out.requests
        .iter()
        .filter_map(|request| match request {
            Request::Save { seq, json } => Some((*seq, json.clone())),
            _ => None,
        })
        .collect()
}

fn snap(ticker: Ticker, at: u64, mark: f64) -> PerpSnapshot {
    let mut snapshot = PerpSnapshot::new(ticker, ms(at));
    snapshot.mark_price = Some(mark);
    snapshot.turnover_24h_usd = Some(50_000_000.0);
    snapshot
}

fn snapshots_ok(intel: &mut MarketIntel, venue: Venue, id: u64, at: u64, snaps: Vec<PerpSnapshot>) {
    let _ = intel.update(
        Message::Snapshots {
            venue,
            id,
            result: Ok(snaps),
        },
        ms(at),
    );
}

fn snapshots_err(intel: &mut MarketIntel, venue: Venue, id: u64, at: u64, error: &str) {
    let _ = intel.update(
        Message::Snapshots {
            venue,
            id,
            result: Err(error.to_owned()),
        },
        ms(at),
    );
}

/// Answers every snapshot request in `out` with the snapshots of its venue.
fn answer_snapshots(intel: &mut MarketIntel, out: &TickOutput, at: u64, snaps: &[PerpSnapshot]) {
    for (venue, id) in snapshot_requests(out) {
        let mine: Vec<PerpSnapshot> = snaps
            .iter()
            .filter(|s| s.ticker.exchange.venue() == venue)
            .copied()
            .collect();
        snapshots_ok(intel, venue, id, at, mine);
    }
}

fn kline(open_ms: u64, price: f64, volume: Volume) -> Kline {
    let info = TickerInfo::new(btc(), 0.1, 0.001, None);
    Kline::new(
        ms(open_ms),
        price,
        price,
        price,
        price,
        volume,
        info.min_ticksize,
    )
}

/// A one-minute live kline that closes at `at` and arrives at `at`.
fn live_minute(intel: &mut MarketIntel, ticker: Ticker, at: u64, price: f64, volume: Volume) {
    intel.on_live_kline(
        ticker,
        Timeframe::M1,
        &kline(at - MINUTE, price, volume),
        ms(at),
    );
}

/// Fills the alert form and submits it. Returns the new rule id, if one was added.
fn add_rule(
    intel: &mut MarketIntel,
    at: u64,
    ticker: Ticker,
    metric: AlertMetric,
    op: AlertOp,
    threshold: &str,
) -> Option<u64> {
    let before = intel.alerts.rules().len();
    let _ = intel.update(Message::SetFormTicker(ticker), ms(at));
    let _ = intel.update(Message::SetFormMetric(0, metric), ms(at));
    let _ = intel.update(Message::SetFormOp(0, op), ms(at));
    let _ = intel.update(Message::SetFormThreshold(0, threshold.to_owned()), ms(at));
    let _ = intel.update(Message::AddRule, ms(at));
    (intel.alerts.rules().len() > before)
        .then(|| intel.alerts.rules().last().map(|rule| rule.id))
        .flatten()
}

/// Performs the writes the app would run for every save request in `out`,
/// and completes any snapshot request with an empty result.
fn settle(intel: &mut MarketIntel, at: u64) {
    let out = tick(intel, at, None);
    for request in out.requests {
        match request {
            Request::Snapshots { venue, id } => snapshots_ok(intel, venue, id, at, Vec::new()),
            Request::Save { seq, json } => {
                intel
                    .store
                    .writer()
                    .write(seq, &json)
                    .expect("write alerts");
                let _ = intel.update(
                    Message::Saved {
                        seq,
                        result: Ok(()),
                    },
                    ms(at),
                );
            }
            _ => {}
        }
    }
}

/// Drives a price rule on `ticker` from `from` to `to` through two polled
/// snapshots, and returns what the tick fired. The rule must poll its venue
/// at `base`, and the second snapshot is due 30 s after it.
fn drive_price_cross(
    intel: &mut MarketIntel,
    base: u64,
    ticker: Ticker,
    from: f64,
    to: f64,
) -> Vec<MetricAlertEntry> {
    let first = tick(intel, base, None);
    let id = ids_for(&first, Venue::Binance);
    assert_eq!(id.len(), 1, "one Binance poll at base");
    snapshots_ok(
        intel,
        Venue::Binance,
        id[0],
        base + 100,
        vec![snap(ticker, base + 100, from)],
    );
    let _ = tick(intel, base + 1_000, None);

    let second = tick(intel, base + 30_000, None);
    let id = ids_for(&second, Venue::Binance);
    assert_eq!(id.len(), 1, "one Binance poll 30 s after base");
    snapshots_ok(
        intel,
        Venue::Binance,
        id[0],
        base + 30_100,
        vec![snap(ticker, base + 30_000, to)],
    );
    tick(intel, base + 30_100, None).fired
}

fn scan_liquidation(intel: &MarketIntel, at: u64) -> Option<f64> {
    liquidation_usd(intel, btc(), at)
}

fn liquidation_usd(intel: &MarketIntel, ticker: Ticker, at: u64) -> Option<f64> {
    intel
        .scanner
        .value(&ticker, ScanMetric::LiquidationUsd1h, ms(at))
}

/// The venues whose liquidation feed is wanted, in [`LIQUIDATION_VENUES`] order.
fn wanted_venues(intel: &MarketIntel) -> Vec<Venue> {
    LIQUIDATION_VENUES
        .into_iter()
        .filter(|venue| intel.liquidations.contains_key(venue))
        .collect()
}

fn connected(venue: Venue, since: u64) -> Message {
    Message::Liquidation(
        venue,
        LiquidationEvent::Connected {
            since: ms(since),
            coverage: LiquidationCoverage::All,
        },
    )
}

/// A two-strike chain on BTC with one expiry 30 days out. Calls and puts at
/// 50 000 and 70 000 quote an IV of 50%, and the underlying is 60 000.
fn btc_chain(open_interest: f64) -> Vec<OptionQuote> {
    let expiry = ms(T0 + 30 * 86_400_000);
    let mut quotes = Vec::new();
    for strike in [50_000.0, 60_000.0, 70_000.0] {
        for is_call in [true, false] {
            quotes.push(OptionQuote {
                instrument: format!("BTC-{strike}-{is_call}"),
                expiry,
                strike,
                is_call,
                open_interest,
                mark_iv: Some(0.5),
                underlying_price: Some(60_000.0),
            });
        }
    }
    quotes
}

fn price_rule_id(intel: &MarketIntel) -> u64 {
    intel.alerts.rules()[0].id
}

// ---------------------------------------------------------------------------
// 1. Scheduling
// ---------------------------------------------------------------------------

#[test]
fn nothing_is_requested_without_a_drawer_or_rules() {
    let scratch = Scratch::new("idle");
    let mut intel = new_intel(&scratch);

    for at in [T0, T0 + MINUTE, T0 + 10 * MINUTE] {
        let out = tick(&mut intel, at, None);
        assert!(out.requests.is_empty(), "unexpected work at {at}");
        assert!(out.fired.is_empty());
    }
    assert!(wanted_venues(&intel).is_empty());
}

#[test]
fn opening_market_scan_requests_all_four_venues_at_once() {
    let scratch = Scratch::new("scan-open");
    let mut intel = new_intel(&scratch);

    let out = tick(&mut intel, T0, MS_DRAWER);
    let venues: Vec<Venue> = snapshot_requests(&out)
        .into_iter()
        .map(|(v, _)| v)
        .collect();

    assert_eq!(venues.len(), VENUES.len());
    for venue in VENUES {
        assert!(venues.contains(&venue), "{venue} was not requested");
    }
}

#[test]
fn no_second_request_while_one_is_in_flight() {
    let scratch = Scratch::new("in-flight");
    let mut intel = new_intel(&scratch);

    assert_eq!(snapshot_requests(&tick(&mut intel, T0, MS_DRAWER)).len(), 4);
    assert!(snapshot_requests(&tick(&mut intel, T0 + 1_000, MS_DRAWER)).is_empty());
    assert!(snapshot_requests(&tick(&mut intel, T0 + 59_000, MS_DRAWER)).is_empty());
}

#[test]
fn venue_is_due_again_sixty_seconds_after_its_request_started() {
    let scratch = Scratch::new("sixty-seconds");
    let mut intel = new_intel(&scratch);

    for (venue, id) in snapshot_requests(&tick(&mut intel, T0, MS_DRAWER)) {
        snapshots_ok(&mut intel, venue, id, T0 + 500, Vec::new());
    }

    assert!(snapshot_requests(&tick(&mut intel, T0 + 59_999, MS_DRAWER)).is_empty());
    assert_eq!(
        snapshot_requests(&tick(&mut intel, T0 + MINUTE + 300, MS_DRAWER)).len(),
        4
    );
}

#[test]
fn alert_only_polling_hits_only_the_rule_venue_every_30_seconds() {
    let scratch = Scratch::new("alert-only");
    let mut intel = new_intel(&scratch);
    let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
    add_rule(
        &mut intel,
        T0,
        bybit,
        AlertMetric::Price,
        AlertOp::Above,
        "100",
    );

    let first = tick(&mut intel, T0, None);
    let polled = snapshot_requests(&first);
    assert_eq!(polled.len(), 1);
    assert_eq!(polled[0].0, Venue::Bybit);
    snapshots_ok(&mut intel, Venue::Bybit, polled[0].1, T0 + 100, Vec::new());

    assert!(snapshot_requests(&tick(&mut intel, T0 + 29_999, None)).is_empty());
    let second = snapshot_requests(&tick(&mut intel, T0 + 30_300, None));
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].0, Venue::Bybit);
}

#[test]
fn failed_request_backs_off_and_retries_at_the_backoff_time() {
    let scratch = Scratch::new("fail-backoff");
    let mut intel = new_intel(&scratch);
    let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
    add_rule(
        &mut intel,
        T0,
        bybit,
        AlertMetric::Price,
        AlertOp::Above,
        "100",
    );

    let first = ids_for(&tick(&mut intel, T0, None), Venue::Bybit);
    snapshots_err(&mut intel, Venue::Bybit, first[0], T0 + 100, "timeout");

    // First failure: 2 x the 30 s interval, counted from the failure.
    assert!(ids_for(&tick(&mut intel, T0 + 60_099, None), Venue::Bybit).is_empty());
    let second = ids_for(&tick(&mut intel, T0 + 60_400, None), Venue::Bybit);
    assert_eq!(second.len(), 1);

    // Second failure: 4 x the interval.
    snapshots_err(&mut intel, Venue::Bybit, second[0], T0 + 60_200, "timeout");
    assert!(ids_for(&tick(&mut intel, T0 + 180_199, None), Venue::Bybit).is_empty());
    assert_eq!(
        ids_for(&tick(&mut intel, T0 + 180_500, None), Venue::Bybit).len(),
        1
    );
}

#[test]
fn backoff_grows_and_is_capped_at_ten_minutes() {
    let mut schedule = schedule::Schedule::default();
    let interval = MINUTE;
    let delays = [
        120_000, 240_000, 480_000, 600_000, 600_000, 600_000, 600_000,
    ];
    let mut now = T0;

    for (index, delay) in delays.into_iter().enumerate() {
        let id = index as u64 + 1;
        schedule.start(id, now, interval);
        assert!(schedule.finish(id, now, Err("boom")));
        let retry = now + delay;
        assert!(!schedule.due(retry - 1), "failure {id} retried early");
        assert!(schedule.due(retry), "failure {id} not retried on time");
        now = retry;
    }
    assert_eq!(schedule.last_error.as_deref(), Some("boom"));
}

#[test]
fn success_clears_the_backoff_and_restores_the_interval() {
    let mut schedule = schedule::Schedule::default();
    schedule.start(1, T0, MINUTE);
    assert!(schedule.finish(1, T0, Err("down")));

    schedule.start(2, T0 + 120_000, MINUTE);
    assert!(schedule.finish(2, T0 + 120_000, Ok(())));

    assert_eq!(schedule.last_error, None);
    assert!(!schedule.due(T0 + 120_000 + MINUTE - 1));
    assert!(schedule.due(T0 + 120_000 + MINUTE));
}

#[test]
fn result_with_a_superseded_id_is_ignored() {
    let scratch = Scratch::new("superseded");
    let mut intel = new_intel(&scratch);

    let first = ids_for(&tick(&mut intel, T0, MS_DRAWER), Venue::Binance);
    // The first request is lost after 90 s, so the retry supersedes it.
    let second = ids_for(&tick(&mut intel, T0 + 90_000, MS_DRAWER), Venue::Binance);
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    assert_ne!(first[0], second[0]);

    snapshots_ok(
        &mut intel,
        Venue::Binance,
        first[0],
        T0 + 90_100,
        vec![snap(btc(), T0 + 90_100, 100.0)],
    );
    assert!(intel.scanner.latest(&btc()).is_none());
    assert_eq!(intel.venues[&Venue::Binance].last_success, None);

    snapshots_ok(
        &mut intel,
        Venue::Binance,
        second[0],
        T0 + 90_200,
        vec![snap(btc(), T0 + 90_200, 100.0)],
    );
    assert!(intel.scanner.latest(&btc()).is_some());
}

#[test]
fn lost_request_can_be_retried_after_ninety_seconds() {
    let scratch = Scratch::new("lost");
    let mut intel = new_intel(&scratch);

    let first = ids_for(&tick(&mut intel, T0, MS_DRAWER), Venue::Binance);
    assert!(ids_for(&tick(&mut intel, T0 + MINUTE, MS_DRAWER), Venue::Binance).is_empty());
    assert!(ids_for(&tick(&mut intel, T0 + 89_999, MS_DRAWER), Venue::Binance).is_empty());

    let retry = ids_for(&tick(&mut intel, T0 + 90_300, MS_DRAWER), Venue::Binance);
    assert_eq!(retry.len(), 1);
    assert_ne!(retry[0], first[0]);
}

#[test]
fn demo_issues_nothing_and_cancels_what_is_in_flight() {
    let scratch = Scratch::new("demo");
    let mut intel = new_intel(&scratch);

    let first = ids_for(&tick(&mut intel, T0, MS_DRAWER), Venue::Binance);
    let demo = run_tick(&mut intel, T0 + 1_000, MS_DRAWER, true);
    assert!(demo.requests.is_empty());
    assert!(
        run_tick(&mut intel, T0 + 61_000, MS_DRAWER, true)
            .requests
            .is_empty()
    );

    // The request issued before demo mode is no longer awaited.
    snapshots_ok(
        &mut intel,
        Venue::Binance,
        first[0],
        T0 + 61_100,
        vec![snap(btc(), T0 + 61_100, 100.0)],
    );
    assert!(intel.scanner.latest(&btc()).is_none());
}

#[test]
fn disabled_venue_is_not_polled() {
    let scratch = Scratch::new("disabled-venue");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::ToggleVenue(Venue::Bybit), ms(T0));

    let out = tick(&mut intel, T0, MS_DRAWER);
    let venues: Vec<Venue> = snapshot_requests(&out)
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    assert_eq!(venues.len(), 3);
    assert!(!venues.contains(&Venue::Bybit));

    let later = snapshot_requests(&tick(&mut intel, T0 + MINUTE, MS_DRAWER));
    assert!(later.iter().all(|(venue, _)| *venue != Venue::Bybit));
}

#[test]
fn at_most_four_bar_requests_are_in_flight() {
    let scratch = Scratch::new("bar-cap");
    let mut intel = new_intel(&scratch);
    let symbols = [
        "AAAUSDT", "BBBUSDT", "CCCUSDT", "DDDUSDT", "EEEUSDT", "FFFUSDT",
    ];
    let snaps: Vec<PerpSnapshot> = symbols
        .iter()
        .map(|s| snap(Ticker::new(s, Exchange::BinanceLinear), T0 + 100, 10.0))
        .collect();

    let first = tick(&mut intel, T0, MS_DRAWER);
    answer_snapshots(&mut intel, &first, T0 + 100, &snaps);

    // Candidates for bars are chosen at the end of a tick, so the first
    // bar request follows the report that picks them.
    assert!(bar_requests(&tick(&mut intel, T0 + 1_000, MS_DRAWER)).is_empty());
    let started = bar_requests(&tick(&mut intel, T0 + 2_000, MS_DRAWER));
    assert_eq!(started.len(), 4);

    assert!(bar_requests(&tick(&mut intel, T0 + 3_000, MS_DRAWER)).is_empty());

    let (ticker, id) = started[0];
    let _ = intel.update(
        Message::Bars {
            ticker,
            id,
            result: Ok(Vec::new()),
        },
        ms(T0 + 3_100),
    );
    let next = bar_requests(&tick(&mut intel, T0 + 4_000, MS_DRAWER));
    assert_eq!(next.len(), 1);
    assert!(started.iter().all(|(t, _)| *t != next[0].0));
}

#[test]
fn options_are_requested_only_while_the_options_drawer_is_open() {
    let scratch = Scratch::new("options-drawer");
    let mut intel = new_intel(&scratch);

    assert!(option_requests(&tick(&mut intel, T0, None)).is_empty());

    let opened = option_requests(&tick(&mut intel, T0 + 1_000, Some(DrawerKind::Options)));
    assert_eq!(opened.len(), 1);
    assert_eq!(opened[0].0, Currency::Btc);

    // In flight: no second request.
    assert!(option_requests(&tick(&mut intel, T0 + 61_000, Some(DrawerKind::Options))).is_empty());
    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: opened[0].1,
            result: Ok(Vec::new()),
        },
        ms(T0 + 2_000),
    );
    // Due 120 s after the request started at T0 + 1 000.
    assert!(option_requests(&tick(&mut intel, T0 + 120_999, Some(DrawerKind::Options))).is_empty());
    assert_eq!(
        option_requests(&tick(&mut intel, T0 + 121_300, Some(DrawerKind::Options))).len(),
        1
    );

    assert!(option_requests(&tick(&mut intel, T0 + 300_000, None)).is_empty());
}

#[test]
fn binance_open_interest_is_requested_for_a_rule_with_the_drawer_closed() {
    let scratch = Scratch::new("oi-rule");
    let mut intel = new_intel(&scratch);
    let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::OpenInterestChange1h,
        AlertOp::Above,
        "5",
    );
    add_rule(
        &mut intel,
        T0,
        bybit,
        AlertMetric::OpenInterestChange1h,
        AlertOp::Above,
        "5",
    );

    let out = tick(&mut intel, T0 + 1_000, None);
    let requested = oi_requests(&out);
    assert_eq!(
        requested.len(),
        1,
        "Binance only, Bybit is polled from snapshots"
    );
    assert_eq!(requested[0].0, btc());

    // In flight, so not again; due 5 minutes after it started.
    assert!(oi_requests(&tick(&mut intel, T0 + 60_000, None)).is_empty());
    let _ = intel.update(
        Message::OpenInterest {
            ticker: btc(),
            id: requested[0].1,
            result: Ok(Vec::new()),
        },
        ms(T0 + 61_000),
    );
    assert!(oi_requests(&tick(&mut intel, T0 + 300_999, None)).is_empty());
    assert_eq!(oi_requests(&tick(&mut intel, T0 + 301_300, None)).len(), 1);
}

#[test]
fn at_most_four_open_interest_requests_are_in_flight() {
    let scratch = Scratch::new("oi-cap");
    let mut intel = new_intel(&scratch);
    for symbol in ["AAAUSDT", "BBBUSDT", "CCCUSDT", "DDDUSDT", "EEEUSDT"] {
        add_rule(
            &mut intel,
            T0,
            Ticker::new(symbol, Exchange::BinanceLinear),
            AlertMetric::OpenInterestChange1h,
            AlertOp::Above,
            "5",
        );
    }

    let started = oi_requests(&tick(&mut intel, T0 + 1_000, None));
    assert_eq!(started.len(), 4);
    assert!(oi_requests(&tick(&mut intel, T0 + 2_000, None)).is_empty());

    let (ticker, id) = started[0];
    let _ = intel.update(
        Message::OpenInterest {
            ticker,
            id,
            result: Ok(Vec::new()),
        },
        ms(T0 + 2_500),
    );
    let next = oi_requests(&tick(&mut intel, T0 + 3_000, None));
    assert_eq!(next.len(), 1);
    assert!(started.iter().all(|(t, _)| *t != next[0].0));
}

#[test]
fn scan_open_interest_follows_the_top_binance_tickers_and_stops_when_closed() {
    let scratch = Scratch::new("oi-scan");
    let mut intel = new_intel(&scratch);
    let polled = tick(&mut intel, T0, MS_DRAWER);
    let snaps: Vec<PerpSnapshot> = (0..31)
        .map(|i| {
            let mut s = snap(
                Ticker::new(&format!("SYM{i:02}USDT"), Exchange::BinanceLinear),
                T0 + 100,
                10.0,
            );
            s.turnover_24h_usd = Some(10_000_000.0 + i as f64 * 1_000_000.0);
            s
        })
        .collect();
    answer_snapshots(&mut intel, &polled, T0 + 100, &snaps);
    // Candidates are chosen at the end of a report, as for bars.
    let _ = tick(&mut intel, T0 + 1_000, MS_DRAWER);

    let requested = oi_requests(&tick(&mut intel, T0 + 2_000, MS_DRAWER));
    assert_eq!(requested.len(), 4, "capped while in flight");
    assert_eq!(intel.oi_candidates.len(), 30, "top 30 by turnover");
    assert_eq!(
        intel.oi_candidates[0],
        Ticker::new("SYM30USDT", Exchange::BinanceLinear)
    );

    // Closing the scan stops the scan's tickers, but a rule would still work.
    let _ = tick(&mut intel, T0 + 3_000, None);
    for (ticker, id) in &requested {
        let _ = intel.update(
            Message::OpenInterest {
                ticker: *ticker,
                id: *id,
                result: Ok(Vec::new()),
            },
            ms(T0 + 3_100),
        );
    }
    assert!(oi_requests(&tick(&mut intel, T0 + 4_000, None)).is_empty());
}

#[test]
fn an_open_interest_message_fires_an_alert_on_binance() {
    let scratch = Scratch::new("oi-alert");
    let mut intel = new_intel(&scratch);
    let rule = add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::OpenInterestChange1h,
        AlertOp::Above,
        "5",
    )
    .expect("rule added");

    // Flat open interest is the baseline, which never fires.
    let first = oi_requests(&tick(&mut intel, T0 + 1_000, None));
    let flat = vec![
        OpenInterest {
            time: ms(T0 - 60 * MINUTE),
            value: 100.0,
        },
        OpenInterest {
            time: ms(T0),
            value: 100.0,
        },
    ];
    let _ = intel.update(
        Message::OpenInterest {
            ticker: btc(),
            id: first[0].1,
            result: Ok(flat),
        },
        ms(T0 + 2_000),
    );
    assert!(tick(&mut intel, T0 + 2_500, None).fired.is_empty());

    // Ten per cent more open interest than an hour earlier, five minutes later.
    let second = oi_requests(&tick(&mut intel, T0 + 301_500, None));
    assert_eq!(second.len(), 1);
    let rising = vec![
        OpenInterest {
            time: ms(T0 - 55 * MINUTE),
            value: 100.0,
        },
        OpenInterest {
            time: ms(T0 + 5 * MINUTE),
            value: 110.0,
        },
    ];
    let _ = intel.update(
        Message::OpenInterest {
            ticker: btc(),
            id: second[0].1,
            result: Ok(rising),
        },
        ms(T0 + 301_600),
    );

    let fired = tick(&mut intel, T0 + 301_700, None).fired;
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0].rule_id, rule);
    assert_eq!(fired[0].ticker, btc());
}

#[test]
fn open_interest_200_ms_ahead_of_a_slow_clock_keeps_its_newest_point() {
    let scratch = Scratch::new("oi-clock");
    let mut intel = new_intel(&scratch);
    let rule = add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::OpenInterestChange1h,
        AlertOp::Above,
        "5",
    )
    .expect("rule added");

    // A flat round sets the baseline, as in the alert test above.
    let first = oi_requests(&tick(&mut intel, T0 + 1_000, None));
    let flat = vec![
        OpenInterest {
            time: ms(T0 - 60 * MINUTE),
            value: 100.0,
        },
        OpenInterest {
            time: ms(T0),
            value: 100.0,
        },
    ];
    let _ = intel.update(
        Message::OpenInterest {
            ticker: btc(),
            id: first[0].1,
            result: Ok(flat),
        },
        ms(T0 + 2_000),
    );
    assert!(tick(&mut intel, T0 + 2_500, None).fired.is_empty());

    // The newest point is 200 ms ahead of a clock that reads T0 + 301 600.
    let second = oi_requests(&tick(&mut intel, T0 + 301_500, None));
    let rising = vec![
        OpenInterest {
            time: ms(T0 - 55 * MINUTE),
            value: 100.0,
        },
        OpenInterest {
            time: ms(T0 + 301_800),
            value: 110.0,
        },
    ];
    let _ = intel.update(
        Message::OpenInterest {
            ticker: btc(),
            id: second[0].1,
            result: Ok(rising),
        },
        ms(T0 + 301_600),
    );

    assert_eq!(intel.clock[&Venue::Binance].max_ahead_ms, 200);
    let fired = tick(&mut intel, T0 + 301_700, None).fired;
    assert_eq!(fired.len(), 1, "{fired:?}");
    assert_eq!(fired[0].rule_id, rule);
}

// ---------------------------------------------------------------------------
// 2. Alert feeding
// ---------------------------------------------------------------------------

#[test]
fn polled_mark_is_not_observed_while_a_live_kline_is_fresh() {
    let scratch = Scratch::new("mark-hold");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::Above,
        "105",
    );
    let rule = price_rule_id(&intel);
    let arrival = T0 + 1_000;

    live_minute(
        &mut intel,
        btc(),
        arrival,
        100.0,
        Volume::TotalOnly(Qty::from_f64(1.0)),
    );
    let out = tick(&mut intel, arrival, None);
    assert!(out.fired.is_empty());
    let poll = ids_for(&out, Venue::Binance);
    assert_eq!(poll.len(), 1);

    // A mark of 110 arrives while the live kline is 1 s old: it must not count.
    snapshots_ok(
        &mut intel,
        Venue::Binance,
        poll[0],
        arrival + 1_000,
        vec![snap(btc(), arrival + 1_000, 110.0)],
    );
    assert!(tick(&mut intel, arrival + 1_300, None).fired.is_empty());
    assert_eq!(
        intel.alerts.status(rule, ms(arrival + 1_300)),
        Some(RuleStatus::Armed),
        "the mark was not observed, so the rule is still below"
    );

    // A thin market's klines can be 90 s apart. The live kline is still within
    // the 120 s hold at each of these polls, so the mark stays out and the
    // source does not flip.
    for at in [arrival + 30_000, arrival + 60_000, arrival + 90_000] {
        assert!(poll_mark(&mut intel, at, 110.0).is_empty(), "held at {at}");
    }
    assert_eq!(
        intel.alerts.status(rule, ms(arrival + 90_300)),
        Some(RuleStatus::Armed),
    );

    // At 150 s the live kline is past the hold, so the mark is observed. The
    // source changed, so the rule is re-baselined and this step does not fire.
    assert!(poll_mark(&mut intel, arrival + 150_000, 110.0).is_empty());
    assert_eq!(
        intel.alerts.status(rule, ms(arrival + 150_300)),
        Some(RuleStatus::Triggered),
        "the mark was observed once the hold had passed"
    );

    // With the mark as the source, a later cross fires as usual.
    assert!(poll_mark(&mut intel, arrival + 180_000, 100.0).is_empty());
    let fired = poll_mark(&mut intel, arrival + 210_000, 110.0);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].rule_id, rule);
}

/// One Binance poll for the BTC mark at `at`, answered with `price`.
fn poll_mark(intel: &mut MarketIntel, at: u64, price: f64) -> Vec<MetricAlertEntry> {
    let out = tick(intel, at, None);
    let poll = ids_for(&out, Venue::Binance);
    assert_eq!(poll.len(), 1, "one Binance poll at {at}");
    snapshots_ok(
        intel,
        Venue::Binance,
        poll[0],
        at + 100,
        vec![snap(btc(), at, price)],
    );
    tick(intel, at + 300, None).fired
}

#[test]
fn switching_price_source_cannot_fire_a_cross() {
    let scratch = Scratch::new("source-switch");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::CrossesAbove,
        "105",
    );

    let poll = ids_for(&tick(&mut intel, T0, None), Venue::Binance);
    snapshots_ok(
        &mut intel,
        Venue::Binance,
        poll[0],
        T0 + 100,
        vec![snap(btc(), T0 + 100, 100.0)],
    );
    assert!(tick(&mut intel, T0 + 1_000, None).fired.is_empty());

    // The live price jumps across 105 on a new source. That step is a source
    // change, not a move, so it must not fire.
    let live_at = T0 + 5_000;
    live_minute(
        &mut intel,
        btc(),
        live_at,
        110.0,
        Volume::TotalOnly(Qty::from_f64(1.0)),
    );
    assert!(tick(&mut intel, live_at + 100, None).fired.is_empty());
    assert!(tick(&mut intel, live_at + 1_000, None).fired.is_empty());

    // A genuine cross on the live source still fires.
    live_minute(
        &mut intel,
        btc(),
        T0 + 7_000,
        95.0,
        Volume::TotalOnly(Qty::from_f64(1.0)),
    );
    assert!(tick(&mut intel, T0 + 7_100, None).fired.is_empty());
    live_minute(
        &mut intel,
        btc(),
        T0 + 9_000,
        110.0,
        Volume::TotalOnly(Qty::from_f64(1.0)),
    );
    assert_eq!(tick(&mut intel, T0 + 9_100, None).fired.len(), 1);
}

#[test]
fn kline_without_directional_volume_feeds_bar_volume_but_not_bar_delta() {
    let scratch = Scratch::new("bar-delta");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTimeframe(Timeframe::M1), ms(T0));
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::BarVolume,
        AlertOp::Above,
        "1",
    );
    let volume_rule = price_rule_id(&intel);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::BarDelta,
        AlertOp::Above,
        "0",
    );
    let delta_rule = intel.alerts.rules()[1].id;

    let arrival = T0 + 1_000;
    live_minute(
        &mut intel,
        btc(),
        arrival,
        100.0,
        Volume::TotalOnly(Qty::from_f64(10.0)),
    );
    let _ = tick(&mut intel, arrival, None);

    assert_eq!(
        intel.alerts.status(volume_rule, ms(arrival)),
        Some(RuleStatus::Triggered)
    );
    assert_eq!(
        intel.alerts.status(delta_rule, ms(arrival)),
        Some(RuleStatus::WaitingForData(AlertMetric::BarDelta))
    );

    // A directional kline feeds the delta.
    let later = arrival + 1_000;
    live_minute(
        &mut intel,
        btc(),
        later,
        101.0,
        Volume::BuySell(Qty::from_f64(6.0), Qty::from_f64(4.0)),
    );
    let _ = tick(&mut intel, later, None);
    assert_eq!(
        intel.alerts.status(delta_rule, ms(later)),
        Some(RuleStatus::Triggered)
    );
}

#[test]
fn historical_kline_is_ignored() {
    let scratch = Scratch::new("historical");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::Above,
        "105",
    );
    let rule = price_rule_id(&intel);

    let arrival = T0 + 1_000;
    intel.on_live_kline(
        btc(),
        Timeframe::M1,
        &kline(
            arrival - 10 * MINUTE,
            200.0,
            Volume::TotalOnly(Qty::from_f64(1.0)),
        ),
        ms(arrival),
    );
    let out = tick(&mut intel, arrival, None);

    assert!(out.fired.is_empty());
    assert_eq!(
        intel.alerts.status(rule, ms(arrival)),
        Some(RuleStatus::WaitingForData(AlertMetric::Price))
    );
}

#[test]
fn demo_ignores_live_klines() {
    let scratch = Scratch::new("demo-live");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::Above,
        "105",
    );
    let rule = price_rule_id(&intel);

    let _ = run_tick(&mut intel, T0, None, true);
    live_minute(
        &mut intel,
        btc(),
        T0 + 1_000,
        200.0,
        Volume::TotalOnly(Qty::from_f64(1.0)),
    );
    let out = run_tick(&mut intel, T0 + 1_000, None, true);

    assert!(out.fired.is_empty());
    assert_eq!(
        intel.alerts.status(rule, ms(T0 + 1_000)),
        Some(RuleStatus::WaitingForData(AlertMetric::Price))
    );
}

#[test]
fn closed_bar_feeds_a_bar_only_once() {
    let scratch = Scratch::new("closed-bar");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTimeframe(Timeframe::M5), ms(T0));
    let _ = intel.update(Message::SetFormOp(0, AlertOp::Below), ms(T0));
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::BuyAbsorption,
        AlertOp::Below,
        "0.5",
    );
    let rule = price_rule_id(&intel);

    let bar = T0 - 10 * MINUTE;
    intel.on_closed_bar(btc(), Timeframe::M5, ms(bar), false, false, ms(T0));
    let _ = tick(&mut intel, T0, None);
    assert_eq!(
        intel.alerts.status(rule, ms(T0)),
        Some(RuleStatus::Triggered)
    );

    // The same bar again, with the opposite flag, is not fed.
    intel.on_closed_bar(btc(), Timeframe::M5, ms(bar), true, false, ms(T0 + 1_000));
    let out = tick(&mut intel, T0 + 1_000, None);
    assert!(out.fired.is_empty());
    assert_eq!(
        intel.alerts.status(rule, ms(T0 + 1_000)),
        Some(RuleStatus::Triggered)
    );

    // A newer bar is fed, so the rule no longer holds.
    intel.on_closed_bar(
        btc(),
        Timeframe::M5,
        ms(bar + 5 * MINUTE),
        true,
        false,
        ms(T0 + 2_000),
    );
    let _ = tick(&mut intel, T0 + 2_000, None);
    assert_eq!(
        intel.alerts.status(rule, ms(T0 + 2_000)),
        Some(RuleStatus::Armed)
    );
}

#[test]
fn price_rule_fires_end_to_end_through_snapshots() {
    let scratch = Scratch::new("end-to-end");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::CrossesAbove,
        "105",
    );
    let rule = price_rule_id(&intel);

    let fired = drive_price_cross(&mut intel, T0, btc(), 100.0, 110.0);

    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].rule_id, rule);
    assert_eq!(fired[0].ticker, btc());
    assert!(fired[0].summary.contains("110"), "{}", fired[0].summary);

    let history = intel.alerts.history();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, fired[0].id);
}

// ---------------------------------------------------------------------------
// 3. Liquidations
// ---------------------------------------------------------------------------

#[test]
fn liquidation_feeds_are_wanted_per_venue_by_drawer_and_rule() {
    let scratch = Scratch::new("liq-wanted");
    let mut intel = new_intel(&scratch);

    let _ = tick(&mut intel, T0, None);
    assert!(wanted_venues(&intel).is_empty());
    let _ = tick(&mut intel, T0 + 1_000, Some(DrawerKind::Alerts));
    assert!(wanted_venues(&intel).is_empty());

    // The scan wants every enabled venue with a liquidation feed, not Hyperliquid.
    let _ = tick(&mut intel, T0 + 2_000, MS_DRAWER);
    assert_eq!(
        wanted_venues(&intel),
        vec![Venue::Binance, Venue::Bybit, Venue::Okex]
    );

    // Toggling Bybit leaves Binance's feed and its state alone.
    let _ = intel.update(connected(Venue::Binance, T0 - 3_600_000), ms(T0 + 2_500));
    let _ = intel.update(Message::ToggleVenue(Venue::Bybit), ms(T0 + 3_000));
    let _ = tick(&mut intel, T0 + 3_000, MS_DRAWER);
    assert_eq!(wanted_venues(&intel), vec![Venue::Binance, Venue::Okex]);
    assert!(intel.liquidations[&Venue::Binance].connected);

    let _ = intel.update(Message::ToggleVenue(Venue::Bybit), ms(T0 + 4_000));
    let _ = tick(&mut intel, T0 + 4_000, MS_DRAWER);
    assert_eq!(wanted_venues(&intel).len(), 3);
    assert!(!intel.liquidations[&Venue::Bybit].connected, "fresh feed");

    let _ = tick(&mut intel, T0 + 5_000, None);
    assert!(wanted_venues(&intel).is_empty());

    // A rule on a Bybit ticker wants only Bybit.
    let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
    let id = add_rule(
        &mut intel,
        T0 + 6_000,
        bybit,
        AlertMetric::LiquidationUsd1h,
        AlertOp::Above,
        "1000",
    )
    .expect("liquidation rule added");
    let _ = tick(&mut intel, T0 + 7_000, Some(DrawerKind::Alerts));
    assert_eq!(wanted_venues(&intel), vec![Venue::Bybit]);

    let _ = intel.update(Message::SetEnabled(id, false), ms(T0 + 8_000));
    let _ = tick(&mut intel, T0 + 9_000, Some(DrawerKind::Alerts));
    assert!(wanted_venues(&intel).is_empty());

    let _ = intel.update(Message::SetEnabled(id, true), ms(T0 + 10_000));
    let _ = tick(&mut intel, T0 + 11_000, Some(DrawerKind::Alerts));
    assert_eq!(wanted_venues(&intel), vec![Venue::Bybit]);

    // Demo never listens.
    let _ = run_tick(&mut intel, T0 + 12_000, Some(DrawerKind::Alerts), true);
    assert!(wanted_venues(&intel).is_empty());
}

#[test]
fn connected_sets_coverage_and_disconnected_clears_it() {
    let scratch = Scratch::new("liq-coverage");
    let mut intel = new_intel(&scratch);
    // The scanner only values tickers it has a snapshot for.
    let polled = tick(&mut intel, T0, MS_DRAWER);
    answer_snapshots(
        &mut intel,
        &polled,
        T0 + 100,
        &[snap(btc(), T0 + 100, 100.0)],
    );

    assert_eq!(scan_liquidation(&intel, T0), None, "no feed, no value");

    let _ = intel.update(connected(Venue::Binance, T0 - 2 * 3_600_000), ms(T0));
    assert_eq!(
        scan_liquidation(&intel, T0),
        Some(0.0),
        "covered, nothing seen"
    );

    let event = Liquidation {
        ticker: btc(),
        time: ms(T0 - 30 * MINUTE),
        side: LiquidatedSide::Long,
        price: 100.0,
        notional_usd: 1_000.0,
    };
    let _ = intel.update(
        Message::Liquidation(Venue::Binance, LiquidationEvent::Liquidations(vec![event])),
        ms(T0 + 1_000),
    );
    assert_eq!(scan_liquidation(&intel, T0 + 1_000), Some(1_000.0));

    let _ = intel.update(
        Message::Liquidation(
            Venue::Binance,
            LiquidationEvent::Disconnected("reset".to_owned()),
        ),
        ms(T0 + 2_000),
    );
    let binance = &intel.liquidations[&Venue::Binance];
    assert_eq!(binance.error.as_deref(), Some("reset"));
    assert!(!binance.connected);
    assert_eq!(scan_liquidation(&intel, T0 + 2_000), None);

    // Connected is ignored once nothing wants the feed.
    let _ = tick(&mut intel, T0 + 3_000, None);
    let _ = intel.update(
        connected(Venue::Binance, T0 - 2 * 3_600_000),
        ms(T0 + 3_000),
    );
    assert_eq!(scan_liquidation(&intel, T0 + 3_000), None);
}

#[test]
fn one_venue_disconnecting_leaves_the_others_totals() {
    let scratch = Scratch::new("liq-venues");
    let mut intel = new_intel(&scratch);
    let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
    let polled = tick(&mut intel, T0, MS_DRAWER);
    answer_snapshots(
        &mut intel,
        &polled,
        T0 + 100,
        &[snap(btc(), T0 + 100, 100.0), snap(bybit, T0 + 100, 100.0)],
    );
    let _ = intel.update(connected(Venue::Binance, T0 - 2 * 3_600_000), ms(T0));
    let _ = intel.update(connected(Venue::Bybit, T0 - 2 * 3_600_000), ms(T0));

    let event = |ticker: Ticker| Liquidation {
        ticker,
        time: ms(T0 - 30 * MINUTE),
        side: LiquidatedSide::Short,
        price: 100.0,
        notional_usd: 1_000.0,
    };
    let _ = intel.update(
        Message::Liquidation(
            Venue::Binance,
            LiquidationEvent::Liquidations(vec![event(btc())]),
        ),
        ms(T0 + 1_000),
    );
    let _ = intel.update(
        Message::Liquidation(
            Venue::Bybit,
            LiquidationEvent::Liquidations(vec![event(bybit)]),
        ),
        ms(T0 + 1_000),
    );
    assert_eq!(liquidation_usd(&intel, btc(), T0 + 1_000), Some(1_000.0));
    assert_eq!(liquidation_usd(&intel, bybit, T0 + 1_000), Some(1_000.0));

    let _ = intel.update(
        Message::Liquidation(
            Venue::Bybit,
            LiquidationEvent::Disconnected("socket closed".to_owned()),
        ),
        ms(T0 + 2_000),
    );
    assert_eq!(liquidation_usd(&intel, btc(), T0 + 2_000), Some(1_000.0));
    assert_eq!(liquidation_usd(&intel, bybit, T0 + 2_000), None);
    assert_eq!(
        intel.liquidations[&Venue::Bybit].error.as_deref(),
        Some("socket closed")
    );
}

#[test]
fn a_late_event_from_an_unwanted_venue_is_ignored() {
    let scratch = Scratch::new("liq-late");
    let mut intel = new_intel(&scratch);
    let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
    let polled = tick(&mut intel, T0, MS_DRAWER);
    answer_snapshots(
        &mut intel,
        &polled,
        T0 + 100,
        &[snap(bybit, T0 + 100, 100.0)],
    );

    // The drawer closes, so Bybit's feed is dropped.
    let _ = tick(&mut intel, T0 + 1_000, None);
    assert!(!intel.liquidations.contains_key(&Venue::Bybit));

    let late = Liquidation {
        ticker: bybit,
        time: ms(T0 + 500),
        side: LiquidatedSide::Long,
        price: 100.0,
        notional_usd: 5_000.0,
    };
    let _ = intel.update(
        Message::Liquidation(Venue::Bybit, LiquidationEvent::Liquidations(vec![late])),
        ms(T0 + 1_100),
    );
    let _ = intel.update(connected(Venue::Bybit, T0 - 2 * 3_600_000), ms(T0 + 1_200));
    assert!(!intel.liquidations.contains_key(&Venue::Bybit));

    // Wanted again: the late event was never counted.
    let _ = tick(&mut intel, T0 + 2_000, MS_DRAWER);
    let _ = intel.update(connected(Venue::Bybit, T0 - 2 * 3_600_000), ms(T0 + 2_100));
    assert_eq!(liquidation_usd(&intel, bybit, T0 + 2_100), Some(0.0));
}

fn btc_liquidation(time: u64, notional_usd: f64) -> Liquidation {
    Liquidation {
        ticker: btc(),
        time: ms(time),
        side: LiquidatedSide::Long,
        price: 100.0,
        notional_usd,
    }
}

/// A BTC liquidation feed that is connected and has a BTC row, so the scan
/// reads 0 until an event is counted.
fn covered_btc_feed(intel: &mut MarketIntel) {
    let polled = tick(intel, T0, MS_DRAWER);
    answer_snapshots(intel, &polled, T0 + 100, &[snap(btc(), T0 + 100, 100.0)]);
    let _ = intel.update(connected(Venue::Binance, T0 - 2 * 3_600_000), ms(T0));
}

/// Ten BTC liquidations of 100, 200 ... 1000 USD, all at `time`.
fn ten_liquidations(time: u64) -> (Vec<Liquidation>, f64) {
    let events: Vec<Liquidation> = (1..=10)
        .map(|i| btc_liquidation(time, 100.0 * f64::from(i)))
        .collect();
    let total = events.iter().map(|event| event.notional_usd).sum();
    (events, total)
}

#[test]
fn live_liquidations_200_ms_ahead_of_a_slow_clock_are_kept() {
    let scratch = Scratch::new("liq-clock-200");
    let mut intel = new_intel(&scratch);
    covered_btc_feed(&mut intel);

    let (events, total) = ten_liquidations(T0 + 200);
    let _ = intel.update(
        Message::Liquidation(Venue::Binance, LiquidationEvent::Liquidations(events)),
        ms(T0),
    );
    assert_eq!(scan_liquidation(&intel, T0), Some(total));
    assert_eq!(intel.clock[&Venue::Binance].max_ahead_ms, 200);
}

#[test]
fn live_liquidations_4_min_ahead_of_a_slow_clock_are_kept() {
    let scratch = Scratch::new("liq-clock-4min");
    let mut intel = new_intel(&scratch);
    covered_btc_feed(&mut intel);

    let (events, total) = ten_liquidations(T0 + 4 * MINUTE);
    let _ = intel.update(
        Message::Liquidation(Venue::Binance, LiquidationEvent::Liquidations(events)),
        ms(T0),
    );
    assert_eq!(scan_liquidation(&intel, T0), Some(total));
}

#[test]
fn live_liquidations_10_min_ahead_are_dropped_and_counted() {
    let scratch = Scratch::new("liq-clock-10min");
    let mut intel = new_intel(&scratch);
    covered_btc_feed(&mut intel);

    let (events, _) = ten_liquidations(T0 + 10 * MINUTE);
    let _ = intel.update(
        Message::Liquidation(Venue::Binance, LiquidationEvent::Liquidations(events)),
        ms(T0),
    );
    assert_eq!(scan_liquidation(&intel, T0), Some(0.0));
    assert_eq!(intel.clock[&Venue::Binance].dropped, 10);
}

#[test]
fn clamped_liquidations_keep_the_one_hour_window_of_their_newest_event() {
    let scratch = Scratch::new("liq-clock-window");
    let mut intel = new_intel(&scratch);
    covered_btc_feed(&mut intel);

    let events = vec![
        btc_liquidation(T0 + 100, 1_000.0),
        btc_liquidation(T0 - 30 * MINUTE, 2_000.0),
        btc_liquidation(T0 - 70 * MINUTE, 4_000.0),
    ];
    let _ = intel.update(
        Message::Liquidation(Venue::Binance, LiquidationEvent::Liquidations(events)),
        ms(T0),
    );
    // The clamped event is the newest; the one 70 min back is outside its hour.
    assert_eq!(scan_liquidation(&intel, T0), Some(3_000.0));
}

#[test]
fn replay_liquidation_1_ms_ahead_is_still_dropped() {
    let scratch = Scratch::new("liq-replay-strict");
    let mut intel = new_intel(&scratch);
    covered_btc_feed(&mut intel);

    intel
        .scanner
        .ingest_liquidation_as_of(btc_liquidation(T0 + 1, 1_000.0), ms(T0));
    assert_eq!(scan_liquidation(&intel, T0), Some(0.0));
}

#[test]
fn the_footer_notes_a_slow_clock_only_above_one_second() {
    let scratch = Scratch::new("clock-note");
    let mut intel = new_intel(&scratch);
    assert_eq!(intel.clock_note(), None);

    intel.clock.insert(
        Venue::Binance,
        ClockAhead {
            max_ahead_ms: 800,
            ..Default::default()
        },
    );
    assert_eq!(intel.clock_note(), None);

    intel.clock.insert(
        Venue::Binance,
        ClockAhead {
            max_ahead_ms: 4_000,
            ..Default::default()
        },
    );
    assert_eq!(
        intel.clock_note().as_deref(),
        Some("PC clock is about 4 s slow")
    );
}

#[test]
fn scan_liquidation_note_lists_wanted_venues_and_clips_errors() {
    let scratch = Scratch::new("liq-note");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::ToggleVenue(Venue::Hyperliquid), ms(T0));
    assert_eq!(
        intel.liquidation_note(),
        None,
        "nothing wanted, nothing said"
    );

    let _ = intel.update(Message::ToggleVenue(Venue::Hyperliquid), ms(T0 + 50));
    let _ = tick(&mut intel, T0, MS_DRAWER);
    let _ = intel.update(connected(Venue::Binance, T0 - 3_600_000), ms(T0 + 100));
    let long_error = "x".repeat(300);
    let _ = intel.update(
        Message::Liquidation(
            Venue::Okex,
            LiquidationEvent::Disconnected(long_error.clone()),
        ),
        ms(T0 + 200),
    );

    let note = intel.liquidation_note().expect("note while wanted");
    assert!(
        note.contains("Binance live (largest per symbol per second)"),
        "{note}"
    );
    assert!(note.contains("OKX disconnected: xxx"), "{note}");
    assert!(!note.contains("(partial feed)"), "{note}");
    assert!(
        note.contains("Bybit connecting (valued at bankruptcy price)"),
        "{note}"
    );
    assert!(note.contains("Hyperliquid has none."), "{note}");
    assert!(note.contains("lower bounds"), "{note}");
    assert!(!note.contains(&long_error), "{note}");
    assert!(note.len() < 400, "{note}");

    // With no feed wanted, only Hyperliquid is said, and nothing once it is off.
    let _ = tick(&mut intel, T0 + 300, None);
    assert_eq!(
        intel.liquidation_note().as_deref(),
        Some("Liquidations: Hyperliquid has none.")
    );
    let _ = intel.update(Message::ToggleVenue(Venue::Hyperliquid), ms(T0 + 400));
    assert_eq!(intel.liquidation_note(), None);
}

#[test]
fn heat_is_a_single_hue_scale_that_stays_in_range() {
    use view::heat_alpha;
    let range = (0.40, 0.60);
    assert!((heat_alpha(0.40, range) - 0.08).abs() < 1e-6);
    assert!((heat_alpha(0.60, range) - 0.40).abs() < 1e-6);
    assert!(heat_alpha(0.50, range) > 0.08 && heat_alpha(0.50, range) < 0.40);
    // A flat surface has no spread, so every cell takes the middle.
    let flat = heat_alpha(0.50, (0.50, 0.50));
    assert!((flat - 0.24).abs() < 1e-6, "{flat}");
}

// ---------------------------------------------------------------------------
// 4. Persistence
// ---------------------------------------------------------------------------

#[test]
fn rules_survive_a_reload() {
    let scratch = Scratch::new("reload");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::CrossesAbove,
        "100",
    );

    let saves = save_requests(&tick(&mut intel, T0 + 2_000, None));
    assert_eq!(saves.len(), 1);
    let (seq, json) = &saves[0];
    intel
        .store
        .writer()
        .write(*seq, json)
        .expect("write alerts");
    let _ = intel.update(
        Message::Saved {
            seq: *seq,
            result: Ok(()),
        },
        ms(T0 + 2_100),
    );

    let reloaded = new_intel(&scratch);
    assert_eq!(reloaded.load_error(), None);
    let rules = reloaded.alerts.rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].ticker, btc());
    assert_eq!(rules[0].conditions[0].metric, AlertMetric::Price);
    assert_eq!(rules[0].conditions[0].op, AlertOp::CrossesAbove);
    assert_eq!(rules[0].conditions[0].threshold, 100.0);
    assert_eq!(rules[0].cooldown_ms, 5 * MINUTE);
}

#[test]
fn corrupt_file_is_kept_as_a_backup_with_identical_bytes_and_reported() {
    let scratch = Scratch::new("corrupt");
    let bytes = b"{\"version\": 1, \"rules\": [ this is not json \xff".to_vec();
    std::fs::write(scratch.file(), &bytes).expect("seed corrupt file");

    let intel = new_intel(&scratch);

    let error = intel.load_error().expect("load error is reported");
    assert!(error.contains("unreadable"), "{error}");
    assert!(
        error.contains(&scratch.backup().display().to_string()),
        "{error}"
    );
    assert_eq!(
        std::fs::read(scratch.backup()).expect("backup exists"),
        bytes
    );
    assert!(!scratch.file().exists(), "corrupt file was moved aside");
    assert!(intel.alerts.rules().is_empty());
}

#[test]
fn invalid_rules_are_dropped_and_the_original_is_copied_aside() {
    let scratch = Scratch::new("partial");
    let mut seed = new_intel(&scratch);
    add_rule(
        &mut seed,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::Above,
        "100",
    );

    let mut value = serde_json::to_value(seed.alerts.to_store()).expect("serialise store");
    let mut invalid = value["rules"][0].clone();
    invalid["id"] = serde_json::json!(2);
    invalid["cooldown_ms"] = serde_json::json!(MAX_METRIC_ALERT_COOLDOWN_MS + 1);
    value["rules"]
        .as_array_mut()
        .expect("rules array")
        .push(invalid);
    let bytes = serde_json::to_vec(&value).expect("encode");
    std::fs::write(scratch.file(), &bytes).expect("seed file");

    let intel = new_intel(&scratch);

    assert_eq!(intel.alerts.rules().len(), 1);
    let error = intel.load_error().expect("load error is reported");
    assert!(error.starts_with("1 invalid alert rules"), "{error}");
    assert_eq!(std::fs::read(scratch.backup()).expect("copy exists"), bytes);
    assert!(scratch.file().exists(), "original is left in place");
}

#[test]
fn saves_wait_for_the_debounce_and_are_not_issued_during_a_write() {
    let scratch = Scratch::new("debounce");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::Above,
        "100",
    );

    assert!(save_requests(&tick(&mut intel, T0 + 1_999, None)).is_empty());
    let first = save_requests(&tick(&mut intel, T0 + 2_300, None));
    assert_eq!(first.len(), 1);

    add_rule(
        &mut intel,
        T0 + 2_100,
        btc(),
        AlertMetric::Price,
        AlertOp::Below,
        "50",
    );
    assert!(
        save_requests(&tick(&mut intel, T0 + 10_000, None)).is_empty(),
        "no second write while the first is in flight"
    );

    let _ = intel.update(
        Message::Saved {
            seq: first[0].0,
            result: Ok(()),
        },
        ms(T0 + 10_000),
    );
    let second = save_requests(&tick(&mut intel, T0 + 10_300, None));
    assert_eq!(second.len(), 1);
    assert!(second[0].0 > first[0].0);
}

#[test]
fn writes_with_an_older_sequence_are_dropped() {
    let scratch = Scratch::new("sequence");
    let intel = new_intel(&scratch);
    let writer = intel.store.writer();

    writer.write(5, "{\"v\":5}").expect("write 5");
    writer
        .write(3, "{\"v\":3}")
        .expect("older write is accepted but dropped");
    assert_eq!(
        std::fs::read_to_string(scratch.file()).expect("read"),
        "{\"v\":5}"
    );

    writer.write(6, "{\"v\":6}").expect("write 6");
    assert_eq!(
        std::fs::read_to_string(scratch.file()).expect("read"),
        "{\"v\":6}"
    );
}

#[test]
fn flush_writes_pending_changes_and_is_a_no_op_when_clean() {
    let scratch = Scratch::new("flush");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::Above,
        "100",
    );
    assert!(!scratch.file().exists());

    intel.flush();
    let bytes = std::fs::read(scratch.file()).expect("flush wrote the file");
    let store: MetricAlertStore = serde_json::from_slice(&bytes).expect("valid store");
    assert_eq!(store.rules.len(), 1);

    std::fs::remove_file(scratch.file()).expect("remove");
    intel.flush();
    assert!(!scratch.file().exists(), "clean state writes nothing");
}

#[test]
fn unmuted_fire_marks_the_store_dirty() {
    let scratch = Scratch::new("unmuted-save");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::CrossesAbove,
        "105",
    );
    settle(&mut intel, T0 + 2_000);

    let base = T0 + 32_000;
    assert_eq!(
        drive_price_cross(&mut intel, base, btc(), 100.0, 110.0).len(),
        1
    );
    assert_eq!(
        save_requests(&tick(&mut intel, base + 33_000, None)).len(),
        1
    );
}

#[test]
fn muted_fire_is_recorded_in_history_and_saved() {
    let scratch = Scratch::new("muted-save");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::Price,
        AlertOp::CrossesAbove,
        "105",
    );
    let rule = price_rule_id(&intel);
    let _ = intel.update(Message::SetMuted(rule, true), ms(T0));
    settle(&mut intel, T0 + 2_000);

    let base = T0 + 32_000;
    let fired = drive_price_cross(&mut intel, base, btc(), 100.0, 110.0);
    assert!(fired.is_empty(), "muted fires are not returned");
    assert_eq!(intel.alerts.history().len(), 1, "but they are recorded");

    // The history changed, so it must reach disk.
    let saves = save_requests(&tick(&mut intel, base + 33_000, None));
    assert_eq!(saves.len(), 1, "a muted fire marks the store dirty");
}

// ---------------------------------------------------------------------------
// 5. Form
// ---------------------------------------------------------------------------

#[test]
fn invalid_threshold_is_refused_with_a_message() {
    let scratch = Scratch::new("form-threshold");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTicker(btc()), ms(T0));

    for bad in ["abc", "", "inf", "NaN"] {
        let _ = intel.update(Message::SetFormThreshold(0, bad.to_owned()), ms(T0));
        let _ = intel.update(Message::AddRule, ms(T0));
        assert_eq!(
            intel.form.error.as_deref(),
            Some("Enter a number for Price"),
            "threshold {bad:?}"
        );
    }
    assert!(intel.alerts.rules().is_empty());
}

#[test]
fn rule_without_a_ticker_is_refused() {
    let scratch = Scratch::new("form-ticker");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormThreshold(0, "100".to_owned()), ms(T0));
    let _ = intel.update(Message::AddRule, ms(T0));

    assert_eq!(intel.form.error.as_deref(), Some("Choose a ticker first"));
    assert!(intel.alerts.rules().is_empty());
}

#[test]
fn bad_cooldown_is_refused() {
    let scratch = Scratch::new("form-cooldown");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTicker(btc()), ms(T0));
    let _ = intel.update(Message::SetFormThreshold(0, "100".to_owned()), ms(T0));

    let _ = intel.update(Message::SetFormCooldown("soon".to_owned()), ms(T0));
    let _ = intel.update(Message::AddRule, ms(T0));
    assert_eq!(
        intel.form.error.as_deref(),
        Some("Cooldown must be a whole number of minutes")
    );

    // Seven days plus one minute is over the limit.
    let _ = intel.update(Message::SetFormCooldown("10081".to_owned()), ms(T0));
    let _ = intel.update(Message::AddRule, ms(T0));
    assert!(intel.form.error.is_some());
    assert!(intel.alerts.rules().is_empty());
}

#[test]
fn valid_rule_is_added_and_clears_the_error() {
    let scratch = Scratch::new("form-valid");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::AddRule, ms(T0));
    assert!(intel.form.error.is_some());

    let _ = intel.update(Message::AlertFromRow(btc()), ms(T0));
    let _ = intel.update(Message::SetFormThreshold(0, " 100.5 ".to_owned()), ms(T0));
    let _ = intel.update(Message::AddRule, ms(T0));

    assert_eq!(intel.form.error, None);
    let rules = intel.alerts.rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].ticker, btc());
    assert_eq!(rules[0].timeframe, None);
    assert_eq!(rules[0].conditions[0].threshold, 100.5);
    assert_eq!(rules[0].cooldown_ms, 5 * MINUTE);
}

#[test]
fn bar_metric_sets_the_rule_timeframe() {
    let scratch = Scratch::new("form-bar");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTicker(btc()), ms(T0));
    let _ = intel.update(Message::SetFormMetric(0, AlertMetric::BarVolume), ms(T0));
    let _ = intel.update(Message::SetFormTimeframe(Timeframe::M15), ms(T0));
    let _ = intel.update(Message::SetFormThreshold(0, "10".to_owned()), ms(T0));
    let _ = intel.update(Message::AddRule, ms(T0));

    let rules = intel.alerts.rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].timeframe, Some(Timeframe::M15));
    assert!(rules[0].conditions[0].metric.is_bar_metric());
}

#[test]
fn remove_condition_keeps_at_least_one() {
    let scratch = Scratch::new("form-conditions");
    let mut intel = new_intel(&scratch);

    let _ = intel.update(Message::RemoveCondition(0), ms(T0));
    assert_eq!(intel.form.conditions.len(), 1);

    for _ in 0..10 {
        let _ = intel.update(Message::AddCondition, ms(T0));
    }
    assert_eq!(
        intel.form.conditions.len(),
        data::alerts::MAX_METRIC_ALERT_CONDITIONS
    );

    let _ = intel.update(Message::RemoveCondition(0), ms(T0));
    let _ = intel.update(Message::RemoveCondition(99), ms(T0));
    assert_eq!(intel.form.conditions.len(), 3);

    let _ = intel.update(Message::RemoveCondition(0), ms(T0));
    let _ = intel.update(Message::RemoveCondition(0), ms(T0));
    let _ = intel.update(Message::RemoveCondition(0), ms(T0));
    assert_eq!(intel.form.conditions.len(), 1);
}

/// The form error after adding a rule on `ticker` for `metric`, or `None` when it was added.
fn form_error_for(ticker: Ticker, metric: AlertMetric) -> (MarketIntel, Option<String>) {
    let scratch = Scratch::new("form-gap");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTicker(ticker), ms(T0));
    let _ = intel.update(Message::SetFormMetric(0, metric), ms(T0));
    let _ = intel.update(Message::SetFormThreshold(0, "1".to_owned()), ms(T0));
    let _ = intel.update(Message::AddRule, ms(T0));
    let error = intel.form.error.clone();
    (intel, error)
}

#[test]
fn conditions_that_can_never_get_data_are_refused_with_the_metric_and_venue() {
    use AlertMetric::*;
    let cases = [
        (Exchange::BinanceLinear, OpenInterestChange1h, true),
        (Exchange::BinanceInverse, OpenInterestChange1h, false),
        (Exchange::BybitLinear, OpenInterestChange1h, true),
        (Exchange::OkexLinear, SpreadBps, false),
        (Exchange::HyperliquidLinear, BookImbalance, false),
        (Exchange::BybitLinear, SpreadBps, true),
        (Exchange::BinanceLinear, LiquidationUsd1h, true),
        (Exchange::BybitLinear, LiquidationUsd1h, true),
        (Exchange::OkexLinear, LiquidationUsd1h, true),
        (Exchange::HyperliquidLinear, LiquidationUsd1h, false),
        (Exchange::BinanceSpot, LiquidationUsd1h, false),
        (Exchange::BybitInverse, LiquidationUsd1h, false),
        (Exchange::BinanceSpot, FundingRate8h, false),
        (Exchange::BybitInverse, Premium, false),
        (Exchange::MexcLinear, FundingRate8h, false),
        (Exchange::HyperliquidLinear, FundingRate8h, true),
        (Exchange::BinanceSpot, Price, true),
        (Exchange::BinanceInverse, Price, true),
        (Exchange::MexcSpot, Price, true),
        (Exchange::BybitSpot, RelativeVolume, true),
        (Exchange::BinanceLinear, RelativeVolume, true),
    ];
    for (exchange, metric, allowed) in cases {
        let ticker = Ticker::new("BTCUSDT", exchange);
        let (intel, error) = form_error_for(ticker, metric);
        if allowed {
            assert_eq!(error, None, "{metric:?} on {exchange}");
            assert_eq!(intel.alerts.rules().len(), 1, "{metric:?} on {exchange}");
        } else {
            let error = error.unwrap_or_else(|| panic!("{metric:?} on {exchange} was accepted"));
            assert!(error.contains(metric.label()), "{error}");
            assert!(error.contains(&exchange.venue().to_string()), "{error}");
            assert!(intel.alerts.rules().is_empty());
        }
    }
}

#[test]
fn price_on_an_unpolled_market_says_it_needs_an_open_chart() {
    for (exchange, needs_chart) in [
        (Exchange::BinanceSpot, true),
        (Exchange::BinanceLinear, false),
    ] {
        let scratch = Scratch::new("price-status");
        let mut intel = new_intel(&scratch);
        add_rule(
            &mut intel,
            T0,
            Ticker::new("BTCUSDT", exchange),
            AlertMetric::Price,
            AlertOp::Above,
            "105",
        );
        let rule = &intel.alerts.rules()[0];
        let text = view::status_text(rule, intel.alerts.status(rule.id, ms(T0)));
        assert_eq!(text.contains("needs an open chart"), needs_chart, "{text}");
    }
}

#[test]
fn snapshot_dated_after_arrival_is_clamped_to_arrival() {
    let scratch = Scratch::new("future-snapshot");
    let mut intel = new_intel(&scratch);
    let out = tick(&mut intel, T0, MS_DRAWER);
    let id = ids_for(&out, Venue::Binance);
    assert_eq!(id.len(), 1);

    // The local clock is an hour behind the venue's timestamp.
    let future = T0 + 3_600_000;
    snapshots_ok(
        &mut intel,
        Venue::Binance,
        id[0],
        T0 + 1_000,
        vec![snap(btc(), future, 100.0)],
    );
    assert_eq!(
        intel.scanner.latest(&btc()).map(|snap| snap.time),
        Some(ms(T0 + 1_000)),
    );
}

/// A one-minute series with one directional bar per `open` time.
fn directional_series(opens: &[u64]) -> KlineSeries {
    let info = TickerInfo::new(btc(), 0.1, 0.001, None);
    let basis = Basis::Time(Timeframe::M1);
    let mut series = KlineSeries::new_with_basis(
        info,
        SeriesColor::default(),
        basis,
        PriceStep::from(info.min_ticksize),
    );
    let bars: Vec<Kline> = opens
        .iter()
        .map(|open| {
            Kline::new(
                ms(*open),
                100.0,
                101.0,
                99.0,
                100.0,
                Volume::BuySell(Qty::from_f64(6.0), Qty::from_f64(4.0)),
                info.min_ticksize,
            )
        })
        .collect();
    series.insert_klines(&bars, basis);
    series
}

#[test]
fn newest_bar_is_judged_only_three_seconds_after_its_close() {
    let scratch = Scratch::new("absorption-settle");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTimeframe(Timeframe::M1), ms(T0));
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::BuyAbsorption,
        AlertOp::Below,
        "0.5",
    );
    let rule = price_rule_id(&intel);
    let open = T0 - 10 * MINUTE;
    let close = open + MINUTE;
    let series = directional_series(&[open]);

    // The bar has closed but is the newest and has not settled: not judged yet.
    intel.on_chart_series(btc(), Timeframe::M1, &series, ms(close + 1_000));
    assert_eq!(
        intel.alerts.status(rule, ms(close + 1_000)),
        Some(RuleStatus::WaitingForData(AlertMetric::BuyAbsorption)),
    );

    // Settled: judged now, and the absence of absorption feeds 0.
    intel.on_chart_series(btc(), Timeframe::M1, &series, ms(close + 3_000));
    let _ = tick(&mut intel, close + 3_000, None);
    assert_eq!(
        intel.alerts.status(rule, ms(close + 3_000)),
        Some(RuleStatus::Triggered),
    );
}

#[test]
fn bar_with_a_newer_bar_is_judged_without_waiting() {
    let scratch = Scratch::new("absorption-newer");
    let mut intel = new_intel(&scratch);
    let _ = intel.update(Message::SetFormTimeframe(Timeframe::M1), ms(T0));
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::BuyAbsorption,
        AlertOp::Below,
        "0.5",
    );
    let rule = price_rule_id(&intel);
    let open = T0 - 10 * MINUTE;
    let close = open + MINUTE;
    // The newer bar is still forming at `now`, but it proves the first one closed.
    let series = directional_series(&[open, open + MINUTE]);

    intel.on_chart_series(btc(), Timeframe::M1, &series, ms(close + 1_000));
    let _ = tick(&mut intel, close + 1_000, None);
    assert_eq!(
        intel.alerts.status(rule, ms(close + 1_000)),
        Some(RuleStatus::Triggered),
    );
}

#[test]
fn relative_volume_is_dated_by_the_bar_it_is_computed_from() {
    const HOUR: u64 = 3_600_000;
    let scratch = Scratch::new("relvol-dating");
    let mut intel = new_intel(&scratch);
    add_rule(
        &mut intel,
        T0,
        btc(),
        AlertMetric::RelativeVolume,
        AlertOp::Above,
        "2",
    );
    let rule = price_rule_id(&intel);

    // 20 hourly bars at volume 10, then one at 30: the newest closes at T0.
    let info = TickerInfo::new(btc(), 0.1, 0.001, None);
    let bars: Vec<Kline> = (0..21u64)
        .map(|i| {
            let volume = if i == 20 { 30.0 } else { 10.0 };
            Kline::new(
                ms(T0 - (21 - i) * HOUR),
                100.0,
                100.0,
                100.0,
                100.0,
                Volume::TotalOnly(Qty::from_f64(volume)),
                info.min_ticksize,
            )
        })
        .collect();
    intel
        .scanner
        .ingest_bars(btc(), HOUR, &bars, ms(T0 + 5_000));

    let _ = tick(&mut intel, T0 + 5_000, None);
    assert_eq!(
        intel.alerts.status(rule, ms(T0 + 5_000)),
        Some(RuleStatus::Triggered),
        "3x the baseline holds"
    );

    // The observation carries the bar's close time, so it ages with the bar:
    // fresh for two hours (the scanner's limit), then stale once it is gone.
    let _ = tick(&mut intel, T0 + 2 * HOUR, None);
    assert_eq!(
        intel.alerts.status(rule, ms(T0 + 2 * HOUR)),
        Some(RuleStatus::Triggered),
    );
    let _ = tick(&mut intel, T0 + 2 * HOUR + 1, None);
    assert_eq!(
        intel.alerts.status(rule, ms(T0 + 2 * HOUR + 1)),
        Some(RuleStatus::Stale(AlertMetric::RelativeVolume)),
    );
}

// ---------------------------------------------------------------------------
// 6. Views
// ---------------------------------------------------------------------------

#[test]
fn drawers_render_in_the_empty_state() {
    let scratch = Scratch::new("views-empty");
    let mut intel = new_intel(&scratch);

    for kind in [
        DrawerKind::Alerts,
        DrawerKind::MarketScan,
        DrawerKind::Options,
    ] {
        let _ = drawer(&intel, kind, None);
        let _ = drawer(&intel, kind, Some(btc()));
    }

    let _ = run_tick(&mut intel, T0, Some(DrawerKind::MarketScan), true);
    let _ = drawer(&intel, DrawerKind::MarketScan, None);
    let _ = run_tick(&mut intel, T0 + 1_000, Some(DrawerKind::Options), true);
    let _ = drawer(&intel, DrawerKind::Options, None);
}

#[test]
fn drawers_render_with_snapshots_quotes_rules_and_history() {
    let scratch = Scratch::new("views-data");
    let mut intel = new_intel(&scratch);
    let base = T0;

    add_rule(
        &mut intel,
        base,
        eth(),
        AlertMetric::Price,
        AlertOp::CrossesAbove,
        "105",
    );
    let _ = intel.update(Message::SetFormTimeframe(Timeframe::M5), ms(base));
    add_rule(
        &mut intel,
        base,
        btc(),
        AlertMetric::BarVolume,
        AlertOp::Above,
        "1",
    );
    add_rule(
        &mut intel,
        base,
        btc(),
        AlertMetric::LiquidationUsd1h,
        AlertOp::Above,
        "1000",
    );

    // One history entry through a real cross on ETH.
    let fired = drive_price_cross(&mut intel, base, eth(), 100.0, 110.0);
    assert_eq!(fired.len(), 1);

    // Market scan data from every venue.
    let scan_at = base + 31_000;
    let out = tick(&mut intel, scan_at, MS_DRAWER);
    let mut snaps = vec![
        snap(btc(), scan_at, 60_000.0),
        snap(eth(), scan_at, 3_000.0),
        snap(
            Ticker::new("BTCUSDT", Exchange::BybitLinear),
            scan_at,
            60_010.0,
        ),
    ];
    for snapshot in &mut snaps {
        snapshot.funding_rate = Some(0.0001);
        snapshot.funding_interval_hours = Some(8.0);
        snapshot.open_interest_usd = Some(1_000_000.0);
        snapshot.index_price = Some(snapshot.mark_price.unwrap_or(0.0) * 0.999);
        snapshot.bid = Some((snapshot.mark_price.unwrap_or(0.0) - 1.0, 2.0));
        snapshot.ask = Some((snapshot.mark_price.unwrap_or(0.0) + 1.0, 3.0));
    }
    answer_snapshots(&mut intel, &out, scan_at + 100, &snaps);
    let _ = tick(&mut intel, scan_at + 500, MS_DRAWER);
    assert!(intel.report.is_some(), "scan report computed");

    // Option chain with usable spot from the BTC mark.
    let expiry = ms(base + 30 * 86_400_000);
    let mut quotes = Vec::new();
    for strike in [50_000.0, 60_000.0, 70_000.0] {
        for is_call in [true, false] {
            quotes.push(OptionQuote {
                instrument: format!("BTC-{strike}-{is_call}"),
                expiry,
                strike,
                is_call,
                open_interest: 10.0,
                mark_iv: Some(0.5),
                underlying_price: Some(60_000.0),
            });
        }
    }
    let options_out = tick(&mut intel, base + 40_000, Some(DrawerKind::Options));
    let request = option_requests(&options_out);
    assert_eq!(request.len(), 1);
    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: request[0].1,
            result: Ok(quotes),
        },
        ms(base + 40_100),
    );
    let _ = intel.update(Message::SetExpiry(Some(expiry)), ms(base + 40_200));
    assert!(intel.options.gamma.is_some());

    let _ = drawer(&intel, DrawerKind::Alerts, Some(btc()));
    let _ = drawer(&intel, DrawerKind::MarketScan, Some(btc()));
    let _ = drawer(&intel, DrawerKind::Options, None);

    // ETH has no quotes, which takes the other empty branch.
    let _ = intel.update(Message::SetCurrency(Currency::Eth), ms(base + 40_300));
    let _ = drawer(&intel, DrawerKind::Options, None);

    let _ = run_tick(&mut intel, base + 41_000, Some(DrawerKind::Alerts), true);
    let _ = drawer(&intel, DrawerKind::Alerts, None);
}

#[test]
fn options_view_survives_an_extreme_chain() {
    let scratch = Scratch::new("views-extreme");
    let mut intel = new_intel(&scratch);
    let expiry = ms(T0 + 7 * 86_400_000);

    // A single strike with zero open interest and no implied volatility.
    let single = vec![OptionQuote {
        instrument: "BTC-60000-C".to_owned(),
        expiry,
        strike: 60_000.0,
        is_call: true,
        open_interest: 0.0,
        mark_iv: None,
        underlying_price: Some(60_000.0),
    }];
    let out = tick(&mut intel, T0, Some(DrawerKind::Options));
    let request = option_requests(&out);
    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: request[0].1,
            result: Ok(single.clone()),
        },
        ms(T0 + 100),
    );
    assert_eq!(intel.options.expiries, vec![expiry]);
    let _ = drawer(&intel, DrawerKind::Options, None);
    let _ = intel.update(Message::SetExpiry(Some(expiry)), ms(T0 + 200));
    let _ = drawer(&intel, DrawerKind::Options, None);

    // The same chain with a put only, and open interest on it.
    let put_only = vec![OptionQuote {
        is_call: false,
        open_interest: 5.0,
        ..single[0].clone()
    }];
    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: request[0].1,
            result: Ok(put_only),
        },
        ms(T0 + 300),
    );
    let _ = intel.update(Message::SetExpiry(None), ms(T0 + 400));
    let _ = drawer(&intel, DrawerKind::Options, None);
}

#[test]
fn volatility_surface_follows_the_currency() {
    let scratch = Scratch::new("surface-currency");
    let mut intel = new_intel(&scratch);
    let out = tick(&mut intel, T0, Some(DrawerKind::Options));
    let request = option_requests(&out);

    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: request[0].1,
            result: Ok(btc_chain(10.0)),
        },
        ms(T0 + 100),
    );
    let surface = intel.options.surface.as_ref().expect("surface for BTC");
    assert_eq!(surface.rows.len(), 1);
    assert!(
        surface.rows[0].iv[5].is_some(),
        "the 1.00 cell is on the strikes"
    );

    // ETH has no quotes, so there is no surface.
    let _ = intel.update(Message::SetCurrency(Currency::Eth), ms(T0 + 200));
    assert!(intel.options.surface.is_none());

    let _ = intel.update(Message::SetCurrency(Currency::Btc), ms(T0 + 300));
    assert!(intel.options.surface.is_some());
}

#[test]
fn volatility_view_does_not_need_gamma() {
    let scratch = Scratch::new("surface-no-gamma");
    let mut intel = new_intel(&scratch);
    let out = tick(&mut intel, T0, Some(DrawerKind::Options));
    let request = option_requests(&out);

    // Zero open interest leaves no gamma legs, but the quotes still carry IV.
    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: request[0].1,
            result: Ok(btc_chain(0.0)),
        },
        ms(T0 + 100),
    );
    assert!(intel.options.gamma.is_none());
    assert!(intel.options.surface.is_some());

    let _ = intel.update(
        Message::SetOptionsView(OptionsView::Volatility),
        ms(T0 + 200),
    );
    assert_eq!(intel.options.view, OptionsView::Volatility);
    let _ = drawer(&intel, DrawerKind::Options, None);

    let _ = intel.update(Message::SetOptionsView(OptionsView::Gamma), ms(T0 + 300));
    assert_eq!(intel.options.view, OptionsView::Gamma);
    let _ = drawer(&intel, DrawerKind::Options, None);
}

#[test]
fn scan_and_options_render_the_new_states() {
    let scratch = Scratch::new("views-new");
    let mut intel = new_intel(&scratch);

    // Scan with Binance open interest and a liquidation feed in each state.
    let polled = tick(&mut intel, T0, MS_DRAWER);
    answer_snapshots(
        &mut intel,
        &polled,
        T0 + 100,
        &[snap(btc(), T0 + 100, 100.0)],
    );
    let _ = intel.update(connected(Venue::Binance, T0 - 3_600_000), ms(T0 + 200));
    let _ = intel.update(
        Message::Liquidation(Venue::Okex, LiquidationEvent::Disconnected("x".repeat(200))),
        ms(T0 + 300),
    );
    let _ = tick(&mut intel, T0 + 1_000, MS_DRAWER);
    let _ = drawer(&intel, DrawerKind::MarketScan, None);

    // Volatility with a surface, then with spot but no usable surface.
    let out = tick(&mut intel, T0 + 2_000, Some(DrawerKind::Options));
    let request = option_requests(&out);
    let _ = intel.update(
        Message::OptionQuotes {
            currency: Currency::Btc,
            id: request[0].1,
            result: Ok(btc_chain(10.0)),
        },
        ms(T0 + 2_100),
    );
    let _ = intel.update(
        Message::SetOptionsView(OptionsView::Volatility),
        ms(T0 + 2_200),
    );
    let _ = drawer(&intel, DrawerKind::Options, None);
    let _ = intel.update(Message::SetCurrency(Currency::Eth), ms(T0 + 2_300));
    let _ = drawer(&intel, DrawerKind::Options, None);
    let _ = intel.update(Message::SetCurrency(Currency::Btc), ms(T0 + 2_400));
    let _ = intel.update(Message::SetOptionsView(OptionsView::Gamma), ms(T0 + 2_500));
    let _ = drawer(&intel, DrawerKind::Options, None);
}

#[test]
fn each_liquidation_gap_names_its_limit() {
    let hyperliquid =
        data_gap(Exchange::HyperliquidLinear, AlertMetric::LiquidationUsd1h).expect("refused");
    assert!(hyperliquid.contains("per user address"), "{hyperliquid}");

    let spot = data_gap(Exchange::BinanceSpot, AlertMetric::LiquidationUsd1h).expect("refused");
    assert!(spot.contains("Binance, Bybit and OKX"), "{spot}");
}
