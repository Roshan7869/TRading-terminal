//! Compares a strategy's simulated trades with the person's own closed paper
//! trades over the same period. Both sides are simulated: paper trades use the
//! fees recorded by the paper account, the strategy uses the run's costs.

use super::stats::quantile;
use super::trade_marks::TradeMark;
use super::{SimulatedTrade, SplitMix64, TimeWindow, TradeDirection};
use crate::journal::{self, TradeEpisode};
use crate::paper::PaperPositionSide;
use exchange::{Ticker, UnixMs};

const MIN_TRADES_FOR_CI: usize = 30;
const BOOTSTRAP_RESAMPLES: usize = 2_000;
const CI_LEVEL: f64 = 0.95;
const CANCEL_STRIDE: usize = 64;
const MS_PER_HOUR: f64 = 3_600_000.0;

/// Typed failures for comparing a strategy with manual trades.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ManualError {
    #[error("there are no closed paper trades in this market to compare with")]
    NoManualTrades,
    #[error(
        "your paper trades ({manual_from} to {manual_to}) lie outside the period this run is judged on ({candles_from} to {candles_to}). If they are newer, update your candle files and run the test again. If they are older, they fall in the part used to pick strategies and cannot be compared fairly"
    )]
    OutsideCandles {
        manual_from: String,
        manual_to: String,
        candles_from: String,
        candles_to: String,
    },
    #[error("the comparison was cancelled")]
    Cancelled,
}

/// A closed paper trade, reduced to what the comparison needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ManualTrade {
    pub open: UnixMs,
    pub close: UnixMs,
    pub direction: TradeDirection,
    /// Net of the paper account's fees, in basis points of entry notional.
    pub net_bps: f64,
}

/// Summary of one group of trades.
#[derive(Debug, Clone, PartialEq)]
pub struct SideStats {
    pub trades: usize,
    pub wins: usize,
    pub mean_bps: Option<f64>,
    pub median_bps: Option<f64>,
    pub total_bps: f64,
    pub median_hold_ms: Option<u64>,
}

/// Manual trades grouped by what the strategy held when each manual trade opened.
#[derive(Debug, Clone, PartialEq)]
pub struct Agreement {
    pub same_direction: SideStats,
    pub opposite: SideStats,
    pub strategy_flat: SideStats,
}

/// Your paper trades against the strategy over their common period.
#[derive(Debug, Clone, PartialEq)]
pub struct ManualComparison {
    pub strategy: String,
    pub from: UnixMs,
    pub to: UnixMs,
    /// Closed manual trades not fully inside the judged period.
    pub left_out: usize,
    pub manual: SideStats,
    pub strategy_stats: SideStats,
    pub agreement: Agreement,
    /// Your mean minus the strategy's mean, in bps per trade.
    pub difference_bps: Option<f64>,
    /// 95% bootstrap interval of `difference_bps`, only when both sides have 30+ trades.
    pub difference_ci: Option<(f64, f64)>,
}

/// The closed, long or short paper trades on `ticker`'s symbol and market, on any
/// venue, sorted by open time. Trades a strategy opened, open episodes, flat
/// episodes and episodes whose net return cannot be computed are left out.
pub fn manual_trades(episodes: &[TradeEpisode], ticker: Ticker) -> Vec<ManualTrade> {
    let mut trades: Vec<ManualTrade> = episodes
        .iter()
        .filter_map(|episode| {
            if episode.strategy.is_some() {
                return None;
            }
            let close = episode.close_time?;
            let direction = match episode.side {
                PaperPositionSide::Long => TradeDirection::Long,
                PaperPositionSide::Short => TradeDirection::Short,
                PaperPositionSide::Flat => return None,
            };
            if episode.instrument.ticker.as_str() != ticker.as_str()
                || episode.instrument.market_kind != ticker.market_type()
            {
                return None;
            }
            Some(ManualTrade {
                open: episode.open_time,
                close,
                direction,
                net_bps: journal::net_bps(episode)?,
            })
        })
        .collect();
    trades.sort_by_key(|trade| (trade.open, trade.close));
    trades
}

/// Compares `trades` (the strategy, simulated on `covered` candles with
/// `notional` per position and bars of `bar_ms`) with the manual trades.
///
/// The common period runs from the first manual open to the last manual close,
/// cut to `covered`. Only trades that opened and closed inside it are compared.
/// Whether the strategy held a position at a manual open uses all of its trades.
pub fn compare_with_manual(
    strategy: &str,
    trades: &[SimulatedTrade],
    bar_ms: u64,
    notional: f64,
    covered: TimeWindow,
    manual: &[ManualTrade],
    seed: u64,
    mut should_cancel: impl FnMut() -> bool,
) -> Result<ManualComparison, ManualError> {
    let (Some(first), Some(last)) = (
        manual.iter().map(|trade| trade.open).min(),
        manual.iter().map(|trade| trade.close).max(),
    ) else {
        return Err(ManualError::NoManualTrades);
    };
    let from = first.max(covered.start);
    let to = last.min(covered.end);

    let inside: Vec<&ManualTrade> = manual
        .iter()
        .filter(|trade| trade.open >= from && trade.close <= to)
        .collect();
    if inside.is_empty() {
        return Err(ManualError::OutsideCandles {
            manual_from: day(first),
            manual_to: day(last),
            candles_from: day(covered.start),
            candles_to: day(covered.end),
        });
    }

    let marks: Vec<TradeMark> = trades
        .iter()
        .map(|trade| TradeMark::from_trade(trade, notional, bar_ms))
        .collect();
    let strategy_in: Vec<&TradeMark> = marks
        .iter()
        .filter(|mark| mark.entry_time >= from && mark.exit_time <= to)
        .collect();
    let strategy_bps: Vec<f64> = strategy_in.iter().map(|mark| mark.net_bps).collect();
    let strategy_holds: Vec<u64> = strategy_in.iter().map(|mark| hold_ms(mark)).collect();

    let manual_bps: Vec<f64> = inside.iter().map(|trade| trade.net_bps).collect();
    let manual_holds: Vec<u64> = inside.iter().map(|trade| hold_ms_between(trade)).collect();

    let mut groups: [(Vec<f64>, Vec<u64>); 3] = Default::default();
    for trade in &inside {
        let held: Vec<&TradeMark> = marks
            .iter()
            .filter(|mark| holds_at(mark, bar_ms, trade.open))
            .collect();
        let group = if held.iter().any(|mark| mark.direction == trade.direction) {
            0
        } else if held.is_empty() {
            2
        } else {
            1
        };
        if let Some((bps, holds)) = groups.get_mut(group) {
            bps.push(trade.net_bps);
            holds.push(hold_ms_between(trade));
        }
    }
    let [same, opposite, flat] = groups;

    let manual_stats = side_stats(&manual_bps, &manual_holds);
    let strategy_stats = side_stats(&strategy_bps, &strategy_holds);
    let agreement = Agreement {
        same_direction: side_stats(&same.0, &same.1),
        opposite: side_stats(&opposite.0, &opposite.1),
        strategy_flat: side_stats(&flat.0, &flat.1),
    };

    let difference_bps = match (manual_stats.mean_bps, strategy_stats.mean_bps) {
        (Some(m), Some(s)) => Some(m - s),
        _ => None,
    };
    let difference_ci =
        if manual_bps.len() >= MIN_TRADES_FOR_CI && strategy_bps.len() >= MIN_TRADES_FOR_CI {
            Some(bootstrap_difference(
                &manual_bps,
                &strategy_bps,
                seed,
                &mut should_cancel,
            )?)
        } else {
            None
        };

    Ok(ManualComparison {
        strategy: strategy.to_owned(),
        from,
        to,
        left_out: manual.len() - inside.len(),
        manual: manual_stats,
        strategy_stats,
        agreement,
        difference_bps,
        difference_ci,
    })
}

impl ManualComparison {
    /// Plain-English summary for the person, stating that both sides are simulated.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!(
                "{} compared with your paper trades, {} to {}.",
                self.strategy,
                day(self.from),
                day(self.to)
            ),
            match self.left_out {
                0 => "All your closed trades in this market fall in that period.".to_owned(),
                n => format!("{n} of your closed trades fall outside the period this run is judged on and are left out."),
            },
            "Both sides are simulated. Your paper trades use the fees recorded by the paper account; the strategy uses the costs of this run.".to_owned(),
            side_line("Your paper trades", &self.manual),
            side_line(&format!("{} (strategy)", self.strategy), &self.strategy_stats),
            "When your trade opened, the strategy was:".to_owned(),
            side_line("  holding the same direction", &self.agreement.same_direction),
            side_line("  holding the opposite direction", &self.agreement.opposite),
            side_line("  flat", &self.agreement.strategy_flat),
        ];

        if let Some(difference) = self.difference_bps {
            let ci_text = match self.difference_ci {
                Some((low, high)) => format!(" (95% range {low:+.1} to {high:+.1})"),
                None => String::new(),
            };
            lines.push(format!(
                "Your trades minus the strategy: {difference:+.1} bps per trade{ci_text}."
            ));
        }

        lines.push(self.conclusion());
        lines
    }

    fn conclusion(&self) -> String {
        let (mine, theirs) = (self.manual.trades, self.strategy_stats.trades);
        if mine < MIN_TRADES_FOR_CI || theirs < MIN_TRADES_FOR_CI {
            return format!(
                "Conclusion: too few trades to tell. A comparison needs at least {MIN_TRADES_FOR_CI} trades on each side; there are {mine} of yours and {theirs} from the strategy."
            );
        }
        match (self.difference_bps, self.difference_ci) {
            (Some(_), Some((low, high))) if low <= 0.0 && high >= 0.0 => {
                "Conclusion: no clear difference between your trades and the strategy over this period.".to_owned()
            }
            (Some(difference), Some(_)) if difference > 0.0 => format!(
                "Conclusion: your trades did better by {difference:.1} bps per trade over this period."
            ),
            (Some(difference), Some(_)) => format!(
                "Conclusion: your trades did worse by {:.1} bps per trade over this period.",
                -difference
            ),
            _ => "Conclusion: too few trades to tell.".to_owned(),
        }
    }
}

fn side_line(label: &str, stats: &SideStats) -> String {
    if stats.trades == 0 {
        return format!("{label}: no trades.");
    }
    let mean = stats
        .mean_bps
        .map_or("n/a".to_owned(), |v| format!("{v:+.1}"));
    let median = stats
        .median_bps
        .map_or("n/a".to_owned(), |v| format!("{v:+.1}"));
    let hold = stats.median_hold_ms.map_or("n/a".to_owned(), |ms| {
        format!("{:.1} hours", ms as f64 / MS_PER_HOUR)
    });
    format!(
        "{label}: {} trades, {} winners, mean {mean} bps, median {median} bps, total {:+.1} bps, median hold {hold}.",
        stats.trades, stats.wins, stats.total_bps
    )
}

fn side_stats(bps: &[f64], holds_ms: &[u64]) -> SideStats {
    let total_bps: f64 = bps.iter().sum();
    let mut sorted_bps = bps.to_vec();
    sorted_bps.sort_by(f64::total_cmp);
    let mut sorted_holds = holds_ms.to_vec();
    sorted_holds.sort_unstable();
    SideStats {
        trades: bps.len(),
        wins: bps.iter().filter(|&&v| v > 0.0).count(),
        mean_bps: (!bps.is_empty()).then(|| total_bps / bps.len() as f64),
        median_bps: median_f64(&sorted_bps),
        total_bps,
        median_hold_ms: median_u64(&sorted_holds),
    }
}

fn median_f64(sorted: &[f64]) -> Option<f64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    Some((sorted.get((n - 1) / 2)? + sorted.get(n / 2)?) / 2.0)
}

fn median_u64(sorted: &[u64]) -> Option<u64> {
    let n = sorted.len();
    if n == 0 {
        return None;
    }
    let low = *sorted.get((n - 1) / 2)?;
    let high = *sorted.get(n / 2)?;
    Some(low + (high - low) / 2)
}

/// Milliseconds from entry to exit of a strategy trade.
fn hold_ms(mark: &TradeMark) -> u64 {
    mark.exit_time
        .as_u64()
        .saturating_sub(mark.entry_time.as_u64())
}

fn hold_ms_between(trade: &ManualTrade) -> u64 {
    trade.close.as_u64().saturating_sub(trade.open.as_u64())
}

/// Whether the strategy held a position at `at`. It is held from the entry fill
/// at the entry bar's open. A trade that left at its exit bar's open is not held
/// from that instant; any other trade is held through the exit bar's end.
fn holds_at(mark: &TradeMark, bar_ms: u64, at: UnixMs) -> bool {
    let end = if mark.exit_at_open {
        mark.exit_time.as_u64()
    } else {
        mark.exit_time.as_u64().saturating_add(bar_ms)
    };
    mark.entry_time <= at && at.as_u64() < end
}

fn bootstrap_difference(
    manual: &[f64],
    strategy: &[f64],
    seed: u64,
    should_cancel: &mut impl FnMut() -> bool,
) -> Result<(f64, f64), ManualError> {
    let mut rng = SplitMix64::new(seed);
    let mut differences = Vec::with_capacity(BOOTSTRAP_RESAMPLES);
    for b in 0..BOOTSTRAP_RESAMPLES {
        if b % CANCEL_STRIDE == 0 && should_cancel() {
            return Err(ManualError::Cancelled);
        }
        let m = resampled_mean(&mut rng, manual);
        let s = resampled_mean(&mut rng, strategy);
        differences.push(m - s);
    }
    differences.sort_by(f64::total_cmp);
    let tail = (1.0 - CI_LEVEL) / 2.0;
    Ok((
        quantile(&differences, tail),
        quantile(&differences, 1.0 - tail),
    ))
}

fn resampled_mean(rng: &mut SplitMix64, values: &[f64]) -> f64 {
    let n = values.len();
    let sum: f64 = (0..n)
        .map(|_| values.get(rng.gen_range_usize(n)).copied().unwrap_or(0.0))
        .sum();
    sum / n as f64
}

fn day(ms: UnixMs) -> String {
    ms.format_utc("%Y-%m-%d")
        .unwrap_or_else(|| ms.as_u64().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::PaperPositionSide;
    use exchange::adapter::Exchange;
    use exchange::{
        InstrumentId, TickerInfo,
        unit::{Price, Qty},
    };

    const BAR_MS: u64 = 60_000;
    const NOTIONAL: f64 = 10_000.0;

    fn instrument(exchange: Exchange, symbol: &str) -> InstrumentId {
        TickerInfo::new(Ticker::new(symbol, exchange), 0.1, 0.001, None).instrument_id()
    }

    fn btc_linear() -> Ticker {
        Ticker::new("BTCUSDT", Exchange::BinanceLinear)
    }

    fn episode(
        instrument: InstrumentId,
        side: PaperPositionSide,
        open_ms: u64,
        close_ms: Option<u64>,
        net_pnl_cents: i64,
    ) -> TradeEpisode {
        TradeEpisode {
            instrument,
            side,
            open_ledger_index: open_ms,
            open_time: UnixMs::from_millis(open_ms),
            close_time: close_ms.map(UnixMs::from_millis),
            entry_qty: Qty::from_f64(2.0),
            avg_entry_price: Price::from_f64(100.0),
            avg_exit_price: None,
            gross_pnl_cents: net_pnl_cents,
            fees_cents: 0,
            funding_cents: 0,
            net_pnl_cents,
            fill_count: 2,
            setup: None,
            strategy: None,
            ambiguity_flags: Vec::new(),
        }
    }

    fn manual(open: u64, close: u64, direction: TradeDirection, net_bps: f64) -> ManualTrade {
        ManualTrade {
            open: UnixMs::from_millis(open),
            close: UnixMs::from_millis(close),
            direction,
            net_bps,
        }
    }

    fn sim(
        entry: u64,
        exit: u64,
        direction: TradeDirection,
        net_pnl: f64,
        hold_bars: usize,
    ) -> SimulatedTrade {
        SimulatedTrade {
            entry_time: UnixMs::from_millis(entry),
            exit_time: UnixMs::from_millis(exit),
            direction,
            entry_price: 100.0,
            exit_price: 100.0,
            gross_pnl: net_pnl,
            cost: 0.0,
            net_pnl,
            hold_bars,
        }
    }

    fn window(start: u64, end: u64) -> TimeWindow {
        TimeWindow {
            start: UnixMs::from_millis(start),
            end: UnixMs::from_millis(end),
            bar_count: 40,
        }
    }

    fn never_cancel() -> bool {
        false
    }

    /// Strategy: long 600k..780k (held through exit bar), short 1.2M..1.32M
    /// (left at open), long 1.8M..1.98M (held through exit bar). Bps 100, -50, 20.
    fn example_strategy() -> Vec<SimulatedTrade> {
        vec![
            sim(600_000, 720_000, TradeDirection::Long, 100.0, 3),
            sim(1_200_000, 1_320_000, TradeDirection::Short, -50.0, 2),
            sim(1_800_000, 1_920_000, TradeDirection::Long, 20.0, 3),
        ]
    }

    /// Six manual trades, bps 30, -10, 40, 60, -20, 10, probing the hold rule.
    fn example_manual() -> Vec<ManualTrade> {
        vec![
            manual(600_000, 660_000, TradeDirection::Long, 30.0),
            manual(720_000, 900_000, TradeDirection::Short, -10.0),
            manual(780_000, 840_000, TradeDirection::Long, 40.0),
            manual(1_320_000, 1_380_000, TradeDirection::Short, 60.0),
            manual(1_250_000, 1_300_000, TradeDirection::Short, -20.0),
            manual(1_900_000, 1_950_000, TradeDirection::Long, 10.0),
        ]
    }

    fn compare_example(seed: u64) -> Result<ManualComparison, ManualError> {
        compare_with_manual(
            "Test strategy",
            &example_strategy(),
            BAR_MS,
            NOTIONAL,
            window(0, 2_400_000),
            &example_manual(),
            seed,
            never_cancel,
        )
    }

    #[test]
    fn hand_computed_example_matches() {
        let cmp = compare_example(7).expect("comparison");
        assert_eq!(cmp.from, UnixMs::from_millis(600_000));
        assert_eq!(cmp.to, UnixMs::from_millis(1_950_000));

        assert_eq!(cmp.left_out + cmp.manual.trades, example_manual().len());
        assert_eq!(cmp.manual.trades, 6);
        assert_eq!(cmp.manual.wins, 4);
        assert_eq!(cmp.manual.total_bps, 110.0);
        assert!((cmp.manual.mean_bps.expect("mean") - 110.0 / 6.0).abs() < 1e-9);
        assert_eq!(cmp.manual.median_bps, Some(20.0));
        assert_eq!(cmp.manual.median_hold_ms, Some(60_000));

        assert_eq!(cmp.strategy_stats.trades, 3);
        assert_eq!(cmp.strategy_stats.wins, 2);
        assert!((cmp.strategy_stats.mean_bps.expect("mean") - 70.0 / 3.0).abs() < 1e-9);
        assert_eq!(cmp.strategy_stats.median_bps, Some(20.0));
        assert_eq!(cmp.strategy_stats.median_hold_ms, Some(120_000));

        let same = &cmp.agreement.same_direction;
        assert_eq!((same.trades, same.wins), (3, 2));
        assert_eq!(same.total_bps, 20.0);
        assert_eq!(same.median_bps, Some(10.0));

        let opposite = &cmp.agreement.opposite;
        assert_eq!((opposite.trades, opposite.wins), (1, 0));
        assert_eq!(opposite.mean_bps, Some(-10.0));

        let flat = &cmp.agreement.strategy_flat;
        assert_eq!((flat.trades, flat.wins), (2, 2));
        assert_eq!(flat.mean_bps, Some(50.0));

        let difference = cmp.difference_bps.expect("difference");
        assert!((difference - (-5.0)).abs() < 1e-9);
        assert_eq!(cmp.difference_ci, None);
    }

    #[test]
    fn lines_state_simulation_fees_and_too_few_trades() {
        let text = compare_example(7).expect("comparison").lines().join("\n");
        assert!(text.contains("Both sides are simulated"));
        assert!(text.contains("recorded by the paper account"));
        assert!(text.contains("costs of this run"));
        assert!(text.contains("same direction: 3 trades"));
        assert!(text.contains("too few trades to tell"));
    }

    #[test]
    fn hold_rule_probes_entry_exit_and_exit_at_open() {
        // Long trade held through its exit bar (720k..780k): the manual short
        // opened at its exit instant 720k is opposite; at 780k the trade is flat.
        let cmp = compare_example(7).expect("comparison");
        assert_eq!(cmp.agreement.same_direction.trades, 3);
        assert_eq!(cmp.agreement.opposite.trades, 1);
        assert_eq!(cmp.agreement.strategy_flat.trades, 2);

        // Short trade left at its open (1.32M): a manual short opened at that
        // exact instant is flat, not the same direction.
        let cmp = compare_with_manual(
            "s",
            &example_strategy()[1..2],
            BAR_MS,
            NOTIONAL,
            window(0, 2_400_000),
            &[manual(1_320_000, 1_380_000, TradeDirection::Short, 5.0)],
            1,
            never_cancel,
        )
        .expect("comparison");
        assert_eq!(cmp.agreement.strategy_flat.trades, 1);
        assert_eq!(cmp.agreement.same_direction.trades, 0);

        // The same short opened one bar earlier (1.26M) is held.
        let cmp = compare_with_manual(
            "s",
            &example_strategy()[1..2],
            BAR_MS,
            NOTIONAL,
            window(0, 2_400_000),
            &[manual(1_260_000, 1_300_000, TradeDirection::Short, 5.0)],
            1,
            never_cancel,
        )
        .expect("comparison");
        assert_eq!(cmp.agreement.same_direction.trades, 1);
        assert_eq!(cmp.agreement.strategy_flat.trades, 0);
    }

    #[test]
    fn gap_between_strategy_trades_counts_as_flat() {
        let cmp = compare_with_manual(
            "s",
            &example_strategy(),
            BAR_MS,
            NOTIONAL,
            window(0, 2_400_000),
            &[manual(1_000_000, 1_100_000, TradeDirection::Long, 8.0)],
            1,
            never_cancel,
        )
        .expect("comparison");
        assert_eq!(cmp.agreement.strategy_flat.trades, 1);
        assert_eq!(cmp.agreement.same_direction.trades, 0);
        assert_eq!(cmp.agreement.opposite.trades, 0);
    }

    #[test]
    fn manual_trades_outside_candles_is_an_error_with_both_ranges() {
        let err = compare_with_manual(
            "s",
            &example_strategy(),
            BAR_MS,
            NOTIONAL,
            window(0, 100_000),
            &[manual(
                1_000_000_000,
                1_000_060_000,
                TradeDirection::Long,
                5.0,
            )],
            1,
            never_cancel,
        )
        .expect_err("outside candles");
        match &err {
            ManualError::OutsideCandles {
                manual_from,
                candles_to,
                ..
            } => {
                assert_eq!(manual_from, "1970-01-12");
                assert_eq!(candles_to, "1970-01-01");
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert!(err.to_string().contains("lie outside the period"));
        assert!(err.to_string().contains("update your candle files"));
    }

    #[test]
    fn no_manual_trades_is_an_error() {
        let err = compare_with_manual(
            "s",
            &example_strategy(),
            BAR_MS,
            NOTIONAL,
            window(0, 2_400_000),
            &[],
            1,
            never_cancel,
        );
        assert_eq!(err.expect_err("no trades"), ManualError::NoManualTrades);
    }

    #[test]
    fn manual_trades_filters_open_flat_wrong_market_and_keeps_any_venue() {
        let mut episodes = vec![
            episode(
                instrument(Exchange::BinanceLinear, "BTCUSDT"),
                PaperPositionSide::Long,
                1_000,
                Some(2_000),
                150,
            ),
            episode(
                instrument(Exchange::BybitLinear, "BTCUSDT"),
                PaperPositionSide::Short,
                500,
                Some(900),
                -50,
            ),
            episode(
                instrument(Exchange::BinanceLinear, "BTCUSDT"),
                PaperPositionSide::Long,
                3_000,
                None,
                10,
            ),
            episode(
                instrument(Exchange::BinanceSpot, "BTCUSDT"),
                PaperPositionSide::Long,
                4_000,
                Some(5_000),
                10,
            ),
            episode(
                instrument(Exchange::BinanceLinear, "ETHUSDT"),
                PaperPositionSide::Long,
                4_000,
                Some(5_000),
                10,
            ),
            episode(
                instrument(Exchange::BinanceLinear, "BTCUSDT"),
                PaperPositionSide::Flat,
                4_500,
                Some(5_000),
                10,
            ),
        ];
        let mut by_strategy = episodes[0].clone();
        by_strategy.strategy = Some("EmaTrendFollowing".to_string());
        episodes.push(by_strategy);
        let trades = manual_trades(&episodes, btc_linear());
        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0].open, UnixMs::from_millis(500));
        assert_eq!(trades[0].direction, TradeDirection::Short);
        assert_eq!(trades[1].open, UnixMs::from_millis(1_000));
        assert!((trades[1].net_bps - 75.0).abs() < 1e-9);
    }

    #[test]
    fn fewer_than_thirty_trades_gives_no_ci() {
        let cmp = compare_example(3).expect("comparison");
        assert!(cmp.difference_bps.is_some());
        assert!(cmp.difference_ci.is_none());
    }

    #[test]
    fn planted_difference_gives_ci_above_zero_and_is_deterministic() {
        let strategy: Vec<SimulatedTrade> = (0..40u64)
            .map(|i| {
                let entry = 1_000_000 + i * 200_000;
                let pnl = if i % 2 == 0 { 10.0 } else { -10.0 };
                sim(entry, entry + 120_000, TradeDirection::Long, pnl, 3)
            })
            .collect();
        let own: Vec<ManualTrade> = (0..40u64)
            .map(|i| {
                let open = 1_000_000 + i * 200_000;
                manual(
                    open,
                    open + 60_000,
                    TradeDirection::Long,
                    40.0 + (i % 5) as f64,
                )
            })
            .collect();
        let run = |cancel: fn() -> bool| {
            compare_with_manual(
                "planted",
                &strategy,
                BAR_MS,
                NOTIONAL,
                window(0, 10_000_000),
                &own,
                11,
                cancel,
            )
        };
        let first = run(never_cancel).expect("comparison");
        let second = run(never_cancel).expect("comparison");
        assert_eq!(first, second);

        let (low, high) = first.difference_ci.expect("ci");
        let point = first.difference_bps.expect("difference");
        assert!(low > 0.0);
        assert!(low <= point && point <= high);
        assert!(first.lines().join("\n").contains("did better"));
    }

    #[test]
    fn cancelled_bootstrap_returns_cancelled() {
        let strategy: Vec<SimulatedTrade> = (0..30u64)
            .map(|i| {
                sim(
                    1_000_000 + i * 200_000,
                    1_120_000 + i * 200_000,
                    TradeDirection::Long,
                    5.0,
                    3,
                )
            })
            .collect();
        let manual_trades: Vec<ManualTrade> = (0..30u64)
            .map(|i| {
                manual(
                    1_000_000 + i * 200_000,
                    1_120_000 + i * 200_000,
                    TradeDirection::Long,
                    9.0,
                )
            })
            .collect();
        let err = compare_with_manual(
            "s",
            &strategy,
            BAR_MS,
            NOTIONAL,
            window(0, 10_000_000),
            &manual_trades,
            1,
            || true,
        );
        assert_eq!(err.expect_err("cancelled"), ManualError::Cancelled);
    }

    #[test]
    fn median_helpers_handle_even_odd_and_empty() {
        assert_eq!(median_f64(&[]), None);
        assert_eq!(median_f64(&[1.0, 2.0, 9.0]), Some(2.0));
        assert_eq!(median_f64(&[1.0, 2.0, 3.0, 10.0]), Some(2.5));
        assert_eq!(median_u64(&[]), None);
        assert_eq!(median_u64(&[10, 20]), Some(15));
    }
}
