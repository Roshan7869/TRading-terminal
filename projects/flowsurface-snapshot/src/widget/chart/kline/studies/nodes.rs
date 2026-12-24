//! High and low volume node markers across a study volume profile.

use super::super::painting::PaintInputs;
use super::super::painting::PixelGeometry;
use super::super::scene::Scene;
use crate::widget::resolve_theme_color;
use data::chart::kline::ProfileDistribution;
use data::chart::kline::VolumeProfileColorConfig;
use data::chart::kline::studies::analysis::{NodeKind, volume_nodes};
use data::config::theme::ACCENT_COUNT;
use iced::theme::palette::Extended;
use iced::{Color, Point, Size};

/// Draws a thin line across the profile at every high and low volume node.
/// Nodes are inferred from the profile's shape, so the markers only show where
/// volume is concentrated or thin, not who traded there.
pub(super) fn paint_volume_nodes(
    frame: &mut PaintInputs,
    scene: &Scene,
    pixels: PixelGeometry,
    distribution: &ProfileDistribution,
    colors: VolumeProfileColorConfig,
    palette: &Extended,
    generated_accents: &[Color; ACCENT_COUNT],
    left: f32,
    width: f32,
) {
    if !colors.nodes.enabled || width <= 0.0 || !width.is_finite() {
        return;
    }
    let anchor = scene
        .primary
        .series_percent_anchors
        .first()
        .copied()
        .flatten();
    let thickness = pixels.logical_width_from_physical(1);
    let high_color =
        resolve_theme_color(colors.filled_poc, palette, generated_accents).scale_alpha(0.9);
    let low_color =
        resolve_theme_color(colors.naked_poc, palette, generated_accents).scale_alpha(0.6);

    for node in volume_nodes(distribution, colors.nodes) {
        let y = scene.map_primary_plot_with_anchor_f32(node.price.to_f32_lossy(), anchor);
        if !y.is_finite() {
            continue;
        }
        let color = match node.kind {
            NodeKind::High => high_color,
            NodeKind::Low => low_color,
        };
        let Some(span) = pixels.positive_x_span(left, left + width) else {
            continue;
        };
        let rows = pixels.snapped_y_span(y - thickness * 0.5, y + thickness * 0.5);
        frame.fill_rectangle(
            Point::new(span.start, rows.start),
            Size::new(span.size, rows.size),
            color,
        );
    }
}
