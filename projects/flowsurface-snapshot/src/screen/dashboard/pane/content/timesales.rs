use crate::style;
use data::config::theme::{darken, lighten};
use data::config::timezone::TimeLabelKind;
use data::panel::tape_flow::{Grouper, SPEED_WINDOW_MS, SpeedMeter, SpeedStats};
pub use data::panel::timesales::Config;
use data::panel::timesales::{
    HistAgg, HistAggValues, MAX_PAUSED_TRADES, MAX_TRADES, StackedBar, TapeTrade, TickerDisplay,
    TimeFormat, prune_trades, quantity_prefix, retention_cutoffs,
};
use data::snapshot::{TAPE_SNAPSHOT_ROWS, TapeRowSnapshot, TapeSnapshot};
use data::tickers_table::market_suffix;
use exchange::unit::{Price, Qty};
use exchange::{
    AggressorSide, InstrumentId, TickerInfo, Trade, UnixMs, unit::qty::volume_size_unit,
};

use iced::widget::canvas::{self, Canvas, Text};
use iced::{
    Alignment, Element, Event, Point, Rectangle, Renderer, Size, Theme, mouse, padding,
    widget::{center, container, text},
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TEXT_SIZE: iced::Pixels = iced::Pixels(style::text_size::SMALL);
const METRICS_HEIGHT_COMPACT: f32 = 8.0;
const METRICS_HEIGHT_FULL: f32 = 18.0;
const TRADE_ROW_HEIGHT: f32 = 14.0;
const SPEED_HEIGHT: f32 = 2.0 * TRADE_ROW_HEIGHT;
const MARK_DURATION: Duration = Duration::from_secs(2);
const COLUMN_PADDING: f32 = 8.0;
const COLUMN_GAP: f32 = 8.0;
const TICKER_LABEL_GAP: f32 = 4.0;

const CHAR_WIDTH: f32 = TEXT_SIZE.0 * 0.65;

#[derive(Debug, Clone, Copy)]
pub enum Message {
    Scrolled(f32),
    ResetScroll,
    Invalidate(Option<Instant>),
    /// A print was clicked, as it was drawn.
    RowClicked {
        source_id: u16,
        time: UnixMs,
        price: Price,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Show this print on linked charts.
    Jump {
        instrument: InstrumentId,
        time: UnixMs,
        price: Price,
    },
}

/// One tape row: a single print, or a group of them.
#[derive(Debug, Clone, Copy)]
struct Row {
    source_id: u16,
    side: AggressorSide,
    time: UnixMs,
    last_time: UnixMs,
    price: Price,
    quantity: Qty,
    count: u32,
    range: Option<(Price, Price)>,
}

pub struct TimeAndSales {
    sources: Vec<TickerInfo>,
    recent_trades: VecDeque<TapeTrade>,
    filtered_trades: VecDeque<TapeTrade>,
    paused_trades_buffer: VecDeque<TapeTrade>,
    hist_agg: HistAgg,
    is_paused: bool,
    analytics_paused: bool,
    max_filtered_qty: Qty,
    pub config: Config,
    cache: canvas::Cache,
    last_tick: Instant,
    scroll_offset: f32,
    demo_retention: bool,
    snapshot: Arc<TapeSnapshot>,
    /// Used instead of `filtered_trades` while grouping is on.
    grouper: Grouper,
    speed: SpeedMeter,
    /// Exchange time of the newest print, and when it arrived.
    latest_print: Option<(UnixMs, Instant)>,
    new_while_paused: usize,
    /// Rows as last drawn, and the position of the first. Clicks resolve
    /// against these because newer prints shift rows before the next redraw.
    drawn: RefCell<(usize, Vec<Row>)>,
    /// Row brought into view from a linked chart: source and row time.
    marked: Option<(u16, UnixMs, Instant)>,
}

impl TimeAndSales {
    pub fn new(config: Option<Config>, tickers: &[TickerInfo]) -> Self {
        let mut panel = Self {
            sources: tickers.to_vec(),
            recent_trades: VecDeque::new(),
            filtered_trades: VecDeque::new(),
            paused_trades_buffer: VecDeque::new(),
            hist_agg: HistAgg::default(),
            is_paused: false,
            analytics_paused: false,
            config: config.unwrap_or_default(),
            max_filtered_qty: Qty::ZERO,
            cache: canvas::Cache::default(),
            last_tick: Instant::now(),
            scroll_offset: 0.0,
            demo_retention: false,
            grouper: Grouper::default(),
            speed: SpeedMeter::default(),
            latest_print: None,
            new_while_paused: 0,
            drawn: RefCell::default(),
            marked: None,
            snapshot: Arc::new(TapeSnapshot {
                sources: Vec::new(),
                rows: Vec::new(),
                native_buy_qty: Qty::ZERO,
                native_sell_qty: Qty::ZERO,
                inferred_buy_qty: Qty::ZERO,
                inferred_sell_qty: Qty::ZERO,
                unknown_qty: Qty::ZERO,
                native_buy_count: 0,
                native_sell_count: 0,
                inferred_buy_count: 0,
                inferred_sell_count: 0,
                unknown_count: 0,
                analytics_paused: false,
            }),
        };
        panel.rebuild_metrics();
        panel
    }

    fn refresh_snapshot(&mut self) {
        // This runs for every trade batch, so it must not copy the whole tape.
        let skipped = self.recent_trades.len().saturating_sub(TAPE_SNAPSHOT_ROWS);
        let rows = self
            .recent_trades
            .range(skipped..)
            .filter_map(|entry| {
                let source = self
                    .sources
                    .get(entry.source_id() as usize)
                    .map(|info| info.instrument_id())?;
                Some(TapeRowSnapshot {
                    time: entry.time,
                    price: entry.price,
                    qty: entry.qty,
                    side: entry.aggressor_side(),
                    source,
                })
            })
            .collect();

        self.snapshot = Arc::new(TapeSnapshot {
            sources: self.sources.iter().map(|s| s.instrument_id()).collect(),
            rows,
            native_buy_qty: self.hist_agg.native_buy_sum,
            native_sell_qty: self.hist_agg.native_sell_sum,
            inferred_buy_qty: self.hist_agg.inferred_buy_sum,
            inferred_sell_qty: self.hist_agg.inferred_sell_sum,
            unknown_qty: self.hist_agg.unknown_sum,
            native_buy_count: self.hist_agg.native_buy_count,
            native_sell_count: self.hist_agg.native_sell_count,
            inferred_buy_count: self.hist_agg.inferred_buy_count,
            inferred_sell_count: self.hist_agg.inferred_sell_count,
            unknown_count: self.hist_agg.unknown_count,
            analytics_paused: self.analytics_paused,
        });
    }

    pub fn snapshot(&self) -> Arc<TapeSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub fn set_demo_retention(&mut self, enabled: bool) {
        self.demo_retention = enabled;
    }

    pub fn set_analytics_paused(&mut self, paused: bool) {
        if self.analytics_paused != paused {
            self.analytics_paused = paused;
            // Prints missed meanwhile must not read as a quiet tape.
            self.speed = SpeedMeter::default();
            self.latest_print = None;
            if !paused {
                self.rebuild_metrics();
            } else {
                self.refresh_snapshot();
            }
            self.invalidate(Some(Instant::now()));
        }
    }

    pub fn clear_state(&mut self) {
        self.sources.clear();
        self.recent_trades.clear();
        self.filtered_trades.clear();
        self.paused_trades_buffer.clear();
        self.hist_agg = HistAgg::default();
        self.max_filtered_qty = Qty::ZERO;
        self.scroll_offset = 0.0;
        self.is_paused = false;
        self.analytics_paused = false;
        self.speed = SpeedMeter::default();
        self.latest_print = None;
        self.new_while_paused = 0;
        self.marked = None;
        self.rebuild_metrics();
        self.last_tick = Instant::now();
    }

    pub fn update(&mut self, message: Message) -> Option<Action> {
        match message {
            Message::Scrolled(delta) => self.scroll(delta),
            Message::ResetScroll => self.reset_scroll(),
            Message::Invalidate(now) => self.invalidate(now),
            Message::RowClicked {
                source_id,
                time,
                price,
            } => {
                let instrument = self.sources.get(usize::from(source_id))?.instrument_id();
                return Some(Action::Jump {
                    instrument,
                    time,
                    price,
                });
            }
        }
        None
    }

    pub fn carries_instrument(&self, instrument: InstrumentId) -> bool {
        self.sources
            .iter()
            .any(|info| info.instrument_id() == instrument)
    }

    fn click_message(&self, index: usize) -> Option<Message> {
        let drawn = self.drawn.borrow();
        let row = drawn.1.get(index.checked_sub(drawn.0)?)?;
        Some(Message::RowClicked {
            source_id: row.source_id,
            time: row.time,
            price: row.price,
        })
    }

    /// Scrolls to the newest row of `instrument` at or before `time` and marks
    /// it. `false` when the tape no longer holds prints that old.
    pub fn scroll_to_time(&mut self, instrument: InstrumentId, time: UnixMs) -> bool {
        let Some(source_id) = self
            .sources
            .iter()
            .position(|info| info.instrument_id() == instrument)
        else {
            return false;
        };
        let source_id = source_id as u16;

        if self
            .recent_trades
            .back()
            .is_none_or(|newest| newest.time < time)
            && self.is_paused
        {
            self.reset_scroll();
        }
        if self
            .recent_trades
            .iter()
            .find(|trade| trade.source_id() == source_id)
            .is_none_or(|oldest| oldest.time > time)
        {
            return false;
        }
        let Some((index, row_time)) = self
            .rows_from(0)
            .enumerate()
            .find(|(_, row)| row.source_id == source_id && row.time <= time)
            .map(|(index, row)| (index, row.time))
        else {
            return false;
        };

        // A row below the pause overlay; near the top the live view shows it.
        let offset = self.header_height() + index as f32 * TRADE_ROW_HEIGHT
            - self.pause_overlay_height()
            - TRADE_ROW_HEIGHT;
        self.scroll_offset = if offset > self.header_height() + TRADE_ROW_HEIGHT {
            offset
        } else {
            0.0
        };
        self.clamp_scroll();
        self.sync_pause_with_scroll();
        self.marked = Some((source_id, row_time, Instant::now()));
        self.invalidate(Some(Instant::now()));
        true
    }

    fn grouping(&self) -> bool {
        self.config.group_window.millis().is_some()
    }

    fn row_count(&self) -> usize {
        if self.grouping() {
            self.grouper.len()
        } else {
            self.visible_trades().len()
        }
    }

    /// Rows that pass the size filter, newest first, starting at `skip`.
    fn rows_from(&self, skip: usize) -> Box<dyn Iterator<Item = Row> + '_> {
        let multiple_tickers = self.multiple_tickers();
        if self.grouping() {
            Box::new(
                self.grouper
                    .newest_first()
                    .skip(skip)
                    .map(move |group| Row {
                        source_id: group.source_id,
                        side: group.side,
                        time: group.first_time,
                        last_time: group.last_time,
                        price: group.vwap(),
                        quantity: group.quantity(multiple_tickers),
                        count: group.count,
                        range: group.swept().then_some((group.min_price, group.max_price)),
                    }),
            )
        } else {
            Box::new(
                self.visible_trades()
                    .iter()
                    .rev()
                    .skip(skip)
                    .map(move |entry| Row {
                        source_id: entry.source_id(),
                        side: entry.aggressor_side(),
                        time: entry.time,
                        last_time: entry.time,
                        price: entry.price,
                        quantity: entry.quantity(multiple_tickers),
                        count: 1,
                        range: None,
                    }),
            )
        }
    }

    fn recompute_max_quantity(&mut self) {
        self.max_filtered_qty = self
            .rows_from(0)
            .map(|row| row.quantity)
            .max()
            .unwrap_or(Qty::ZERO);
    }

    fn speed_stats(&self) -> Option<SpeedStats> {
        let (time, arrived) = self.latest_print?;
        // The exchange clock as of now, so rates fall off when prints stop.
        let elapsed = if self.demo_retention {
            0
        } else {
            arrived.elapsed().as_millis() as u64
        };
        self.speed
            .stats(UnixMs::new(time.as_u64().saturating_add(elapsed)))
    }

    fn scroll(&mut self, delta: f32) {
        self.scroll_offset -= delta;
        self.clamp_scroll();
        self.sync_pause_with_scroll();
        self.invalidate(Some(Instant::now()));
    }

    fn sync_pause_with_scroll(&mut self) {
        if self.scroll_offset > self.header_height() + TRADE_ROW_HEIGHT {
            self.is_paused = true;
        } else if self.is_paused {
            self.is_paused = false;
            self.resume_buffer();
            self.prune_by_time();
        }
    }

    fn reset_scroll(&mut self) {
        self.scroll_offset = 0.0;
        self.sync_pause_with_scroll();
        self.invalidate(Some(Instant::now()));
    }

    fn is_empty(&self) -> bool {
        self.snapshot.rows.is_empty() && self.paused_trades_buffer.is_empty()
    }

    pub fn view<'a>(&'a self, timezone: data::UserTimezone) -> Element<'a, Message> {
        if self.is_empty() {
            return center(text("Waiting for data...").size(crate::style::text_size::TITLE)).into();
        }

        container(
            Canvas::new(TimeAndSalesView {
                timezone,
                panel: self,
            })
            .width(iced::Length::Fill)
            .height(iced::Length::Fill),
        )
        .padding(padding::left(1).right(1).bottom(1))
        .into()
    }

    fn multiple_tickers(&self) -> bool {
        self.sources.len() > 1
    }

    fn intern_source(&mut self, ticker_info: TickerInfo) -> u16 {
        let target = ticker_info.instrument_id();
        if let Some(index) = self
            .sources
            .iter()
            .position(|info| info.instrument_id() == target)
        {
            index as u16
        } else {
            self.sources.push(ticker_info);
            // Volume changes unit once a second instrument joins.
            self.speed = SpeedMeter::default();
            (self.sources.len() - 1) as u16
        }
    }

    fn source_info(&self, source_id: u16) -> TickerInfo {
        self.sources[source_id as usize]
    }

    fn has_size_filter(&self) -> bool {
        self.config.trade_size_filter > 0.0
    }

    fn visible_trades(&self) -> &VecDeque<TapeTrade> {
        if self.has_size_filter() {
            &self.filtered_trades
        } else {
            &self.recent_trades
        }
    }

    pub fn insert_buffer(&mut self, ticker_info: TickerInfo, trades_buffer: &[Trade]) {
        if trades_buffer.is_empty() {
            return;
        }

        let source_id = self.intern_source(ticker_info);
        let size_unit = volume_size_unit();

        if !self.analytics_paused {
            let multiple_tickers = self.multiple_tickers();
            for trade in trades_buffer {
                let entry = TapeTrade::new(source_id, ticker_info, *trade, size_unit);
                self.speed.push(
                    entry.time,
                    entry.aggressor_side(),
                    entry.quantity(multiple_tickers).to_f64(),
                );
                if self.latest_print.is_none_or(|(time, _)| entry.time >= time) {
                    self.latest_print = Some((entry.time, Instant::now()));
                }
            }
        }

        if self.is_paused {
            self.new_while_paused = self.new_while_paused.saturating_add(trades_buffer.len());
            for trade in trades_buffer {
                self.paused_trades_buffer.push_back(TapeTrade::new(
                    source_id,
                    ticker_info,
                    *trade,
                    size_unit,
                ));
            }
            while self.paused_trades_buffer.len() > MAX_PAUSED_TRADES {
                self.paused_trades_buffer.pop_front();
            }
        } else {
            let has_filter = self.has_size_filter();
            let multiple_tickers = self.multiple_tickers();
            let grouping = self.grouping();
            for trade in trades_buffer {
                let entry = TapeTrade::new(source_id, ticker_info, *trade, size_unit);
                let quantity = entry.quantity(multiple_tickers);
                if !self.analytics_paused {
                    self.hist_agg
                        .add_classified(entry.aggressor_side(), quantity);
                }
                if grouping {
                    let group = self.grouper.push(&entry);
                    if group.notional.to_f32_lossy() >= self.config.trade_size_filter {
                        self.max_filtered_qty =
                            self.max_filtered_qty.max(group.quantity(multiple_tickers));
                    }
                } else if entry.passes_filter(self.config.trade_size_filter) {
                    self.max_filtered_qty = self.max_filtered_qty.max(quantity);
                    if has_filter {
                        self.filtered_trades.push_back(entry);
                    }
                }
                self.recent_trades.push_back(entry);
            }

            self.evict_recent_while(|_, len| len > MAX_TRADES);
            self.prune_by_time();
        }
        self.prune_paused_by_time();
        self.refresh_snapshot();
    }

    fn resume_buffer(&mut self) {
        self.new_while_paused = 0;
        self.recent_trades.append(&mut self.paused_trades_buffer);
        shrink_trade_buffer(&mut self.paused_trades_buffer);
        while self.recent_trades.len() > MAX_TRADES {
            self.recent_trades.pop_front();
        }
        self.rebuild_metrics();
    }

    fn evict_recent_while(&mut self, mut should_evict: impl FnMut(&TapeTrade, usize) -> bool) {
        let mut evicted = false;
        let mut max_evicted = false;
        let has_filter = self.has_size_filter();
        let multiple_tickers = self.multiple_tickers();
        let grouping = self.grouping();

        while self
            .recent_trades
            .front()
            .is_some_and(|front| should_evict(front, self.recent_trades.len()))
        {
            let entry = self.recent_trades.pop_front().unwrap();
            let quantity = entry.quantity(multiple_tickers);
            if !self.analytics_paused {
                self.hist_agg
                    .sub_classified(entry.aggressor_side(), quantity);
            }
            if !grouping && entry.passes_filter(self.config.trade_size_filter) {
                if has_filter {
                    self.filtered_trades.pop_front();
                }
                if quantity >= self.max_filtered_qty {
                    max_evicted = true;
                }
            }
            evicted = true;
        }

        if evicted && grouping {
            let cutoff = self
                .recent_trades
                .front()
                .map_or(UnixMs::new(u64::MAX), |front| front.time);
            max_evicted = self
                .grouper
                .evict_older_than(cutoff)
                .iter()
                .any(|group| group.quantity(multiple_tickers) >= self.max_filtered_qty);
        }

        if max_evicted {
            self.recompute_max_quantity();
        }

        if evicted {
            shrink_trade_buffer(&mut self.recent_trades);
            if has_filter {
                shrink_trade_buffer(&mut self.filtered_trades);
            }
            self.clamp_scroll();
            self.cache.clear();
        }
    }

    fn rebuild_metrics(&mut self) {
        if !self.analytics_paused {
            self.hist_agg = HistAgg::default();
        }
        self.max_filtered_qty = Qty::ZERO;
        self.filtered_trades.clear();

        let has_filter = self.has_size_filter();
        let multiple_tickers = self.multiple_tickers();
        let window_ms = self.config.group_window.millis();
        self.grouper = window_ms.map_or_else(Grouper::default, |window_ms| {
            Grouper::new(window_ms, self.config.trade_size_filter)
        });
        for entry in &self.recent_trades {
            let quantity = entry.quantity(multiple_tickers);
            if !self.analytics_paused {
                self.hist_agg
                    .add_classified(entry.aggressor_side(), quantity);
            }
            if window_ms.is_some() {
                self.grouper.push(entry);
            } else if entry.passes_filter(self.config.trade_size_filter) {
                if has_filter {
                    self.filtered_trades.push_back(*entry);
                }
                self.max_filtered_qty = self.max_filtered_qty.max(quantity);
            }
        }

        if window_ms.is_some() {
            self.recompute_max_quantity();
        }

        shrink_trade_buffer(&mut self.recent_trades);
        shrink_trade_buffer(&mut self.filtered_trades);
        self.clamp_scroll();
        self.refresh_snapshot();
        self.cache.clear();
    }

    fn clamp_scroll(&mut self) {
        let height = self.row_count() as f32 * TRADE_ROW_HEIGHT + self.header_height();
        self.scroll_offset = self
            .scroll_offset
            .clamp(0.0, (height - TRADE_ROW_HEIGHT).max(0.0));
    }

    pub fn set_sources(&mut self, tickers: &[TickerInfo]) {
        let remap: Vec<Option<u16>> = self
            .sources
            .iter()
            .map(|old| {
                let old_id = old.instrument_id();
                tickers
                    .iter()
                    .position(|info| info.instrument_id() == old_id)
                    .map(|idx| idx as u16)
            })
            .collect();

        let retain_remapped = |trades: &mut VecDeque<TapeTrade>| {
            trades.retain_mut(|entry| {
                if let Some(new_id) = remap.get(entry.source_id() as usize).copied().flatten() {
                    entry.set_source_id(new_id);
                    true
                } else {
                    false
                }
            });
        };

        retain_remapped(&mut self.recent_trades);
        retain_remapped(&mut self.paused_trades_buffer);
        self.sources = tickers.to_vec();
        self.speed = SpeedMeter::default();
        self.latest_print = None;
        self.marked = None;
        self.new_while_paused = self.paused_trades_buffer.len();
        self.rebuild_metrics();
        self.sync_pause_with_scroll();
    }

    pub fn set_config(&mut self, config: Config) {
        let filter_changed = self.config.trade_size_filter != config.trade_size_filter
            || self.config.group_window != config.group_window;
        let previous_height = self.header_height();
        self.config = config;
        let height_changed = self.header_height() != previous_height;
        if filter_changed {
            self.rebuild_metrics();
        } else if height_changed {
            self.clamp_scroll();
        }
        if filter_changed || height_changed {
            self.sync_pause_with_scroll();
        }
        self.invalidate(None);
    }

    pub fn last_update(&self) -> Instant {
        self.last_tick
    }

    pub fn invalidate(&mut self, now: Option<Instant>) {
        if !self.is_paused {
            self.prune_by_time();
        }
        self.prune_paused_by_time();
        self.refresh_snapshot();

        self.cache.clear();
        if let Some(now) = now {
            self.last_tick = now;
        }
    }

    fn stacked_bar_height(&self) -> f32 {
        match &self.config.stacked_bar {
            Some(StackedBar::Compact(_)) => METRICS_HEIGHT_COMPACT,
            Some(StackedBar::Full(_)) => METRICS_HEIGHT_FULL,
            None => 0.0,
        }
    }

    /// Height of the stacked bar and speed readout above the first row.
    fn header_height(&self) -> f32 {
        let speed = if self.config.show_speed {
            SPEED_HEIGHT
        } else {
            0.0
        };
        self.stacked_bar_height() + speed
    }

    fn pause_overlay_height(&self) -> f32 {
        self.header_height().max(METRICS_HEIGHT_COMPACT) + TRADE_ROW_HEIGHT
    }

    fn pause_overlay_bounds(&self, origin: Point, width: f32) -> Rectangle {
        Rectangle {
            x: origin.x,
            y: origin.y,
            width,
            height: self.pause_overlay_height(),
        }
    }

    fn prune_by_time(&mut self) {
        let reference_now = if self.demo_retention {
            let Some(latest) = self.recent_trades.back() else {
                return;
            };
            latest.time
        } else {
            UnixMs::now()
        };
        let (slack_cutoff, retention_cutoff) =
            retention_cutoffs(self.config.trade_retention, reference_now);
        if self
            .recent_trades
            .front()
            .is_none_or(|oldest| oldest.time >= slack_cutoff)
        {
            return;
        }
        self.evict_recent_while(|oldest, _| oldest.time < retention_cutoff);
    }

    fn prune_paused_by_time(&mut self) {
        let reference_now = if self.demo_retention {
            let Some(latest) = self.paused_trades_buffer.back() else {
                return;
            };
            latest.time
        } else {
            UnixMs::now()
        };
        if prune_trades(
            &mut self.paused_trades_buffer,
            self.config.trade_retention,
            reference_now,
        ) {
            shrink_trade_buffer(&mut self.paused_trades_buffer);
        }
    }
}

struct TimeAndSalesView<'a> {
    timezone: data::UserTimezone,
    panel: &'a TimeAndSales,
}

impl canvas::Program<Message> for TimeAndSalesView<'_> {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        event: &iced::Event,
        bounds: iced::Rectangle,
        cursor: iced_core::mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        let cursor_position = cursor.position_in(bounds)?;

        match event {
            Event::Mouse(mouse_event) => match mouse_event {
                mouse::Event::ButtonPressed(button) => match button {
                    mouse::Button::Middle => {
                        Some(canvas::Action::publish(Message::ResetScroll).and_capture())
                    }
                    mouse::Button::Left => {
                        let paused_box =
                            self.panel.pause_overlay_bounds(Point::ORIGIN, bounds.width);

                        if self.panel.is_paused && paused_box.contains(cursor_position) {
                            Some(canvas::Action::publish(Message::ResetScroll).and_capture())
                        } else {
                            let offset = cursor_position.y + self.panel.scroll_offset
                                - self.panel.header_height();
                            let index = (offset / TRADE_ROW_HEIGHT).floor();
                            (index >= 0.0)
                                .then(|| self.panel.click_message(index as usize))
                                .flatten()
                                .map(|message| canvas::Action::publish(message).and_capture())
                        }
                    }
                    _ => None,
                },
                mouse::Event::WheelScrolled { delta } => {
                    let scroll_amount = match delta {
                        mouse::ScrollDelta::Lines { y, .. } => *y * TRADE_ROW_HEIGHT * 3.0,
                        mouse::ScrollDelta::Pixels { y, .. } => *y,
                    };

                    Some(canvas::Action::publish(Message::Scrolled(scroll_amount)).and_capture())
                }
                mouse::Event::CursorMoved { .. } => {
                    if self.panel.is_paused {
                        let now = Some(Instant::now());
                        Some(canvas::Action::publish(Message::Invalidate(now)).and_capture())
                    } else {
                        None
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let palette = theme.extended_palette();
        let is_scroll_paused = self.panel.is_paused;
        let multiple_tickers = self.panel.multiple_tickers();
        let stacked_bar_h = self.panel.stacked_bar_height();
        let header_h = self.panel.header_height();
        let grouping = self.panel.grouping();
        let quantity_prefix = self.panel.sources.first().map_or("", |info| {
            quantity_prefix(*info, multiple_tickers, volume_size_unit())
        });

        let content = self.panel.cache.draw(renderer, bounds.size(), |frame| {
            let content_top_y = -self.panel.scroll_offset;

            if let Some(hist) = &self.panel.config.stacked_bar
                && let Some(values) = self.panel.hist_agg.values_for(hist.ratio())
            {
                let (buy_ratio, buy_text_content, sell_text_content) = match values {
                    HistAggValues::Count { buy, sell } => {
                        let total = buy.saturating_add(sell) as f32;
                        let buy_ratio = if total > 0.0 { buy as f32 / total } else { 0.5 };
                        (buy_ratio, buy.to_string(), sell.to_string())
                    }
                    HistAggValues::Qty { buy, sell } => {
                        let buy_val = buy.to_f32_lossy();
                        let sell_val = sell.to_f32_lossy();
                        let total = buy_val + sell_val;
                        let buy_ratio = if total > 0.0 { buy_val / total } else { 0.5 };

                        (
                            buy_ratio,
                            format!(
                                "{quantity_prefix}{}",
                                data::util::abbr_large_numbers(buy_val as f64)
                            ),
                            format!(
                                "{quantity_prefix}{}",
                                data::util::abbr_large_numbers(sell_val as f64)
                            ),
                        )
                    }
                };

                let buy_bar_width = (bounds.width * buy_ratio).round();
                let sell_bar_width = bounds.width - buy_bar_width;

                frame.fill_rectangle(
                    Point {
                        x: 0.0,
                        y: content_top_y,
                    },
                    Size {
                        width: buy_bar_width,
                        height: stacked_bar_h,
                    },
                    palette.success.weak.color,
                );
                frame.fill_rectangle(
                    Point {
                        x: buy_bar_width,
                        y: content_top_y,
                    },
                    Size {
                        width: sell_bar_width,
                        height: stacked_bar_h,
                    },
                    palette.danger.weak.color,
                );

                if matches!(hist, StackedBar::Full(_)) {
                    let center_y = content_top_y + (stacked_bar_h / 2.0);

                    let buy_text = Text {
                        content: buy_text_content,
                        position: Point {
                            x: 8.0,
                            y: center_y,
                        },
                        size: TEXT_SIZE,
                        font: style::AZERET_MONO,
                        color: palette.success.weak.text,
                        align_x: Alignment::Start.into(),
                        align_y: Alignment::Center.into(),
                        ..Default::default()
                    };
                    frame.fill_text(buy_text);

                    let sell_text = Text {
                        content: sell_text_content,
                        position: Point {
                            x: bounds.width - 8.0,
                            y: center_y,
                        },
                        size: TEXT_SIZE,
                        font: style::AZERET_MONO,
                        color: palette.danger.weak.text,
                        align_x: Alignment::End.into(),
                        align_y: Alignment::Center.into(),
                        ..Default::default()
                    };
                    frame.fill_text(sell_text);
                }
            }

            if self.panel.config.show_speed {
                let lines = speed_lines(self.panel.speed_stats(), quantity_prefix);
                for (i, content) in lines.into_iter().enumerate() {
                    frame.fill_text(Text {
                        content,
                        position: Point {
                            x: COLUMN_PADDING,
                            y: content_top_y + stacked_bar_h + i as f32 * TRADE_ROW_HEIGHT,
                        },
                        size: TEXT_SIZE,
                        font: style::AZERET_MONO,
                        color: palette.background.base.text,
                        ..Default::default()
                    });
                }
            }

            let row_height = TRADE_ROW_HEIGHT;
            let row_width = bounds.width;
            let [source_column, price_column, size_column, time_column] = trade_column_bounds(
                row_width,
                self.panel.config.ticker_display,
                self.panel.config.time_format,
                grouping,
            );
            let show_ticker = self.panel.config.ticker_display == TickerDisplay::IconAndTicker;
            let icon_column = if show_ticker {
                (
                    source_column.0,
                    (source_column.0 + TEXT_SIZE.0).min(source_column.1),
                )
            } else {
                source_column
            };
            let ticker_column = (
                (icon_column.1 + TICKER_LABEL_GAP).min(source_column.1),
                source_column.1,
            );
            let draw_cell = |frame: &mut canvas::Frame, value: Text, (left, right): (f32, f32)| {
                if right > left {
                    frame.with_clip(
                        Rectangle {
                            x: left,
                            y: 0.0,
                            width: right - left,
                            height: bounds.height,
                        },
                        |frame| frame.fill_text(value),
                    );
                }
            };

            let row_scroll_offset = (self.panel.scroll_offset - header_h).max(0.0);
            let start_index = (row_scroll_offset / row_height).floor() as usize;
            let visible_rows = (bounds.height / row_height).ceil() as usize;

            let max_filtered_qty_f32 = self.panel.max_filtered_qty.to_f32_lossy();

            let rows_to_draw: Vec<Row> = self
                .panel
                .rows_from(start_index)
                .take(visible_rows + 2)
                .collect();
            *self.panel.drawn.borrow_mut() = (start_index, rows_to_draw.clone());

            let create_text =
                |content: String, position: Point, align_x: Alignment, color: iced::Color| Text {
                    content,
                    position,
                    size: TEXT_SIZE,
                    font: style::AZERET_MONO,
                    color,
                    align_x: align_x.into(),
                    ..Default::default()
                };

            for (i, entry) in rows_to_draw.into_iter().enumerate() {
                let y_position = content_top_y + header_h + ((start_index + i) as f32 * row_height);

                if y_position + row_height < 0.0 || y_position > bounds.height {
                    continue;
                }

                let is_inferred = matches!(
                    entry.side,
                    AggressorSide::InferredBuy | AggressorSide::InferredSell
                );
                let bg_color = match entry.side {
                    AggressorSide::NativeSell | AggressorSide::InferredSell => {
                        palette.danger.weak.color
                    }
                    AggressorSide::NativeBuy | AggressorSide::InferredBuy => {
                        palette.success.weak.color
                    }
                    AggressorSide::Unknown => palette.secondary.weak.color,
                };

                let bg_color_alpha = if max_filtered_qty_f32 > 0.0 {
                    (entry.quantity.to_f32_lossy() / max_filtered_qty_f32).clamp(0.02, 1.0)
                } else {
                    0.02
                };

                let mut text_color = if palette.is_dark {
                    lighten(bg_color, bg_color_alpha.max(0.1))
                } else {
                    darken(bg_color, (bg_color_alpha * 0.8).max(0.1))
                };
                if is_inferred {
                    text_color = text_color.scale_alpha(0.85);
                }

                if is_scroll_paused
                    && y_position
                        < (header_h.max(METRICS_HEIGHT_COMPACT)) + (TRADE_ROW_HEIGHT * 0.8)
                {
                    text_color = text_color.scale_alpha(0.1);
                }

                let bg_alpha = if is_inferred {
                    (bg_color_alpha * 0.6).min(0.9)
                } else {
                    bg_color_alpha.min(0.9)
                };
                frame.fill_rectangle(
                    Point {
                        x: 0.0,
                        y: y_position,
                    },
                    Size {
                        width: row_width,
                        height: row_height,
                    },
                    bg_color.scale_alpha(bg_alpha),
                );

                if self.panel.marked.is_some_and(|(source, time, at)| {
                    source == entry.source_id
                        && entry.time <= time
                        && time <= entry.last_time
                        && at.elapsed() < MARK_DURATION
                }) {
                    frame.stroke(
                        &canvas::Path::rectangle(
                            Point {
                                x: 1.0,
                                y: y_position,
                            },
                            Size {
                                width: (row_width - 2.0).max(0.0),
                                height: row_height,
                            },
                        ),
                        canvas::Stroke::default()
                            .with_color(palette.primary.base.color)
                            .with_width(2.0),
                    );
                }

                let ticker_info = self.panel.source_info(entry.source_id);

                draw_cell(
                    frame,
                    Text {
                        content: char::from(style::venue_icon(ticker_info.exchange().venue()))
                            .to_string(),
                        position: Point {
                            x: (icon_column.0 + icon_column.1) / 2.0,
                            y: y_position + row_height / 2.0,
                        },
                        size: TEXT_SIZE,
                        font: style::ICONS_FONT,
                        color: text_color,
                        align_x: Alignment::Center.into(),
                        align_y: Alignment::Center.into(),
                        ..Default::default()
                    },
                    icon_column,
                );
                if show_ticker {
                    let (mut label, market) = ticker_info.ticker.display_symbol_and_type();
                    label.push_str(market_suffix(market));
                    draw_cell(
                        frame,
                        create_text(
                            label,
                            Point {
                                x: ticker_column.0,
                                y: y_position,
                            },
                            Alignment::Start,
                            text_color,
                        ),
                        ticker_column,
                    );
                }
                let price = entry.price.to_string(ticker_info.min_ticksize);
                let price = if is_inferred {
                    format!("~{price}")
                } else {
                    price
                };
                let price = match entry.range {
                    Some((low, high)) => format!(
                        "{price} [{}-{}]",
                        low.to_string(ticker_info.min_ticksize),
                        high.to_string(ticker_info.min_ticksize)
                    ),
                    None => price,
                };
                let quantity = format!(
                    "{}{}",
                    data::panel::timesales::quantity_prefix(
                        ticker_info,
                        multiple_tickers,
                        volume_size_unit()
                    ),
                    data::util::abbr_large_numbers(entry.quantity.to_f64())
                );
                let quantity = if entry.count > 1 {
                    format!("{quantity} x{}", entry.count)
                } else {
                    quantity
                };

                let trade_price = create_text(
                    price,
                    Point {
                        x: price_column.0,
                        y: y_position,
                    },
                    Alignment::Start,
                    text_color,
                );
                draw_cell(frame, trade_price, price_column);

                let trade_qty = create_text(
                    quantity,
                    Point {
                        x: size_column.0,
                        y: y_position,
                    },
                    Alignment::Start,
                    text_color,
                );
                draw_cell(frame, trade_qty, size_column);

                let trade_time = create_text(
                    self.timezone
                        .format_with_kind(
                            entry.time.as_u64() as i64,
                            TimeLabelKind::Custom(self.panel.config.time_format.pattern()),
                        )
                        .unwrap_or_default(),
                    Point {
                        x: time_column.1,
                        y: y_position,
                    },
                    Alignment::End,
                    text_color,
                );
                draw_cell(frame, trade_time, time_column);
            }

            if is_scroll_paused {
                let paused_box = self
                    .panel
                    .pause_overlay_bounds(Point::ORIGIN, frame.width());
                let bg_color = if cursor
                    .position_in(bounds)
                    .is_some_and(|position| paused_box.contains(position))
                {
                    palette.background.strong.color
                } else {
                    palette.background.weak.color
                };

                frame.fill_rectangle(paused_box.position(), paused_box.size(), bg_color);

                frame.fill_text(Text {
                    content: if self.panel.new_while_paused > 0 {
                        format!("Paused - {} new", self.panel.new_while_paused)
                    } else {
                        "Paused".to_string()
                    },
                    position: Point {
                        x: frame.width() * 0.5,
                        y: paused_box.height * 0.5,
                    },
                    size: 12.0.into(),
                    font: style::AZERET_MONO,
                    color: palette.background.strong.text,
                    align_x: Alignment::Center.into(),
                    align_y: Alignment::Center.into(),
                    ..Default::default()
                });
            }
        });

        vec![content]
    }

    fn mouse_interaction(
        &self,
        _state: &Self::State,
        bounds: iced::Rectangle,
        cursor: iced_core::mouse::Cursor,
    ) -> iced_core::mouse::Interaction {
        if self.panel.is_paused
            && cursor.is_over(
                self.panel
                    .pause_overlay_bounds(bounds.position(), bounds.width),
            )
        {
            return mouse::Interaction::Pointer;
        }

        mouse::Interaction::default()
    }
}

fn shrink_trade_buffer(buf: &mut VecDeque<TapeTrade>) {
    const MIN_SHRINK_CAP: usize = 16_384;

    if buf.capacity() > MIN_SHRINK_CAP && buf.capacity() > buf.len().saturating_mul(4) {
        buf.shrink_to(buf.len().saturating_mul(2).max(MIN_SHRINK_CAP));
    }
}

fn speed_lines(stats: Option<SpeedStats>, prefix: &str) -> [String; 2] {
    let window_s = SPEED_WINDOW_MS / 1_000;
    let Some(stats) = stats else {
        return [format!("Speed ({window_s}s): measuring"), String::new()];
    };
    let amount = |value: f64| format!("{prefix}{}", data::util::abbr_large_numbers(value));
    let times = |current: f64, average: f64| {
        if average > 0.0 {
            format!(" {:.1}x", current / average)
        } else {
            String::new()
        }
    };
    let now = stats.current;
    let mut first = format!("{:.1} prints/s  {}/s", now.prints, amount(now.volume));
    let mut buy = format!("Buy {}/s", amount(now.buy_volume));
    let mut sell = format!("Sell {}/s", amount(now.sell_volume));
    match stats.baseline {
        Some(average) => {
            first.push_str(&format!(
                "  vs avg{}{}",
                times(now.prints, average.prints),
                times(now.volume, average.volume)
            ));
            buy.push_str(&times(now.buy_volume, average.buy_volume));
            sell.push_str(&times(now.sell_volume, average.sell_volume));
        }
        None => first.push_str("  avg: measuring"),
    }
    [
        first,
        format!("{buy}  {sell}  Unknown {}/s", amount(now.unknown_volume)),
    ]
}

fn trade_column_bounds(
    width: f32,
    display: TickerDisplay,
    time_format: TimeFormat,
    grouping: bool,
) -> [(f32, f32); 4] {
    let time_chars = match time_format {
        TimeFormat::MinutesSecondsMillis => 9,
        TimeFormat::HoursMinutesSecondsMillis => 12,
        TimeFormat::HoursMinutesSeconds => 8,
    };

    let source_width = TEXT_SIZE.0
        + if display == TickerDisplay::IconAndTicker {
            TICKER_LABEL_GAP + (16.0 * CHAR_WIDTH).ceil()
        } else {
            0.0
        };
    let widths = [
        source_width,
        // Grouped rows add the swept range and the print count.
        (if grouping { 30.0 } else { 12.0 } * CHAR_WIDTH).ceil(),
        (if grouping { 15.0 } else { 9.0 } * CHAR_WIDTH).ceil(),
    ];

    let time_width = (time_chars as f32 * CHAR_WIDTH).ceil();
    let left = COLUMN_PADDING.min(width / 2.0);
    let right = (width - COLUMN_PADDING).max(left);
    let time_left = (right - time_width).max(left);
    let content_width: f32 = widths.iter().sum();

    let gap = ((right - left - time_width - content_width) / 3.0).max(COLUMN_GAP);
    let available = (time_left - left - gap * 3.0).max(0.0);
    let scale = (available / content_width).min(1.0);
    let content_right = (time_left - gap).max(left);

    let mut x = left;
    let mut columns = [(left, left); 4];
    for (column, natural_width) in columns.iter_mut().zip(widths) {
        let end = (x + natural_width * scale).min(content_right);
        *column = (x, end);
        x = (end + gap).min(content_right);
    }
    columns[3] = (time_left, right);
    columns
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::panel::tape_flow::GroupWindow;
    use exchange::{Ticker, adapter::Exchange, unit::Price};

    fn info() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            0.1,
            0.001,
            None,
        )
    }

    fn trade(time: u64, side: AggressorSide) -> Trade {
        Trade {
            time: UnixMs::new(time),
            is_sell: side.is_sell(),
            price: Price::from_f64(100.0),
            qty: Qty::from_f64(1.0),
            side,
            off_book: Qty::ZERO,
        }
    }

    fn panel(group_window: GroupWindow) -> TimeAndSales {
        let config = Config {
            group_window,
            trade_retention: Duration::from_secs(60),
            ..Config::default()
        };
        let mut panel = TimeAndSales::new(Some(config), &[info()]);
        panel.set_demo_retention(true);
        panel
    }

    #[test]
    fn scrolling_to_a_time_marks_the_row_and_reports_pruned_history() {
        let mut panel = panel(GroupWindow::Off);
        let trades: Vec<_> = (0..200)
            .map(|i| trade(100_000 + i * 1_000, AggressorSide::NativeBuy))
            .collect();
        panel.insert_buffer(info(), &trades);
        let instrument = info().instrument_id();

        assert!(!panel.scroll_to_time(instrument, UnixMs::new(100_000)));
        assert!(panel.scroll_to_time(instrument, UnixMs::new(250_500)));
        assert!(panel.is_paused);
        assert_eq!(panel.marked.unwrap().1, UnixMs::new(250_000));
        // Row 49 from the newest sits below the pause overlay.
        let y = panel.header_height() + 49.0 * TRADE_ROW_HEIGHT - panel.scroll_offset;
        assert!(y >= panel.pause_overlay_height());
    }

    #[test]
    fn a_click_picks_the_drawn_row_although_newer_prints_arrived() {
        let mut panel = panel(GroupWindow::Off);
        panel.insert_buffer(info(), &[trade(100_000, AggressorSide::NativeBuy)]);
        *panel.drawn.borrow_mut() = (0, panel.rows_from(0).collect());
        panel.insert_buffer(info(), &[trade(101_000, AggressorSide::NativeSell)]);

        let message = panel.click_message(0).unwrap();
        assert!(matches!(
            panel.update(message),
            Some(Action::Jump { time, .. }) if time == UnixMs::new(100_000)
        ));
        assert!(panel.click_message(1).is_none());
    }

    #[test]
    fn speed_starts_over_after_an_analytics_pause() {
        let mut panel = panel(GroupWindow::Off);
        panel.insert_buffer(info(), &[trade(100_000, AggressorSide::NativeBuy)]);
        panel.set_analytics_paused(true);
        panel.set_analytics_paused(false);
        assert!(panel.latest_print.is_none());
    }

    #[test]
    fn prints_keep_being_collected_and_counted_while_paused() {
        let mut panel = panel(GroupWindow::Ms100);
        let trades: Vec<_> = (0..50)
            .map(|i| trade(100_000 + i * 1_000, AggressorSide::NativeBuy))
            .collect();
        panel.insert_buffer(info(), &trades);
        panel.update(Message::Scrolled(-200.0));
        assert!(panel.is_paused);

        panel.insert_buffer(info(), &[trade(150_000, AggressorSide::NativeSell)]);
        assert_eq!(panel.new_while_paused, 1);
        assert_eq!(panel.row_count(), 50);

        panel.update(Message::ResetScroll);
        assert_eq!(panel.new_while_paused, 0);
        assert_eq!(panel.row_count(), 51);
    }

    #[test]
    fn grouped_rows_follow_retention_and_clicking_one_jumps() {
        let mut panel = panel(GroupWindow::Ms100);
        panel.insert_buffer(info(), &[trade(1_000, AggressorSide::NativeBuy)]);
        panel.insert_buffer(
            info(),
            &[
                trade(100_000, AggressorSide::NativeSell),
                trade(100_050, AggressorSide::NativeSell),
            ],
        );
        assert_eq!(panel.row_count(), 1);
        assert_eq!(panel.max_filtered_qty, Qty::from_f64(2.0));

        *panel.drawn.borrow_mut() = (0, panel.rows_from(0).collect());
        let message = panel.click_message(0).unwrap();
        assert_eq!(
            panel.update(message),
            Some(Action::Jump {
                instrument: info().instrument_id(),
                time: UnixMs::new(100_000),
                price: Price::from_f64(100.0),
            })
        );
        assert!(panel.click_message(1).is_none());
    }

    #[test]
    fn snapshot_keeps_the_newest_rows_and_full_totals() {
        let ticker = info();
        let count = TAPE_SNAPSHOT_ROWS + 88;
        let now = UnixMs::now().as_u64();
        let trades: Vec<Trade> = (0..count)
            .map(|n| {
                Trade::native(
                    UnixMs::new(now + n as u64),
                    false,
                    Price::from_f64(64_000.0),
                    Qty::from_f64(1.0),
                )
            })
            .collect();

        let mut tape = TimeAndSales::new(None, &[ticker]);
        tape.insert_buffer(ticker, &trades);
        let snapshot = tape.snapshot();

        assert_eq!(snapshot.rows.len(), TAPE_SNAPSHOT_ROWS);
        assert_eq!(snapshot.rows[0].time, trades[88].time);
        assert_eq!(
            snapshot.rows.last().unwrap().time,
            trades.last().unwrap().time
        );
        assert_eq!(snapshot.native_buy_count, count as u64);
        assert_eq!(tape.recent_trades.len(), count);
    }
}
