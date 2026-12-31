//! Walls and iceberg candidates over the candles. The marks come from the
//! pane's liquidity layer; this places them, and reads one out on hover.

use super::super::interaction::LayerContext;
use super::super::layout::LayoutHitZone;
use super::super::painting::{PaintInputs, PixelGeometry};
use super::super::scene::XAxis;
use super::LayerPaintPhase;
use super::liquidity::x_for_time;
use super::readout;
use data::chart::kline::{LiquidityMark, LiquidityMarkKind as MarkKind, LiquidityMarks, MarkFate};
use data::panel::liquidity::WallState;
use data::util::abbr_large_numbers;
use exchange::unit::{MinTicksize, Price};
use exchange::{Timeframe, UnixMs};
use iced::theme::palette::Extended;
use iced::widget::canvas;
use iced::{Color, Point, Rectangle};

const WALL_WIDTH_PX: f32 = 2.0;
const END_RADIUS_PX: f32 = 3.0;
const WALL_HIT_PX: f32 = 5.0;
const DIAMOND_HALF_PX: f32 = 3.5;
const DIAMOND_HIT_PX: f32 = 7.0;
/// Past walls shorter than this on screen are left out.
const PAST_WALL_MIN_PX: f32 = 3.0;
const STANDING_PER_SIDE: usize = 8;
const PAST_WALLS: usize = 100;
const ICEBERGS: usize = 60;
/// Labels closer than this to one already placed are left out.
const LABEL_GAP_PX: f32 = 12.0;
const LABEL_LIFT_PX: f32 = 3.0;
const INACTIVE_ALPHA: f32 = 0.35;
const DIAMOND_FILL_ALPHA: f32 = 0.25;
const DASH: &[f32] = &[4.0, 3.0];

pub struct LiquidityMarksObject<'a> {
    marks: &'a LiquidityMarks,
    timeframe: Timeframe,
    show_walls: bool,
    show_icebergs: bool,
}

impl<'a> LiquidityMarksObject<'a> {
    pub fn new(
        marks: &'a LiquidityMarks,
        timeframe: Timeframe,
        show_walls: bool,
        show_icebergs: bool,
    ) -> Self {
        Self {
            marks,
            timeframe,
            show_walls,
            show_icebergs,
        }
    }

    pub(super) fn paint(
        &self,
        phase: LayerPaintPhase,
        context: LayerContext<'_>,
        frame: &mut PaintInputs,
        palette: &Extended,
        pixels: PixelGeometry,
    ) {
        match phase {
            LayerPaintPhase::AfterIndicators => self.fill(frame, context, palette, pixels),
            LayerPaintPhase::Overlay => self.fill_hover(frame, context, palette),
            LayerPaintPhase::Underlay | LayerPaintPhase::BeforeIndicators => {}
        }
    }

    fn fill(
        &self,
        frame: &mut PaintInputs,
        context: LayerContext<'_>,
        palette: &Extended,
        pixels: PixelGeometry,
    ) {
        let shapes = self.shapes(context);
        if shapes.walls.is_empty() && shapes.icebergs.is_empty() {
            return;
        }
        let scene = context.scene;
        let width = pixels.quantized_stroke_width(WALL_WIDTH_PX).0;
        let thin = pixels.quantized_stroke_width(1.0).0;

        frame.with_clip(*scene.primary_plot(), |frame| {
            for shape in &shapes.walls {
                let base = side_color(shape.mark.is_bid, palette);
                let (alpha, dashed, end) = match shape.mark.fate {
                    MarkFate::Standing => (1.0, false, None),
                    MarkFate::Ended(WallState::Consumed) => (1.0, false, Some(true)),
                    MarkFate::Ended(WallState::Withdrawn) => (1.0, true, Some(false)),
                    MarkFate::Ended(_) | MarkFate::Unknown => (INACTIVE_ALPHA, false, None),
                };
                let color = Color { a: alpha, ..base };
                let segments: &[f32] = if dashed { DASH } else { &[] };
                let stroke = canvas::Stroke {
                    line_dash: canvas::LineDash {
                        segments,
                        offset: 0,
                    },
                    ..canvas::Stroke::default()
                        .with_color(color)
                        .with_width(width)
                };
                frame.stroke(
                    &canvas::Path::line(
                        Point::new(shape.x0, shape.y),
                        Point::new(shape.x1, shape.y),
                    ),
                    stroke,
                );
                let end_point = Point::new(shape.x1, shape.y);
                match end {
                    Some(true) => {
                        frame.fill(&canvas::Path::circle(end_point, END_RADIUS_PX), color)
                    }
                    Some(false) => frame.stroke(
                        &canvas::Path::circle(end_point, END_RADIUS_PX),
                        canvas::Stroke::default().with_color(color).with_width(thin),
                    ),
                    None => {}
                }
            }

            // Standing walls carry their size at the right edge. A label that
            // would sit on an earlier one is left out; the larger walls go first.
            let mut placed: Vec<Point> = Vec::new();
            for shape in shapes
                .walls
                .iter()
                .filter(|shape| shape.mark.fate == MarkFate::Standing)
            {
                let MarkKind::Wall { average, .. } = shape.mark.kind else {
                    continue;
                };
                let at = Point::new(shape.x1, shape.y - LABEL_LIFT_PX);
                if placed
                    .iter()
                    .any(|other| distance(*other, at) < LABEL_GAP_PX)
                {
                    continue;
                }
                placed.push(at);
                frame.fill_text(canvas::Text {
                    content: abbr_large_numbers(average.to_f64()),
                    position: at,
                    color: side_color(shape.mark.is_bid, palette),
                    size: crate::style::text_size::TINY.into(),
                    font: crate::style::AZERET_MONO,
                    align_x: iced::Alignment::End.into(),
                    align_y: iced::Alignment::End.into(),
                    ..Default::default()
                });
            }

            for shape in &shapes.icebergs {
                let standing = shape.mark.fate == MarkFate::Standing;
                let base = side_color(shape.mark.is_bid, palette);
                let alpha = if standing { 1.0 } else { INACTIVE_ALPHA };
                let path = diamond(shape.x, shape.y);
                if standing {
                    frame.fill(
                        &path,
                        Color {
                            a: DIAMOND_FILL_ALPHA,
                            ..base
                        },
                    );
                }
                frame.stroke(
                    &path,
                    canvas::Stroke::default()
                        .with_color(Color { a: alpha, ..base })
                        .with_width(thin),
                );
            }
        });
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
        let Some(hit) = self.nearest(context, position) else {
            return;
        };
        let lines = hit.lines(series.ticker_info.min_ticksize);
        let plot = *scene.primary_plot();
        let plot = Rectangle {
            x: origin.x + plot.x,
            y: origin.y + plot.y,
            ..plot
        };
        readout::draw(frame, plot, position, lines, palette);
    }

    /// The mark under `position` (widget coordinates), icebergs first since
    /// they are drawn on top, then the nearest.
    fn nearest(&self, context: LayerContext<'_>, position: Point) -> Option<Hit<'a>> {
        let scene = context.scene;
        if scene.layout.hit_test(position) != LayoutHitZone::PanelPlot(scene.primary.panel_index) {
            return None;
        }
        let origin = scene.layout.regions.plot;
        let local = Point::new(position.x - origin.x, position.y - origin.y);
        let shapes = self.shapes(context);

        let iceberg = shapes
            .icebergs
            .iter()
            .map(|shape| (distance(local, Point::new(shape.x, shape.y)), *shape))
            .filter(|(distance, _)| *distance <= DIAMOND_HIT_PX)
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, shape)) = iceberg {
            return Some(Hit::Iceberg(shape));
        }
        shapes
            .walls
            .iter()
            .filter(|shape| {
                (local.y - shape.y).abs() <= WALL_HIT_PX
                    && (shape.x0 - WALL_HIT_PX..=shape.x1 + WALL_HIT_PX).contains(&local.x)
            })
            .map(|shape| ((local.y - shape.y).abs(), *shape))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, shape)| Hit::Wall(shape))
    }

    /// The walls and candidates to draw, in plot-local pixels.
    fn shapes(&self, context: LayerContext<'_>) -> Shapes<'a> {
        let mut shapes = Shapes::default();
        let scene = context.scene;
        if !matches!(scene.x.axis, XAxis::Time { .. }) {
            return shapes;
        }
        let plot = *scene.primary_plot();
        let (Some(start), Some(end)) = (
            scene.time_for_x_unit(scene.x.min_unit),
            scene.time_for_x_unit(scene.x.max_unit.saturating_add(1)),
        ) else {
            return shapes;
        };
        let anchor = scene
            .primary
            .series_percent_anchors
            .first()
            .copied()
            .flatten();
        let half_row = self.marks.row_step().units / 2;
        let left = plot.x;
        let right = plot.x + plot.width;
        let x_of = |time: UnixMs| -> Option<f32> {
            if time < start {
                Some(left)
            } else if time > end {
                Some(right)
            } else {
                x_for_time(scene, self.timeframe, time)
            }
        };
        // A bid is grouped down, so its row is price..price+step; an ask is
        // grouped up, so its row is price-step..price. Each is drawn at its middle.
        let y_of = |mark: &LiquidityMark| -> Option<f32> {
            let mid = if mark.is_bid {
                mark.price.units.saturating_add(half_row)
            } else {
                mark.price.units.saturating_sub(half_row)
            };
            let y = scene
                .map_primary_plot_with_anchor_f32(Price::from_units(mid).to_f32_lossy(), anchor);
            (y.is_finite() && y >= plot.y && y <= plot.y + plot.height).then_some(y)
        };

        let mut standing: Vec<(f64, WallShape<'a>)> = Vec::new();
        let mut past: Vec<(f64, WallShape<'a>)> = Vec::new();
        let mut icebergs: Vec<(UnixMs, IcebergShape<'a>)> = Vec::new();
        for mark in self.marks.marks() {
            if mark.last_seen < start || mark.first_seen > end {
                continue;
            }
            match mark.kind {
                MarkKind::Wall { average, .. } if self.show_walls => {
                    let Some(y) = y_of(mark) else { continue };
                    let Some(x0) = x_of(mark.first_seen) else {
                        continue;
                    };
                    if mark.fate == MarkFate::Standing {
                        standing.push((
                            average.to_f64(),
                            WallShape {
                                mark,
                                x0,
                                x1: right,
                                y,
                            },
                        ));
                    } else {
                        let Some(x1) = x_of(mark.last_seen) else {
                            continue;
                        };
                        if x1 - x0 < PAST_WALL_MIN_PX {
                            continue;
                        }
                        past.push((average.to_f64(), WallShape { mark, x0, x1, y }));
                    }
                }
                MarkKind::Iceberg { .. } if self.show_icebergs => {
                    let Some(y) = y_of(mark) else { continue };
                    let Some(x) = x_of(mark.first_seen) else {
                        continue;
                    };
                    if x < left || x > right {
                        continue;
                    }
                    icebergs.push((mark.first_seen, IcebergShape { mark, x, y }));
                }
                _ => {}
            }
        }

        // Standing walls: the largest few per side. Past walls: the largest in view.
        let mut kept = Vec::new();
        for is_bid in [true, false] {
            let mut side: Vec<_> = standing
                .iter()
                .filter(|(_, shape)| shape.mark.is_bid == is_bid)
                .copied()
                .collect();
            side.sort_by(|a, b| b.0.total_cmp(&a.0));
            kept.extend(
                side.into_iter()
                    .take(STANDING_PER_SIDE)
                    .map(|(_, shape)| shape),
            );
        }
        past.sort_by(|a, b| b.0.total_cmp(&a.0));
        shapes
            .walls
            .extend(past.into_iter().take(PAST_WALLS).map(|(_, shape)| shape));
        shapes.walls.extend(kept);

        icebergs.sort_by_key(|item| std::cmp::Reverse(item.0));
        shapes.icebergs = icebergs
            .into_iter()
            .take(ICEBERGS)
            .map(|(_, shape)| shape)
            .collect();
        shapes
    }
}

#[derive(Clone, Copy)]
struct WallShape<'m> {
    mark: &'m LiquidityMark,
    x0: f32,
    x1: f32,
    y: f32,
}

#[derive(Clone, Copy)]
struct IcebergShape<'m> {
    mark: &'m LiquidityMark,
    x: f32,
    y: f32,
}

#[derive(Default)]
struct Shapes<'m> {
    walls: Vec<WallShape<'m>>,
    icebergs: Vec<IcebergShape<'m>>,
}

#[derive(Clone, Copy)]
enum Hit<'m> {
    Wall(WallShape<'m>),
    Iceberg(IcebergShape<'m>),
}

impl Hit<'_> {
    fn lines(self, min_ticksize: MinTicksize) -> Vec<String> {
        match self {
            Self::Wall(shape) => wall_lines(shape.mark, min_ticksize),
            Self::Iceberg(shape) => iceberg_lines(shape.mark, min_ticksize),
        }
    }
}

fn wall_lines(mark: &LiquidityMark, min_ticksize: MinTicksize) -> Vec<String> {
    let MarkKind::Wall {
        average,
        pulled_bps,
        ..
    } = mark.kind
    else {
        return Vec::new();
    };
    let state = match mark.fate {
        MarkFate::Standing => WallState::Active.label(),
        MarkFate::Ended(state) => state.label(),
        MarkFate::Unknown => "state unknown",
    };
    vec![
        format!("{} wall", side_name(mark.is_bid)),
        mark.price.to_string(min_ticksize),
        format!("Average {}", abbr_large_numbers(average.to_f64())),
        format!("State: {state}"),
        format!("Pulled {}% of peak (inferred)", u32::from(pulled_bps) / 100),
        format!(
            "Stood {}",
            duration(
                mark.last_seen
                    .as_u64()
                    .saturating_sub(mark.first_seen.as_u64())
            )
        ),
    ]
}

fn iceberg_lines(mark: &LiquidityMark, min_ticksize: MinTicksize) -> Vec<String> {
    let MarkKind::Iceberg {
        traded,
        max_displayed,
        refills,
    } = mark.kind
    else {
        return Vec::new();
    };
    vec![
        format!("{} iceberg candidate", side_name(mark.is_bid)),
        mark.price.to_string(min_ticksize),
        format!("Traded {}", abbr_large_numbers(traded.to_f64())),
        format!(
            "Shown at most {}",
            abbr_large_numbers(max_displayed.to_f64())
        ),
        format!("Refills {refills}"),
        "Inferred, not confirmed".to_string(),
    ]
}

fn side_name(is_bid: bool) -> &'static str {
    if is_bid { "Bid" } else { "Ask" }
}

fn side_color(is_bid: bool, palette: &Extended) -> Color {
    if is_bid {
        palette.success.base.color
    } else {
        palette.danger.base.color
    }
}

fn distance(a: Point, b: Point) -> f32 {
    (a.x - b.x).hypot(a.y - b.y)
}

fn diamond(x: f32, y: f32) -> canvas::Path {
    let h = DIAMOND_HALF_PX;
    canvas::Path::new(|path| {
        path.move_to(Point::new(x, y - h));
        path.line_to(Point::new(x + h, y));
        path.line_to(Point::new(x, y + h));
        path.line_to(Point::new(x - h, y));
        path.close();
    })
}

/// "42 s" under a minute, then "3 min 5 s".
fn duration(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds < 60 {
        format!("{seconds} s")
    } else {
        format!("{} min {} s", seconds / 60, seconds % 60)
    }
}
