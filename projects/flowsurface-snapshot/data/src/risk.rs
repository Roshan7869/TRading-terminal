//! Risk limits, risk locks and position sizing for the paper engine.
//!
//! Everything here is pure: time is always supplied by the caller (it may be
//! replay time, never the wall clock) and money is integer cents.

use exchange::{
    UnixMs,
    unit::{Price, Qty},
};
use serde::{Deserialize, Serialize};

use crate::paper::PaperOrderSide;
use crate::session::new_york_offset_hours;

const MS_PER_DAY: u64 = 86_400_000;
const MINUTES_PER_DAY: u16 = 1_440;
const BPS: i128 = 10_000;
const CONTRACT_SCALE: f64 = 100_000_000.0;
const CENT_DIVISOR_NO_CS: i128 = 100_000_000_000_000_000;
const CENT_DIVISOR_WITH_CS: i128 = 10_000_000_000_000_000_000_000_000;

/// Non-negative cents as plain dollars, for lock details.
pub(crate) fn dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Name of a lock that cannot be cleared before it expires.
fn expiring_lock_name(reason: RiskLockReason) -> Option<&'static str> {
    match reason {
        RiskLockReason::DailyLoss => Some("a daily loss lock"),
        RiskLockReason::DailyProfit => Some("a daily profit lock"),
        RiskLockReason::TrailingLoss => Some("a trailing loss lock"),
        RiskLockReason::PositionLimit => Some("a position limit pause"),
        RiskLockReason::Drawdown | RiskLockReason::Manual => None,
    }
}

/// Optional account risk limits. `None` or `false` turns a limit off; the
/// default has every limit off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_daily_loss_cents: Option<i64>,
    /// Drawdown from peak equity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_drawdown_bps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_open_positions: Option<u32>,
    /// Sum of open position cost plus the new order's notional.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_gross_exposure_cents: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_symbol_exposure_cents: Option<i64>,
    /// Share of equity that a bracket order may lose at its stop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_risk_per_trade_bps: Option<u32>,
    /// Oldest quote an exposure-increasing order may be submitted against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_quote_age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate_window_ms: Option<u64>,
    /// Reject taker orders when displayed quantity is unknown or too small.
    #[serde(skip_serializing_if = "is_false")]
    pub require_displayed_liquidity: bool,
    /// Gain from the start of the UTC day; reaching it locks until midnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_daily_profit_cents: Option<i64>,
    /// Loss from the highest equity seen today; reaching it locks until midnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_trailing_loss_cents: Option<i64>,
    /// Open loss of one position at its mark that closes that position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_position_loss_cents: Option<i64>,
    /// Open profit of one position at its mark that closes that position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_position_profit_cents: Option<i64>,
    /// Pause for new exposure after a position limit closes a position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_pause_ms: Option<u64>,
    /// New York hours in which exposure may increase. Closing is always allowed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trading_hours: Option<TradingHours>,
    /// A daily loss, daily profit or trailing loss lock also closes open positions.
    #[serde(skip_serializing_if = "is_false")]
    pub flatten_on_lock: bool,
}

/// A daily window in New York minutes past midnight. `start_min` is inclusive
/// and `end_min` exclusive; a start after the end wraps past midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradingHours {
    pub start_min: u16,
    pub end_min: u16,
}

impl TradingHours {
    /// Both ends must be inside one day, and they must differ.
    pub fn validate(self) -> Result<(), String> {
        if self.start_min == self.end_min
            || self.start_min >= MINUTES_PER_DAY
            || self.end_min >= MINUTES_PER_DAY
        {
            return Err("trading hours must be two different times within one day".to_owned());
        }
        Ok(())
    }

    /// Whether `utc` falls inside the window on the New York clock.
    pub fn contains(self, utc: UnixMs) -> bool {
        let offset_min = new_york_offset_hours(utc) * 60;
        let utc_min = (utc.as_u64() / 60_000) as i64;
        let ny_min = (utc_min + offset_min).rem_euclid(i64::from(MINUTES_PER_DAY)) as u16;
        if self.start_min <= self.end_min {
            self.start_min <= ny_min && ny_min < self.end_min
        } else {
            ny_min >= self.start_min || ny_min < self.end_min
        }
    }
}

/// `HH:MM` for a minute past midnight.
pub fn format_clock_minutes(minutes: u16) -> String {
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

impl RiskLimits {
    pub fn is_unset(&self) -> bool {
        *self == Self::default()
    }

    /// Every limit that is set must be positive; basis points at most 10 000.
    pub fn validate(&self) -> Result<(), String> {
        let positive = [
            (
                "max_daily_loss_cents",
                self.max_daily_loss_cents.map(|v| v > 0),
            ),
            ("max_open_positions", self.max_open_positions.map(|v| v > 0)),
            (
                "max_gross_exposure_cents",
                self.max_gross_exposure_cents.map(|v| v > 0),
            ),
            (
                "max_symbol_exposure_cents",
                self.max_symbol_exposure_cents.map(|v| v > 0),
            ),
            ("max_quote_age_ms", self.max_quote_age_ms.map(|v| v > 0)),
            (
                "duplicate_window_ms",
                self.duplicate_window_ms.map(|v| v > 0),
            ),
            (
                "max_daily_profit_cents",
                self.max_daily_profit_cents.map(|v| v > 0),
            ),
            (
                "max_trailing_loss_cents",
                self.max_trailing_loss_cents.map(|v| v > 0),
            ),
            (
                "max_position_loss_cents",
                self.max_position_loss_cents.map(|v| v > 0),
            ),
            (
                "max_position_profit_cents",
                self.max_position_profit_cents.map(|v| v > 0),
            ),
            ("position_pause_ms", self.position_pause_ms.map(|v| v > 0)),
        ];
        if let Some((name, _)) = positive.iter().find(|(_, ok)| *ok == Some(false)) {
            return Err(format!("{name} must be positive"));
        }
        for (name, bps) in [
            ("max_drawdown_bps", self.max_drawdown_bps),
            ("max_risk_per_trade_bps", self.max_risk_per_trade_bps),
        ] {
            if bps.is_some_and(|b| b == 0 || b > 10_000) {
                return Err(format!("{name} must be in 1..=10_000"));
            }
        }
        if let Some(hours) = self.trading_hours {
            hours.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RiskLockReason {
    DailyLoss,
    Drawdown,
    Manual,
    DailyProfit,
    TrailingLoss,
    PositionLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskLock {
    pub reason: RiskLockReason,
    pub locked_at: UnixMs,
    /// Expiry (exclusive). Daily locks and position pauses expire; drawdown
    /// and manual locks do not.
    pub until: Option<UnixMs>,
    pub detail: String,
}

impl RiskLock {
    pub fn is_active(&self, as_of: UnixMs) -> bool {
        self.until.is_none_or(|until| as_of < until)
    }
}

/// Persisted risk bookkeeping: the UTC day, equity reference points and locks.
/// At most one lock per [`RiskLockReason`] is held, so a manual lock never
/// replaces or shortens a daily-loss lock.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskState {
    pub day_index: Option<u64>,
    pub day_start_equity_cents: i64,
    pub peak_equity_cents: i64,
    pub last_equity_cents: Option<i64>,
    pub locks: Vec<RiskLock>,
    /// Highest equity of the UTC day. Tracked only while a trailing loss limit
    /// is set, so older journals keep their state JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub day_peak_equity_cents: Option<i64>,
    /// Limits cannot be changed before this time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits_frozen_until: Option<UnixMs>,
}

impl RiskState {
    /// Rolls the UTC day, updates the peak, drops expired locks and sets any
    /// lock whose limit `equity_cents` has reached. Never removes an active
    /// lock, whatever `limits` says.
    pub fn observe(&mut self, limits: &RiskLimits, as_of: UnixMs, equity_cents: i64) {
        self.locks.retain(|lock| lock.is_active(as_of));
        if self.limits_frozen_until.is_some_and(|until| as_of >= until) {
            self.limits_frozen_until = None;
        }

        let day = as_of.as_u64() / MS_PER_DAY;
        match self.day_index {
            None => {
                self.day_index = Some(day);
                self.day_start_equity_cents = equity_cents;
                self.peak_equity_cents = equity_cents;
            }
            Some(previous) if day > previous => {
                self.day_index = Some(day);
                self.day_start_equity_cents = self.last_equity_cents.unwrap_or(equity_cents);
                if self.day_peak_equity_cents.is_some() {
                    self.day_peak_equity_cents = Some(self.day_start_equity_cents);
                }
            }
            Some(_) => {}
        }
        self.last_equity_cents = Some(equity_cents);
        self.peak_equity_cents = self.peak_equity_cents.max(equity_cents);
        self.day_peak_equity_cents = limits.max_trailing_loss_cents.map(|_| {
            self.day_peak_equity_cents
                .unwrap_or(equity_cents)
                .max(equity_cents)
        });

        let next_midnight = (day.saturating_add(1)).saturating_mul(MS_PER_DAY);
        if let Some(max_profit) = limits.max_daily_profit_cents {
            let profit = self.daily_pnl_cents(equity_cents);
            if profit >= max_profit {
                self.add_lock(RiskLock {
                    reason: RiskLockReason::DailyProfit,
                    locked_at: as_of,
                    until: Some(UnixMs::from_millis(next_midnight)),
                    detail: format!(
                        "profit {} reached the limit of {}",
                        dollars(profit),
                        dollars(max_profit)
                    ),
                });
            }
        }
        if let Some(max_trail) = limits.max_trailing_loss_cents {
            let peak = self.day_peak_equity_cents.unwrap_or(equity_cents);
            let loss = peak.saturating_sub(equity_cents).max(0);
            if loss >= max_trail {
                self.add_lock(RiskLock {
                    reason: RiskLockReason::TrailingLoss,
                    locked_at: as_of,
                    until: Some(UnixMs::from_millis(next_midnight)),
                    detail: format!(
                        "loss {} from the day's peak reached the limit of {}",
                        dollars(loss),
                        dollars(max_trail)
                    ),
                });
            }
        }
        if let Some(max_loss) = limits.max_daily_loss_cents {
            let loss = self
                .day_start_equity_cents
                .saturating_sub(equity_cents)
                .max(0);
            if loss >= max_loss {
                self.add_lock(RiskLock {
                    reason: RiskLockReason::DailyLoss,
                    locked_at: as_of,
                    until: Some(UnixMs::from_millis(next_midnight)),
                    detail: format!(
                        "loss {} reached the limit of {}",
                        dollars(loss),
                        dollars(max_loss)
                    ),
                });
            }
        }
        if let Some(max_dd) = limits.max_drawdown_bps {
            let drawdown = self.drawdown_bps(equity_cents);
            if drawdown >= max_dd {
                self.add_lock(RiskLock {
                    reason: RiskLockReason::Drawdown,
                    locked_at: as_of,
                    until: None,
                    detail: format!(
                        "drawdown {}.{:02}% reached the limit of {}.{:02}%",
                        drawdown / 100,
                        drawdown % 100,
                        max_dd / 100,
                        max_dd % 100
                    ),
                });
            }
        }
    }

    pub fn daily_pnl_cents(&self, equity_cents: i64) -> i64 {
        equity_cents.saturating_sub(self.day_start_equity_cents)
    }

    /// Decline from peak equity in basis points, rounded down.
    pub fn drawdown_bps(&self, equity_cents: i64) -> u32 {
        let peak = self.peak_equity_cents;
        if equity_cents >= peak {
            return 0;
        }
        if peak <= 0 {
            return 10_000;
        }
        let bps = (i128::from(peak) - i128::from(equity_cents)) * BPS / i128::from(peak);
        u32::try_from(bps).unwrap_or(u32::MAX)
    }

    pub fn active_locks(&self, as_of: UnixMs) -> Vec<RiskLock> {
        self.locks
            .iter()
            .filter(|lock| lock.is_active(as_of))
            .cloned()
            .collect()
    }

    /// The first active lock, if any.
    pub fn active_lock(&self, as_of: UnixMs) -> Option<&RiskLock> {
        self.locks.iter().find(|lock| lock.is_active(as_of))
    }

    /// Sets the manual kill-switch lock.
    pub fn engage_manual(&mut self, as_of: UnixMs) {
        self.add_lock(RiskLock {
            reason: RiskLockReason::Manual,
            locked_at: as_of,
            until: None,
            detail: "manual kill switch".to_owned(),
        });
    }

    /// Clears a manual or drawdown lock. Clearing a drawdown lock rebases the
    /// peak to `equity_cents`. Expiring locks (daily loss, daily profit,
    /// trailing loss and position pause) cannot be cleared before they expire.
    /// Clearing a lock that is not set does nothing.
    pub fn clear(
        &mut self,
        reason: RiskLockReason,
        as_of: UnixMs,
        equity_cents: i64,
    ) -> Result<(), String> {
        let Some(position) = self.locks.iter().position(|lock| lock.reason == reason) else {
            return Ok(());
        };
        if let Some(name) = expiring_lock_name(reason)
            && self.locks[position].is_active(as_of)
        {
            return Err(format!("{name} cannot be cleared before it expires"));
        }
        self.locks.remove(position);
        if reason == RiskLockReason::Drawdown {
            self.peak_equity_cents = equity_cents;
        }
        Ok(())
    }

    /// Freezes the risk limits until the next UTC midnight.
    pub fn freeze_limits(&mut self, as_of: UnixMs) {
        let day = as_of.as_u64() / MS_PER_DAY;
        self.limits_frozen_until = Some(UnixMs::from_millis(
            (day.saturating_add(1)).saturating_mul(MS_PER_DAY),
        ));
    }

    /// When the limits unfreeze, if they are frozen at `as_of`.
    pub fn limits_frozen(&self, as_of: UnixMs) -> Option<UnixMs> {
        self.limits_frozen_until.filter(|until| as_of < *until)
    }

    /// Pauses new exposure for `pause_ms` after a position limit closed a
    /// position. A pause already active is extended to the later end.
    pub fn lock_position_limit(&mut self, as_of: UnixMs, pause_ms: u64, detail: String) {
        let until = UnixMs::from_millis(as_of.as_u64().saturating_add(pause_ms));
        let Some(held) = self
            .locks
            .iter_mut()
            .find(|lock| lock.reason == RiskLockReason::PositionLimit)
        else {
            self.locks.push(RiskLock {
                reason: RiskLockReason::PositionLimit,
                locked_at: as_of,
                until: Some(until),
                detail,
            });
            return;
        };
        if !held.is_active(as_of) {
            held.locked_at = as_of;
        }
        held.until = Some(held.until.map_or(until, |held_until| held_until.max(until)));
        held.detail = detail;
    }

    fn add_lock(&mut self, lock: RiskLock) {
        if !self.locks.iter().any(|held| held.reason == lock.reason) {
            self.locks.push(lock);
        }
    }
}

/// Fee and slippage rates paid on a stop-out, on top of the price move.
/// Slippage moves the entry and exit fill prices; fees apply to both notionals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitCosts {
    pub entry_fee_bps: u32,
    pub exit_fee_bps: u32,
    pub entry_slip_bps: u32,
    pub exit_slip_bps: u32,
}

impl ExitCosts {
    pub const ZERO: Self = Self {
        entry_fee_bps: 0,
        exit_fee_bps: 0,
        entry_slip_bps: 0,
        exit_slip_bps: 0,
    };
}

const E8: i128 = 100_000_000;

fn gcd(mut a: i128, mut b: i128) -> i128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// `(scale, divisor)` with `product * scale / divisor` equal to the exact
/// cents of a price-times-quantity product in units.
fn loss_scale(contract_size: Option<f64>) -> Result<(i128, i128), String> {
    let Some(cs) = contract_size else {
        return Ok((1, CENT_DIVISOR_NO_CS));
    };
    if !cs.is_finite() || cs <= 0.0 {
        return Err("contract_size must be positive and finite".to_owned());
    }
    if (cs - 1.0).abs() <= f64::EPSILON {
        return Ok((1, CENT_DIVISOR_NO_CS));
    }
    let scale = (cs * CONTRACT_SCALE).round() as i128;
    if scale <= 0 {
        return Err("contract_size out of supported range".to_owned());
    }
    let g = gcd(scale, E8);
    Ok((scale / g, CENT_DIVISOR_WITH_CS / g))
}

/// `value / den` rounded half away from zero, as the ledger rounds cents.
fn round_div(value: i128, den: i128) -> Option<i128> {
    let half = den / 2;
    if value >= 0 {
        value.checked_add(half).map(|v| v / den)
    } else {
        value.checked_sub(half).map(|v| v / den)
    }
}

/// Loss in cents if a position of `qty` opened at `entry` is closed at `stop`,
/// with the fees and slippage of `costs`.
///
/// Follows the paper engine's arithmetic: each fill price slips by a whole
/// unit rounding, each notional and fee is rounded to a cent, and the loss is
/// the difference of the rounded values. For a single round trip this is the
/// ledger's realised loss. A buy pays up on entry and gets less on exit; a
/// sell is the mirror. A resting limit has no slippage (pass 0 for it).
/// Price-step rounding of the engine is not modelled.
pub fn loss_at_stop_cents(
    side: PaperOrderSide,
    entry: Price,
    stop: Price,
    qty: Qty,
    contract_size: Option<f64>,
    costs: ExitCosts,
) -> Result<i64, String> {
    if qty.units <= 0 {
        return Err("quantity must be positive".to_owned());
    }
    let (scale, divisor) = loss_scale(contract_size)?;
    let overflow = || "loss calculation overflowed".to_owned();
    let d: i128 = match side {
        PaperOrderSide::Buy => 1,
        PaperOrderSide::Sell => -1,
    };
    // Same factor and rounding as the engine's apply_slippage.
    let slipped = |units: i64, factor: i128| -> Result<i128, String> {
        let factor = factor.max(0);
        i128::from(units)
            .checked_mul(factor)
            .and_then(|v| v.checked_add(5_000))
            .map(|v| v / BPS)
            .ok_or_else(overflow)
    };
    let entry_units = slipped(entry.units, BPS + d * i128::from(costs.entry_slip_bps))?;
    let exit_units = slipped(stop.units, BPS - d * i128::from(costs.exit_slip_bps))?;
    let q = i128::from(qty.units)
        .checked_mul(scale)
        .ok_or_else(overflow)?;
    let notional = |units: i128| {
        units
            .checked_mul(q)
            .and_then(|v| round_div(v, divisor))
            .ok_or_else(overflow)
    };
    let entry_notional = notional(entry_units)?;
    let exit_notional = notional(exit_units)?;
    let fee = |value: i128, bps: u32| {
        value
            .checked_mul(i128::from(bps))
            .and_then(|v| round_div(v, BPS))
            .ok_or_else(overflow)
    };
    let entry_fee = fee(entry_notional, costs.entry_fee_bps)?;
    let exit_fee = fee(exit_notional, costs.exit_fee_bps)?;
    let loss = d
        .checked_mul(entry_notional - exit_notional)
        .and_then(|v| v.checked_add(entry_fee))
        .and_then(|v| v.checked_add(exit_fee))
        .ok_or_else(overflow)?;
    i64::try_from(loss).map_err(|_| overflow())
}

/// Price-times-quantity in cents, rounded half away from zero, as the paper
/// ledger computes it. `None` on overflow.
#[cfg(test)]
fn cents(price_units: i64, qty_units: i64, scale: Option<i128>) -> Option<i128> {
    let raw = i128::from(price_units).checked_mul(i128::from(qty_units))?;
    let (num, den) = match scale {
        None => (raw, CENT_DIVISOR_NO_CS),
        Some(cs) => (raw.checked_mul(cs)?, CENT_DIVISOR_WITH_CS),
    };
    Some(num.checked_add(den / 2)? / den)
}

/// Largest quantity, floored to `lot_size`, whose loss at `stop` including
/// `costs` is at most `risk_bps` of `equity_cents` (see [`loss_at_stop_cents`]).
pub fn risk_based_qty(
    equity_cents: i64,
    risk_bps: u32,
    side: PaperOrderSide,
    entry: Price,
    stop: Price,
    contract_size: Option<f64>,
    lot_size: Option<Qty>,
    costs: ExitCosts,
) -> Result<Qty, String> {
    if equity_cents <= 0 {
        return Err("equity must be positive".to_owned());
    }
    if risk_bps == 0 || risk_bps > 10_000 {
        return Err("risk_bps must be in 1..=10_000".to_owned());
    }
    if entry.units <= 0 || stop.units <= 0 {
        return Err("entry and stop prices must be positive".to_owned());
    }
    if entry == stop {
        return Err("stop must differ from entry".to_owned());
    }
    let winning_side = match side {
        PaperOrderSide::Buy => stop.units < entry.units,
        PaperOrderSide::Sell => stop.units > entry.units,
    };
    if !winning_side {
        return Err("stop is on the winning side of entry".to_owned());
    }
    let lot = lot_size.map_or(1, |q| q.units);
    if lot <= 0 {
        return Err("lot size must be positive".to_owned());
    }
    let budget = i128::from(equity_cents) * i128::from(risk_bps) / BPS;
    let loss_of = |lots: i64| -> Result<i128, String> {
        let units = lots
            .checked_mul(lot)
            .ok_or_else(|| "risk sizing overflow".to_owned())?;
        loss_at_stop_cents(
            side,
            entry,
            stop,
            Qty::from_units(units),
            contract_size,
            costs,
        )
        .map(i128::from)
    };
    if loss_of(1)? > budget {
        return Err("one lot risks more than the budget".to_owned());
    }

    // A lot count that errors (for example on overflow) counts as not fitting.
    let fits = |lots: i64| loss_of(lots).is_ok_and(|loss| loss <= budget);
    let max_lots = i64::MAX / lot;
    let mut good = 0_i64;
    let mut step = 1_i64;
    let bad = loop {
        if !fits(step) {
            break step;
        }
        good = step;
        if step == max_lots {
            return Err("risk sizing overflow".to_owned());
        }
        step = step.saturating_mul(2).min(max_lots);
    };
    let (mut lo, mut hi) = (good, bad);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let units = lo
        .checked_mul(lot)
        .ok_or_else(|| "risk sizing overflow".to_owned())?;
    Ok(Qty::from_units(units))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(t: u64) -> UnixMs {
        UnixMs::from_millis(t)
    }

    #[test]
    fn daily_loss_locks_until_next_utc_midnight_and_gap_counts_to_new_day() {
        let limits = RiskLimits {
            max_daily_loss_cents: Some(1_000),
            ..RiskLimits::default()
        };
        let mut state = RiskState::default();
        state.observe(&limits, ms(10), 100_000);
        state.observe(&limits, ms(20), 99_001);
        assert!(state.locks.is_empty());
        state.observe(&limits, ms(30), 99_000);
        assert_eq!(state.locks[0].reason, RiskLockReason::DailyLoss);
        assert_eq!(state.locks[0].until, Some(ms(MS_PER_DAY)));
        assert!(
            state
                .clear(RiskLockReason::DailyLoss, ms(40), 99_000)
                .is_err()
        );
        // Expiry depends only on the clock.
        assert!(state.active_locks(ms(MS_PER_DAY)).is_empty());

        // Next day starts from the last equity of the previous one.
        state.observe(&limits, ms(MS_PER_DAY + 5), 98_500);
        assert_eq!(state.day_start_equity_cents, 99_000);
        assert_eq!(state.daily_pnl_cents(98_500), -500);
        assert!(state.locks.is_empty());
        state.observe(&limits, ms(3 * MS_PER_DAY), 97_000);
        assert_eq!(state.day_start_equity_cents, 98_500);
        assert_eq!(state.locks.len(), 1);
    }

    #[test]
    fn drawdown_lock_survives_limit_removal_and_clear_rebases_peak() {
        let limits = RiskLimits {
            max_drawdown_bps: Some(500),
            ..RiskLimits::default()
        };
        let mut state = RiskState::default();
        state.observe(&limits, ms(1), 100_000);
        state.observe(&limits, ms(2), 120_000);
        state.observe(&limits, ms(3), 114_000);
        assert_eq!(state.drawdown_bps(114_000), 500);
        assert_eq!(state.locks[0].reason, RiskLockReason::Drawdown);
        state.observe(&RiskLimits::default(), ms(2 * MS_PER_DAY), 130_000);
        assert_eq!(state.locks.len(), 1);
        state
            .clear(RiskLockReason::Drawdown, ms(2 * MS_PER_DAY), 110_000)
            .expect("clear");
        assert_eq!(state.peak_equity_cents, 110_000);
        assert!(state.locks.is_empty());
    }

    #[test]
    fn manual_lock_does_not_shorten_daily_lock() {
        let limits = RiskLimits {
            max_daily_loss_cents: Some(1),
            ..RiskLimits::default()
        };
        let mut state = RiskState::default();
        state.observe(&limits, ms(1), 100);
        state.observe(&limits, ms(2), 50);
        state.engage_manual(ms(3));
        assert_eq!(state.active_locks(ms(3)).len(), 2);
        state
            .clear(RiskLockReason::Manual, ms(4), 50)
            .expect("clear manual");
        let locks = state.active_locks(ms(4));
        assert_eq!(locks.len(), 1);
        assert_eq!(locks[0].reason, RiskLockReason::DailyLoss);
    }

    #[test]
    fn validate_rejects_non_positive_limits() {
        assert!(RiskLimits::default().validate().is_ok());
        assert!(RiskLimits::default().is_unset());
        for limits in [
            RiskLimits {
                max_daily_loss_cents: Some(0),
                ..RiskLimits::default()
            },
            RiskLimits {
                max_drawdown_bps: Some(10_001),
                ..RiskLimits::default()
            },
            RiskLimits {
                duplicate_window_ms: Some(0),
                ..RiskLimits::default()
            },
        ] {
            assert!(limits.validate().is_err(), "{limits:?}");
        }
    }

    #[test]
    fn sizing_floors_to_lot_and_rejects_degenerate_input() {
        let price = Price::from_f64;
        // 1% of $100,000 = $1,000; $500 stop distance -> 2.0 units.
        let qty = risk_based_qty(
            10_000_000,
            100,
            PaperOrderSide::Buy,
            price(50_000.0),
            price(49_500.0),
            None,
            Some(Qty::from_f64(0.3)),
            ExitCosts::ZERO,
        )
        .expect("qty");
        assert_eq!(qty, Qty::from_f64(1.8));
        assert!(
            risk_based_qty(
                100,
                1,
                PaperOrderSide::Buy,
                price(10.0),
                price(10.0),
                None,
                None,
                ExitCosts::ZERO
            )
            .is_err()
        );
        assert!(
            risk_based_qty(
                10_000,
                1,
                PaperOrderSide::Buy,
                price(50_000.0),
                price(1.0),
                None,
                Some(Qty::from_f64(1.0)),
                ExitCosts::ZERO
            )
            .is_err()
        );
    }

    #[test]
    fn sizing_never_exceeds_budget_on_seeded_random_inputs() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |bound: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % bound
        };
        let mut sized = 0;
        for _ in 0..20_000 {
            let equity = 1 + next(5_000_000_000) as i64;
            let bps = 1 + next(10_000) as u32;
            let entry = 1 + next(10_000_000_000_000_000) as i64;
            let stop = (entry + next(2_000_000_000_000) as i64 - 1_000_000_000_000).max(1);
            let cs = [None, Some(1.0), Some(0.001), Some(100.0)][next(4) as usize];
            let lot = [None, Some(1_000), Some(100_000)][next(3) as usize].map(Qty::from_units);
            let side = if stop < entry {
                PaperOrderSide::Buy
            } else {
                PaperOrderSide::Sell
            };
            let Ok(qty) = risk_based_qty(
                equity,
                bps,
                side,
                Price::from_units(entry),
                Price::from_units(stop),
                cs,
                lot,
                ExitCosts::ZERO,
            ) else {
                continue;
            };
            sized += 1;
            let scale = match cs {
                Some(c) if c != 1.0 => Some((c * CONTRACT_SCALE).round() as i128),
                _ => None,
            };
            // Sizes whose ledger-style cents overflow i128 are not checked.
            let (Some(entry_cents), Some(stop_cents)) = (
                cents(entry, qty.units, scale),
                cents(stop, qty.units, scale),
            ) else {
                continue;
            };
            let loss = entry_cents - stop_cents;
            let budget = i128::from(equity) * i128::from(bps) / BPS;
            assert!(loss.abs() <= budget, "{loss} > {budget}");
            assert_eq!(qty.units % lot.map_or(1, |l| l.units), 0);
        }
        assert!(sized > 5_000, "only {sized} cases sized");
    }

    fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> UnixMs {
        let at = chrono::NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, minute, 0))
            .expect("valid date");
        UnixMs::from_millis(at.and_utc().timestamp_millis() as u64)
    }

    #[test]
    fn default_limits_and_state_serialize_as_before() {
        assert_eq!(serde_json::to_string(&RiskLimits::default()).unwrap(), "{}");
        assert_eq!(
            serde_json::to_string(&RiskState::default()).unwrap(),
            r#"{"day_index":null,"day_start_equity_cents":0,"peak_equity_cents":0,"last_equity_cents":null,"locks":[]}"#
        );
    }

    #[test]
    fn daily_profit_locks_until_next_utc_midnight() {
        let limits = RiskLimits {
            max_daily_profit_cents: Some(5_000),
            ..RiskLimits::default()
        };
        let mut state = RiskState::default();
        state.observe(&limits, ms(10), 100_000);
        state.observe(&limits, ms(20), 104_999);
        assert!(state.locks.is_empty());
        state.observe(&limits, ms(30), 105_000);
        assert_eq!(state.locks[0].reason, RiskLockReason::DailyProfit);
        assert_eq!(state.locks[0].until, Some(ms(MS_PER_DAY)));
        assert!(
            state
                .clear(RiskLockReason::DailyProfit, ms(40), 105_000)
                .is_err()
        );
        assert!(state.active_locks(ms(MS_PER_DAY)).is_empty());
    }

    #[test]
    fn trailing_loss_counts_from_the_day_peak_and_resets_next_day() {
        let limits = RiskLimits {
            max_trailing_loss_cents: Some(2_000),
            ..RiskLimits::default()
        };
        let mut state = RiskState::default();
        state.observe(&limits, ms(10), 100_000);
        assert_eq!(state.day_peak_equity_cents, Some(100_000));
        state.observe(&limits, ms(20), 110_000);
        state.observe(&limits, ms(30), 108_001);
        assert!(state.locks.is_empty());
        state.observe(&limits, ms(40), 107_999);
        assert_eq!(state.locks[0].reason, RiskLockReason::TrailingLoss);
        assert_eq!(state.locks[0].until, Some(ms(MS_PER_DAY)));
        assert!(
            state
                .clear(RiskLockReason::TrailingLoss, ms(50), 107_999)
                .is_err()
        );

        // Next day: the lock is gone and the peak restarts from the last
        // equity of the previous day.
        state.observe(&limits, ms(MS_PER_DAY + 5), 107_500);
        assert!(state.locks.is_empty());
        assert_eq!(state.day_peak_equity_cents, Some(107_999));
    }

    #[test]
    fn trailing_peak_is_untracked_until_the_limit_is_set() {
        let mut state = RiskState::default();
        state.observe(&RiskLimits::default(), ms(1), 100_000);
        assert_eq!(state.day_peak_equity_cents, None);
        let limits = RiskLimits {
            max_trailing_loss_cents: Some(1),
            ..RiskLimits::default()
        };
        state.observe(&limits, ms(2), 99_000);
        assert_eq!(state.day_peak_equity_cents, Some(99_000));
        state.observe(&RiskLimits::default(), ms(3), 90_000);
        assert_eq!(state.day_peak_equity_cents, None);
    }

    #[test]
    fn position_pause_extends_to_the_later_end() {
        let mut state = RiskState::default();
        state.lock_position_limit(ms(1_000), 5_000, "first".to_owned());
        state.lock_position_limit(ms(2_000), 1_000, "second".to_owned());
        let locks = state.active_locks(ms(2_500));
        assert_eq!(locks.len(), 1);
        assert_eq!(locks[0].until, Some(ms(6_000)));
        assert_eq!(locks[0].detail, "second");
        assert!(
            state
                .clear(RiskLockReason::PositionLimit, ms(2_500), 0)
                .is_err()
        );
        state
            .clear(RiskLockReason::PositionLimit, ms(6_000), 0)
            .expect("clear after the pause");
        assert!(state.locks.is_empty());
    }

    #[test]
    fn freeze_lasts_until_next_utc_midnight() {
        let mut state = RiskState::default();
        state.observe(&RiskLimits::default(), ms(MS_PER_DAY + 10), 1);
        state.freeze_limits(ms(MS_PER_DAY + 10));
        assert_eq!(
            state.limits_frozen(ms(MS_PER_DAY + 20)),
            Some(ms(2 * MS_PER_DAY))
        );
        state.observe(&RiskLimits::default(), ms(2 * MS_PER_DAY - 1), 1);
        assert!(state.limits_frozen_until.is_some());
        state.observe(&RiskLimits::default(), ms(2 * MS_PER_DAY), 1);
        assert_eq!(state.limits_frozen_until, None);
        assert_eq!(state.limits_frozen(ms(2 * MS_PER_DAY)), None);
    }

    #[test]
    fn trading_hours_contain_and_wrap_past_midnight_across_dst() {
        let open = TradingHours {
            start_min: 9 * 60 + 30,
            end_min: 16 * 60,
        };
        // 2024-03-09 is EST (UTC-5), 2024-03-10 is EDT (UTC-4) after 07:00 UTC.
        assert!(!open.contains(utc(2024, 3, 9, 14, 29)));
        assert!(open.contains(utc(2024, 3, 9, 14, 30)));
        assert!(!open.contains(utc(2024, 3, 10, 13, 29)));
        assert!(open.contains(utc(2024, 3, 10, 13, 30)));
        assert!(!open.contains(utc(2024, 3, 10, 20, 0)));

        let overnight = TradingHours {
            start_min: 22 * 60,
            end_min: 4 * 60,
        };
        // January is EST (UTC-5): 03:00 UTC is 22:00 New York, the start.
        assert!(overnight.contains(utc(2024, 1, 15, 3, 0)));
        assert!(!overnight.contains(utc(2024, 1, 16, 2, 59)));
        assert!(overnight.contains(utc(2024, 1, 16, 3, 59)));
        assert!(overnight.contains(utc(2024, 1, 16, 8, 59)));
        assert!(!overnight.contains(utc(2024, 1, 16, 9, 0)));
        assert!(!overnight.contains(utc(2024, 1, 15, 17, 0)));
    }

    #[test]
    fn trading_hours_validation() {
        assert!(
            TradingHours {
                start_min: 0,
                end_min: 1_439
            }
            .validate()
            .is_ok()
        );
        for hours in [
            TradingHours {
                start_min: 600,
                end_min: 600,
            },
            TradingHours {
                start_min: 1_440,
                end_min: 10,
            },
            TradingHours {
                start_min: 10,
                end_min: 1_500,
            },
        ] {
            assert!(hours.validate().is_err(), "{hours:?}");
        }
        let limits = RiskLimits {
            trading_hours: Some(TradingHours {
                start_min: 5,
                end_min: 5,
            }),
            ..RiskLimits::default()
        };
        assert!(limits.validate().is_err());
        for limits in [
            RiskLimits {
                max_daily_profit_cents: Some(0),
                ..RiskLimits::default()
            },
            RiskLimits {
                position_pause_ms: Some(0),
                ..RiskLimits::default()
            },
        ] {
            assert!(limits.validate().is_err(), "{limits:?}");
        }
    }
}
