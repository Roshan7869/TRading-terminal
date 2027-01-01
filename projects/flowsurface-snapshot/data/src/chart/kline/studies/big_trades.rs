use crate::chart::Basis;
use crate::config::theme::{ThemeColor, ThemeColorRole, ThemeColorShade};
use exchange::{
    AggressorSide, SizeUnit, TickerInfo, Trade, UnixMs,
    unit::{Price, PriceStep, Qty, qty::volume_size_unit},
};
use serde::{Deserialize, Serialize};

pub mod auto_threshold;
pub mod clusterer;

pub use auto_threshold::{AutoLevel, AutoStatus, ThresholdMode};

use auto_threshold::AutoThreshold;
use clusterer::{Limit, MarketCtx, TradeClusterer};

pub const DEFAULT_BIG_TRADES_THRESHOLD: u64 = 2_500_000;
pub const MIN_BIG_TRADES_THRESHOLD: u64 = 10_000;
pub const MAX_BIG_TRADES_THRESHOLD: u64 = 25_000_000;
const BIG_TRADES_MANTISSAS: [u64; 9] = [10, 15, 20, 25, 30, 40, 50, 60, 75];

const fn big_trades_nice_threshold(step: usize) -> u64 {
    let mut scale = MIN_BIG_TRADES_THRESHOLD / BIG_TRADES_MANTISSAS[0];
    let mut decade = step / BIG_TRADES_MANTISSAS.len();
    while decade > 0 {
        scale *= 10;
        decade -= 1;
    }
    BIG_TRADES_MANTISSAS[step % BIG_TRADES_MANTISSAS.len()] * scale
}

pub const fn big_trades_step_count() -> usize {
    let mut count = 0;
    while big_trades_nice_threshold(count) <= MAX_BIG_TRADES_THRESHOLD {
        count += 1;
    }
    count
}

const BIG_TRADES_THRESHOLDS: [u64; big_trades_step_count()] = {
    let mut thresholds = [0_u64; big_trades_step_count()];
    let mut step = 0;
    while step < thresholds.len() {
        thresholds[step] = big_trades_nice_threshold(step);
        step += 1;
    }
    thresholds
};

pub(super) fn default_big_trades_threshold() -> u64 {
    DEFAULT_BIG_TRADES_THRESHOLD
}

pub(super) const fn default_big_trades_radius_scale() -> Option<i32> {
    Some(100)
}

pub(super) const fn default_big_trades_buy_color() -> ThemeColor {
    ThemeColor::new(ThemeColorRole::Success, ThemeColorShade::Base)
}

pub(super) const fn default_big_trades_sell_color() -> ThemeColor {
    ThemeColor::new(ThemeColorRole::Danger, ThemeColorShade::Base)
}

pub fn big_trades_threshold_at_step(step: usize) -> u64 {
    BIG_TRADES_THRESHOLDS[step.min(BIG_TRADES_THRESHOLDS.len() - 1)]
}

pub fn big_trades_step_for_threshold(threshold: u64) -> usize {
    let threshold = threshold.clamp(MIN_BIG_TRADES_THRESHOLD, MAX_BIG_TRADES_THRESHOLD);
    let target = (threshold as f64).ln();
    BIG_TRADES_THRESHOLDS
        .iter()
        .enumerate()
        .min_by(|(_, left), (_, right)| {
            distance_in_log_space(**left, target).total_cmp(&distance_in_log_space(**right, target))
        })
        .map(|(index, _)| index)
        .unwrap_or_default()
}

fn distance_in_log_space(candidate: u64, target: f64) -> f64 {
    ((candidate as f64).ln() - target).abs()
}

pub fn big_trades_threshold_label(threshold: u64) -> String {
    format!(">${}", crate::util::abbr_large_numbers(threshold as f64))
}

pub const DEFAULT_CLUSTER_WINDOW_MS: u32 = 500;
pub const DEFAULT_CLUSTER_TICKS: u32 = 5;
pub const MAX_CLUSTER_WINDOW_MS: u32 = 5_000;
pub const MAX_CLUSTER_TICKS: u32 = 100;

/// Trades further behind the newest one than this are backfilled history.
const HISTORY_SLACK_MS: u64 = 5_000;

/// Merging of same-side trades close in time and price into one bubble.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClusterSettings {
    pub enabled: bool,
    pub window_ms: u32,
    pub ticks: u32,
    /// Draw overlapping buy and sell clusters as one pie.
    pub pie: bool,
}

impl ClusterSettings {
    pub const fn defaults() -> Self {
        Self {
            enabled: false,
            window_ms: DEFAULT_CLUSTER_WINDOW_MS,
            ticks: DEFAULT_CLUSTER_TICKS,
            pie: false,
        }
    }

    pub fn clamped(self) -> Self {
        Self {
            window_ms: self.window_ms.clamp(1, MAX_CLUSTER_WINDOW_MS),
            ticks: self.ticks.min(MAX_CLUSTER_TICKS),
            ..self
        }
    }

    /// Auto limits are measured on clusters, so auto turns clustering on.
    pub fn for_threshold(self, mode: ThresholdMode) -> Self {
        Self {
            enabled: self.enabled || matches!(mode, ThresholdMode::Auto(_)),
            ..self
        }
    }

    /// Whether both settings bucket trades identically.
    fn same_buckets(self, other: Self) -> bool {
        self.enabled == other.enabled
            && (!self.enabled || (self.window_ms, self.ticks) == (other.window_ms, other.ticks))
    }
}

impl Default for ClusterSettings {
    fn default() -> Self {
        Self::defaults()
    }
}

/// What the bubble cache is built from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BigTradesSetup {
    pub cluster: ClusterSettings,
    pub mode: ThresholdMode,
    /// The fixed limit, also used while an automatic one is still learning.
    pub fixed: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BigTradesConfig {
    pub cluster: ClusterSettings,
    pub threshold: u64,
    pub mode: ThresholdMode,
    pub show_size_text: bool,
    pub radius_scale: Option<i32>,
    pub buy_color: ThemeColor,
    pub sell_color: ThemeColor,
}

/// One bubble's worth of trades: a single big trade, or a cluster.
#[derive(Debug, Clone, Copy)]
pub struct BigTradeEntry {
    /// Arrival index of the first trade.
    pub index: usize,
    /// Time of the first trade.
    pub time: UnixMs,
    pub last_time: UnixMs,
    /// Volume-weighted price.
    pub price: Price,
    pub qty: Qty,
    pub notional: f64,
    /// The venue's sell flag, set even when the aggressor side is unknown.
    pub is_sell: bool,
    pub side: AggressorSide,
    pub count: u32,
    pub burst: bool,
    /// The limit in effect when the cluster opened.
    pub limit: f64,
    pub auto_limit: bool,
}

#[derive(Clone)]
struct AutoState {
    hours: AutoThreshold,
    level: AutoLevel,
}

#[derive(Clone)]
pub(crate) struct BigTradesCache {
    mode: ThresholdMode,
    fixed: u64,
    cluster: ClusterSettings,
    entries: Vec<BigTradeEntry>,
    consumed: usize,
    clusterer: TradeClusterer,
    auto: Option<AutoState>,
    newest: UnixMs,
}

impl BigTradesCache {
    pub(crate) fn new(
        setup: BigTradesSetup,
        trades: &[Trade],
        raw_base: usize,
        ticker_info: &TickerInfo,
        basis: Basis,
    ) -> Self {
        let cluster = setup.cluster.for_threshold(setup.mode);
        let mut cache = Self {
            mode: setup.mode,
            fixed: setup.fixed,
            cluster,
            entries: Vec::new(),
            consumed: 0,
            clusterer: TradeClusterer::new(cluster),
            auto: match setup.mode {
                ThresholdMode::Fixed => None,
                ThresholdMode::Auto(level) => Some(AutoState {
                    hours: AutoThreshold::new(MIN_BIG_TRADES_THRESHOLD as f64),
                    level,
                }),
            },
            newest: UnixMs::new(0),
        };
        cache.fold(trades, raw_base, ticker_info, basis);
        cache
    }

    /// Whether this cache already holds the buckets these settings ask for.
    pub(crate) fn matches(&self, setup: BigTradesSetup) -> bool {
        self.mode == setup.mode
            && self.fixed == setup.fixed
            && self
                .cluster
                .same_buckets(setup.cluster.for_threshold(setup.mode))
    }

    /// Learning progress of the automatic limit at the newest trade.
    pub(crate) fn auto_status(&self) -> Option<AutoStatus> {
        self.auto
            .as_ref()
            .map(|auto| auto.hours.status(self.newest))
    }

    pub(crate) fn in_time_range(&self, start: UnixMs, end: UnixMs) -> &[BigTradeEntry] {
        let lo = self.entries.partition_point(|entry| entry.time < start);
        let hi = self.entries.partition_point(|entry| entry.time <= end);
        &self.entries[lo..hi]
    }

    pub(crate) fn in_index_range(&self, lo: usize, hi: usize) -> &[BigTradeEntry] {
        let start = self.entries.partition_point(|entry| entry.index < lo);
        let end = self.entries.partition_point(|entry| entry.index < hi);
        &self.entries[start..end]
    }

    /// Folds the trades not yet seen. `raw_base` is the arrival ordinal of `trades[0]`.
    pub(crate) fn fold(
        &mut self,
        trades: &[Trade],
        raw_base: usize,
        ticker_info: &TickerInfo,
        basis: Basis,
    ) {
        let start = self.consumed.min(trades.len());
        if self.cluster.enabled {
            self.fold_clusters(trades, start, raw_base, ticker_info, basis);
        } else {
            self.fold_single(trades, start, raw_base, ticker_info, basis);
        }
        self.consumed = trades.len();
    }

    /// Drops the first `dropped` raw trades, which are no longer retained.
    /// Entries before `new_base` go; an open cluster that started before it is closed.
    pub(crate) fn drop_before(&mut self, new_base: usize, dropped: usize) {
        self.entries.retain(|entry| entry.index >= new_base);
        self.consumed = self.consumed.saturating_sub(dropped);
        self.clusterer.close_where(|entry| entry.index >= new_base);
    }

    /// Time-basis counterpart of [`Self::drop_before`], keyed by trade time.
    pub(crate) fn drop_before_time(&mut self, first: UnixMs, dropped: usize) {
        self.entries.retain(|entry| entry.time >= first);
        self.consumed = self.consumed.saturating_sub(dropped);
        self.clusterer.close_where(|entry| entry.time >= first);
    }

    fn fold_single(
        &mut self,
        trades: &[Trade],
        start: usize,
        raw_base: usize,
        ticker_info: &TickerInfo,
        basis: Basis,
    ) {
        let previous_len = self.entries.len();
        let size_in_quote_ccy = volume_size_unit() == SizeUnit::Quote;
        let market_type = ticker_info.market_type();
        let threshold = self.fixed as f64;
        self.entries.extend(
            trades[start..]
                .iter()
                .enumerate()
                .filter_map(|(offset, trade)| {
                    let notional =
                        market_type.qty_in_quote_value(trade.qty, trade.price, size_in_quote_ccy);
                    (notional >= threshold).then_some(BigTradeEntry {
                        index: raw_base + start + offset,
                        time: trade.time,
                        last_time: trade.time,
                        price: trade.price,
                        qty: trade.qty,
                        notional,
                        is_sell: trade.is_sell,
                        side: trade.side,
                        count: 1,
                        burst: false,
                        limit: threshold,
                        auto_limit: false,
                    })
                }),
        );
        if basis.is_time()
            && !self.entries[previous_len.saturating_sub(1)..]
                .is_sorted_by_key(|entry| (entry.time, entry.index))
        {
            self.entries
                .sort_unstable_by_key(|entry| (entry.time, entry.index));
        }
    }

    fn fold_clusters(
        &mut self,
        trades: &[Trade],
        start: usize,
        raw_base: usize,
        ticker_info: &TickerInfo,
        basis: Basis,
    ) {
        // Time charts receive older history after live trades. Clustering it
        // in arrival order would make buckets depend on fetch timing, so the
        // whole set is redone in time order. Tick bars follow arrival order.
        let mut newest = self.newest;
        let history = basis.is_time()
            && trades[start..].iter().any(|trade| {
                newest = newest.max(trade.time);
                trade.time.as_u64().saturating_add(HISTORY_SLACK_MS) < newest.as_u64()
            });

        if history {
            self.reset_clusters();
            let mut order: Vec<usize> = (0..trades.len()).collect();
            order.sort_by_key(|&index| trades[index].time);
            for index in order {
                self.cluster_trade(raw_base + index, &trades[index], ticker_info, basis);
            }
        } else {
            for (index, trade) in trades.iter().enumerate().skip(start) {
                self.cluster_trade(raw_base + index, trade, ticker_info, basis);
            }
        }
    }

    fn cluster_trade(
        &mut self,
        index: usize,
        trade: &Trade,
        ticker_info: &TickerInfo,
        basis: Basis,
    ) {
        if let Some(auto) = self.auto.as_mut() {
            auto.hours.observe_time(trade.time);
        }
        let market = MarketCtx {
            tick_units: PriceStep::from(ticker_info.min_ticksize).units,
            market_type: ticker_info.market_type(),
            size_in_quote: volume_size_unit() == SizeUnit::Quote,
        };
        let fixed = self.fixed;
        let auto = &mut self.auto;
        let limit_at = |time: UnixMs| match auto
            .as_mut()
            .and_then(|auto| auto.hours.limit_at(time, auto.level))
        {
            Some(value) => Limit { value, auto: true },
            None => Limit {
                value: fixed as f64,
                auto: false,
            },
        };
        let push = self.clusterer.push(index, trade, market, limit_at);

        if let Some(replaced) = push.replaced
            && let Some(auto) = self.auto.as_mut()
        {
            auto.hours.insert_sample(replaced.time, replaced.notional);
        }
        if push.emitted {
            let by_time = basis.is_time();
            let key = |entry: &BigTradeEntry| {
                (
                    if by_time { entry.time } else { UnixMs::new(0) },
                    entry.index,
                )
            };
            match self.entries.binary_search_by_key(&key(&push.entry), key) {
                Ok(at) => self.entries[at] = push.entry,
                Err(at) => self.entries.insert(at, push.entry),
            }
        }
        self.newest = self.newest.max(trade.time);
    }

    fn reset_clusters(&mut self) {
        self.entries.clear();
        self.clusterer.reset();
        self.newest = UnixMs::new(0);
        if let Some(auto) = self.auto.as_mut() {
            auto.hours.reset();
        }
    }

    pub(crate) fn clear(&mut self) {
        self.reset_clusters();
        self.consumed = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chart::kline::KlineStudy;
    use auto_threshold::HOUR_MS;
    use exchange::{Ticker, Timeframe, adapter::Exchange};

    const BUY: AggressorSide = AggressorSide::NativeBuy;
    const SELL: AggressorSide = AggressorSide::NativeSell;
    const UNKNOWN: AggressorSide = AggressorSide::Unknown;

    fn info() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn trade(time: u64, side: AggressorSide, price: f64, qty: f64) -> Trade {
        Trade {
            time: UnixMs::new(time),
            is_sell: side.is_sell(),
            price: Price::from_f64(price),
            qty: Qty::from_f64(qty),
            side,
            off_book: Qty::ZERO,
        }
    }

    fn settings(enabled: bool) -> ClusterSettings {
        ClusterSettings {
            enabled,
            ..ClusterSettings::defaults()
        }
    }

    const BASIS: Basis = Basis::Time(Timeframe::M1);

    fn fixed(threshold: u64, cluster: ClusterSettings) -> BigTradesSetup {
        BigTradesSetup {
            cluster,
            mode: ThresholdMode::Fixed,
            fixed: threshold,
        }
    }

    fn auto(level: AutoLevel) -> BigTradesSetup {
        BigTradesSetup {
            cluster: settings(false),
            mode: ThresholdMode::Auto(level),
            fixed: 50_000,
        }
    }

    fn build(threshold: u64, trades: &[Trade]) -> BigTradesCache {
        BigTradesCache::new(fixed(threshold, settings(true)), trades, 0, &info(), BASIS)
    }

    fn summary(cache: &BigTradesCache) -> Vec<(u64, u32, Qty, bool)> {
        cache
            .entries
            .iter()
            .map(|e| (e.time.as_u64(), e.count, e.qty, e.burst))
            .collect()
    }

    /// Entries by time with their limits, for comparing runs with other arrival orders.
    fn limits(cache: &BigTradesCache) -> Vec<(u64, u64, bool)> {
        cache
            .entries
            .iter()
            .map(|e| (e.time.as_u64(), e.limit.to_bits(), e.auto_limit))
            .collect()
    }

    #[test]
    fn threshold_applies_to_the_cluster_total() {
        // Notional is the quantity under the default quote size unit.
        let trades = [
            trade(1_000, BUY, 100.0, 100.0),
            trade(1_200, BUY, 100.4, 301.2),
        ];
        assert!(build(350, &trades[..1]).entries.is_empty());

        let cache = build(350, &trades);
        let entry = cache.entries[0];
        assert_eq!((entry.count, entry.qty), (2, Qty::from_f64(401.2)));
        // Weighted by base quantity: one unit at 100.0 and three at 100.4.
        assert_eq!(entry.price, Price::from_f64(100.3));
        assert_eq!(entry.last_time, UnixMs::new(1_200));

        // Off keeps per-trade filtering.
        let off = BigTradesCache::new(fixed(250, settings(false)), &trades, 0, &info(), BASIS);
        assert_eq!(off.entries.len(), 1);
        assert_eq!(off.entries[0].qty, Qty::from_f64(301.2));
    }

    #[test]
    fn window_price_reach_and_side_bound_a_cluster() {
        let trades = [
            trade(1_000, BUY, 100.0, 1.0),
            trade(1_100, SELL, 100.0, 1.0),
            trade(1_200, UNKNOWN, 100.0, 1.0),
            // Within 5 ticks and 500 ms of the first buy.
            trade(1_500, BUY, 100.5, 1.0),
            // Past the window of the first buy.
            trade(1_501, BUY, 100.5, 1.0),
            // Six ticks from the second cluster's first price.
            trade(1_502, BUY, 101.1, 1.0),
        ];
        let cache = build(0, &trades);
        let found: Vec<_> = cache
            .entries
            .iter()
            .map(|e| (e.time.as_u64(), e.side, e.count))
            .collect();
        assert_eq!(
            found,
            vec![
                (1_000, BUY, 2),
                (1_100, SELL, 1),
                (1_200, UNKNOWN, 1),
                (1_501, BUY, 1),
                (1_502, BUY, 1),
            ]
        );
    }

    fn mixed_tape() -> Vec<Trade> {
        (0..600)
            .map(|i| {
                let side = if i % 11 < 6 { BUY } else { SELL };
                let qty = 1.0 + (i % 4) as f64 * 40.0;
                trade(1_000 + i * 70, side, 100.0 + (i % 9) as f64 * 0.1, qty)
            })
            .collect()
    }

    #[test]
    fn buckets_do_not_depend_on_arrival_batching() {
        let trades = mixed_tape();
        let whole = build(300, &trades);
        let mut pieces = build(300, &[]);
        for end in (1..=trades.len()).step_by(7).chain([trades.len()]) {
            pieces.fold(&trades[..end], 0, &info(), BASIS);
        }
        assert_eq!(summary(&whole), summary(&pieces));
        assert!(!whole.entries.is_empty());
    }

    #[test]
    fn backfilled_history_matches_an_in_order_load() {
        let trades = mixed_tape();
        let mut arrival = trades[300..].to_vec();
        arrival.extend_from_slice(&trades[..300]);

        let mut backfilled = build(300, &arrival[..300]);
        backfilled.fold(&arrival, 0, &info(), BASIS);
        assert_eq!(summary(&backfilled), summary(&build(300, &trades)));
    }

    #[test]
    fn tick_basis_entries_stay_in_index_order() {
        let trades = [
            trade(1_000, BUY, 100.0, 100.0),
            trade(1_001, SELL, 100.0, 600.0),
            // The buy cluster crosses the threshold after the later sell.
            trade(1_002, BUY, 100.0, 500.0),
        ];
        let basis = Basis::Tick(data_tick());
        let cache = BigTradesCache::new(fixed(500, settings(true)), &trades, 0, &info(), basis);
        let indices: Vec<_> = cache.entries.iter().map(|e| e.index).collect();
        assert_eq!(indices, vec![0, 1]);
    }

    fn data_tick() -> crate::aggr::TickCount {
        crate::aggr::TickCount(100)
    }

    #[test]
    fn burst_needs_history_and_four_times_the_average_rate() {
        // One trade a second for 30 s, then a cluster of `n`.
        let tape = |n: u64| {
            let mut trades: Vec<_> = (0..30)
                .map(|s| trade(s * 1_000, SELL, 100.0, 1.0))
                .collect();
            trades.extend((0..n).map(|i| trade(31_000 + i, BUY, 100.0, 1.0)));
            trades
        };
        let burst = |trades: &[Trade]| build(0, trades).entries.last().unwrap().burst;

        assert!(burst(&tape(5)));
        // Too few trades, whatever the rate.
        assert!(!burst(&tape(4)));
        // No baseline yet.
        assert!(!burst(&tape(20)[30..]));
        // A tape already printing 20/s: 5 in 500 ms is not a burst.
        let mut busy: Vec<_> = (0..600).map(|i| trade(i * 50, SELL, 100.0, 1.0)).collect();
        busy.extend((0..5).map(|i| trade(31_000 + i, BUY, 100.0, 1.0)));
        assert!(!burst(&busy));
    }

    #[test]
    fn a_silent_gap_is_not_a_quiet_baseline() {
        // A trade a second, ten minutes of nothing, then five prints.
        let mut trades: Vec<_> = (0..30)
            .map(|s| trade(s * 1_000, SELL, 100.0, 1.0))
            .collect();
        trades.extend((0..5).map(|i| trade(630_000 + i, BUY, 100.0, 1.0)));
        assert!(!build(0, &trades).entries.last().unwrap().burst);
    }

    /// Five hours of trades, one every two seconds, sizes $1K to $100K.
    fn long_tape() -> Vec<Trade> {
        (0..9_000)
            .map(|i| {
                let side = if (i * 7) % 10 < 6 { BUY } else { SELL };
                let qty = 1_000.0 + ((i * 7_919) % 99_000) as f64;
                trade(i * 2_000, side, 100.0 + (i % 5) as f64 * 0.1, qty)
            })
            .collect()
    }

    #[test]
    fn auto_batches_match_a_single_batch() {
        let trades = long_tape();
        let whole = BigTradesCache::new(auto(AutoLevel::Medium), &trades, 0, &info(), BASIS);
        assert!(whole.entries.iter().any(|e| e.auto_limit));

        let mut pieces = BigTradesCache::new(auto(AutoLevel::Medium), &[], 0, &info(), BASIS);
        for end in 1..=trades.len() {
            pieces.fold(&trades[..end], 0, &info(), BASIS);
        }
        assert_eq!(summary(&whole), summary(&pieces));
        assert_eq!(limits(&whole), limits(&pieces));
    }

    #[test]
    fn auto_backfill_matches_an_in_order_load() {
        let trades = long_tape();
        let half = trades.len() / 2;
        let mut arrival = trades[half..].to_vec();
        arrival.extend_from_slice(&trades[..half]);

        let in_order = BigTradesCache::new(auto(AutoLevel::Medium), &trades, 0, &info(), BASIS);
        let mut backfilled =
            BigTradesCache::new(auto(AutoLevel::Medium), &arrival[..half], 0, &info(), BASIS);
        backfilled.fold(&arrival, 0, &info(), BASIS);
        assert_eq!(limits(&backfilled), limits(&in_order));
        assert_eq!(summary(&backfilled), summary(&in_order));
    }

    #[test]
    fn auto_learning_uses_a_first_estimate_and_turns_clustering_on() {
        let trades = long_tape();
        // Ten minutes of trades cannot cover two hours, but they cover the
        // first estimate's five minutes, so learning already has an estimated
        // limit. Bubbles before any estimate exists keep the fixed limit.
        let cache = BigTradesCache::new(auto(AutoLevel::Low), &trades[..300], 0, &info(), BASIS);
        assert!(cache.cluster.enabled);
        assert!(!cache.entries.is_empty());
        assert!(
            cache.entries.iter().any(|e| e.auto_limit),
            "learning must use a first estimate once it has enough data"
        );
        assert!(
            cache
                .entries
                .iter()
                .filter(|e| !e.auto_limit)
                .all(|e| e.limit == 50_000.0)
        );
        assert!(matches!(
            cache.auto_status(),
            Some(AutoStatus::Learning { .. })
        ));
    }

    #[test]
    fn adding_trades_does_not_move_a_frozen_hour() {
        let trades = long_tape();
        // Three hours in: hour two is complete and its limits are frozen.
        let end = 5_400;
        let prefix = BigTradesCache::new(auto(AutoLevel::Low), &trades[..end], 0, &info(), BASIS);
        let whole = BigTradesCache::new(auto(AutoLevel::Low), &trades, 0, &info(), BASIS);
        let last_start = trades[end - 1].time.as_u64();
        let settled: Vec<_> = prefix
            .entries
            .iter()
            .filter(|e| e.time.as_u64() + 1_000 < last_start && e.time.as_u64() >= 2 * HOUR_MS)
            .collect();
        assert!(settled.iter().any(|e| e.auto_limit));
        for entry in settled {
            let same = whole
                .entries
                .iter()
                .find(|e| e.time == entry.time && e.index == entry.index)
                .expect("settled entry");
            assert_eq!(
                (same.limit, same.auto_limit),
                (entry.limit, entry.auto_limit)
            );
        }
    }

    #[test]
    fn switching_mode_rebuilds_the_cache() {
        let cache = build(50_000, &[]);
        assert!(cache.matches(fixed(50_000, settings(true))));
        assert!(!cache.matches(auto(AutoLevel::Medium)));
        let auto_cache = BigTradesCache::new(auto(AutoLevel::Medium), &[], 0, &info(), BASIS);
        assert!(auto_cache.matches(auto(AutoLevel::Medium)));
        assert!(!auto_cache.matches(auto(AutoLevel::Strong)));
    }

    #[test]
    fn saved_study_without_cluster_settings_still_parses() {
        let study: KlineStudy =
            serde_json::from_str(r#"{"BigTrades":{"threshold":50000}}"#).unwrap();
        assert_eq!(
            study.big_trades().unwrap().cluster,
            ClusterSettings::defaults()
        );
    }
}
