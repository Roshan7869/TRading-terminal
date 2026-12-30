//! Market-wide scanner: ranks perpetual contracts by one metric using the
//! latest venue snapshots, numbers derived from closed bars, and liquidation
//! feeds.
//!
//! Missing inputs are always `None`, never zero. Bars are reduced to derived
//! numbers on ingest, and liquidation events and snapshot history are bounded.

use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, VecDeque};

use exchange::adapter::{Exchange, Venue};
use exchange::derivatives::{LiquidatedSide, Liquidation, LiquidationCoverage, PerpSnapshot};
use exchange::{Kline, OpenInterest, Ticker, UnixMs};
use serde::{Deserialize, Serialize};

const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;

/// Minimum spacing between retained snapshot samples.
const SAMPLE_SPACING_MS: u64 = 5 * MINUTE_MS;
const MAX_SAMPLES: usize = 24;
/// A baseline sample is accepted only this far before the current snapshot.
const BASELINE_MIN_AGE_MS: u64 = 50 * MINUTE_MS;
const BASELINE_MAX_AGE_MS: u64 = 75 * MINUTE_MS;
const BASELINE_TARGET_AGE_MS: u64 = HOUR_MS;

/// Ingested open interest points: the baseline point must be this far before
/// the newest point, and the closest to `BASELINE_TARGET_AGE_MS` wins.
const POINT_BASELINE_MIN_AGE_MS: u64 = 50 * MINUTE_MS;
const POINT_BASELINE_MAX_AGE_MS: u64 = 70 * MINUTE_MS;
/// An ingested open interest change older than this is not used.
const OPEN_INTEREST_MAX_AGE_MS: u64 = 15 * MINUTE_MS;

/// Snapshots older than this (relative to the newest ingested) are dropped.
const STALE_TICKER_MS: u64 = DAY_MS;

const LIQUIDATION_CAP: usize = 2000;

/// Current bar plus 20 previous bars.
const REL_VOLUME_WINDOW: usize = 21;
const REL_VOLUME_BASELINE: usize = 20;
/// 26 closed bars yield 25 true ranges: 20 baseline values, then 5 recent.
const VOLATILITY_WINDOW: usize = 26;
const VOLATILITY_RECENT: usize = 5;
const VOLATILITY_BASELINE: usize = 20;
const FLOW_WINDOW: usize = 5;

/// Minimum same-exchange rows before a percentile is reported.
const MIN_PERCENTILE_ROWS: usize = 5;

/// Metrics a scan can rank by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScanMetric {
    RelativeVolume,
    VolatilityExpansion,
    FlowPressure,
    /// Change over about 1h, in coins (open interest USD over mark price),
    /// not dollars. A price move alone does not change it.
    OpenInterestChange1h,
    FundingRate8h,
    FundingChange1h,
    Premium,
    SpreadBps,
    BookImbalance,
    LiquidationUsd1h,
    PriceChange24h,
    Turnover24h,
}

impl ScanMetric {
    pub const COUNT: usize = 12;

    pub const ALL: [ScanMetric; 12] = [
        ScanMetric::RelativeVolume,
        ScanMetric::VolatilityExpansion,
        ScanMetric::FlowPressure,
        ScanMetric::OpenInterestChange1h,
        ScanMetric::FundingRate8h,
        ScanMetric::FundingChange1h,
        ScanMetric::Premium,
        ScanMetric::SpreadBps,
        ScanMetric::BookImbalance,
        ScanMetric::LiquidationUsd1h,
        ScanMetric::PriceChange24h,
        ScanMetric::Turnover24h,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::RelativeVolume => "Relative volume",
            Self::VolatilityExpansion => "Volatility expansion",
            Self::FlowPressure => "Flow pressure",
            Self::OpenInterestChange1h => "OI change 1h",
            Self::FundingRate8h => "Funding 8h",
            Self::FundingChange1h => "Funding change 1h",
            Self::Premium => "Premium",
            Self::SpreadBps => "Spread",
            Self::BookImbalance => "Book imbalance",
            Self::LiquidationUsd1h => "Liquidations 1h",
            Self::PriceChange24h => "Price change 24h",
            Self::Turnover24h => "Turnover 24h",
        }
    }

    pub fn format(self, value: f64) -> String {
        if !value.is_finite() {
            return "n/a".to_owned();
        }
        match self {
            Self::RelativeVolume | Self::VolatilityExpansion => format!("{value:.2}x"),
            Self::FlowPressure | Self::BookImbalance => format!("{value:+.2}"),
            Self::OpenInterestChange1h | Self::PriceChange24h => {
                format!("{:+.2}%", value * 100.0)
            }
            Self::FundingRate8h | Self::FundingChange1h => format!("{:+.4}%", value * 100.0),
            Self::Premium => format!("{:+.3}%", value * 100.0),
            Self::SpreadBps => format!("{value:.2} bps"),
            Self::LiquidationUsd1h | Self::Turnover24h => format_usd(value),
        }
    }

    const fn index(self) -> usize {
        self as usize
    }

    /// Value used for ordering and percentiles. Signed metrics rank by value;
    /// the rest rank by magnitude.
    fn sort_key(self, value: f64) -> f64 {
        match self {
            Self::RelativeVolume | Self::Turnover24h => value,
            _ => value.abs(),
        }
    }
}

fn format_usd(value: f64) -> String {
    let sign = if value < 0.0 { "-" } else { "" };
    let abs = value.abs();
    let body = if abs >= 1e9 {
        format!("{:.2}B", abs / 1e9)
    } else if abs >= 1e6 {
        format!("{:.2}M", abs / 1e6)
    } else if abs >= 1e3 {
        format!("{:.1}K", abs / 1e3)
    } else {
        format!("{abs:.0}")
    };
    format!("{sign}${body}")
}

/// Eligibility gate applied before a ticker is ranked.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanFilter {
    pub min_turnover_usd: f64,
    pub max_age_ms: u64,
    /// Empty means every venue.
    pub venues: Vec<Venue>,
}

impl Default for ScanFilter {
    fn default() -> Self {
        Self {
            min_turnover_usd: 5_000_000.0,
            max_age_ms: 180_000,
            venues: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScanRow {
    pub ticker: Ticker,
    pub time: UnixMs,
    pub age_ms: u64,
    pub mark_price: Option<f64>,
    /// Indexed by `ScanMetric` declaration order.
    pub values: [Option<f64>; ScanMetric::COUNT],
    /// Share of same-Exchange eligible rows with a sort value at or below
    /// this row's, for the ranked metric. `None` with fewer than 5 such rows.
    pub percentile: Option<f64>,
    pub long_liquidation_usd: Option<f64>,
    pub short_liquidation_usd: Option<f64>,
}

impl ScanRow {
    pub fn value(&self, metric: ScanMetric) -> Option<f64> {
        self.values[metric.index()]
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScanReport {
    pub metric: ScanMetric,
    pub as_of: UnixMs,
    pub rows: Vec<ScanRow>,
    /// Tickers rejected for a stale or future snapshot.
    pub excluded_stale: usize,
    /// Tickers rejected for missing or low 24h turnover.
    pub excluded_turnover: usize,
    /// Tickers that passed the filter but lack the metric.
    pub missing_metric: usize,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    time: UnixMs,
    open_interest_coins: Option<f64>,
    funding_rate_8h: Option<f64>,
}

/// Open interest change from ingested venue points, with the newest point's
/// time. Raw points are not kept.
#[derive(Debug, Clone, Copy)]
struct OiChange {
    time: UnixMs,
    change: Option<f64>,
}

/// Numbers derived from the closed bars of one timeframe.
#[derive(Debug, Clone, Copy)]
struct BarStats {
    timeframe_ms: u64,
    /// Close time (open time + timeframe) of the last closed bar.
    last_close: UnixMs,
    relative_volume: Option<f64>,
    volatility_expansion: Option<f64>,
    flow_pressure: Option<f64>,
}

#[derive(Debug, Default)]
struct TickerState {
    latest: Option<PerpSnapshot>,
    samples: VecDeque<Sample>,
    bars: Vec<BarStats>,
    open_interest: Option<OiChange>,
    /// Sorted by time, oldest first.
    liquidations: VecDeque<Liquidation>,
    liq_newest: UnixMs,
    /// Every liquidation strictly before this time has been discarded.
    liq_pruned_before: UnixMs,
    liq_overflowed: bool,
}

impl TickerState {
    fn drop_oldest_liquidation(&mut self) {
        if let Some(dropped) = self.liquidations.pop_front() {
            let next = UnixMs(dropped.time.0.saturating_add(1));
            self.liq_pruned_before = self.liq_pruned_before.max(next);
        }
    }
}

#[derive(Debug, Default)]
pub struct MarketScanner {
    tickers: HashMap<Ticker, TickerState>,
    /// Per venue: when its feed began, and the symbols it covers.
    liquidation_feeds: HashMap<Venue, (UnixMs, LiquidationCoverage)>,
    newest_snapshot: UnixMs,
}

enum Gate {
    Venue,
    Stale,
    Turnover,
    Pass { turnover: f64, age_ms: u64 },
}

fn gate(filter: &ScanFilter, ticker: &Ticker, latest: &PerpSnapshot, as_of: UnixMs) -> Gate {
    if !filter.venues.is_empty() && !filter.venues.contains(&ticker.exchange.venue()) {
        return Gate::Venue;
    }
    let Some(age) = age_ms(latest, as_of).filter(|&age| age <= filter.max_age_ms) else {
        return Gate::Stale;
    };
    match latest.turnover_24h_usd {
        Some(turnover) if turnover >= filter.min_turnover_usd => Gate::Pass {
            turnover,
            age_ms: age,
        },
        _ => Gate::Turnover,
    }
}

/// Age of a snapshot at `as_of`. Snapshots strictly after `as_of` have no age
/// and are excluded from `as_of` queries.
fn age_ms(latest: &PerpSnapshot, as_of: UnixMs) -> Option<u64> {
    time_age_ms(latest.time, as_of)
}

/// Age of data stamped `time` at `as_of`. Future timestamps (`time > as_of`)
/// return `None` so `as_of` queries never include future data.
fn time_age_ms(time: UnixMs, as_of: UnixMs) -> Option<u64> {
    as_of.0.checked_sub(time.0)
}

struct Ranked {
    key: f64,
    turnover: f64,
    row: ScanRow,
}

fn symbol_cmp(a: &Ticker, b: &Ticker) -> Ordering {
    a.exchange
        .cmp(&b.exchange)
        .then_with(|| a.as_str().cmp(b.as_str()))
}

impl MarketScanner {
    /// Ingests snapshots. A snapshot not newer than the stored one for its
    /// ticker is ignored. Tickers whose latest snapshot is more than 24h
    /// older than the newest ingested snapshot are dropped.
    pub fn ingest_snapshots(&mut self, snapshots: &[PerpSnapshot]) {
        for snap in snapshots {
            let state = self.tickers.entry(snap.ticker).or_default();
            if state.latest.is_some_and(|prev| snap.time <= prev.time) {
                continue;
            }

            let sample_due = state
                .samples
                .back()
                .is_none_or(|s| s.time.0.saturating_add(SAMPLE_SPACING_MS) <= snap.time.0);
            if sample_due {
                if state.samples.len() == MAX_SAMPLES {
                    state.samples.pop_front();
                }
                state.samples.push_back(Sample {
                    time: snap.time,
                    open_interest_coins: open_interest_coins(snap),
                    funding_rate_8h: snap.funding_rate_8h(),
                });
            }

            state.latest = Some(*snap);
            self.newest_snapshot = self.newest_snapshot.max(snap.time);
        }

        let cutoff = self.newest_snapshot.0.saturating_sub(STALE_TICKER_MS);
        self.tickers
            .retain(|_, state| state.latest.is_some_and(|l| l.time.0 >= cutoff));
    }

    /// Ingests bars of one timeframe. Only bars with `time + timeframe_ms <=
    /// as_of` count as closed. Bars are sorted and de-duplicated (the later
    /// entry wins), then reduced to derived numbers. Raw bars are not kept.
    pub fn ingest_bars(
        &mut self,
        ticker: Ticker,
        timeframe_ms: u64,
        bars: &[Kline],
        as_of: UnixMs,
    ) {
        if timeframe_ms == 0 {
            return;
        }

        let mut closed: Vec<Kline> = bars
            .iter()
            .copied()
            .filter(|bar| bar.time.0.saturating_add(timeframe_ms) <= as_of.0)
            .collect();
        closed.sort_by_key(|bar| bar.time);

        let mut unique = closed;
        unique.dedup_by(|later, earlier| {
            if later.time == earlier.time {
                *earlier = *later;
                true
            } else {
                false
            }
        });

        let Some(last) = unique.last() else {
            return;
        };
        let stats = BarStats {
            timeframe_ms,
            last_close: UnixMs(last.time.0.saturating_add(timeframe_ms)),
            relative_volume: relative_volume(&unique, timeframe_ms),
            volatility_expansion: volatility_expansion(&unique, timeframe_ms),
            flow_pressure: flow_pressure(&unique, timeframe_ms),
        };

        let state = self.tickers.entry(ticker).or_default();
        match state
            .bars
            .iter_mut()
            .find(|existing| existing.timeframe_ms == timeframe_ms)
        {
            Some(existing) if existing.last_close <= stats.last_close => *existing = stats,
            Some(_) => {}
            None => state.bars.push(stats),
        }
    }

    /// Ingests open interest points in coins for one ticker, for venues without
    /// bulk open interest. Points are sorted and de-duplicated (the later entry
    /// wins). Non-finite or non-positive values and points after `as_of` are
    /// ignored; this strict cutoff is for replay and tests, and live callers
    /// clamp times to the local clock first. The newest point is
    /// compared with the point 50 to 70 min before it, nearest to 60 min, ties
    /// going to the older point. Only the reduced change is kept, and only if
    /// the newest point is not older than the stored one.
    pub fn ingest_open_interest(&mut self, ticker: Ticker, points: &[OpenInterest], as_of: UnixMs) {
        let mut valid: Vec<OpenInterest> = points
            .iter()
            .copied()
            .filter(|p| p.value.is_finite() && p.value > 0.0 && p.time <= as_of)
            .collect();
        valid.sort_by_key(|p| p.time);
        valid.dedup_by(|later, earlier| {
            if later.time == earlier.time {
                *earlier = *later;
                true
            } else {
                false
            }
        });

        let Some(newest) = valid.last().copied() else {
            return;
        };
        let baseline = valid
            .iter()
            .filter_map(|p| {
                let age = newest.time.0.checked_sub(p.time.0)?;
                (POINT_BASELINE_MIN_AGE_MS..=POINT_BASELINE_MAX_AGE_MS)
                    .contains(&age)
                    .then_some((age.abs_diff(BASELINE_TARGET_AGE_MS), Reverse(age), p.value))
            })
            .min_by_key(|(distance, age, _)| (*distance, *age))
            .map(|(_, _, value)| value);
        let change = baseline
            .map(|base| newest.value / base - 1.0)
            .filter(|c| c.is_finite());

        let state = self.tickers.entry(ticker).or_default();
        if state
            .open_interest
            // A gap in the history must not blank a change that still holds;
            // that one runs out by its own age.
            .is_none_or(|stored| {
                stored.time <= newest.time && (change.is_some() || stored.change.is_none())
            })
        {
            state.open_interest = Some(OiChange {
                time: newest.time,
                change,
            });
        }
    }

    /// Ingests one liquidation. Events with a non-finite or negative notional
    /// are ignored. An event late by less than an hour is inserted in time
    /// order. One older than the newest event's hour is discarded, and its time
    /// is recorded as pruned.
    ///
    /// For deterministic `as_of` ingestion that rejects future events, use
    /// [`Self::ingest_liquidation_as_of`].
    pub fn ingest_liquidation(&mut self, liq: Liquidation) {
        self.ingest_liquidation_inner(liq, None);
    }

    /// Ingests one liquidation as of `as_of`. Events with `liq.time > as_of`
    /// are ignored alongside non-finite or negative notionals so future events
    /// cannot advance the pruning window or evict historical records. This
    /// strict cutoff is for replay and tests; live callers clamp times to the
    /// local clock first.
    pub fn ingest_liquidation_as_of(&mut self, liq: Liquidation, as_of: UnixMs) {
        self.ingest_liquidation_inner(liq, Some(as_of));
    }

    fn ingest_liquidation_inner(&mut self, liq: Liquidation, as_of: Option<UnixMs>) {
        if !(liq.notional_usd.is_finite() && liq.notional_usd >= 0.0) {
            return;
        }
        if as_of.is_some_and(|limit| liq.time > limit) {
            return;
        }

        let state = self.tickers.entry(liq.ticker).or_default();
        state.liq_newest = state.liq_newest.max(liq.time);
        let cutoff = state.liq_newest.0.saturating_sub(HOUR_MS);

        if liq.time.0 < cutoff {
            let next = UnixMs(liq.time.0.saturating_add(1));
            state.liq_pruned_before = state.liq_pruned_before.max(next);
        } else {
            let at = state
                .liquidations
                .partition_point(|kept| kept.time <= liq.time);
            state.liquidations.insert(at, liq);
        }

        while state
            .liquidations
            .front()
            .is_some_and(|front| front.time.0 < cutoff)
        {
            state.drop_oldest_liquidation();
        }

        if state.liquidations.len() > LIQUIDATION_CAP {
            state.drop_oldest_liquidation();
            state.liq_overflowed = true;
        }

        if state.liq_overflowed && cutoff >= state.liq_pruned_before.0 {
            state.liq_overflowed = false;
        }
    }

    /// Sets a venue's liquidation feed: when it began and which symbols it
    /// covers. `None` means no feed, for example after a disconnect.
    pub fn set_liquidation_feed(
        &mut self,
        venue: Venue,
        feed: Option<(UnixMs, LiquidationCoverage)>,
    ) {
        match feed {
            Some(feed) => {
                self.liquidation_feeds.insert(venue, feed);
            }
            None => {
                self.liquidation_feeds.remove(&venue);
            }
        }
    }

    /// Whether the liquidation buffer for `ticker` has overflowed and not yet
    /// recovered.
    pub fn liquidation_overflowed(&self, ticker: &Ticker) -> bool {
        self.tickers
            .get(ticker)
            .is_some_and(|state| state.liq_overflowed)
    }

    pub fn latest(&self, ticker: &Ticker) -> Option<&PerpSnapshot> {
        self.tickers.get(ticker)?.latest.as_ref()
    }

    /// Metric value for one ticker at `as_of`. The latest snapshot must not be
    /// newer than `as_of`.
    pub fn value(&self, ticker: &Ticker, metric: ScanMetric, as_of: UnixMs) -> Option<f64> {
        let state = self.tickers.get(ticker)?;
        self.value_in(ticker, state, metric, as_of)
    }

    fn value_in(
        &self,
        ticker: &Ticker,
        state: &TickerState,
        metric: ScanMetric,
        as_of: UnixMs,
    ) -> Option<f64> {
        let value = match metric {
            ScanMetric::RelativeVolume
            | ScanMetric::VolatilityExpansion
            | ScanMetric::FlowPressure => bar_value(state, metric, as_of),
            ScanMetric::LiquidationUsd1h => self
                .liquidation_totals(state, ticker, as_of)
                .map(|(long, short)| long + short),
            ScanMetric::OpenInterestChange1h => open_interest_change(state, as_of).map(|(v, _)| v),
            _ => {
                let snap = current(state, as_of)?;
                match metric {
                    ScanMetric::Premium => snap.premium(),
                    ScanMetric::FundingRate8h => snap.funding_rate_8h(),
                    ScanMetric::FundingChange1h => {
                        let base = baseline(state, snap.time)?.funding_rate_8h?;
                        Some(snap.funding_rate_8h()? - base)
                    }
                    ScanMetric::SpreadBps => spread_bps(snap),
                    ScanMetric::BookImbalance => book_imbalance(snap),
                    ScanMetric::PriceChange24h => snap.price_change_24h,
                    ScanMetric::Turnover24h => snap.turnover_24h_usd,
                    _ => None,
                }
            }
        };
        value.filter(|v| v.is_finite())
    }

    /// Long and short liquidation notional over `[as_of - 1h, as_of]`. `None`
    /// unless the venue feed covers the ticker and began at least 1h before
    /// `as_of`, and the buffer holds every event in that window.
    fn liquidation_totals(
        &self,
        state: &TickerState,
        ticker: &Ticker,
        as_of: UnixMs,
    ) -> Option<(f64, f64)> {
        let (since, coverage) = self.liquidation_feeds.get(&ticker.exchange.venue())?;
        if !coverage.includes(ticker) || since.0.saturating_add(HOUR_MS) > as_of.0 {
            return None;
        }
        // Also covers a buffer that overflowed within the window.
        let lower = as_of.0.saturating_sub(HOUR_MS);
        if lower < state.liq_pruned_before.0 {
            return None;
        }

        let (mut long, mut short) = (0.0, 0.0);
        for liq in state
            .liquidations
            .iter()
            .filter(|liq| liq.time.0 >= lower && liq.time <= as_of)
        {
            match liq.side {
                LiquidatedSide::Long => long += liq.notional_usd,
                LiquidatedSide::Short => short += liq.notional_usd,
            }
        }
        Some((long, short))
    }

    /// Ranks tickers by `metric`. Rows are sorted by sort value descending,
    /// then turnover descending, then symbol ascending. `limit` truncates the
    /// rows. Percentiles use every eligible row, not only those returned.
    pub fn report(
        &self,
        metric: ScanMetric,
        filter: &ScanFilter,
        as_of: UnixMs,
        limit: usize,
    ) -> ScanReport {
        let mut report = ScanReport {
            metric,
            as_of,
            rows: Vec::new(),
            excluded_stale: 0,
            excluded_turnover: 0,
            missing_metric: 0,
        };
        let mut ranked: Vec<Ranked> = Vec::new();

        for (ticker, state) in &self.tickers {
            let Some(latest) = state.latest.as_ref() else {
                continue;
            };
            let (turnover, age_ms) = match gate(filter, ticker, latest, as_of) {
                Gate::Venue => continue,
                Gate::Stale => {
                    report.excluded_stale += 1;
                    continue;
                }
                Gate::Turnover => {
                    report.excluded_turnover += 1;
                    continue;
                }
                Gate::Pass { turnover, age_ms } => (turnover, age_ms),
            };
            let Some(value) = self.value_in(ticker, state, metric, as_of) else {
                report.missing_metric += 1;
                continue;
            };

            let mut values = [None; ScanMetric::COUNT];
            for m in ScanMetric::ALL {
                values[m.index()] = self.value_in(ticker, state, m, as_of);
            }
            let (long, short) = self
                .liquidation_totals(state, ticker, as_of)
                .map_or((None, None), |(l, s)| (Some(l), Some(s)));

            ranked.push(Ranked {
                key: metric.sort_key(value),
                turnover,
                row: ScanRow {
                    ticker: *ticker,
                    time: latest.time,
                    age_ms,
                    mark_price: latest.mark_price,
                    values,
                    percentile: None,
                    long_liquidation_usd: long,
                    short_liquidation_usd: short,
                },
            });
        }

        assign_percentiles(&mut ranked);
        ranked.sort_unstable_by(|a, b| {
            b.key
                .total_cmp(&a.key)
                .then_with(|| b.turnover.total_cmp(&a.turnover))
                .then_with(|| symbol_cmp(&a.row.ticker, &b.row.ticker))
        });
        report.rows = ranked.into_iter().take(limit).map(|r| r.row).collect();
        report
    }

    /// Close time of the last closed bar behind the relative volume value at
    /// `as_of`. `None` exactly when `value(.., RelativeVolume, as_of)` is `None`.
    pub fn bars_closed_at(&self, ticker: &Ticker, as_of: UnixMs) -> Option<UnixMs> {
        self.value(ticker, ScanMetric::RelativeVolume, as_of)?;
        let state = self.tickers.get(ticker)?;
        bar_stats(state, as_of).map(|stats| stats.last_close)
    }

    /// Data time behind the open interest change at `as_of`: the snapshot time,
    /// or the newest ingested point. `None` exactly when
    /// `value(.., OpenInterestChange1h, as_of)` is `None`.
    pub fn open_interest_at(&self, ticker: &Ticker, as_of: UnixMs) -> Option<UnixMs> {
        let state = self.tickers.get(ticker)?;
        open_interest_change(state, as_of).map(|(_, time)| time)
    }

    /// Tickers that pass the filter, highest 24h turnover first.
    pub fn candidates_for_bars(
        &self,
        filter: &ScanFilter,
        as_of: UnixMs,
        limit: usize,
    ) -> Vec<Ticker> {
        let mut found: Vec<(f64, Ticker)> = self
            .tickers
            .iter()
            .filter_map(|(ticker, state)| {
                let latest = state.latest.as_ref()?;
                match gate(filter, ticker, latest, as_of) {
                    Gate::Pass { turnover, .. } => Some((turnover, *ticker)),
                    _ => None,
                }
            })
            .collect();
        found.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then_with(|| symbol_cmp(&a.1, &b.1)));
        found.into_iter().take(limit).map(|(_, t)| t).collect()
    }
}

fn assign_percentiles(ranked: &mut [Ranked]) {
    let mut by_exchange: HashMap<Exchange, Vec<f64>> = HashMap::new();
    for r in ranked.iter() {
        by_exchange
            .entry(r.row.ticker.exchange)
            .or_default()
            .push(r.key);
    }
    for keys in by_exchange.values_mut() {
        keys.sort_unstable_by(f64::total_cmp);
    }
    for r in ranked.iter_mut() {
        let key = r.key;
        let keys = &by_exchange[&r.row.ticker.exchange];
        r.row.percentile = (keys.len() >= MIN_PERCENTILE_ROWS).then(|| {
            let at_or_below = keys.partition_point(|k| *k <= key);
            at_or_below as f64 / keys.len() as f64
        });
    }
}

/// The latest snapshot, if it is not newer than `as_of`.
fn current(state: &TickerState, as_of: UnixMs) -> Option<&PerpSnapshot> {
    state.latest.as_ref().filter(|snap| snap.time <= as_of)
}

/// Open interest in coins: USD open interest over mark price. Both inputs must
/// be finite and positive.
fn open_interest_coins(snap: &PerpSnapshot) -> Option<f64> {
    let usd = snap
        .open_interest_usd
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let mark = snap.mark_price.filter(|v| v.is_finite() && *v > 0.0)?;
    Some(usd / mark).filter(|coins| coins.is_finite())
}

/// Open interest change in coins at `as_of`, with the data time behind it.
/// The latest snapshot is used when it has a baseline. Otherwise the newest
/// ingested change is used, if it is not older than `OPEN_INTEREST_MAX_AGE_MS`.
fn open_interest_change(state: &TickerState, as_of: UnixMs) -> Option<(f64, UnixMs)> {
    let from_snapshot = current(state, as_of).and_then(|snap| {
        let now = open_interest_coins(snap)?;
        let base = baseline(state, snap.time)?.open_interest_coins?;
        Some((now / base - 1.0, snap.time))
    });
    from_snapshot.filter(|(v, _)| v.is_finite()).or_else(|| {
        let ingested = state.open_interest?;
        let change = ingested.change?;
        let age = as_of.0.checked_sub(ingested.time.0)?;
        (age <= OPEN_INTEREST_MAX_AGE_MS && change.is_finite()).then_some((change, ingested.time))
    })
}

/// The retained sample nearest one hour before `reference`, within the
/// accepted window. Ties go to the older sample.
fn baseline(state: &TickerState, reference: UnixMs) -> Option<&Sample> {
    state
        .samples
        .iter()
        .filter_map(|sample| {
            let age = reference.0.checked_sub(sample.time.0)?;
            (BASELINE_MIN_AGE_MS..=BASELINE_MAX_AGE_MS)
                .contains(&age)
                .then(|| (age.abs_diff(BASELINE_TARGET_AGE_MS), sample))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, sample)| sample)
}

/// The bar stats behind the bar metrics at `as_of`: the newest closed bar set
/// (shortest timeframe on ties), if it is not in the future and not older
/// than two of its timeframes.
fn bar_stats(state: &TickerState, as_of: UnixMs) -> Option<&BarStats> {
    let stats = state
        .bars
        .iter()
        .max_by_key(|b| (b.last_close, Reverse(b.timeframe_ms)))?;
    if as_of < stats.last_close {
        return None;
    }
    if as_of.0 - stats.last_close.0 > 2 * stats.timeframe_ms {
        return None;
    }
    Some(stats)
}

fn bar_value(state: &TickerState, metric: ScanMetric, as_of: UnixMs) -> Option<f64> {
    let stats = bar_stats(state, as_of)?;
    match metric {
        ScanMetric::RelativeVolume => stats.relative_volume,
        ScanMetric::VolatilityExpansion => stats.volatility_expansion,
        ScanMetric::FlowPressure => stats.flow_pressure,
        _ => None,
    }
}

fn spread_bps(snap: &PerpSnapshot) -> Option<f64> {
    let (bid, _) = snap.bid?;
    let (ask, _) = snap.ask?;
    if !(bid > 0.0 && ask > 0.0) || ask < bid {
        return None;
    }
    let mid = (ask + bid) / 2.0;
    Some((ask - bid) / mid * 10_000.0)
}

fn book_imbalance(snap: &PerpSnapshot) -> Option<f64> {
    let (_, bid_qty) = snap.bid?;
    let (_, ask_qty) = snap.ask?;
    if bid_qty < 0.0 || ask_qty < 0.0 {
        return None;
    }
    let total = bid_qty + ask_qty;
    (total > 0.0).then(|| (bid_qty - ask_qty) / total)
}

/// True when every bar in `window` starts one timeframe after the previous.
fn consecutive(window: &[Kline], timeframe_ms: u64) -> bool {
    window
        .windows(2)
        .all(|pair| pair[0].time.0.saturating_add(timeframe_ms) == pair[1].time.0)
}

/// Last closed bar's volume over the mean of the 20 before it. `bars` is
/// sorted and closed.
fn relative_volume(bars: &[Kline], timeframe_ms: u64) -> Option<f64> {
    if bars.len() < REL_VOLUME_WINDOW {
        return None;
    }
    let window = &bars[bars.len() - REL_VOLUME_WINDOW..];
    if !consecutive(window, timeframe_ms) {
        return None;
    }
    let (current, previous) = window.split_last()?;
    let baseline_sum: f64 = previous.iter().map(|b| b.volume.total().to_f64()).sum();
    let mean = baseline_sum / REL_VOLUME_BASELINE as f64;
    (mean > 0.0).then(|| current.volume.total().to_f64() / mean)
}

fn true_range(bar: &Kline, prev_close: f64) -> f64 {
    let high = bar.high.to_f64();
    let low = bar.low.to_f64();
    (high - low)
        .max((high - prev_close).abs())
        .max((low - prev_close).abs())
}

/// Mean true range of the last 5 closed bars over the mean of the 20 before
/// them. Needs 26 consecutive closed bars so every bar has a previous close.
fn volatility_expansion(bars: &[Kline], timeframe_ms: u64) -> Option<f64> {
    if bars.len() < VOLATILITY_WINDOW {
        return None;
    }
    let window = &bars[bars.len() - VOLATILITY_WINDOW..];
    if !consecutive(window, timeframe_ms) {
        return None;
    }
    let ranges: Vec<f64> = window
        .windows(2)
        .map(|pair| true_range(&pair[1], pair[0].close.to_f64()))
        .collect();
    let (baseline_part, recent) = ranges.split_at(ranges.len() - VOLATILITY_RECENT);
    debug_assert_eq!(baseline_part.len(), VOLATILITY_BASELINE);

    let recent_mean = recent.iter().sum::<f64>() / VOLATILITY_RECENT as f64;
    let baseline_mean = baseline_part.iter().sum::<f64>() / VOLATILITY_BASELINE as f64;
    (baseline_mean > 0.0).then(|| recent_mean / baseline_mean)
}

/// Net buy minus sell over total volume across the last 5 closed bars. Every
/// bar must be directional.
fn flow_pressure(bars: &[Kline], timeframe_ms: u64) -> Option<f64> {
    if bars.len() < FLOW_WINDOW {
        return None;
    }
    let window = &bars[bars.len() - FLOW_WINDOW..];
    if !consecutive(window, timeframe_ms) {
        return None;
    }
    let (mut net, mut gross) = (0.0, 0.0);
    for bar in window {
        let buy = bar.volume.buy_qty()?.to_f64();
        let sell = bar.volume.sell_qty()?.to_f64();
        net += buy - sell;
        gross += buy + sell;
    }
    (gross > 0.0).then(|| net / gross)
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::Volume;
    use exchange::unit::price::Price;
    use exchange::unit::qty::Qty;
    use std::collections::HashSet;
    use std::sync::Arc;

    const MIN: u64 = MINUTE_MS;
    const LIVE_SKEW_MS: u64 = 5_000;

    fn ticker(symbol: &str) -> Ticker {
        Ticker::new(symbol, Exchange::BinanceLinear)
    }

    fn btc() -> Ticker {
        ticker("BTCUSDT")
    }

    /// A snapshot with 10M turnover so it passes the default filter.
    fn perp(ticker: Ticker, time: u64) -> PerpSnapshot {
        let mut snap = PerpSnapshot::new(ticker, UnixMs(time));
        snap.turnover_24h_usd = Some(10_000_000.0);
        snap
    }

    fn kline(time: u64, open: f64, high: f64, low: f64, close: f64, volume: Volume) -> Kline {
        Kline {
            time: UnixMs(time),
            open: Price::from_f64(open),
            high: Price::from_f64(high),
            low: Price::from_f64(low),
            close: Price::from_f64(close),
            volume,
        }
    }

    fn total_bar(time: u64, volume: f64) -> Kline {
        kline(
            time,
            100.0,
            100.0,
            100.0,
            100.0,
            Volume::TotalOnly(Qty::from_f64(volume)),
        )
    }

    fn liq(ticker: Ticker, time: u64, side: LiquidatedSide, notional: f64) -> Liquidation {
        Liquidation {
            ticker,
            time: UnixMs(time),
            side,
            price: 100.0,
            notional_usd: notional,
        }
    }

    fn assert_close(actual: Option<f64>, expected: f64) {
        match actual {
            Some(v) => assert!((v - expected).abs() < 1e-9, "expected {expected}, got {v}"),
            None => panic!("expected {expected}, got None"),
        }
    }

    /// 21 one-minute bars: 20 at volume 10, the last at 30.
    fn relvol_bars(count: usize) -> Vec<Kline> {
        (0..count)
            .map(|i| {
                let volume = if i == 20 { 30.0 } else { 10.0 };
                total_bar(i as u64 * MIN, volume)
            })
            .collect()
    }

    /// 26 bars at range 1, except the last 5 which have range 3 around a
    /// close of 100. True ranges: 1.0 for the baseline, 3.0 for the recent.
    fn volatility_bars(count: usize) -> Vec<Kline> {
        (0..count)
            .map(|i| {
                let (high, low) = if i >= 21 {
                    (102.0, 99.0)
                } else {
                    (100.5, 99.5)
                };
                kline(
                    i as u64 * MIN,
                    100.0,
                    high,
                    low,
                    100.0,
                    Volume::TotalOnly(Qty::from_f64(1.0)),
                )
            })
            .collect()
    }

    fn directional_bar(time: u64, buy: f64, sell: f64) -> Kline {
        kline(
            time,
            100.0,
            100.0,
            100.0,
            100.0,
            Volume::BuySell(Qty::from_f64(buy), Qty::from_f64(sell)),
        )
    }

    // ---- metrics and formatting -------------------------------------------

    #[test]
    fn metric_table_is_consistent() {
        assert_eq!(ScanMetric::ALL.len(), ScanMetric::COUNT);
        for (i, metric) in ScanMetric::ALL.iter().enumerate() {
            assert_eq!(metric.index(), i);
            assert!(!metric.label().is_empty());
        }
    }

    #[test]
    fn default_filter_values() {
        let filter = ScanFilter::default();
        assert_eq!(filter.min_turnover_usd, 5_000_000.0);
        assert_eq!(filter.max_age_ms, 180_000);
        assert!(filter.venues.is_empty());
    }

    #[test]
    fn formatting() {
        assert_eq!(ScanMetric::RelativeVolume.format(3.0), "3.00x");
        assert_eq!(ScanMetric::FlowPressure.format(0.5), "+0.50");
        assert_eq!(ScanMetric::Premium.format(0.0012), "+0.120%");
        assert_eq!(ScanMetric::FundingRate8h.format(0.0001), "+0.0100%");
        assert_eq!(ScanMetric::SpreadBps.format(2.5), "2.50 bps");
        assert_eq!(ScanMetric::Turnover24h.format(12_345_678.0), "$12.35M");
        assert_eq!(ScanMetric::Turnover24h.format(999.0), "$999");
        assert_eq!(ScanMetric::LiquidationUsd1h.format(1500.0), "$1.5K");
        assert_eq!(ScanMetric::LiquidationUsd1h.format(-2_000_000.0), "-$2.00M");
        assert_eq!(ScanMetric::Turnover24h.format(f64::NAN), "n/a");
    }

    #[test]
    fn sort_key_is_signed_only_for_turnover_and_relative_volume() {
        assert_eq!(ScanMetric::RelativeVolume.sort_key(-2.0), -2.0);
        assert_eq!(ScanMetric::Turnover24h.sort_key(5.0), 5.0);
        assert_eq!(ScanMetric::PriceChange24h.sort_key(-0.07), 0.07);
    }

    // ---- snapshots --------------------------------------------------------

    #[test]
    fn report_excludes_every_snapshot_after_as_of() {
        let as_of = UnixMs(21 * MIN);
        let mut scanner = MarketScanner::default();
        let exact = perp(ticker("EXACTUSDT"), as_of.0);
        let ahead = perp(ticker("AHEADUSDT"), as_of.0 + 1);
        let skew = perp(ticker("SKEWUSDT"), as_of.0 + LIVE_SKEW_MS);
        let far = perp(ticker("FARUSDT"), as_of.0 + LIVE_SKEW_MS + 1);
        scanner.ingest_snapshots(&[exact, ahead, skew, far]);

        // Bars exist for the future snapshots so non-snapshot metrics would
        // leak future row metadata if gate() allowed snap.time > as_of.
        let bars = relvol_bars(21);
        for sym in ["EXACTUSDT", "AHEADUSDT", "SKEWUSDT", "FARUSDT"] {
            scanner.ingest_bars(ticker(sym), MIN, &bars, as_of);
        }

        let price_report = scanner.report(
            ScanMetric::PriceChange24h,
            &ScanFilter::default(),
            as_of,
            10,
        );
        assert_eq!(price_report.excluded_stale, 3);
        assert_eq!(price_report.missing_metric, 1);
        assert!(price_report.rows.is_empty());

        let bar_report = scanner.report(
            ScanMetric::RelativeVolume,
            &ScanFilter::default(),
            as_of,
            10,
        );
        assert_eq!(bar_report.excluded_stale, 3);
        assert_eq!(bar_report.rows.len(), 1);
        assert_eq!(bar_report.rows[0].ticker, ticker("EXACTUSDT"));
        assert_eq!(bar_report.rows[0].age_ms, 0);

        let candidates = scanner.candidates_for_bars(&ScanFilter::default(), as_of, 10);
        assert_eq!(candidates, vec![ticker("EXACTUSDT")]);
    }

    #[test]
    fn ingest_snapshots_evicts_entries_without_latest_snapshot() {
        let mut scanner = MarketScanner::default();
        let orphan = ticker("ORPHANUSDT");
        let kept = ticker("KEPTUSDT");
        scanner.ingest_bars(orphan, MIN, &relvol_bars(21), UnixMs(21 * MIN));
        assert!(scanner.tickers.contains_key(&orphan));

        scanner.ingest_snapshots(&[perp(kept, 21 * MIN)]);
        assert!(!scanner.tickers.contains_key(&orphan));
        assert!(scanner.tickers.contains_key(&kept));
    }

    #[test]
    fn stale_snapshots_are_ignored() {
        let mut scanner = MarketScanner::default();
        let mut first = perp(btc(), 100);
        first.mark_price = Some(1.0);
        let mut same_time = perp(btc(), 100);
        same_time.mark_price = Some(2.0);
        let mut older = perp(btc(), 99);
        older.mark_price = Some(3.0);

        scanner.ingest_snapshots(&[first]);
        scanner.ingest_snapshots(&[same_time, older]);
        assert_eq!(scanner.latest(&btc()).unwrap().mark_price, Some(1.0));
    }

    #[test]
    fn premium_and_funding_are_scaled_or_none() {
        let mut scanner = MarketScanner::default();
        let mut snap = perp(btc(), 1000);
        snap.mark_price = Some(101.0);
        snap.index_price = Some(100.0);
        snap.funding_rate = Some(0.0004);
        snap.funding_interval_hours = Some(4.0);
        scanner.ingest_snapshots(&[snap]);

        assert_close(
            scanner.value(&btc(), ScanMetric::Premium, UnixMs(1000)),
            0.01,
        );
        assert_close(
            scanner.value(&btc(), ScanMetric::FundingRate8h, UnixMs(1000)),
            0.0008,
        );

        let mut missing = perp(ticker("ETHUSDT"), 1000);
        missing.mark_price = Some(101.0);
        scanner.ingest_snapshots(&[missing]);
        let eth = ticker("ETHUSDT");
        assert_eq!(scanner.value(&eth, ScanMetric::Premium, UnixMs(1000)), None);
        assert_eq!(
            scanner.value(&eth, ScanMetric::FundingRate8h, UnixMs(1000)),
            None
        );
    }

    #[test]
    fn value_is_none_when_latest_is_after_as_of() {
        let mut scanner = MarketScanner::default();
        let mut snap = perp(btc(), 1000);
        snap.price_change_24h = Some(0.05);
        scanner.ingest_snapshots(&[snap]);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::PriceChange24h, UnixMs(999)),
            None
        );
        assert_close(
            scanner.value(&btc(), ScanMetric::PriceChange24h, UnixMs(1000)),
            0.05,
        );
    }

    #[test]
    fn spread_bps_exact_crossed_and_missing() {
        let mut scanner = MarketScanner::default();
        let mut snap = perp(btc(), 1000);
        snap.bid = Some((99.0, 1.0));
        snap.ask = Some((101.0, 1.0));
        scanner.ingest_snapshots(&[snap]);
        assert_close(
            scanner.value(&btc(), ScanMetric::SpreadBps, UnixMs(1000)),
            200.0,
        );

        let mut crossed = perp(ticker("CROSSUSDT"), 1000);
        crossed.bid = Some((101.0, 1.0));
        crossed.ask = Some((99.0, 1.0));
        let mut no_ask = perp(ticker("NOASKUSDT"), 1000);
        no_ask.bid = Some((99.0, 1.0));
        scanner.ingest_snapshots(&[crossed, no_ask]);
        assert_eq!(
            scanner.value(&ticker("CROSSUSDT"), ScanMetric::SpreadBps, UnixMs(1000)),
            None
        );
        assert_eq!(
            scanner.value(&ticker("NOASKUSDT"), ScanMetric::SpreadBps, UnixMs(1000)),
            None
        );
    }

    #[test]
    fn book_imbalance_exact_and_empty_book() {
        let mut scanner = MarketScanner::default();
        let mut snap = perp(btc(), 1000);
        snap.bid = Some((100.0, 3.0));
        snap.ask = Some((101.0, 1.0));
        let mut empty = perp(ticker("EMPTYUSDT"), 1000);
        empty.bid = Some((100.0, 0.0));
        empty.ask = Some((101.0, 0.0));
        scanner.ingest_snapshots(&[snap, empty]);
        assert_close(
            scanner.value(&btc(), ScanMetric::BookImbalance, UnixMs(1000)),
            0.5,
        );
        assert_eq!(
            scanner.value(
                &ticker("EMPTYUSDT"),
                ScanMetric::BookImbalance,
                UnixMs(1000)
            ),
            None
        );
    }

    /// Feeds one snapshot at `time` with the given open interest in USD at a
    /// mark price of 1, so USD and coins are equal.
    fn oi_snapshot(ticker: Ticker, time: u64, oi: f64) -> PerpSnapshot {
        let mut snap = perp(ticker, time);
        snap.open_interest_usd = Some(oi);
        snap.mark_price = Some(1.0);
        snap
    }

    /// A snapshot with open interest in USD and a mark price.
    fn oi_priced(ticker: Ticker, time: u64, oi_usd: f64, mark: f64) -> PerpSnapshot {
        let mut snap = perp(ticker, time);
        snap.open_interest_usd = Some(oi_usd);
        snap.mark_price = Some(mark);
        snap
    }

    fn oi_points(points: &[(u64, f64)]) -> Vec<OpenInterest> {
        points
            .iter()
            .map(|&(time, value)| OpenInterest {
                time: UnixMs(time),
                value,
            })
            .collect()
    }

    #[test]
    fn oi_change_uses_sample_one_hour_earlier() {
        let mut scanner = MarketScanner::default();
        // Samples at 0, 5, ..., 55 min. The 60 min snapshot comes next.
        let snaps: Vec<PerpSnapshot> = (0..=11u64)
            .map(|i| oi_snapshot(btc(), i * 5 * MIN, 100.0 + i as f64 * 5.0))
            .collect();
        scanner.ingest_snapshots(&snaps);
        // Latest is at 60 min with OI 110; the sample at 0 min has OI 100.
        scanner.ingest_snapshots(&[oi_snapshot(btc(), 60 * MIN, 110.0)]);
        assert_close(
            scanner.value(&btc(), ScanMetric::OpenInterestChange1h, UnixMs(60 * MIN)),
            0.1,
        );
    }

    #[test]
    fn oi_baseline_window_edges() {
        // Baseline sample at 0 min. The current snapshot sits 49, 50, 75 and
        // 76 minutes later.
        let check = |age_min: u64| {
            let mut scanner = MarketScanner::default();
            scanner.ingest_snapshots(&[oi_snapshot(btc(), 0, 100.0)]);
            scanner.ingest_snapshots(&[oi_snapshot(btc(), age_min * MIN, 200.0)]);
            scanner.value(
                &btc(),
                ScanMetric::OpenInterestChange1h,
                UnixMs(age_min * MIN),
            )
        };
        assert_eq!(check(49), None);
        assert_close(check(50), 1.0);
        assert_close(check(75), 1.0);
        assert_eq!(check(76), None);
    }

    #[test]
    fn oi_change_none_without_baseline_value() {
        let mut scanner = MarketScanner::default();
        let mut base = perp(btc(), 0);
        base.open_interest_usd = None;
        scanner.ingest_snapshots(&[base, oi_snapshot(btc(), 60 * MIN, 150.0)]);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::OpenInterestChange1h, UnixMs(60 * MIN)),
            None
        );
    }

    #[test]
    fn oi_change_is_in_coins_so_price_alone_is_zero() {
        let mut scanner = MarketScanner::default();
        // 1000 USD at 100 is 10 coins. An hour later the price doubled and the
        // coins did not move, so the USD open interest doubled.
        scanner.ingest_snapshots(&[oi_priced(btc(), 0, 1000.0, 100.0)]);
        scanner.ingest_snapshots(&[oi_priced(btc(), 60 * MIN, 2000.0, 200.0)]);
        assert_close(
            scanner.value(&btc(), ScanMetric::OpenInterestChange1h, UnixMs(60 * MIN)),
            0.0,
        );
    }

    #[test]
    fn oi_change_counts_coin_growth_at_new_price() {
        let mut scanner = MarketScanner::default();
        // Coins go from 10 to 20 while the price doubles: +100%.
        scanner.ingest_snapshots(&[oi_priced(btc(), 0, 1000.0, 100.0)]);
        scanner.ingest_snapshots(&[oi_priced(btc(), 60 * MIN, 4000.0, 200.0)]);
        assert_close(
            scanner.value(&btc(), ScanMetric::OpenInterestChange1h, UnixMs(60 * MIN)),
            1.0,
        );
    }

    #[test]
    fn oi_change_needs_positive_finite_mark_price() {
        let mut scanner = MarketScanner::default();
        let mut no_mark = perp(btc(), 0);
        no_mark.open_interest_usd = Some(1000.0);
        let mut zero_mark = perp(ticker("ETHUSDT"), 0);
        zero_mark.open_interest_usd = Some(1000.0);
        zero_mark.mark_price = Some(0.0);
        let eth_now = oi_priced(ticker("ETHUSDT"), 60 * MIN, 2000.0, 100.0);
        scanner.ingest_snapshots(&[no_mark, zero_mark]);
        scanner.ingest_snapshots(&[oi_priced(btc(), 60 * MIN, 2000.0, 100.0), eth_now]);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::OpenInterestChange1h, UnixMs(60 * MIN)),
            None
        );
        assert_eq!(
            scanner.value(
                &ticker("ETHUSDT"),
                ScanMetric::OpenInterestChange1h,
                UnixMs(60 * MIN)
            ),
            None
        );
    }

    #[test]
    fn funding_change_uses_same_baseline_rules() {
        let mut scanner = MarketScanner::default();
        let mut base = perp(btc(), 0);
        base.funding_rate = Some(0.0001);
        base.funding_interval_hours = Some(8.0);
        let mut now = perp(btc(), 60 * MIN);
        now.funding_rate = Some(0.0003);
        now.funding_interval_hours = Some(8.0);
        scanner.ingest_snapshots(&[base, now]);
        assert_close(
            scanner.value(&btc(), ScanMetric::FundingChange1h, UnixMs(60 * MIN)),
            0.0002,
        );
    }

    #[test]
    fn samples_are_spaced_and_capped_and_latest_kept_separately() {
        let mut scanner = MarketScanner::default();
        let snaps: Vec<PerpSnapshot> = (0..=180u64).map(|m| perp(btc(), m * MIN)).collect();
        scanner.ingest_snapshots(&snaps);

        let state = &scanner.tickers[&btc()];
        assert_eq!(state.samples.len(), MAX_SAMPLES);
        let times: Vec<u64> = state.samples.iter().map(|s| s.time.0).collect();
        assert!(times.windows(2).all(|w| w[1] - w[0] >= SAMPLE_SPACING_MS));
        assert_eq!(state.latest.unwrap().time, UnixMs(180 * MIN));
    }

    #[test]
    fn tickers_older_than_24h_are_dropped() {
        let mut scanner = MarketScanner::default();
        let a = ticker("AAAUSDT");
        let b = ticker("BBBUSDT");
        scanner.ingest_snapshots(&[perp(a, 0)]);
        scanner.ingest_snapshots(&[perp(b, DAY_MS)]);
        assert!(scanner.latest(&a).is_some(), "exactly 24h old is kept");

        scanner.ingest_snapshots(&[perp(b, DAY_MS + 1)]);
        assert!(scanner.latest(&a).is_none());
        assert!(scanner.latest(&b).is_some());
    }

    // ---- bars -------------------------------------------------------------

    #[test]
    fn relative_volume_exact() {
        let mut scanner = MarketScanner::default();
        let bars = relvol_bars(21);
        let as_of = UnixMs(21 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_close(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            3.0,
        );
    }

    #[test]
    fn relative_volume_needs_21_bars() {
        let mut scanner = MarketScanner::default();
        let bars = relvol_bars(20);
        let as_of = UnixMs(20 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            None
        );
    }

    #[test]
    fn bars_closed_at_is_last_closed_bar_behind_relative_volume() {
        let mut scanner = MarketScanner::default();
        let bars = relvol_bars(21);
        let as_of = UnixMs(21 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(
            scanner.bars_closed_at(&btc(), as_of),
            Some(UnixMs(21 * MIN))
        );

        // Same bars, later read: still the same close until the two-bar limit.
        assert_eq!(
            scanner.bars_closed_at(&btc(), UnixMs(23 * MIN)),
            Some(UnixMs(21 * MIN))
        );
        assert_eq!(scanner.bars_closed_at(&btc(), UnixMs(23 * MIN + 1)), None);
        // Before the close nothing is closed yet.
        assert_eq!(scanner.bars_closed_at(&btc(), UnixMs(21 * MIN - 1)), None);
    }

    #[test]
    fn bars_closed_at_none_exactly_when_relative_volume_is_none() {
        let mut scanner = MarketScanner::default();
        // 20 bars: no baseline, so relative volume is None although bars exist.
        let bars = relvol_bars(20);
        let as_of = UnixMs(20 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            None
        );
        assert_eq!(scanner.bars_closed_at(&btc(), as_of), None);
        assert_eq!(scanner.bars_closed_at(&ticker("NOPEUSDT"), as_of), None);
    }

    #[test]
    fn relative_volume_none_when_baseline_mean_is_zero() {
        let mut scanner = MarketScanner::default();
        let bars: Vec<Kline> = (0..21u64)
            .map(|i| total_bar(i * MIN, if i == 20 { 5.0 } else { 0.0 }))
            .collect();
        let as_of = UnixMs(21 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            None
        );
    }

    #[test]
    fn gap_inside_window_gives_none_gap_outside_is_ignored() {
        let mut scanner = MarketScanner::default();
        let mut bars = relvol_bars(22);
        // Drop bar 5: inside the 21-bar window ending at bar 21.
        bars.remove(5);
        let as_of = UnixMs(22 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            None
        );

        // Drop bar 0 instead: the 21-bar window (bars 1..=21) is consecutive.
        // Current bar 21 has volume 10; baseline bars 1..=20 sum to 220, mean 11.
        let mut scanner = MarketScanner::default();
        let mut bars = relvol_bars(22);
        bars.remove(0);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_close(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            10.0 / 11.0,
        );
    }

    #[test]
    fn unclosed_bar_is_ignored() {
        // Bar 21 closes at 22 min. At 22 min - 1 ms it is still open.
        let mut bars = relvol_bars(21);
        bars.push(total_bar(21 * MIN, 1000.0));
        let mut scanner = MarketScanner::default();
        let as_of = UnixMs(22 * MIN - 1);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        // Last closed bar is 20 (volume 30) over bars 0..=19 (volume 10).
        assert_close(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            3.0,
        );

        // Once bar 21 closes, it becomes the current bar: 1000 over the mean
        // of bars 1..=20 (19 x 10 + 30 = 220, mean 11).
        let as_of = UnixMs(22 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_close(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            1000.0 / 11.0,
        );
    }

    #[test]
    fn bar_values_expire_after_two_timeframes() {
        let mut scanner = MarketScanner::default();
        let bars = relvol_bars(21);
        let last_close = 21 * MIN;
        scanner.ingest_bars(btc(), MIN, &bars, UnixMs(last_close));
        let at = |ms: u64| scanner.value(&btc(), ScanMetric::RelativeVolume, UnixMs(ms));
        assert!(at(last_close).is_some());
        assert!(at(last_close + 2 * MIN).is_some());
        assert_eq!(at(last_close + 2 * MIN + 1), None);
        // Before the last close, nothing is known yet.
        assert_eq!(at(last_close - 1), None);
    }

    #[test]
    fn bars_are_sorted_and_deduplicated_later_entry_wins() {
        let mut scanner = MarketScanner::default();
        let mut input = vec![total_bar(20 * MIN, 999.0)];
        input.extend(relvol_bars(21).into_iter().rev());
        let as_of = UnixMs(21 * MIN);
        scanner.ingest_bars(btc(), MIN, &input, as_of);
        assert_close(
            scanner.value(&btc(), ScanMetric::RelativeVolume, as_of),
            3.0,
        );
    }

    #[test]
    fn volatility_expansion_exact() {
        let mut scanner = MarketScanner::default();
        let bars = volatility_bars(26);
        let as_of = UnixMs(26 * MIN);
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_close(
            scanner.value(&btc(), ScanMetric::VolatilityExpansion, as_of),
            3.0,
        );
    }

    #[test]
    fn volatility_expansion_needs_26_bars_and_no_gap() {
        let as_of = UnixMs(25 * MIN);
        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &volatility_bars(25), as_of);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::VolatilityExpansion, as_of),
            None
        );

        let mut bars = volatility_bars(27);
        bars.remove(10);
        let as_of = UnixMs(27 * MIN);
        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(
            scanner.value(&btc(), ScanMetric::VolatilityExpansion, as_of),
            None
        );
    }

    #[test]
    fn true_range_uses_previous_close() {
        let bar = kline(0, 101.0, 101.0, 100.5, 100.8, Volume::empty_total());
        assert_close(Some(true_range(&bar, 100.0)), 1.0);
        let bar = kline(0, 100.0, 100.2, 99.8, 100.0, Volume::empty_total());
        assert_close(Some(true_range(&bar, 99.0)), 1.2);
    }

    #[test]
    fn flow_pressure_exact_and_signed() {
        let as_of = UnixMs(5 * MIN);
        let buys: Vec<Kline> = (0..5u64)
            .map(|i| directional_bar(i * MIN, 3.0, 1.0))
            .collect();
        let sells: Vec<Kline> = (0..5u64)
            .map(|i| directional_bar(i * MIN, 1.0, 3.0))
            .collect();
        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &buys, as_of);
        assert_close(scanner.value(&btc(), ScanMetric::FlowPressure, as_of), 0.5);

        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &sells, as_of);
        assert_close(scanner.value(&btc(), ScanMetric::FlowPressure, as_of), -0.5);
    }

    #[test]
    fn flow_pressure_none_when_any_bar_is_not_directional() {
        let as_of = UnixMs(5 * MIN);
        let mut bars: Vec<Kline> = (0..5u64)
            .map(|i| directional_bar(i * MIN, 3.0, 1.0))
            .collect();
        bars[2] = total_bar(2 * MIN, 4.0);
        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(scanner.value(&btc(), ScanMetric::FlowPressure, as_of), None);
    }

    #[test]
    fn flow_pressure_gap_and_short_history() {
        let as_of = UnixMs(6 * MIN);
        let mut bars: Vec<Kline> = (0..6u64)
            .map(|i| directional_bar(i * MIN, 3.0, 1.0))
            .collect();
        bars.remove(3);
        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(scanner.value(&btc(), ScanMetric::FlowPressure, as_of), None);

        let as_of = UnixMs(4 * MIN);
        let bars: Vec<Kline> = (0..4u64)
            .map(|i| directional_bar(i * MIN, 3.0, 1.0))
            .collect();
        let mut scanner = MarketScanner::default();
        scanner.ingest_bars(btc(), MIN, &bars, as_of);
        assert_eq!(scanner.value(&btc(), ScanMetric::FlowPressure, as_of), None);
    }

    // ---- liquidations -----------------------------------------------------

    #[test]
    fn liquidation_totals_window_and_coverage() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_snapshots(&[perp(t, 4_000_000)]);
        scanner.ingest_liquidation(liq(t, 300_000, LiquidatedSide::Long, 1.0));
        scanner.ingest_liquidation(liq(t, 400_000, LiquidatedSide::Short, 2.0));
        scanner.ingest_liquidation(liq(t, 4_000_000, LiquidatedSide::Long, 4.0));

        let as_of = UnixMs(4_000_000);
        let report = scanner.report(
            ScanMetric::LiquidationUsd1h,
            &ScanFilter::default(),
            as_of,
            10,
        );
        let row = &report.rows[0];
        assert_eq!(row.long_liquidation_usd, Some(4.0));
        assert_eq!(row.short_liquidation_usd, Some(2.0));
        assert_close(scanner.value(&t, ScanMetric::LiquidationUsd1h, as_of), 6.0);
    }

    #[test]
    fn liquidation_needs_feed_coverage_one_hour_before_as_of() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.set_liquidation_feed(
            Venue::Binance,
            Some((UnixMs(1000), LiquidationCoverage::All)),
        );
        scanner.ingest_snapshots(&[perp(t, 1000 + HOUR_MS)]);

        let just_short = UnixMs(1000 + HOUR_MS - 1);
        assert_eq!(
            scanner.value(&t, ScanMetric::LiquidationUsd1h, just_short),
            None
        );
        let edge = UnixMs(1000 + HOUR_MS);
        assert_eq!(
            scanner.value(&t, ScanMetric::LiquidationUsd1h, edge),
            Some(0.0)
        );

        // A venue with no feed gives None, not zero.
        let bybit_ticker = Ticker::new("BTCUSDT", Exchange::BybitLinear);
        scanner.ingest_snapshots(&[perp(bybit_ticker, 1000 + HOUR_MS)]);
        assert_eq!(
            scanner.value(&bybit_ticker, ScanMetric::LiquidationUsd1h, edge),
            None
        );

        scanner.set_liquidation_feed(Venue::Binance, None);
        assert_eq!(scanner.value(&t, ScanMetric::LiquidationUsd1h, edge), None);
    }

    #[test]
    fn invalid_liquidation_notional_is_ignored() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_liquidation(liq(t, 10, LiquidatedSide::Long, f64::NAN));
        scanner.ingest_liquidation(liq(t, 10, LiquidatedSide::Long, -5.0));
        scanner.ingest_snapshots(&[perp(t, HOUR_MS)]);
        assert_eq!(
            scanner.value(&t, ScanMetric::LiquidationUsd1h, UnixMs(HOUR_MS)),
            Some(0.0)
        );
    }

    #[test]
    fn liquidation_overflow_blanks_value_then_recovers() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_snapshots(&[perp(t, 3_000_000)]);

        // 2001 events: one more than the cap.
        for i in 0..=LIQUIDATION_CAP as u64 {
            scanner.ingest_liquidation(liq(t, 1_000_000 + i * 1000, LiquidatedSide::Long, 1.0));
        }
        assert!(scanner.liquidation_overflowed(&t));
        let as_of = UnixMs(3_000_000);
        assert_eq!(scanner.value(&t, ScanMetric::LiquidationUsd1h, as_of), None);
        let report = scanner.report(ScanMetric::Turnover24h, &ScanFilter::default(), as_of, 10);
        assert_eq!(report.rows[0].long_liquidation_usd, None);
        assert_eq!(report.rows[0].short_liquidation_usd, None);

        // An event 4 hours later ages out every dropped event, so the flag
        // clears and the window [3.4M, 7M] holds only the new event.
        let later = 7_000_000;
        scanner.ingest_snapshots(&[perp(t, later)]);
        scanner.ingest_liquidation(liq(t, later, LiquidatedSide::Long, 5.0));
        assert!(!scanner.liquidation_overflowed(&t));
        let as_of = UnixMs(later);
        let (long, short) = scanner
            .liquidation_totals(&scanner.tickers[&t], &t, as_of)
            .unwrap();
        assert_eq!((long, short), (5.0, 0.0));
    }

    fn sorted_by_time(scanner: &MarketScanner, ticker: &Ticker) -> bool {
        let times: Vec<UnixMs> = scanner.tickers[ticker]
            .liquidations
            .iter()
            .map(|liq| liq.time)
            .collect();
        times.windows(2).all(|w| w[0] <= w[1])
    }

    #[test]
    fn liquidation_coverage_limits_totals_to_covered_tickers() {
        let mut scanner = MarketScanner::default();
        let covered = btc();
        let uncovered = ticker("ETHUSDT");
        let coverage = LiquidationCoverage::Only(Arc::new(HashSet::from([covered])));
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), coverage)));
        scanner.ingest_snapshots(&[perp(covered, HOUR_MS), perp(uncovered, HOUR_MS)]);

        let at = UnixMs(HOUR_MS);
        assert_eq!(
            scanner.value(&covered, ScanMetric::LiquidationUsd1h, at),
            Some(0.0),
            "covered with no events is zero"
        );
        assert_eq!(
            scanner.value(&uncovered, ScanMetric::LiquidationUsd1h, at),
            None,
            "uncovered is no data, not zero"
        );
    }

    #[test]
    fn liquidation_feeds_are_independent_per_venue() {
        let mut scanner = MarketScanner::default();
        let binance = btc();
        let bybit = Ticker::new("BTCUSDT", Exchange::BybitLinear);
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.set_liquidation_feed(Venue::Bybit, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_snapshots(&[perp(binance, HOUR_MS), perp(bybit, HOUR_MS)]);
        scanner.ingest_liquidation(liq(binance, HOUR_MS, LiquidatedSide::Long, 3.0));

        let at = UnixMs(HOUR_MS);
        assert_eq!(
            scanner.value(&binance, ScanMetric::LiquidationUsd1h, at),
            Some(3.0)
        );
        assert_eq!(
            scanner.value(&bybit, ScanMetric::LiquidationUsd1h, at),
            Some(0.0)
        );

        scanner.set_liquidation_feed(Venue::Bybit, None);
        assert_eq!(
            scanner.value(&bybit, ScanMetric::LiquidationUsd1h, at),
            None
        );
        assert_eq!(
            scanner.value(&binance, ScanMetric::LiquidationUsd1h, at),
            Some(3.0)
        );
    }

    #[test]
    fn late_liquidation_within_hour_is_counted_in_time_order() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_liquidation(liq(t, 4_000_000, LiquidatedSide::Long, 1.0));
        scanner.ingest_liquidation(liq(t, 4_500_000, LiquidatedSide::Long, 4.0));
        // Late by 3.5M ms, but inside the hour before the newest event.
        scanner.ingest_liquidation(liq(t, 1_000_000, LiquidatedSide::Short, 2.0));

        assert!(sorted_by_time(&scanner, &t));
        let (long, short) = scanner
            .liquidation_totals(&scanner.tickers[&t], &t, UnixMs(4_500_000))
            .unwrap();
        assert_eq!((long, short), (5.0, 2.0));
    }

    #[test]
    fn liquidation_older_than_hour_before_newest_is_skipped_harmlessly() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_liquidation(liq(t, 4_000_000, LiquidatedSide::Long, 1.0));
        scanner.ingest_liquidation(liq(t, 4_500_000, LiquidatedSide::Long, 4.0));
        // Cutoff is 900_000. This event is older, so it is not pushed.
        scanner.ingest_liquidation(liq(t, 500_000, LiquidatedSide::Short, 100.0));

        assert_eq!(scanner.tickers[&t].liquidations.len(), 2);
        assert!(sorted_by_time(&scanner, &t));
        // The current window is not marked as pruned, and newer events count.
        let at = UnixMs(4_500_000);
        assert_eq!(
            scanner.value(&t, ScanMetric::LiquidationUsd1h, at),
            Some(5.0)
        );
        assert!(!scanner.liquidation_overflowed(&t));
    }

    #[test]
    fn late_liquidation_at_cap_drops_oldest_not_newest() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        let base = 10_000_000u64;
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        for i in 0..LIQUIDATION_CAP as u64 {
            scanner.ingest_liquidation(liq(t, base + i * 1000, LiquidatedSide::Long, 1.0));
        }
        // In-window late event that sorts second. The buffer goes one over the cap.
        scanner.ingest_liquidation(liq(t, base + 500, LiquidatedSide::Short, 1.0));

        let state = &scanner.tickers[&t];
        assert_eq!(state.liquidations.len(), LIQUIDATION_CAP);
        assert!(sorted_by_time(&scanner, &t));
        assert_eq!(state.liquidations.front().unwrap().time, UnixMs(base + 500));
        assert_eq!(
            state.liquidations.back().unwrap().time,
            UnixMs(base + (LIQUIDATION_CAP as u64 - 1) * 1000),
            "newest event is kept"
        );
        assert!(scanner.liquidation_overflowed(&t));
    }

    // ---- open interest from ingested points -------------------------------

    #[test]
    fn ingested_oi_uses_point_nearest_one_hour_before_newest() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        // Newest at 120 min. Candidates 50, 60 and 70 min before it. 60 wins.
        let points = oi_points(&[
            (70 * MIN, 1000.0),
            (60 * MIN, 100.0),
            (50 * MIN, 5000.0),
            (120 * MIN, 110.0),
        ]);
        scanner.ingest_open_interest(t, &points, UnixMs(120 * MIN));
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(120 * MIN)),
            0.1,
        );
    }

    #[test]
    fn ingested_oi_tie_goes_to_older_point() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        let newest = 120 * MIN;
        // 55 and 65 min before newest are equally near 60 min. The 65 min one
        // is older and wins, so the change is 110 / 100 - 1.
        let points = oi_points(&[
            (newest - 55 * MIN, 200.0),
            (newest - 65 * MIN, 100.0),
            (newest, 110.0),
        ]);
        scanner.ingest_open_interest(t, &points, UnixMs(newest));
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(newest)),
            0.1,
        );
    }

    #[test]
    fn ingested_oi_no_baseline_inside_window_is_none() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        // The only older point is 71 min before newest: outside 50..=70.
        let points = oi_points(&[(49 * MIN, 100.0), (120 * MIN, 110.0)]);
        scanner.ingest_open_interest(t, &points, UnixMs(120 * MIN));
        assert_eq!(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(120 * MIN)),
            None
        );
        assert_eq!(scanner.open_interest_at(&t, UnixMs(120 * MIN)), None);
    }

    #[test]
    fn ingested_oi_sorts_dedups_and_ignores_invalid_values() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        let points = oi_points(&[
            (120 * MIN, 999.0),
            (60 * MIN, f64::NAN),
            (60 * MIN, 0.0),
            (60 * MIN, -1.0),
            (120 * MIN, 110.0), // duplicate, later entry wins
            (60 * MIN, 100.0),
        ]);
        scanner.ingest_open_interest(t, &points, UnixMs(120 * MIN));
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(120 * MIN)),
            0.1,
        );
    }

    #[test]
    fn ingest_liquidation_as_of_rejects_future_events() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        let as_of = UnixMs(4_000_000);
        scanner.set_liquidation_feed(Venue::Binance, Some((UnixMs(0), LiquidationCoverage::All)));
        scanner.ingest_snapshots(&[perp(t, as_of.0)]);
        scanner.ingest_liquidation_as_of(liq(t, as_of.0 - 1_000, LiquidatedSide::Long, 2.0), as_of);
        scanner.ingest_liquidation_as_of(liq(t, as_of.0, LiquidatedSide::Short, 3.0), as_of);

        // Future events — including one within live skew tolerance and one far
        // enough ahead to advance the 1h cutoff — must be rejected outright.
        scanner.ingest_liquidation_as_of(liq(t, as_of.0 + 1, LiquidatedSide::Long, 10.0), as_of);
        scanner.ingest_liquidation_as_of(
            liq(t, as_of.0 + LIVE_SKEW_MS, LiquidatedSide::Long, 20.0),
            as_of,
        );
        scanner.ingest_liquidation_as_of(
            liq(t, as_of.0 + 2 * HOUR_MS, LiquidatedSide::Short, 30.0),
            as_of,
        );

        let state = &scanner.tickers[&t];
        assert_eq!(state.liquidations.len(), 2);
        assert_eq!(state.liq_newest, as_of);
        assert_eq!(state.liq_pruned_before, UnixMs(0));
        assert_close(scanner.value(&t, ScanMetric::LiquidationUsd1h, as_of), 5.0);
    }

    #[test]
    fn ingested_oi_drops_every_point_after_as_of() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        let as_of = UnixMs(120 * MIN);
        // Exact-time points are available, while even a point inside live
        // snapshot skew tolerance must not enter the historical OI state.
        let points = oi_points(&[
            (60 * MIN, 100.0),
            (as_of.0, 110.0),
            (as_of.0 + LIVE_SKEW_MS, 120.0),
        ]);
        scanner.ingest_open_interest(t, &points, as_of);
        assert_eq!(scanner.open_interest_at(&t, as_of), Some(as_of));
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, as_of),
            0.1,
        );

        let mut future_only = MarketScanner::default();
        future_only.ingest_open_interest(
            t,
            &oi_points(&[(60 * MIN, 100.0), (as_of.0 + 1, 110.0)]),
            as_of,
        );
        assert_eq!(future_only.open_interest_at(&t, as_of), None);
        assert_eq!(
            future_only.value(&t, ScanMetric::OpenInterestChange1h, as_of),
            None
        );
    }

    #[test]
    fn ingested_oi_empty_or_newer_rules_on_store() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.ingest_open_interest(t, &[], UnixMs(120 * MIN));
        assert!(
            !scanner.tickers.contains_key(&t),
            "empty input changes nothing"
        );

        scanner.ingest_open_interest(
            t,
            &oi_points(&[(60 * MIN, 100.0), (120 * MIN, 110.0)]),
            UnixMs(120 * MIN),
        );
        // An older newest point does not replace the stored one.
        scanner.ingest_open_interest(
            t,
            &oi_points(&[(0, 100.0), (60 * MIN, 500.0)]),
            UnixMs(120 * MIN),
        );
        assert_eq!(
            scanner.open_interest_at(&t, UnixMs(120 * MIN)),
            Some(UnixMs(120 * MIN))
        );
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(120 * MIN)),
            0.1,
        );
        // Same newest time replaces the stored one.
        scanner.ingest_open_interest(
            t,
            &oi_points(&[(60 * MIN, 100.0), (120 * MIN, 220.0)]),
            UnixMs(120 * MIN),
        );
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(120 * MIN)),
            1.2,
        );
    }

    #[test]
    fn ingested_oi_is_used_without_a_snapshot_and_expires_after_fifteen_minutes() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        let newest = 120 * MIN;
        scanner.ingest_open_interest(
            t,
            &oi_points(&[(60 * MIN, 100.0), (newest, 110.0)]),
            UnixMs(newest),
        );

        let at = |ms: u64| scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(ms));
        assert_close(at(newest), 0.1);
        assert_close(at(newest + 15 * MIN), 0.1);
        assert_eq!(at(newest + 15 * MIN + 1), None);
        // A future OI point is unavailable before its timestamp, including
        // within the snapshot live-skew tolerance.
        assert_eq!(at(newest - LIVE_SKEW_MS), None);
        assert_eq!(at(newest - 1), None);
    }

    #[test]
    fn snapshot_change_takes_precedence_over_ingested() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        // Ingested change at 60 min is 110 / 100 - 1 = 0.1.
        let points = oi_points(&[(0, 100.0), (60 * MIN, 110.0)]);
        scanner.ingest_open_interest(t, &points, UnixMs(60 * MIN));
        // The snapshot at 60 min has a baseline of 100 coins and 150 now: 0.5.
        scanner.ingest_snapshots(&[oi_snapshot(t, 0, 100.0), oi_snapshot(t, 60 * MIN, 150.0)]);
        assert_close(
            scanner.value(&t, ScanMetric::OpenInterestChange1h, UnixMs(60 * MIN)),
            0.5,
        );
        assert_eq!(
            scanner.open_interest_at(&t, UnixMs(60 * MIN)),
            Some(UnixMs(60 * MIN))
        );
    }

    #[test]
    fn open_interest_at_is_none_exactly_when_value_is_none() {
        let mut scanner = MarketScanner::default();
        let t = btc();
        scanner.ingest_open_interest(
            t,
            &oi_points(&[(60 * MIN, 100.0), (120 * MIN, 110.0)]),
            UnixMs(120 * MIN),
        );
        scanner.ingest_snapshots(&[oi_snapshot(t, 0, 100.0)]);
        for ms in [
            0,
            120 * MIN - 1,
            120 * MIN,
            120 * MIN + 15 * MIN,
            120 * MIN + 15 * MIN + 1,
            300 * MIN,
        ] {
            let as_of = UnixMs(ms);
            let value = scanner.value(&t, ScanMetric::OpenInterestChange1h, as_of);
            let at = scanner.open_interest_at(&t, as_of);
            assert_eq!(value.is_some(), at.is_some(), "mismatch at {ms}");
        }
    }

    // ---- ranking ----------------------------------------------------------

    /// A ticker on BinanceLinear with a price change, at turnover `turnover`.
    fn priced(symbol: &str, time: u64, change: f64, turnover: f64) -> PerpSnapshot {
        let mut snap = PerpSnapshot::new(ticker(symbol), UnixMs(time));
        snap.price_change_24h = Some(change);
        snap.turnover_24h_usd = Some(turnover);
        snap
    }

    #[test]
    fn report_order_is_magnitude_then_turnover_then_symbol() {
        let mut scanner = MarketScanner::default();
        let as_of = UnixMs(1000);
        scanner.ingest_snapshots(&[
            priced("AAAUSDT", 1000, 0.05, 30e6),
            priced("BBBUSDT", 1000, 0.05, 30e6),
            priced("CCCUSDT", 1000, -0.05, 40e6),
            priced("DDDUSDT", 1000, -0.07, 10e6),
        ]);
        let report = scanner.report(
            ScanMetric::PriceChange24h,
            &ScanFilter::default(),
            as_of,
            10,
        );
        let symbols: Vec<&str> = report.rows.iter().map(|r| r.ticker.as_str()).collect();
        assert_eq!(symbols, ["DDDUSDT", "CCCUSDT", "AAAUSDT", "BBBUSDT"]);
    }

    #[test]
    fn report_counts_and_limit() {
        let mut scanner = MarketScanner::default();
        let as_of = UnixMs(500_000);
        let mut fresh = priced("FRESHUSDT", as_of.0 - 180_000, 0.01, 10e6);
        fresh.turnover_24h_usd = Some(10e6);
        let stale = priced("STALEUSDT", as_of.0 - 180_001, 0.02, 10e6);
        let low_turnover = priced("LOWUSDT", as_of.0, 0.03, 1e6);
        let mut no_turnover = priced("NOTURNUSDT", as_of.0, 0.04, 10e6);
        no_turnover.turnover_24h_usd = None;
        let mut no_change = PerpSnapshot::new(ticker("NOCHGUSDT"), as_of);
        no_change.turnover_24h_usd = Some(10e6);
        scanner.ingest_snapshots(&[fresh, stale, low_turnover, no_turnover, no_change]);

        let report = scanner.report(
            ScanMetric::PriceChange24h,
            &ScanFilter::default(),
            as_of,
            10,
        );
        assert_eq!(report.excluded_stale, 1);
        assert_eq!(report.excluded_turnover, 2);
        assert_eq!(report.missing_metric, 1);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].age_ms, 180_000);
        assert_eq!(report.rows[0].ticker.as_str(), "FRESHUSDT");

        let capped = scanner.report(ScanMetric::Turnover24h, &ScanFilter::default(), as_of, 0);
        assert!(capped.rows.is_empty());
    }

    #[test]
    fn venue_filter_drops_other_venues_without_counting() {
        let mut scanner = MarketScanner::default();
        let as_of = UnixMs(1000);
        let bybit = Ticker::new("BYBUSDT", Exchange::BybitLinear);
        let mut bybit_snap = PerpSnapshot::new(bybit, as_of);
        bybit_snap.price_change_24h = Some(0.1);
        bybit_snap.turnover_24h_usd = Some(10e6);
        scanner.ingest_snapshots(&[priced("AAAUSDT", 1000, 0.05, 10e6), bybit_snap]);

        let filter = ScanFilter {
            venues: vec![Venue::Bybit],
            ..ScanFilter::default()
        };
        let report = scanner.report(ScanMetric::PriceChange24h, &filter, as_of, 10);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].ticker, bybit);
        assert_eq!(
            report.excluded_stale + report.excluded_turnover + report.missing_metric,
            0
        );
    }

    #[test]
    fn percentiles_are_same_exchange_and_need_five_rows() {
        let mut scanner = MarketScanner::default();
        let as_of = UnixMs(1000);
        let changes = [0.01, 0.02, 0.03, 0.04, 0.05];
        let symbols = ["P1USDT", "P2USDT", "P3USDT", "P4USDT", "P5USDT"];
        let snaps: Vec<PerpSnapshot> = symbols
            .iter()
            .zip(changes)
            .map(|(s, c)| priced(s, 1000, c, 10e6))
            .collect();
        scanner.ingest_snapshots(&snaps);

        let report = scanner.report(
            ScanMetric::PriceChange24h,
            &ScanFilter::default(),
            as_of,
            10,
        );
        let percentiles: Vec<f64> = report
            .rows
            .iter()
            .map(|r| r.percentile.expect("five rows"))
            .collect();
        let expected = [1.0, 0.8, 0.6, 0.4, 0.2];
        for (p, e) in percentiles.iter().zip(expected) {
            assert!((p - e).abs() < 1e-12, "{p} != {e}");
        }

        // Four same-exchange rows plus one on another exchange: no percentile.
        let mut scanner = MarketScanner::default();
        let mut snaps: Vec<PerpSnapshot> = symbols[..4]
            .iter()
            .zip(changes)
            .map(|(s, c)| priced(s, 1000, c, 10e6))
            .collect();
        let mut other = PerpSnapshot::new(Ticker::new("OTHERUSDT", Exchange::BybitLinear), as_of);
        other.price_change_24h = Some(0.5);
        other.turnover_24h_usd = Some(10e6);
        snaps.push(other);
        scanner.ingest_snapshots(&snaps);
        let report = scanner.report(
            ScanMetric::PriceChange24h,
            &ScanFilter::default(),
            as_of,
            10,
        );
        assert!(report.rows.iter().all(|r| r.percentile.is_none()));
    }

    #[test]
    fn candidates_are_highest_turnover_first() {
        let mut scanner = MarketScanner::default();
        let as_of = UnixMs(500_000);
        scanner.ingest_snapshots(&[
            priced("AAAUSDT", as_of.0, 0.0, 30e6),
            priced("BBBUSDT", as_of.0, 0.0, 10e6),
            priced("CCCUSDT", as_of.0, 0.0, 1e6),
            priced("DDDUSDT", 0, 0.0, 50e6),
        ]);
        let found = scanner.candidates_for_bars(&ScanFilter::default(), as_of, 10);
        let symbols: Vec<&str> = found.iter().map(|t| t.as_str()).collect();
        assert_eq!(symbols, ["AAAUSDT", "BBBUSDT"]);
        let top = scanner.candidates_for_bars(&ScanFilter::default(), as_of, 1);
        assert_eq!(top, vec![ticker("AAAUSDT")]);
    }

    #[test]
    fn a_gappy_history_does_not_blank_a_change_that_still_holds() {
        let mut scanner = MarketScanner::default();
        let point = |minute: u64, value: f64| OpenInterest {
            time: UnixMs(minute * MIN),
            value,
        };
        let change = |s: &MarketScanner, minute| {
            s.value(
                &btc(),
                ScanMetric::OpenInterestChange1h,
                UnixMs(minute * MIN),
            )
        };
        scanner.ingest_open_interest(
            btc(),
            &[point(0, 100.0), point(60, 110.0)],
            UnixMs(60 * MIN),
        );
        let first = change(&scanner, 60).unwrap();
        // No point about an hour before the newest one.
        scanner.ingest_open_interest(btc(), &[point(65, 120.0)], UnixMs(66 * MIN));
        assert_eq!(change(&scanner, 66), Some(first));
        // It still runs out by its own age.
        assert_eq!(change(&scanner, 76), None);
    }
}
