use super::{BigTradeEntry, ClusterSettings};
use exchange::{AggressorSide, Trade, UnixMs, adapter::MarketKind, unit::Price, unit::Qty};
use std::collections::VecDeque;

/// A cluster is a burst when its trade rate over the cluster window reaches
/// this multiple of the recent average.
const BURST_RATE_MULTIPLE: f64 = 4.0;
const BURST_MIN_TRADES: u32 = 5;
const BASELINE_SECONDS: u64 = 60;
const MIN_BASELINE_SECONDS: u64 = 10;

/// The limit a cluster is judged against, and whether it came from the auto rule.
#[derive(Debug, Clone, Copy)]
pub struct Limit {
    pub value: f64,
    pub auto: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct MarketCtx {
    /// The ticker's minimum tick, in price units.
    pub tick_units: i64,
    pub market_type: MarketKind,
    pub size_in_quote: bool,
}

#[derive(Debug, Clone, Copy)]
struct OpenCluster {
    entry: BigTradeEntry,
    anchor: Price,
    /// Base-asset size, the weight of the average price.
    base: f64,
    /// Average trades per second before the cluster began, when known.
    baseline: Option<f64>,
    emitted: bool,
}

/// Result of pushing one trade.
pub struct Push {
    /// The cluster this trade is part of, after the trade.
    pub entry: BigTradeEntry,
    /// The previous open cluster of the same side, now closed.
    pub replaced: Option<BigTradeEntry>,
    /// The cluster has reached its limit.
    pub emitted: bool,
}

/// Trades per second over the last minute of completed seconds.
#[derive(Clone, Debug, Default)]
struct TradeRate {
    first_second: Option<u64>,
    seconds: VecDeque<(u64, u32)>,
    total: u64,
}

impl TradeRate {
    fn push(&mut self, time: UnixMs) {
        let second = time.as_u64() / 1_000;
        // A silence longer than the whole window may be a lost feed, so the
        // average starts over instead of counting it as quiet.
        if self
            .seconds
            .back()
            .is_some_and(|&(last, _)| last + BASELINE_SECONDS < second)
        {
            *self = Self::default();
        }
        self.first_second.get_or_insert(second);
        match self.seconds.back_mut() {
            Some((last, count)) if *last >= second => *count += 1,
            _ => self.seconds.push_back((second, 1)),
        }
        self.total += 1;
        while let Some(&(oldest, count)) = self.seconds.front()
            && oldest + BASELINE_SECONDS < second
        {
            self.seconds.pop_front();
            self.total -= u64::from(count);
        }
    }

    /// Average before the second containing `time`; `None` without enough
    /// history.
    fn average_before(&self, time: UnixMs) -> Option<f64> {
        let second = time.as_u64() / 1_000;
        let covered = second
            .checked_sub(self.first_second?)?
            .min(BASELINE_SECONDS);
        if covered < MIN_BASELINE_SECONDS {
            return None;
        }
        let trades: u64 = self
            .seconds
            .iter()
            .filter(|(at, _)| *at < second && *at + covered >= second)
            .map(|(_, count)| u64::from(*count))
            .sum();
        (trades > 0).then(|| trades as f64 / covered as f64)
    }
}

/// Groups same-side trades that are close in time and price. Slot 0 is buy,
/// slot 1 sell and slot 2 unknown side.
#[derive(Clone, Debug)]
pub(crate) struct TradeClusterer {
    settings: ClusterSettings,
    open: [Option<OpenCluster>; 3],
    rate: TradeRate,
}

impl TradeClusterer {
    pub(crate) fn new(settings: ClusterSettings) -> Self {
        Self {
            settings,
            open: [None; 3],
            rate: TradeRate::default(),
        }
    }

    /// Adds a trade. `limit_at` is asked for the limit of a cluster when it opens.
    pub(crate) fn push(
        &mut self,
        index: usize,
        trade: &Trade,
        market: MarketCtx,
        limit_at: impl FnOnce(UnixMs) -> Limit,
    ) -> Push {
        let slot = if trade.side == AggressorSide::Unknown {
            2
        } else {
            usize::from(trade.side.is_sell())
        };
        let notional =
            market
                .market_type
                .qty_in_quote_value(trade.qty, trade.price, market.size_in_quote);
        let reach = market
            .tick_units
            .saturating_mul(i64::from(self.settings.ticks));
        let window_ms = u64::from(self.settings.window_ms);
        let price = trade.price.to_f64();
        let base = if price > 0.0 { notional / price } else { 0.0 };
        let previous = self.open[slot];

        let joins = previous.is_some_and(|open| {
            trade.time >= open.entry.time
                && trade.time.as_u64() - open.entry.time.as_u64() <= window_ms
                && trade.price.units.abs_diff(open.anchor.units) <= reach.unsigned_abs()
        });

        let mut replaced = None;
        let mut cluster = match previous {
            Some(mut open) if joins => {
                let entry = &mut open.entry;
                entry.last_time = entry.last_time.max(trade.time);
                entry.count = entry.count.saturating_add(1);
                entry.qty = Qty::from_units(entry.qty.units.saturating_add(trade.qty.units));
                entry.notional += notional;
                if entry.side != trade.side {
                    entry.side = AggressorSide::inferred(entry.side.is_sell());
                }
                open.base += base;
                if open.base > 0.0 {
                    entry.price = Price::from_f64(entry.notional / open.base);
                }
                open
            }
            _ => {
                replaced = previous.map(|open| open.entry);
                let limit = limit_at(trade.time);
                OpenCluster {
                    entry: BigTradeEntry {
                        index,
                        time: trade.time,
                        last_time: trade.time,
                        price: trade.price,
                        qty: trade.qty,
                        notional,
                        is_sell: trade.is_sell,
                        side: trade.side,
                        count: 1,
                        burst: false,
                        limit: limit.value,
                        auto_limit: limit.auto,
                    },
                    anchor: trade.price,
                    base,
                    baseline: self.rate.average_before(trade.time),
                    emitted: false,
                }
            }
        };
        self.rate.push(trade.time);

        cluster.entry.burst = cluster.entry.count >= BURST_MIN_TRADES
            && cluster.baseline.is_some_and(|average| {
                f64::from(cluster.entry.count) * 1_000.0 / window_ms as f64
                    >= BURST_RATE_MULTIPLE * average
            });
        if cluster.entry.notional >= cluster.entry.limit {
            cluster.emitted = true;
        }

        let push = Push {
            entry: cluster.entry,
            replaced,
            emitted: cluster.emitted,
        };
        self.open[slot] = Some(cluster);
        push
    }

    /// Closes every open cluster whose entry `keep` rejects.
    pub(crate) fn close_where(&mut self, keep: impl Fn(&BigTradeEntry) -> bool) {
        for slot in &mut self.open {
            if slot.is_some_and(|open| !keep(&open.entry)) {
                *slot = None;
            }
        }
    }

    pub(crate) fn reset(&mut self) {
        self.open = [None; 3];
        self.rate = TradeRate::default();
    }
}
