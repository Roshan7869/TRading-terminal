//! The DEMO market: a BTCUSDT-like price path that is a pure function of
//! time and ticker. Any window can be asked for at any time, and klines,
//! trades and the book are all read from these same functions, so they
//! agree with each other. Nothing here keeps state or reads the clock.

use std::collections::BTreeMap;

use exchange::{
    Kline, TickerInfo, Trade, UnixMs, Volume,
    depth::Depth,
    unit::{Price, Qty},
};

use super::{demo_qty, tick_step};

/// Trades are drawn per slot of this many milliseconds.
const SLOT_MS: u64 = 250;
const MINUTE_MS: u64 = 60_000;
const BLOCK_MS: u64 = 5 * MINUTE_MS;
const BASE_PRICE: f64 = 64_000.0;

/// Value-noise octaves of the price: (period ms, amplitude $, seed).
const OCTAVES: [(u64, f64, u64); 8] = [
    (24 * 60 * MINUTE_MS, 1500.0, 0x11),
    (4 * 60 * MINUTE_MS, 700.0, 0x12),
    (60 * MINUTE_MS, 300.0, 0x13),
    (20 * MINUTE_MS, 130.0, 0x14),
    (5 * MINUTE_MS, 55.0, 0x15),
    (MINUTE_MS, 24.0, 0x16),
    (15_000, 9.0, 0x17),
    (3_000, 2.5, 0x18),
];

/// Iceberg hold: a six-minute cycle. The price ramps to a fixed level from
/// second 110 to 120, holds it to second 180, and ramps back by 190.
const CYCLE_MS: u64 = 6 * MINUTE_MS;
const RAMP_UP_START_MS: u64 = 110_000;
const HOLD_START_MS: u64 = 120_000;
const HOLD_END_MS: u64 = 180_000;
const RAMP_DOWN_END_MS: u64 = 190_000;
/// The hold level is the raw price at this second of the cycle.
const HOLD_LEVEL_AT_MS: u64 = 150_000;

/// Book grid: a level every `GRID_STEP` dollars, out to `GRID_REACH` a side.
const GRID_STEP: f64 = 2.5;
const GRID_REACH: f64 = 320.0;

/// Walls: three families a side, each on its own nine-minute period, offset
/// by three minutes, standing for the first seven minutes of a period.
const WALL_FAMILIES: u64 = 3;
const WALL_PERIOD_MS: u64 = 9 * MINUTE_MS;
const WALL_PHASE_MS: u64 = 3 * MINUTE_MS;
const WALL_LIFE_MS: u64 = 7 * MINUTE_MS;
const WALL_SAMPLE_MS: u64 = 5_000;

/// Expected base volume per slot: 1.5 trades of about 0.2 BTC, plus one
/// big trade of about 28.5 BTC in 160 slots.
const EXPECTED_BASE_PER_SLOT: f64 = 0.478;
/// Trades in a slot whose history is at most this far before the anchor.
const HISTORY_TRADE_SPAN_MS: u64 = 60 * MINUTE_MS;

const SEED_WIGGLE: u64 = 0x21;
const SEED_COUNT: u64 = 0x31;
const SEED_OFFSET: u64 = 0x32;
const SEED_SIDE: u64 = 0x33;
const SEED_SIZE: u64 = 0x34;
const SEED_BIG: u64 = 0x35;
const SEED_BIG_OFFSET: u64 = 0x36;
const SEED_BIG_SIZE: u64 = 0x37;
const SEED_ICEBERG_SIZE: u64 = 0x38;
const SEED_BLOCK: u64 = 0x41;
const SEED_GRID: u64 = 0x42;
const SEED_GRID_JITTER: u64 = 0x43;
const SEED_INSIDE: u64 = 0x44;
const SEED_WALL: u64 = 0x45;
const SEED_WALL_SIZE: u64 = 0x46;
const SEED_OPEN_INTEREST: u64 = 0x51;
const SEED_OPEN_INTEREST_FAST: u64 = 0x52;

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A fixed 64-bit value for each `(seed, i)` pair.
pub fn hash(seed: u64, i: u64) -> u64 {
    splitmix64(splitmix64(seed).wrapping_add(i))
}

/// [`hash`] as a fraction in [0, 1).
pub fn unit(seed: u64, i: u64) -> f64 {
    (hash(seed, i) >> 11) as f64 / (1u64 << 53) as f64
}

fn smoothstep(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

fn round_to(value: f64, step: f64) -> f64 {
    (value / step).round() * step
}

/// Value noise in [-1, 1]: a random value at each multiple of `period`,
/// interpolated smoothly between neighbours.
fn value_noise(ms: u64, period: u64, seed: u64) -> f64 {
    let index = ms / period;
    let frac = (ms % period) as f64 / period as f64;
    let a = unit(seed, index) * 2.0 - 1.0;
    let b = unit(seed, index + 1) * 2.0 - 1.0;
    a + (b - a) * smoothstep(frac)
}

/// The price before the iceberg hold and before tick rounding.
pub fn raw_price(ms: u64) -> f64 {
    BASE_PRICE
        + OCTAVES
            .iter()
            .map(|&(period, amplitude, seed)| amplitude * value_noise(ms, period, seed))
            .sum::<f64>()
}

/// The level the iceberg holds: the raw price at second 150 of the cycle,
/// rounded to the book grid.
fn hold_level(ms: u64) -> f64 {
    let cycle_start = ms - ms % CYCLE_MS;
    round_to(raw_price(cycle_start + HOLD_LEVEL_AT_MS), GRID_STEP)
}

/// Weight of the hold level in the price, 0 to 1, from the cycle position.
fn hold_weight(ms: u64) -> f64 {
    let t = ms % CYCLE_MS;
    if t < RAMP_UP_START_MS {
        0.0
    } else if t < HOLD_START_MS {
        smoothstep((t - RAMP_UP_START_MS) as f64 / (HOLD_START_MS - RAMP_UP_START_MS) as f64)
    } else if t < HOLD_END_MS {
        1.0
    } else if t < RAMP_DOWN_END_MS {
        1.0 - smoothstep((t - HOLD_END_MS) as f64 / (RAMP_DOWN_END_MS - HOLD_END_MS) as f64)
    } else {
        0.0
    }
}

/// The hold level while the iceberg holds the price (weight 1), else `None`.
pub fn iceberg_at(ms: u64) -> Option<f64> {
    let t = ms % CYCLE_MS;
    (HOLD_START_MS..HOLD_END_MS)
        .contains(&t)
        .then(|| hold_level(ms))
}

/// Small wiggle above the hold level while it holds, between $0.1 and $2.0.
fn hold_wiggle(ms: u64) -> f64 {
    0.1 + 1.9 * (value_noise(ms, 2_000, SEED_WIGGLE) + 1.0) / 2.0
}

fn price_at(ms: u64, tick: f64) -> f64 {
    let weight = hold_weight(ms);
    let raw = raw_price(ms);
    let value = if iceberg_at(ms).is_some() {
        hold_level(ms) + hold_wiggle(ms)
    } else if weight > 0.0 {
        let level = hold_level(ms);
        raw + (level - raw) * weight
    } else {
        raw
    };
    round_to(value, tick)
}

/// The DEMO price at `ms`, rounded to the ticker's minimum tick.
#[cfg(test)]
pub fn price(ms: u64, ticker: TickerInfo) -> f64 {
    price_at(ms, tick_step(ticker))
}

/// Calls `visit(slot, price at slot start, price at slot end)` for slots
/// `first..=last`, one price evaluation per slot.
fn walk_slots(first: u64, last: u64, tick: f64, mut visit: impl FnMut(u64, f64, f64)) {
    let mut p0 = price_at(first * SLOT_MS, tick);
    for slot in first..=last {
        let p1 = price_at((slot + 1) * SLOT_MS, tick);
        visit(slot, p0, p1);
        p0 = p1;
    }
}

/// The trades of one slot, given its start and end prices, in time order.
fn for_each_trade_in_slot(slot: u64, tick: f64, p0: f64, p1: f64, f: &mut impl FnMut(Trade)) {
    let start = slot * SLOT_MS;
    // At most six trades: up to three ordinary, one big, two at the hold.
    let mut buf = [(0u64, false, 0.0f64, 0.0f64); 6];
    let mut n = 0;
    let key = |j: u64| slot * 8 + j;

    // Never empty, so the first live step always gives the ladder and tape a trade.
    let count = 1 + hash(SEED_COUNT, slot) % 3;
    let width = SLOT_MS / count;
    let buy_probability = 0.5 + ((p1 - p0) / 12.0).clamp(-0.35, 0.35);
    for j in 0..count {
        let offset = j * width + (unit(SEED_OFFSET, key(j)) * width as f64 * 0.9) as u64;
        let is_buy = unit(SEED_SIDE, key(j)) < buy_probability;
        let size = 0.02 + 0.9 * unit(SEED_SIZE, key(j)).powi(4);
        let price = if is_buy { p0 + tick } else { p0 };
        buf[n] = (offset, !is_buy, price, size);
        n += 1;
    }

    if hash(SEED_BIG, slot).is_multiple_of(160) {
        let is_sell = p1 < p0;
        let size = 12.0 + 33.0 * unit(SEED_BIG_SIZE, slot);
        let offset = 100 + (unit(SEED_BIG_OFFSET, slot) * 100.0) as u64;
        let price = if is_sell { p0 } else { p0 + tick };
        buf[n] = (offset, is_sell, price, size);
        n += 1;
    }

    if let Some(level) = iceberg_at(start) {
        for (k, offset) in [60u64, 180].into_iter().enumerate() {
            let size = 0.10 + 0.12 * unit(SEED_ICEBERG_SIZE, slot * 2 + k as u64);
            buf[n] = (offset, true, level, size);
            n += 1;
        }
    }

    buf[..n].sort_by_key(|entry| entry.0);
    for &(offset, is_sell, price, size) in &buf[..n] {
        f(Trade::native(
            UnixMs::from_millis(start + offset),
            is_sell,
            Price::from_f64(price),
            demo_qty(size, price),
        ));
    }
}

/// Calls `f` with each trade of `slot` (`ms / 250`), in time order.
pub fn for_each_slot_trade(slot: u64, ticker: TickerInfo, mut f: impl FnMut(Trade)) {
    let tick = tick_step(ticker);
    let p0 = price_at(slot * SLOT_MS, tick);
    let p1 = price_at((slot + 1) * SLOT_MS, tick);
    for_each_trade_in_slot(slot, tick, p0, p1, &mut f);
}

/// The trades of `slot` (`ms / 250`), in time order.
pub fn slot_trades(slot: u64, ticker: TickerInfo) -> Vec<Trade> {
    let mut trades = Vec::new();
    for_each_slot_trade(slot, ticker, |trade| trades.push(trade));
    trades
}

/// Trades with `from <= time < to`, from the slots that cover the range.
fn trades_in_range(from: u64, to: u64, ticker: TickerInfo) -> Vec<Trade> {
    let mut out = Vec::new();
    if to <= from {
        return out;
    }
    let tick = tick_step(ticker);
    walk_slots(from / SLOT_MS, (to - 1) / SLOT_MS, tick, |slot, p0, p1| {
        for_each_trade_in_slot(slot, tick, p0, p1, &mut |trade: Trade| {
            if (from..to).contains(&trade.time.as_u64()) {
                out.push(trade);
            }
        });
    });
    out
}

/// Historical trades for `[from, min(to, anchor))`, limited to the last
/// hour before the anchor. Live trades start at the anchor.
pub fn history_trades(from: u64, to: u64, anchor: u64, ticker: TickerInfo) -> Vec<Trade> {
    let end = to.min(anchor);
    let start = from.max(anchor.saturating_sub(HISTORY_TRADE_SPAN_MS));
    trades_in_range(start, end, ticker)
}

/// The kline of `[start, min(start + dt, until))`. Bars of five minutes or
/// less are exact: every slot is folded in. Longer bars are sampled.
pub fn kline(start: u64, dt: u64, until: u64, ticker: TickerInfo) -> Kline {
    if dt <= 5 * MINUTE_MS {
        kline_exact(start, dt, until, ticker)
    } else {
        kline_sampled(start, dt, until, ticker, 120)
    }
}

fn kline_exact(start: u64, dt: u64, until: u64, ticker: TickerInfo) -> Kline {
    let tick = tick_step(ticker);
    let end = (start + dt).min(until).max(start);
    let open = Price::from_f64(price_at(start, tick));
    let close = Price::from_f64(price_at(end, tick));
    let (mut high, mut low) = (open.max(close), open.min(close));
    let (mut buy, mut sell) = (Qty::ZERO, Qty::ZERO);

    if end > start {
        walk_slots(
            start / SLOT_MS,
            (end - 1) / SLOT_MS,
            tick,
            |slot, p0, p1| {
                let sample = Price::from_f64(p0);
                high = high.max(sample);
                low = low.min(sample);
                for_each_trade_in_slot(slot, tick, p0, p1, &mut |trade: Trade| {
                    if trade.time.as_u64() >= end {
                        return;
                    }
                    high = high.max(trade.price);
                    low = low.min(trade.price);
                    if trade.is_sell {
                        sell += trade.qty;
                    } else {
                        buy += trade.qty;
                    }
                });
            },
        );
    }

    Kline {
        time: UnixMs::from_millis(start),
        open,
        high,
        low,
        close,
        volume: Volume::BuySell(buy, sell),
    }
}

/// The kline of `[start, min(start + dt, until))` from `samples + 1` price
/// samples across the bar, and a volume estimate from the expected rate.
/// Used for long bars, and for profile requests with a few samples a bar.
pub fn kline_sampled(start: u64, dt: u64, until: u64, ticker: TickerInfo, samples: u64) -> Kline {
    let tick = tick_step(ticker);
    let end = (start + dt).min(until).max(start);
    let span = end - start;
    let samples = samples.max(1);
    let open = Price::from_f64(price_at(start, tick));
    let close = Price::from_f64(price_at(end, tick));
    let (mut high, mut low) = (open.max(close), open.min(close));
    for i in 1..samples {
        let sample = Price::from_f64(price_at(start + span * i / samples, tick));
        high = high.max(sample);
        low = low.min(sample);
    }

    // Expected volume over the bar: the rate per millisecond, scaled by a
    // factor per five-minute block that varies between 0.6 and 1.6.
    let mut base = 0.0;
    if span > 0 {
        for block in start / BLOCK_MS..=(end - 1) / BLOCK_MS {
            let seg_start = start.max(block * BLOCK_MS);
            let seg_end = end.min((block + 1) * BLOCK_MS);
            let factor = 0.6 + unit(SEED_BLOCK, block);
            base += (seg_end - seg_start) as f64 * factor;
        }
    }
    let base = base * EXPECTED_BASE_PER_SLOT / SLOT_MS as f64;

    let close_f = close.to_f64();
    let range = (high.to_f64() - low.to_f64()).max(tick);
    let direction = ((close.to_f64() - open.to_f64()) / range).clamp(-1.0, 1.0);
    let buy_share = 0.5 + 0.08 * direction;
    Kline {
        time: UnixMs::from_millis(start),
        open,
        high,
        low,
        close,
        volume: Volume::BuySell(
            demo_qty(base * buy_share, close_f),
            demo_qty(base * (1.0 - buy_share), close_f),
        ),
    }
}

/// Open interest: a slow drift with a faster wobble on top.
pub fn open_interest(ms: u64) -> f64 {
    12_500.0
        + 600.0 * value_noise(ms, 4 * 60 * MINUTE_MS, SEED_OPEN_INTEREST)
        + 150.0 * value_noise(ms, 30 * MINUTE_MS, SEED_OPEN_INTEREST_FAST)
}

/// Base size of a grid level. It is fixed to the price, with a slow
/// jitter every two seconds; multiples of $25 are twice as big and of $100
/// three times.
fn grid_size(index: i64, ms: u64) -> f64 {
    let key = index as u64;
    let base =
        1.5 + 3.0 * unit(SEED_GRID, key) + 0.6 * unit(hash(SEED_GRID_JITTER, key), ms / 2_000);
    let multiple = if index.rem_euclid(40) == 0 {
        3.0
    } else if index.rem_euclid(10) == 0 {
        2.0
    } else {
        1.0
    };
    base * multiple
}

/// Size of the wall of `family` on one side at `ms`, with its price, if it
/// stands. A wall starts at the raw price of its window start, `$35` to
/// `$125` off it, and stands until the price crosses it.
fn wall_at(ms: u64, is_bid: bool, family: u64, tick: f64, mid: f64) -> Option<(f64, f64)> {
    let period = WALL_PERIOD_MS as i64;
    let phase = (family * WALL_PHASE_MS) as i64;
    let window = (ms as i64 - phase).div_euclid(period);
    let start_ms = phase + window * period;
    if start_ms < 0 {
        return None;
    }
    let start = start_ms as u64;
    if ms - start >= WALL_LIFE_MS {
        return None;
    }

    let side = family * 2 + u64::from(is_bid);
    let index = window as u64;
    let offset = 35.0 + 90.0 * unit(hash(SEED_WALL, side), index);
    let at_start = raw_price(start);
    let wall_price = round_to(
        if is_bid {
            at_start - offset
        } else {
            at_start + offset
        },
        GRID_STEP,
    );
    let size = 60.0 + 50.0 * unit(hash(SEED_WALL_SIZE, side), index);

    let crossed = |p: f64| {
        if is_bid {
            p <= wall_price
        } else {
            p >= wall_price
        }
    };
    let mut t = start;
    while t < ms {
        if crossed(price_at(t, tick)) {
            return None;
        }
        t += WALL_SAMPLE_MS;
    }
    if crossed(mid) {
        return None;
    }
    Some((wall_price, size))
}

/// The DEMO book at `ms`: a grid of levels a side out to $320 from the
/// price, two inside levels at the price and one tick above it, walls, and
/// the iceberg level while it holds. Bids stay below asks.
pub fn book(ms: u64, ticker: TickerInfo) -> Depth {
    let tick = tick_step(ticker);
    let mid = price_at(ms, tick);
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();

    let first_bid = ((mid - GRID_REACH) / GRID_STEP).ceil() as i64;
    let last_bid = (mid / GRID_STEP).floor() as i64;
    for index in first_bid..=last_bid {
        let price = index as f64 * GRID_STEP;
        bids.insert(
            Price::from_f64(price),
            demo_qty(grid_size(index, ms), price),
        );
    }
    let first_ask = ((mid + tick) / GRID_STEP).ceil() as i64;
    let last_ask = ((mid + GRID_REACH) / GRID_STEP).floor() as i64;
    for index in first_ask..=last_ask {
        let price = index as f64 * GRID_STEP;
        asks.insert(
            Price::from_f64(price),
            demo_qty(grid_size(index, ms), price),
        );
    }

    let inside_bid = 1.0 + 2.0 * unit(SEED_INSIDE, ms / 1_000);
    let inside_ask = 1.0 + 2.0 * unit(SEED_INSIDE.wrapping_add(1), ms / 1_000);
    bids.insert(Price::from_f64(mid), demo_qty(inside_bid, mid));
    asks.insert(
        Price::from_f64(mid + tick),
        demo_qty(inside_ask, mid + tick),
    );

    let hold = iceberg_at(ms);
    for family in 0..WALL_FAMILIES {
        for is_bid in [true, false] {
            let Some((price, size)) = wall_at(ms, is_bid, family, tick, mid) else {
                continue;
            };
            if is_bid && hold.is_some_and(|level| price >= level) {
                continue;
            }
            let qty = demo_qty(size, price);
            if is_bid {
                bids.insert(Price::from_f64(price), qty);
            } else {
                asks.insert(Price::from_f64(price), qty);
            }
        }
    }

    if let Some(level) = hold {
        // Refills: the level shows 2.0 and 0.8 alternately, every 250 ms.
        let shown = if (ms / SLOT_MS).is_multiple_of(2) {
            2.0
        } else {
            0.8
        };
        bids.insert(Price::from_f64(level), demo_qty(shown, level));
    }

    Depth { bids, asks }
}

/// Trades for a footprint pane's startup seed: the last `bars` bars before
/// the anchor bar, and the forming bar, capped at one hour before the anchor.
pub fn startup_trades(anchor: u64, bar_ms: u64, bars: u64, ticker: TickerInfo) -> Vec<Trade> {
    let bar_ms = bar_ms.max(1);
    let anchor_bar = anchor - anchor % bar_ms;
    // Whole bars back from the anchor bar, within the hour.
    let span = bars.saturating_mul(bar_ms).min(HISTORY_TRADE_SPAN_MS);
    trades_in_range(anchor_bar.saturating_sub(span), anchor, ticker)
}
