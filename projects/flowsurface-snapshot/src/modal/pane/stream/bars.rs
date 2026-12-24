//! Picker state for volume, delta and range bar sizes.

use data::aggr::bars::{BarQty, BarSize};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

const BAR_INPUT_BUF_SIZE: usize = 12;
const RANGE_TICKS_MAX: u32 = 100_000;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum BarKind {
    Volume,
    Delta,
    Range,
}

impl BarKind {
    pub const ALL: [BarKind; 3] = [BarKind::Volume, BarKind::Delta, BarKind::Range];

    pub fn of(size: BarSize) -> Self {
        match size {
            BarSize::Volume(_) => Self::Volume,
            BarSize::Delta(_) => Self::Delta,
            BarSize::Range(_) => Self::Range,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Volume => "Volume",
            Self::Delta => "Delta",
            Self::Range => "Range",
        }
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Volume => "size > 0",
            Self::Delta => "net size > 0",
            Self::Range => "1-100000 ticks",
        }
    }

    pub fn note(self) -> &'static str {
        match self {
            Self::Volume | Self::Delta => {
                "Sizes are in base asset. Built from trades received while the chart is open"
            }
            Self::Range => "Built from trades received while the chart is open",
        }
    }

    pub fn presets(self) -> &'static [BarSize] {
        match self {
            Self::Volume => &BarSize::VOLUME_PRESETS,
            Self::Delta => &BarSize::DELTA_PRESETS,
            Self::Range => &BarSize::RANGE_PRESETS,
        }
    }

    pub fn parse(self, input: &str) -> Option<BarSize> {
        match self {
            Self::Volume => BarQty::parse(input).map(BarSize::Volume),
            Self::Delta => BarQty::parse(input).map(BarSize::Delta),
            Self::Range => input
                .parse::<u32>()
                .ok()
                .filter(|ticks| *ticks <= RANGE_TICKS_MAX)
                .and_then(NonZeroU32::new)
                .map(BarSize::Range),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct BarInput {
    buffer: [u8; BAR_INPUT_BUF_SIZE],
    len: u8,
}

impl BarInput {
    /// Keeps digits and, for quantities, the decimal point.
    pub fn typed(kind: BarKind, value: &str) -> Self {
        let mut input = Self::default();
        let allowed = value
            .bytes()
            .filter(|b| b.is_ascii_digit() || (*b == b'.' && kind != BarKind::Range));
        for byte in allowed.take(BAR_INPUT_BUF_SIZE) {
            input.buffer[usize::from(input.len)] = byte;
            input.len += 1;
        }
        input
    }

    /// Prefills the field for a size that is not one of the presets.
    pub fn for_size(size: BarSize) -> Self {
        let kind = BarKind::of(size);
        if kind.presets().contains(&size) {
            return Self::default();
        }
        let text = size.to_string();
        let number = text.split(' ').next().unwrap_or_default();
        if number.len() > BAR_INPUT_BUF_SIZE {
            return Self::default();
        }
        Self::typed(kind, number)
    }

    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.buffer[..usize::from(self.len)]).unwrap_or_default()
    }

    pub fn is_valid(&self, kind: BarKind) -> bool {
        self.len == 0 || kind.parse(self.text()).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_and_malformed_sizes() {
        for kind in BarKind::ALL {
            for input in ["", "0", "-1", "abc", "1e3"] {
                assert_eq!(kind.parse(input), None, "{kind:?} {input:?}");
            }
        }
        assert_eq!(BarKind::Volume.parse("."), None);
        assert_eq!(BarKind::Volume.parse("1.2.3"), None);
        assert_eq!(BarKind::Range.parse("1.5"), None);
        assert_eq!(BarKind::Range.parse("100001"), None);
    }

    #[test]
    fn typed_input_round_trips_into_the_field() {
        let size = BarKind::Volume.parse("0.25").expect("valid");
        assert_eq!(BarInput::for_size(size).text(), "0.25");
        assert_eq!(BarInput::for_size(BarSize::RANGE_PRESETS[0]).text(), "");
        assert_eq!(BarInput::typed(BarKind::Range, "1a.5").text(), "15");
        assert!(!BarInput::typed(BarKind::Delta, "0").is_valid(BarKind::Delta));
    }
}
