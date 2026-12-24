//! Closing rules for trade-built bars.
//!
//! Volume and delta bars close with the trade that reaches the threshold. Trades
//! are never split, so such a bar can exceed its threshold. A range bar closes
//! when `high - low` reaches its size; a trade that would widen it further
//! starts the next bar, so a gap leaves the previous bar short of the size.

use crate::aggr::TickCount;
use exchange::unit::Qty;
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

/// Positive, exact quantity threshold, in the same unit as `Trade::qty`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct BarQty(i64);

impl BarQty {
    const DECIMALS: usize = Qty::QTY_SCALE as usize;
    const SCALE: i64 = 10i64.pow(Qty::QTY_SCALE as u32);

    pub fn from_units(units: i64) -> Option<Self> {
        (units > 0).then_some(Self(units))
    }

    pub const fn whole(value: u32) -> Self {
        assert!(value > 0);
        Self(value as i64 * Self::SCALE)
    }

    pub fn units(self) -> i64 {
        self.0
    }

    /// Exact decimal parse. Rejects zero, signs, exponents, overflow and more
    /// decimals than [`Qty`] can hold.
    pub fn parse(input: &str) -> Option<Self> {
        let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
        if (whole.is_empty() && fraction.is_empty())
            || fraction.len() > Self::DECIMALS
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let whole: i64 = if whole.is_empty() {
            0
        } else {
            whole.parse().ok()?
        };
        let fraction: i64 = format!("{fraction:0<width$}", width = Self::DECIMALS)
            .parse()
            .ok()?;
        Self::from_units(whole.checked_mul(Self::SCALE)?.checked_add(fraction)?)
    }
}

impl TryFrom<i64> for BarQty {
    type Error = &'static str;

    fn try_from(units: i64) -> Result<Self, Self::Error> {
        Self::from_units(units).ok_or("bar threshold must be positive")
    }
}

impl From<BarQty> for i64 {
    fn from(value: BarQty) -> Self {
        value.0
    }
}

impl std::fmt::Display for BarQty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (whole, fraction) = (self.0 / Self::SCALE, self.0 % Self::SCALE);
        if fraction == 0 {
            return write!(f, "{whole}");
        }
        let fraction = format!("{fraction:0width$}", width = Self::DECIMALS);
        write!(f, "{whole}.{}", fraction.trim_end_matches('0'))
    }
}

/// Size of a volume, delta or range bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BarSize {
    /// Traded quantity per bar, unknown aggressor side included.
    Volume(BarQty),
    /// Absolute net classified quantity per bar.
    Delta(BarQty),
    /// Price range per bar, in instrument ticks.
    Range(NonZeroU32),
}

impl BarSize {
    pub const VOLUME_PRESETS: [BarSize; 6] = [
        Self::Volume(BarQty::whole(10)),
        Self::Volume(BarQty::whole(50)),
        Self::Volume(BarQty::whole(100)),
        Self::Volume(BarQty::whole(500)),
        Self::Volume(BarQty::whole(1_000)),
        Self::Volume(BarQty::whole(10_000)),
    ];

    pub const DELTA_PRESETS: [BarSize; 6] = [
        Self::Delta(BarQty::whole(10)),
        Self::Delta(BarQty::whole(25)),
        Self::Delta(BarQty::whole(50)),
        Self::Delta(BarQty::whole(100)),
        Self::Delta(BarQty::whole(500)),
        Self::Delta(BarQty::whole(1_000)),
    ];

    pub const RANGE_PRESETS: [BarSize; 6] = [
        Self::range(5),
        Self::range(10),
        Self::range(20),
        Self::range(50),
        Self::range(100),
        Self::range(200),
    ];

    const fn range(ticks: u32) -> Self {
        match NonZeroU32::new(ticks) {
            Some(ticks) => Self::Range(ticks),
            None => panic!("range preset must be positive"),
        }
    }
}

impl std::fmt::Display for BarSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Volume(qty) => write!(f, "{qty} V"),
            Self::Delta(qty) => write!(f, "{qty} Δ"),
            Self::Range(ticks) => write!(f, "{ticks} R"),
        }
    }
}

/// When a trade-built bar is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarRule {
    Ticks(TickCount),
    Sized(BarSize),
}

impl From<TickCount> for BarRule {
    fn from(count: TickCount) -> Self {
        Self::Ticks(count)
    }
}

impl From<BarSize> for BarRule {
    fn from(size: BarSize) -> Self {
        Self::Sized(size)
    }
}
