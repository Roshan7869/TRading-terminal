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
    volume: f64,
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
                volume: 1.0,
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
            volume: 1.0,
        })
        .collect()
}

fn run(name: &str, bars: &[Bar], config: IndicatorConfig) -> Vec<FrameOutput> {
    run_with_flow(name, bars, &[], config)
}

/// `flow` holds each bar's aggressive buy and sell quantity, if it was received.
fn run_with_flow(
    name: &str,
    bars: &[Bar],
    flow: &[Option<(f64, f64)>],
    config: IndicatorConfig,
) -> Vec<FrameOutput> {
    run_with_extremes(name, bars, flow, &[], config)
}

/// `extremes` holds each bar's intrabar delta high and low, when the trade order is known.
fn run_with_extremes(
    name: &str,
    bars: &[Bar],
    flow: &[Option<(f64, f64)>],
    extremes: &[Option<(f64, f64)>],
    config: IndicatorConfig,
) -> Vec<FrameOutput> {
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
                        volume: Some(bar.volume),
                        base_volume: Some(bar.volume),
                        directional_volume_available: flow.get(index).is_some_and(Option::is_some),
                        buy_qty: flow
                            .get(index)
                            .copied()
                            .flatten()
                            .map_or(0.0, |flow| flow.0),
                        sell_qty: flow
                            .get(index)
                            .copied()
                            .flatten()
                            .map_or(0.0, |flow| flow.1),
                        delta_high: extremes.get(index).copied().flatten().map(|pair| pair.0),
                        delta_low: extremes.get(index).copied().flatten().map(|pair| pair.1),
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

/// Uneven buying and selling, with one bar whose sides were not received.
fn flow(count: usize, missing: usize) -> Vec<Option<(f64, f64)>> {
    (0..count)
        .map(|index| {
            let buy = 50.0 + (index * 7 % 13) as f64 * 3.0;
            let sell = 50.0 + (index * 5 % 11) as f64 * 4.0;
            (index != missing).then_some((buy, sell))
        })
        .collect()
}

#[test]
fn volume_delta_leaves_bars_without_sides_empty() {
    let flow = flow(40, 11);
    let outputs = run_with_flow(
        "volume-delta.ind",
        &wave(40),
        &flow,
        IndicatorConfig::default(),
    );
    let expected: Vec<_> = flow
        .iter()
        .map(|flow| flow.map(|(buy, sell)| buy - sell))
        .collect();
    assert_series(&series(&outputs, "value"), &expected, "delta");
}

#[test]
fn session_cvd_restarts_daily_and_separates_partial_days() {
    // The data starts at 05:00, and one bar of the third day has no sides.
    let bars = wave(100).split_off(5);
    let missing = 24 * 2 + 10 - 5;
    let flow = flow(bars.len(), missing);
    let outputs = run_with_flow("session-cvd.ind", &bars, &flow, IndicatorConfig::default());

    let mut complete = Vec::new();
    let mut partial = Vec::new();
    for (index, bar) in bars.iter().enumerate() {
        let day = (bar.time - MONDAY_MS) / DAY_MS;
        let session: Vec<_> = (0..=index)
            .filter(|&other| (bars[other].time - MONDAY_MS) / DAY_MS == day)
            .collect();
        let total: f64 = session
            .iter()
            .filter_map(|&other| flow[other])
            .map(|(buy, sell)| buy - sell)
            .sum();
        let whole = day > 0 && !session.contains(&missing);
        complete.push(whole.then_some(total));
        partial.push((!whole).then_some(total));
    }
    assert!(complete.iter().any(Option::is_some));
    assert_series(&series(&outputs, "value"), &complete, "complete session");
    assert_series(&series(&outputs, "partial"), &partial, "partial session");
}

#[test]
fn delta_z_score_uses_a_full_window() {
    const LENGTH: usize = 20;
    let flow = flow(80, usize::MAX);
    let outputs = run_with_flow(
        "delta-z-score.ind",
        &wave(80),
        &flow,
        IndicatorConfig::default(),
    );
    let deltas: Vec<f64> = flow
        .iter()
        .flatten()
        .map(|(buy, sell)| buy - sell)
        .collect();
    let expected: Vec<_> = (0..deltas.len())
        .map(|index| {
            let window = &deltas[(index + 1).checked_sub(LENGTH)?..=index];
            let mean = window.iter().sum::<f64>() / LENGTH as f64;
            let variance = window
                .iter()
                .map(|delta| (delta - mean).powi(2))
                .sum::<f64>()
                / LENGTH as f64;
            Some((deltas[index] - mean) / variance.sqrt())
        })
        .collect();
    assert_series(&series(&outputs, "value"), &expected, "z-score");
}

#[test]
fn bar_statistics_reports_total_delta_and_share() {
    let mut flow = flow(12, 4);
    // A bar with traded volume that nets to zero.
    flow[7] = Some((0.0, 0.0));
    let outputs = run_with_flow(
        "bar-statistics.ind",
        &wave(12),
        &flow,
        IndicatorConfig::default(),
    );
    let total: Vec<_> = flow
        .iter()
        .map(|flow| flow.map(|(buy, sell)| buy + sell))
        .collect();
    let delta: Vec<_> = flow
        .iter()
        .map(|flow| flow.map(|(buy, sell)| buy - sell))
        .collect();
    let share: Vec<_> = flow
        .iter()
        .map(|flow| {
            flow.map(|(buy, sell)| {
                let total = buy + sell;
                if total == 0.0 {
                    0.0
                } else {
                    (buy - sell) / total * 100.0
                }
            })
        })
        .collect();
    assert_series(&series(&outputs, "bar_statistics.total"), &total, "total");
    assert_series(&series(&outputs, "bar_statistics.delta"), &delta, "delta");
    assert_series(
        &series(&outputs, "bar_statistics.delta_pct"),
        &share,
        "share",
    );
    assert_eq!(number(&outputs[7], "bar_statistics.delta_pct"), Some(0.0));
}

#[test]
fn bar_statistics_stay_empty_without_trade_data() {
    let outputs = run_with_flow(
        "bar-statistics.ind",
        &wave(6),
        &[None; 6],
        IndicatorConfig::default(),
    );
    for id in [
        "bar_statistics.total",
        "bar_statistics.delta",
        "bar_statistics.delta_pct",
    ] {
        assert!(series(&outputs, id).iter().all(Option::is_none), "{id}");
    }
}

/// The candle `id` drew on this bar as (open, high, low, close), if it had values.
fn drawn_candle(output: &FrameOutput, id: &str) -> Option<(f64, f64, f64, f64)> {
    let ohlc = output.ohlc.iter().find(|ohlc| ohlc.id == id)?;
    Some((ohlc.open?, ohlc.high?, ohlc.low?, ohlc.close?))
}

#[test]
fn delta_candles_run_from_zero_to_the_net_delta() {
    let flow = flow(12, 5);
    // Intrabar extremes on most bars; bar 2 reports values outside the net range, bar 0 none.
    let extremes: Vec<_> = flow
        .iter()
        .enumerate()
        .map(|(index, flow)| {
            let (buy, sell) = (*flow)?;
            let delta = buy - sell;
            match index {
                0 => None,
                2 => Some((-100.0, 100.0)),
                _ => Some((delta.max(0.0) + 3.0, delta.min(0.0) - 3.0)),
            }
        })
        .collect();
    let outputs = run_with_extremes(
        "delta-candles.ind",
        &wave(12),
        &flow,
        &extremes,
        IndicatorConfig::default(),
    );

    let mut rising_seen = false;
    let mut falling_seen = false;
    for (index, flow) in flow.iter().enumerate() {
        let output = &outputs[index];
        let Some((buy, sell)) = *flow else {
            assert_eq!(
                drawn_candle(output, "rising"),
                None,
                "rising at bar {index}"
            );
            assert_eq!(
                drawn_candle(output, "falling"),
                None,
                "falling at bar {index}"
            );
            continue;
        };
        let delta = buy - sell;
        let up = delta.max(0.0);
        let down = delta.min(0.0);
        let (high, low) = match extremes[index] {
            Some((high, low)) => (high.max(up), low.min(down)),
            None => (up, down),
        };
        let expected = Some((0.0, high, low, delta));
        if delta >= 0.0 {
            rising_seen = true;
            assert_eq!(
                drawn_candle(output, "rising"),
                expected,
                "rising at bar {index}"
            );
            assert_eq!(
                drawn_candle(output, "falling"),
                None,
                "falling at bar {index}"
            );
        } else {
            falling_seen = true;
            assert_eq!(
                drawn_candle(output, "falling"),
                expected,
                "falling at bar {index}"
            );
            assert_eq!(
                drawn_candle(output, "rising"),
                None,
                "rising at bar {index}"
            );
        }
    }
    assert!(rising_seen && falling_seen);
}

#[test]
fn delta_candles_stay_empty_without_trade_data() {
    let outputs = run_with_flow(
        "delta-candles.ind",
        &wave(6),
        &[None; 6],
        IndicatorConfig::default(),
    );
    for output in &outputs {
        assert_eq!(drawn_candle(output, "rising"), None);
        assert_eq!(drawn_candle(output, "falling"), None);
    }
}

fn input(name: &str, value: InputValue) -> IndicatorConfig {
    let mut config = IndicatorConfig::default();
    config.values.insert(name.into(), value);
    config
}

/// Waves with uneven volume at a large price, where rounding errors show.
fn weighted_wave(count: usize) -> Vec<Bar> {
    wave(count)
        .into_iter()
        .enumerate()
        .map(|(index, bar)| Bar {
            open: bar.open + 100_000.0,
            high: bar.high + 100_000.0,
            low: bar.low + 100_000.0,
            close: bar.close + 100_000.0,
            volume: 1.0 + (index % 7) as f64,
            ..bar
        })
        .collect()
}

/// Volume-weighted mean and deviation of the typical price.
fn weighted(bars: &[Bar]) -> (f64, f64) {
    let price = |bar: &Bar| (bar.high + bar.low + bar.close) / 3.0;
    let volume: f64 = bars.iter().map(|bar| bar.volume).sum();
    let mean = bars.iter().map(|bar| price(bar) * bar.volume).sum::<f64>() / volume;
    let squares: f64 = bars
        .iter()
        .map(|bar| (price(bar) - mean).powi(2) * bar.volume)
        .sum();
    (mean, (squares / volume).sqrt())
}

#[test]
fn rolling_vwap_bands_are_volume_weighted() {
    let bars = weighted_wave(60);
    let outputs = run("rolling-vwap.ind", &bars, IndicatorConfig::default());
    let expected = |multiple: f64| {
        window(bars.len(), 20, |range| {
            let (mean, deviation) = weighted(&bars[range]);
            mean + multiple * deviation
        })
    };
    for (id, multiple) in [
        ("value", 0.0),
        ("upper_1", 1.0),
        ("lower_2", -2.0),
        ("upper_3", 3.0),
    ] {
        assert_series(&series(&outputs, id), &expected(multiple), id);
    }
}

#[test]
fn volume_weighted_averages_weight_by_base_volume() {
    let cases = [
        ("bollinger-bands.ind", "period"),
        ("moving-averages.ind", "fast_period"),
    ];
    for (name, length) in cases {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("indicators/sources")
            .join(name);
        let source = std::fs::read_to_string(&path).expect("bundled source is readable");
        let config =
            input("method", InputValue::String("Vwma".into())).with(length, InputValue::Int(2));
        let mut instance = compile(&source, &path)
            .expect("bundled source compiles")
            .instantiate(config)
            .expect("inputs bind");
        // Quote-reported bars: 1 unit at 10, then 3 units at 30.
        let outputs: Vec<_> = [(10.0, 1.0), (30.0, 3.0)]
            .into_iter()
            .enumerate()
            .map(|(index, (price, base))| {
                instance
                    .evaluate_closed(IndicatorFrame {
                        index,
                        time: MONDAY_MS + index as i64 * HOUR_MS,
                        basis: TimeOrTick::Time,
                        instrument: InstrumentContext {
                            min_tick: Some(0.01),
                        },
                        chart: ChartFrame {
                            close: Some(price),
                            volume: Some(price * base),
                            base_volume: Some(base),
                            ..Default::default()
                        },
                        open_interest: None,
                        series_inputs: Vec::new().into(),
                    })
                    .expect("bar evaluates")
            })
            .collect();
        assert_series(&series(&outputs, "value"), &[None, Some(25.0)], name);
    }
}

#[test]
fn rolling_vwap_window_matches_hand_computed_base_volume() {
    let mut bars = flat(&[10.0, 20.0, 30.0]);
    for (bar, volume) in bars.iter_mut().zip([1.0, 3.0, 2.0]) {
        bar.volume = volume;
    }
    let outputs = run(
        "rolling-vwap.ind",
        &bars,
        input("length", InputValue::Int(2)),
    );
    // Bar 1 window: (10 x 1, 20 x 3) gives mean 17.5 and variance 75 / 4.
    // Bar 2 window: (20 x 3, 30 x 2) gives mean 24 and variance 24.
    assert_series(
        &series(&outputs, "value"),
        &[None, Some(17.5), Some(24.0)],
        "value",
    );
    assert_series(
        &series(&outputs, "upper_1"),
        &[
            None,
            Some(17.5 + 18.75_f64.sqrt()),
            Some(24.0 + 24_f64.sqrt()),
        ],
        "upper_1",
    );
}

#[test]
fn anchored_vwap_bands_are_off_until_asked_for() {
    let bars = weighted_wave(60);
    let plain = run("anchored-vwap.ind", &bars, IndicatorConfig::default());
    assert!(series(&plain, "upper").iter().all(Option::is_none));

    let mut config = input("show_bands", InputValue::Bool(true));
    config
        .values
        .insert("multiplier".into(), InputValue::Float(2.0));
    let outputs = run("anchored-vwap.ind", &bars, config);
    let expected: Vec<_> = (0..bars.len())
        .map(|index| {
            let (mean, deviation) = weighted(&bars[index / 24 * 24..=index]);
            Some(mean - 2.0 * deviation)
        })
        .collect();
    assert_series(&series(&outputs, "lower"), &expected, "lower band");
}

#[test]
fn delta_acceleration_is_empty_around_bars_without_sides() {
    let flow = flow(40, 30);
    let outputs = run_with_flow(
        "delta-acceleration.ind",
        &wave(40),
        &flow,
        input("length", InputValue::Int(1)),
    );
    let delta = |index: usize| flow[index].map(|(buy, sell)| buy - sell);
    let change = |index: usize| Some(delta(index)? - delta(index.checked_sub(1)?)?);
    let speed: Vec<_> = (0..40).map(change).collect();
    let accel: Vec<_> = (0..40)
        .map(|index| Some(change(index)? - change(index.checked_sub(1)?)?))
        .collect();
    assert_series(&series(&outputs, "change"), &speed, "change");
    assert_series(&series(&outputs, "value"), &accel, "acceleration");
}

#[test]
fn delta_windows_need_every_bar_of_a_window() {
    let flow = flow(80, 40);
    let outputs = run_with_flow(
        "delta-windows.ind",
        &wave(80),
        &flow,
        IndicatorConfig::default(),
    );
    for (id, length) in [("value", 5), ("medium", 15), ("long", 60)] {
        let expected: Vec<_> = (0..flow.len())
            .map(|index| {
                flow[(index + 1).checked_sub(length)?..=index]
                    .iter()
                    .map(|flow| flow.map(|(buy, sell)| buy - sell))
                    .sum::<Option<f64>>()
            })
            .collect();
        if length < 40 {
            assert_series(&series(&outputs, id), &expected, id);
        } else {
            assert!(series(&outputs, id).iter().all(Option::is_none));
        }
    }
}

fn candle(index: usize, open: f64, high: f64, low: f64, close: f64) -> Bar {
    Bar {
        time: MONDAY_MS + index as i64 * HOUR_MS,
        open,
        high,
        low,
        close,
        volume: 1.0,
    }
}

/// Quiet candles, a down candle, then a large up body beyond the recent high.
fn displacement(displacement_close: f64) -> Vec<Bar> {
    let mut bars: Vec<Bar> = (0..20)
        .map(|index| candle(index, 100.0, 101.0, 99.0, 100.0))
        .collect();
    bars.push(candle(20, 100.0, 100.5, 98.5, 99.0));
    bars.push(candle(21, 99.0, 106.0, 99.0, displacement_close));
    bars
}

fn blocks_found(outputs: &[FrameOutput], id: &str) -> Vec<usize> {
    outputs
        .iter()
        .enumerate()
        .filter(|(_, output)| {
            output
                .plots
                .iter()
                .any(|plot| plot.id == id && plot.value == Value::Bool(true))
        })
        .map(|(index, _)| index)
        .collect()
}

#[test]
fn order_blocks_need_a_large_body_beyond_the_recent_extreme() {
    let run_blocks = |bars: &[Bar]| run("order-blocks.ind", bars, IndicatorConfig::default());
    let outputs = run_blocks(&displacement(105.0));
    assert_eq!(blocks_found(&outputs, "bullish_block"), [21]);
    assert!(blocks_found(&outputs, "bearish_block").is_empty());
    assert_eq!(outputs[21].region_updates.len(), 1);

    // Too small a body, then a large body that does not break out.
    assert!(blocks_found(&run_blocks(&displacement(101.5)), "bullish_block").is_empty());
    let mut high_before = displacement(105.0);
    high_before[15].high = 120.0;
    assert!(blocks_found(&run_blocks(&high_before), "bullish_block").is_empty());
}

#[test]
fn order_block_box_is_updated_once_when_closed_through() {
    let mut bars = displacement(105.0);
    bars.push(candle(22, 105.0, 105.5, 98.6, 98.5));
    bars.push(candle(23, 98.5, 99.0, 98.0, 98.2));
    bars.push(candle(24, 98.2, 98.4, 97.0, 97.5));
    let outputs = run("order-blocks.ind", &bars, IndicatorConfig::default());
    // A close at the low of the block leaves it in place.
    assert!(outputs[22].region_updates.is_empty());
    assert_eq!(outputs[23].region_updates.len(), 1);
    assert!(outputs[24].region_updates.is_empty());
}
