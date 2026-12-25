//! Holdout trades of one research row, ready to draw on a candlestick chart.
//!
//! The marks are simulated on past candles. They are never real fills, and
//! they are never saved with a layout.

use super::dataset_io::expectancy_bps;
use super::signals::LookaheadStatus;
use super::workbench::LabRun;
use super::{SimulatedTrade, TradeDirection};
use exchange::adapter::{MarketKind, Venue};
use exchange::{Ticker, Timeframe, UnixMs};

/// One holdout trade. Fill times and prices follow `SimulatedTrade`: the entry
/// fills at the open of the entry bar, and times are bar open times.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TradeMark {
    pub entry_time: UnixMs,
    pub entry_price: f64,
    pub exit_time: UnixMs,
    pub exit_price: f64,
    /// The position was closed at the open of its exit bar, so that bar was not held.
    pub exit_at_open: bool,
    pub direction: TradeDirection,
    /// Net of fees and slippage, in basis points of the position size.
    pub net_bps: f64,
}

/// The holdout trades of one row of a finished run, sorted by entry time.
#[derive(Debug, Clone, PartialEq)]
pub struct TradeMarks {
    pub strategy: String,
    /// Exchange symbol, such as `BTCUSDT`.
    pub symbol: String,
    pub market: MarketKind,
    /// Venue the candles came from.
    pub venue: Venue,
    pub timeframe: Timeframe,
    pub looks_ahead: bool,
    pub marks: Vec<TradeMark>,
    /// The longest trade, so a window query can find trades that began before it.
    longest_ms: u64,
}

impl TradeMark {
    pub(super) fn from_trade(trade: &SimulatedTrade, notional: f64, bar_ms: u64) -> Self {
        let (entry, exit) = (trade.entry_time.as_u64(), trade.exit_time.as_u64());
        // Same rule as `left_at_open` in the lab: a trade left at its open was
        // held for one bar fewer than the bars between its entry and exit.
        let spanned = exit.saturating_sub(entry);
        let exit_at_open = bar_ms > 0
            && exit > entry
            && spanned % bar_ms == 0
            && spanned / bar_ms == trade.hold_bars as u64;
        Self {
            entry_time: trade.entry_time,
            entry_price: trade.entry_price,
            exit_time: trade.exit_time,
            exit_price: trade.exit_price,
            exit_at_open,
            direction: trade.direction,
            net_bps: expectancy_bps(trade.net_pnl, notional),
        }
    }
}

impl TradeMarks {
    /// Marks for one row of `run`. Rows `0..candidates.len()` are the built-in
    /// strategies; the rows after them are the Python exports, in order.
    /// Returns `None` when the row does not exist.
    pub fn from_row(run: &LabRun, row: usize) -> Option<Self> {
        let row_data = run.rows.get(row)?;
        let built_in = run.report.candidates.len();
        let (trades, looks_ahead) = if row < built_in {
            let candidate = run.report.candidates.get(row)?;
            (&candidate.holdout_metrics.trades, false)
        } else {
            let signal = run.python.get(row - built_in)?;
            (
                &signal.holdout.holdout.trades,
                signal.holdout.lookahead == LookaheadStatus::Biased,
            )
        };

        let config = &run.report.run_config;
        let instrument = config.instrument;
        let bar_ms = config.timeframe.to_milliseconds();
        let marks: Vec<TradeMark> = trades
            .iter()
            .map(|trade| TradeMark::from_trade(trade, config.position_notional, bar_ms))
            .collect();
        Some(Self::new(
            row_data.label.clone(),
            instrument.ticker.as_str(),
            instrument.market_kind,
            instrument.venue,
            config.timeframe,
            looks_ahead,
            marks,
        ))
    }

    /// Marks from any source. They are sorted by entry time here.
    pub fn new(
        strategy: String,
        symbol: &str,
        market: MarketKind,
        venue: Venue,
        timeframe: Timeframe,
        looks_ahead: bool,
        mut marks: Vec<TradeMark>,
    ) -> Self {
        marks.sort_by_key(|mark| mark.entry_time);
        let longest_ms = marks
            .iter()
            .map(|mark| {
                mark.exit_time
                    .as_u64()
                    .saturating_sub(mark.entry_time.as_u64())
            })
            .max()
            .unwrap_or(0);
        Self {
            strategy,
            symbol: symbol.to_owned(),
            market,
            venue,
            timeframe,
            looks_ahead,
            marks,
            longest_ms,
        }
    }

    /// Whether these marks belong on a chart of `ticker` at `timeframe`.
    /// The venue is not compared: the candles may come from another exchange,
    /// which the caller names in the text.
    pub fn matches(&self, ticker: Ticker, timeframe: Timeframe) -> bool {
        ticker.as_str() == self.symbol
            && ticker.market_type() == self.market
            && timeframe == self.timeframe
    }

    /// Marks that could intersect `from..=to`, found by binary search. A mark
    /// starts no earlier than `from - longest trade` when it reaches `from`, so
    /// the slice may still hold marks that ended before `from`; callers skip those
    /// by their exit time.
    pub fn candidates_between(&self, from: UnixMs, to: UnixMs) -> &[TradeMark] {
        let earliest = from.as_u64().saturating_sub(self.longest_ms);
        let start = self
            .marks
            .partition_point(|mark| mark.entry_time.as_u64() < earliest);
        let end = self
            .marks
            .partition_point(|mark| mark.entry_time.as_u64() <= to.as_u64());
        &self.marks[start.min(end)..end]
    }

    /// Entry time of the first trade and exit time of the last one.
    pub fn date_range(&self) -> Option<(UnixMs, UnixMs)> {
        let first = self.marks.first()?.entry_time;
        let last = self.marks.iter().map(|mark| mark.exit_time).max()?;
        Some((first, last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::research::workbench::tests::shared;
    use exchange::adapter::Exchange;

    fn holdout_trades(run: &LabRun, row: usize) -> Vec<SimulatedTrade> {
        let built_in = run.report.candidates.len();
        if row < built_in {
            run.report.candidates[row].holdout_metrics.trades.clone()
        } else {
            run.python[row - built_in].holdout.holdout.trades.clone()
        }
    }

    fn row_index(run: &LabRun, needle: &str) -> usize {
        run.rows
            .iter()
            .position(|row| row.label.contains(needle))
            .expect("row")
    }

    fn mark(entry: u64, exit: u64) -> TradeMark {
        TradeMark {
            entry_time: UnixMs::new(entry),
            entry_price: 100.0,
            exit_time: UnixMs::new(exit),
            exit_price: 101.0,
            exit_at_open: false,
            direction: TradeDirection::Long,
            net_bps: 5.0,
        }
    }

    fn marks_of(list: Vec<TradeMark>) -> TradeMarks {
        TradeMarks::new(
            "test".to_owned(),
            "BTCUSDT",
            MarketKind::LinearPerps,
            Venue::Binance,
            Timeframe::H1,
            false,
            list,
        )
    }

    /// Marks the chart would paint for `from..=to`: the candidates that also end inside or after it.
    fn visible(marks: &TradeMarks, from: u64, to: u64) -> Vec<u64> {
        marks
            .candidates_between(UnixMs::new(from), UnixMs::new(to))
            .iter()
            .filter(|m| m.exit_time.as_u64() >= from)
            .map(|m| m.entry_time.as_u64())
            .collect()
    }

    #[test]
    fn marks_from_a_run_match_the_holdout_trades_of_every_row() {
        let (run, _) = shared();
        assert!(run.rows.iter().any(|row| row.trades > 0));
        for (index, row) in run.rows.iter().enumerate() {
            let marks = TradeMarks::from_row(run, index).expect("row has marks");
            let trades = holdout_trades(run, index);
            assert_eq!(marks.marks.len(), row.trades, "{}", row.label);
            assert_eq!(marks.strategy, row.label);
            assert_eq!(marks.symbol, "BTCUSDT");
            assert_eq!(marks.venue, Venue::Binance);
            assert_eq!(marks.market, MarketKind::LinearPerps);

            let mut expected = trades.clone();
            expected.sort_by_key(|t| t.entry_time);
            for (mark, trade) in marks.marks.iter().zip(&expected) {
                assert_eq!(mark.entry_time, trade.entry_time);
                assert_eq!(mark.exit_time, trade.exit_time);
                assert_eq!(mark.entry_price, trade.entry_price);
                assert_eq!(mark.exit_price, trade.exit_price);
                assert_eq!(mark.direction, trade.direction);
            }
        }
        let leaky = TradeMarks::from_row(run, row_index(run, "PlantedLeaky")).expect("row");
        assert!(leaky.looks_ahead);
        let clean = TradeMarks::from_row(run, row_index(run, "Planted|Edge")).expect("row");
        assert!(!clean.looks_ahead);
        assert!(TradeMarks::from_row(run, run.rows.len()).is_none());
    }

    #[test]
    fn marks_only_match_the_symbol_market_and_timeframe_of_their_run() {
        let (run, _) = shared();
        let marks = TradeMarks::from_row(run, 0).expect("row");
        let perp = Ticker::new("BTCUSDT", Exchange::BinanceLinear);
        assert!(marks.matches(perp, Timeframe::H1));
        assert!(!marks.matches(
            Ticker::new("ETHUSDT", Exchange::BinanceLinear),
            Timeframe::H1
        ));
        assert!(!marks.matches(Ticker::new("BTCUSDT", Exchange::BinanceSpot), Timeframe::H1));
        assert!(!marks.matches(perp, Timeframe::M1));
        // Another venue with the same symbol and market is allowed.
        assert!(marks.matches(Ticker::new("BTCUSDT", Exchange::BybitLinear), Timeframe::H1));
    }

    #[test]
    fn window_keeps_trades_that_start_before_and_end_after_it() {
        // 0..10 ends before the window, 5..30 spans it, 40..50 starts after it.
        let marks = marks_of(vec![mark(0, 10), mark(5, 30), mark(40, 50), mark(100, 110)]);
        assert_eq!(visible(&marks, 12, 20), vec![5]);
        assert_eq!(visible(&marks, 20, 45), vec![5, 40]);
        assert!(visible(&marks, 200, 300).is_empty());
        assert_eq!(visible(&marks, 0, 1000), vec![0, 5, 40, 100]);
    }

    #[test]
    fn exit_at_open_follows_the_lab_rule_for_held_bars() {
        let hour: u64 = 3_600_000;
        let trade = |hold_bars| SimulatedTrade {
            entry_time: UnixMs::new(0),
            exit_time: UnixMs::new(3 * hour),
            direction: TradeDirection::Short,
            entry_price: 100.0,
            exit_price: 99.0,
            gross_pnl: 10.0,
            cost: 2.0,
            net_pnl: 8.0,
            hold_bars,
        };
        assert!(TradeMark::from_trade(&trade(3), 10_000.0, hour).exit_at_open);
        assert!(!TradeMark::from_trade(&trade(4), 10_000.0, hour).exit_at_open);
        let mark = TradeMark::from_trade(&trade(4), 10_000.0, hour);
        assert_eq!(mark.net_bps, 8.0);
        assert_eq!(mark.direction, TradeDirection::Short);
    }
}
