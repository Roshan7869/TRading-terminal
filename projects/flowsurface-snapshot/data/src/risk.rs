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

const MS_PER_DAY: u64 = 86_400_000;
const BPS: i128 = 10_000;
const CONTRACT_SCALE: f64 = 100_000_000.0;
const CENT_DIVISOR_NO_CS: i128 = 100_000_000_000_000_000;
const CENT_DIVISOR_WITH_CS: i128 = 10_000_000_000_000_000_000_000_000;

/// Non-negative cents as plain dollars, for lock details.
fn dollars(cents: i64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

fn is_false(value: &bool) -> bool {
    !*value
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
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RiskLockReason {
    DailyLoss,
    Drawdown,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskLock {
    pub reason: RiskLockReason,
    pub locked_at: UnixMs,
    /// Expiry (exclusive). Only daily-loss locks expire.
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
}

impl RiskState {
    /// Rolls the UTC day, updates the peak, drops expired locks and sets any
    /// lock whose limit `equity_cents` has reached. Never removes an active
    /// lock, whatever `limits` says.
    pub fn observe(&mut self, limits: &RiskLimits, as_of: UnixMs, equity_cents: i64) {
        self.locks.retain(|lock| lock.is_active(as_of));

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
            }
            Some(_) => {}
        }
        self.last_equity_cents = Some(equity_cents);
        self.peak_equity_cents = self.peak_equity_cents.max(equity_cents);

        if let Some(max_loss) = limits.max_daily_loss_cents {
            let loss = self
                .day_start_equity_cents
                .saturating_sub(equity_cents)
                .max(0);
            if loss >= max_loss {
                let next_midnight = (day.saturating_add(1)).saturating_mul(MS_PER_DAY);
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
    /// peak to `equity_cents`. A daily-loss lock cannot be cleared before it
    /// expires. Clearing a lock that is not set does nothing.
    pub fn clear(
        &mut self,
        reason: RiskLockReason,
        as_of: UnixMs,
        equity_cents: i64,
    ) -> Result<(), String> {
        let Some(position) = self.locks.iter().position(|lock| lock.reason == reason) else {
            return Ok(());
        };
        if reason == RiskLockReason::DailyLoss && self.locks[position].is_active(as_of) {
            return Err("a daily loss lock cannot be cleared before it expires".to_owned());
        }
        self.locks.remove(position);
        if reason == RiskLockReason::Drawdown {
            self.peak_equity_cents = equity_cents;
        }
        Ok(())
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
}
