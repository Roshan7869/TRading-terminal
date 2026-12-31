//! Liquidity heatmap behind the candles. Each merged run of shaded cells is one
//! rectangle; time the order book grid does not know is a faint hatch.

use crate::widget::chart::kline::painting::{PaintInputs, PixelGeometry};
use crate::widget::chart::kline::scene::Scene;
use data::chart::kline::{
    HeatContrast, LiquidityQuery, LiquidityRect, LiquiditySide, LiquidityView, SHADE_MAX,
};
use exchange::unit::PriceStep;
use exchange::{Timeframe, UnixMs};
use iced::theme::palette::Extended;
use iced::widget::canvas;
use iced::{Color, Point, Rectangle, Size};
use std::sync::Arc;

/// Narrowest and shortest a drawn cell may be, in logical pixels.
const MIN_CELL_WIDTH_PX: f64 = 3.0;
const MIN_CELL_HEIGHT_PX: f64 = 2.0;
/// Opacity cap while footprint numbers are drawn over the heatmap.
const FOOTPRINT_TEXT_MAX_ALPHA: f32 = 0.25;
const HATCH_SPACING_PX: f32 = 8.0;
const HATCH_MAX_LINES: f32 = 400.0;
const HATCH_ALPHA: f32 = 0.18;

/// The grid behind the layer. Implemented by the pane's liquidity layer.
pub trait LiquiditySource {
    fn version(&self) -> u64;
    fn row_step(&self) -> Option<PriceStep>;
    fn view(&self, query: LiquidityQuery) -> Arc<LiquidityView>;
}

/// Everything the heatmap needs to paint one frame. Only built while the study is on.
#[derive(Clone, Copy)]
pub struct LiquidityPaint<'a> {
    pub source: &'a dyn LiquiditySource,
    pub opacity_percent: u8,
    pub contrast: HeatContrast,
    pub timeframe: Timeframe,
}

/// Paints the heatmap into the primary plot. Coordinates are plot-local.
pub fn fill_liquidity(
    paint: &LiquidityPaint<'_>,
    frame: &mut PaintInputs,
    scene: &Scene,
    palette: &Extended,
    pixels: PixelGeometry,
    footprint_text: bool,
) {
    let plot = *scene.primary_plot();
    if plot.width <= 0.0 || plot.height <= 0.0 {
        return;
    }
    let (Some(first), Some(last)) = (
        scene.time_for_x_unit(scene.x.min_unit),
        scene.time_for_x_unit(scene.x.max_unit),
    ) else {
        return;
    };
    let bar_ms = paint.timeframe.to_milliseconds().max(1);
    let spacing = f64::from(scene.logical_bar_spacing().max(1e-3));
    let (low, high) = scene.primary_domain_value_range();
    let row_steps = paint.source.row_step().map_or(1, |step| {
        let price_per_px = (high.units - low.units).max(0) as f64 / f64::from(plot.height);
        ((MIN_CELL_HEIGHT_PX * price_per_px) / step.units.max(1) as f64)
            .ceil()
            .max(1.0) as u64
    });
    let query = LiquidityQuery {
        from: UnixMs::new(first.as_u64().saturating_sub(bar_ms)),
        to: UnixMs::new(last.as_u64().saturating_add(bar_ms)),
        low,
        high,
        min_column_ms: (MIN_CELL_WIDTH_PX * bar_ms as f64 / spacing).ceil() as u64,
        min_row_steps: row_steps,
        contrast: paint.contrast,
    };
    let view = paint.source.view(query);
    if view.rects.is_empty() && view.unknown.is_empty() {
        return;
    }

    let anchor = scene
        .primary
        .series_percent_anchors
        .first()
        .copied()
        .flatten();
    let opacity = f32::from(paint.opacity_percent.clamp(5, 100)) / 100.0;
    let opacity = if footprint_text {
        opacity.min(FOOTPRINT_TEXT_MAX_ALPHA)
    } else {
        opacity
    };

    frame.with_clip(plot, |frame| {
        for range in &view.unknown {
            let Some((x0, x1)) = span_x(scene, paint.timeframe, range.start, range.end) else {
                continue;
            };
            fill_hatch(frame, plot, x0, x1, palette);
        }

        for rect in &view.rects {
            if let Some(cell) = cell_bounds(scene, paint.timeframe, rect, anchor, plot) {
                let base = match rect.side {
                    LiquiditySide::Bid => palette.success.base.color,
                    LiquiditySide::Ask => palette.danger.base.color,
                };
                let alpha = opacity * f32::from(rect.shade) / f32::from(SHADE_MAX);
                let color = Color { a: alpha, ..base };
                // Edges on whole pixels, so neighbouring cells leave no seams.
                let x = pixels.snapped_x_span(cell.x0, cell.x1);
                let y = pixels.snapped_y_span(cell.top, cell.bottom);
                frame.fill_rectangle(
                    Point::new(x.start, y.start),
                    Size::new(x.size, y.size),
                    color,
                );
            }
        }
    });
}

#[derive(Debug, Clone, Copy)]
struct Cell {
    x0: f32,
    x1: f32,
    top: f32,
    bottom: f32,
}

/// The screen rectangle of a grid rect, or `None` when it is off the plot.
fn cell_bounds(
    scene: &Scene,
    timeframe: Timeframe,
    rect: &LiquidityRect,
    anchor: Option<f32>,
    plot: Rectangle,
) -> Option<Cell> {
    let (x0, x1) = span_x(scene, timeframe, rect.start, rect.end)?;
    let high = scene.map_primary_plot_with_anchor_f32(rect.high.to_f32_lossy(), anchor);
    let low = scene.map_primary_plot_with_anchor_f32(rect.low.to_f32_lossy(), anchor);
    let top = high.min(low).max(0.0);
    let bottom = high.max(low).min(plot.height);
    if !(x0.is_finite() && x1.is_finite() && top.is_finite() && bottom.is_finite()) {
        return None;
    }
    if x1 <= 0.0 || x0 >= plot.width || bottom <= top {
        return None;
    }
    Some(Cell {
        x0,
        x1,
        top,
        bottom,
    })
}

/// Plot-local x of a time span. A bar's slot is centred on its unit, so the four
/// quarter columns of one bar fill that slot exactly.
fn span_x(scene: &Scene, timeframe: Timeframe, start: UnixMs, end: UnixMs) -> Option<(f32, f32)> {
    let x0 = x_for_time(scene, timeframe, start)?;
    let x1 = x_for_time(scene, timeframe, end)?;
    (x1 > x0).then_some((x0, x1))
}

pub(super) fn x_for_time(scene: &Scene, timeframe: Timeframe, time: UnixMs) -> Option<f32> {
    let bar_ms = timeframe.to_milliseconds().max(1);
    let bar_start = time.floor_to(timeframe);
    let bar = scene.x_unit_for_time(bar_start)? as f32;
    let fraction = (time.as_u64() - bar_start.as_u64()) as f32 / bar_ms as f32;
    let x = scene.map_x_plot_f32(bar + fraction - 0.5);
    x.is_finite().then_some(x)
}

/// Faint diagonal lines over an unknown span, clipped to the plot.
fn fill_hatch(frame: &mut PaintInputs, plot: Rectangle, x0: f32, x1: f32, palette: &Extended) {
    let x0 = x0.max(0.0);
    let x1 = x1.min(plot.width);
    if x1 <= x0 {
        return;
    }
    let width = x1 - x0;
    let height = plot.height;
    let spacing = ((width + height) / HATCH_MAX_LINES).max(HATCH_SPACING_PX);
    let bounds = Rectangle {
        x: x0,
        y: 0.0,
        width,
        height,
    };
    let path = canvas::Path::new(|builder| {
        let mut offset = 0.0;
        while offset <= width + height {
            builder.move_to(Point::new(x0 + offset, 0.0));
            builder.line_to(Point::new(x0 + offset - height, height));
            offset += spacing;
        }
    });
    let color = Color {
        a: HATCH_ALPHA,
        ..palette.background.base.text
    };
    frame.with_clip(bounds, |frame| {
        frame.stroke(
            &path,
            canvas::Stroke::default().with_color(color).with_width(1.0),
        );
    });
}
