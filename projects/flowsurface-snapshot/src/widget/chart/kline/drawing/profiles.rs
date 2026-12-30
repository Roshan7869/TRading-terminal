//! Text notes, fixed-range and anchored volume profiles, and anchored VWAP.

use super::*;
use crate::widget::chart::kline::footprint;
use data::chart::Basis;
use data::chart::kline::VwapBands;
use data::chart::kline::drawing::{
    EMPTY_NOTE_PLACEHOLDER, NOTE_WRAP_COLUMNS, NoteSize, note_lines,
};
use data::chart::kline::series::KlineSeries;
use data::chart::kline::studies::analysis::{
    DEFAULT_DRAWING_VALUE_AREA_PERCENT, NodeKind, RangeProfile, VwapPoint, volume_nodes,
};
use exchange::unit::Price;
use std::rc::Rc;

/// Share of the covered time span a profile's longest row may take.
const PROFILE_WIDTH_RATIO: f32 = 0.6;
const ANCHORED_PROFILE_WIDTH_RATIO: f32 = 0.3;
const PROFILE_MIN_WIDTH_PX: f32 = 40.0;
const NOTE_CHAR_WIDTH_RATIO: f32 = 0.6;
const NOTE_LINE_HEIGHT_RATIO: f32 = 1.3;

/// Screen placement of one drawing profile.
struct ProfileGeometry {
    profile: Rc<RangeProfile>,
    plot: Rectangle,
    left: f32,
    right: f32,
    width: f32,
    /// Whether the chart's history starts after the requested start time.
    partial_history: bool,
}

struct VwapGeometry {
    points: Rc<Vec<Option<VwapPoint>>>,
    first: usize,
    plot: Rectangle,
    partial_history: bool,
}

impl DrawingView<'_> {
    fn series(&self) -> Option<&KlineSeries> {
        self.context.coordinates.series.first()
    }

    /// Bars covered from `start` to `end` (the latest bar when `None`), and
    /// whether `start` lies before the loaded history.
    fn bar_range(&self, start: DrawingX, end: Option<DrawingX>) -> Option<(usize, usize, bool)> {
        let series = self.series()?;
        let latest = series.point_count().checked_sub(1)?;
        let (from, to) = match end {
            Some(end) => (start.min(end), Some(start.max(end))),
            None => (start, None),
        };
        match (self.context.coordinates.basis, from) {
            (Basis::Time(_), DrawingX::Time(from)) => {
                let to = match to {
                    Some(DrawingX::Time(to)) => to,
                    Some(DrawingX::Tick(_)) => return None,
                    None => UnixMs::new(u64::MAX),
                };
                let range = series.time_index_range(from, to);
                let partial = series.time_at_index(0).is_some_and(|first| from < first);
                (!range.is_empty()).then(|| (range.start, range.end - 1, partial))
            }
            (basis, DrawingX::Tick(_)) => {
                let units = basis.drawing_units_per_bar()?;
                let index = |x: DrawingX| x.tick_bar_position(units);
                let first = index(from)?;
                let last = match to {
                    Some(to) => index(to)?,
                    None => latest as f64,
                };
                if last < 0.0 || first > latest as f64 {
                    return None;
                }
                Some((
                    first.max(0.0).floor() as usize,
                    (last.floor() as usize).min(latest),
                    first < 0.0,
                ))
            }
            _ => None,
        }
    }

    fn bar_x(&self, index: usize) -> Option<f32> {
        let x = match self.context.coordinates.basis {
            Basis::Time(_) => DrawingX::Time(self.series()?.time_at_index(index)?),
            basis => DrawingX::Tick(index as f64 * basis.drawing_units_per_bar()? as f64),
        };
        self.x_overlay_for_anchor(x)
    }

    fn percent_anchor(&self) -> Option<f32> {
        self.context
            .scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten()
    }

    fn value_y(&self, value: f32) -> f32 {
        let scene = self.context.scene;
        scene.layout.regions.plot.y
            + scene.map_primary_plot_with_anchor_f32(value, self.percent_anchor())
    }

    fn price_y(&self, price: Price) -> f32 {
        self.value_y(price.to_f32_lossy())
    }

    fn main_plot(&self) -> Option<Rectangle> {
        self.panel_plot_bounds_in_overlay(self.context.scene.primary.panel_index)
    }

    /// The id of the saved drawing holding `object`, or a reserved one for a draft.
    fn analysis_id(&self, object: &DrawingObject) -> DrawingId {
        self.snapshot
            .entities
            .iter()
            .find(|drawing| std::ptr::eq(&drawing.object, object))
            .map_or(DrawingId(0), |drawing| drawing.id)
    }

    fn profile_geometry(&self, object: &DrawingObject) -> Option<ProfileGeometry> {
        let (start, end) = match object {
            DrawingObject::RangeProfile { start, end, .. } => (start.x, Some(end.x)),
            DrawingObject::AnchoredProfile { start, .. } => (start.x, None),
            _ => return None,
        };
        let cache = self.snapshot.analysis?;
        let series = self.series()?;
        let (first, last, partial_history) = self.bar_range(start, end)?;
        let profile = cache.range_profile(self.analysis_id(object), series, first, last)?;
        let left = self.bar_x(first)?;
        let right = self.bar_x(last)?;
        let plot = self.main_plot()?;
        let span = (right - left).abs();
        let width = match end {
            Some(_) => span * PROFILE_WIDTH_RATIO,
            None => (span * PROFILE_WIDTH_RATIO).min(plot.width * ANCHORED_PROFILE_WIDTH_RATIO),
        };
        Some(ProfileGeometry {
            profile,
            plot,
            left,
            right,
            width: width.max(PROFILE_MIN_WIDTH_PX),
            partial_history,
        })
    }

    pub(super) fn draw_profile(
        &self,
        frame: &mut PaintInputs,
        object: &DrawingObject,
        style: DrawingStyle,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        let nodes = match object {
            DrawingObject::RangeProfile { nodes, .. }
            | DrawingObject::AnchoredProfile { nodes, .. } => *nodes,
            _ => return,
        };
        let Some(geometry) = self.profile_geometry(object) else {
            return;
        };
        let distribution = &geometry.profile.distribution;
        let max_qty = distribution.max_qty.to_f64();
        if max_qty <= 0.0 {
            return;
        }
        let step = distribution.price_step;
        let color = iced_color(style.stroke_color, palette, generated_accents);
        let area = distribution.value_area(DEFAULT_DRAWING_VALUE_AREA_PERCENT);
        let (line_width, _) = pixels.quantized_stroke_width(style.normalized_stroke_width());
        let min_height = pixels.logical_width_from_physical(1);
        let anchor = self.percent_anchor();
        let (left, width, plot) = (geometry.left, geometry.width, geometry.plot);
        let line_end = geometry.right.max(left + width);

        frame.with_clip(plot, |frame| {
            frame.stroke(
                &canvas::Path::line(
                    Point::new(left, plot.y),
                    Point::new(left, plot.y + plot.height),
                ),
                canvas::Stroke::default()
                    .with_color(color.scale_alpha(0.5))
                    .with_width(line_width),
            );

            for level in &distribution.levels {
                let y = self.price_y(level.price);
                let height = footprint::row_height(self.context.scene, level.price, step, anchor)
                    .abs()
                    .max(min_height);
                if y + height < plot.y || y - height > plot.y + plot.height {
                    continue;
                }
                let inside =
                    area.is_some_and(|area| level.price >= area.val && level.price <= area.vah);
                let alpha = if inside { 0.4 } else { 0.18 };
                let length = width * (level.total_qty().to_f64() / max_qty) as f32;
                let rows = pixels.snapped_y_span(y - height * 0.5, y + height * 0.5);
                let fill_height = (rows.size - min_height).max(min_height);
                let ratio = pixels.ratio();
                let [classified_px, unknown_px] = footprint::split_pixels(
                    (length * ratio).round() as i64,
                    [level.classified_qty().units, level.unknown_qty.units],
                );
                let mut x = left;
                for (px, fill) in [
                    (classified_px, color.scale_alpha(alpha)),
                    (
                        unknown_px,
                        palette.background.strong.text.scale_alpha(alpha),
                    ),
                ] {
                    if px <= 0 {
                        continue;
                    }
                    let segment = px as f32 / ratio;
                    frame.fill_rectangle(
                        Point::new(x, rows.start),
                        Size::new(segment, fill_height),
                        fill,
                    );
                    x += segment;
                }
            }

            // Levels often coincide, so a label too close to another is left out.
            let mut labelled: Vec<f32> = Vec::new();
            let mut level_line = |price: Price, label: &str, color: iced::Color| {
                let y = self.price_y(price);
                frame.stroke(
                    &canvas::Path::line(Point::new(left, y), Point::new(line_end, y)),
                    canvas::Stroke::default()
                        .with_color(color)
                        .with_width(line_width),
                );
                if labelled.iter().any(|other| (other - y).abs() < TEXT_SIZE) {
                    return;
                }
                labelled.push(y);
                fill_drawing_label(
                    frame,
                    Point::new(line_end, y),
                    label.to_owned(),
                    color,
                    iced::Alignment::End,
                    iced::Alignment::End,
                );
            };
            if let Some(poc) = distribution.poc {
                level_line(poc.price, "POC", palette.warning.base.color);
            }
            if let Some(area) = area {
                level_line(area.vah, "VAH", color);
                level_line(area.val, "VAL", color);
            }
            if nodes.enabled {
                for node in volume_nodes(distribution, nodes) {
                    let (label, color) = match node.kind {
                        NodeKind::High => ("HVN", palette.success.base.color),
                        NodeKind::Low => ("LVN", palette.danger.base.color),
                    };
                    level_line(node.price, label, color.scale_alpha(0.8));
                }
            }

            let mut basis = geometry.profile.basis.label().to_owned();
            if geometry.partial_history {
                basis.push_str(", partial history");
            }
            fill_drawing_label(
                frame,
                Point::new(left + DRAWING_LABEL_GAP_PX, plot.y + 2.0),
                basis,
                palette.background.base.text,
                iced::Alignment::Start,
                iced::Alignment::Start,
            );
        });
    }

    fn vwap_geometry(&self, object: &DrawingObject) -> Option<VwapGeometry> {
        let DrawingObject::AnchoredVwap { start, .. } = object else {
            return None;
        };
        let cache = self.snapshot.analysis?;
        let series = self.series()?;
        let (first, _, partial_history) = self.bar_range(start.x, None)?;
        Some(VwapGeometry {
            points: cache.anchored_vwap(self.analysis_id(object), series, first),
            first,
            plot: self.main_plot()?,
            partial_history,
        })
    }

    /// Screen points of the VWAP offset by `deviations`, limited to visible bars
    /// and thinned to about one point per pixel.
    fn vwap_line(&self, geometry: &VwapGeometry, deviations: f64) -> Vec<Point> {
        let count = geometry.points.len();
        let (left, right) = (geometry.plot.x, geometry.plot.x + geometry.plot.width);
        let x_at = |offset: usize| self.bar_x(geometry.first + offset);
        // Bar positions grow with the index, so both ends can be searched for.
        let partition = |limit: f32| {
            let (mut low, mut high) = (0, count);
            while low < high {
                let middle = low + (high - low) / 2;
                if x_at(middle).is_some_and(|x| x < limit) {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            low
        };
        let start = partition(left).saturating_sub(1);
        let end = (partition(right) + 1).min(count);
        let stride = (end.saturating_sub(start) / geometry.plot.width.max(1.0) as usize).max(1);

        (start..end)
            .step_by(stride)
            .chain((end > start).then(|| end - 1))
            .filter_map(|offset| {
                let point = geometry.points.get(offset).copied().flatten()?;
                let value = point.vwap + deviations * point.deviation;
                Some(Point::new(x_at(offset)?, self.value_y(value as f32)))
            })
            .collect()
    }

    pub(super) fn draw_vwap(
        &self,
        frame: &mut PaintInputs,
        object: &DrawingObject,
        bands: VwapBands,
        style: DrawingStyle,
        palette: &Extended,
        generated_accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        let Some(geometry) = self.vwap_geometry(object) else {
            return;
        };
        let color = iced_color(style.stroke_color, palette, generated_accents);
        let (width, _) = pixels.quantized_stroke_width(style.normalized_stroke_width());
        let mut lines = vec![(0.0, color)];
        for (index, shown) in bands.into_iter().enumerate() {
            if shown {
                let deviations = (index + 1) as f64;
                let faded = color.scale_alpha(0.75 - 0.18 * index as f32);
                lines.push((deviations, faded));
                lines.push((-deviations, faded));
            }
        }

        frame.with_clip(geometry.plot, |frame| {
            for (deviations, color) in lines {
                let points = self.vwap_line(&geometry, deviations);
                let Some((first, rest)) = points.split_first() else {
                    continue;
                };
                let path = canvas::Path::new(|path| {
                    path.move_to(*first);
                    for point in rest {
                        path.line_to(*point);
                    }
                });
                frame.stroke(
                    &path,
                    canvas::Stroke::default()
                        .with_color(color)
                        .with_width(width),
                );
                if deviations == 0.0
                    && let Some(last) = points.last()
                {
                    let label = if geometry.partial_history {
                        "AVWAP (partial history)"
                    } else {
                        "AVWAP"
                    };
                    fill_drawing_label(
                        frame,
                        *last,
                        label.to_owned(),
                        color,
                        iced::Alignment::End,
                        iced::Alignment::End,
                    );
                }
            }
        });
    }

    fn note_layout(
        &self,
        anchor: DrawingAnchor,
        text: &str,
        size: NoteSize,
    ) -> Option<(Vec<String>, Rectangle)> {
        let origin = self.anchor_to_overlay_point(anchor)?;
        let mut lines = note_lines(text, NOTE_WRAP_COLUMNS);
        if lines.is_empty() {
            lines.push(EMPTY_NOTE_PLACEHOLDER.to_owned());
        }
        let columns = lines.iter().map(|line| line.chars().count()).max()?;
        let bounds = Rectangle {
            x: origin.x,
            y: origin.y,
            width: columns as f32 * size.points() * NOTE_CHAR_WIDTH_RATIO,
            height: lines.len() as f32 * size.points() * NOTE_LINE_HEIGHT_RATIO,
        };
        Some((lines, bounds))
    }

    pub(super) fn draw_note(
        &self,
        frame: &mut PaintInputs,
        anchor: DrawingAnchor,
        text: &str,
        size: NoteSize,
        color: iced::Color,
        palette: &Extended,
    ) {
        let Some(clip) = self.drawing_object_clip_bounds(anchor.panel_id) else {
            return;
        };
        let Some((lines, bounds)) = self.note_layout(anchor, text, size) else {
            return;
        };
        let color = if text.trim().is_empty() {
            palette.background.base.text.scale_alpha(0.5)
        } else {
            color
        };
        frame.with_clip(clip, |frame| {
            for (index, line) in lines.into_iter().enumerate() {
                frame.fill_text(canvas::Text {
                    content: line,
                    position: Point::new(
                        bounds.x,
                        bounds.y + index as f32 * size.points() * NOTE_LINE_HEIGHT_RATIO,
                    ),
                    size: iced::Pixels(size.points()),
                    color,
                    font: style::AZERET_MONO,
                    ..canvas::Text::default()
                });
            }
        });
    }

    pub(super) fn analysis_handle_points(
        &self,
        object: &DrawingObject,
    ) -> Vec<(DrawingHandleKind, Point)> {
        let handles = match object {
            DrawingObject::Text { anchor: start, .. }
            | DrawingObject::AnchoredProfile { start, .. }
            | DrawingObject::AnchoredVwap { start, .. } => {
                vec![(DrawingHandleKind::TrendlineStart, *start)]
            }
            DrawingObject::RangeProfile { start, end, .. } => vec![
                (DrawingHandleKind::TrendlineStart, *start),
                (DrawingHandleKind::TrendlineEnd, *end),
            ],
            _ => Vec::new(),
        };
        handles
            .into_iter()
            .filter_map(|(kind, anchor)| Some((kind, self.anchor_to_overlay_point(anchor)?)))
            .collect()
    }

    pub(super) fn hit_test_analysis_object(
        &self,
        object: &DrawingObject,
        point: Point,
        tolerance: f32,
    ) -> bool {
        let near_handle = self
            .analysis_handle_points(object)
            .iter()
            .any(|(_, handle)| {
                (handle.x - point.x).abs() <= tolerance && (handle.y - point.y).abs() <= tolerance
            });
        match object {
            DrawingObject::Text { anchor, text, size } => self
                .note_layout(*anchor, text, *size)
                .is_some_and(|(_, bounds)| contains_inclusive(bounds.expand(tolerance), point)),
            DrawingObject::RangeProfile { .. } | DrawingObject::AnchoredProfile { .. } => {
                // Only the start edge and the rows grab the pointer, so the rest of
                // the covered area still pans the chart.
                near_handle
                    || self.profile_geometry(object).is_some_and(|geometry| {
                        if !contains_inclusive(geometry.plot, point) {
                            return false;
                        }
                        let distribution = &geometry.profile.distribution;
                        let max_qty = distribution.max_qty.to_f64().max(f64::MIN_POSITIVE);
                        (point.x - geometry.left).abs() <= tolerance
                            || distribution.levels.iter().any(|level| {
                                let length =
                                    geometry.width * (level.total_qty().to_f64() / max_qty) as f32;
                                (point.y - self.price_y(level.price)).abs() <= tolerance * 0.5
                                    && point.x >= geometry.left
                                    && point.x <= geometry.left + length
                            })
                    })
            }
            DrawingObject::AnchoredVwap { .. } => {
                near_handle
                    || self.vwap_geometry(object).is_some_and(|geometry| {
                        contains_inclusive(geometry.plot, point)
                            && self.vwap_line(&geometry, 0.0).windows(2).any(|pair| {
                                point_segment_distance(point, pair[0], pair[1]) <= tolerance
                            })
                    })
            }
            _ => false,
        }
    }
}
