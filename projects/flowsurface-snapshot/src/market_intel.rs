//! App-wide market intelligence: the perpetual market scanner, metric alerts
//! and options gamma, wired to the bottom drawer.
//!
//! One [`MarketIntel`] lives beside the layout manager. The app tick calls
//! [`MarketIntel::tick`], which only returns work that is due; the engines in
//! `data` do all the analytics.

mod feed;
mod schedule;
pub mod store;
mod view;

#[cfg(test)]
mod tests;

pub use view::drawer;

use crate::screen::dashboard::DrawerKind;

use data::alerts::{AlertCondition, AlertMetric, AlertOp, MetricAlertEngine, MetricAlertEntry};
use data::market_scan::{MarketScanner, ScanFilter, ScanMetric, ScanReport};
use data::options::{ExpirySummary, GammaReport, VolSurface};
use exchange::adapter::{AdapterHandles, Exchange, Venue};
use exchange::derivatives::{LIQUIDATION_VENUES, LiquidationEvent, PerpSnapshot};
use exchange::options::OptionQuote;
use exchange::{Kline, OpenInterest, Ticker, TickerInfo, Timeframe, UnixMs};

use iced::futures::StreamExt;
use iced::{Subscription, Task};
use schedule::Schedule;
use std::collections::HashMap;
use std::path::PathBuf;

/// Venues with perpetual snapshot support.
pub const VENUES: [Venue; 4] = [
    Venue::Binance,
    Venue::Bybit,
    Venue::Okex,
    Venue::Hyperliquid,
];

/// Markets whose snapshots are polled: the linear perpetuals of [`VENUES`].
/// Spot, inverse and MEXC markets are never polled.
const POLLED_MARKETS: [Exchange; 4] = [
    Exchange::BinanceLinear,
    Exchange::BybitLinear,
    Exchange::OkexLinear,
    Exchange::HyperliquidLinear,
];

/// Whether snapshot-based metrics (and the mark price) are polled for `exchange`.
fn polled_for_snapshots(exchange: Exchange) -> bool {
    POLLED_MARKETS.contains(&exchange)
}

/// Markets with a liquidation feed: the linear perpetuals of [`LIQUIDATION_VENUES`].
fn liquidation_covered(exchange: Exchange) -> bool {
    matches!(
        exchange,
        Exchange::BinanceLinear | Exchange::BybitLinear | Exchange::OkexLinear
    )
}

/// Why a condition can never get data on `exchange`, or `None` when it can.
/// Price is never refused: it also comes from an open chart.
fn data_gap(exchange: Exchange, metric: AlertMetric) -> Option<String> {
    let venue = exchange.venue();
    let gap = |reason: &str| {
        Some(format!(
            "{} has no data on {exchange}: {reason}",
            metric.label()
        ))
    };
    match metric {
        AlertMetric::LiquidationUsd1h if !liquidation_covered(exchange) => {
            if venue == Venue::Hyperliquid {
                gap("liquidations are only published per user address")
            } else {
                gap("only linear perpetuals on Binance, Bybit and OKX are covered")
            }
        }
        AlertMetric::FundingRate8h
        | AlertMetric::Premium
        | AlertMetric::OpenInterestChange1h
        | AlertMetric::SpreadBps
        | AlertMetric::BookImbalance
            if !polled_for_snapshots(exchange) =>
        {
            gap("only linear perpetuals on Binance, Bybit, OKX and Hyperliquid are polled")
        }
        AlertMetric::SpreadBps | AlertMetric::BookImbalance
            if matches!(venue, Venue::Okex | Venue::Hyperliquid) =>
        {
            gap("no top of book is published")
        }
        _ => None,
    }
}

const SCAN_INTERVAL_MS: u64 = 60_000;
const ALERT_ONLY_INTERVAL_MS: u64 = 30_000;
const OPTIONS_INTERVAL_MS: u64 = 120_000;
const BARS_INTERVAL_MS: u64 = 15 * 60_000;
const BARS_LOOKBACK_MS: u64 = 48 * 3_600_000;
const MAX_BARS_IN_FLIGHT: usize = 4;
const BAR_CANDIDATES: usize = 30;
const OI_INTERVAL_MS: u64 = 5 * 60_000;
const OI_LOOKBACK_MS: u64 = 90 * 60_000;
const MAX_OI_IN_FLIGHT: usize = 4;
const REPORT_ROWS: usize = 50;
const TICK_MS: u64 = 250;
const RECOMPUTE_MS: u64 = 1_000;
const OPTIONS_RECOMPUTE_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Currency {
    #[default]
    Btc,
    Eth,
}

impl Currency {
    pub const ALL: [Self; 2] = [Self::Btc, Self::Eth];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Btc => "BTC",
            Self::Eth => "ETH",
        }
    }
}

impl std::fmt::Display for Currency {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    Snapshots {
        venue: Venue,
        id: u64,
        result: Result<Vec<PerpSnapshot>, String>,
    },
    Bars {
        ticker: Ticker,
        id: u64,
        result: Result<Vec<Kline>, String>,
    },
    OpenInterest {
        ticker: Ticker,
        id: u64,
        result: Result<Vec<OpenInterest>, String>,
    },
    OptionQuotes {
        currency: Currency,
        id: u64,
        result: Result<Vec<OptionQuote>, String>,
    },
    Saved {
        seq: u64,
        result: Result<(), String>,
    },
    Liquidation(Venue, LiquidationEvent),
    SetScanMetric(ScanMetric),
    SetMinTurnover(String),
    ToggleVenue(Venue),
    OpenTicker(Ticker),
    /// Fill the alert form from a scan row (the dashboard opens Alerts).
    AlertFromRow(Ticker),
    SetFormTicker(Ticker),
    SetFormTimeframe(Timeframe),
    SetFormMetric(usize, AlertMetric),
    SetFormOp(usize, AlertOp),
    SetFormThreshold(usize, String),
    AddCondition,
    RemoveCondition(usize),
    SetFormCooldown(String),
    AddRule,
    SetMuted(u64, bool),
    SetEnabled(u64, bool),
    DeleteRule(u64),
    ClearHistory,
    SetCurrency(Currency),
    SetExpiry(Option<UnixMs>),
    SetOptionsView(OptionsView),
}

/// Work for the app to do on behalf of the user.
#[derive(Debug, PartialEq)]
pub enum Action {
    OpenTicker(Ticker),
}

/// Work the tick found to be due.
#[derive(Debug)]
pub enum Request {
    Snapshots { venue: Venue, id: u64 },
    Bars { info: TickerInfo, id: u64 },
    OpenInterest { info: TickerInfo, id: u64 },
    Options { currency: Currency, id: u64 },
    Save { seq: u64, json: String },
}

#[derive(Default)]
pub struct TickOutput {
    pub requests: Vec<Request>,
    pub fired: Vec<MetricAlertEntry>,
}

/// What the app currently shows.
pub struct Context<'a> {
    pub drawer: Option<DrawerKind>,
    pub demo: bool,
    pub ticker_info: &'a dyn Fn(&Ticker) -> Option<TickerInfo>,
}

pub struct FormCondition {
    pub metric: AlertMetric,
    pub op: AlertOp,
    pub threshold: String,
}

impl Default for FormCondition {
    fn default() -> Self {
        Self {
            metric: AlertMetric::Price,
            op: AlertOp::CrossesAbove,
            threshold: String::new(),
        }
    }
}

pub struct Form {
    pub ticker: Option<Ticker>,
    pub timeframe: Timeframe,
    pub conditions: Vec<FormCondition>,
    pub cooldown_minutes: String,
    pub error: Option<String>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            ticker: None,
            timeframe: Timeframe::M5,
            conditions: vec![FormCondition::default()],
            cooldown_minutes: "5".to_owned(),
            error: None,
        }
    }
}

/// Which options table the drawer shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptionsView {
    #[default]
    Gamma,
    Volatility,
}

#[derive(Default)]
struct OptionsState {
    currency: Currency,
    expiry: Option<UnixMs>,
    view: OptionsView,
    quotes: HashMap<Currency, Vec<OptionQuote>>,
    schedules: HashMap<Currency, Schedule>,
    gamma: Option<GammaReport>,
    summaries: Vec<ExpirySummary>,
    expiries: Vec<UnixMs>,
    surface: Option<VolSurface>,
    /// Spot used by the report, and where it came from.
    spot: Option<(f64, String)>,
    computed_at: Option<u64>,
}

/// One venue's liquidation feed while something wants it.
#[derive(Debug, Default)]
pub struct LiquidationFeed {
    pub connected: bool,
    pub error: Option<String>,
}

/// Live events up to this far ahead of the local clock are kept, dated to now.
const MAX_CLOCK_AHEAD_MS: u64 = 5 * 60 * 1_000;
/// The footer notes a slow PC clock only above this lag.
const CLOCK_NOTICE_MS: u64 = 1_000;

/// How far one venue's live timestamps ran ahead of the local clock.
#[derive(Debug, Default)]
pub struct ClockAhead {
    pub max_ahead_ms: u64,
    pub dropped: u64,
    pub warned: bool,
}

pub struct MarketIntel {
    scanner: MarketScanner,
    alerts: MetricAlertEngine,
    feed: feed::FeedState,
    store: store::Store,

    venues: HashMap<Venue, Schedule>,
    bars: HashMap<Ticker, Schedule>,
    bar_candidates: Vec<Ticker>,
    open_interest: HashMap<Ticker, Schedule>,
    oi_candidates: Vec<Ticker>,
    next_request_id: u64,

    metric: ScanMetric,
    filter: ScanFilter,
    enabled_venues: Vec<Venue>,
    min_turnover_input: String,
    report: Option<ScanReport>,
    report_at: Option<u64>,

    options: OptionsState,
    form: Form,

    drawer: Option<DrawerKind>,
    demo: bool,
    /// Venues whose liquidation feed is wanted. A venue is wanted iff it has an entry.
    liquidations: HashMap<Venue, LiquidationFeed>,
    /// Kept after a feed is dropped, so the largest lag is not lost.
    clock: HashMap<Venue, ClockAhead>,
    now: UnixMs,
    next_tick: u64,
    next_feed: u64,
    http: reqwest::Client,
}

/// Full detail goes to the log; the drawer has room for one short line.
fn short_error(error: exchange::adapter::AdapterError) -> String {
    log::warn!("Market intel request failed: {error}");
    error.ui_message()
}

/// The tickers in their first-seen order, without repeats.
fn unique(tickers: impl Iterator<Item = Ticker>) -> Vec<Ticker> {
    let mut found = Vec::new();
    for ticker in tickers {
        if !found.contains(&ticker) {
            found.push(ticker);
        }
    }
    found
}

impl MarketIntel {
    /// Loads rules and history from `alerts_file` (relative names resolve
    /// against the data directory).
    pub fn new(http: reqwest::Client, alerts_file: PathBuf) -> Self {
        let (store, alerts) = store::Store::load(alerts_file, UnixMs::now());
        let filter = ScanFilter::default();

        Self {
            scanner: MarketScanner::default(),
            alerts,
            feed: feed::FeedState::default(),
            store,
            venues: HashMap::new(),
            bars: HashMap::new(),
            bar_candidates: Vec::new(),
            open_interest: HashMap::new(),
            oi_candidates: Vec::new(),
            next_request_id: 0,
            metric: ScanMetric::RelativeVolume,
            min_turnover_input: format!("{}", filter.min_turnover_usd),
            filter,
            enabled_venues: VENUES.to_vec(),
            report: None,
            report_at: None,
            options: OptionsState::default(),
            form: Form::default(),
            drawer: None,
            demo: false,
            liquidations: HashMap::new(),
            clock: HashMap::new(),
            now: UnixMs::ZERO,
            next_tick: 0,
            next_feed: 0,
            http,
        }
    }

    /// An error from loading the alert file, to show once.
    pub fn load_error(&self) -> Option<&str> {
        self.store.load_error()
    }

    /// Writes unsaved alert changes now; used on exit.
    pub fn flush(&mut self) {
        self.store.flush(&self.alerts);
    }

    /// One stream per wanted venue. The venue is part of the identity, so each
    /// stream keeps its own subscription while the others come and go.
    pub fn liquidation_subscription(&self, handles: &AdapterHandles) -> Subscription<Message> {
        let streams: Vec<Subscription<Message>> = LIQUIDATION_VENUES
            .into_iter()
            .filter(|venue| self.liquidations.contains_key(venue))
            .map(|venue| {
                Subscription::run_with(
                    (handles.clone(), venue),
                    |(handles, venue): &(AdapterHandles, Venue)| {
                        let venue = *venue;
                        handles
                            .liquidation_stream(venue)
                            .map(move |event| Message::Liquidation(venue, event))
                            .boxed()
                    },
                )
            })
            .collect();
        Subscription::batch(streams)
    }

    pub fn run(&self, request: Request, handles: &AdapterHandles) -> Task<Message> {
        match request {
            Request::Snapshots { venue, id } => {
                let http = self.http.clone();
                Task::perform(
                    async move {
                        exchange::derivatives::fetch_perp_snapshots(&http, venue)
                            .await
                            .map_err(short_error)
                    },
                    move |result| Message::Snapshots { venue, id, result },
                )
            }
            Request::Bars { info, id } => {
                let handles = handles.clone();
                let ticker = info.ticker;
                let to = UnixMs::now();
                let from = UnixMs::from_millis(to.as_u64().saturating_sub(BARS_LOOKBACK_MS));
                Task::perform(
                    async move {
                        handles
                            .fetch_klines_page(info, Timeframe::H1, from, to)
                            .await
                            .map(|page| page.data)
                            .map_err(|error| error.to_string())
                    },
                    move |result| Message::Bars { ticker, id, result },
                )
            }
            Request::OpenInterest { info, id } => {
                let handles = handles.clone();
                let ticker = info.ticker;
                let to = UnixMs::now();
                let from = UnixMs::from_millis(to.as_u64().saturating_sub(OI_LOOKBACK_MS));
                Task::perform(
                    async move {
                        handles
                            .fetch_open_interest(info, Timeframe::M5, Some((from, to)))
                            .await
                            .map_err(short_error)
                    },
                    move |result| Message::OpenInterest { ticker, id, result },
                )
            }
            Request::Options { currency, id } => {
                let http = self.http.clone();
                Task::perform(
                    async move {
                        exchange::options::fetch_deribit_options(&http, currency.code())
                            .await
                            .map_err(short_error)
                    },
                    move |result| Message::OptionQuotes {
                        currency,
                        id,
                        result,
                    },
                )
            }
            Request::Save { seq, json } => {
                let writer = self.store.writer();
                Task::perform(async move { writer.write(seq, &json) }, move |result| {
                    Message::Saved { seq, result }
                })
            }
        }
    }

    fn next_id(&mut self) -> u64 {
        self.next_request_id += 1;
        self.next_request_id
    }

    /// Returns the work due at `now`. Cheap when nothing is due.
    pub fn tick(&mut self, now: UnixMs, ctx: &Context<'_>) -> TickOutput {
        let now_ms = now.as_u64();
        let mut out = TickOutput::default();

        if ctx.drawer == self.drawer && ctx.demo == self.demo && now_ms < self.next_tick {
            return out;
        }
        self.now = now;
        self.next_tick = now_ms + TICK_MS;

        if ctx.drawer != self.drawer {
            self.drawer_opened(ctx.drawer);
        }
        if ctx.demo != self.demo {
            self.demo = ctx.demo;
            if self.demo {
                // Anything still in flight is superseded.
                self.venues.values_mut().for_each(Schedule::cancel);
                self.bars.values_mut().for_each(Schedule::cancel);
                self.open_interest.values_mut().for_each(Schedule::cancel);
                self.options
                    .schedules
                    .values_mut()
                    .for_each(Schedule::cancel);
            }
        }
        self.drawer = ctx.drawer;
        self.update_liquidation_feeds();

        if !self.demo {
            self.due_snapshots(now_ms, &mut out);
            self.due_bars(now_ms, ctx, &mut out);
            self.due_open_interest(now_ms, ctx, &mut out);
            self.due_options(now_ms, &mut out);
        }

        if now_ms >= self.next_feed {
            self.next_feed = now_ms + RECOMPUTE_MS;
            if !self.demo {
                self.feed_alerts(now);
            }
        }
        let muted_before = self.alerts.suppressed_muted_count();
        out.fired = self.alerts.evaluate(now);
        // Muted fires are not returned, but they still change the history.
        if !out.fired.is_empty() || self.alerts.suppressed_muted_count() != muted_before {
            self.store.mark_dirty(now_ms);
        }

        if self.drawer == Some(DrawerKind::MarketScan)
            && self.report_at.is_none_or(|at| now_ms >= at + RECOMPUTE_MS)
        {
            self.recompute_report(now);
        }
        if self.drawer == Some(DrawerKind::Options)
            && self
                .options
                .computed_at
                .is_none_or(|at| now_ms >= at + OPTIONS_RECOMPUTE_MS)
        {
            self.recompute_options(now);
        }

        if let Some((seq, json)) = self.store.due_save(&self.alerts, now_ms) {
            out.requests.push(Request::Save { seq, json });
        }

        out
    }

    fn drawer_opened(&mut self, drawer: Option<DrawerKind>) {
        match drawer {
            Some(DrawerKind::MarketScan) => {
                self.venues.values_mut().for_each(Schedule::reset);
                self.report_at = None;
            }
            Some(DrawerKind::Options) => {
                self.options
                    .schedules
                    .values_mut()
                    .for_each(Schedule::reset);
                self.options.computed_at = None;
            }
            _ => {}
        }
    }

    fn due_snapshots(&mut self, now_ms: u64, out: &mut TickOutput) {
        let scan_open = self.drawer == Some(DrawerKind::MarketScan);

        for venue in VENUES {
            let interval = if scan_open && self.enabled_venues.contains(&venue) {
                SCAN_INTERVAL_MS
            } else if self.rules_need_venue(venue) {
                if scan_open {
                    SCAN_INTERVAL_MS
                } else {
                    ALERT_ONLY_INTERVAL_MS
                }
            } else {
                continue;
            };

            if self
                .venues
                .get(&venue)
                .is_some_and(|schedule| !schedule.due(now_ms))
            {
                // A shorter interval applies from the last start.
                if !self.venues[&venue].due_within(now_ms, interval) {
                    continue;
                }
            }
            let id = self.next_id();
            self.venues
                .entry(venue)
                .or_default()
                .start(id, now_ms, interval);
            out.requests.push(Request::Snapshots { venue, id });
        }
    }

    /// Starts or stops each venue's liquidation feed to match what wants it.
    fn update_liquidation_feeds(&mut self) {
        for venue in LIQUIDATION_VENUES {
            let wanted = self.liquidation_wanted(venue);
            if wanted {
                self.liquidations.entry(venue).or_default();
            } else if self.liquidations.remove(&venue).is_some() {
                // Not listening, so no coverage may be claimed.
                self.scanner.set_liquidation_feed(venue, None);
            }
        }
    }

    fn liquidation_wanted(&self, venue: Venue) -> bool {
        !self.demo
            && LIQUIDATION_VENUES.contains(&venue)
            && ((self.drawer == Some(DrawerKind::MarketScan)
                && self.enabled_venues.contains(&venue))
                || self.rules_use_liquidations(venue))
    }

    fn due_bars(&mut self, now_ms: u64, ctx: &Context<'_>, out: &mut TickOutput) {
        let rule_tickers = self
            .alerts
            .rules()
            .iter()
            .filter(|rule| {
                rule.enabled
                    && rule
                        .conditions
                        .iter()
                        .any(|c| c.metric == AlertMetric::RelativeVolume)
            })
            .map(|rule| rule.ticker);
        let scan_tickers = (self.drawer == Some(DrawerKind::MarketScan))
            .then_some(&self.bar_candidates)
            .into_iter()
            .flatten()
            .copied();
        let wanted = unique(rule_tickers.chain(scan_tickers));

        let mut in_flight = self
            .bars
            .values()
            .filter(|schedule| schedule.is_busy(now_ms))
            .count();

        for ticker in wanted {
            if in_flight >= MAX_BARS_IN_FLIGHT {
                break;
            }
            if self
                .bars
                .get(&ticker)
                .is_some_and(|schedule| !schedule.due(now_ms))
            {
                continue;
            }
            let Some(info) = (ctx.ticker_info)(&ticker) else {
                continue;
            };
            let id = self.next_id();
            self.bars
                .entry(ticker)
                .or_default()
                .start(id, now_ms, BARS_INTERVAL_MS);
            out.requests.push(Request::Bars { info, id });
            in_flight += 1;
        }
    }

    /// Binance has no bulk open interest, so it is read per ticker from its
    /// 5-minute history. Same pattern as [`Self::due_bars`], with its own cap.
    fn due_open_interest(&mut self, now_ms: u64, ctx: &Context<'_>, out: &mut TickOutput) {
        let rule_tickers = self
            .alerts
            .rules()
            .iter()
            .filter(|rule| {
                rule.enabled
                    && rule.ticker.exchange == Exchange::BinanceLinear
                    && rule
                        .conditions
                        .iter()
                        .any(|c| c.metric == AlertMetric::OpenInterestChange1h)
            })
            .map(|rule| rule.ticker);
        let scan_tickers = (self.drawer == Some(DrawerKind::MarketScan))
            .then_some(&self.oi_candidates)
            .into_iter()
            .flatten()
            .copied();
        let wanted = unique(rule_tickers.chain(scan_tickers));

        let mut in_flight = self
            .open_interest
            .values()
            .filter(|schedule| schedule.is_busy(now_ms))
            .count();

        for ticker in wanted {
            if in_flight >= MAX_OI_IN_FLIGHT {
                break;
            }
            if self
                .open_interest
                .get(&ticker)
                .is_some_and(|schedule| !schedule.due(now_ms))
            {
                continue;
            }
            let Some(info) = (ctx.ticker_info)(&ticker) else {
                continue;
            };
            let id = self.next_id();
            self.open_interest
                .entry(ticker)
                .or_default()
                .start(id, now_ms, OI_INTERVAL_MS);
            out.requests.push(Request::OpenInterest { info, id });
            in_flight += 1;
        }
    }

    fn due_options(&mut self, now_ms: u64, out: &mut TickOutput) {
        if self.drawer != Some(DrawerKind::Options) {
            return;
        }
        let currency = self.options.currency;
        if self
            .options
            .schedules
            .get(&currency)
            .is_some_and(|schedule| !schedule.due(now_ms))
        {
            return;
        }
        let id = self.next_id();
        self.options
            .schedules
            .entry(currency)
            .or_default()
            .start(id, now_ms, OPTIONS_INTERVAL_MS);
        out.requests.push(Request::Options { currency, id });
    }

    fn recompute_report(&mut self, now: UnixMs) {
        self.report_at = Some(now.as_u64());
        let filter = ScanFilter {
            venues: self.enabled_venues.clone(),
            ..self.filter.clone()
        };
        if self.enabled_venues.is_empty() {
            // An empty venue list means "all" to the scanner.
            self.report = None;
            self.bar_candidates.clear();
            self.oi_candidates.clear();
            return;
        }
        self.bar_candidates = self
            .scanner
            .candidates_for_bars(&filter, now, BAR_CANDIDATES);
        self.oi_candidates = if self.enabled_venues.contains(&Venue::Binance) {
            let binance = ScanFilter {
                venues: vec![Venue::Binance],
                ..self.filter.clone()
            };
            self.scanner
                .candidates_for_bars(&binance, now, BAR_CANDIDATES)
        } else {
            Vec::new()
        };
        self.report = Some(self.scanner.report(self.metric, &filter, now, REPORT_ROWS));
    }

    fn spot(&self, now: UnixMs) -> Option<(f64, String)> {
        let base = self.options.currency.code();
        let usdt = format!("{base}USDT");
        let candidates = [
            Ticker::new(&usdt, Exchange::BinanceLinear),
            Ticker::new(&usdt, Exchange::BybitLinear),
            Ticker::new(&format!("{base}-USDT-SWAP"), Exchange::OkexLinear),
            Ticker::new_with_display(
                base,
                Exchange::HyperliquidLinear,
                Some(&format!("{base}USDC")),
            ),
        ];

        for ticker in candidates {
            let Some(snap) = self.scanner.latest(&ticker) else {
                continue;
            };
            if now.as_u64().saturating_sub(snap.time.as_u64()) > self.filter.max_age_ms {
                continue;
            }
            let venue = ticker.exchange.venue();
            if let Some(index) = snap.index_price {
                return Some((index, format!("{venue} index")));
            }
            if let Some(mark) = snap.mark_price {
                return Some((mark, format!("{venue} mark")));
            }
        }

        self.options
            .quotes
            .get(&self.options.currency)?
            .iter()
            .filter(|quote| quote.expiry > now && quote.underlying_price.is_some())
            .min_by_key(|quote| quote.expiry)
            .and_then(|quote| quote.underlying_price)
            .map(|price| (price, "Deribit nearest expiry underlying".to_owned()))
    }

    fn recompute_options(&mut self, now: UnixMs) {
        self.options.computed_at = Some(now.as_u64());
        self.options.spot = self.spot(now);

        let Some(quotes) = self.options.quotes.get(&self.options.currency) else {
            self.options.gamma = None;
            self.options.surface = None;
            self.options.summaries.clear();
            self.options.expiries.clear();
            return;
        };
        self.options.expiries = data::options::expiries(quotes, now);
        if self
            .options
            .expiry
            .is_some_and(|expiry| !self.options.expiries.contains(&expiry))
        {
            self.options.expiry = None;
        }
        let Some((spot, _)) = self.options.spot else {
            self.options.gamma = None;
            self.options.surface = None;
            self.options.summaries.clear();
            return;
        };
        self.options.gamma = data::options::gamma_report(quotes, self.options.expiry, spot, now);
        self.options.summaries = data::options::expiry_summaries(quotes, spot, now);
        self.options.surface = data::options::vol_surface(quotes, spot, now);
    }

    /// The time to ingest a live event at, or `None` when it is too far ahead
    /// of the local clock. A time just ahead is dated to now.
    fn clamp_to_clock(&mut self, venue: Venue, time: UnixMs, now: UnixMs) -> Option<UnixMs> {
        if time <= now {
            return Some(time);
        }
        let ahead = time.as_u64() - now.as_u64();
        let clock = self.clock.entry(venue).or_default();
        if ahead > MAX_CLOCK_AHEAD_MS {
            clock.dropped += 1;
            if !clock.warned {
                clock.warned = true;
                log::warn!("dropping events 5 min ahead of the local clock on {venue}");
            }
            return None;
        }
        clock.max_ahead_ms = clock.max_ahead_ms.max(ahead);
        Some(now)
    }

    fn clamp_points(
        &mut self,
        venue: Venue,
        points: &[OpenInterest],
        now: UnixMs,
    ) -> Vec<OpenInterest> {
        points
            .iter()
            .filter_map(|point| {
                let time = self.clamp_to_clock(venue, point.time, now)?;
                Some(OpenInterest { time, ..*point })
            })
            .collect()
    }

    pub fn update(&mut self, message: Message, now: UnixMs) -> Option<Action> {
        self.now = now;
        let now_ms = now.as_u64();

        match message {
            Message::Snapshots { venue, id, result } => {
                let schedule = self.venues.get_mut(&venue)?;
                if !schedule.finish(
                    id,
                    now_ms,
                    result.as_ref().map(|_| ()).map_err(String::as_str),
                ) {
                    return None;
                }
                if let Ok(mut snapshots) = result {
                    // A slow local clock must not hide rows or block alerts,
                    // so no snapshot is ever dated after its arrival.
                    for snapshot in &mut snapshots {
                        snapshot.time = snapshot.time.min(now);
                    }
                    self.scanner.ingest_snapshots(&snapshots);
                    self.report_at = None;
                    self.options.computed_at = None;
                    self.next_feed = 0;
                    self.next_tick = 0;
                }
            }
            Message::Bars { ticker, id, result } => {
                let schedule = self.bars.get_mut(&ticker)?;
                if !schedule.finish(
                    id,
                    now_ms,
                    result.as_ref().map(|_| ()).map_err(String::as_str),
                ) {
                    return None;
                }
                if let Ok(bars) = result {
                    self.scanner
                        .ingest_bars(ticker, Timeframe::H1.to_milliseconds(), &bars, now);
                }
            }
            Message::OptionQuotes {
                currency,
                id,
                result,
            } => {
                let schedule = self.options.schedules.get_mut(&currency)?;
                if !schedule.finish(
                    id,
                    now_ms,
                    result.as_ref().map(|_| ()).map_err(String::as_str),
                ) {
                    return None;
                }
                if let Ok(quotes) = result {
                    self.options.quotes.insert(currency, quotes);
                    self.recompute_options(now);
                }
            }
            Message::Saved { seq, result } => self.store.saved(seq, result, now_ms),
            Message::OpenInterest { ticker, id, result } => {
                let schedule = self.open_interest.get_mut(&ticker)?;
                if !schedule.finish(
                    id,
                    now_ms,
                    result.as_ref().map(|_| ()).map_err(String::as_str),
                ) {
                    return None;
                }
                if let Ok(points) = result {
                    let points = self.clamp_points(ticker.exchange.venue(), &points, now);
                    self.scanner.ingest_open_interest(ticker, &points, now);
                    self.report_at = None;
                    self.next_feed = 0;
                    self.next_tick = 0;
                }
            }
            Message::Liquidation(venue, event) => {
                // Events from a venue nothing wants are stale and ignored.
                let feed = self.liquidations.get_mut(&venue)?;
                match event {
                    LiquidationEvent::Connected { since, coverage } => {
                        feed.connected = true;
                        feed.error = None;
                        self.scanner
                            .set_liquidation_feed(venue, Some((since, coverage)));
                    }
                    LiquidationEvent::Disconnected(reason) => {
                        feed.connected = false;
                        feed.error = Some(reason);
                        self.scanner.set_liquidation_feed(venue, None);
                    }
                    LiquidationEvent::Liquidations(events) => {
                        for mut event in events {
                            if let Some(time) = self.clamp_to_clock(venue, event.time, now) {
                                event.time = time;
                                self.scanner.ingest_liquidation_as_of(event, now);
                            }
                        }
                    }
                }
            }
            Message::SetOptionsView(view) => self.options.view = view,
            Message::SetScanMetric(metric) => {
                self.metric = metric;
                self.recompute_report(now);
            }
            Message::SetMinTurnover(input) => {
                let value = if input.trim().is_empty() {
                    Some(0.0)
                } else {
                    input.trim().parse::<f64>().ok()
                };
                if let Some(value) = value.filter(|v| v.is_finite() && *v >= 0.0) {
                    self.filter.min_turnover_usd = value;
                    self.recompute_report(now);
                }
                self.min_turnover_input = input;
            }
            Message::ToggleVenue(venue) => {
                if let Some(index) = self.enabled_venues.iter().position(|v| *v == venue) {
                    self.enabled_venues.remove(index);
                } else {
                    self.enabled_venues.push(venue);
                }
                self.recompute_report(now);
                self.next_tick = 0;
            }
            Message::OpenTicker(ticker) => return Some(Action::OpenTicker(ticker)),
            Message::AlertFromRow(ticker) | Message::SetFormTicker(ticker) => {
                self.form.ticker = Some(ticker);
                self.form.error = None;
            }
            Message::SetFormTimeframe(timeframe) => self.form.timeframe = timeframe,
            Message::SetFormMetric(index, metric) => {
                if let Some(condition) = self.form.conditions.get_mut(index) {
                    condition.metric = metric;
                }
            }
            Message::SetFormOp(index, op) => {
                if let Some(condition) = self.form.conditions.get_mut(index) {
                    condition.op = op;
                }
            }
            Message::SetFormThreshold(index, threshold) => {
                if let Some(condition) = self.form.conditions.get_mut(index) {
                    condition.threshold = threshold;
                }
            }
            Message::AddCondition => {
                if self.form.conditions.len() < data::alerts::MAX_METRIC_ALERT_CONDITIONS {
                    self.form.conditions.push(FormCondition::default());
                }
            }
            Message::RemoveCondition(index) => {
                if self.form.conditions.len() > 1 && index < self.form.conditions.len() {
                    self.form.conditions.remove(index);
                }
            }
            Message::SetFormCooldown(input) => self.form.cooldown_minutes = input,
            Message::AddRule => match self.add_rule_from_form() {
                Ok(()) => {
                    self.form.error = None;
                    self.rules_changed(now_ms);
                }
                Err(error) => self.form.error = Some(error),
            },
            Message::SetMuted(id, muted) => {
                if self.alerts.set_muted(id, muted) {
                    self.rules_changed(now_ms);
                }
            }
            Message::SetEnabled(id, enabled) => {
                if self.alerts.set_enabled(id, enabled) {
                    self.rules_changed(now_ms);
                }
            }
            Message::DeleteRule(id) => {
                if self.alerts.remove_rule(id) {
                    self.rules_changed(now_ms);
                }
            }
            Message::ClearHistory => {
                self.alerts.clear_history();
                self.store.mark_dirty(now_ms);
            }
            Message::SetCurrency(currency) => {
                if self.options.currency != currency {
                    self.options.currency = currency;
                    self.options.expiry = None;
                    self.recompute_options(now);
                    self.next_tick = 0;
                }
            }
            Message::SetExpiry(expiry) => {
                self.options.expiry = expiry;
                self.recompute_options(now);
            }
        }
        None
    }

    fn rules_changed(&mut self, now_ms: u64) {
        self.store.mark_dirty(now_ms);
        self.next_feed = 0;
        self.next_tick = 0;
    }

    fn add_rule_from_form(&mut self) -> Result<(), String> {
        let ticker = self.form.ticker.ok_or("Choose a ticker first")?;
        let conditions = self
            .form
            .conditions
            .iter()
            .map(|condition| {
                condition
                    .threshold
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|value| value.is_finite())
                    .map(|threshold| AlertCondition {
                        metric: condition.metric,
                        op: condition.op,
                        threshold,
                    })
                    .ok_or_else(|| format!("Enter a number for {}", condition.metric.label()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(reason) = conditions
            .iter()
            .find_map(|condition| data_gap(ticker.exchange, condition.metric))
        {
            return Err(reason);
        }
        let minutes = self
            .form
            .cooldown_minutes
            .trim()
            .parse::<u64>()
            .map_err(|_| "Cooldown must be a whole number of minutes")?;
        let timeframe = conditions
            .iter()
            .any(|c| c.metric.is_bar_metric())
            .then_some(self.form.timeframe);

        self.alerts
            .add_rule(
                ticker,
                timeframe,
                conditions,
                minutes.saturating_mul(60_000),
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}
