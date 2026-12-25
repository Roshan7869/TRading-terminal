//! Chart snapshots of closed paper trades.
//!
//! When a trade closes, the candles around it are cut from an open time-based
//! chart of the same instrument and data source as the account, so the journal
//! can show the chart as it was. Live-account snapshots are also saved to
//! `paper-snapshots/` beside the journal; practice accounts keep them in memory.

use super::{Dashboard, Message as DashboardMessage, pane};
use crate::style;
use data::chart::Basis;
use data::chart::kline::series::KlineSeries;
use data::journal::TradeEpisode;
use data::trade_snapshot::{BARS_AFTER_EXIT, TradeSnapshot};
use iced::{
    Color, Element, Length, Point, Rectangle, Renderer, Size, Theme, mouse,
    widget::{canvas, column, text},
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Snapshots kept in memory; the oldest is dropped first.
const MAX_SNAPSHOTS: usize = 64;
const SNAPSHOT_DIR_NAME: &str = "paper-snapshots";
/// How often trades still waiting for their last bars are looked at again.
const RECHECK_EVERY: Duration = Duration::from_secs(10);
/// Looks without a usable chart before a trade is given up: five minutes, so
/// a chart that is still loading or was just changed is not taken as closed.
const MAX_MISSES: u32 = 30;
const CHART_HEIGHT: f32 = 160.0;
const DASH: [f32; 2] = [4.0, 3.0];

/// Snapshot bookkeeping kept in the paper desk.
#[derive(Debug, Default)]
pub(super) struct SnapshotState {
    /// Ledger length at the last look; `None` before the first one.
    seen_entries: Option<usize>,
    /// Closed episodes already handled: captured, or closed before the session loaded.
    handled: BTreeSet<u64>,
    memory: BTreeMap<u64, TradeSnapshot>,
    order: VecDeque<u64>,
    waiting: Vec<Waiting>,
    next_recheck: Option<Instant>,
    selected: Option<SelectedChart>,
}

/// A closed trade whose snapshot is missing or lacks bars after the exit.
#[derive(Debug)]
struct Waiting {
    episode: TradeEpisode,
    /// Timeframe of the chart first captured; only that one may add bars.
    timeframe_ms: Option<u64>,
    misses: u32,
}

/// The chart shown under the selected journal trade.
#[derive(Debug)]
pub(super) struct SelectedChart {
    index: u64,
    view: ChartView,
}

#[derive(Debug)]
enum ChartView {
    Missing,
    Failed(String),
    Ready(Arc<TradeChart>),
}

/// One candle in chart fractions: `x` runs left to right and `high`, `low`,
/// `body_top` and `body_bottom` run from the bottom (0) to the top (1).
#[derive(Debug, Clone, Copy)]
struct Candle {
    x: f32,
    high: f32,
    low: f32,
    body_top: f32,
    body_bottom: f32,
    up: bool,
}

/// A snapshot prepared for drawing. Geometry is computed once here, in
/// chart fractions, so drawing only scales it to the canvas.
#[derive(Debug)]
struct TradeChart {
    candles: Vec<Candle>,
    entry_level: f32,
    exit_level: Option<f32>,
    entry_x: Option<f32>,
    exit_x: Option<f32>,
    caption: String,
}

impl TradeChart {
    fn new(snapshot: &TradeSnapshot, episode: &TradeEpisode) -> Self {
        let closed = episode.is_closed();
        let exit = episode.avg_exit_price.filter(|_| closed);
        let bars = snapshot.bars.as_slice();
        let prices = bars
            .iter()
            .flat_map(|bar| [bar.low, bar.high])
            .chain([Some(episode.avg_entry_price), exit].into_iter().flatten());
        let (low, high) = prices.fold((i64::MAX, i64::MIN), |(lo, hi), p| {
            (lo.min(p.units), hi.max(p.units))
        });
        let span = (high - low).max(1) as f32;
        let level = |units: i64| (units - low) as f32 / span;
        let count = bars.len().max(1) as f32;
        let x_of = |index: usize| (index as f32 + 0.5) / count;

        let candles = bars
            .iter()
            .enumerate()
            .map(|(i, bar)| Candle {
                x: x_of(i),
                high: level(bar.high.units),
                low: level(bar.low.units),
                body_top: level(bar.open.units.max(bar.close.units)),
                body_bottom: level(bar.open.units.min(bar.close.units)),
                up: bar.close >= bar.open,
            })
            .collect();
        let exit_bar = episode
            .close_time
            .filter(|_| closed)
            .and_then(|closed_at| snapshot.bar_index_at(closed_at));
        Self {
            candles,
            entry_level: level(episode.avg_entry_price.units),
            exit_level: exit.map(|price| level(price.units)),
            entry_x: snapshot.bar_index_at(episode.open_time).map(x_of),
            exit_x: exit_bar.map(x_of),
            caption: caption(snapshot, closed),
        }
    }

    fn paint(&self, frame: &mut canvas::Frame, size: Size, colors: Colors) {
        let pad = 6.0_f32;
        let (width, height) = (size.width, size.height);
        let y = |level: f32| pad + (height - 2.0 * pad) * (1.0 - level);
        let body = (width / self.candles.len() as f32 * 0.7).clamp(1.0, 12.0);

        for candle in &self.candles {
            let color = if candle.up { colors.up } else { colors.down };
            let cx = candle.x * width;
            let mut wick = canvas::path::Builder::new();
            wick.move_to(Point::new(cx, y(candle.high)));
            wick.line_to(Point::new(cx, y(candle.low)));
            frame.stroke(
                &wick.build(),
                canvas::Stroke::default().with_color(color).with_width(1.0),
            );
            let top = y(candle.body_top);
            let bottom = y(candle.body_bottom);
            frame.fill_rectangle(
                Point::new(cx - body / 2.0, top),
                Size::new(body, (bottom - top).max(1.0)),
                color,
            );
        }

        dash_line(frame, width, y(self.entry_level), colors.entry);
        if let Some(level) = self.exit_level {
            dash_line(frame, width, y(level), colors.exit);
        }
        if let Some(x) = self.entry_x {
            let dot = canvas::Path::circle(Point::new(x * width, y(self.entry_level)), 3.5);
            frame.fill(&dot, colors.entry);
        }
        if let (Some(x), Some(level)) = (self.exit_x, self.exit_level) {
            let dot = canvas::Path::circle(Point::new(x * width, y(level)), 3.5);
            frame.fill(&dot, colors.exit);
        }
    }
}

#[derive(Clone, Copy)]
struct Colors {
    up: Color,
    down: Color,
    entry: Color,
    exit: Color,
}

fn dash_line(frame: &mut canvas::Frame, width: f32, y: f32, color: Color) {
    let mut line = canvas::path::Builder::new();
    line.move_to(Point::new(0.0, y));
    line.line_to(Point::new(width, y));
    let stroke = canvas::Stroke {
        line_dash: canvas::LineDash {
            segments: &DASH,
            offset: 0,
        },
        ..canvas::Stroke::default().with_color(color).with_width(1.0)
    };
    frame.stroke(&line.build(), stroke);
}

fn timeframe_label(ms: u64) -> String {
    match ms {
        m if m % 86_400_000 == 0 => format!("{}d", m / 86_400_000),
        m if m % 3_600_000 == 0 => format!("{}h", m / 3_600_000),
        m if m % 60_000 == 0 => format!("{}m", m / 60_000),
        m if m % 1_000 == 0 => format!("{}s", m / 1_000),
        m => format!("{m}ms"),
    }
}

fn caption(snapshot: &TradeSnapshot, closed: bool) -> String {
    let frame = timeframe_label(snapshot.timeframe_ms);
    if !closed {
        return format!("{frame} chart of this open trade, from the live chart (not saved)");
    }
    if snapshot.is_complete() {
        format!("{frame} chart around this trade. Dashed lines: entry and exit prices")
    } else {
        format!(
            "{frame} chart around this trade, with {} of {BARS_AFTER_EXIT} bars after the exit so far",
            snapshot.after_close_bars
        )
    }
}

/// Equity-style canvas for one selected trade's chart.
struct TradeChartProgram(Arc<TradeChart>);

impl<M> canvas::Program<M> for TradeChartProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let chart = &self.0;
        if chart.candles.is_empty() || bounds.width <= 0.0 || bounds.height <= 0.0 {
            return Vec::new();
        }
        let palette = theme.extended_palette();
        let colors = Colors {
            up: palette.success.base.color,
            down: palette.danger.base.color,
            entry: palette.primary.strong.color,
            exit: palette.warning.base.color,
        };
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        chart.paint(&mut frame, bounds.size(), colors);
        vec![frame.into_geometry()]
    }
}

impl Dashboard {
    /// Folder for live-account snapshots; `None` for practice accounts, which
    /// keep snapshots in memory only.
    pub(super) fn trade_snapshot_dir(&self) -> Option<PathBuf> {
        if !self.paper.is_live_account() {
            return None;
        }
        Some(self.paper.journal_path()?.with_file_name(SNAPSHOT_DIR_NAME))
    }

    /// Called about once a second. Does nothing unless the ledger changed or a
    /// waiting trade is due for another look. Closed trades that were already
    /// closed at the first look are not captured.
    pub(super) fn update_trade_snapshots(&mut self, now: Instant, dir: Option<&Path>) {
        let Some(entries) = self
            .paper
            .engine()
            .map(|engine| engine.ledger().entries.len())
        else {
            return;
        };
        let ledger_changed = self.paper.desk.snapshots.seen_entries != Some(entries);
        let recheck_due = !self.paper.desk.snapshots.waiting.is_empty()
            && self
                .paper
                .desk
                .snapshots
                .next_recheck
                .is_some_and(|due| now >= due);
        if !ledger_changed && !recheck_due {
            return;
        }

        if recheck_due {
            let waiting = std::mem::take(&mut self.paper.desk.snapshots.waiting);
            for trade in waiting {
                self.look_at_trade(trade, dir);
            }
            let state = &mut self.paper.desk.snapshots;
            state.next_recheck = (!state.waiting.is_empty()).then(|| now + RECHECK_EVERY);
        }

        if ledger_changed {
            let first_look = self.paper.desk.snapshots.seen_entries.is_none();
            self.paper.desk.snapshots.seen_entries = Some(entries);
            let Ok(cache) = self.desk_journal() else {
                return;
            };
            let fresh: Vec<TradeEpisode> = cache
                .episodes
                .iter()
                .filter(|e| e.is_closed())
                .filter(|e| {
                    !self
                        .paper
                        .desk
                        .snapshots
                        .handled
                        .contains(&e.open_ledger_index)
                })
                .cloned()
                .collect();
            if first_look {
                self.paper
                    .desk
                    .snapshots
                    .handled
                    .extend(fresh.iter().map(|e| e.open_ledger_index));
                return;
            }
            for episode in fresh {
                self.paper
                    .desk
                    .snapshots
                    .handled
                    .insert(episode.open_ledger_index);
                self.look_at_trade(
                    Waiting {
                        episode,
                        timeframe_ms: None,
                        misses: 0,
                    },
                    dir,
                );
            }
            let state = &mut self.paper.desk.snapshots;
            if !state.waiting.is_empty() {
                state.next_recheck.get_or_insert(now + RECHECK_EVERY);
            }
        }
    }

    /// Captures a closed trade, or extends its snapshot from a chart of the
    /// same timeframe, and keeps waiting while bars after the exit are missing.
    fn look_at_trade(&mut self, mut trade: Waiting, dir: Option<&Path>) {
        let index = trade.episode.open_ledger_index;
        let known = self.paper.desk.snapshots.memory.get(&index);
        let captured = self
            .capture_trade(&trade.episode, trade.timeframe_ms)
            .filter(|(_, new)| known.is_none_or(|old| new.extends(old)));
        let Some((timeframe_ms, snapshot)) = captured else {
            trade.misses += 1;
            if trade.misses < MAX_MISSES {
                self.paper.desk.snapshots.waiting.push(trade);
            }
            return;
        };
        trade.misses = 0;
        trade.timeframe_ms = Some(timeframe_ms);
        let complete = snapshot.is_complete();
        if known.is_none_or(|old| old.after_close_bars < snapshot.after_close_bars) {
            self.keep_snapshot(snapshot, dir);
        }
        if !complete {
            self.paper.desk.snapshots.waiting.push(trade);
        }
    }

    /// Cuts the snapshot for `episode` from the open charts: the smallest
    /// time-based timeframe whose bars cover the entry wins, or `only` that
    /// timeframe. Returns the chart's timeframe too.
    fn capture_trade(
        &self,
        episode: &TradeEpisode,
        only: Option<u64>,
    ) -> Option<(u64, TradeSnapshot)> {
        let live = self.paper.is_live_account();
        let replay = self.replay_session().is_active();
        let mut candidates: Vec<(u64, &KlineSeries)> = Vec::new();
        for state in self.iter_all_pane_states() {
            let feed = state.feed_source();
            let same_source = if live {
                feed.is_live_mode()
            } else if replay {
                feed.is_replay()
            } else {
                feed.is_demo()
            };
            if !same_source {
                continue;
            }
            let pane::Content::Kline {
                chart: Some(chart), ..
            } = &state.content
            else {
                continue;
            };
            let Basis::Time(timeframe) = chart.basis() else {
                continue;
            };
            if chart.base_ticker_info().instrument_id() != episode.instrument {
                continue;
            }
            if let Some(series) = chart
                .series()
                .iter()
                .find(|s| s.ticker_info.instrument_id() == episode.instrument)
            {
                candidates.push((timeframe.to_milliseconds(), series));
            }
        }
        candidates.retain(|(ms, _)| only.is_none_or(|only| *ms == only));
        candidates.sort_by_key(|(ms, _)| *ms);
        candidates.into_iter().find_map(|(ms, series)| {
            TradeSnapshot::capture(episode, ms, series.points().map(|point| *point.kline))
                .map(|snapshot| (ms, snapshot))
        })
    }

    /// Keeps a snapshot in memory (bounded) and, for the live account, saves
    /// it on a background thread.
    fn keep_snapshot(&mut self, snapshot: TradeSnapshot, dir: Option<&Path>) {
        let state = &mut self.paper.desk.snapshots;
        let key = snapshot.open_ledger_index;
        if state.memory.insert(key, snapshot.clone()).is_none() {
            state.order.push_back(key);
            while state.order.len() > MAX_SNAPSHOTS {
                if let Some(oldest) = state.order.pop_front() {
                    state.memory.remove(&oldest);
                }
            }
        }
        let Some(dir) = dir else {
            return;
        };
        let dir = dir.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("paper-snapshot-save".to_owned())
            .spawn(move || {
                if let Err(err) = snapshot.save(&dir) {
                    log::error!("Trade snapshot not saved: {err}");
                }
            });
        if let Err(err) = spawned {
            log::error!("Trade snapshot not saved: {err}");
        }
    }

    /// Shows the chart of the trade just selected in the journal. A closed
    /// trade reads from memory or, for the live account, from disk; an open
    /// trade is cut from the live chart and not saved.
    pub(super) fn select_trade_chart(&mut self, index: u64, dir: Option<&Path>) {
        let Ok(cache) = self.desk_journal() else {
            return;
        };
        let Some(episode) = cache
            .episodes
            .iter()
            .find(|e| e.open_ledger_index == index)
            .cloned()
        else {
            return;
        };
        let view = if !episode.is_closed() {
            match self.capture_trade(&episode, None) {
                Some((_, snapshot)) => {
                    ChartView::Ready(Arc::new(TradeChart::new(&snapshot, &episode)))
                }
                None => ChartView::Missing,
            }
        } else {
            let in_memory = self
                .paper
                .desk
                .snapshots
                .memory
                .get(&index)
                .filter(|s| s.matches(&episode))
                .cloned();
            let loaded = match (in_memory, dir) {
                (Some(snapshot), _) => Ok(Some(snapshot)),
                (None, Some(dir)) => TradeSnapshot::load(dir, &episode),
                (None, None) => Ok(None),
            };
            match loaded {
                Ok(Some(snapshot)) => {
                    ChartView::Ready(Arc::new(TradeChart::new(&snapshot, &episode)))
                }
                Ok(None) => ChartView::Missing,
                Err(err) => ChartView::Failed(err),
            }
        };
        self.paper.desk.snapshots.selected = Some(SelectedChart { index, view });
    }

    /// Chart under the details of the trade at `index`, if it is the selected one.
    pub(super) fn trade_chart_view(&self, index: u64) -> Element<'_, DashboardMessage> {
        let Some(selected) = self
            .paper
            .desk
            .snapshots
            .selected
            .as_ref()
            .filter(|selected| selected.index == index)
        else {
            return column![].into();
        };
        match &selected.view {
            ChartView::Missing => text("No chart was open for this trade.")
                .size(style::text_size::SMALL)
                .into(),
            ChartView::Failed(err) => text(format!("Chart snapshot could not be loaded: {err}"))
                .size(style::text_size::SMALL)
                .into(),
            ChartView::Ready(chart) => column![
                canvas(TradeChartProgram(Arc::clone(chart)))
                    .width(Length::Fill)
                    .height(Length::Fixed(CHART_HEIGHT)),
                text(chart.caption.clone()).size(style::text_size::TINY),
            ]
            .spacing(4)
            .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::orders::TicketOrderKind;
    use super::*;
    use data::paper::{PaperMarketQuote, PaperOrderSide, PaperPositionSide};
    use exchange::{
        InstrumentId, Ticker, TickerInfo, UnixMs,
        adapter::Exchange,
        unit::{Price, Qty},
    };

    fn btc() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn episode(open_ms: u64, close_ms: Option<u64>) -> TradeEpisode {
        TradeEpisode {
            instrument: btc().instrument_id(),
            side: PaperPositionSide::Long,
            open_ledger_index: 3,
            open_time: UnixMs::new(open_ms),
            close_time: close_ms.map(UnixMs::new),
            entry_qty: Qty::from_units(100_000_000),
            avg_entry_price: Price::from_units(640_000_000_000),
            avg_exit_price: close_ms.map(|_| Price::from_units(641_000_000_000)),
            gross_pnl_cents: 0,
            fees_cents: 0,
            funding_cents: 0,
            net_pnl_cents: 0,
            fill_count: 2,
            setup: None,
            ambiguity_flags: Vec::new(),
            strategy: None,
        }
    }

    fn snapshot_of(index: u64) -> TradeSnapshot {
        TradeSnapshot {
            schema_version: data::trade_snapshot::SCHEMA_VERSION,
            open_ledger_index: index,
            opened: UnixMs::new(index),
            closed: None,
            timeframe_ms: 60_000,
            after_close_bars: 0,
            bars: Vec::new(),
        }
    }

    fn demo_ticker(dash: &Dashboard) -> TickerInfo {
        dash.panes
            .iter()
            .find_map(|(_, state)| match &state.content {
                pane::Content::Kline {
                    chart: Some(chart), ..
                } => Some(chart.base_ticker_info()),
                _ => None,
            })
            .expect("DEMO chart")
    }

    #[test]
    fn closed_trade_on_a_demo_chart_gets_a_snapshot() {
        let mut dash = Dashboard::demo();
        let ticker = demo_ticker(&dash);
        let instrument: InstrumentId = ticker.instrument_id();
        dash.start_paper_session().expect("paper session");
        let open_at = dash.paper.engine().expect("engine").clock();
        let close_at = UnixMs::from_millis(open_at.as_u64() + 60_000);
        // The first look at the session: its empty ledger has nothing to skip.
        dash.update_trade_snapshots(Instant::now(), None);

        let quote = |at| {
            PaperMarketQuote::mid_or_mark(
                instrument,
                at,
                Price::from_f64(63_990.0),
                Price::from_f64(64_010.0),
            )
        };
        dash.paper
            .on_market_quote(quote(open_at), None, None)
            .expect("quote");
        dash.paper.set_ticket_ticker(Some(ticker));
        dash.paper.set_side(PaperOrderSide::Buy);
        dash.paper.set_kind(TicketOrderKind::Market);
        dash.paper.set_qty_input("0.5".to_owned());
        dash.submit_paper_ticket().expect("buy");
        dash.paper
            .on_market_quote(quote(close_at), None, None)
            .expect("quote");
        dash.paper
            .engine_mut()
            .expect("engine")
            .close_position(instrument, close_at, None)
            .expect("close");

        dash.update_trade_snapshots(Instant::now(), None);

        let snapshot = {
            let state = &dash.paper.desk.snapshots;
            assert_eq!(state.memory.len(), 1, "one closed trade, one snapshot");
            state.memory.values().next().expect("snapshot").clone()
        };
        assert!(!snapshot.bars.is_empty());
        assert!(
            snapshot.bar_index_at(open_at).is_some(),
            "entry bar is marked"
        );

        // Selecting the trade reads it back from disk once memory has let go of it.
        let index = snapshot.open_ledger_index;
        let dir = std::env::temp_dir().join(format!("trade-snapshot-app-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        snapshot.save(&dir).expect("save");
        dash.paper.desk.snapshots.memory.clear();
        dash.select_trade_chart(index, Some(&dir));
        assert!(matches!(
            dash.paper.desk.snapshots.selected.as_ref().map(|s| &s.view),
            Some(ChartView::Ready(_))
        ));

        std::fs::write(dir.join(snapshot.file_name()), b"{").expect("corrupt");
        dash.select_trade_chart(index, Some(&dir));
        assert!(matches!(
            dash.paper.desk.snapshots.selected.as_ref().map(|s| &s.view),
            Some(ChartView::Failed(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_trade_without_a_usable_chart_is_retried_then_given_up() {
        let mut dash = Dashboard::blank();
        let mut good = snapshot_of(3);
        good.after_close_bars = 5;
        dash.keep_snapshot(good.clone(), None);
        dash.look_at_trade(
            Waiting {
                episode: episode(60_000 * 10, Some(60_000 * 12)),
                timeframe_ms: Some(60_000),
                misses: 0,
            },
            None,
        );
        for _ in 1..MAX_MISSES {
            let trade = dash.paper.desk.snapshots.waiting.pop().expect("waiting");
            dash.look_at_trade(trade, None);
        }
        assert!(dash.paper.desk.snapshots.waiting.is_empty());
        assert_eq!(dash.paper.desk.snapshots.memory[&3], good);
    }

    #[test]
    fn memory_keeps_the_newest_64_snapshots() {
        let mut dash = Dashboard::blank();
        for index in 0..70 {
            dash.keep_snapshot(snapshot_of(index), None);
        }
        let memory = &dash.paper.desk.snapshots.memory;
        assert_eq!(memory.len(), MAX_SNAPSHOTS);
        assert!(!memory.contains_key(&0));
        assert!(memory.contains_key(&69));
    }

    #[test]
    fn chart_view_builds_in_each_state() {
        let mut dash = Dashboard::blank();
        let closed = episode(60_000 * 10, Some(60_000 * 12));
        let snapshot = TradeSnapshot {
            after_close_bars: 20,
            ..snapshot_of(3)
        };
        let chart = Arc::new(TradeChart::new(&snapshot, &closed));
        assert!(
            chart.caption.starts_with("1m chart around this trade."),
            "{}",
            chart.caption
        );

        let states = [
            ChartView::Missing,
            ChartView::Failed("disk error".to_owned()),
            ChartView::Ready(chart),
        ];
        for view in states {
            dash.paper.desk.snapshots.selected = Some(SelectedChart { index: 3, view });
            let _ = dash.trade_chart_view(3);
            let _ = dash.trade_chart_view(4);
        }
    }
}
