pub mod price;
pub mod qty;
pub mod time;

pub use price::{Price, PriceStep};
pub use qty::{Qty, QtyNormalization, RawQtyUnit};
pub use time::{UnixMs, UnixMsRangeError};

pub type ContractSize = Power10<-4, 6>;
pub type MinTicksize = Power10<-11, 2>;
pub type MinQtySize = Power10<-6, 8>;

#[derive(Debug, Clone, Copy, PartialEq, Hash, Eq, PartialOrd, Ord)]
pub struct Power10<const MIN: i8, const MAX: i8> {
    pub power: i8,
}

impl<const MIN: i8, const MAX: i8> Power10<MIN, MAX> {
    #[inline]
    pub fn new(power: i8) -> Self {
        Self {
            power: power.clamp(MIN, MAX),
        }
    }

    /// Largest power of ten that divides `value`, so every multiple of `value`
    /// is representable. `0.05` gives `0.01` and `2.5` gives `0.1`; rounding
    /// to the nearest power instead would move prices between real ticks.
    pub fn dividing(value: f64) -> Self {
        if !value.is_finite() || value <= 0.0 {
            return Self::new(0);
        }
        let power = (MIN..=MAX)
            .rev()
            .find(|&power| {
                let steps = value / 10f64.powi(i32::from(power));
                steps >= 0.5 && (steps - steps.round()).abs() <= steps * 1e-6
            })
            .unwrap_or(MIN);
        Self { power }
    }

    #[inline]
    pub fn as_f32(self) -> f32 {
        10f32.powi(self.power as i32)
    }

    #[inline]
    pub fn as_f64(self) -> f64 {
        10f64.powi(self.power as i32)
    }
}

impl<const MIN: i8, const MAX: i8> From<Power10<MIN, MAX>> for f32 {
    fn from(v: Power10<MIN, MAX>) -> Self {
        v.as_f32()
    }
}

impl<const MIN: i8, const MAX: i8> From<f32> for Power10<MIN, MAX> {
    fn from(value: f32) -> Self {
        if value <= 0.0 {
            return Self { power: 0 };
        }
        let log10 = value.abs().log10();
        let rounded = log10.round() as i8;
        let power = rounded.clamp(MIN, MAX);
        Self { power }
    }
}

impl<const MIN: i8, const MAX: i8> From<f64> for Power10<MIN, MAX> {
    fn from(value: f64) -> Self {
        if value <= 0.0 {
            return Self { power: 0 };
        }
        let log10 = value.abs().log10();
        let rounded = log10.round() as i8;
        let power = rounded.clamp(MIN, MAX);
        Self { power }
    }
}

impl<const MIN: i8, const MAX: i8> serde::Serialize for Power10<MIN, MAX> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        // serialize as a plain numeric (e.g. 0.1, 1, 10)
        let v: f32 = (*self).into();
        serializer.serialize_f32(v)
    }
}

impl<'de, const MIN: i8, const MAX: i8> serde::Deserialize<'de> for Power10<MIN, MAX> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let v = f32::deserialize(deserializer)?;
        Ok(Self::from(v))
    }
}

#[cfg(test)]
mod tick_tests {
    use super::*;
    use crate::{Ticker, TickerInfo, adapter::Exchange};

    #[test]
    fn ticks_that_are_not_powers_of_ten_keep_their_prices() {
        for (tick, power, multiple) in [
            (0.1, -1, 1),
            (0.5, -1, 5),
            (0.05, -2, 5),
            (0.25, -2, 25),
            (2.5, -1, 25),
            (0.0001, -4, 1),
            (0.000005, -6, 5),
            (1.0, 0, 1),
            (10.0, 1, 1),
        ] {
            let info = TickerInfo::new(
                Ticker::new("BTCUSDT", Exchange::BybitLinear),
                tick,
                0.001,
                None,
            );
            assert_eq!(info.min_ticksize.power, power, "tick {tick}");
            assert_eq!(
                info.tick_step().units,
                PriceStep::from(info.min_ticksize).units * multiple,
                "tick {tick}"
            );

            let price = 21.0 * f64::from(tick);
            let rounded = Price::from_f64(price).round_to_min_tick(info.min_ticksize);
            assert!((rounded.to_f64() - price).abs() < 1e-6, "tick {tick}");
        }
    }
}
