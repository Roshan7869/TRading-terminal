//! Grouped prints and tape speed, both maintained incrementally.

use std::collections::VecDeque;

use exchange::{
    AggressorSide, UnixMs,
    unit::{Price, Qty},
};
use serde::{Deserialize, Serialize};

use super::timesales::TapeTrade;

/// Window, measured from the first print of a group, within which prints of
/// the same source and aggressor direction are merged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupWindow {
    #[default]
    Off,
    Ms50,
    Ms100,
    Ms500,
}

impl GroupWindow {
    pub const ALL: [Self; 4] = [Self::Off, Self::Ms50, Self::Ms100, Self::Ms500];

    pub fn millis(self) -> Option<u64> {
        match self {
            Self::Off => None,
            Self::Ms50 => Some(50),
            Self::Ms100 => Some(100),
            Self::Ms500 => Some(500),
        }
    }
}

impl std::fmt::Display for GroupWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Off => "Off",
            Self::Ms50 => "50 ms",
            Self::Ms100 => "100 ms",
            Self::Ms500 => "500 ms",
        })
    }
}

/// `Some(true)` sell, `Some(false)` buy, `None` unknown.
pub fn direction(side: AggressorSide) -> Option<bool> {
    (side != AggressorSide::Unknown).then(|| side.is_sell())
}

#[derive(Debug, Clone, Copy)]
pub struct PrintGroup {
    seq: u64,
    pub source_id: u16,
    pub side: AggressorSide,
    pub first_time: UnixMs,
    pub last_time: UnixMs,
    pub count: u32,
    pub qty: Qty,
    pub notional: Qty,
    pub min_price: Price,
    pub max_price: Price,
    /// Base-asset size, the weight of the average price. `qty` may be in
    /// quote currency.
    base: f64,
    first_price: Price,
    passes: bool,
}

impl PrintGroup {
    /// Volume-weighted price; the first price when the group carries no size.
    pub fn vwap(&self) -> Price {
        if self.count == 1 || self.base <= 0.0 {
            return self.first_price;
        }
        Price::from_f64(self.notional.to_f64() / self.base)
    }

    pub fn swept(&self) -> bool {
        self.min_price != self.max_price
    }

    pub fn quantity(&self, multiple_tickers: bool) -> Qty {
        if multiple_tickers {
            self.notional
        } else {
            self.qty
        }
    }

    fn accepts(&self, trade: &TapeTrade, window_ms: u64) -> bool {
        direction(self.side) == direction(trade.aggressor_side())
            && trade.time >= self.first_time
            && trade.time.as_u64() - self.first_time.as_u64() <= window_ms
    }

    fn merge(&mut self, trade: &TapeTrade) {
        self.last_time = self.last_time.max(trade.time);
        self.count = self.count.saturating_add(1);
        self.qty = Qty::from_units(self.qty.units.saturating_add(trade.qty.units));
        self.notional = Qty::from_units(
            self.notional
                .units
                .saturating_add(trade.quantity(true).units),
        );
        self.min_price = self.min_price.min(trade.price);
        self.max_price = self.max_price.max(trade.price);
        self.base += base_size(trade);
        // A group mixing reported and inferred sides is shown as inferred.
        if self.side != trade.aggressor_side() {
            self.side = match direction(self.side) {
                Some(is_sell) => AggressorSide::inferred(is_sell),
                None => AggressorSide::Unknown,
            };
        }
    }
}

fn base_size(trade: &TapeTrade) -> f64 {
    let price = trade.price.to_f64();
    if price > 0.0 {
        trade.quantity(true).to_f64() / price
    } else {
        0.0
    }
}

/// Groups in order of their first print, plus the ones whose total passes the
/// size filter.
#[derive(Debug, Default)]
pub struct Grouper {
    window_ms: u64,
    min_notional: f32,
    groups: VecDeque<PrintGroup>,
    passing: VecDeque<u64>,
    /// Latest group of each source, by sequence number.
    open: Vec<Option<u64>>,
    next_seq: u64,
}

impl Grouper {
    pub fn new(window_ms: u64, min_notional: f32) -> Self {
        Self {
            window_ms,
            min_notional,
            ..Self::default()
        }
    }

    /// Groups take consecutive sequence numbers and leave from the front, so
    /// a group's position is its offset from the oldest one.
    fn index_of(&self, seq: u64) -> Option<usize> {
        let first = self.groups.front()?.seq;
        let index = usize::try_from(seq.checked_sub(first)?).ok()?;
        (index < self.groups.len()).then_some(index)
    }

    /// Adds one print and returns the group it landed in.
    pub fn push(&mut self, trade: &TapeTrade) -> PrintGroup {
        let source = usize::from(trade.source_id());
        if self.open.len() <= source {
            self.open.resize(source + 1, None);
        }

        let index = self.open[source]
            .and_then(|seq| self.index_of(seq))
            .filter(|&index| self.groups[index].accepts(trade, self.window_ms));

        let index = if let Some(index) = index {
            self.groups[index].merge(trade);
            index
        } else {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.open[source] = Some(seq);
            self.groups.push_back(PrintGroup {
                seq,
                source_id: trade.source_id(),
                side: trade.aggressor_side(),
                first_time: trade.time,
                last_time: trade.time,
                count: 1,
                qty: trade.qty,
                notional: trade.quantity(true),
                min_price: trade.price,
                max_price: trade.price,
                base: base_size(trade),
                first_price: trade.price,
                passes: false,
            });
            self.groups.len() - 1
        };

        let group = &mut self.groups[index];
        if !group.passes && group.notional.to_f32_lossy() >= self.min_notional {
            group.passes = true;
            let seq = group.seq;
            let at = self.passing.partition_point(|&other| other < seq);
            self.passing.insert(at, seq);
        }
        self.groups[index]
    }

    /// Drops leading groups whose last print is older than `cutoff`.
    /// Returns the dropped groups that passed the filter.
    pub fn evict_older_than(&mut self, cutoff: UnixMs) -> Vec<PrintGroup> {
        let mut dropped = Vec::new();
        while self
            .groups
            .front()
            .is_some_and(|group| group.last_time < cutoff)
        {
            let Some(group) = self.groups.pop_front() else {
                break;
            };
            if group.passes {
                self.passing.pop_front();
                dropped.push(group);
            }
        }
        dropped
    }

    /// Number of groups that pass the size filter.
    pub fn len(&self) -> usize {
        self.passing.len()
    }

    pub fn is_empty(&self) -> bool {
        self.passing.is_empty()
    }

    /// Passing groups, newest first.
    pub fn newest_first(&self) -> impl Iterator<Item = &PrintGroup> {
        self.passing
            .iter()
            .rev()
            .filter_map(|&seq| self.index_of(seq).map(|index| &self.groups[index]))
    }
}

const BUCKET_MS: u64 = 100;
pub const SPEED_WINDOW_MS: u64 = 10_000;
pub const SPEED_BASELINE_MS: u64 = 300_000;
const MIN_BASELINE_MS: u64 = 60_000;
const MIN_WINDOW_MS: u64 = 1_000;

#[derive(Debug, Default, Clone, Copy)]
struct SideTotals {
    buy: f64,
    sell: f64,
    unknown: f64,
}

impl SideTotals {
    fn add(&mut self, side: AggressorSide, value: f64) {
        match direction(side) {
            Some(false) => self.buy += value,
            Some(true) => self.sell += value,
            None => self.unknown += value,
        }
    }

    fn merge(&mut self, other: Self) {
        self.buy += other.buy;
        self.sell += other.sell;
        self.unknown += other.unknown;
    }

    fn per_second(self, millis: u64) -> Self {
        let scale = 1_000.0 / millis as f64;
        Self {
            buy: self.buy * scale,
            sell: self.sell * scale,
            unknown: self.unknown * scale,
        }
    }

    fn sum(self) -> f64 {
        self.buy + self.sell + self.unknown
    }
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    index: u64,
    prints: SideTotals,
    volume: SideTotals,
}

/// Per-second activity over one span.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rates {
    pub prints: f64,
    pub volume: f64,
    pub buy_volume: f64,
    pub sell_volume: f64,
    pub unknown_volume: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpeedStats {
    pub current: Rates,
    /// Average over the span before the current window; `None` until a
    /// minute of it has been observed.
    pub baseline: Option<Rates>,
}

/// Exchange-time print and volume rates in fixed buckets, bounded to the
/// window plus the baseline.
#[derive(Debug, Default)]
pub struct SpeedMeter {
    buckets: VecDeque<Bucket>,
    first_index: Option<u64>,
}

impl SpeedMeter {
    const WINDOW: u64 = SPEED_WINDOW_MS / BUCKET_MS;
    const SPAN: u64 = (SPEED_WINDOW_MS + SPEED_BASELINE_MS) / BUCKET_MS;

    pub fn push(&mut self, time: UnixMs, side: AggressorSide, volume: f64) {
        let index = time.as_u64() / BUCKET_MS;
        let latest = self.buckets.back().map_or(index, |bucket| bucket.index);
        if index.saturating_add(Self::SPAN) <= latest {
            return;
        }
        self.first_index = Some(self.first_index.map_or(index, |first| first.min(index)));

        let at = self
            .buckets
            .binary_search_by_key(&index, |bucket| bucket.index);
        let at = match at {
            Ok(at) => at,
            Err(at) => {
                self.buckets.insert(
                    at,
                    Bucket {
                        index,
                        prints: SideTotals::default(),
                        volume: SideTotals::default(),
                    },
                );
                at
            }
        };
        self.buckets[at].prints.add(side, 1.0);
        self.buckets[at].volume.add(side, volume);

        let newest = latest.max(index);
        while self
            .buckets
            .front()
            .is_some_and(|bucket| bucket.index.saturating_add(Self::SPAN) <= newest)
        {
            self.buckets.pop_front();
        }
    }

    /// Rates as of `now` (exchange time). `None` until a second of prints has
    /// been observed.
    pub fn stats(&self, now: UnixMs) -> Option<SpeedStats> {
        let first = self.first_index?;
        let now = now.as_u64() / BUCKET_MS;
        let observed = now.checked_sub(first)? + 1;
        if observed * BUCKET_MS < MIN_WINDOW_MS {
            return None;
        }

        // First bucket of the current window, and of the baseline before it.
        let window_start = (now + 1).saturating_sub(Self::WINDOW);
        let baseline_start = (now + 1).saturating_sub(Self::SPAN).max(first);

        let mut current = (SideTotals::default(), SideTotals::default());
        let mut base = (SideTotals::default(), SideTotals::default());
        for bucket in &self.buckets {
            let into = if bucket.index > now || bucket.index < baseline_start {
                continue;
            } else if bucket.index >= window_start {
                &mut current
            } else {
                &mut base
            };
            into.0.merge(bucket.prints);
            into.1.merge(bucket.volume);
        }

        let rates = |(prints, volume): (SideTotals, SideTotals), millis: u64| {
            let volume = volume.per_second(millis);
            Rates {
                prints: prints.per_second(millis).sum(),
                volume: volume.sum(),
                buy_volume: volume.buy,
                sell_volume: volume.sell,
                unknown_volume: volume.unknown,
            }
        };

        let window_ms = observed.min(Self::WINDOW) * BUCKET_MS;
        let baseline_ms = window_start.saturating_sub(baseline_start) * BUCKET_MS;

        Some(SpeedStats {
            current: rates(current, window_ms),
            baseline: (baseline_ms >= MIN_BASELINE_MS).then(|| rates(base, baseline_ms)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{SizeUnit, Ticker, TickerInfo, Trade, adapter::Exchange};

    fn print(source: u16, time: u64, side: AggressorSide, price: f64, qty: f64) -> TapeTrade {
        let info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let trade = Trade {
            time: UnixMs::new(time),
            is_sell: side.is_sell(),
            price: Price::from_f64(price),
            qty: Qty::from_f64(qty),
            side,
            off_book: Qty::ZERO,
        };
        TapeTrade::new(source, info, trade, SizeUnit::Base)
    }

    const BUY: AggressorSide = AggressorSide::NativeBuy;
    const SELL: AggressorSide = AggressorSide::NativeSell;
    const UNKNOWN: AggressorSide = AggressorSide::Unknown;

    #[test]
    fn groups_within_window_of_first_print_only() {
        let mut grouper = Grouper::new(100, 0.0);
        grouper.push(&print(0, 1_000, BUY, 100.0, 1.0));
        grouper.push(&print(0, 1_090, BUY, 103.0, 3.0));
        // 110 ms after the first print, although 20 ms after the previous one.
        grouper.push(&print(0, 1_110, BUY, 104.0, 1.0));

        let groups: Vec<_> = grouper.newest_first().copied().collect();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[1].count, 2);
        assert_eq!(groups[1].qty, Qty::from_f64(4.0));
        assert_eq!(groups[1].vwap(), Price::from_f64(102.25));
        assert!(groups[1].swept());
        assert!(!groups[0].swept());
    }

    #[test]
    fn quote_sizes_are_weighted_by_base_quantity() {
        let info = TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        );
        let mut grouper = Grouper::new(100, 0.0);
        // One base unit at each price.
        for (time, price) in [(1_000, 100.0), (1_001, 200.0)] {
            let trade = Trade {
                time: UnixMs::new(time),
                is_sell: false,
                price: Price::from_f64(price),
                qty: Qty::from_f64(price),
                side: BUY,
                off_book: Qty::ZERO,
            };
            grouper.push(&TapeTrade::new(0, info, trade, SizeUnit::Quote));
        }

        let group = grouper.newest_first().next().unwrap();
        assert_eq!(group.vwap(), Price::from_f64(150.0));
    }

    #[test]
    fn side_and_source_changes_split_groups_and_unknown_stays_apart() {
        let mut grouper = Grouper::new(500, 0.0);
        grouper.push(&print(0, 1_000, BUY, 100.0, 1.0));
        grouper.push(&print(0, 1_001, UNKNOWN, 100.0, 1.0));
        grouper.push(&print(0, 1_002, UNKNOWN, 100.0, 1.0));
        grouper.push(&print(0, 1_003, SELL, 100.0, 1.0));
        grouper.push(&print(1, 1_004, SELL, 100.0, 1.0));
        grouper.push(&print(0, 1_005, SELL, 100.0, 1.0));

        let counts: Vec<_> = grouper
            .newest_first()
            .map(|group| (group.source_id, group.side, group.count))
            .collect();
        assert_eq!(
            counts,
            vec![(1, SELL, 1), (0, SELL, 2), (0, UNKNOWN, 2), (0, BUY, 1)]
        );
    }

    #[test]
    fn size_filter_applies_to_the_group_total() {
        let mut grouper = Grouper::new(100, 250.0);
        grouper.push(&print(0, 1_000, BUY, 100.0, 1.0));
        grouper.push(&print(1, 1_000, SELL, 100.0, 5.0));
        grouper.push(&print(0, 1_010, BUY, 100.0, 1.0));
        assert_eq!(grouper.len(), 1);
        grouper.push(&print(0, 1_020, BUY, 100.0, 1.0));

        // The older group joins the filtered list in its own position.
        let sources: Vec<_> = grouper.newest_first().map(|g| g.source_id).collect();
        assert_eq!(sources, vec![1, 0]);
    }

    #[test]
    fn eviction_drops_whole_expired_groups() {
        let mut grouper = Grouper::new(100, 0.0);
        grouper.push(&print(0, 1_000, BUY, 100.0, 1.0));
        grouper.push(&print(0, 5_000, BUY, 100.0, 1.0));

        assert_eq!(grouper.evict_older_than(UnixMs::new(1_000)).len(), 0);
        assert_eq!(grouper.evict_older_than(UnixMs::new(2_000)).len(), 1);
        assert_eq!(grouper.len(), 1);
    }

    #[test]
    fn grouping_does_not_depend_on_batching() {
        let prints: Vec<_> = (0..200)
            .map(|i| {
                let side = if i % 7 < 4 { BUY } else { SELL };
                print(i as u16 % 2, 1_000 + i * 13, side, 100.0, 1.0)
            })
            .collect();
        let run = |chunk: usize| {
            let mut grouper = Grouper::new(100, 0.0);
            for batch in prints.chunks(chunk) {
                for trade in batch {
                    grouper.push(trade);
                }
            }
            grouper
                .newest_first()
                .map(|g| (g.first_time, g.count, g.qty))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(1), run(37));
    }

    #[test]
    fn speed_separates_sides_and_compares_with_the_earlier_average() {
        let mut meter = SpeedMeter::default();
        // One buy a second for 100 s, then ten sells a second for 10 s.
        for second in 0..100 {
            meter.push(UnixMs::new(second * 1_000), BUY, 1.0);
        }
        for tenth in 1_000..1_100 {
            meter.push(UnixMs::new(tenth * 100), SELL, 2.0);
        }
        meter.push(UnixMs::new(109_950), UNKNOWN, 5.0);

        let stats = meter.stats(UnixMs::new(109_999)).unwrap();
        assert!((stats.current.prints - 10.1).abs() < 1e-9);
        assert!((stats.current.sell_volume - 20.0).abs() < 1e-9);
        assert!((stats.current.unknown_volume - 0.5).abs() < 1e-9);
        assert_eq!(stats.current.buy_volume, 0.0);
        let baseline = stats.baseline.unwrap();
        assert!((baseline.prints - 1.0).abs() < 1e-9);
        assert_eq!(baseline.sell_volume, 0.0);
    }

    #[test]
    fn speed_has_no_figures_without_enough_history() {
        let mut meter = SpeedMeter::default();
        assert!(meter.stats(UnixMs::new(1_000)).is_none());
        meter.push(UnixMs::new(10_000), BUY, 1.0);
        assert!(meter.stats(UnixMs::new(10_100)).is_none());
        assert!(meter.stats(UnixMs::new(30_000)).unwrap().baseline.is_none());
    }

    #[test]
    fn speed_window_decays_and_history_is_bounded() {
        let mut meter = SpeedMeter::default();
        for tenth in 0..10_000 {
            meter.push(UnixMs::new(tenth * 100), BUY, 1.0);
        }
        assert!(meter.buckets.len() <= SpeedMeter::SPAN as usize);
        let quiet = meter.stats(UnixMs::new(1_020_000)).unwrap();
        assert_eq!(quiet.current.prints, 0.0);
    }
}
