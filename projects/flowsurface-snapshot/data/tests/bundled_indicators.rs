//! Checks bundled indicators against independent calculations over synthetic bars.

use indicator_engine::{
    ChartFrame, FrameOutput, IndicatorConfig, IndicatorFrame, InputValue, InstrumentContext,
    TimeOrTick, Value, compile,
};
use std::path::Path;

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;
/// 2024-01-01 00:00 UTC, a Monday.
const MONDAY_MS: i64 = 1_704_067_200_000;

#[derive(Debug, Clone, Copy)]
struct Bar {
    time: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
}

/// Uneven waves, so highs, lows, trends and reversals all occur.
fn wave(count: usize) -> Vec<Bar> {
    let close = |index: f64| 100.0 + 12.0 * (index / 17.0).sin() + 4.0 * (index / 3.7).cos();
    (0..count)
        .map(|index| {
            let open = close(index as f64 - 1.0);
            let close = close(index as f64);
            Bar {
                time: MONDAY_MS + index as i64 * HOUR_MS,
                open,
                high: open.max(close) + 0.4 + (index % 5) as f64 * 0.2,
                low: open.min(close) - 0.3 - (index % 4) as f64 * 0.25,
                close,
            }
        })
        .collect()
}

/// Bars that open, close and trade at one price.
fn flat(prices: &[f64]) -> Vec<Bar> {
    prices
        .iter()
        .enumerate()
        .map(|(index, &price)| Bar {
            time: MONDAY_MS + index as i64 * HOUR_MS,
            open: price,
            high: price,
            low: price,
            close: price,
        })
        .collect()
}

fn run(name: &str, bars: &[Bar], config: IndicatorConfig) -> Vec<FrameOutput> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("indicators/sources")
        .join(name);
    let source = std::fs::read_to_string(&path).expect("bundled source is readable");
    let mut instance = compile(&source, &path)
        .expect("bundled source compiles")
        .instantiate(config)
        .expect("inputs bind");

    bars.iter()
        .enumerate()
        .map(|(index, bar)| {
            instance
                .evaluate_closed(IndicatorFrame {
                    index,
                    time: bar.time,
                    basis: TimeOrTick::Time,
                    instrument: InstrumentContext {
                        min_tick: Some(0.01),
                    },
                    chart: ChartFrame {
                        open: Some(bar.open),
                        high: Some(bar.high),
                        low: Some(bar.low),
                        close: Some(bar.close),
                        volume: Some(1.0),
                        ..Default::default()
                    },
                    open_interest: None,
                    series_inputs: Vec::new().into(),
                })
                .expect("bar evaluates")
        })
        .collect()
}

fn number(output: &FrameOutput, id: &str) -> Option<f64> {
    let plot = output
        .plots
        .iter()
        .find(|plot| plot.id == id)
        .unwrap_or_else(|| panic!("missing plot {id}"));
    match &plot.value {
        Value::Float(value) => Some(*value),
        Value::Int(value) => Some(*value as f64),
        Value::Na => None,
        other => panic!("{id} is not numeric: {other:?}"),
    }
}

fn series(outputs: &[FrameOutput], id: &str) -> Vec<Option<f64>> {
    outputs.iter().map(|output| number(output, id)).collect()
}

fn assert_series(actual: &[Option<f64>], expected: &[Option<f64>], name: &str) {
    assert_eq!(actual.len(), expected.len());
    for (index, pair) in actual.iter().zip(expected).enumerate() {
        match pair {
            (None, None) => {}
            (Some(actual), Some(expected)) if (actual - expected).abs() < 1e-6 => {}
            _ => panic!("{name} differs at bar {index}: {pair:?}"),
        }
    }
    assert!(
        expected.iter().any(Option::is_some),
        "{name} never had a value"
    );
}

/// Exponential average seeded by the first available value.
fn smooth(values: &[Option<f64>], alpha: f64) -> Vec<Option<f64>> {
    let mut state = None;
    values
        .iter()
        .map(|value| {
            let value = (*value)?;
            let next = state.map_or(value, |previous: f64| previous + alpha * (value - previous));
            state = Some(next);
            state
        })
        .collect()
}

fn ema(values: &[Option<f64>], length: usize) -> Vec<Option<f64>> {
    smooth(values, 2.0 / (length as f64 + 1.0))
}

fn wilder(values: &[Option<f64>], length: usize) -> Vec<Option<f64>> {
    smooth(values, 1.0 / length as f64)
}

fn window(
    count: usize,
    length: usize,
    calculate: impl Fn(std::ops::RangeInclusive<usize>) -> f64,
) -> Vec<Option<f64>> {
    (0..count)
        .map(|index| (index + 1 >= length).then(|| calculate(index + 1 - length..=index)))
        .collect()
}

fn highest(bars: &[Bar], length: usize) -> Vec<Option<f64>> {
    window(bars.len(), length, |range| {
        bars[range]
            .iter()
            .map(|bar| bar.high)
            .fold(f64::MIN, f64::max)
    })
}

fn lowest(bars: &[Bar], length: usize) -> Vec<Option<f64>> {
    window(bars.len(), length, |range| {
        bars[range]
            .iter()
            .map(|bar| bar.low)
            .fold(f64::MAX, f64::min)
    })
}

fn true_range(bars: &[Bar]) -> Vec<Option<f64>> {
    bars.iter()
        .enumerate()
        .map(|(index, bar)| {
            let range = bar.high - bar.low;
            Some(
                match index.checked_sub(1).map(|previous| bars[previous].close) {
                    Some(previous) => range
                        .max((bar.high - previous).abs())
                        .max((bar.low - previous).abs()),
                    None => range,
                },
            )
        })
        .collect()
}

fn zip(
    left: &[Option<f64>],
    right: &[Option<f64>],
    combine: impl Fn(f64, f64) -> f64,
) -> Vec<Option<f64>> {
    left.iter()
        .zip(right)
        .map(|(left, right)| Some(combine((*left)?, (*right)?)))
        .collect()
}

fn closes(bars: &[Bar]) -> Vec<Option<f64>> {
    bars.iter().map(|bar| Some(bar.close)).collect()
}

#[test]
fn macd_matches_reference() {
    let bars = wave(200);
    let outputs = run("macd.ind", &bars, IndicatorConfig::default());
    let macd = zip(
        &ema(&closes(&bars), 12),
        &ema(&closes(&bars), 26),
        |a, b| a - b,
    );
    let signal = ema(&macd, 9);

    assert_series(&series(&outputs, "value"), &macd, "MACD");
    assert_series(&series(&outputs, "signal"), &signal, "signal");
    assert_series(
        &series(&outputs, "histogram"),
        &zip(&macd, &signal, |a, b| a - b),
        "histogram",
    );
}

#[test]
fn average_true_range_matches_reference() {
    let bars = wave(120);
    let outputs = run("average-true-range.ind", &bars, IndicatorConfig::default());

    assert_series(
        &series(&outputs, "value"),
        &wilder(&true_range(&bars), 14),
        "ATR",
    );
}

#[test]
fn stochastic_matches_reference_and_stays_in_range() {
    let bars = wave(150);
    let outputs = run("stochastic.ind", &bars, IndicatorConfig::default());
    let (high, low) = (highest(&bars, 14), lowest(&bars, 14));
    let raw = (0..bars.len())
        .map(|index| {
            let (high, low) = (high[index]?, low[index]?);
            Some(100.0 * (bars[index].close - low) / (high - low))
        })
        .collect::<Vec<_>>();
    let average = |values: &[Option<f64>]| {
        (0..values.len())
            .map(|index| {
                let start = index.checked_sub(2)?;
                values[start..=index]
                    .iter()
                    .copied()
                    .sum::<Option<f64>>()
                    .map(|sum| sum / 3.0)
            })
            .collect::<Vec<_>>()
    };
    let k = average(&raw);

    assert_series(&series(&outputs, "value"), &k, "%K");
    assert_series(&series(&outputs, "signal"), &average(&k), "%D");
    assert!(
        k.iter()
            .flatten()
            .all(|value| (0.0..=100.0).contains(value))
    );
}

#[test]
fn directional_movement_matches_reference() {
    let bars = wave(160);
    let outputs = run(
        "directional-movement.ind",
        &bars,
        IndicatorConfig::default(),
    );
    let moves = |plus: bool| {
        (0..bars.len())
            .map(|index| {
                let previous = bars[index.checked_sub(1)?];
                let up = bars[index].high - previous.high;
                let down = previous.low - bars[index].low;
                let (own, other) = if plus { (up, down) } else { (down, up) };
                Some(if own > other && own > 0.0 { own } else { 0.0 })
            })
            .collect::<Vec<_>>()
    };
    let range = wilder(&true_range(&bars), 14);
    let line = |plus| zip(&wilder(&moves(plus), 14), &range, |a, b| 100.0 * a / b);
    let (plus, minus) = (line(true), line(false));
    let dx = zip(&plus, &minus, |plus, minus| {
        if plus + minus > 0.0 {
            100.0 * (plus - minus).abs() / (plus + minus)
        } else {
            0.0
        }
    });

    assert_series(&series(&outputs, "plus_di"), &plus, "+DI");
    assert_series(&series(&outputs, "minus_di"), &minus, "-DI");
    assert_series(&series(&outputs, "value"), &wilder(&dx, 14), "ADX");
}

#[test]
fn channels_match_reference() {
    let bars = wave(120);
    let donchian = run("donchian-channels.ind", &bars, IndicatorConfig::default());
    assert_series(
        &series(&donchian, "upper"),
        &highest(&bars, 20),
        "Donchian upper",
    );
    assert_series(
        &series(&donchian, "lower"),
        &lowest(&bars, 20),
        "Donchian lower",
    );

    let delayed = run(
        "donchian-channels.ind",
        &bars,
        IndicatorConfig::default().with("exclude_current", InputValue::Bool(true)),
    );
    assert_eq!(number(&delayed[19], "upper"), None);
    assert_eq!(
        number(&delayed[60], "upper"),
        number(&donchian[59], "upper")
    );

    let keltner = run("keltner-channels.ind", &bars, IndicatorConfig::default());
    let upper = zip(
        &ema(&closes(&bars), 20),
        &wilder(&true_range(&bars), 10),
        |basis, range| basis + 2.0 * range,
    );
    assert_series(&series(&keltner, "upper"), &upper, "Keltner upper");
}

#[test]
fn ichimoku_lines_match_reference() {
    let bars = wave(160);
    let outputs = run("ichimoku-cloud.ind", &bars, IndicatorConfig::default());
    let middle = |length| {
        zip(
            &highest(&bars, length),
            &lowest(&bars, length),
            |high, low| (high + low) / 2.0,
        )
    };
    let (conversion, base) = (middle(9), middle(26));

    assert_series(&series(&outputs, "conversion"), &conversion, "conversion");
    assert_series(&series(&outputs, "base"), &base, "base");
    assert_series(
        &series(&outputs, "span_a"),
        &zip(&conversion, &base, |a, b| (a + b) / 2.0),
        "span A",
    );
    assert_series(&series(&outputs, "span_b"), &middle(52), "span B");
}

#[test]
fn supertrend_matches_reference_and_flips_both_ways() {
    let bars = wave(240);
    let config = IndicatorConfig::default().with("multiplier", InputValue::Float(1.5));
    let outputs = run("supertrend.ind", &bars, config);
    let range = wilder(&true_range(&bars), 10);

    let (mut upper, mut lower, mut rising) = (f64::NAN, f64::NAN, true);
    let mut flips = [0, 0];
    for (index, bar) in bars.iter().enumerate() {
        let middle = (bar.high + bar.low) / 2.0;
        let distance = 1.5 * range[index].unwrap();
        if index == 0 {
            (upper, lower) = (middle + distance, middle - distance);
        } else {
            let was_rising = rising;
            if bar.close > upper {
                rising = true;
            } else if bar.close < lower {
                rising = false;
            }
            if rising != was_rising {
                flips[usize::from(rising)] += 1;
            }
            let previous = bars[index - 1].close;
            if middle + distance < upper || previous > upper {
                upper = middle + distance;
            }
            if middle - distance > lower || previous < lower {
                lower = middle - distance;
            }
        }

        let (up, down) = (
            number(&outputs[index], "up"),
            number(&outputs[index], "down"),
        );
        let (shown, hidden, expected) = if rising {
            (up, down, lower)
        } else {
            (down, up, upper)
        };
        assert_eq!(hidden, None, "bar {index}");
        assert!((shown.unwrap() - expected).abs() < 1e-6, "bar {index}");
    }
    assert!(flips[0] > 0 && flips[1] > 0, "wave must flip both ways");
}

#[test]
fn key_levels_report_completed_days_and_weeks() {
    // Starts on Monday at 06:00, so the first day and week are only partly loaded.
    let bars = wave(24 * 16)
        .into_iter()
        .filter(|bar| bar.time >= MONDAY_MS + 6 * HOUR_MS)
        .collect::<Vec<_>>();
    let config = IndicatorConfig::default()
        .with("show_day_close", InputValue::Bool(true))
        .with("show_range", InputValue::Bool(true))
        .with("range_minutes", InputValue::Int(120));
    let outputs = run("key-levels.ind", &bars, config);
    let span = |from: i64, to: i64| {
        bars.iter()
            .filter(move |bar| (from..to).contains(&bar.time))
            .collect::<Vec<_>>()
    };
    let high = |bars: &[&Bar]| bars.iter().map(|bar| bar.high).reduce(f64::max);
    let low = |bars: &[&Bar]| bars.iter().map(|bar| bar.low).reduce(f64::min);

    for (bar, output) in bars.iter().zip(&outputs) {
        let day = (bar.time - MONDAY_MS) / DAY_MS;
        let start = MONDAY_MS + day * DAY_MS;
        let yesterday = span(start - DAY_MS, start);
        let complete = day >= 2;
        assert_eq!(
            number(output, "previous_day_high"),
            complete.then(|| high(&yesterday)).flatten(),
            "day {day}"
        );
        assert_eq!(
            number(output, "previous_day_low"),
            complete.then(|| low(&yesterday)).flatten(),
        );
        assert_eq!(
            number(output, "previous_day_close"),
            yesterday.last().map(|bar| bar.close),
        );
        assert_eq!(
            number(output, "day_open"),
            (day >= 1).then(|| span(start, start + DAY_MS)[0].open),
        );

        let opening = span(start, (bar.time + 1).min(start + 2 * HOUR_MS));
        assert_eq!(
            number(output, "range_high"),
            (day >= 1).then(|| high(&opening)).flatten(),
        );

        let week = day / 7;
        let last_week = span(
            MONDAY_MS + (week - 1) * 7 * DAY_MS,
            MONDAY_MS + week * 7 * DAY_MS,
        );
        assert_eq!(
            number(output, "previous_week_high"),
            (week >= 2).then(|| high(&last_week)).flatten(),
            "day {day}"
        );
    }
    assert!(number(outputs.last().unwrap(), "previous_week_low").is_some());
}

#[test]
fn market_structure_labels_continuation_and_reversal_once() {
    // Swing high 12, break above it, swing high 15, swing low 13, then a close below 13.
    let bars = flat(&[
        10.0, 11.0, 12.0, 10.0, 9.0, 11.0, 13.0, 15.0, 14.0, 13.0, 14.0, 12.0, 8.0, 7.0,
    ]);
    let config = IndicatorConfig::default()
        .with("pivot_left", InputValue::Int(2))
        .with("pivot_right", InputValue::Int(1));
    let outputs = run("market-structure.ind", &bars, config);
    let breaks = outputs
        .iter()
        .flat_map(|output| output.segments.iter())
        .map(|segment| {
            (
                segment.id.as_str(),
                segment.start_index,
                segment.end_index,
                segment.start_value.unwrap(),
            )
        })
        .collect::<Vec<_>>();

    assert_eq!(
        breaks,
        [("bullish_bos", 2, 6, 12.0), ("bearish_choch", 9, 11, 13.0)]
    );
    // The swing high at bar 2 is unknown until bar 3 confirms it.
    assert_eq!(number(&outputs[2], "swing_high"), None);
    assert_eq!(number(&outputs[3], "swing_high"), Some(12.0));
}
