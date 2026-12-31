//! Developing POC and value area lines of the current recurring period.

use super::super::painting::PaintInputs;
use super::super::painting::PixelGeometry;
use super::super::scene::Scene;
use crate::widget::resolve_theme_color;
use data::chart::kline::ProfilePeriod;
use data::chart::kline::VolumeProfileColorConfig;
use data::chart::kline::series::KlineSeries;
use data::chart::kline::studies::analysis::{
    AnalysisCache, DevelopingPoint, current_period_first_index, current_session_first_index,
};
use data::config::theme::ACCENT_COUNT;
use exchange::unit::{Price, PriceStep};
use iced::theme::palette::Extended;
use iced::{Color, Point, Size};
use std::rc::Rc;

/// Developing points of the period holding the latest bar, or `None` when the
/// series has no bars. For a session, `None` also when the latest bar is outside
/// every session.
pub(super) fn current_period_developing(
    analysis: &AnalysisCache,
    series: &KlineSeries,
    period: ProfilePeriod,
    tick_size: PriceStep,
    use_trades: bool,
) -> Option<Rc<Vec<DevelopingPoint>>> {
    let first = match period {
        ProfilePeriod::Fixed(interval) => {
            current_period_first_index(series, interval.to_milliseconds())?
        }
        ProfilePeriod::Session(kind) => current_session_first_index(series, kind)?,
    };
    let points = analysis.developing(series, first, tick_size, use_trades);
    (!points.is_empty()).then_some(points)
}

/// Draws the developing POC and value area high and low as step lines: a
/// horizontal run per bar, joined by a vertical step where the level moves.
pub(super) fn paint_developing_lines(
    frame: &mut PaintInputs,
    scene: &Scene,
    pixels: PixelGeometry,
    points: &[DevelopingPoint],
    colors: VolumeProfileColorConfig,
    palette: &Extended,
    generated_accents: &[Color; ACCENT_COUNT],
) {
    let poc_color =
        resolve_theme_color(colors.filled_poc, palette, generated_accents).scale_alpha(0.85);
    let value_color = resolve_theme_color(colors.buy, palette, generated_accents).scale_alpha(0.6);
    let line_colors = [poc_color, value_color, value_color];
    let anchor = scene
        .primary
        .series_percent_anchors
        .first()
        .copied()
        .flatten();
    let thickness = pixels.logical_width_from_physical(1);

    let placed = points
        .iter()
        .filter_map(|point| {
            let x = scene.map_x_plot_f32(scene.x.axis.unit_from_time_f32(point.time)?);
            let level =
                |price: Price| scene.map_primary_plot_with_anchor_f32(price.to_f32_lossy(), anchor);
            x.is_finite()
                .then_some((x, [level(point.poc), level(point.vah), level(point.val)]))
        })
        .collect::<Vec<_>>();

    for window in placed.windows(2) {
        let (x, levels) = window[0];
        let (next_x, next_levels) = window[1];
        for ((&y, &next_y), color) in levels.iter().zip(next_levels.iter()).zip(line_colors) {
            if !y.is_finite() || !next_y.is_finite() {
                continue;
            }
            paint_span(frame, pixels, x, next_x, y, thickness, color);
            paint_vertical(frame, pixels, next_x, y, next_y, thickness, color);
        }
    }
}

fn paint_span(
    frame: &mut PaintInputs,
    pixels: PixelGeometry,
    start_x: f32,
    end_x: f32,
    y: f32,
    thickness: f32,
    color: Color,
) {
    let Some(span) = pixels.positive_x_span(start_x, end_x) else {
        return;
    };
    let rows = pixels.snapped_y_span(y - thickness * 0.5, y + thickness * 0.5);
    frame.fill_rectangle(
        Point::new(span.start, rows.start),
        Size::new(span.size, rows.size),
        color,
    );
}

fn paint_vertical(
    frame: &mut PaintInputs,
    pixels: PixelGeometry,
    x: f32,
    from_y: f32,
    to_y: f32,
    thickness: f32,
    color: Color,
) {
    let Some(columns) = pixels.positive_x_span(x - thickness * 0.5, x + thickness * 0.5) else {
        return;
    };
    let rows = pixels.snapped_y_span(from_y.min(to_y), from_y.max(to_y));
    frame.fill_rectangle(
        Point::new(columns.start, rows.start),
        Size::new(columns.size, rows.size),
        color,
    );
}
