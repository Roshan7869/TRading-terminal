use super::super::interaction::{
    LayerContext, LayerEffects, LayerGesture, NavigationFallback, SelectionDisposition,
};
use super::super::layout::LayoutHitZone;
use super::super::painting::PaintInputs;
use super::{LayerHit, LayerPaintPhase, LayerPointerInput, StudyObjectKey};
use crate::widget::chart::kline::footprint::row_height;
use crate::widget::chart::kline::painting::PixelGeometry;
use crate::widget::chart::kline::scene::XAxis;
use crate::widget::resolve_theme_color;
use data::chart::Basis;
use data::chart::kline::{BigTradesConfig, ThresholdMode, series::BigTradeEntry};
use data::config::theme::ACCENT_COUNT;
use exchange::UnixMs;
use exchange::unit::{MinTicksize, Price, Qty};
use iced::advanced::mouse::Interaction;
use iced::theme::palette::Extended;
use iced::widget::canvas;
use iced::{Point, Size};

const MAX_BUBBLES: usize = 2_048;
const MIN_ROW_PX: f32 = 16.0;
const MIN_COLUMN_PX: f32 = 16.0;
const MAX_RADIUS_PX: f32 = 24.0;
const MIN_RADIUS_PX: f32 = 3.0;
const TOOLTIP_TEXT_SIZE: f32 = 11.0;
const TOOLTIP_CHAR_WIDTH: f32 = TOOLTIP_TEXT_SIZE * 0.65;
const TOOLTIP_LINE_HEIGHT: f32 = 14.0;
const TOOLTIP_PADDING: f32 = 6.0;
const PIE_STEPS_PER_TURN: f32 = 32.0;
const SIZE_TEXT_MIN_RADIUS_PX: f32 = 9.0;
const SIZE_TEXT_MAX_PX: f32 = 11.0;
const SIZE_TEXT_MIN_PX: f32 = 7.0;
/// Width budget of the size label, as a multiple of the radius.
const SIZE_TEXT_FIT: f32 = 1.7;

/// Buy, sell, unknown.
const SIDES: usize = 3;

#[derive(Default)]
struct Cell {
    notional: f64,
    /// Notional by aggressor side: buy, sell, unknown.
    sides: [f64; SIDES],
    /// Bubbles merged into this one, shown as rings.
    count: u32,
    trades: u32,
    qty: i64,
    /// Base-asset size, the weight of the average price.
    base: f64,
    span: Option<(UnixMs, UnixMs)>,
    burst: bool,
    anchor: Option<(BigTradeEntry, i64)>,
}

impl Cell {
    fn add(&mut self, entry: BigTradeEntry, x_unit: i64) {
        self.notional += entry.notional;
        let side = if entry.side.is_buy() {
            0
        } else if entry.side.is_sell() {
            1
        } else {
            2
        };
        self.sides[side] += entry.notional;
        self.count = self.count.saturating_add(1);
        self.trades = self.trades.saturating_add(entry.count);
        self.qty = self.qty.saturating_add(entry.qty.units);
        let price = entry.price.to_f64();
        if price > 0.0 {
            self.base += entry.notional / price;
        }
        self.span = Some(
            self.span
                .map_or((entry.time, entry.last_time), |(first, last)| {
                    (first.min(entry.time), last.max(entry.last_time))
                }),
        );
        self.burst |= entry.burst;
        if self
            .anchor
            .is_none_or(|(anchor, _)| entry.notional > anchor.notional)
        {
            self.anchor = Some((entry, x_unit));
        }
    }

    fn average_price(&self, fallback: Price) -> Price {
        if self.count == 1 || self.base <= 0.0 {
            return fallback;
        }
        Price::from_f64(self.notional / self.base)
    }
}

/// A bubble as laid out on screen, in plot coordinates.
struct Bubble {
    center: Point,
    radius: f32,
    /// The side the study colours by: the venue's flag, or the slot while
    /// clustering.
    slot: usize,
    sides: [f64; SIDES],
    rings: u32,
    trades: u32,
    qty: Qty,
    notional: f64,
    price: Price,
    time: UnixMs,
    last_time: UnixMs,
    burst: bool,
    /// The limit of the bubble's biggest cluster, and whether it was automatic.
    limit: (f64, bool),
}

impl Bubble {
    fn contains(&self, point: Point) -> bool {
        self.center.distance(point) <= self.radius
    }

    fn lines(&self, min_ticksize: MinTicksize, mode: ThresholdMode) -> Vec<String> {
        let [buy, sell, unknown] = self.sides;
        let money = |value: f64| format!("${}", data::util::abbr_large_numbers(value));
        let side = match (buy > 0.0, sell > 0.0, unknown > 0.0) {
            (true, false, false) => "Buy".to_string(),
            (false, true, false) => "Sell".to_string(),
            (false, false, _) => "Unknown side".to_string(),
            _ => {
                let mut parts = format!("Buy {}  Sell {}", money(buy), money(sell));
                if unknown > 0.0 {
                    parts.push_str(&format!("  Unknown {}", money(unknown)));
                }
                parts
            }
        };
        let mut lines = Vec::with_capacity(5);
        if self.burst {
            lines.push("Burst".to_string());
        }
        lines.push(side);
        lines.push(format!(
            "Total {} ({})",
            money(self.notional),
            data::util::abbr_large_numbers(self.qty.to_f64())
        ));
        lines.push(format!("Avg price {}", self.price.to_string(min_ticksize)));
        lines.push(format!(
            "Trades {}  over {} ms",
            self.trades,
            self.last_time.as_u64().saturating_sub(self.time.as_u64())
        ));
        let (limit, auto) = self.limit;
        lines.push(match mode {
            ThresholdMode::Auto(level) if auto => {
                format!("Limit was {} (auto, {})", money(limit), level.label())
            }
            ThresholdMode::Auto(_) => {
                format!("Limit was {} (fixed, still learning)", money(limit))
            }
            ThresholdMode::Fixed => format!("Limit was {} (fixed)", money(limit)),
        });
        lines
    }
}

/// Font size of a bubble's size label, or `None` when the bubble is too small
/// or the label too long to read.
fn size_text_px(radius: f32, label_chars: usize) -> Option<f32> {
    if radius < SIZE_TEXT_MIN_RADIUS_PX || label_chars == 0 {
        return None;
    }
    let size = SIZE_TEXT_MAX_PX.min(SIZE_TEXT_FIT * radius / label_chars as f32);
    (size >= SIZE_TEXT_MIN_PX).then_some(size)
}

/// Black or white, whichever reads better on `fill`.
fn label_color(fill: iced::Color) -> iced::Color {
    let luminance = 0.2126 * fill.r + 0.7152 * fill.g + 0.0722 * fill.b;
    if luminance < 0.5 {
        iced::Color::WHITE
    } else {
        iced::Color::BLACK
    }
}

/// Outline of the share `from..to` (fractions of a turn) of a circle.
fn wedge(center: Point, radius: f32, from: f32, to: f32) -> canvas::Path {
    let steps = ((to - from) * PIE_STEPS_PER_TURN).ceil().max(1.0) as u32;
    let at = |turn: f32| {
        let angle = (turn - 0.25) * std::f32::consts::TAU;
        Point::new(
            center.x + radius * angle.cos(),
            center.y + radius * angle.sin(),
        )
    };
    canvas::Path::new(|path| {
        path.move_to(center);
        for step in 0..=steps {
            path.line_to(at(from + (to - from) * step as f32 / steps as f32));
        }
        path.close();
    })
}

pub struct BigTradesObject {
    config: BigTradesConfig,
    enabled: bool,
}

impl BigTradesObject {
    pub fn new(config: BigTradesConfig, enabled: bool) -> Self {
        Self { config, enabled }
    }

    pub(super) fn paint(
        &self,
        phase: LayerPaintPhase,
        context: LayerContext<'_>,
        frame: &mut PaintInputs,
        palette: &Extended,
        accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        match phase {
            LayerPaintPhase::AfterIndicators => {
                self.fill(frame, context, palette, accents, pixels);
            }
            LayerPaintPhase::Overlay => self.fill_hover(frame, context, palette),
            LayerPaintPhase::Underlay | LayerPaintPhase::BeforeIndicators => {}
        }
    }

    /// The topmost bubble under `position`, in widget coordinates.
    fn bubble_at(&self, context: LayerContext<'_>, position: Point) -> Option<Bubble> {
        let scene = context.scene;
        if scene.layout.hit_test(position) != LayoutHitZone::PanelPlot(scene.primary.panel_index) {
            return None;
        }
        let origin = scene.layout.regions.plot;
        let point = Point::new(position.x - origin.x, position.y - origin.y);
        self.bubbles(context)
            .into_iter()
            .rev()
            .find(|bubble| bubble.contains(point))
    }

    pub(super) fn hit_test(&self, context: LayerContext<'_>) -> Option<LayerHit> {
        self.bubble_at(context, context.position?)?;
        Some(LayerHit {
            key: StudyObjectKey::BigTrades,
            priority: i16::MIN,
            precedes_tools: false,
            readouts_visible: true,
            cursor: Interaction::Pointer,
        })
    }

    /// A click reports the bubble's first trade time; a drag still pans.
    pub(super) fn pointer(
        &self,
        input: LayerPointerInput,
        context: LayerContext<'_>,
    ) -> LayerEffects<UnixMs> {
        let mut effects = LayerEffects::default();
        match input {
            LayerPointerInput::Pressed => {
                effects.gesture = Some(LayerGesture::ClickOrNavigate {
                    selection: SelectionDisposition::Preserve,
                    captures_outside_release: false,
                    fallback: NavigationFallback::Pan,
                });
            }
            LayerPointerInput::Clicked { confirmed: true } => {
                if let Some(bubble) = context
                    .position
                    .and_then(|position| self.bubble_at(context, position))
                {
                    effects.publish(bubble.time);
                }
            }
            _ => {}
        }
        effects
    }

    fn fill_hover(&self, frame: &mut PaintInputs, context: LayerContext<'_>, palette: &Extended) {
        let scene = context.scene;
        if !scene.interaction.readouts_visible() {
            return;
        }
        let Some(cursor) = scene.interaction.cursor else {
            return;
        };
        if cursor.panel_index != scene.primary.panel_index {
            return;
        }
        let Some(series) = context.coordinates.series.first() else {
            return;
        };
        let origin = scene.layout.regions.plot;
        let position = Point::new(origin.x + cursor.x_plot, origin.y + cursor.y_plot);
        let Some(bubble) = self.bubble_at(context, position) else {
            return;
        };

        let lines = bubble.lines(series.ticker_info.min_ticksize, self.config.mode);
        let longest = lines.iter().map(|line| line.chars().count()).max();
        let size = Size::new(
            longest.unwrap_or_default() as f32 * TOOLTIP_CHAR_WIDTH + TOOLTIP_PADDING * 2.0,
            lines.len() as f32 * TOOLTIP_LINE_HEIGHT + TOOLTIP_PADDING * 2.0,
        );
        let plot = *scene.primary_plot();
        let plot = iced::Rectangle {
            x: origin.x + plot.x,
            y: origin.y + plot.y,
            ..plot
        };
        // Beside the cursor, flipped to stay inside the plot.
        let gap = 12.0;
        let x = if position.x + gap + size.width <= plot.x + plot.width {
            position.x + gap
        } else {
            (position.x - gap - size.width).max(plot.x)
        };
        let y = (position.y + gap)
            .min(plot.y + plot.height - size.height)
            .max(plot.y);

        frame.with_clip(plot, |frame| {
            frame.fill_rectangle(Point::new(x, y), size, palette.background.strong.color);
            for (index, content) in lines.into_iter().enumerate() {
                frame.fill_text(canvas::Text {
                    content,
                    position: Point::new(
                        x + TOOLTIP_PADDING,
                        y + TOOLTIP_PADDING + index as f32 * TOOLTIP_LINE_HEIGHT,
                    ),
                    size: TOOLTIP_TEXT_SIZE.into(),
                    font: crate::style::AZERET_MONO,
                    color: palette.background.strong.text,
                    ..Default::default()
                });
            }
        });
    }

    /// Bubbles in drawing order.
    fn bubbles(&self, context: LayerContext<'_>) -> Vec<Bubble> {
        if !self.enabled {
            return Vec::new();
        }
        let Some(series) = context.coordinates.series.first() else {
            return Vec::new();
        };
        let clustered = self.config.cluster.enabled;
        // The half of a cell a bubble belongs to. Unclustered bubbles keep
        // the venue's sell flag.
        let slot_of = |entry: &BigTradeEntry| {
            if !clustered {
                usize::from(entry.is_sell)
            } else if entry.side.is_buy() {
                0
            } else if entry.side.is_sell() {
                usize::from(!self.config.cluster.pie)
            } else {
                2
            }
        };
        let scene = context.scene;
        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let plot = *scene.primary_plot();

        let bar_spacing = scene.logical_bar_spacing();
        let col_merge = (MIN_COLUMN_PX / bar_spacing).ceil().max(1.0) as i64;
        let tick_size = series.tick_size();
        let (low, high) = scene.primary_domain_value_range();
        let target_rows = (plot.height / MIN_ROW_PX).floor().max(1.0) as usize;
        let row_step = tick_size
            .nested_coarsened_to_fit(low, high, target_rows)
            .unwrap_or(tick_size);
        let cell_width_px = bar_spacing * col_merge as f32;
        let cell_height_px = row_height(scene, low, row_step, anchor);
        let max_radius = (0.25 * cell_width_px)
            .min(0.5 * cell_height_px)
            .clamp(MIN_RADIUS_PX, MAX_RADIUS_PX);
        let static_radius = (0.5 * row_height(scene, low, tick_size, anchor)).max(MIN_RADIUS_PX);

        let mut groups = rustc_hash::FxHashMap::<(i64, i64, usize), Cell>::default();

        match (context.coordinates.basis, scene.x.axis) {
            (Basis::Time(timeframe), XAxis::Time { .. }) => {
                let Some(window_start) = scene.x.axis.time_from_unit(scene.x.min_unit) else {
                    return Vec::new();
                };
                let Some(window_end) = scene
                    .x
                    .axis
                    .time_from_unit(scene.x.max_unit.saturating_add(1))
                else {
                    return Vec::new();
                };
                for entry in series.big_trades_in_time_range(window_start, window_end) {
                    let x_unit = scene.x.axis.unit_from_time(entry.time.floor_to(timeframe));
                    if x_unit < scene.x.min_unit || x_unit > scene.x.max_unit {
                        continue;
                    }
                    let price = entry.price.round_to_step(tick_size);
                    let y = scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
                    if !y.is_finite() || y < plot.y || y > plot.y + plot.height {
                        continue;
                    }
                    let row = price.round_to_step(row_step);
                    groups
                        .entry((x_unit.div_euclid(col_merge), row.units, slot_of(entry)))
                        .or_default()
                        .add(*entry, x_unit);
                }
            }
            (Basis::Tick(_) | Basis::Bar(_), XAxis::Tick { .. }) => {
                let point_count = series.point_count();
                let start_bar = context
                    .coordinates
                    .bar_index_at_or_before_unit(scene, 0, scene.x.min_unit)
                    .unwrap_or_default();
                let end_bar = context
                    .coordinates
                    .bar_index_at_or_before_unit(scene, 0, scene.x.max_unit)
                    .unwrap_or_else(|| point_count.saturating_sub(1))
                    .min(point_count.saturating_sub(1));
                let lo = series.trade_bar_first_trade(start_bar);
                let hi = series.trade_bar_first_trade(end_bar.saturating_add(1));
                for entry in series.big_trades_in_index_range(lo, hi) {
                    let bar_index = series.trade_bar_of_trade(entry.index);
                    let from_latest =
                        point_count.saturating_sub(1).saturating_sub(bar_index) as u64;
                    let x_unit = scene
                        .x
                        .axis
                        .unit_from_tick(super::super::scene::TickIndex::from_u64(from_latest));
                    if x_unit < scene.x.min_unit || x_unit > scene.x.max_unit {
                        continue;
                    }
                    let price = entry.price.round_to_step(tick_size);
                    let y = scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
                    if !y.is_finite() || y < plot.y || y > plot.y + plot.height {
                        continue;
                    }
                    let row = price.round_to_step(row_step);
                    let cell_x = (bar_index as i64).div_euclid(col_merge);
                    groups
                        .entry((cell_x, row.units, slot_of(entry)))
                        .or_default()
                        .add(*entry, x_unit);
                }
            }
            _ => return Vec::new(),
        }
        let max_notional = groups
            .values()
            .map(|cell| cell.notional)
            .fold(0.0_f64, f64::max);
        if max_notional <= 0.0 {
            return Vec::new();
        }

        let mut groups = groups.into_iter().collect::<Vec<_>>();
        // Clustered bubbles are drawn largest first, so smaller ones stay on
        // top of anything they overlap.
        if clustered || groups.len() > MAX_BUBBLES {
            groups.sort_unstable_by(|left, right| {
                right
                    .1
                    .notional
                    .total_cmp(&left.1.notional)
                    .then(left.0.cmp(&right.0))
            });
            groups.truncate(MAX_BUBBLES);
        }

        groups
            .into_iter()
            .filter_map(|((_, _, slot), cell)| {
                let (entry, x_unit) = cell.anchor?;
                let x = scene.map_x_plot_f32(x_unit as f32);
                let price = entry.price.round_to_step(tick_size);
                let y = scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
                if !x.is_finite() || !y.is_finite() {
                    return None;
                }
                let y = y.clamp(plot.y, plot.y + plot.height);
                let radius = if let Some(scale) = self.config.radius_scale {
                    let normalized = (cell.notional / max_notional).sqrt().clamp(0.0, 1.0) as f32;
                    max_radius * (0.4 + 0.6 * normalized) * (scale.clamp(10, 200) as f32 / 100.0)
                } else {
                    static_radius
                };
                let two_sided = cell.sides[0] > 0.0 && cell.sides[1] > 0.0;
                let side_offset = match slot {
                    _ if clustered && two_sided => 0.0,
                    2 => 0.0,
                    _ if clustered && cell.sides[1] > 0.0 => -radius,
                    1 => -radius,
                    _ => radius,
                };
                let (time, last_time) = cell.span?;
                Some(Bubble {
                    center: Point::new(x + side_offset, y),
                    radius,
                    slot,
                    sides: cell.sides,
                    rings: cell.count,
                    trades: cell.trades,
                    qty: Qty::from_units(cell.qty),
                    notional: cell.notional,
                    price: cell.average_price(entry.price),
                    time,
                    last_time,
                    burst: cell.burst,
                    limit: (entry.limit, entry.auto_limit),
                })
            })
            .collect()
    }

    fn fill(
        &self,
        frame: &mut PaintInputs,
        context: LayerContext<'_>,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        let bubbles = self.bubbles(context);
        if bubbles.is_empty() {
            return;
        }
        let clustered = self.config.cluster.enabled;
        let buy_color = resolve_theme_color(self.config.buy_color, palette, generated_accents);
        let sell_color = resolve_theme_color(self.config.sell_color, palette, generated_accents);
        let unknown_color = palette.secondary.base.color;
        let stroke_width = pixels.quantized_stroke_width(1.0).0;
        let stroke = |color| {
            canvas::Stroke::default()
                .with_color(color)
                .with_width(stroke_width)
        };

        frame.with_clip(*context.scene.primary_plot(), |frame| {
            for bubble in bubbles {
                let Bubble {
                    center,
                    radius,
                    slot,
                    sides: [buy, sell, _],
                    notional,
                    ..
                } = bubble;
                let color = match slot {
                    2 => unknown_color,
                    _ if clustered && sell > 0.0 && buy <= 0.0 => sell_color,
                    1 => sell_color,
                    _ => buy_color,
                };
                let two_sided = clustered && buy > 0.0 && sell > 0.0;
                if two_sided {
                    let split = (buy / (buy + sell)) as f32;
                    frame.fill(
                        &wedge(center, radius, 0.0, split),
                        buy_color.scale_alpha(0.8),
                    );
                    frame.fill(
                        &wedge(center, radius, split, 1.0),
                        sell_color.scale_alpha(0.8),
                    );
                } else {
                    frame.fill(
                        &canvas::Path::circle(center, radius),
                        color.scale_alpha(0.8),
                    );
                }
                if clustered {
                    frame.stroke(
                        &canvas::Path::circle(center, radius),
                        stroke(palette.background.base.text),
                    );
                }
                for ring in 1..bubble.rings.min(3) {
                    frame.stroke(
                        &canvas::Path::circle(center, radius + 2.0 * ring as f32),
                        stroke(color),
                    );
                }
                if bubble.burst {
                    frame.stroke(
                        &canvas::Path::circle(center, radius + 6.0),
                        stroke(palette.warning.base.color).with_width(stroke_width * 2.0),
                    );
                }
                if self.config.show_size_text {
                    let content = data::util::abbr_large_numbers(notional);
                    if let Some(size) = size_text_px(radius, content.chars().count()) {
                        let on = match (two_sided, buy >= sell) {
                            (true, true) => buy_color,
                            (true, false) => sell_color,
                            (false, _) => color,
                        };
                        frame.fill_text(canvas::Text {
                            content,
                            position: center,
                            color: label_color(on),
                            size: size.into(),
                            align_x: iced::Alignment::Center.into(),
                            align_y: iced::Alignment::Center.into(),
                            font: crate::style::AZERET_MONO,
                            ..Default::default()
                        });
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_text_needs_a_readable_bubble() {
        // Too small a bubble.
        assert_eq!(size_text_px(8.0, 4), None);
        // Fits the width budget only below 7 px.
        assert_eq!(size_text_px(12.0, 4), None);
        let size = size_text_px(20.0, 4).unwrap();
        assert!((size - 8.5).abs() < 1e-4);
        // Large bubbles cap at 11 px.
        assert_eq!(size_text_px(30.0, 4), Some(SIZE_TEXT_MAX_PX));
        assert_eq!(size_text_px(30.0, 0), None);
    }

    #[test]
    fn label_is_black_on_light_fills_and_white_on_dark() {
        assert_eq!(label_color(iced::Color::WHITE), iced::Color::BLACK);
        assert_eq!(label_color(iced::Color::BLACK), iced::Color::WHITE);
    }
}
