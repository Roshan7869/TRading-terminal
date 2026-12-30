use crate::style;
use data::panel::ladder::{
    BookChangeStatus, ChaseTracker, Config, GroupedDepth, InferredBookChange, InferredBookTracker,
    Side, TradeStore,
};
use data::panel::liquidity::{
    self, BandSide, ICEBERG_CAVEAT, LevelFlow, LiquiditySummary, LiquidityTracker,
};
use data::snapshot::LadderSnapshot;
use exchange::Trade;
use exchange::unit::qty::Qty;
use exchange::unit::{Price, PriceStep};
use exchange::{TickerInfo, UnixMs, depth::Depth};

use iced::widget::canvas::{self, Canvas, Path, Stroke, Text};
use iced::{
    Alignment, Element, Event, Point, Rectangle, Renderer, Size, Theme, mouse, padding,
    widget::{center, container, text},
};

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const TEXT_SIZE: f32 = style::text_size::SMALL;
const ROW_HEIGHT: f32 = 16.0;

// Total width ratios must sum to 1.0
/// Uses half of the width for each side of the order quantity columns
const ORDER_QTY_COLS_WIDTH: f32 = 0.60;
/// Uses half of the width for each side of the trade quantity columns
const TRADE_QTY_COLS_WIDTH: f32 = 0.20;

const COL_PADDING: f32 = 4.0;
/// Used for calculating layout with texts inside the price column
const MONO_CHAR_ADVANCE: f32 = 0.62;
/// Minimum padding on each side of the price text inside the price column
const PRICE_TEXT_SIDE_PAD_MIN: f32 = 12.0;

const CHASE_CIRCLE_RADIUS: f32 = 4.0;
/// Maximum interval between chase updates to consider them part of the same chase
const CHASE_MIN_INTERVAL: Duration = Duration::from_millis(200);

const ACTIVE_BOOK_CHANGES_NOTICE: &str =
    "Inferred book changes (~): estimates from aggregated depth, not native orders";

/// Marker prefixing inferred aggregated-depth changes in the renderer.
/// Native executed-trade quantities never carry it, so inferred changes
/// cannot be read as native executions.
const INFERRED_BOOK_CHANGE_MARKER: &str = "~";

/// Shown where the received book does not reach the end of a band.
const UNREACHED_BAND_TEXT: &str = "n/a";

/// Shown for rows beyond the received book, where the size is not known.
const UNKNOWN_DEPTH_TEXT: &str = "—";

/// Shown instead of a delta number when the retained-trade delta is not
/// complete (no coverage, incomplete coverage, or a missing aggressor side).
const UNAVAILABLE_DELTA_TEXT: &str = "Δ unavailable";

/// Adds two quantities in `i128` and clamps to the `i64` unit range, so
/// recomputing filtered trade quantities cannot panic on overflow.
fn saturating_add_qty(a: Qty, b: Qty) -> Qty {
    let clamped = (i128::from(a.units) + i128::from(b.units))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX));
    Qty::from_units(clamped as i64)
}

#[derive(Debug, Clone, Copy)]
pub enum Message {
    Scrolled(f32),
    /// Follow the market again, with the spread in the middle.
    Recentre,
    /// Keep the visible prices where they are while the market moves.
    Pin,
}

impl Ladder {
    pub fn update(&mut self, message: Message) {
        match message {
            Message::Scrolled(delta) => self.scroll(delta),
            Message::Recentre => self.reset_scroll(),
            Message::Pin => self.pin(),
        }
    }

    fn pin(&mut self) {
        if self.pinned_bid.is_none() {
            self.pinned_bid = self.build_price_grid().map(|grid| grid.best_bid);
        }
        Ladder::invalidate(self, Some(Instant::now()));
    }

    /// Scrolling pins the ladder, so the prices being read do not move away.
    fn scroll(&mut self, delta: f32) {
        self.pin();
        self.scroll_px += delta;
        Ladder::invalidate(self, Some(Instant::now()));
    }

    fn reset_scroll(&mut self) {
        self.scroll_px = 0.0;
        self.pinned_bid = None;
        Ladder::invalidate(self, Some(Instant::now()));
    }

    fn is_empty(&self) -> bool {
        if self.pending_tick_size.is_some() {
            return true;
        }
        self.snapshot.asks.is_empty()
            && self.snapshot.bids.is_empty()
            && self.snapshot.trade_bins.is_empty()
    }

    fn tracks_liquidity(config: &Config) -> bool {
        config.show_pull_stack || config.show_icebergs
    }

    /// Near and far depth lines, each side and its balance.
    fn summary_lines(&self) -> Option<[String; 2]> {
        let summary = self.liquidity_summary.filter(|_| self.depth_synced)?;
        let quantity = |qty: Option<Qty>| {
            qty.map_or(UNREACHED_BAND_TEXT.to_owned(), |qty| {
                self.format_quantity(qty)
            })
        };
        let balance = |bid, ask| {
            liquidity::balance(bid, ask).map_or(UNREACHED_BAND_TEXT.to_owned(), |value| {
                format!("{value:+.2}")
            })
        };
        let share = |side: BandSide| {
            side.concentration
                .map_or(UNREACHED_BAND_TEXT.to_owned(), |share| {
                    format!("{:.0}%", share * 100.0)
                })
        };
        let LiquiditySummary { bid, ask } = summary;
        let (near, far) = (self.config.near_bps, self.config.far_bps);
        Some([
            format!(
                "≤{near}bp  bid {} ask {}  bal {}  top3 {} / {}",
                quantity(bid.near),
                quantity(ask.near),
                balance(bid.near, ask.near),
                share(bid),
                share(ask),
            ),
            format!(
                "{near}-{far}bp  bid {} ask {}  bal {}",
                quantity(bid.far),
                quantity(ask.far),
                balance(bid.far, ask.far),
            ),
        ])
    }

    /// One short footer line for the liquidity readouts that are switched
    /// on; the full wording is in `liquidity_notes`, shown as its tooltip.
    fn liquidity_note_line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.config.show_pull_stack {
            parts.push(format!("+added ~-pulled {}", self.config.pull_window));
        }
        if self.config.show_icebergs {
            parts.push("ICE = iceberg candidate".to_owned());
        }
        (!parts.is_empty()).then(|| format!("{}, inferred", parts.join(", ")))
    }

    /// Lines explaining the liquidity readouts that are switched on.
    fn liquidity_notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.config.show_pull_stack {
            notes.push(format!(
                "+added ~-pulled over {} (pulled is inferred)",
                self.config.pull_window
            ));
        }
        if self.config.show_icebergs {
            notes.push(format!("ICE = Iceberg candidate, score. {ICEBERG_CAVEAT}"));
        }
        notes
    }

    pub fn book_change_notice(&self) -> Option<&'static str> {
        match self.book_changes.status() {
            BookChangeStatus::Suspended => {
                Some("Book changes suspended — sequence loss; awaiting snapshot resync")
            }
            BookChangeStatus::AwaitingSnapshot => {
                if self.trades.is_empty() {
                    None
                } else {
                    Some("Book changes awaiting depth snapshot")
                }
            }
            BookChangeStatus::Active => self
                .config
                .show_book_changes
                .then_some(ACTIVE_BOOK_CHANGES_NOTICE),
        }
    }

    pub fn view<'a>(&'a self, _timezone: data::UserTimezone) -> Element<'a, Message> {
        if self.is_empty() {
            let label = match self.book_changes.status() {
                BookChangeStatus::Active => "Waiting for data...",
                _ => self.book_change_notice().unwrap_or("Waiting for data..."),
            };
            return center(text(label).size(crate::style::text_size::TITLE)).into();
        }

        let canvas = Canvas::new(self)
            .width(iced::Length::Fill)
            .height(iced::Length::Fill);

        // Retained-trade delta readout: a complete number only when both
        // aggressor sides are covered and the footprint coverage flag is
        // clean; otherwise "Δ unavailable" instead of a fabricated number.
        let delta_complete = self.complete_delta().is_some();
        let delta_row = container(
            text(self.complete_delta_text())
                .size(crate::style::text_size::SMALL)
                .style(move |theme: &Theme| {
                    let palette = theme.extended_palette();
                    let color = if delta_complete {
                        palette.background.base.text
                    } else {
                        palette.warning.base.color
                    };
                    iced::widget::text::Style { color: Some(color) }
                }),
        )
        .width(iced::Length::Fill);

        let (follow_label, follow_message) = if self.pinned_bid.is_some() {
            ("Recentre", Message::Recentre)
        } else {
            ("Pin prices", Message::Pin)
        };
        let delta_row = iced::widget::row![
            delta_row,
            iced::widget::button(text(follow_label).size(crate::style::text_size::SMALL))
                .padding([1, 6])
                .on_press(follow_message),
        ]
        .align_y(Alignment::Center)
        .padding([4, 8]);

        let small = |content: String| {
            text(content)
                .size(crate::style::text_size::TINY)
                .font(style::AZERET_MONO)
        };
        let mut footer = iced::widget::column![].spacing(2);
        if self.config.show_liquidity_summary {
            for line in self.summary_lines().into_iter().flatten() {
                footer = footer.push(small(line));
            }
        }
        if let Some(note) = self.liquidity_note_line() {
            let details = container(small(self.liquidity_notes().join("\n")))
                .style(style::chart_info_tooltip)
                .padding([4, 8]);
            footer = footer.push(iced::widget::tooltip(
                small(note),
                details,
                iced::widget::tooltip::Position::Top,
            ));
        }
        let delta_row = iced::widget::column![
            container(footer).width(iced::Length::Fill).padding([0, 8]),
            delta_row
        ];

        if let Some(notice) = self.book_change_notice() {
            let status = self.book_changes.status();
            let banner = container(text(notice).size(crate::style::text_size::SMALL).style(
                move |theme: &Theme| {
                    let palette = theme.extended_palette();
                    let color = match status {
                        BookChangeStatus::Suspended => palette.danger.base.color,
                        BookChangeStatus::AwaitingSnapshot => palette.warning.base.color,
                        BookChangeStatus::Active => palette.secondary.strong.color,
                    };
                    iced::widget::text::Style { color: Some(color) }
                },
            ))
            .width(iced::Length::Fill)
            .padding([4, 8])
            .style(style::chart_modal);

            return container(iced::widget::column![banner, canvas, delta_row].spacing(2))
                .padding(padding::left(1).right(1).bottom(1))
                .into();
        }

        container(iced::widget::column![canvas, delta_row].spacing(2))
            .padding(padding::left(1).right(1).bottom(1))
            .into()
    }
}

pub struct Ladder {
    ticker_info: TickerInfo,
    pub config: Config,
    cache: canvas::Cache,
    last_tick: Instant,
    step: PriceStep,
    scroll_px: f32,
    /// Best bid at the moment the ladder was pinned; `None` follows the market.
    pinned_bid: Option<Price>,
    last_exchange_ts_ms: Option<UnixMs>,
    orderbook: [GroupedDepth; 2],
    book_changes: InferredBookTracker,
    liquidity: LiquidityTracker,
    liquidity_summary: Option<LiquiditySummary>,
    trades: TradeStore,
    pending_tick_size: Option<PriceStep>,
    raw_price_spread: Option<Price>,
    analytics_paused: bool,
    /// Trades are missing: the book goes on, trade-based studies wait.
    trade_studies_paused: bool,
    depth_synced: bool,
    demo_retention: bool,
    snapshot: Arc<LadderSnapshot>,
}

impl Ladder {
    fn normalize_min_trade_qty(min_qty: Qty) -> Qty {
        if min_qty.units > 0 {
            min_qty
        } else {
            Qty::ZERO
        }
    }

    pub fn new(config: Option<Config>, ticker_info: TickerInfo, step: PriceStep) -> Self {
        let mut config = config.unwrap_or_default();
        config.min_trade_qty = Self::normalize_min_trade_qty(config.min_trade_qty);
        let mut ladder = Self {
            trades: TradeStore::new(),
            config,
            ticker_info,
            cache: canvas::Cache::default(),
            last_tick: Instant::now(),
            step,
            scroll_px: 0.0,
            pinned_bid: None,
            last_exchange_ts_ms: None,
            orderbook: [GroupedDepth::new(), GroupedDepth::new()],
            book_changes: InferredBookTracker::new(),
            liquidity: LiquidityTracker::default(),
            liquidity_summary: None,
            raw_price_spread: None,
            pending_tick_size: None,
            trade_studies_paused: false,
            analytics_paused: false,
            depth_synced: false,
            demo_retention: false,
            snapshot: Arc::new(LadderSnapshot {
                instrument: ticker_info.instrument_id(),
                price_step: step,
                bids: BTreeMap::new(),
                asks: BTreeMap::new(),
                trade_bins: BTreeMap::new(),
                raw_spread: None,
                last_exchange_time: None,
                analytics_paused: false,
                depth_synced: false,
                book_change_status: BookChangeStatus::AwaitingSnapshot,
                bid_book_changes: BTreeMap::new(),
                ask_book_changes: BTreeMap::new(),
            }),
        };
        ladder.liquidity.set_window(ladder.config.pull_window);
        ladder.refresh_snapshot();
        ladder
    }

    fn refresh_snapshot(&mut self) {
        self.snapshot = Arc::new(LadderSnapshot {
            instrument: self.ticker_info.instrument_id(),
            price_step: self.tick_size(),
            bids: self.grouped_bids().clone(),
            asks: self.grouped_asks().clone(),
            trade_bins: self.filtered_trade_side_breakdowns(),
            raw_spread: self.raw_price_spread,
            last_exchange_time: self.last_exchange_ts_ms,
            analytics_paused: self.analytics_paused || self.trade_studies_paused,
            depth_synced: self.depth_synced,
            book_change_status: self.book_changes.status(),
            bid_book_changes: self.book_changes.bid_changes().clone(),
            ask_book_changes: self.book_changes.ask_changes().clone(),
        });
    }

    pub fn snapshot(&self) -> Arc<LadderSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub fn set_demo_retention(&mut self, enabled: bool) {
        self.demo_retention = enabled;
    }

    pub fn set_analytics_paused(&mut self, paused: bool) {
        let changed = self.analytics_paused != paused;
        if paused {
            let was_synced = self.depth_synced;
            let was_suspended = self.book_changes.status().is_suspended();
            self.analytics_paused = true;
            self.depth_synced = false;
            self.chase_tracker_mut(Side::Bid).reset();
            self.chase_tracker_mut(Side::Ask).reset();
            self.book_changes.suspend();
            self.liquidity.reset();
            self.liquidity_summary = None;
            if changed || was_synced || !was_suspended {
                self.refresh_snapshot();
                self.invalidate(Some(Instant::now()));
            }
        } else if changed {
            self.analytics_paused = false;
            self.refresh_snapshot();
            self.invalidate(Some(Instant::now()));
        }
    }

    pub fn set_trade_studies_paused(&mut self, paused: bool) {
        if self.trade_studies_paused != paused {
            self.trade_studies_paused = paused;
            self.liquidity.reset();
            self.refresh_snapshot();
            self.invalidate(Some(Instant::now()));
        }
    }

    pub fn resync_depth_snapshot(&mut self, depth: &Depth, update_t: UnixMs) {
        self.orderbook = [GroupedDepth::new(), GroupedDepth::new()];
        self.depth_synced = true;
        self.analytics_paused = false;
        self.apply_depth(depth, update_t, true);
    }

    pub fn clear_state(&mut self) {
        self.orderbook = [GroupedDepth::new(), GroupedDepth::new()];
        self.book_changes.reset_uninit();
        self.liquidity.clear();
        self.liquidity_summary = None;
        self.trades.clear();
        self.last_exchange_ts_ms = None;
        self.raw_price_spread = None;
        self.pending_tick_size = None;
        self.scroll_px = 0.0;
        self.pinned_bid = None;
        self.analytics_paused = false;
        self.trade_studies_paused = false;
        self.depth_synced = false;
        self.refresh_snapshot();
        self.invalidate(Some(Instant::now()));
    }

    /// Flags that trades are missing before the batch about to be inserted.
    pub fn mark_trade_gap(&mut self, resumed: &[Trade]) {
        // The newest trade ends the gap: a batch can also hold late trades.
        if let Some(resumed_at) = resumed.iter().map(|trade| trade.time).max() {
            self.trades.mark_gap(resumed_at);
            self.refresh_snapshot();
        }
    }

    pub fn insert_trades(&mut self, buffer: &[Trade]) {
        self.trades.insert_trades(buffer, self.step);
        if Self::tracks_liquidity(&self.config) && !self.trade_studies_paused {
            self.liquidity.on_trades(buffer, self.step);
        }
        self.refresh_snapshot();
    }

    pub fn insert_depth(&mut self, depth: &Depth, update_t: UnixMs) {
        self.apply_depth(depth, update_t, false);
    }

    fn apply_depth(&mut self, depth: &Depth, update_t: UnixMs, is_snapshot: bool) {
        if !is_snapshot && (!self.depth_synced || self.analytics_paused) {
            if self.analytics_paused {
                self.book_changes.suspend();
            }
            self.refresh_snapshot();
            self.invalidate(Some(Instant::now()));
            return;
        }

        let step_changed = if let Some(next) = self.pending_tick_size.take() {
            let changed = next != self.step;
            self.step = next;
            self.trades.rebuild_grouped(self.step);
            if changed {
                // The pin and its offset count rows of the previous step.
                self.scroll_px = 0.0;
                self.pinned_bid = None;
            }
            changed
        } else {
            false
        };

        let raw_best_bid = depth.bids.last_key_value().map(|(p, _)| *p);
        let raw_best_ask = depth.asks.first_key_value().map(|(p, _)| *p);
        self.raw_price_spread = match (raw_best_bid, raw_best_ask) {
            (Some(bid), Some(ask)) => Some(ask - bid),
            _ => None,
        };

        if self.config.show_chase_tracker && !self.analytics_paused {
            let max_int = CHASE_MIN_INTERVAL;
            self.chase_tracker_mut(Side::Bid)
                .update(raw_best_bid, true, update_t, max_int);
            self.chase_tracker_mut(Side::Ask)
                .update(raw_best_ask, false, update_t, max_int);
        } else {
            self.chase_tracker_mut(Side::Bid).reset();
            self.chase_tracker_mut(Side::Ask).reset();
        }

        let cleanup_ref = if self.demo_retention {
            self.trades.raw.back().map_or(update_t, |trade| trade.time)
        } else {
            update_t
        };
        if self
            .trades
            .maybe_cleanup(cleanup_ref, self.config.trade_retention, self.step)
        {
            self.invalidate(Some(Instant::now()));
        }

        self.regroup_from_depth(depth);
        let bids = &self.orderbook[Side::Bid.idx()].orders;
        let asks = &self.orderbook[Side::Ask.idx()].orders;
        if is_snapshot {
            self.book_changes.resync_from_snapshot(bids, asks);
        } else if step_changed {
            self.book_changes.rebaseline(bids, asks);
        } else {
            self.book_changes.derive_update(bids, asks);
        }
        if step_changed {
            self.liquidity.clear();
        } else if is_snapshot {
            self.liquidity.reset();
        }
        if Self::tracks_liquidity(&self.config) && !self.trade_studies_paused {
            self.liquidity.on_book(bids, asks, update_t);
        }
        self.liquidity_summary = self
            .config
            .show_liquidity_summary
            .then(|| {
                liquidity::liquidity_summary(
                    &depth.bids,
                    &depth.asks,
                    self.config.near_bps,
                    self.config.far_bps,
                )
            })
            .flatten();
        self.last_exchange_ts_ms = Some(update_t);
        self.refresh_snapshot();
    }

    /// Whether a print passes the large-print filter. Negative quantities
    /// never qualify (they are rejected by the grouped store as well); with
    /// the filter off every non-negative print qualifies.
    fn qualifies_as_large_print(&self, qty: Qty) -> bool {
        qty.units >= 0 && qty.units >= self.min_trade_qty().units
    }

    fn trade_bin_price(&self, trade: &Trade) -> Price {
        if trade.side.is_unknown() {
            trade.price.round_to_step(self.step)
        } else {
            trade
                .price
                .round_to_side_step(trade.side.is_sell(), self.step)
        }
    }

    /// Per-price trade side breakdowns over retained raw trades, restricted to
    /// prints qualifying under the large-print filter when active. Binning
    /// mirrors `KlineTrades::add_trade_to_side_bin`.
    fn filtered_trade_side_breakdowns(
        &self,
    ) -> BTreeMap<Price, data::snapshot::TradeSideBreakdown> {
        if self.min_trade_qty().units == 0 {
            return self.trades.price_side_breakdowns();
        }
        let mut out: BTreeMap<Price, data::snapshot::TradeSideBreakdown> = BTreeMap::new();
        for trade in &self.trades.raw {
            if !self.qualifies_as_large_print(trade.qty) {
                continue;
            }
            let price = self.trade_bin_price(trade);
            let entry = out.entry(price).or_default();
            match trade.side {
                exchange::AggressorSide::NativeBuy => {
                    entry.native_buy = saturating_add_qty(entry.native_buy, trade.qty);
                }
                exchange::AggressorSide::NativeSell => {
                    entry.native_sell = saturating_add_qty(entry.native_sell, trade.qty);
                }
                exchange::AggressorSide::InferredBuy => {
                    entry.inferred_buy = saturating_add_qty(entry.inferred_buy, trade.qty);
                }
                exchange::AggressorSide::InferredSell => {
                    entry.inferred_sell = saturating_add_qty(entry.inferred_sell, trade.qty);
                }
                exchange::AggressorSide::Unknown => {
                    entry.unknown = saturating_add_qty(entry.unknown, trade.qty);
                }
            }
        }
        out
    }

    fn breakdown_buy_sell(breakdown: &data::snapshot::TradeSideBreakdown) -> (Qty, Qty) {
        (
            saturating_add_qty(breakdown.native_buy, breakdown.inferred_buy),
            saturating_add_qty(breakdown.native_sell, breakdown.inferred_sell),
        )
    }

    /// Displayed executed-trade quantities at `price`: all prints when the
    /// large-print filter is off, qualifying prints only when it is on.
    fn trade_qty_at(&self, price: Price) -> (Qty, Qty) {
        if self.min_trade_qty().units > 0 {
            return self
                .filtered_trade_side_breakdowns()
                .get(&price)
                .map(Self::breakdown_buy_sell)
                .unwrap_or_default();
        }
        self.trades.trade_qty_at(price)
    }

    fn effective_delta_summary(&self) -> data::chart::kline::footprint::BarDeltaSummary {
        if self.min_trade_qty().units == 0 {
            return self.trades.grouped.bar_delta_summary();
        }
        let mut summary = data::chart::kline::footprint::BarDeltaSummary::default();
        for trade in &self.trades.raw {
            if self.qualifies_as_large_print(trade.qty) {
                summary.push_aggressor(trade.side, trade.qty);
            }
        }
        summary.incomplete |= self.trades.has_gap();
        summary
    }

    /// Complete buy-minus-sell delta over retained trades (restricted to
    /// qualifying prints when the large-print filter is active), or `None`
    /// when it must not be rendered as a complete number: no observed
    /// coverage (`event_count == 0`), incomplete coverage (the footprint
    /// `BarDeltaSummary::incomplete` flag — unknown-side, rejected, or
    /// saturated events), or either aggressor side missing (`buy_count`
    /// or `sell_count` is zero).
    pub fn complete_delta(&self) -> Option<Qty> {
        let summary = self.effective_delta_summary();
        if summary.event_count == 0
            || summary.incomplete
            || summary.buy_count == 0
            || summary.sell_count == 0
        {
            return None;
        }
        Some(summary.delta)
    }

    /// `complete_delta` formatted for display, or [`UNAVAILABLE_DELTA_TEXT`]
    /// when no complete delta exists.
    pub fn complete_delta_text(&self) -> String {
        match self.complete_delta() {
            Some(delta) if delta > Qty::ZERO => {
                format!("Δ +{}", self.format_quantity(delta))
            }
            Some(delta) => format!("Δ {}", self.format_quantity(delta)),
            None => UNAVAILABLE_DELTA_TEXT.to_string(),
        }
    }

    pub fn last_update(&self) -> Instant {
        self.last_tick
    }

    fn grouped_asks(&self) -> &BTreeMap<Price, Qty> {
        &self.orderbook[Side::Ask.idx()].orders
    }

    fn grouped_bids(&self) -> &BTreeMap<Price, Qty> {
        &self.orderbook[Side::Bid.idx()].orders
    }

    fn chase_tracker(&self, side: Side) -> &ChaseTracker {
        &self.orderbook[side.idx()].chase
    }

    fn chase_tracker_mut(&mut self, side: Side) -> &mut ChaseTracker {
        &mut self.orderbook[side.idx()].chase
    }

    fn best_price(&self, side: Side) -> Option<Price> {
        self.orderbook[side.idx()].best_price(side)
    }

    pub fn min_tick_size(&self) -> f32 {
        self.ticker_info.tick_step().to_f32_lossy()
    }

    pub fn tick_size(&self) -> PriceStep {
        self.pending_tick_size.unwrap_or(self.step)
    }

    pub fn set_tick_size(&mut self, step: PriceStep) {
        self.pending_tick_size = Some(step);
        self.invalidate(Some(Instant::now()));
    }

    pub fn min_trade_qty(&self) -> Qty {
        Self::normalize_min_trade_qty(self.config.min_trade_qty)
    }

    /// Sets the large-print filter minimum trade size. Prints smaller than
    /// `min_qty` are hidden from the trade columns and snapshot bins;
    /// `Qty::ZERO` (and any negative value, normalized to zero) disables the
    /// filter.
    pub fn set_min_trade_qty(&mut self, min_qty: Qty) {
        let normalized = Self::normalize_min_trade_qty(min_qty);
        if self.config.min_trade_qty != normalized {
            self.config.min_trade_qty = normalized;
            self.invalidate(Some(Instant::now()));
        }
    }

    /// Applies an updated visual configuration, normalizing `min_trade_qty`,
    /// resetting chase trackers if disabled, and republishing the snapshot.
    pub fn set_config(&mut self, mut config: Config) {
        config.min_trade_qty = Self::normalize_min_trade_qty(config.min_trade_qty);
        // Nothing was measured while switched off, so start over.
        if !Self::tracks_liquidity(&config) || !Self::tracks_liquidity(&self.config) {
            self.liquidity.clear();
        }
        if !config.show_liquidity_summary
            || (config.near_bps, config.far_bps) != (self.config.near_bps, self.config.far_bps)
        {
            self.liquidity_summary = None;
        }
        self.liquidity.set_window(config.pull_window);
        self.config = config;
        if !self.config.show_chase_tracker {
            self.chase_tracker_mut(Side::Bid).reset();
            self.chase_tracker_mut(Side::Ask).reset();
        }
        self.invalidate(Some(Instant::now()));
    }

    pub fn set_show_chase_tracker(&mut self, enabled: bool) {
        if self.config.show_chase_tracker != enabled {
            self.config.show_chase_tracker = enabled;
            if !enabled {
                self.chase_tracker_mut(Side::Bid).reset();
                self.chase_tracker_mut(Side::Ask).reset();
            }

            self.invalidate(Some(Instant::now()));
        }
    }

    fn regroup_from_depth(&mut self, depth: &Depth) {
        let step = self.step;

        self.orderbook[Side::Ask.idx()].regroup_from_raw(&depth.asks, Side::Ask, step);
        self.orderbook[Side::Bid.idx()].regroup_from_raw(&depth.bids, Side::Bid, step);
    }

    pub fn invalidate(&mut self, now: Option<Instant>) {
        self.config.min_trade_qty = Self::normalize_min_trade_qty(self.config.min_trade_qty);
        self.refresh_snapshot();
        self.cache.clear();
        if let Some(now) = now {
            self.last_tick = now;
        }
    }

    fn format_price(&self, price: Price) -> String {
        let precision = self.ticker_info.min_ticksize;
        price.to_string(precision)
    }

    fn format_quantity(&self, qty: Qty) -> String {
        data::util::abbr_large_numbers(qty.to_f64())
    }
}

impl canvas::Program<Message> for Ladder {
    type State = ();

    fn update(
        &self,
        _state: &mut Self::State,
        event: &iced::Event,
        bounds: iced::Rectangle,
        cursor: iced_core::mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        let _cursor_position = cursor.position_in(bounds)?;

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Middle)) => {
                Some(canvas::Action::publish(Message::Recentre).and_capture())
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let scroll_amount = match delta {
                    mouse::ScrollDelta::Lines { y, .. } => -(*y) * ROW_HEIGHT,
                    mouse::ScrollDelta::Pixels { y, .. } => -*y,
                };

                Some(canvas::Action::publish(Message::Scrolled(scroll_amount)).and_capture())
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: iced_core::mouse::Cursor,
    ) -> Vec<iced::widget::canvas::Geometry<Renderer>> {
        let palette = theme.extended_palette();

        let text_color = palette.background.base.text;
        let bid_color = palette.success.base.color;
        let ask_color = palette.danger.base.color;
        let inferred_delta_color = palette.warning.base.color;

        let divider_color = style::split_ruler(theme).color;

        let orderbook_visual = self.cache.draw(renderer, bounds.size(), |frame| {
            if let Some(grid) = self.build_price_grid() {
                let layout = self.price_layout_for(bounds.width, &grid);
                let cols = self.column_ranges(bounds.width, layout.price_px);

                let (visible_rows, maxima) = self.visible_rows(bounds, &grid);

                let mut spread_row: Option<(f32, f32)> = None;
                let mut best_bid_y: Option<f32> = None;
                let mut best_ask_y: Option<f32> = None;

                for visible_row in visible_rows.iter() {
                    match visible_row.row {
                        DomRow::Ask { price, .. }
                            if Some(price)
                                == self.grouped_asks().first_key_value().map(|(p, _)| *p) =>
                        {
                            best_ask_y = Some(visible_row.y);
                        }
                        DomRow::Bid { price, .. }
                            if Some(price)
                                == self.grouped_bids().last_key_value().map(|(p, _)| *p) =>
                        {
                            best_bid_y = Some(visible_row.y);
                        }
                        _ => {}
                    }

                    match visible_row.row {
                        DomRow::Ask { price, qty } => {
                            let (bid_change, ask_change) = self.row_book_changes(price);
                            self.draw_row(
                                frame,
                                visible_row.y,
                                price,
                                qty,
                                false,
                                ask_color,
                                text_color,
                                maxima.vis_max_order_qty,
                                visible_row.buy_t,
                                visible_row.sell_t,
                                maxima.vis_max_trade_qty,
                                bid_color,
                                ask_color,
                                inferred_delta_color,
                                bid_change,
                                ask_change,
                                &cols,
                            );
                            self.draw_liquidity(
                                frame,
                                visible_row.y,
                                price,
                                qty,
                                false,
                                &cols,
                                inferred_delta_color,
                            );
                        }
                        DomRow::Bid { price, qty } => {
                            let (bid_change, ask_change) = self.row_book_changes(price);
                            self.draw_row(
                                frame,
                                visible_row.y,
                                price,
                                qty,
                                true,
                                bid_color,
                                text_color,
                                maxima.vis_max_order_qty,
                                visible_row.buy_t,
                                visible_row.sell_t,
                                maxima.vis_max_trade_qty,
                                bid_color,
                                ask_color,
                                inferred_delta_color,
                                bid_change,
                                ask_change,
                                &cols,
                            );
                            self.draw_liquidity(
                                frame,
                                visible_row.y,
                                price,
                                qty,
                                true,
                                &cols,
                                inferred_delta_color,
                            );
                        }
                        DomRow::Spread => {
                            if let Some(spread) = self.raw_price_spread {
                                let min_ticksize = self.ticker_info.min_ticksize;
                                spread_row = Some((visible_row.y, visible_row.y + ROW_HEIGHT));

                                let spread = spread.round_to_min_tick(min_ticksize);
                                let content = format!("Spread: {}", spread.to_string(min_ticksize));
                                frame.fill_text(Text {
                                    content,
                                    position: Point::new(
                                        bounds.width / 2.0,
                                        visible_row.y + ROW_HEIGHT / 2.0,
                                    ),
                                    color: palette.secondary.strong.color,
                                    size: style::text_size::TINY.into(),
                                    font: style::AZERET_MONO,
                                    align_x: Alignment::Center.into(),
                                    align_y: Alignment::Center.into(),
                                    ..Default::default()
                                });
                            }
                        }
                        DomRow::CenterDivider => {
                            let y_mid = visible_row.y + ROW_HEIGHT / 2.0 - 0.5;

                            frame.fill_rectangle(
                                Point::new(0.0, y_mid),
                                Size::new(bounds.width, 1.0),
                                divider_color,
                            );
                        }
                    }
                }

                if self.config.show_chase_tracker {
                    let left_gap_mid_x = cols.sell.1 + (layout.inside_pad_px + COL_PADDING) * 0.5;
                    let right_gap_mid_x = cols.buy.0 - (layout.inside_pad_px + COL_PADDING) * 0.5;

                    self.draw_chase_trail(
                        frame,
                        &grid,
                        bounds,
                        self.chase_tracker(Side::Bid),
                        right_gap_mid_x,
                        best_ask_y.map(|y| y + ROW_HEIGHT / 2.0),
                        palette.success.weak.color,
                        true, // is_bid
                    );
                    self.draw_chase_trail(
                        frame,
                        &grid,
                        bounds,
                        self.chase_tracker(Side::Ask),
                        left_gap_mid_x,
                        best_bid_y.map(|y| y + ROW_HEIGHT / 2.0),
                        palette.danger.weak.color,
                        false,
                    );
                }

                // Price column vertical dividers with a gap over the spread row (if visible)
                let mut draw_vsplit = |x: f32, gap: Option<(f32, f32)>| {
                    let x = x.floor() + 0.5;
                    match gap {
                        Some((top, bottom)) => {
                            if top > 0.0 {
                                frame.fill_rectangle(
                                    Point::new(x, 0.0),
                                    Size::new(1.0, top.max(0.0)),
                                    divider_color,
                                );
                            }
                            if bottom < bounds.height {
                                frame.fill_rectangle(
                                    Point::new(x, bottom),
                                    Size::new(1.0, (bounds.height - bottom).max(0.0)),
                                    divider_color,
                                );
                            }
                        }
                        None => {
                            frame.fill_rectangle(
                                Point::new(x, 0.0),
                                Size::new(1.0, bounds.height),
                                divider_color,
                            );
                        }
                    }
                };
                draw_vsplit(cols.sell.1, spread_row);
                draw_vsplit(cols.buy.0, spread_row);

                if let Some((top, bottom)) = spread_row {
                    let y_top: f32 = top.floor() + 0.5;
                    let y_bot = bottom.floor() + 0.5;

                    frame.fill_rectangle(
                        Point::new(0.0, y_top),
                        Size::new(cols.sell.1, 1.0),
                        divider_color,
                    );
                    frame.fill_rectangle(
                        Point::new(0.0, y_bot),
                        Size::new(cols.sell.1, 1.0),
                        divider_color,
                    );

                    frame.fill_rectangle(
                        Point::new(cols.buy.0, y_top),
                        Size::new(bounds.width - cols.buy.0, 1.0),
                        divider_color,
                    );
                    frame.fill_rectangle(
                        Point::new(cols.buy.0, y_bot),
                        Size::new(bounds.width - cols.buy.0, 1.0),
                        divider_color,
                    );
                }
            }
        });

        vec![orderbook_visual]
    }
}

#[derive(Default)]
struct Maxima {
    vis_max_order_qty: f32,
    vis_max_trade_qty: f32,
}

struct VisibleRow {
    row: DomRow,
    y: f32,
    buy_t: Qty,
    sell_t: Qty,
}

struct ColumnRanges {
    bid_order: (f32, f32),
    sell: (f32, f32),
    price: (f32, f32),
    buy: (f32, f32),
    ask_order: (f32, f32),
}

struct PriceLayout {
    price_px: f32,
    inside_pad_px: f32,
}

impl Ladder {
    // [BidOrderQty][SellQty][ Price ][BuyQty][AskOrderQty]
    const NUMBER_OF_COLUMN_GAPS: f32 = 4.0;

    fn price_sample_text(&self, grid: &PriceGrid) -> String {
        let a = self.format_price(grid.best_ask);
        let b = self.format_price(grid.best_bid);
        if a.len() >= b.len() { a } else { b }
    }

    fn mono_text_width_px(text_len: usize) -> f32 {
        (text_len as f32) * TEXT_SIZE * MONO_CHAR_ADVANCE
    }

    fn price_layout_for(&self, total_width: f32, grid: &PriceGrid) -> PriceLayout {
        let sample = self.price_sample_text(grid);
        let text_px = Self::mono_text_width_px(sample.len());

        let desired_total_gap = CHASE_CIRCLE_RADIUS * 2.0 + 4.0;
        let inside_pad_px = PRICE_TEXT_SIDE_PAD_MIN
            .max(desired_total_gap - COL_PADDING)
            .max(0.0);

        let price_px = (text_px + 2.0 * inside_pad_px).min(total_width.max(0.0));

        PriceLayout {
            price_px,
            inside_pad_px,
        }
    }

    fn column_ranges(&self, width: f32, price_px: f32) -> ColumnRanges {
        let total_gutter_width = COL_PADDING * Self::NUMBER_OF_COLUMN_GAPS;
        let usable_width = (width - total_gutter_width).max(0.0);

        let price_width = price_px.min(usable_width);

        let rest = (usable_width - price_width).max(0.0);
        let rest_ratio = ORDER_QTY_COLS_WIDTH + TRADE_QTY_COLS_WIDTH; // 0.80

        let order_share = if rest_ratio > 0.0 {
            (ORDER_QTY_COLS_WIDTH / rest_ratio) * rest
        } else {
            0.0
        };
        let trade_share = if rest_ratio > 0.0 {
            (TRADE_QTY_COLS_WIDTH / rest_ratio) * rest
        } else {
            0.0
        };

        let bid_order_width = order_share * 0.5;
        let sell_trades_width = trade_share * 0.5;
        let buy_trades_width = trade_share * 0.5;
        let ask_order_width = order_share * 0.5;

        let mut cursor_x = 0.0;

        let bid_order_end = cursor_x + bid_order_width;
        let bid_order_range = (cursor_x, bid_order_end);
        cursor_x = bid_order_end + COL_PADDING;

        let sell_trades_end = cursor_x + sell_trades_width;
        let sell_trades_range = (cursor_x, sell_trades_end);
        cursor_x = sell_trades_end + COL_PADDING;

        let price_end = cursor_x + price_width;
        let price_range = (cursor_x, price_end);
        cursor_x = price_end + COL_PADDING;

        let buy_trades_end = cursor_x + buy_trades_width;
        let buy_trades_range = (cursor_x, buy_trades_end);
        cursor_x = buy_trades_end + COL_PADDING;

        let ask_order_end = cursor_x + ask_order_width;
        let ask_order_range = (cursor_x, ask_order_end);

        ColumnRanges {
            bid_order: bid_order_range,
            sell: sell_trades_range,
            price: price_range,
            buy: buy_trades_range,
            ask_order: ask_order_range,
        }
    }

    fn row_book_changes(
        &self,
        price: Price,
    ) -> (Option<InferredBookChange>, Option<InferredBookChange>) {
        // Windowed pulling and stacking takes the place of per-update changes.
        if !self.config.show_book_changes
            || self.config.show_pull_stack
            || !self.book_changes.status().is_active()
        {
            return (None, None);
        }
        // An iceberg label takes the same spot in its cell.
        let shown = |side: Side, change: Option<&InferredBookChange>| {
            let iceberg =
                self.config.show_icebergs && self.liquidity.iceberg_at(side, price).is_some();
            change.copied().filter(|_| !iceberg)
        };
        (
            shown(Side::Bid, self.book_changes.bid_changes().get(&price)),
            shown(Side::Ask, self.book_changes.ask_changes().get(&price)),
        )
    }

    fn format_book_change(&self, change: InferredBookChange) -> (String, bool) {
        let abs = self.format_quantity(change.abs_delta());
        if change.is_increase() {
            (format!("{INFERRED_BOOK_CHANGE_MARKER}+{abs}"), true)
        } else {
            (format!("{INFERRED_BOOK_CHANGE_MARKER}-{abs}"), false)
        }
    }

    fn fit_book_change_text(
        &self,
        change: InferredBookChange,
        col_width: f32,
        occupied_chars: usize,
    ) -> Option<String> {
        let (delta_txt, is_inc) = self.format_book_change(change);
        let fits = |txt: &str| {
            col_width >= Self::mono_text_width_px(occupied_chars + txt.chars().count()) + 14.0
        };
        if fits(&delta_txt) {
            return Some(delta_txt);
        }
        let compact = format!(
            "{INFERRED_BOOK_CHANGE_MARKER}{}",
            if is_inc { "+" } else { "-" }
        );
        fits(&compact).then_some(compact)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_book_change(
        &self,
        frame: &mut iced::widget::canvas::Frame,
        y: f32,
        change: Option<InferredBookChange>,
        col_range: (f32, f32),
        occupied_chars: usize,
        x_anchor: f32,
        align: Alignment,
        inferred_delta_color: iced::Color,
    ) {
        let Some(change) = change else {
            return;
        };
        let col_width = col_range.1 - col_range.0;
        if let Some(delta_txt) = self.fit_book_change_text(change, col_width, occupied_chars) {
            Self::draw_cell_text(frame, &delta_txt, x_anchor, y, inferred_delta_color, align);
        }
    }

    /// Longest to shortest text for what happened at one side of a price.
    /// The caller draws the first that fits.
    fn liquidity_labels(&self, side: Side, price: Price) -> Vec<String> {
        if let Some(iceberg) = self
            .config
            .show_icebergs
            .then(|| self.liquidity.iceberg_at(side, price))
            .flatten()
        {
            return vec![format!("ICE {}", iceberg.score), "ICE".to_owned()];
        }
        if !self.config.show_pull_stack {
            return Vec::new();
        }
        let Some(flow) = self.liquidity.flow_at(side, price) else {
            return Vec::new();
        };
        self.pull_stack_labels(flow)
    }

    fn pull_stack_labels(&self, flow: LevelFlow) -> Vec<String> {
        let marker = INFERRED_BOOK_CHANGE_MARKER;
        let (added, pulled) = (flow.added, flow.pulled());
        let added_text = format!("+{}", self.format_quantity(added));
        let pulled_text = format!("{marker}-{}", self.format_quantity(pulled));
        match (added.units > 0, pulled.units > 0) {
            (false, false) => Vec::new(),
            (true, false) => vec![added_text],
            (false, true) => vec![pulled_text],
            (true, true) => vec![format!("{added_text} {pulled_text}"), pulled_text],
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_liquidity(
        &self,
        frame: &mut iced::widget::canvas::Frame,
        y: f32,
        price: Price,
        order_qty: Qty,
        is_bid_row: bool,
        cols: &ColumnRanges,
        color: iced::Color,
    ) {
        if !Self::tracks_liquidity(&self.config) {
            return;
        }
        let qty_chars = self.format_quantity(order_qty).chars().count();
        for side in [Side::Bid, Side::Ask] {
            let (range, x, align) = if side.is_bid() {
                (cols.bid_order, cols.bid_order.1 - 6.0, Alignment::End)
            } else {
                (cols.ask_order, cols.ask_order.0 + 6.0, Alignment::Start)
            };
            let occupied = if side.is_bid() == is_bid_row {
                qty_chars + 1
            } else {
                0
            };
            let fits = |label: &String| {
                range.1 - range.0
                    >= Self::mono_text_width_px(occupied + label.chars().count()) + 14.0
            };
            if let Some(label) = self.liquidity_labels(side, price).into_iter().find(fits) {
                Self::draw_cell_text(frame, &label, x, y, color, align);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_row(
        &self,
        frame: &mut iced::widget::canvas::Frame,
        y: f32,
        price: Price,
        order_qty: Qty,
        is_bid: bool,
        side_color: iced::Color,
        text_color: iced::Color,
        max_order_qty: f32,
        trade_buy_qty: Qty,
        trade_sell_qty: Qty,
        max_trade_qty: f32,
        trade_buy_color: iced::Color,
        trade_sell_color: iced::Color,
        inferred_delta_color: iced::Color,
        bid_change: Option<InferredBookChange>,
        ask_change: Option<InferredBookChange>,
        cols: &ColumnRanges,
    ) {
        let order_qty_f32 = order_qty.to_f32_lossy();
        let trade_buy_qty_f32 = trade_buy_qty.to_f32_lossy();
        let trade_sell_qty_f32 = trade_sell_qty.to_f32_lossy();
        let qty_txt = if self.is_depth_known(price, is_bid) {
            self.format_quantity(order_qty)
        } else {
            UNKNOWN_DEPTH_TEXT.to_owned()
        };
        let qty_chars = qty_txt.chars().count();

        if is_bid {
            Self::fill_bar(
                frame,
                cols.bid_order,
                y,
                ROW_HEIGHT,
                order_qty_f32,
                max_order_qty,
                side_color,
                true,
                0.20,
            );
            let x_text = cols.bid_order.0 + 6.0;
            Self::draw_cell_text(frame, &qty_txt, x_text, y, text_color, Alignment::Start);
        } else {
            Self::fill_bar(
                frame,
                cols.ask_order,
                y,
                ROW_HEIGHT,
                order_qty_f32,
                max_order_qty,
                side_color,
                false,
                0.20,
            );
            let x_text = cols.ask_order.1 - 6.0;
            Self::draw_cell_text(frame, &qty_txt, x_text, y, text_color, Alignment::End);
        }

        self.draw_book_change(
            frame,
            y,
            bid_change,
            cols.bid_order,
            if is_bid { qty_chars + 1 } else { 0 },
            cols.bid_order.1 - 6.0,
            Alignment::End,
            inferred_delta_color,
        );

        self.draw_book_change(
            frame,
            y,
            ask_change,
            cols.ask_order,
            if !is_bid { qty_chars + 1 } else { 0 },
            cols.ask_order.0 + 6.0,
            Alignment::Start,
            inferred_delta_color,
        );

        // Sell trades (right-to-left)
        Self::fill_bar(
            frame,
            cols.sell,
            y,
            ROW_HEIGHT,
            trade_sell_qty_f32,
            max_trade_qty,
            trade_sell_color,
            false,
            0.30,
        );
        let sell_txt = if trade_sell_qty_f32 > 0.0 {
            self.format_quantity(trade_sell_qty)
        } else {
            "".into()
        };
        Self::draw_cell_text(
            frame,
            &sell_txt,
            cols.sell.1 - 6.0,
            y,
            text_color,
            Alignment::End,
        );

        // Buy trades (left-to-right)
        Self::fill_bar(
            frame,
            cols.buy,
            y,
            ROW_HEIGHT,
            trade_buy_qty_f32,
            max_trade_qty,
            trade_buy_color,
            true,
            0.30,
        );
        let buy_txt = if trade_buy_qty_f32 > 0.0 {
            self.format_quantity(trade_buy_qty)
        } else {
            "".into()
        };
        Self::draw_cell_text(
            frame,
            &buy_txt,
            cols.buy.0 + 6.0,
            y,
            text_color,
            Alignment::Start,
        );

        // Price
        let price_text = self.format_price(price);
        let price_x_center = (cols.price.0 + cols.price.1) * 0.5;
        Self::draw_cell_text(
            frame,
            &price_text,
            price_x_center,
            y,
            side_color,
            Alignment::Center,
        );
    }

    fn fill_bar(
        frame: &mut iced::widget::canvas::Frame,
        (x_start, x_end): (f32, f32),
        y: f32,
        height: f32,
        value: f32,
        scale_value_max: f32,
        color: iced::Color,
        from_left: bool,
        alpha: f32,
    ) {
        if scale_value_max <= 0.0 || value <= 0.0 {
            return;
        }
        let col_width = x_end - x_start;

        let mut bar_width = (value / scale_value_max) * col_width.max(1.0);
        bar_width = bar_width.min(col_width);
        let bar_x = if from_left {
            x_start
        } else {
            x_end - bar_width
        };

        frame.fill_rectangle(
            Point::new(bar_x, y),
            Size::new(bar_width, height),
            iced::Color { a: alpha, ..color },
        );
    }

    fn draw_cell_text(
        frame: &mut iced::widget::canvas::Frame,
        text: &str,
        x_anchor: f32,
        y: f32,
        color: iced::Color,
        align: Alignment,
    ) {
        frame.fill_text(Text {
            content: text.to_string(),
            position: Point::new(x_anchor, y + ROW_HEIGHT / 2.0),
            color,
            size: TEXT_SIZE.into(),
            font: style::AZERET_MONO,
            align_x: align.into(),
            align_y: Alignment::Center.into(),
            ..Default::default()
        });
    }

    fn draw_chase_trail(
        &self,
        frame: &mut iced::widget::canvas::Frame,
        grid: &PriceGrid,
        bounds: Rectangle,
        tracker: &ChaseTracker,
        pos_x: f32,
        best_offer_y: Option<f32>,
        color: iced::Color,
        is_bid: bool,
    ) {
        let radius = CHASE_CIRCLE_RADIUS;
        if let Some((start_p_raw, end_p_raw, alpha)) = tracker.segment() {
            let start_p = start_p_raw.round_to_side_step(is_bid, grid.tick);
            let end_p = end_p_raw.round_to_side_step(is_bid, grid.tick);

            let color = color.scale_alpha(alpha);
            let stroke_w = 2.0;
            let pad_to_circle = radius + stroke_w * 0.5;

            let start_y = self.price_to_screen_y(start_p, grid, bounds.height);
            let end_y = self
                .price_to_screen_y(end_p, grid, bounds.height)
                .or(best_offer_y);

            if let Some(end_y) = end_y {
                if let Some(start_y) = start_y {
                    let dy = end_y - start_y;
                    if dy.abs() > pad_to_circle {
                        let line_end_y = end_y - dy.signum() * pad_to_circle;
                        let line_path =
                            Path::line(Point::new(pos_x, start_y), Point::new(pos_x, line_end_y));
                        frame.stroke(
                            &line_path,
                            Stroke::default().with_color(color).with_width(stroke_w),
                        );
                    }
                }

                let circle = &Path::circle(Point::new(pos_x, end_y), radius);
                frame.fill(circle, color);
            }
        }
    }

    fn build_price_grid(&self) -> Option<PriceGrid> {
        let best_bid = match (self.best_price(Side::Bid), self.best_price(Side::Ask)) {
            (Some(bb), _) => bb,
            (None, Some(ba)) => ba.checked_add_steps(-1, self.step)?,
            (None, None) => {
                let (min_t, max_t) = self.trades.price_range()?;
                let steps = Price::steps_between_inclusive(min_t, max_t, self.step).unwrap_or(1);
                max_t.checked_add_steps(-(steps as i64 / 2), self.step)?
            }
        };
        let best_ask = best_bid.checked_add_steps(1, self.step)?;

        Some(PriceGrid {
            best_bid,
            best_ask,
            tick: self.step,
        })
    }

    /// Scroll distance from the market. While pinned, it also cancels how far
    /// the best bid has moved since, so each price keeps its place on screen.
    fn scroll_offset(&self, grid: &PriceGrid) -> f32 {
        let moved_rows = self.pinned_bid.map_or(0, |pinned| {
            (grid.best_bid.units - pinned.units) / grid.tick.units.max(1)
        });
        self.scroll_px + moved_rows as f32 * ROW_HEIGHT
    }

    /// Whether the received book reaches `price`. Past its last level nothing
    /// was received, which is not the same as no orders.
    fn is_depth_known(&self, price: Price, is_bid: bool) -> bool {
        if is_bid {
            self.grouped_bids()
                .first_key_value()
                .is_some_and(|(deepest, _)| price >= *deepest)
        } else {
            self.grouped_asks()
                .last_key_value()
                .is_some_and(|(deepest, _)| price <= *deepest)
        }
    }

    fn visible_rows(&self, bounds: Rectangle, grid: &PriceGrid) -> (Vec<VisibleRow>, Maxima) {
        let asks_grouped = self.grouped_asks();
        let bids_grouped = self.grouped_bids();

        // Large-print filter: recompute qualifying-print quantities once for
        // all visible rows instead of rescanning retained trades per row.
        let filtered_trades =
            (self.min_trade_qty().units > 0).then(|| self.filtered_trade_side_breakdowns());

        let mut visible: Vec<VisibleRow> = Vec::new();
        let mut maxima = Maxima::default();

        let mid_screen_y = bounds.height * 0.5;
        let scroll = self.scroll_offset(grid);

        let y0 = mid_screen_y + PriceGrid::top_y(0) - scroll;
        let idx_top = ((0.0 - y0) / ROW_HEIGHT).floor() as i32;

        let rows_needed = (bounds.height / ROW_HEIGHT).ceil() as i32 + 1;
        let idx_bottom = idx_top + rows_needed;

        for idx in idx_top..=idx_bottom {
            if idx == 0 {
                let top_y_screen = mid_screen_y + PriceGrid::top_y(0) - scroll;
                if top_y_screen < bounds.height && top_y_screen + ROW_HEIGHT > 0.0 {
                    let row = if self.config.show_spread
                        && self.ticker_info.exchange().is_depth_client_aggr()
                    {
                        DomRow::Spread
                    } else {
                        DomRow::CenterDivider
                    };

                    visible.push(VisibleRow {
                        row,
                        y: top_y_screen,
                        buy_t: Qty::default(),
                        sell_t: Qty::default(),
                    });
                }
                continue;
            }

            let Some(price) = grid.index_to_price(idx) else {
                continue;
            };

            let is_bid = idx > 0;
            let order_qty = if is_bid {
                bids_grouped.get(&price).copied().unwrap_or_default()
            } else {
                asks_grouped.get(&price).copied().unwrap_or_default()
            };

            let top_y_screen = mid_screen_y + PriceGrid::top_y(idx) - scroll;
            if top_y_screen >= bounds.height || top_y_screen + ROW_HEIGHT <= 0.0 {
                continue;
            }

            maxima.vis_max_order_qty = maxima.vis_max_order_qty.max(order_qty.to_f32_lossy());
            let (buy_t, sell_t) = match &filtered_trades {
                Some(map) => map
                    .get(&price)
                    .map(Self::breakdown_buy_sell)
                    .unwrap_or_default(),
                None => self.trade_qty_at(price),
            };
            maxima.vis_max_trade_qty = maxima
                .vis_max_trade_qty
                .max(buy_t.to_f32_lossy().max(sell_t.to_f32_lossy()));

            let row = if is_bid {
                DomRow::Bid {
                    price,
                    qty: order_qty,
                }
            } else {
                DomRow::Ask {
                    price,
                    qty: order_qty,
                }
            };

            visible.push(VisibleRow {
                row,
                y: top_y_screen,
                buy_t,
                sell_t,
            });
        }

        visible.sort_by(|a, b| a.y.total_cmp(&b.y));
        (visible, maxima)
    }

    fn price_to_screen_y(&self, price: Price, grid: &PriceGrid, bounds_height: f32) -> Option<f32> {
        let mid_screen_y = bounds_height * 0.5;
        let scroll = self.scroll_offset(grid);

        let idx = if price >= grid.best_ask {
            let steps = Price::steps_between_inclusive(grid.best_ask, price, grid.tick)?;
            -(steps as i32)
        } else if price <= grid.best_bid {
            let steps = Price::steps_between_inclusive(price, grid.best_bid, grid.tick)?;
            steps as i32
        } else {
            return Some(mid_screen_y - scroll);
        };

        let y = mid_screen_y + PriceGrid::top_y(idx) - scroll + ROW_HEIGHT / 2.0;
        Some(y)
    }
}

enum DomRow {
    Ask { price: Price, qty: Qty },
    Spread,
    CenterDivider,
    Bid { price: Price, qty: Qty },
}

struct PriceGrid {
    best_bid: Price,
    best_ask: Price,
    tick: PriceStep,
}

impl PriceGrid {
    /// Returns None for index 0 (spread row)
    fn index_to_price(&self, idx: i32) -> Option<Price> {
        if idx == 0 {
            return None;
        }
        if idx > 0 {
            let off = (idx - 1) as i64; // 1 => best_bid, 2 => best_bid - 1 tick
            self.best_bid.checked_add_steps(-off, self.tick)
        } else {
            let off = (-1 - idx) as i64; // -1 => best_ask, -2 => best_ask + 1 tick
            self.best_ask.checked_add_steps(off, self.tick)
        }
    }

    fn top_y(idx: i32) -> f32 {
        (idx as f32) * ROW_HEIGHT - ROW_HEIGHT * 0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use data::panel::ladder::{BookChangeStatus, InferredBookChange};
    use exchange::Ticker;
    use exchange::adapter::Exchange;
    use exchange::unit::MinTicksize;

    fn test_ticker() -> TickerInfo {
        TickerInfo::new(
            Ticker::new("BTCUSDT", Exchange::BinanceLinear),
            1.0,
            0.001,
            None,
        )
    }

    fn make_depth(bids: &[(f64, f64)], asks: &[(f64, f64)]) -> Depth {
        Depth {
            bids: bids
                .iter()
                .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
                .collect(),
            asks: asks
                .iter()
                .map(|(p, q)| (Price::from_f64(*p), Qty::from_f64(*q)))
                .collect(),
        }
    }

    fn assert_no_order_identity_claims(copy: &str) {
        let lower = copy.to_ascii_lowercase();
        for forbidden in [
            "order id",
            "order_id",
            "individual order",
            "single order",
            "order placed",
            "order cancelled",
            "order canceled",
            "order modified",
            "queue position",
            "own order",
        ] {
            assert!(
                !lower.contains(forbidden),
                "ladder UI copy must not claim individual order identity ({forbidden:?}): {copy:?}"
            );
        }
    }

    #[test]
    fn ladder_derives_inferred_changes_suspends_on_sequence_loss_and_resyncs_from_snapshot() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let mut ladder = Ladder::new(None, ti, step);

        assert_eq!(
            ladder.snapshot().book_change_status,
            BookChangeStatus::AwaitingSnapshot
        );
        assert!(ladder.snapshot().bid_book_changes.is_empty());
        assert!(ladder.snapshot().ask_book_changes.is_empty());

        // Incremental depth before snapshot must not produce inferred changes.
        let pre = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        ladder.insert_depth(&pre, UnixMs::from_millis(100));
        assert!(ladder.snapshot().bid_book_changes.is_empty());
        assert!(ladder.snapshot().ask_book_changes.is_empty());
        assert_ne!(
            ladder.snapshot().book_change_status,
            BookChangeStatus::Active
        );

        // Snapshot resync establishes baseline with empty derived changes.
        let snap1 = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        ladder.resync_depth_snapshot(&snap1, UnixMs::from_millis(200));
        assert_eq!(
            ladder.snapshot().book_change_status,
            BookChangeStatus::Active
        );
        assert!(ladder.snapshot().depth_synced);
        assert!(!ladder.snapshot().analytics_paused);
        assert!(ladder.snapshot().bid_book_changes.is_empty());
        assert!(ladder.snapshot().ask_book_changes.is_empty());
        let active_notice = ladder
            .book_change_notice()
            .expect("active ladder must expose inferred legend notice");
        assert!(active_notice.to_ascii_lowercase().contains("inferred"));
        assert!(active_notice.contains('~'));
        assert_no_order_identity_claims(active_notice);

        // Contiguous depth update produces inferred book changes.
        let upd1 = make_depth(&[(100.0, 8.0), (99.0, 2.0)], &[(101.0, 2.5)]);
        ladder.insert_depth(&upd1, UnixMs::from_millis(300));
        let s = ladder.snapshot();
        assert_eq!(s.book_change_status, BookChangeStatus::Active);
        assert_eq!(
            s.bid_book_changes.get(&Price::from_f64(100.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(5.0),
                new_qty: Qty::from_f64(8.0),
                delta_units: Qty::from_f64(3.0).units,
            })
        );
        assert_eq!(
            s.bid_book_changes.get(&Price::from_f64(99.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::ZERO,
                new_qty: Qty::from_f64(2.0),
                delta_units: Qty::from_f64(2.0).units,
            })
        );
        assert_eq!(
            s.ask_book_changes.get(&Price::from_f64(101.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(4.0),
                new_qty: Qty::from_f64(2.5),
                delta_units: -Qty::from_f64(1.5).units,
            })
        );

        // Sequence loss pauses analytics and visibly suspends derived changes.
        ladder.set_analytics_paused(true);
        let s = ladder.snapshot();
        assert_eq!(s.book_change_status, BookChangeStatus::Suspended);
        assert!(!s.depth_synced);
        assert!(s.analytics_paused);
        assert!(s.bid_book_changes.is_empty());
        assert!(s.ask_book_changes.is_empty());
        let notice = ladder
            .book_change_notice()
            .expect("suspended ladder must expose visible notice");
        assert!(notice.to_ascii_lowercase().contains("suspended"));
        assert_no_order_identity_claims(notice);

        // Incremental depth while suspended must not derive changes across the gap.
        let upd_across_gap = make_depth(&[(100.0, 15.0)], &[(101.0, 9.0)]);
        ladder.insert_depth(&upd_across_gap, UnixMs::from_millis(400));
        let s = ladder.snapshot();
        assert_eq!(s.book_change_status, BookChangeStatus::Suspended);
        assert!(s.bid_book_changes.is_empty());
        assert!(s.ask_book_changes.is_empty());

        // Fresh snapshot resyncs cleanly without diffing against pre-gap depth.
        let snap2 = make_depth(&[(100.0, 12.0)], &[(101.0, 6.0)]);
        ladder.resync_depth_snapshot(&snap2, UnixMs::from_millis(500));
        let s = ladder.snapshot();
        assert_eq!(s.book_change_status, BookChangeStatus::Active);
        assert!(s.depth_synced);
        assert!(!s.analytics_paused);
        assert!(s.bid_book_changes.is_empty());
        assert!(s.ask_book_changes.is_empty());
        assert_eq!(
            ladder.book_change_notice(),
            Some(ACTIVE_BOOK_CHANGES_NOTICE)
        );

        // Next contiguous update derives relative to snap2.
        let upd2 = make_depth(&[(100.0, 14.0)], &[(101.0, 6.0)]);
        ladder.insert_depth(&upd2, UnixMs::from_millis(600));
        let s = ladder.snapshot();
        assert_eq!(
            s.bid_book_changes.get(&Price::from_f64(100.0)),
            Some(&InferredBookChange {
                prev_qty: Qty::from_f64(12.0),
                new_qty: Qty::from_f64(14.0),
                delta_units: Qty::from_f64(2.0).units,
            })
        );
        assert!(s.ask_book_changes.is_empty());
    }

    #[test]
    fn ladder_ui_copy_makes_no_individual_order_identity_claims() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let mut ladder = Ladder::new(None, ti, step);

        if let Some(n) = ladder.book_change_notice() {
            assert_no_order_identity_claims(n);
        }
        ladder.insert_trades(&[Trade::native(
            UnixMs::from_millis(50),
            false,
            Price::from_f64(100.0),
            Qty::from_f64(1.0),
        )]);
        if let Some(n) = ladder.book_change_notice() {
            assert_no_order_identity_claims(n);
        }
        ladder.set_analytics_paused(true);
        let suspended = ladder.book_change_notice().expect("suspended notice");
        assert_no_order_identity_claims(suspended);
        assert_no_order_identity_claims(
            crate::screen::dashboard::pane::settings::BOOK_CHANGES_TOOLTIP,
        );
    }

    #[test]
    fn active_ladder_marks_inferred_changes_and_legend() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let mut ladder = Ladder::new(None, ti, step);

        let snap = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        ladder.resync_depth_snapshot(&snap, UnixMs::from_millis(100));

        let active_notice = ladder
            .book_change_notice()
            .expect("Active ladder with book changes enabled must show notice");
        assert!(active_notice.to_ascii_lowercase().contains("inferred"));
        assert!(active_notice.contains('~'));
        assert_no_order_identity_claims(active_notice);

        let inc = InferredBookChange::new(Qty::from_f64(5.0), Qty::from_f64(10.0)).unwrap();
        let dec = InferredBookChange::new(Qty::from_f64(4.0), Qty::from_f64(2.5)).unwrap();

        let (inc_txt, inc_flag) = ladder.format_book_change(inc);
        let (dec_txt, dec_flag) = ladder.format_book_change(dec);
        assert!(inc_flag);
        assert!(!dec_flag);
        assert!(inc_txt.starts_with("~+"));
        assert!(dec_txt.starts_with("~-"));

        // Wide column fits full inferred delta text.
        let wide_width = Ladder::mono_text_width_px(3 + inc_txt.len()) + 14.0;
        assert_eq!(
            ladder.fit_book_change_text(inc, wide_width, 3).as_deref(),
            Some(inc_txt.as_str())
        );

        // Narrower column (enough for old bare "+5" but not "~+5") falls back to compact marker.
        let bare_only_width = Ladder::mono_text_width_px(3 + (inc_txt.len() - 1)) + 14.0;
        assert_eq!(
            ladder
                .fit_book_change_text(inc, bare_only_width, 3)
                .as_deref(),
            Some("~+")
        );
        assert_eq!(
            ladder
                .fit_book_change_text(dec, bare_only_width, 3)
                .as_deref(),
            Some("~-")
        );

        // When disabled, Active notice and row changes are suppressed.
        ladder.config.show_book_changes = false;
        assert_eq!(ladder.book_change_notice(), None);
        assert_eq!(
            ladder.row_book_changes(Price::from_f64(100.0)),
            (None, None)
        );
    }

    #[test]
    fn liquidity_note_line_is_one_short_line_with_full_wording_in_notes() {
        let step = PriceStep {
            units: Price::from_f64(1.0).units,
        };
        let line_for = |show_pull_stack, show_icebergs| {
            let config = Config {
                show_pull_stack,
                show_icebergs,
                ..Config::default()
            };
            Ladder::new(Some(config), test_ticker(), step).liquidity_note_line()
        };

        assert_eq!(
            line_for(true, true).as_deref(),
            Some("+added ~-pulled 15 s, ICE = iceberg candidate, inferred")
        );
        assert_eq!(
            line_for(true, false).as_deref(),
            Some("+added ~-pulled 15 s, inferred")
        );
        assert_eq!(
            line_for(false, true).as_deref(),
            Some("ICE = iceberg candidate, inferred")
        );
        // Nothing switched on: no footer line at all.
        assert_eq!(line_for(false, false), None);

        let config = Config {
            show_pull_stack: true,
            show_icebergs: true,
            ..Config::default()
        };
        let ladder = Ladder::new(Some(config), test_ticker(), step);
        let full = ladder.liquidity_notes().join("\n");
        assert!(
            full.contains("100 ms"),
            "caveat kept in the tooltip: {full}"
        );
        assert!(full.contains("(pulled is inferred)"), "{full}");
        assert!(full.contains("Iceberg candidate"), "{full}");
    }

    #[test]
    fn liquidity_readouts_follow_settings_and_clear_on_sequence_loss() {
        let config = Config {
            show_pull_stack: true,
            show_liquidity_summary: true,
            ..Config::default()
        };
        let step = PriceStep {
            units: Price::from_f64(1.0).units,
        };
        let mut ladder = Ladder::new(Some(config), test_ticker(), step);
        let book = |bid_qty| {
            make_depth(
                &[(9_990.0, 1.0), (10_000.0, bid_qty)],
                &[(10_001.0, 1.0), (10_012.0, 1.0)],
            )
        };
        let price = Price::from_f64(10_000.0);
        ladder.resync_depth_snapshot(&book(2.0), UnixMs::from_millis(100));
        ladder.insert_depth(&book(6.0), UnixMs::from_millis(200));
        ladder.insert_depth(&book(5.0), UnixMs::from_millis(300));
        assert_eq!(
            ladder.liquidity_labels(Side::Bid, price),
            vec!["+4.00 ~-1.00".to_owned(), "~-1.00".to_owned()]
        );
        assert_eq!(ladder.row_book_changes(price), (None, None));
        let [near, far] = ladder.summary_lines().expect("summary");
        assert_eq!(near, "≤5bp  bid 5.00 ask 1.00  bal +0.67  top3 100% / 100%");
        // Both sides stop short of 25 bps.
        assert_eq!(far, "5-25bp  bid n/a ask n/a  bal n/a");
        for note in ladder.liquidity_notes() {
            assert_no_order_identity_claims(&note);
        }

        ladder.set_analytics_paused(true);
        assert!(ladder.liquidity_labels(Side::Bid, price).is_empty());
        assert!(ladder.summary_lines().is_none());
        ladder.resync_depth_snapshot(&book(50.0), UnixMs::from_millis(400));
        assert!(ladder.liquidity_labels(Side::Bid, price).is_empty());

        ladder.set_config(Config::default());
        ladder.insert_depth(&book(60.0), UnixMs::from_millis(500));
        assert!(ladder.liquidity_labels(Side::Bid, price).is_empty());
    }

    #[test]
    fn an_iceberg_label_replaces_the_book_change_in_its_cell() {
        let config = Config {
            show_icebergs: true,
            ..Config::default()
        };
        let step = PriceStep {
            units: Price::from_f64(1.0).units,
        };
        let mut ladder = Ladder::new(Some(config), test_ticker(), step);
        let book = |bid_qty| {
            make_depth(
                &[(9_990.0, 1.0), (10_000.0, bid_qty)],
                &[(10_001.0, 1.0), (10_012.0, 1.0)],
            )
        };
        let price = Price::from_f64(10_000.0);
        ladder.resync_depth_snapshot(&book(5.0), UnixMs::from_millis(100));
        for round in 0..4 {
            let time = 1_000 + round * 2_000;
            ladder.insert_trades(&[native_trade(time, true, 10_000.0, 4.0)]);
            ladder.insert_depth(&book(1.0), UnixMs::from_millis(time));
            ladder.insert_depth(&book(5.0), UnixMs::from_millis(time + 100));
        }
        assert_eq!(ladder.liquidity_labels(Side::Bid, price)[0], "ICE 36");
        assert_eq!(ladder.row_book_changes(price), (None, None));

        ladder.set_config(Config::default());
        assert!(ladder.row_book_changes(price).0.is_some());
    }

    fn native_trade(time_ms: u64, is_sell: bool, price: f64, qty: f64) -> Trade {
        Trade::native(
            UnixMs::from_millis(time_ms),
            is_sell,
            Price::from_f64(price),
            Qty::from_f64(qty),
        )
    }

    #[test]
    fn m26_large_print_filter_shows_only_qualifying_prints() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let mut ladder = Ladder::new(None, ti, step);
        let snap = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        ladder.resync_depth_snapshot(&snap, UnixMs::from_millis(1));
        ladder.insert_trades(&[
            native_trade(10, false, 100.0, 1.0),
            native_trade(20, false, 100.0, 10.0),
            native_trade(30, true, 100.0, 2.0),
            native_trade(40, true, 100.0, 20.0),
            native_trade(50, false, 101.0, 5.0),
        ]);
        let p100 = Price::from_f64(100.0);
        let p101 = Price::from_f64(101.0);

        // Unfiltered: every print contributes to the displayed quantities.
        assert_eq!(ladder.min_trade_qty(), Qty::ZERO);
        assert_eq!(
            ladder.trade_qty_at(p100),
            (Qty::from_f64(11.0), Qty::from_f64(22.0))
        );
        assert_eq!(ladder.trade_qty_at(p101), (Qty::from_f64(5.0), Qty::ZERO));

        // Minimum trade size 10: small prints (1, 2, 5) are excluded, the
        // boundary print of exactly 10 qualifies.
        ladder.set_min_trade_qty(Qty::from_f64(10.0));
        assert_eq!(ladder.min_trade_qty(), Qty::from_f64(10.0));
        assert_eq!(
            ladder.trade_qty_at(p100),
            (Qty::from_f64(10.0), Qty::from_f64(20.0))
        );
        assert_eq!(ladder.trade_qty_at(p101), (Qty::ZERO, Qty::ZERO));

        // The renderer rows consume the same filtered quantities.
        let grid = ladder.build_price_grid().expect("grid from depth");
        let bounds = Rectangle::new(Point::new(0.0, 0.0), Size::new(400.0, 320.0));
        let (rows, _maxima) = ladder.visible_rows(bounds, &grid);
        let row100 = rows
            .iter()
            .find(|r| matches!(r.row, DomRow::Bid { price, .. } if price == p100))
            .expect("bid row at 100 must be visible");
        assert_eq!(row100.buy_t, Qty::from_f64(10.0));
        assert_eq!(row100.sell_t, Qty::from_f64(20.0));
        let row101 = rows
            .iter()
            .find(|r| matches!(r.row, DomRow::Ask { price, .. } if price == p101))
            .expect("ask row at 101 must be visible");
        assert_eq!(row101.buy_t, Qty::ZERO);
        assert_eq!(row101.sell_t, Qty::ZERO);

        // Clearing the filter (or a negative minimum, normalized to off)
        // restores every print.
        ladder.set_min_trade_qty(Qty::ZERO);
        assert_eq!(
            ladder.trade_qty_at(p100),
            (Qty::from_f64(11.0), Qty::from_f64(22.0))
        );
        ladder.set_min_trade_qty(Qty::from_f64(10.0));
        ladder.set_min_trade_qty(Qty::from_f64(-3.0));
        assert_eq!(ladder.min_trade_qty(), Qty::ZERO);
        assert_eq!(ladder.trade_qty_at(p101), (Qty::from_f64(5.0), Qty::ZERO));
    }

    #[test]
    fn m26_complete_delta_unavailable_when_either_side_missing_or_incomplete() {
        let step = PriceStep::from(MinTicksize::new(0));

        // No coverage at all: no complete delta number.
        let mut empty = Ladder::new(None, test_ticker(), step);
        assert_eq!(empty.complete_delta(), None);
        assert_eq!(empty.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);

        // Buy side only: a side is missing, so delta is unavailable.
        empty.insert_trades(&[native_trade(10, false, 100.0, 5.0)]);
        assert_eq!(empty.complete_delta(), None);
        assert_eq!(empty.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);

        // Sell side arrives: delta becomes complete (5 - 8 = -3).
        empty.insert_trades(&[native_trade(20, true, 100.0, 8.0)]);
        assert_eq!(empty.complete_delta(), Some(Qty::from_f64(-3.0)));
        assert_eq!(
            empty.complete_delta_text(),
            format!("Δ {}", empty.format_quantity(Qty::from_f64(-3.0)))
        );

        // Unknown-side volume sets the footprint coverage flag
        // (`BarDeltaSummary::incomplete`): the delta must be invalidated
        // rather than shown as a complete number.
        empty.insert_trades(&[Trade::unknown(
            UnixMs::from_millis(30),
            Price::from_f64(100.0),
            Qty::from_f64(3.0),
        )]);
        assert!(empty.trades.grouped.bar_delta_summary().incomplete);
        assert_eq!(empty.complete_delta(), None);
        assert_eq!(empty.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);

        // Sell side only on a fresh ladder: likewise unavailable.
        let mut sell_only = Ladder::new(None, test_ticker(), step);
        sell_only.insert_trades(&[native_trade(10, true, 100.0, 7.0)]);
        assert_eq!(sell_only.complete_delta(), None);
        assert_eq!(sell_only.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);

        // Positive complete delta carries an explicit sign.
        let mut both = Ladder::new(None, test_ticker(), step);
        both.insert_trades(&[
            native_trade(10, false, 100.0, 10.0),
            native_trade(20, true, 100.0, 4.0),
        ]);
        assert_eq!(both.complete_delta(), Some(Qty::from_f64(6.0)));
        assert_eq!(
            both.complete_delta_text(),
            format!("Δ +{}", both.format_quantity(Qty::from_f64(6.0)))
        );
    }

    #[test]
    fn m26_inferred_book_changes_use_distinct_marker_not_native_trade_style() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let mut ladder = Ladder::new(None, ti, step);
        let snap = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        ladder.resync_depth_snapshot(&snap, UnixMs::from_millis(100));

        // Legend labels inferred changes as estimates, not native orders.
        let notice = ladder.book_change_notice().expect("active notice");
        assert!(notice.contains(INFERRED_BOOK_CHANGE_MARKER));
        assert!(notice.to_ascii_lowercase().contains("not native"));

        let inc = InferredBookChange::new(Qty::from_f64(5.0), Qty::from_f64(10.0)).unwrap();
        let dec = InferredBookChange::new(Qty::from_f64(4.0), Qty::from_f64(2.5)).unwrap();

        // Inferred depth changes always carry the "~" marker, full and compact.
        assert_eq!(INFERRED_BOOK_CHANGE_MARKER, "~");
        let (inc_txt, _) = ladder.format_book_change(inc);
        let (dec_txt, _) = ladder.format_book_change(dec);
        assert!(inc_txt.starts_with("~+"), "{inc_txt}");
        assert!(dec_txt.starts_with("~-"), "{dec_txt}");
        let bare_only_width = Ladder::mono_text_width_px(3 + (inc_txt.len() - 1)) + 14.0;
        assert_eq!(
            ladder
                .fit_book_change_text(inc, bare_only_width, 3)
                .as_deref(),
            Some("~+")
        );
        assert_eq!(
            ladder
                .fit_book_change_text(dec, bare_only_width, 3)
                .as_deref(),
            Some("~-")
        );

        // Native executed-trade quantities never carry the inferred marker.
        let native_txt = ladder.format_quantity(Qty::from_f64(5.0));
        assert!(
            !native_txt.contains(INFERRED_BOOK_CHANGE_MARKER),
            "{native_txt}"
        );
        assert!(!native_txt.starts_with('+'), "{native_txt}");
        assert!(!native_txt.starts_with('~'), "{native_txt}");
    }

    #[test]
    fn m26_large_print_filter_via_config_updates_visible_rows_snapshot_and_filtered_delta() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let cfg = Config {
            min_trade_qty: Qty::from_f64(10.0),
            ..Config::default()
        };
        let mut ladder = Ladder::new(Some(cfg), ti, step);
        let snap = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        ladder.resync_depth_snapshot(&snap, UnixMs::from_millis(1));
        ladder.insert_trades(&[
            native_trade(10, false, 100.0, 1.0),
            native_trade(20, false, 100.0, 10.0),
            native_trade(30, true, 100.0, 2.0),
            native_trade(40, true, 100.0, 20.0),
            native_trade(50, false, 101.0, 5.0),
        ]);

        let p100 = Price::from_f64(100.0);
        let p101 = Price::from_f64(101.0);

        // visible_rows hides small prints when configured via Config.
        let grid = ladder.build_price_grid().expect("grid from depth");
        let bounds = Rectangle::new(Point::new(0.0, 0.0), Size::new(400.0, 320.0));
        let (rows, _maxima) = ladder.visible_rows(bounds, &grid);
        let row100 = rows
            .iter()
            .find(|r| matches!(r.row, DomRow::Bid { price, .. } if price == p100))
            .expect("bid row at 100");
        assert_eq!(row100.buy_t, Qty::from_f64(10.0));
        assert_eq!(row100.sell_t, Qty::from_f64(20.0));
        let row101 = rows
            .iter()
            .find(|r| matches!(r.row, DomRow::Ask { price, .. } if price == p101))
            .expect("ask row at 101");
        assert_eq!(row101.buy_t, Qty::ZERO);
        assert_eq!(row101.sell_t, Qty::ZERO);

        // snapshot().trade_bins publishes the exact same filtered view.
        let s = ladder.snapshot();
        let bin100 = s.trade_bins.get(&p100).expect("filtered bin at 100");
        assert_eq!(bin100.total_buy(), Qty::from_f64(10.0));
        assert_eq!(bin100.total_sell(), Qty::from_f64(20.0));
        assert!(
            !s.trade_bins.contains_key(&p101),
            "sub-threshold-only price level must not appear in snapshot trade_bins"
        );

        // Delta computes over qualifying prints only (10 - 20 = -10, not 16 - 22 = -6).
        assert_eq!(ladder.complete_delta(), Some(Qty::from_f64(-10.0)));
        assert_eq!(
            ladder.complete_delta_text(),
            format!("Δ {}", ladder.format_quantity(Qty::from_f64(-10.0)))
        );

        // Disabling via set_min_trade_qty immediately republishes full snapshot bins.
        ladder.set_min_trade_qty(Qty::ZERO);
        let s_unfiltered = ladder.snapshot();
        let bin100_all = s_unfiltered.trade_bins.get(&p100).expect("bin at 100");
        assert_eq!(bin100_all.total_buy(), Qty::from_f64(11.0));
        assert_eq!(bin100_all.total_sell(), Qty::from_f64(22.0));
        let bin101_all = s_unfiltered.trade_bins.get(&p101).expect("bin at 101");
        assert_eq!(bin101_all.total_buy(), Qty::from_f64(5.0));
        assert_eq!(ladder.complete_delta(), Some(Qty::from_f64(-6.0)));

        // Re-enabling via set_config republishes filtered snapshot bins.
        ladder.set_config(cfg);
        let s_re = ladder.snapshot();
        assert_eq!(
            s_re.trade_bins
                .get(&p100)
                .map(|b| (b.total_buy(), b.total_sell())),
            Some((Qty::from_f64(10.0), Qty::from_f64(20.0)))
        );
        assert!(!s_re.trade_bins.contains_key(&p101));
    }

    #[test]
    fn m26_sub_threshold_only_and_missing_qualifying_side_suppress_complete_delta() {
        let ti = test_ticker();
        let step = PriceStep::from(MinTicksize::new(0));
        let cfg = Config {
            min_trade_qty: Qty::from_f64(10.0),
            ..Config::default()
        };

        // Sub-threshold-only window (both sides present below threshold, zero qualifying):
        // delta must be unavailable rather than counting hidden small prints or returning 0.
        let mut sub_only = Ladder::new(Some(cfg), ti, step);
        let snap = make_depth(&[(100.0, 5.0)], &[(101.0, 4.0)]);
        sub_only.resync_depth_snapshot(&snap, UnixMs::from_millis(1));
        sub_only.insert_trades(&[
            native_trade(10, false, 100.0, 2.0),
            native_trade(20, true, 100.0, 5.0),
        ]);
        assert!(sub_only.snapshot().trade_bins.is_empty());
        assert_eq!(sub_only.complete_delta(), None);
        assert_eq!(sub_only.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);

        // Qualifying buy + only sub-threshold sell: qualifying sell side is missing,
        // so complete_delta stays unavailable.
        sub_only.insert_trades(&[native_trade(30, false, 100.0, 12.0)]);
        assert_eq!(sub_only.complete_delta(), None);
        assert_eq!(sub_only.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);

        // Qualifying sell arrives -> filtered delta becomes available (12 - 15 = -3).
        sub_only.insert_trades(&[native_trade(40, true, 100.0, 15.0)]);
        assert_eq!(sub_only.complete_delta(), Some(Qty::from_f64(-3.0)));

        // Qualifying unknown-side print trips footprint BarDeltaSummary::incomplete
        // and invalidates complete_delta even when both sides have qualifying prints.
        sub_only.insert_trades(&[Trade::unknown(
            UnixMs::from_millis(50),
            Price::from_f64(100.0),
            Qty::from_f64(10.0),
        )]);
        assert_eq!(sub_only.complete_delta(), None);
        assert_eq!(sub_only.complete_delta_text(), UNAVAILABLE_DELTA_TEXT);
    }

    #[test]
    fn pinned_ladder_keeps_prices_in_place_and_marks_unknown_depth() {
        let step = PriceStep::from(MinTicksize::new(0));
        let mut ladder = Ladder::new(None, test_ticker(), step);
        let bounds = Rectangle::new(Point::ORIGIN, Size::new(400.0, 320.0));
        let row_y = |ladder: &Ladder, wanted: f64| {
            let grid = ladder.build_price_grid().expect("grid");
            let (rows, _) = ladder.visible_rows(bounds, &grid);
            rows.iter().find_map(|row| match row.row {
                DomRow::Ask { price, .. } | DomRow::Bid { price, .. }
                    if price == Price::from_f64(wanted) =>
                {
                    Some(row.y)
                }
                _ => None,
            })
        };

        ladder.resync_depth_snapshot(
            &make_depth(&[(100.0, 1.0), (98.0, 1.0)], &[(101.0, 1.0), (103.0, 1.0)]),
            UnixMs::new(1),
        );
        // 99 lies inside the received book and is empty; 97 was never received.
        assert!(ladder.is_depth_known(Price::from_f64(99.0), true));
        assert!(!ladder.is_depth_known(Price::from_f64(97.0), true));
        assert!(!ladder.is_depth_known(Price::from_f64(104.0), false));

        ladder.update(Message::Scrolled(ROW_HEIGHT));
        let before = row_y(&ladder, 97.0);
        assert!(before.is_some());

        let moved = make_depth(&[(102.0, 1.0)], &[(103.0, 1.0)]);
        ladder.insert_depth(&moved, UnixMs::new(2));
        assert_eq!(row_y(&ladder, 97.0), before);

        ladder.update(Message::Recentre);
        assert_ne!(row_y(&ladder, 97.0), before);
        assert_eq!(ladder.scroll_px, 0.0);
    }
}
