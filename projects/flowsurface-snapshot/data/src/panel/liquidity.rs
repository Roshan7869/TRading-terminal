//! Liquidity analytics over aggregated L2 depth and executed trades.
//!
//! Depth carries no order identity, so everything that is not an executed
//! trade is inferred from changes in the displayed size of a price level.

use super::ladder::Side;
use exchange::{
    AggressorSide, Trade, UnixMs,
    unit::price::{Price, PriceStep},
    unit::qty::Qty,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque, btree_map::Entry};

/// Depth and trades come from separate streams, so a trade and the decrease it
/// explains are paired when their exchange times are this close.
const MATCH_TOLERANCE_MS: u64 = 500;
/// Upper bound on retained level changes, whatever the window.
const MAX_FLOW_EVENTS: usize = 200_000;

pub const WALL_MIN_DURATION_MS: u64 = 5_000;
/// Fewer visible levels than this give no meaningful median.
const WALL_MIN_LEVELS: usize = 5;
const MAX_WALLS_PER_SIDE: usize = 64;
const MAX_ENDED_WALLS: usize = 64;
const ENDED_WALL_RETENTION_MS: u64 = 5 * 60_000;

pub const ICEBERG_MIN_RATIO: i64 = 2;
pub const ICEBERG_MIN_REFILLS: u32 = 3;
const ICEBERG_REFILL_MS: u64 = 1_000;
const ICEBERG_IDLE_MS: u64 = 10_000;
const ICEBERG_CANDIDATE_IDLE_MS: u64 = 60_000;
const MAX_EPISODES_PER_SIDE: usize = 256;

pub const ICEBERG_CAVEAT: &str =
    "Inferred from aggregated depth. Updates every 100 ms or slower can hide refills.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PullWindow {
    Secs5,
    #[default]
    Secs15,
    Secs60,
}

impl PullWindow {
    pub const ALL: [Self; 3] = [Self::Secs5, Self::Secs15, Self::Secs60];

    pub const fn millis(self) -> u64 {
        match self {
            Self::Secs5 => 5_000,
            Self::Secs15 => 15_000,
            Self::Secs60 => 60_000,
        }
    }
}

impl std::fmt::Display for PullWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} s", self.millis() / 1_000)
    }
}

/// Displayed quantity added and removed at one price over the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LevelFlow {
    pub added: Qty,
    pub removed: Qty,
    /// Part of `removed` explained by trades at this price.
    pub traded: Qty,
}

impl LevelFlow {
    /// Inferred: removed without a matching trade.
    pub fn pulled(self) -> Qty {
        Qty::from_units(self.removed.units.saturating_sub(self.traded.units).max(0))
    }
}

#[derive(Default)]
struct LevelTotals {
    flow: LevelFlow,
    events: usize,
}

struct FlowEvent {
    time: UnixMs,
    side: usize,
    price: Price,
    flow: LevelFlow,
}

struct PendingDecrease {
    time: UnixMs,
    remaining: i64,
    event: u64,
    before: i64,
    after: i64,
}

#[derive(Default)]
struct Pending {
    decreases: VecDeque<PendingDecrease>,
    trades: VecDeque<(UnixMs, i64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WallEnd {
    Gone,
    Outgrown,
    OutOfView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WallState {
    Active,
    /// Removed mostly by trades.
    Consumed,
    /// Removed mostly without trades. Inferred.
    Withdrawn,
    /// The received book no longer reaches the price.
    OutOfView,
    /// Still displays most of its size, but its neighbours grew.
    Outgrown,
}

impl WallState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Consumed => "consumed",
            Self::Withdrawn => "withdrawn (inferred)",
            Self::OutOfView => "moved out of view",
            Self::Outgrown => "no longer stands out",
        }
    }
}

/// A price level displaying far more than its neighbours.
#[derive(Debug, Clone, Copy)]
pub struct Wall {
    pub price: Price,
    pub is_bid: bool,
    pub first_seen: UnixMs,
    pub last_seen: UnixMs,
    pub peak: Qty,
    pub last: Qty,
    /// All trades at the price while the wall stood.
    pub traded: Qty,
    removed: Qty,
    removed_by_trades: Qty,
    pub replenished: u32,
    weighted: i128,
    reduced: bool,
    end: Option<WallEnd>,
}

impl Wall {
    pub fn duration_ms(&self) -> u64 {
        self.last_seen.saturating_diff(self.first_seen)
    }

    /// Duration-weighted average displayed size.
    pub fn average(&self) -> Qty {
        match self.duration_ms() {
            0 => self.last,
            ms => Qty::from_units((self.weighted / i128::from(ms)) as i64),
        }
    }

    /// Inferred: removed without a matching trade.
    pub fn pulled(&self) -> Qty {
        Qty::from_units(
            self.removed
                .units
                .saturating_sub(self.removed_by_trades.units)
                .max(0),
        )
    }

    pub fn state(&self) -> WallState {
        match self.end {
            None => WallState::Active,
            Some(WallEnd::OutOfView) => WallState::OutOfView,
            Some(WallEnd::Outgrown) => WallState::Outgrown,
            Some(WallEnd::Gone) => {
                if self.removed_by_trades.units > 0
                    && i128::from(self.removed_by_trades.units) * 2
                        >= i128::from(self.removed.units)
                {
                    WallState::Consumed
                } else {
                    WallState::Withdrawn
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Reduction {
    time: UnixMs,
    after: i64,
    traded: bool,
    restored: bool,
    counted: bool,
}

#[derive(Clone, Copy)]
struct Episode {
    traded: i64,
    max_displayed: i64,
    /// Displayed size the current drain started from.
    shown: i64,
    /// Traded since the last refill and not made up for by smaller additions.
    open_traded: i64,
    /// Traded in the drains that were refilled. Other traders topping up an
    /// ordinary level never empty it, so their volume does not count here.
    refilled: i64,
    refills: u32,
    last_trade: UnixMs,
    gone_since: Option<UnixMs>,
    reduction: Option<Reduction>,
}

impl Episode {
    fn count_refill(&mut self) {
        if let Some(reduction) = &mut self.reduction
            && reduction.traded
            && reduction.restored
            && !reduction.counted
        {
            reduction.counted = true;
            self.refilled = self.refilled.saturating_add(self.open_traded);
            self.open_traded = 0;
            self.refills = self.refills.saturating_add(1);
        }
    }

    fn is_candidate(&self) -> bool {
        self.refills >= ICEBERG_MIN_REFILLS
            && self.max_displayed > 0
            && self.refilled >= self.max_displayed.saturating_mul(ICEBERG_MIN_RATIO)
    }
}

/// A level that was mostly traded away and restored again and again, for more
/// than it ever displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IcebergCandidate {
    pub price: Price,
    pub is_bid: bool,
    pub traded: Qty,
    pub max_displayed: Qty,
    pub refills: u32,
    /// 0 to 100, half from the traded-to-displayed ratio, half from refills.
    pub score: u8,
}

fn iceberg_score(traded: i64, max_displayed: i64, refills: u32) -> u8 {
    let ratio = (traded as f64 / max_displayed as f64 / 10.0).clamp(0.0, 1.0);
    let refills = (f64::from(refills) / 10.0).clamp(0.0, 1.0);
    (50.0 * ratio + 50.0 * refills).round() as u8
}

/// Tracks level changes between consecutive books of one instrument at one
/// price grouping. Books must already be grouped to that step.
pub struct LiquidityTracker {
    synced: bool,
    window: PullWindow,
    wall_multiple: u32,
    books: [BTreeMap<Price, Qty>; 2],
    events: VecDeque<FlowEvent>,
    first_event: u64,
    totals: [BTreeMap<Price, LevelTotals>; 2],
    pending: BTreeMap<(usize, Price), Pending>,
    walls: [BTreeMap<Price, Wall>; 2],
    ended_walls: VecDeque<Wall>,
    episodes: [BTreeMap<Price, Episode>; 2],
}

pub const DEFAULT_WALL_MULTIPLE: u32 = 5;

impl Default for LiquidityTracker {
    fn default() -> Self {
        Self {
            synced: false,
            window: PullWindow::default(),
            wall_multiple: DEFAULT_WALL_MULTIPLE,
            books: Default::default(),
            events: VecDeque::new(),
            first_event: 0,
            totals: Default::default(),
            pending: BTreeMap::new(),
            walls: Default::default(),
            ended_walls: VecDeque::new(),
            episodes: Default::default(),
        }
    }
}

impl LiquidityTracker {
    /// A new window length starts empty: older changes are no longer held.
    pub fn set_window(&mut self, window: PullWindow) {
        if self.window != window {
            self.window = window;
            self.clear_flow();
        }
    }

    pub fn set_wall_multiple(&mut self, multiple: u32) {
        self.wall_multiple = multiple.max(2);
    }

    pub fn window(&self) -> PullWindow {
        self.window
    }

    fn clear_flow(&mut self) {
        self.first_event = self.first_event.saturating_add(self.events.len() as u64);
        self.events.clear();
        self.totals = Default::default();
    }

    /// Sequence loss or resync: nothing may be measured across it. Walls that
    /// already ended stay, the ones still standing have an unknown fate.
    pub fn reset(&mut self) {
        self.synced = false;
        self.books = Default::default();
        self.clear_flow();
        self.pending.clear();
        self.walls = Default::default();
        self.episodes = Default::default();
    }

    /// Forgets everything, for a new instrument or price step.
    pub fn clear(&mut self) {
        self.reset();
        self.ended_walls.clear();
    }

    pub fn flow_at(&self, side: Side, price: Price) -> Option<LevelFlow> {
        self.totals[side.idx()].get(&price).map(|total| total.flow)
    }

    /// Standing walls older than the minimum duration, then ended ones.
    pub fn walls(&self) -> impl Iterator<Item = &Wall> {
        self.walls
            .iter()
            .flat_map(BTreeMap::values)
            .filter(|wall| wall.duration_ms() >= WALL_MIN_DURATION_MS)
            .chain(self.ended_walls.iter())
    }

    pub fn iceberg_at(&self, side: Side, price: Price) -> Option<IcebergCandidate> {
        self.episodes[side.idx()]
            .get(&price)
            .filter(|episode| episode.is_candidate())
            .map(|episode| Self::candidate(side.is_bid(), price, episode))
    }

    pub fn icebergs(&self) -> impl Iterator<Item = IcebergCandidate> + '_ {
        self.episodes
            .iter()
            .enumerate()
            .flat_map(|(side, episodes)| {
                episodes
                    .iter()
                    .filter(|(_, episode)| episode.is_candidate())
                    .map(move |(price, episode)| {
                        Self::candidate(side == Side::Bid.idx(), *price, episode)
                    })
            })
    }

    fn candidate(is_bid: bool, price: Price, episode: &Episode) -> IcebergCandidate {
        IcebergCandidate {
            price,
            is_bid,
            traded: Qty::from_units(episode.traded),
            max_displayed: Qty::from_units(episode.max_displayed),
            refills: episode.refills,
            score: iceberg_score(episode.traded, episode.max_displayed, episode.refills),
        }
    }

    /// Consumes the next book. The first one after a reset only sets the
    /// baseline.
    pub fn on_book(
        &mut self,
        bids: &BTreeMap<Price, Qty>,
        asks: &BTreeMap<Price, Qty>,
        time: UnixMs,
    ) {
        let next = [(Side::Bid, bids), (Side::Ask, asks)];
        if !self.synced {
            self.synced = true;
            for (side, book) in next {
                self.books[side.idx()] = book.clone();
            }
            return;
        }

        for (side, book) in next {
            let previous = std::mem::take(&mut self.books[side.idx()]);
            self.apply_changes(side, &previous, book, time);
            self.books[side.idx()] = book.clone();
            self.update_walls(side, time);
        }
        self.expire(time);
    }

    fn apply_changes(
        &mut self,
        side: Side,
        previous: &BTreeMap<Price, Qty>,
        next: &BTreeMap<Price, Qty>,
        time: UnixMs,
    ) {
        // Beyond the deepest received level the size is unknown, not zero. A
        // grouped deepest level may hold only part of its ticks.
        let deepest = |book: &BTreeMap<Price, Qty>| match side {
            Side::Bid => book.keys().next().copied(),
            Side::Ask => book.keys().next_back().copied(),
        };
        let (Some(before), Some(after)) = (deepest(previous), deepest(next)) else {
            return;
        };
        let known = |price: Price| match side {
            Side::Bid => price > before.max(after),
            Side::Ask => price < before.min(after),
        };

        // Both books are sorted by price: one pass over the two of them.
        let mut changes = Vec::new();
        let mut earlier = previous.iter().peekable();
        let gone = |price: Price, old: Qty| {
            (old != Qty::ZERO && known(price)).then_some((price, old.units, 0))
        };
        for (&price, &qty) in next {
            while let Some((&was, &old)) = earlier.next_if(|(was, _)| **was < price) {
                changes.extend(gone(was, old));
            }
            let old = earlier
                .next_if(|(was, _)| **was == price)
                .map_or(Qty::ZERO, |(_, old)| *old);
            if old != qty && known(price) {
                changes.push((price, old.units, qty.units));
            }
        }
        changes.extend(earlier.filter_map(|(&price, &old)| gone(price, old)));

        for (price, old, new) in changes {
            if new < old {
                self.on_decrease(side, price, old, new, time);
            } else {
                self.on_increase(side, price, old, new, time);
            }
        }
    }

    fn push_event(&mut self, side: Side, price: Price, time: UnixMs, flow: LevelFlow) -> u64 {
        let total = self.totals[side.idx()].entry(price).or_default();
        total.events += 1;
        add_flow(&mut total.flow, flow);
        self.events.push_back(FlowEvent {
            time,
            side: side.idx(),
            price,
            flow,
        });
        self.first_event + self.events.len() as u64 - 1
    }

    fn on_decrease(&mut self, side: Side, price: Price, old: i64, new: i64, time: UnixMs) {
        let removed = old - new;
        let pending = self.pending.entry((side.idx(), price)).or_default();
        let mut matched = 0;
        for (trade_time, remaining) in &mut pending.trades {
            if within_tolerance(*trade_time, time) {
                let taken = (*remaining).min(removed - matched);
                *remaining -= taken;
                matched += taken;
            }
        }
        pending.trades.retain(|(_, remaining)| *remaining > 0);

        let flow = LevelFlow {
            added: Qty::ZERO,
            removed: Qty::from_units(removed),
            traded: Qty::from_units(matched),
        };
        let event = self.push_event(side, price, time, flow);
        if matched < removed {
            self.pending
                .entry((side.idx(), price))
                .or_default()
                .decreases
                .push_back(PendingDecrease {
                    time,
                    remaining: removed - matched,
                    event,
                    before: old,
                    after: new,
                });
        }

        if let Some(wall) = self.walls[side.idx()].get_mut(&price) {
            wall.removed = add_qty(wall.removed, removed);
            wall.removed_by_trades = add_qty(wall.removed_by_trades, matched);
            wall.reduced = true;
        }
        if let Some(episode) = self.episodes[side.idx()].get_mut(&price) {
            episode.max_displayed = episode.max_displayed.max(old);
            // A level left alone for longer than a refill takes has settled at
            // its new size.
            let settled = episode
                .reduction
                .is_none_or(|last| time.saturating_diff(last.time) > ICEBERG_REFILL_MS);
            episode.shown = if settled { old } else { episode.shown.max(old) };
            episode.reduction = Some(Reduction {
                time,
                after: new,
                traded: matched > 0,
                restored: false,
                counted: false,
            });
        }
    }

    fn on_increase(&mut self, side: Side, price: Price, old: i64, new: i64, time: UnixMs) {
        let flow = LevelFlow {
            added: Qty::from_units(new - old),
            ..LevelFlow::default()
        };
        self.push_event(side, price, time, flow);

        if let Some(wall) = self.walls[side.idx()].get_mut(&price)
            && wall.reduced
        {
            wall.replenished = wall.replenished.saturating_add(1);
            wall.reduced = false;
        }

        if let Some(episode) = self.episodes[side.idx()].get_mut(&price) {
            episode.max_displayed = episode.max_displayed.max(new);
            if let Some(reduction) = &mut episode.reduction
                && time.saturating_diff(reduction.time) <= ICEBERG_REFILL_MS
                && reduction.after <= episode.shown / 2
                && new.saturating_sub(reduction.after) >= (episode.shown - reduction.after) / 2
            {
                reduction.restored = true;
                episode.shown = new;
                episode.count_refill();
            } else {
                episode.shown = episode.shown.max(new);
                episode.open_traded = episode.open_traded.saturating_sub(new - old).max(0);
            }
        }
    }

    pub fn on_trades(&mut self, trades: &[Trade], step: PriceStep) {
        for trade in trades {
            let qty = trade.book_qty().units;
            if !self.synced || qty <= 0 {
                continue;
            }
            // A resting bid is hit by a seller, a resting ask by a buyer.
            match trade.side {
                AggressorSide::Unknown => {
                    let bid = trade.price.round_to_side_step(true, step);
                    let mut left = self.match_trade(Side::Bid, bid, qty, trade.time);
                    let ask = trade.price.round_to_side_step(false, step);
                    if left > 0 {
                        left = self.match_trade(Side::Ask, ask, left, trade.time);
                    }
                    // Printed ahead of its book: keep it for the side showing
                    // the price, so the decrease is not counted as pulled.
                    let shown = [(Side::Bid, bid), (Side::Ask, ask)]
                        .into_iter()
                        .find(|(side, price)| self.books[side.idx()].contains_key(price));
                    if left > 0
                        && let Some((side, price)) = shown
                    {
                        self.pending
                            .entry((side.idx(), price))
                            .or_default()
                            .trades
                            .push_back((trade.time, left));
                    }
                }
                aggressor => {
                    let side = if aggressor.is_sell() {
                        Side::Bid
                    } else {
                        Side::Ask
                    };
                    let price = trade.price.round_to_side_step(side.is_bid(), step);
                    self.trade_through(side, price);
                    self.extend_episode(side, price, qty, trade.time);
                    let left = self.match_trade(side, price, qty, trade.time);
                    if left > 0 {
                        self.pending
                            .entry((side.idx(), price))
                            .or_default()
                            .trades
                            .push_back((trade.time, left));
                    }
                }
            }
        }
    }

    /// Pairs a trade with decreases already seen and returns what is left.
    fn match_trade(&mut self, side: Side, price: Price, qty: i64, time: UnixMs) -> i64 {
        let wall = self.walls[side.idx()].get_mut(&price);
        let wall = match wall {
            Some(wall) => Some(wall),
            None => self.ended_walls.iter_mut().rev().find(|wall| {
                wall.price == price
                    && wall.is_bid == side.is_bid()
                    && within_tolerance(wall.last_seen, time)
            }),
        };

        let mut left = qty;
        let mut explained = Vec::new();
        if let Some(pending) = self.pending.get_mut(&(side.idx(), price)) {
            for decrease in &mut pending.decreases {
                if left > 0 && within_tolerance(decrease.time, time) {
                    let taken = decrease.remaining.min(left);
                    decrease.remaining -= taken;
                    left -= taken;
                    explained.push((decrease.event, decrease.time, taken));
                }
            }
            pending.decreases.retain(|decrease| decrease.remaining > 0);
        }

        if let Some(wall) = wall {
            wall.traded = add_qty(wall.traded, qty);
            wall.removed_by_trades = add_qty(wall.removed_by_trades, qty - left);
        }
        for (event, decrease_time, taken) in explained {
            if let Some(index) = event.checked_sub(self.first_event)
                && let Some(event) = self.events.get_mut(index as usize)
            {
                event.flow.traded = add_qty(event.flow.traded, taken);
                if let Some(total) = self.totals[event.side].get_mut(&event.price) {
                    total.flow.traded = add_qty(total.flow.traded, taken);
                }
            }
            if let Some(episode) = self.episodes[side.idx()].get_mut(&price)
                && let Some(reduction) = &mut episode.reduction
                && reduction.time == decrease_time
            {
                reduction.traded = true;
                episode.count_refill();
            }
        }
        left
    }

    /// A print beyond a level means price went through it.
    fn trade_through(&mut self, side: Side, price: Price) {
        self.episodes[side.idx()].retain(|level, _| match side {
            Side::Bid => *level <= price,
            Side::Ask => *level >= price,
        });
    }

    fn extend_episode(&mut self, side: Side, price: Price, qty: i64, time: UnixMs) {
        let displayed = self.books[side.idx()]
            .get(&price)
            .map_or(0, |qty| qty.units);
        // The book may have shown the decrease before the trade arrived.
        let seen = self
            .pending
            .get(&(side.idx(), price))
            .and_then(|pending| pending.decreases.back())
            .filter(|decrease| within_tolerance(decrease.time, time))
            .map(|decrease| (decrease.time, decrease.before, decrease.after));

        let episodes = &mut self.episodes[side.idx()];
        if !episodes.contains_key(&price) {
            if displayed == 0 && seen.is_none() {
                return;
            }
            if episodes.len() >= MAX_EPISODES_PER_SIDE
                && let Some(oldest) = episodes
                    .iter()
                    .min_by_key(|(_, episode)| episode.last_trade)
                    .map(|(price, _)| *price)
            {
                episodes.remove(&oldest);
            }
        }
        let episode = episodes.entry(price).or_insert(Episode {
            traded: 0,
            max_displayed: 0,
            shown: displayed.max(seen.map_or(0, |(_, before, _)| before)),
            open_traded: 0,
            refilled: 0,
            refills: 0,
            last_trade: time,
            gone_since: None,
            reduction: seen.map(|(time, _, after)| Reduction {
                time,
                after,
                traded: false,
                restored: false,
                counted: false,
            }),
        });
        episode.traded = episode.traded.saturating_add(qty);
        episode.open_traded = episode.open_traded.saturating_add(qty);
        episode.last_trade = time;
        episode.max_displayed = episode
            .max_displayed
            .max(displayed)
            .max(seen.map_or(0, |(_, before, _)| before));
    }

    fn wall_threshold(&self, side: Side) -> Option<i64> {
        let mut sizes: Vec<i64> = self.books[side.idx()]
            .values()
            .map(|qty| qty.units)
            .filter(|units| *units > 0)
            .collect();
        if sizes.len() < WALL_MIN_LEVELS {
            return None;
        }
        let middle = sizes.len() / 2;
        let median = *sizes.select_nth_unstable(middle).1;
        Some(median.saturating_mul(i64::from(self.wall_multiple)))
    }

    fn update_walls(&mut self, side: Side, time: UnixMs) {
        let threshold = self.wall_threshold(side);
        let book = &self.books[side.idx()];
        let deepest = match side {
            Side::Bid => book.keys().next().copied(),
            Side::Ask => book.keys().next_back().copied(),
        };

        let mut ended = Vec::new();
        for (price, wall) in &mut self.walls[side.idx()] {
            let visible = deepest.is_some_and(|deepest| match side {
                Side::Bid => *price >= deepest,
                Side::Ask => *price <= deepest,
            });
            if !visible {
                wall.end = Some(WallEnd::OutOfView);
                ended.push(*price);
                continue;
            }
            let qty = book.get(price).copied().unwrap_or(Qty::ZERO);
            let elapsed = time.saturating_diff(wall.last_seen);
            wall.weighted += i128::from(wall.last.units) * i128::from(elapsed);
            wall.last_seen = time;
            wall.last = qty;
            wall.peak = wall.peak.max(qty);
            // Ends at half the threshold so a wall does not flicker around it.
            if qty.units <= 0 || threshold.is_some_and(|threshold| qty.units < threshold / 2) {
                wall.end = Some(if qty.units > wall.peak.units / 2 {
                    WallEnd::Outgrown
                } else {
                    WallEnd::Gone
                });
                ended.push(*price);
            }
        }

        for price in ended {
            if let Some(wall) = self.walls[side.idx()].remove(&price)
                && wall.duration_ms() >= WALL_MIN_DURATION_MS
            {
                if self.ended_walls.len() >= MAX_ENDED_WALLS {
                    self.ended_walls.pop_front();
                }
                self.ended_walls.push_back(wall);
            }
        }

        let Some(threshold) = threshold else {
            return;
        };
        let walls = &mut self.walls[side.idx()];
        // Best price outwards, so the cap keeps the walls nearest the market.
        let book = &self.books[side.idx()];
        let mut bids = book.iter().rev();
        let mut asks = book.iter();
        let outwards: &mut dyn Iterator<Item = (&Price, &Qty)> = match side {
            Side::Bid => &mut bids,
            Side::Ask => &mut asks,
        };
        let mut standing = 0;
        for (&price, &qty) in outwards {
            if standing >= MAX_WALLS_PER_SIDE {
                break;
            }
            match walls.entry(price) {
                Entry::Occupied(_) => standing += 1,
                Entry::Vacant(slot) if qty.units >= threshold => {
                    standing += 1;
                    slot.insert(Wall {
                        price,
                        is_bid: side.is_bid(),
                        first_seen: time,
                        last_seen: time,
                        peak: qty,
                        last: qty,
                        traded: Qty::ZERO,
                        removed: Qty::ZERO,
                        removed_by_trades: Qty::ZERO,
                        replenished: 0,
                        weighted: 0,
                        reduced: false,
                        end: None,
                    });
                }
                Entry::Vacant(_) => {}
            }
        }
        while walls.len() > MAX_WALLS_PER_SIDE {
            match side {
                Side::Bid => walls.pop_first(),
                Side::Ask => walls.pop_last(),
            };
        }
    }

    fn expire(&mut self, time: UnixMs) {
        let window = self.window.millis();
        while let Some(event) = self.events.front() {
            if time.saturating_diff(event.time) <= window && self.events.len() <= MAX_FLOW_EVENTS {
                break;
            }
            let Some(event) = self.events.pop_front() else {
                break;
            };
            self.first_event += 1;
            let totals = &mut self.totals[event.side];
            if let Some(total) = totals.get_mut(&event.price) {
                total.events -= 1;
                if total.events == 0 {
                    totals.remove(&event.price);
                } else {
                    sub_flow(&mut total.flow, event.flow);
                }
            }
        }

        let recent = |then: UnixMs| time.saturating_diff(then) <= MATCH_TOLERANCE_MS;
        self.pending.retain(|_, pending| {
            pending.decreases.retain(|decrease| recent(decrease.time));
            pending.trades.retain(|(then, _)| recent(*then));
            !(pending.decreases.is_empty() && pending.trades.is_empty())
        });

        while self
            .ended_walls
            .front()
            .is_some_and(|wall| time.saturating_diff(wall.last_seen) > ENDED_WALL_RETENTION_MS)
        {
            self.ended_walls.pop_front();
        }

        let [bids, asks] = &self.books;
        let best_bid = bids.keys().next_back().copied();
        let best_ask = asks.keys().next().copied();
        for (side, episodes) in self.episodes.iter_mut().enumerate() {
            let is_bid = side == Side::Bid.idx();
            let book = if is_bid { bids } else { asks };
            episodes.retain(|price, episode| {
                let crossed = if is_bid {
                    best_ask.is_some_and(|ask| ask <= *price)
                } else {
                    best_bid.is_some_and(|bid| bid >= *price)
                };
                if book.contains_key(price) {
                    episode.gone_since = None;
                } else {
                    episode.gone_since.get_or_insert(time);
                }
                let gone = episode
                    .gone_since
                    .is_some_and(|since| time.saturating_diff(since) > ICEBERG_REFILL_MS);
                let idle = if episode.is_candidate() {
                    ICEBERG_CANDIDATE_IDLE_MS
                } else {
                    ICEBERG_IDLE_MS
                };
                !crossed && !gone && time.saturating_diff(episode.last_trade) <= idle
            });
        }
    }
}

fn within_tolerance(a: UnixMs, b: UnixMs) -> bool {
    a.saturating_diff(b).max(b.saturating_diff(a)) <= MATCH_TOLERANCE_MS
}

fn add_qty(qty: Qty, units: i64) -> Qty {
    Qty::from_units(qty.units.saturating_add(units))
}

fn add_flow(total: &mut LevelFlow, flow: LevelFlow) {
    total.added = add_qty(total.added, flow.added.units);
    total.removed = add_qty(total.removed, flow.removed.units);
    total.traded = add_qty(total.traded, flow.traded.units);
}

fn sub_flow(total: &mut LevelFlow, flow: LevelFlow) {
    total.added = add_qty(total.added, -flow.added.units);
    total.removed = add_qty(total.removed, -flow.removed.units);
    total.traded = add_qty(total.traded, -flow.traded.units);
}

pub const DEFAULT_NEAR_BPS: u32 = 5;
pub const DEFAULT_FAR_BPS: u32 = 25;

/// One side of the liquidity summary. `None` where the received book does not
/// reach the end of the band.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BandSide {
    pub near: Option<Qty>,
    pub far: Option<Qty>,
    /// Share of near depth held by its three largest levels, 0 to 1.
    pub concentration: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LiquiditySummary {
    pub bid: BandSide,
    pub ask: BandSide,
}

/// `(bid - ask) / (bid + ask)`, when both are known and not both empty.
pub fn balance(bid: Option<Qty>, ask: Option<Qty>) -> Option<f64> {
    let (bid, ask) = (bid?.units as f64, ask?.units as f64);
    (bid + ask > 0.0).then(|| (bid - ask) / (bid + ask))
}

/// Depth within `near_bps` of mid, and from there out to `far_bps`, from the
/// ungrouped book. `None` without a two-sided, uncrossed book.
pub fn liquidity_summary(
    bids: &BTreeMap<Price, Qty>,
    asks: &BTreeMap<Price, Qty>,
    near_bps: u32,
    far_bps: u32,
) -> Option<LiquiditySummary> {
    let positive = |(_, qty): &(&Price, &Qty)| qty.units > 0;
    let best_bid = *bids.iter().rev().find(positive)?.0;
    let best_ask = *asks.iter().find(positive)?.0;
    if best_bid >= best_ask {
        return None;
    }
    // Twice the mid keeps the half tick exact.
    let mid = i128::from(best_bid.units) + i128::from(best_ask.units);
    let distance = |price: Price| (i128::from(price.units) * 2 - mid).abs() * 10_000;
    let (near, far) = (
        i128::from(near_bps) * mid,
        i128::from(far_bps.max(near_bps)) * mid,
    );

    let side = |levels: &mut dyn Iterator<Item = (&Price, &Qty)>| {
        let mut near_sum = 0i64;
        let mut far_sum = 0i64;
        let mut largest = [0i64; 3];
        let mut reach = 0;
        for (&price, &qty) in levels.filter(|(_, qty)| qty.units > 0) {
            let away = distance(price);
            reach = away;
            if away <= near {
                near_sum = near_sum.saturating_add(qty.units);
                if qty.units > largest[0] {
                    largest[0] = qty.units;
                    largest.sort_unstable();
                }
            } else if away <= far {
                far_sum = far_sum.saturating_add(qty.units);
            } else {
                break;
            }
        }
        let near_sum = (reach >= near).then_some(near_sum);
        BandSide {
            near: near_sum.map(Qty::from_units),
            far: (reach >= far).then(|| Qty::from_units(far_sum)),
            concentration: near_sum
                .filter(|sum| *sum > 0)
                .map(|sum| largest.iter().map(|units| *units as f64).sum::<f64>() / sum as f64),
        }
    };

    Some(LiquiditySummary {
        bid: side(&mut bids.iter().rev()),
        ask: side(&mut asks.iter()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(p: f64) -> Price {
        Price::from_f64(p)
    }

    fn qty(q: f64) -> Qty {
        Qty::from_f64(q)
    }

    fn book(levels: &[(f64, f64)]) -> BTreeMap<Price, Qty> {
        levels.iter().map(|&(p, q)| (price(p), qty(q))).collect()
    }

    fn step() -> PriceStep {
        PriceStep {
            units: price(1.0).units,
        }
    }

    fn sell(time: u64, at: f64, size: f64) -> Trade {
        Trade::native(UnixMs::new(time), true, price(at), qty(size))
    }

    /// Bids 100 down to 94 and asks 101 up to 107, one lot each, with the given
    /// size at the best bid.
    struct Feed {
        tracker: LiquidityTracker,
    }

    impl Feed {
        fn new() -> Self {
            Self {
                tracker: LiquidityTracker::default(),
            }
        }

        fn push(&mut self, time: u64, overrides: &[(f64, f64)]) {
            let mut bids: BTreeMap<_, _> = (94..=100)
                .map(|p| (price(f64::from(p)), qty(1.0)))
                .collect();
            let asks: BTreeMap<_, _> = (101..=107)
                .map(|p| (price(f64::from(p)), qty(1.0)))
                .collect();
            for &(p, q) in overrides {
                if q > 0.0 {
                    bids.insert(price(p), qty(q));
                } else {
                    bids.remove(&price(p));
                }
            }
            self.tracker.on_book(&bids, &asks, UnixMs::new(time));
        }

        fn trade(&mut self, trade: Trade) {
            self.tracker.on_trades(&[trade], step());
        }

        fn flow(&self, at: f64) -> Option<LevelFlow> {
            self.tracker.flow_at(Side::Bid, price(at))
        }
    }

    #[test]
    fn decreases_split_into_traded_and_pulled_in_either_arrival_order() {
        for trade_first in [true, false] {
            let mut feed = Feed::new();
            feed.push(1_000, &[(100.0, 10.0)]);
            if trade_first {
                feed.trade(sell(1_090, 100.0, 3.0));
            }
            feed.push(1_100, &[(100.0, 4.0)]);
            if !trade_first {
                feed.trade(sell(1_090, 100.0, 3.0));
            }
            let flow = feed.flow(100.0).expect("flow");
            assert_eq!(flow.removed, qty(6.0));
            assert_eq!(flow.traded, qty(3.0));
            assert_eq!(flow.pulled(), qty(3.0));
            assert_eq!(flow.added, Qty::ZERO);
        }
    }

    #[test]
    fn far_apart_or_wrong_side_trades_do_not_explain_a_decrease() {
        let mut feed = Feed::new();
        feed.push(1_000, &[(100.0, 10.0)]);
        feed.trade(sell(100, 100.0, 3.0));
        feed.trade(Trade::native(
            UnixMs::new(1_100),
            false,
            price(100.0),
            qty(3.0),
        ));
        feed.push(1_100, &[(100.0, 4.0)]);
        assert_eq!(feed.flow(100.0).expect("flow").traded, Qty::ZERO);
    }

    #[test]
    fn window_expires_and_reset_clears_without_counting_the_snapshot() {
        let mut feed = Feed::new();
        feed.tracker.set_window(PullWindow::Secs5);
        feed.push(1_000, &[]);
        feed.push(1_100, &[(100.0, 5.0)]);
        assert_eq!(feed.flow(100.0).expect("flow").added, qty(4.0));
        feed.push(6_200, &[(100.0, 5.0)]);
        assert!(feed.flow(100.0).is_none());

        feed.push(6_300, &[(100.0, 9.0)]);
        feed.tracker.reset();
        assert!(feed.flow(100.0).is_none());
        // Trades while unsynced and the next book only set the baseline.
        feed.trade(sell(6_400, 100.0, 1.0));
        feed.push(6_500, &[(100.0, 50.0)]);
        assert!(feed.flow(100.0).is_none());
    }

    #[test]
    fn levels_entering_or_leaving_the_received_range_are_not_flow() {
        let mut feed = Feed::new();
        feed.push(1_000, &[]);
        // The book now stops at 96; 94 and 95 are unknown rather than removed.
        feed.push(1_100, &[(94.0, 0.0), (95.0, 0.0)]);
        assert!(feed.flow(94.0).is_none() && feed.flow(95.0).is_none());
        // Deeper levels appearing were never seen empty.
        feed.push(1_200, &[(90.0, 7.0)]);
        assert!(feed.flow(90.0).is_none());
    }

    #[test]
    fn a_thin_side_has_no_median_so_no_wall() {
        let mut tracker = LiquidityTracker::default();
        let bids = book(&[(100.0, 50.0), (99.0, 1.0), (98.0, 1.0), (97.0, 1.0)]);
        let asks = book(&[
            (101.0, 1.0),
            (102.0, 1.0),
            (103.0, 1.0),
            (104.0, 1.0),
            (105.0, 1.0),
        ]);
        for time in (0..=8_000).step_by(1_000) {
            tracker.on_book(&bids, &asks, UnixMs::new(time));
        }
        assert_eq!(tracker.walls().count(), 0);
    }

    fn wall_feed() -> Feed {
        let mut feed = Feed::new();
        for time in (0..=6_000).step_by(1_000) {
            feed.push(time, &[(98.0, 20.0)]);
        }
        feed
    }

    #[test]
    fn a_wall_needs_size_and_time() {
        let mut feed = Feed::new();
        feed.push(0, &[(98.0, 20.0)]);
        feed.push(4_000, &[(98.0, 20.0)]);
        assert_eq!(feed.tracker.walls().count(), 0);
        // Gone before five seconds: never reported.
        feed.push(4_500, &[(98.0, 1.0)]);
        assert_eq!(feed.tracker.walls().count(), 0);

        let mut small = Feed::new();
        for time in (0..=8_000).step_by(1_000) {
            small.push(time, &[(98.0, 4.0)]);
        }
        assert_eq!(small.tracker.walls().count(), 0);

        let feed = wall_feed();
        let wall = feed.tracker.walls().next().expect("wall");
        assert_eq!(wall.state(), WallState::Active);
        assert_eq!(wall.peak, qty(20.0));
        assert_eq!(wall.average(), qty(20.0));
        assert_eq!(wall.duration_ms(), 5_000);
    }

    #[test]
    fn wall_ends_as_consumed_withdrawn_or_out_of_view() {
        let mut consumed = wall_feed();
        consumed.push(6_100, &[(98.0, 0.0)]);
        // The explaining trade may arrive after the book.
        consumed.trade(sell(6_100, 98.0, 18.0));
        let wall = consumed.tracker.walls().next().expect("wall");
        assert_eq!(wall.state(), WallState::Consumed);
        assert_eq!(wall.traded, qty(18.0));
        assert_eq!(wall.pulled(), qty(2.0));

        let mut withdrawn = wall_feed();
        withdrawn.push(6_100, &[(98.0, 1.0)]);
        let wall = withdrawn.tracker.walls().next().expect("wall");
        assert_eq!(wall.state(), WallState::Withdrawn);
        assert_eq!(wall.pulled(), qty(19.0));

        let mut hidden = wall_feed();
        hidden.push(
            6_100,
            &[
                (98.0, 0.0),
                (97.0, 0.0),
                (96.0, 0.0),
                (95.0, 0.0),
                (94.0, 0.0),
            ],
        );
        let wall = hidden.tracker.walls().next().expect("wall");
        assert_eq!(wall.state(), WallState::OutOfView);
        assert_eq!(wall.pulled(), Qty::ZERO);
    }

    #[test]
    fn a_wall_outgrown_by_its_neighbours_was_not_consumed() {
        let mut feed = wall_feed();
        let grown: Vec<(f64, f64)> = (94..=100)
            .map(|p| (f64::from(p), if p == 98 { 20.0 } else { 10.0 }))
            .collect();
        let asks = book(&[(101.0, 1.0)]);
        let bids = book(&grown);
        feed.tracker.on_book(&bids, &asks, UnixMs::new(6_100));
        let wall = feed.tracker.walls().next().expect("wall");
        assert_eq!(wall.state(), WallState::Outgrown);
    }

    #[test]
    fn the_wall_cap_keeps_the_walls_nearest_the_market() {
        let mut tracker = LiquidityTracker::default();
        // 100 walls among 201 one-lot levels on the bid side.
        let bids: BTreeMap<_, _> = (0..301u32)
            .map(|i| {
                let size = if i % 3 == 0 { 50.0 } else { 1.0 };
                let size = if i > 150 { 1.0 } else { size };
                (price(f64::from(1_000 - i)), qty(size))
            })
            .collect();
        let asks = book(&[(1_001.0, 1.0)]);
        for time in (0..=6_000).step_by(1_000) {
            tracker.on_book(&bids, &asks, UnixMs::new(time));
        }
        // Without trimming the far end a nearer newcomer could not get in.
        assert_eq!(tracker.walls().count(), 51);
        let mut bids = bids;
        for i in 0..100u32 {
            bids.insert(price(f64::from(1_000 - i)), qty(50.0));
        }
        for time in (7_000..=13_000).step_by(1_000) {
            tracker.on_book(&bids, &asks, UnixMs::new(time));
        }
        let standing: Vec<_> = tracker
            .walls()
            .filter(|wall| wall.state() == WallState::Active)
            .map(|wall| wall.price)
            .collect();
        assert_eq!(standing.len(), MAX_WALLS_PER_SIDE);
        assert!(standing.contains(&price(1_000.0)));
        assert_eq!(standing.iter().min(), Some(&price(937.0)));
    }

    #[test]
    fn the_deepest_level_may_be_partial_so_it_is_not_flow() {
        let mut feed = Feed::new();
        feed.push(1_000, &[(94.0, 5.0)]);
        feed.push(1_100, &[(94.0, 2.0)]);
        assert!(feed.flow(94.0).is_none());
    }

    #[test]
    fn a_sideless_print_ahead_of_its_book_still_explains_the_decrease() {
        let mut feed = Feed::new();
        feed.push(1_000, &[(100.0, 10.0)]);
        let mut trade = sell(1_090, 100.0, 6.0);
        trade.side = AggressorSide::Unknown;
        feed.trade(trade);
        feed.push(1_100, &[(100.0, 4.0)]);
        assert_eq!(feed.flow(100.0).expect("flow").pulled(), Qty::ZERO);
    }

    #[test]
    fn wall_counts_replenishment() {
        let mut feed = wall_feed();
        feed.push(6_100, &[(98.0, 15.0)]);
        feed.push(6_200, &[(98.0, 20.0)]);
        feed.push(6_300, &[(98.0, 21.0)]);
        assert_eq!(feed.tracker.walls().next().expect("wall").replenished, 1);
    }

    /// Trades 4 lots into a 5 lot bid and refills it, `rounds` times.
    fn refill(rounds: u64, traded: f64, refill_after: u64) -> Feed {
        let mut feed = Feed::new();
        feed.push(0, &[(100.0, 5.0)]);
        for round in 0..rounds {
            let time = 1_000 + round * 2_000;
            feed.push(time - 100, &[(100.0, 5.0)]);
            feed.trade(sell(time, 100.0, traded));
            feed.push(time, &[(100.0, 1.0)]);
            feed.push(time + refill_after, &[(100.0, 5.0)]);
        }
        feed
    }

    #[test]
    fn repeated_refills_make_a_scored_iceberg_candidate() {
        let feed = refill(4, 4.0, 100);
        let candidate = feed
            .tracker
            .iceberg_at(Side::Bid, price(100.0))
            .expect("candidate");
        assert_eq!(candidate.refills, 4);
        assert_eq!(candidate.traded, qty(16.0));
        assert_eq!(candidate.max_displayed, qty(5.0));
        assert_eq!(candidate.score, 36);
        assert_eq!(feed.tracker.icebergs().count(), 1);
    }

    /// A busy level where others replace each small trade hides nothing.
    #[test]
    fn a_level_others_keep_topping_up_is_not_an_iceberg() {
        let mut feed = Feed::new();
        feed.push(0, &[(100.0, 10.0)]);
        for round in 1..=300 {
            let time = round * 1_000;
            feed.trade(sell(time, 100.0, 1.0));
            feed.push(time + 100, &[(100.0, 9.0)]);
            feed.push(time + 600, &[(100.0, 10.0)]);
        }
        assert_eq!(feed.tracker.icebergs().count(), 0);

        // The same level, now emptied in steps and restored each time.
        for round in 0..3 {
            let time = 400_000 + round * 2_000;
            feed.push(time, &[(100.0, 10.0)]);
            for (step, left) in [(1, 7.0), (2, 4.0), (3, 1.0)] {
                feed.trade(sell(time + step * 100, 100.0, 3.0));
                feed.push(time + step * 100, &[(100.0, left)]);
            }
            feed.push(time + 400, &[(100.0, 10.0)]);
        }
        let candidate = feed.tracker.icebergs().next().expect("candidate");
        assert_eq!(candidate.refills, 3);
        assert_eq!(candidate.traded, qty(27.0));
    }

    #[test]
    fn fills_of_orders_the_book_leaves_out_do_not_explain_its_changes() {
        let mut feed = Feed::new();
        feed.push(1_000, &[(100.0, 10.0)]);
        feed.trade(sell(1_090, 100.0, 5.0).with_book_qty(qty(2.0)));
        feed.push(1_100, &[(100.0, 4.0)]);
        let flow = feed.flow(100.0).expect("flow");
        assert_eq!(flow.traded, qty(2.0));
        assert_eq!(flow.pulled(), qty(4.0));
    }

    #[test]
    fn no_candidate_without_ratio_refills_or_a_held_price() {
        // Two refills only.
        assert_eq!(refill(2, 4.0, 100).tracker.icebergs().count(), 0);
        // Refilled too slowly.
        assert_eq!(refill(4, 4.0, 1_500).tracker.icebergs().count(), 0);
        // Traded less than twice the displayed size.
        assert_eq!(refill(3, 3.0, 100).tracker.icebergs().count(), 0);
        // A print below the bid: price traded through.
        let mut through = refill(4, 4.0, 100);
        through.trade(sell(9_000, 99.0, 1.0));
        assert_eq!(through.tracker.icebergs().count(), 0);
        // A gap forgets the episode.
        let mut gap = refill(4, 4.0, 100);
        gap.tracker.reset();
        assert_eq!(gap.tracker.icebergs().count(), 0);
    }

    #[test]
    fn summary_reports_bands_balance_concentration_and_unreached_as_none() {
        // Mid 10000.5: 5 bps is 5.0, 25 bps is 25.0.
        let bids = book(&[
            (10_000.0, 4.0),
            (9_999.0, 3.0),
            (9_998.0, 2.0),
            (9_997.0, 1.0),
            (9_990.0, 7.0),
            (9_970.0, 100.0),
        ]);
        let asks = book(&[(10_001.0, 2.0), (10_003.0, 2.0), (10_010.0, 5.0)]);
        let summary = liquidity_summary(&bids, &asks, 5, 25).expect("summary");
        assert_eq!(summary.bid.near, Some(qty(10.0)));
        assert_eq!(summary.bid.far, Some(qty(7.0)));
        assert_eq!(summary.bid.concentration, Some(0.9));
        // The asks reach past 5 bps but stop short of 25.
        assert_eq!(summary.ask.near, Some(qty(4.0)));
        assert_eq!(summary.ask.far, None);
        assert_eq!(
            balance(summary.bid.near, summary.ask.near),
            Some(6.0 / 14.0)
        );
        assert_eq!(balance(summary.bid.far, summary.ask.far), None);

        let shallow = book(&[(10_001.0, 2.0)]);
        let summary = liquidity_summary(&bids, &shallow, 5, 25).expect("summary");
        assert_eq!(summary.ask.near, None);
    }

    #[test]
    fn summary_needs_an_uncrossed_two_sided_book() {
        let bids = book(&[(101.0, 1.0)]);
        assert!(liquidity_summary(&bids, &book(&[(100.0, 1.0)]), 5, 25).is_none());
        assert!(liquidity_summary(&bids, &BTreeMap::new(), 5, 25).is_none());
    }
}
