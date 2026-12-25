//! Turns scanner values, live klines and footprint signals into alert
//! observations.

use super::MarketIntel;

use data::alerts::{AlertMetric, Observation};
use data::chart::kline::orderflow::order_flow_overlay;
use data::chart::kline::series::KlineSeries;
use data::chart::kline::{BarEdge, OrderFlowSignalConfig, OrderFlowSignalKind};
use data::market_scan::ScanMetric;
use exchange::adapter::Venue;
use exchange::{Kline, Ticker, Timeframe, UnixMs};
use std::collections::HashMap;

/// While a live kline is this recent, the polled mark price is not fed.
///
/// Thin markets can go a minute or more between klines. A shorter hold lets
/// the price source alternate between live and mark on every poll, and each
/// switch re-baselines the price rules, so a real cross can be swallowed.
const LIVE_PRICE_HOLD_MS: u64 = 120_000;
/// A closed bar's absorption is judged once this long after its close, so
/// trades that arrive late for that bar are counted before the one evaluation.
const ABSORPTION_SETTLE_MS: u64 = 3_000;
/// A kline this long past its close is history, not a live update.
const LIVE_KLINE_GRACE_MS: u64 = 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PriceSource {
    Live,
    Mark,
}

#[derive(Default)]
pub struct FeedState {
    live_price_at: HashMap<Ticker, u64>,
    price_source: HashMap<Ticker, PriceSource>,
    last_signal_bar: HashMap<(Ticker, Timeframe), UnixMs>,
}

fn needs_snapshot(metric: AlertMetric) -> bool {
    match metric {
        AlertMetric::Price
        | AlertMetric::OpenInterestChange1h
        | AlertMetric::FundingRate8h
        | AlertMetric::Premium
        | AlertMetric::SpreadBps
        | AlertMetric::BookImbalance
        // The scanner only values tickers it knows from snapshots or bars.
        | AlertMetric::LiquidationUsd1h => true,
        AlertMetric::BarVolume
        | AlertMetric::BarDelta
        | AlertMetric::BarDeltaPercent
        | AlertMetric::RelativeVolume
        | AlertMetric::BuyAbsorption
        | AlertMetric::SellAbsorption => false,
    }
}

impl MarketIntel {
    pub(super) fn rules_need_venue(&self, venue: Venue) -> bool {
        self.alerts.rules().iter().any(|rule| {
            rule.enabled
                && rule.ticker.exchange.venue() == venue
                && rule.conditions.iter().any(|c| needs_snapshot(c.metric))
        })
    }

    pub(super) fn rules_use_liquidations(&self, venue: Venue) -> bool {
        self.alerts.rules().iter().any(|rule| {
            rule.enabled
                && rule.ticker.exchange.venue() == venue
                && rule
                    .conditions
                    .iter()
                    .any(|c| c.metric == AlertMetric::LiquidationUsd1h)
        })
    }

    fn observe(
        &mut self,
        ticker: Ticker,
        timeframe: Option<Timeframe>,
        metric: AlertMetric,
        value: f64,
        time: UnixMs,
    ) -> bool {
        self.alerts
            .observe(ticker, timeframe, metric, Observation { value, time })
    }

    /// Feeds a price sample. When the source changes, rules on this price are
    /// re-baselined so the step between the two sources never counts as a move.
    fn observe_price(&mut self, ticker: Ticker, source: PriceSource, value: f64, time: UnixMs) {
        if !self.observe(ticker, None, AlertMetric::Price, value, time) {
            return;
        }
        let previous = self.feed.price_source.insert(ticker, source);
        if previous.is_none_or(|previous| previous == source) {
            return;
        }
        let affected: Vec<u64> = self
            .alerts
            .rules()
            .iter()
            .filter(|rule| {
                rule.enabled
                    && rule.ticker == ticker
                    && rule
                        .conditions
                        .iter()
                        .any(|c| c.metric == AlertMetric::Price)
            })
            .map(|rule| rule.id)
            .collect();
        for id in affected {
            self.alerts.set_enabled(id, false);
            self.alerts.set_enabled(id, true);
        }
    }

    /// Feeds everything that comes from the scanner for enabled rules.
    pub(super) fn feed_alerts(&mut self, now: UnixMs) {
        let mut wanted: Vec<(Ticker, AlertMetric)> = self
            .alerts
            .rules()
            .iter()
            .filter(|rule| rule.enabled)
            .flat_map(|rule| {
                rule.conditions
                    .iter()
                    .filter(|c| !c.metric.is_bar_metric())
                    .map(|c| (rule.ticker, c.metric))
            })
            .collect();
        wanted.sort_unstable_by_key(|(ticker, metric)| (*ticker, *metric as u8));
        wanted.dedup();

        for (ticker, metric) in wanted {
            let snapshot_time = self.scanner.latest(&ticker).map(|snap| snap.time);
            // Scanner fractions are shown to the user as percent.
            let (scan, scale, time) = match metric {
                AlertMetric::Price => {
                    let live =
                        self.feed.live_price_at.get(&ticker).is_some_and(|at| {
                            now.as_u64().saturating_sub(*at) <= LIVE_PRICE_HOLD_MS
                        });
                    let snapshot = self.scanner.latest(&ticker);
                    if !live
                        && let Some(snap) = snapshot
                        && let Some(mark) = snap.mark_price
                    {
                        let time = snap.time;
                        self.observe_price(ticker, PriceSource::Mark, mark, time);
                    }
                    continue;
                }
                // Dated by the bar it is computed from, not by arrival.
                AlertMetric::RelativeVolume => (
                    ScanMetric::RelativeVolume,
                    1.0,
                    self.scanner.bars_closed_at(&ticker, now),
                ),
                AlertMetric::LiquidationUsd1h => (ScanMetric::LiquidationUsd1h, 1.0, Some(now)),
                // Dated by the newest open interest point, which may not be a snapshot.
                AlertMetric::OpenInterestChange1h => (
                    ScanMetric::OpenInterestChange1h,
                    100.0,
                    self.scanner.open_interest_at(&ticker, now),
                ),
                AlertMetric::FundingRate8h => (ScanMetric::FundingRate8h, 100.0, snapshot_time),
                AlertMetric::Premium => (ScanMetric::Premium, 100.0, snapshot_time),
                AlertMetric::SpreadBps => (ScanMetric::SpreadBps, 1.0, snapshot_time),
                AlertMetric::BookImbalance => (ScanMetric::BookImbalance, 1.0, snapshot_time),
                AlertMetric::BarVolume
                | AlertMetric::BarDelta
                | AlertMetric::BarDeltaPercent
                | AlertMetric::BuyAbsorption
                | AlertMetric::SellAbsorption => continue,
            };
            if let Some(time) = time
                && let Some(value) = self.scanner.value(&ticker, scan, now)
            {
                self.observe(ticker, None, metric, value * scale, time);
            }
        }
    }

    /// Feeds one live kline update from an open chart.
    pub fn on_live_kline(
        &mut self,
        ticker: Ticker,
        timeframe: Timeframe,
        kline: &Kline,
        arrival: UnixMs,
    ) {
        let closes = kline
            .time
            .as_u64()
            .saturating_add(timeframe.to_milliseconds());
        if self.demo || closes.saturating_add(LIVE_KLINE_GRACE_MS) < arrival.as_u64() {
            return;
        }

        self.feed.live_price_at.insert(ticker, arrival.as_u64());
        if !self.alerts.rules().iter().any(|r| r.ticker == ticker) {
            return;
        }

        self.observe_price(ticker, PriceSource::Live, kline.close.to_f64(), arrival);

        let tf = Some(timeframe);
        let total = kline.volume.total().to_f64();
        self.observe(ticker, tf, AlertMetric::BarVolume, total, arrival);

        if let (Some(buy), Some(sell)) = (kline.volume.buy_qty(), kline.volume.sell_qty()) {
            let delta = buy.to_f64() - sell.to_f64();
            self.observe(ticker, tf, AlertMetric::BarDelta, delta, arrival);
            if total > 0.0 {
                let percent = delta / total * 100.0;
                self.observe(ticker, tf, AlertMetric::BarDeltaPercent, percent, arrival);
            }
        }
    }

    /// Whether an enabled rule needs absorption signals from this chart.
    pub fn wants_absorption(&self, ticker: Ticker, timeframe: Timeframe) -> bool {
        !self.demo
            && self.alerts.rules().iter().any(|rule| {
                rule.enabled
                    && rule.ticker == ticker
                    && rule.timeframe == Some(timeframe)
                    && rule.conditions.iter().any(|c| {
                        matches!(
                            c.metric,
                            AlertMetric::BuyAbsorption | AlertMetric::SellAbsorption
                        )
                    })
            })
    }

    /// Reads the absorption signals of the newest closed bar of a chart.
    pub fn on_chart_series(
        &mut self,
        ticker: Ticker,
        timeframe: Timeframe,
        series: &KlineSeries,
        now: UnixMs,
    ) {
        let count = series.point_count();
        let closed = |index: usize| {
            series.point_at(index).filter(|point| {
                let close = point
                    .kline
                    .time
                    .as_u64()
                    .saturating_add(timeframe.to_milliseconds());
                // The newest bar is judged only once it has settled.
                close <= now.as_u64()
                    && (index + 1 < count
                        || now.as_u64() >= close.saturating_add(ABSORPTION_SETTLE_MS))
            })
        };
        let Some((index, point)) = (count.saturating_sub(2)..count)
            .rev()
            .find_map(|index| closed(index).map(|point| (index, point)))
        else {
            return;
        };
        // Without the aggressor side nothing can be said about absorption.
        let summary = point.bar_delta_summary();
        let directional = (point.kline.volume.buy_sell().is_some()
            && point.kline.volume.unknown_qty().units == 0)
            || (summary.event_count > 0 && !summary.incomplete);
        if !directional {
            return;
        }

        // Only absorption is read, so skip the costly zones and value areas.
        let config = OrderFlowSignalConfig {
            zones: false,
            initiative: false,
            responsive: false,
            ..OrderFlowSignalConfig::default()
        };
        let signals = order_flow_overlay(series, index..index + 1, index + 1, &config).signals;
        let absorbed = |edge: BarEdge| {
            signals
                .iter()
                .any(|s| s.kind == OrderFlowSignalKind::Absorption && s.edge == edge)
        };
        // Buying is absorbed at a bar's high, selling at its low.
        self.on_closed_bar(
            ticker,
            timeframe,
            point.kline.time,
            absorbed(BarEdge::High),
            absorbed(BarEdge::Low),
            now,
        );
    }

    /// Feeds 1 or 0 once per closed bar.
    pub fn on_closed_bar(
        &mut self,
        ticker: Ticker,
        timeframe: Timeframe,
        bar: UnixMs,
        buy_absorbed: bool,
        sell_absorbed: bool,
        arrival: UnixMs,
    ) {
        let last = self.feed.last_signal_bar.get(&(ticker, timeframe));
        if last.is_some_and(|last| *last >= bar) {
            return;
        }
        self.feed.last_signal_bar.insert((ticker, timeframe), bar);

        let flag = |on: bool| if on { 1.0 } else { 0.0 };
        let tf = Some(timeframe);
        self.observe(
            ticker,
            tf,
            AlertMetric::BuyAbsorption,
            flag(buy_absorbed),
            arrival,
        );
        self.observe(
            ticker,
            tf,
            AlertMetric::SellAbsorption,
            flag(sell_absorbed),
            arrival,
        );
    }
}
