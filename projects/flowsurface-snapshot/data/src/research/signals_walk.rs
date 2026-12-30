//! Walk-forward selection among signal files of one family. Each window picks the
//! file with the best train net PnL and trades it on the following test window.

use super::lab::{WalkForwardReport, WalkForwardSpec, walk_forward_windows};
use super::signals::{
    BarFlags, ExitModel, SignalError, SignalRange, SignalSet, flags_per_bar, simulate,
};
use super::stats::{deflated_sharpe_ratio, moments, pbo_cscv, sharpe_ratio};
use super::{
    CostModel, ResearchBar, ResearchDataset, ResearchError, SimulatedTrade, TradingCalendar,
};
use serde::Serialize;
use std::ops::Range;

/// Walk-forward result. `settings[i]` is the label of the file that
/// `report.windows[w].choice == Some(i)` refers to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SignalWalkForward {
    pub family: String,
    pub settings: Vec<String>,
    pub embargo_bars: usize,
    pub deflated_sharpe: Option<f64>,
    pub pbo: Option<f64>,
    pub report: WalkForwardReport,
}

/// Walk-forward over trusted signal files. Each file's signals are read once on
/// the whole calendar-active bars and every window only simulates its own slice,
/// so a window never reads bars after its test end.
#[allow(clippy::too_many_arguments)]
pub fn walk_forward_signals(
    dataset: &ResearchDataset,
    candidates: &[(String, &SignalSet)],
    family: &str,
    costs: CostModel,
    notional: f64,
    exit_model: ExitModel,
    calendar: &TradingCalendar,
    spec: &WalkForwardSpec,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<SignalWalkForward, SignalError> {
    walk_forward_signals_with_embargo(
        dataset,
        candidates,
        family,
        costs,
        notional,
        exit_model,
        calendar,
        spec,
        0,
        should_cancel,
    )
}

/// Walk-forward over trusted signal files with an explicit `embargo_bars` gap
/// between train and test windows, plus DSR and PBO-CSCV summary metrics.
#[allow(clippy::too_many_arguments)]
pub fn walk_forward_signals_with_embargo(
    dataset: &ResearchDataset,
    candidates: &[(String, &SignalSet)],
    family: &str,
    costs: CostModel,
    notional: f64,
    exit_model: ExitModel,
    calendar: &TradingCalendar,
    spec: &WalkForwardSpec,
    embargo_bars: usize,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<SignalWalkForward, SignalError> {
    if candidates.is_empty() {
        return Err(SignalError::InvalidArgument(
            "walk-forward needs at least one signal file".to_owned(),
        ));
    }
    costs.validate()?;
    if !(notional.is_finite() && notional > 0.0) {
        return Err(SignalError::InvalidArgument(
            "position notional must be positive".to_owned(),
        ));
    }
    dataset.validate()?;
    calendar.validate()?;
    for (label, set) in candidates {
        if !set.is_trusted() {
            return Err(SignalError::InvalidArgument(format!(
                "{label}: look-ahead check did not pass, so it cannot be selected"
            )));
        }
        set.check_dataset(dataset)?;
    }

    let bars: Vec<ResearchBar> = dataset
        .bars
        .iter()
        .copied()
        .filter(|bar| calendar.is_active(bar.time))
        .collect();
    let mut flags: Vec<Vec<BarFlags>> = Vec::with_capacity(candidates.len());
    for (_, set) in candidates {
        set.check_signal_candles(&bars)?;
        flags.push(flags_per_bar(&bars, set));
    }

    let report = walk_forward_windows::<SignalError>(
        &bars,
        candidates.len(),
        notional,
        spec,
        |candidate, range: Range<usize>| {
            if should_cancel() {
                return Err(ResearchError::Cancelled.into());
            }
            let effective_range = if embargo_bars > 0 && range.len() > embargo_bars {
                range.start..(range.end - embargo_bars)
            } else {
                range
            };
            let (Some((_, set)), Some(set_flags)) =
                (candidates.get(candidate), flags.get(candidate))
            else {
                return Ok(None);
            };
            if !covers(set.header().range, &bars, effective_range.clone()) {
                return Ok(None);
            }
            let (Some(window_bars), Some(window_flags)) = (
                bars.get(effective_range.clone()),
                set_flags.get(effective_range),
            ) else {
                return Err(
                    ResearchError::InvalidDataset("window outside the bars".to_owned()).into(),
                );
            };
            let trades: Vec<SimulatedTrade> = simulate(
                window_bars,
                window_flags,
                set,
                costs,
                notional,
                exit_model,
                should_cancel,
            )?;
            Ok(Some(trades))
        },
    )?;

    let oos_pnls: Vec<f64> = report.oos_trades.iter().map(|t| t.net_pnl).collect();
    let deflated_sharpe = moments(&oos_pnls).and_then(|m| {
        let sr = sharpe_ratio(&oos_pnls)?;
        let var_trials = (m.std * m.std).max(1e-12);
        deflated_sharpe_ratio(sr, m.n, m.skew, m.kurtosis, candidates.len(), var_trials)
    });

    let pbo = if candidates.len() >= 2 && bars.len() >= 4 {
        let mut columns: Vec<Vec<f64>> = Vec::with_capacity(candidates.len());
        for (idx, (_, set)) in candidates.iter().enumerate() {
            let mut bar_pnls = vec![0.0; bars.len()];
            if let Ok(trades) = simulate(
                &bars,
                &flags[idx],
                set,
                costs,
                notional,
                exit_model,
                should_cancel,
            ) {
                for t in trades {
                    if let Ok(idx) = bars.binary_search_by_key(&t.exit_time, |b| b.time) {
                        bar_pnls[idx] += t.net_pnl;
                    }
                }
            }
            columns.push(bar_pnls);
        }
        pbo_cscv(&columns, 2, should_cancel).ok().map(|r| r.pbo)
    } else {
        None
    };

    Ok(SignalWalkForward {
        family: family.to_owned(),
        settings: candidates.iter().map(|(label, _)| label.clone()).collect(),
        embargo_bars,
        deflated_sharpe,
        pbo,
        report,
    })
}

/// A file may trade a window only if its export spans the whole window. Absent
/// range means the file was hand-made and is taken to cover everything.
fn covers(range: Option<SignalRange>, bars: &[ResearchBar], window: Range<usize>) -> bool {
    let (Some(first), Some(last)) = (
        bars.get(window.start),
        window.end.checked_sub(1).and_then(|i| bars.get(i)),
    ) else {
        return false;
    };
    range.is_none_or(|range| range.start <= first.time.as_u64() && last.time.as_u64() <= range.end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use exchange::{InstrumentId, Ticker, TickerInfo, Timeframe, UnixMs, adapter::Exchange};

    const HOUR: u64 = 3_600_000;
    const T0: u64 = 1_704_067_200_000;
    const NOTIONAL: f64 = 100.0;

    /// Bars with the given (open, close); every trade enters at 100, so a long
    /// trade's net PnL in quote currency equals its exit price minus 100.
    fn dataset(open_close: &[(f64, f64)]) -> ResearchDataset {
        let instrument = InstrumentId::from_ticker_info(TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        ));
        let bars = open_close
            .iter()
            .enumerate()
            .map(|(i, &(open, close))| {
                ResearchBar::new(
                    UnixMs::from_millis(T0 + i as u64 * HOUR),
                    open,
                    open.max(close),
                    open.min(close),
                    close,
                    1.0,
                )
            })
            .collect();
        ResearchDataset::new(instrument, Timeframe::H1, bars).expect("valid")
    }

    /// The eight bars of the two-window example, as (open, close).
    fn example_bars() -> Vec<(f64, f64)> {
        vec![
            (100.0, 100.0),
            (100.0, 100.0),
            (110.0, 110.0),
            (120.0, 120.0),
            (100.0, 100.0),
            (100.0, 90.0),
            (100.0, 100.0),
            (100.0, 80.0),
        ]
    }

    fn set(extra: &str, status: &str, lines: &[String]) -> SignalSet {
        let header = format!(
            r#"{{"schema":"flowsurface-signals-v1","strategy":"Toy","strategy_sha256":"x","algotrading_revision":"r","pair":"BTC/USDT:USDT","timeframe":"1h","stoploss":-0.5,"can_short":true,"lookahead":{{"status":"{status}"}}{extra}}}"#
        );
        let text = format!("{header}\n{}\n", lines.join("\n"));
        SignalSet::from_reader(text.as_bytes()).expect("loads")
    }

    fn signal(t: u64, side: &str, kind: &str) -> String {
        format!(r#"{{"t":{t},"side":"{side}","kind":"{kind}","tag":"a"}}"#)
    }

    fn at(bar: u64, side: &str, kind: &str) -> String {
        signal(T0 + bar * HOUR, side, kind)
    }

    fn free() -> CostModel {
        CostModel::new(0.0, 0.0, 0.0, 0.0).expect("valid")
    }

    fn spec() -> WalkForwardSpec {
        WalkForwardSpec {
            train_bars: 4,
            test_bars: 2,
            step_bars: 2,
            purge_bars: 0,
            anchored: false,
        }
    }

    fn walk(
        data: &ResearchDataset,
        candidates: &[(&str, &SignalSet)],
        should_cancel: &mut impl FnMut() -> bool,
    ) -> Result<SignalWalkForward, SignalError> {
        let owned: Vec<(String, &SignalSet)> = candidates
            .iter()
            .map(|(label, set)| ((*label).to_owned(), *set))
            .collect();
        walk_forward_signals(
            data,
            &owned,
            "Toy",
            free(),
            NOTIONAL,
            ExitModel::SignalOnly,
            &TradingCalendar::crypto_24x7_utc(),
            &spec(),
            should_cancel,
        )
    }

    /// Long at bar 0 closed at bar 2 (+20 in train 0..4) and a long at bar 4
    /// closed by the window end (-10 in test 4..6). Long at bar 3 is open at the
    /// end of train 2..6 (-10). Short at bar 0 closed at bar 2 (-20), short at
    /// bar 3 open at the end of train 2..6 (+10), short at bar 6 open at the end
    /// of test 6..8 (+20).
    fn flip_sets() -> (SignalSet, SignalSet) {
        let long = set(
            "",
            "clean",
            &[
                at(0, "long", "entry"),
                at(2, "long", "exit"),
                at(3, "long", "entry"),
                at(4, "long", "entry"),
            ],
        );
        let short = set(
            "",
            "clean",
            &[
                at(0, "short", "entry"),
                at(2, "short", "exit"),
                at(3, "short", "entry"),
                at(6, "short", "entry"),
            ],
        );
        (long, short)
    }

    #[test]
    fn the_chosen_file_flips_between_windows() {
        let data = dataset(&example_bars());
        let (long, short) = flip_sets();
        let result =
            walk(&data, &[("long", &long), ("short", &short)], &mut || false).expect("walks");
        let report = &result.report;
        assert_eq!(result.family, "Toy");
        assert_eq!(result.settings, ["long", "short"]);
        assert_eq!(report.windows.len(), 2);

        let first = &report.windows[0];
        assert_eq!(first.choice, Some(0));
        assert_eq!(first.train_net_pnl, 20.0);
        assert_eq!(first.test_net_pnl, -10.0);
        assert_eq!(first.test_trades, 1);

        let second = &report.windows[1];
        assert_eq!(second.choice, Some(1));
        assert_eq!(second.train_net_pnl, 10.0);
        assert_eq!(second.test_net_pnl, 20.0);
        assert_eq!(second.test_trades, 1);

        assert_eq!(report.oos_trades.len(), 2);
        assert_eq!(report.oos_trades[0].net_pnl, -10.0);
        assert_eq!(report.oos_trades[1].net_pnl, 20.0);
        assert_eq!(report.choice_change_rate, Some(1.0));
        assert_eq!(report.positive_window_share, Some(0.5));
        // Out-of-sample 10 over 4 test bars; in-sample 3.75 per bar on average.
        let efficiency = report.efficiency.expect("defined");
        assert!((efficiency - 2.5 / 3.75).abs() < 1e-12);
    }

    #[test]
    fn an_absent_range_covers_everything_and_a_short_range_excludes_windows() {
        let data = dataset(&example_bars());
        let (long, short) = flip_sets();
        let covered = walk(&data, &[("long", &long)], &mut || false).expect("walks");
        assert_eq!(covered.report.windows[0].choice, Some(0));

        // The export ends before any window starts, so it trades no window.
        let early_end = set(
            r#","range":{"start":1704067200000,"end":1704067200000}"#,
            "clean",
            &[],
        );
        let excluded = walk(
            &data,
            &[("early", &early_end), ("short", &short)],
            &mut || false,
        )
        .expect("walks");
        assert_eq!(excluded.report.windows[0].choice, Some(1));
        assert_eq!(excluded.report.windows[1].choice, Some(1));
    }

    #[test]
    fn a_file_that_does_not_cover_an_early_window_is_not_used_there() {
        // Q would make +50 in train 0..4 (long at 0, closed at 2 where bar 3 opens
        // at 150), but its export starts at bar 2, so window 0 must not use it.
        let bars = [
            (100.0, 100.0),
            (100.0, 100.0),
            (100.0, 100.0),
            (150.0, 150.0),
            (100.0, 100.0),
            (100.0, 110.0),
            (100.0, 100.0),
            (100.0, 100.0),
        ];
        let data = dataset(&bars);
        let plain = set(
            "",
            "clean",
            &[at(0, "long", "entry"), at(1, "long", "exit")],
        );
        let q_lines = [
            at(0, "long", "entry"),
            at(2, "long", "exit"),
            at(3, "long", "entry"),
        ];
        let from_bar_two = format!(
            r#","range":{{"start":{},"end":{}}}"#,
            T0 + 2 * HOUR,
            T0 + 7 * HOUR
        );
        let ranged = set(&from_bar_two, "clean", &q_lines);
        let unranged = set("", "clean", &q_lines);

        let limited = walk(
            &data,
            &[("plain", &plain), ("ranged", &ranged)],
            &mut || false,
        )
        .expect("walks");
        let windows = &limited.report.windows;
        assert_eq!(windows[0].choice, Some(0));
        assert_eq!(windows[0].train_net_pnl, 0.0);
        assert_eq!(windows[1].choice, Some(1));
        assert_eq!(windows[1].train_net_pnl, 10.0);

        let open = walk(
            &data,
            &[("plain", &plain), ("unranged", &unranged)],
            &mut || false,
        )
        .expect("walks");
        assert_eq!(open.report.windows[0].choice, Some(1));
        assert_eq!(open.report.windows[0].train_net_pnl, 50.0);
    }

    #[test]
    fn biased_or_unchecked_files_are_rejected() {
        let data = dataset(&example_bars());
        let (long, _) = flip_sets();
        for status in ["biased", "unchecked"] {
            let untrusted = set("", status, &[at(0, "long", "entry")]);
            let result = walk(&data, &[("long", &long), ("bad", &untrusted)], &mut || {
                false
            });
            assert!(
                matches!(result, Err(SignalError::InvalidArgument(_))),
                "{status} was accepted"
            );
        }
    }

    #[test]
    fn no_candidate_trades_gives_windows_without_a_choice() {
        let data = dataset(&example_bars());
        let quiet = set("", "clean", &[]);
        let result = walk(&data, &[("quiet", &quiet)], &mut || false).expect("walks");
        let report = &result.report;
        assert_eq!(report.windows.len(), 2);
        assert!(report.windows.iter().all(|w| w.choice.is_none()));
        assert!(report.oos_trades.is_empty());
        assert_eq!(report.oos_expectancy_bps, None);
        assert_eq!(report.positive_window_share, Some(0.0));
        assert_eq!(report.efficiency, None);
    }

    #[test]
    fn cancellation_stops_the_walk() {
        let data = dataset(&example_bars());
        let (long, short) = flip_sets();
        let candidates = [("long", &long), ("short", &short)];
        assert!(matches!(
            walk(&data, &candidates, &mut || true),
            Err(SignalError::Research(ResearchError::Cancelled))
        ));
        let mut calls = 0;
        let late = walk(&data, &candidates, &mut || {
            calls += 1;
            calls > 3
        });
        assert!(matches!(
            late,
            Err(SignalError::Research(ResearchError::Cancelled))
        ));
        assert_eq!(calls, 4);
    }

    #[test]
    fn a_change_after_a_window_leaves_its_choice_alone() {
        let data = dataset(&example_bars());
        let (long, short) = flip_sets();
        let candidates = [("long", &long), ("short", &short)];
        let base = walk(&data, &candidates, &mut || false).expect("walks");

        let mut later = example_bars();
        later[6] = (50.0, 50.0);
        later[7] = (100.0, 300.0);
        let changed = walk(&dataset(&later), &candidates, &mut || false).expect("walks");

        // Window 0 trades bars 0..6 and window 1 trains on 2..6, so neither sees 6 and 7.
        assert_eq!(base.report.windows[0], changed.report.windows[0]);
        assert_eq!(
            base.report.windows[1].choice,
            changed.report.windows[1].choice
        );
        assert_eq!(
            base.report.windows[1].train_net_pnl,
            changed.report.windows[1].train_net_pnl
        );
        assert_ne!(
            base.report.windows[1].test_net_pnl,
            changed.report.windows[1].test_net_pnl
        );
    }

    #[test]
    fn signals_off_the_candle_grid_are_an_error() {
        let data = dataset(&example_bars());
        let off = set("", "clean", &[signal(T0 + HOUR / 2, "long", "entry")]);
        assert!(matches!(
            walk(&data, &[("off", &off)], &mut || false),
            Err(SignalError::DatasetMismatch(_))
        ));
    }
}
