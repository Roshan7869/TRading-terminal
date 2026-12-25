//! The strategy settings one research run tests. Either the built-in twelve,
//! or a list of values per parameter for each family, expanded into a grid.

use super::StrategyParams;
use crate::scanner::OrderBlockConfig;
use serde::{Deserialize, Serialize};

/// Most settings one run may test.
pub const MAX_SETTINGS: usize = 200;
/// Most values one parameter list may expand to.
const MAX_FIELD_VALUES: usize = 200;
/// Most combinations checked before a grid is rejected as too large to read.
const MAX_COMBINATIONS: usize = 2_000;
/// Highest value of a whole-number parameter, more than a year of hourly bars.
const MAX_WHOLE_VALUE: f64 = 10_000.0;

/// One parameter's rules: whole numbers or not, and the lowest allowed value.
#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub name: &'static str,
    whole: bool,
    min: f64,
    /// The minimum itself is not allowed.
    above_min: bool,
}

pub const CROSSOVER_FAST: Field = Field {
    name: "Crossover fast period",
    whole: true,
    min: 1.0,
    above_min: false,
};
pub const CROSSOVER_SLOW: Field = Field {
    name: "Crossover slow period",
    whole: true,
    min: 1.0,
    above_min: false,
};
pub const CROSSOVER_HOLD: Field = Field {
    name: "Crossover hold bars",
    whole: true,
    min: 1.0,
    above_min: false,
};
pub const MOMENTUM_LOOKBACK: Field = Field {
    name: "Momentum lookback",
    whole: true,
    min: 1.0,
    above_min: false,
};
pub const MOMENTUM_THRESHOLD: Field = Field {
    name: "Momentum threshold (bps)",
    whole: false,
    min: 0.0,
    above_min: false,
};
pub const MOMENTUM_HOLD: Field = Field {
    name: "Momentum hold bars",
    whole: true,
    min: 1.0,
    above_min: false,
};
pub const REVERSION_LOOKBACK: Field = Field {
    name: "Reversion lookback",
    whole: true,
    min: 2.0,
    above_min: false,
};
pub const REVERSION_ENTRY_Z: Field = Field {
    name: "Reversion entry z",
    whole: false,
    min: 0.0,
    above_min: true,
};
pub const REVERSION_HOLD: Field = Field {
    name: "Reversion hold bars",
    whole: true,
    min: 1.0,
    above_min: false,
};
pub const ORDER_BLOCK_HOLD: Field = Field {
    name: "Order block hold bars",
    whole: true,
    min: 1.0,
    above_min: false,
};

impl Field {
    fn error(self, message: impl Into<String>) -> GridError {
        GridError::Field {
            field: self.name,
            message: message.into(),
        }
    }

    fn check(self, value: f64) -> Result<(), GridError> {
        if self.whole && value.fract() != 0.0 {
            return Err(self.error(format!("{value} is not a whole number.")));
        }
        if self.whole && value > MAX_WHOLE_VALUE {
            return Err(self.error(format!("{value} must be at most {MAX_WHOLE_VALUE}.")));
        }
        let too_low = if self.above_min {
            value <= self.min
        } else {
            value < self.min
        };
        if too_low {
            let rule = if self.above_min { "above" } else { "at least" };
            return Err(self.error(format!("{value} must be {rule} {}.", self.min)));
        }
        Ok(())
    }
}

/// A list as text for an input box, such as "12, 24, 48".
pub fn format_list(values: &[f64]) -> String {
    values
        .iter()
        .map(f64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Reads one parameter's text: numbers and ranges separated by commas.
/// `12, 24, 48` or `10-50 step 10`. Duplicates are removed.
pub fn parse_list(field: Field, text: &str) -> Result<Vec<f64>, GridError> {
    if text.trim().is_empty() {
        return Err(field.error("enter at least one value, such as 12, 24, 48."));
    }
    let mut values: Vec<f64> = Vec::new();
    for item in text.split(',') {
        for value in expand(field, item)? {
            field.check(value)?;
            if !values.contains(&value) {
                values.push(value);
            }
        }
    }
    if values.len() > MAX_FIELD_VALUES {
        return Err(field.error(format!(
            "the list has {} values. The limit is {MAX_FIELD_VALUES}.",
            values.len()
        )));
    }
    Ok(values)
}

/// One item of a list: a number, or a range `a-b` with an optional `step s`.
fn expand(field: Field, item: &str) -> Result<Vec<f64>, GridError> {
    let item = item.trim().to_ascii_lowercase();
    if item.is_empty() {
        return Err(field.error("there is an empty value between commas."));
    }
    let number = |text: &str| -> Result<f64, GridError> {
        let text = text.trim();
        text.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| {
                field.error(format!(
                    "\"{text}\" is not a number. Use numbers such as 12, or a range such as 10-50 step 10."
                ))
            })
    };
    let (range, step) = match item.split_once("step") {
        Some((range, step)) => (range, Some(number(step)?)),
        None => (item.as_str(), None),
    };
    let dash = range.char_indices().skip(1).find(|(_, c)| *c == '-');
    let Some((at, _)) = dash else {
        if step.is_some() {
            return Err(field.error("a step needs a range, such as 10-50 step 10."));
        }
        return Ok(vec![number(range)?]);
    };
    let (start, end) = (number(&range[..at])?, number(&range[at + 1..])?);
    let step = step.unwrap_or(1.0);
    if step <= 0.0 {
        return Err(field.error("the step must be above 0."));
    }
    if start > end {
        return Err(field.error(format!("the range {start}-{end} starts above its end.")));
    }
    let count_f = ((end - start) / step + 1e-9).floor();
    if count_f >= MAX_FIELD_VALUES as f64 {
        return Err(field.error(format!(
            "the range {start}-{end} step {step} gives more than {MAX_FIELD_VALUES} values. Use a larger step or a shorter range."
        )));
    }
    Ok((0..=count_f as usize)
        .map(|i| ((start + i as f64 * step) * 1e9).round() / 1e9)
        .collect())
}

/// Average crossover lists. Pairs where slow is not above fast are dropped.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrossoverGrid {
    pub enabled: bool,
    pub fast: Vec<f64>,
    pub slow: Vec<f64>,
    pub hold: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MomentumGrid {
    pub enabled: bool,
    pub lookback: Vec<f64>,
    pub threshold_bps: Vec<f64>,
    pub hold: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReversionGrid {
    pub enabled: bool,
    pub lookback: Vec<f64>,
    pub entry_z: Vec<f64>,
    pub hold: Vec<f64>,
}

/// The order block family varies only the hold; prior range stays at the
/// scanner default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OrderBlockGrid {
    pub enabled: bool,
    pub hold: Vec<f64>,
}

/// Which settings a run tests. `use_default_settings` gives the built-in
/// twelve, in their fixed order; otherwise the enabled families expand.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GridSpec {
    pub use_default_settings: bool,
    pub average_crossover: CrossoverGrid,
    pub momentum_breakout: MomentumGrid,
    pub mean_reversion: ReversionGrid,
    pub order_block: OrderBlockGrid,
}

impl Default for CrossoverGrid {
    fn default() -> Self {
        Self {
            enabled: true,
            fast: vec![12.0, 24.0, 50.0],
            slow: vec![48.0, 96.0, 200.0],
            hold: vec![24.0, 48.0, 72.0],
        }
    }
}

impl Default for MomentumGrid {
    fn default() -> Self {
        Self {
            enabled: true,
            lookback: vec![24.0, 72.0, 168.0],
            threshold_bps: vec![150.0, 300.0, 500.0],
            hold: vec![12.0, 24.0, 48.0],
        }
    }
}

impl Default for ReversionGrid {
    fn default() -> Self {
        Self {
            enabled: true,
            lookback: vec![24.0, 48.0, 96.0],
            entry_z: vec![2.0, 2.5],
            hold: vec![12.0, 24.0],
        }
    }
}

impl Default for OrderBlockGrid {
    fn default() -> Self {
        Self {
            enabled: true,
            hold: vec![12.0, 24.0, 48.0],
        }
    }
}

impl Default for GridSpec {
    fn default() -> Self {
        Self {
            use_default_settings: true,
            average_crossover: CrossoverGrid::default(),
            momentum_breakout: MomentumGrid::default(),
            mean_reversion: ReversionGrid::default(),
            order_block: OrderBlockGrid::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GridError {
    #[error("{field}: {message}")]
    Field {
        field: &'static str,
        message: String,
    },
    #[error("Turn on at least one family, or use the default settings.")]
    NoFamily,
    #[error(
        "This grid has {count} settings. The limit is {MAX_SETTINGS}. Shorten a list or turn off a family."
    )]
    TooMany { count: usize },
    #[error("The lists make {count} combinations before checks. Shorten the lists.")]
    TooManyCombinations { count: usize },
    #[error("No valid settings are left. Every combination was dropped, so check the lists.")]
    NoSettings,
}

/// Lists already read and checked, one variant per enabled family.
enum Family {
    Crossover(Vec<f64>, Vec<f64>, Vec<f64>),
    Momentum(Vec<f64>, Vec<f64>, Vec<f64>),
    Reversion(Vec<f64>, Vec<f64>, Vec<f64>),
    OrderBlock(Vec<f64>),
}

impl GridSpec {
    /// Every setting the run tests, in order, after the rules are applied.
    /// `price_step_f64` is the instrument's tick size for order blocks.
    pub fn settings(&self, price_step_f64: f64) -> Result<Vec<StrategyParams>, GridError> {
        if self.use_default_settings {
            return Ok(default_settings(price_step_f64));
        }
        let mut families = Vec::new();
        let c = &self.average_crossover;
        if c.enabled {
            families.push(Family::Crossover(
                checked(CROSSOVER_FAST, &c.fast)?,
                checked(CROSSOVER_SLOW, &c.slow)?,
                checked(CROSSOVER_HOLD, &c.hold)?,
            ));
        }
        let m = &self.momentum_breakout;
        if m.enabled {
            families.push(Family::Momentum(
                checked(MOMENTUM_LOOKBACK, &m.lookback)?,
                checked(MOMENTUM_THRESHOLD, &m.threshold_bps)?,
                checked(MOMENTUM_HOLD, &m.hold)?,
            ));
        }
        let r = &self.mean_reversion;
        if r.enabled {
            families.push(Family::Reversion(
                checked(REVERSION_LOOKBACK, &r.lookback)?,
                checked(REVERSION_ENTRY_Z, &r.entry_z)?,
                checked(REVERSION_HOLD, &r.hold)?,
            ));
        }
        let o = &self.order_block;
        if o.enabled {
            families.push(Family::OrderBlock(checked(ORDER_BLOCK_HOLD, &o.hold)?));
        }
        if families.is_empty() {
            return Err(GridError::NoFamily);
        }

        let raw: usize = families
            .iter()
            .map(|family| match family {
                Family::Crossover(a, b, c)
                | Family::Momentum(a, b, c)
                | Family::Reversion(a, b, c) => {
                    a.len().saturating_mul(b.len()).saturating_mul(c.len())
                }
                Family::OrderBlock(a) => a.len(),
            })
            .fold(0, usize::saturating_add);
        if raw > MAX_COMBINATIONS {
            return Err(GridError::TooManyCombinations { count: raw });
        }

        let mut out: Vec<StrategyParams> = Vec::new();
        let mut push = |params: StrategyParams| {
            if !out.contains(&params) {
                out.push(params);
            }
        };
        for family in &families {
            match family {
                Family::Crossover(fast, slow, hold) => {
                    for &f in fast {
                        for &s in slow.iter().filter(|&&s| s > f) {
                            for &h in hold {
                                push(StrategyParams::MovingAverageCrossover {
                                    fast_period: f as usize,
                                    slow_period: s as usize,
                                    hold_bars: h as usize,
                                });
                            }
                        }
                    }
                }
                Family::Momentum(lookback, threshold, hold) => {
                    for &l in lookback {
                        for &t in threshold {
                            for &h in hold {
                                push(StrategyParams::MomentumBreakout {
                                    lookback: l as usize,
                                    threshold_bps: t,
                                    hold_bars: h as usize,
                                });
                            }
                        }
                    }
                }
                Family::Reversion(lookback, entry_z, hold) => {
                    for &l in lookback {
                        for &z in entry_z {
                            for &h in hold {
                                push(StrategyParams::MeanReversionZScore {
                                    lookback: l as usize,
                                    entry_z: z,
                                    hold_bars: h as usize,
                                });
                            }
                        }
                    }
                }
                Family::OrderBlock(hold) => {
                    for &h in hold {
                        push(StrategyParams::OrderBlockSignal {
                            config: OrderBlockConfig::default(),
                            hold_bars: h as usize,
                            price_step_f64,
                        });
                    }
                }
            }
        }
        if out.is_empty() {
            return Err(GridError::NoSettings);
        }
        if out.len() > MAX_SETTINGS {
            return Err(GridError::TooMany { count: out.len() });
        }
        Ok(out)
    }

    /// Number of settings a run with this grid tests.
    pub fn count(&self) -> Result<usize, GridError> {
        self.settings(0.0).map(|settings| settings.len())
    }

    /// Plain-English lines describing the grid, for the report and the drawer.
    pub fn describe(&self) -> Vec<String> {
        if self.use_default_settings {
            return vec!["Default settings: the built-in 12 settings.".to_owned()];
        }
        let list = format_list;
        let line = |name: &str, enabled: bool, parts: Vec<(&str, &[f64])>| {
            if !enabled {
                return format!("{name}: off");
            }
            let parts: Vec<String> = parts
                .iter()
                .map(|(label, values)| format!("{label} {}", list(values)))
                .collect();
            format!("{name}: {}", parts.join("; "))
        };
        let c = &self.average_crossover;
        let m = &self.momentum_breakout;
        let r = &self.mean_reversion;
        let o = &self.order_block;
        vec![
            line(
                "Average crossover",
                c.enabled,
                vec![("fast", &c.fast), ("slow", &c.slow), ("hold", &c.hold)],
            ),
            line(
                "Momentum breakout",
                m.enabled,
                vec![
                    ("lookback", &m.lookback),
                    ("threshold bps", &m.threshold_bps),
                    ("hold", &m.hold),
                ],
            ),
            line(
                "Mean reversion",
                r.enabled,
                vec![
                    ("lookback", &r.lookback),
                    ("entry z", &r.entry_z),
                    ("hold", &r.hold),
                ],
            ),
            line("Order block", o.enabled, vec![("hold", &o.hold)]),
        ]
    }
}

fn checked(field: Field, values: &[f64]) -> Result<Vec<f64>, GridError> {
    if values.is_empty() {
        return Err(field.error("enter at least one value."));
    }
    for &value in values {
        field.check(value)?;
    }
    Ok(values.to_vec())
}

/// The built-in twelve settings, in their fixed order. Not a full cross
/// product, so it is listed by hand.
pub fn default_settings(price_step_f64: f64) -> Vec<StrategyParams> {
    use StrategyParams::{
        MeanReversionZScore as Reversion, MomentumBreakout as Momentum,
        MovingAverageCrossover as Crossover, OrderBlockSignal as OrderBlock,
    };
    let crossover = |fast_period, slow_period, hold_bars| Crossover {
        fast_period,
        slow_period,
        hold_bars,
    };
    let momentum = |lookback, threshold_bps, hold_bars| Momentum {
        lookback,
        threshold_bps,
        hold_bars,
    };
    let reversion = |lookback, entry_z, hold_bars| Reversion {
        lookback,
        entry_z,
        hold_bars,
    };
    let order_block = |prior_range_bars, hold_bars| OrderBlock {
        config: OrderBlockConfig {
            prior_range_bars,
            ..OrderBlockConfig::default()
        },
        hold_bars,
        price_step_f64,
    };
    vec![
        crossover(12, 48, 24),
        crossover(24, 96, 48),
        crossover(50, 200, 72),
        momentum(24, 150.0, 12),
        momentum(72, 300.0, 24),
        momentum(168, 500.0, 48),
        reversion(24, 2.0, 12),
        reversion(48, 2.0, 24),
        reversion(96, 2.5, 24),
        order_block(5, 12),
        order_block(10, 24),
        order_block(20, 48),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_grid_is_todays_twelve_in_order() {
        let settings = GridSpec::default().settings(0.5).unwrap();
        assert_eq!(settings, default_settings(0.5));
        assert_eq!(settings.len(), 12);
        assert_eq!(
            settings[0],
            StrategyParams::MovingAverageCrossover {
                fast_period: 12,
                slow_period: 48,
                hold_bars: 24,
            }
        );
        assert_eq!(GridSpec::default().count(), Ok(12));
    }

    #[test]
    fn parses_lists_and_ranges() {
        assert_eq!(
            parse_list(CROSSOVER_FAST, "12, 24, 48").unwrap(),
            vec![12.0, 24.0, 48.0]
        );
        assert_eq!(
            parse_list(CROSSOVER_FAST, "10-50 step 10").unwrap(),
            vec![10.0, 20.0, 30.0, 40.0, 50.0]
        );
        assert_eq!(
            parse_list(CROSSOVER_FAST, "5-7").unwrap(),
            vec![5.0, 6.0, 7.0]
        );
        assert_eq!(
            parse_list(MOMENTUM_THRESHOLD, "1.5-2.5 step 0.5").unwrap(),
            vec![1.5, 2.0, 2.5]
        );
        assert_eq!(
            parse_list(CROSSOVER_FAST, "12, 12, 24").unwrap(),
            vec![12.0, 24.0]
        );
    }

    #[test]
    fn parse_errors_name_the_field() {
        let error = parse_list(CROSSOVER_FAST, "12, abc").unwrap_err();
        assert!(error.to_string().starts_with("Crossover fast period:"));
        assert!(parse_list(CROSSOVER_FAST, "10-50 step 0").is_err());
        assert!(parse_list(CROSSOVER_FAST, "10-50 step").is_err());
        assert!(parse_list(CROSSOVER_FAST, "12 step 2").is_err());
        assert!(parse_list(CROSSOVER_FAST, "50-10").is_err());
        assert!(parse_list(CROSSOVER_FAST, "12,").is_err());
        assert!(parse_list(CROSSOVER_FAST, "  ").is_err());
        assert!(parse_list(CROSSOVER_FAST, "2.5").is_err());
        assert!(parse_list(CROSSOVER_FAST, "0").is_err());
        assert!(parse_list(REVERSION_LOOKBACK, "1").is_err());
        assert!(parse_list(REVERSION_ENTRY_Z, "0").is_err());
        assert!(parse_list(MOMENTUM_THRESHOLD, "-5").is_err());
        assert!(parse_list(CROSSOVER_FAST, "1-100000").is_err());
    }

    #[test]
    fn custom_grid_drops_bad_pairs_and_duplicates() {
        let grid = GridSpec {
            use_default_settings: false,
            average_crossover: CrossoverGrid {
                enabled: true,
                fast: vec![12.0, 48.0],
                slow: vec![24.0, 48.0],
                hold: vec![24.0],
            },
            momentum_breakout: MomentumGrid {
                enabled: false,
                ..MomentumGrid::default()
            },
            mean_reversion: ReversionGrid {
                enabled: false,
                ..ReversionGrid::default()
            },
            order_block: OrderBlockGrid {
                enabled: true,
                hold: vec![12.0, 12.0, 24.0],
            },
        };
        let settings = grid.settings(0.5).unwrap();
        assert_eq!(settings.len(), 4);
        assert_eq!(grid.count(), Ok(4));
        assert!(!settings.iter().any(|s| matches!(
            s,
            StrategyParams::MovingAverageCrossover {
                fast_period: 48,
                slow_period: 24,
                ..
            }
        )));
    }

    #[test]
    fn caps_the_count_and_states_it() {
        let grid = GridSpec {
            use_default_settings: false,
            momentum_breakout: MomentumGrid {
                enabled: true,
                lookback: vec![24.0],
                threshold_bps: vec![0.0],
                hold: vec![12.0],
            },
            order_block: OrderBlockGrid {
                enabled: true,
                hold: parse_list(ORDER_BLOCK_HOLD, "1-200").unwrap(),
            },
            average_crossover: CrossoverGrid {
                enabled: false,
                ..CrossoverGrid::default()
            },
            mean_reversion: ReversionGrid {
                enabled: false,
                ..ReversionGrid::default()
            },
        };
        assert_eq!(grid.settings(0.5), Err(GridError::TooMany { count: 201 }));
        assert!(grid.settings(0.5).unwrap_err().to_string().contains("201"));
    }

    #[test]
    fn needs_a_family_and_a_valid_setting() {
        let none = GridSpec {
            use_default_settings: false,
            average_crossover: CrossoverGrid {
                enabled: false,
                ..CrossoverGrid::default()
            },
            momentum_breakout: MomentumGrid {
                enabled: false,
                ..MomentumGrid::default()
            },
            mean_reversion: ReversionGrid {
                enabled: false,
                ..ReversionGrid::default()
            },
            order_block: OrderBlockGrid {
                enabled: false,
                ..OrderBlockGrid::default()
            },
        };
        assert_eq!(none.settings(0.5), Err(GridError::NoFamily));
        let all_dropped = GridSpec {
            use_default_settings: false,
            average_crossover: CrossoverGrid {
                enabled: true,
                fast: vec![50.0],
                slow: vec![10.0],
                hold: vec![5.0],
            },
            momentum_breakout: MomentumGrid {
                enabled: false,
                ..MomentumGrid::default()
            },
            mean_reversion: ReversionGrid {
                enabled: false,
                ..ReversionGrid::default()
            },
            order_block: OrderBlockGrid {
                enabled: false,
                ..OrderBlockGrid::default()
            },
        };
        assert_eq!(all_dropped.settings(0.5), Err(GridError::NoSettings));
    }

    #[test]
    fn describes_the_grid() {
        let lines = GridSpec::default().describe();
        assert_eq!(lines, vec!["Default settings: the built-in 12 settings."]);
        let custom = GridSpec {
            use_default_settings: false,
            ..GridSpec::default()
        };
        assert_eq!(custom.describe()[3], "Order block: hold 12, 24, 48");
    }

    #[test]
    fn old_json_without_grid_fields_loads() {
        let spec: GridSpec = serde_json::from_str("{}").unwrap();
        assert_eq!(spec, GridSpec::default());
    }
}
