use crate::style;
use crate::widget::chart::heatmap::Message;
use crate::widget::chart::heatmap::scene::Scene;
use crate::widget::chart::heatmap::scene::depth_grid::GridRing;
use crate::widget::chart::heatmap::ui;
use crate::widget::chart::heatmap::view;

use data::panel::ladder::Side;
use data::panel::liquidity::{ICEBERG_CAVEAT, IcebergCandidate, LiquidityTracker, Wall, WallState};
use data::util::abbr_large_numbers;
use exchange::UnixMs;
use exchange::unit::{MinTicksize, Qty};
use exchange::unit::{Price, PriceStep};

use iced::widget::canvas::Path;
use iced::{Alignment, Point, Rectangle, Renderer, Theme, mouse, widget::canvas};

const TOOLTIP_WIDTH: f32 = 204.0;
const TOOLTIP_HEIGHT: f32 = 66.0;
const TOOLTIP_PADDING: f32 = 12.0;
const TOOLTIP_COL_GAP_PX: f32 = 2.0;

const OVERLAY_LABEL_PAD_PX: f32 = 6.0;
const OVERLAY_SCALE_LABEL_TEXT_SIZE: f32 = style::text_size::TINY;

const TOOLTIP_ROW_OFFSETS: [i64; 3] = [1, 0, -1];
const TOOLTIP_COL_OFFSETS: [i64; 4] = [-2, -1, 0, 1];

const WALL_LINE_WIDTH_PX: f32 = 2.0;
/// Nearest distance at which a marker counts as hovered.
const MARKER_HOVER_PX: f32 = 4.0;
const MARKER_INFO_PADDING: f32 = 6.0;
const MARKER_INFO_LINE_HEIGHT: f32 = 13.0;
const MARKER_INFO_CHAR_WIDTH: f32 = 0.62;
/// Dark backing behind marker labels, so they read over trade bubbles.
const MARKER_LABEL_BG_ALPHA: f32 = 0.92;
const MARKER_LABEL_PAD_PX: f32 = 3.0;
/// Gap between a marker's row and the label drawn beside it.
const MARKER_LABEL_GAP_PX: f32 = 4.0;

/// Which side of its anchor point a marker label is drawn on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelSide {
    /// Text ends at the anchor and extends to the left.
    Before,
    /// Text starts at the anchor and extends to the right.
    After,
}

fn marker_label_width(content: &str) -> f32 {
    content.chars().count() as f32 * style::text_size::TINY * MARKER_INFO_CHAR_WIDTH
        + 2.0 * MARKER_LABEL_PAD_PX
}

const HIGHLIGHT_CROSSHAIR_GAP_PX: f32 = 1.0;
const HIGHLIGHT_BORDER_WIDTH_PX: f32 = 1.0;
const HIGHLIGHT_BORDER_ALPHA: f32 = 0.95;

const PAUSED_CTRL_TEXT: &str = "Paused";
const PAUSED_CTRL_ICON_GAP_PX: f32 = 6.0;
const PAUSED_CTRL_LABEL_TEXT_SIZE: f32 = style::text_size::SMALL;
const PAUSED_CTRL_BG_PAD_X: f32 = 6.0;

#[derive(Debug, Default)]
pub enum Interaction {
    #[default]
    Hovering,
    Panning {
        last_position: iced::Point,
    },
}

#[derive(Debug, Clone, Copy)]
struct TooltipLayout {
    rect: Rectangle,
    cell_w: f32,
    cell_h: f32,
    col_gap: f32,
}

impl TooltipLayout {
    fn from_cursor(bounds: Rectangle, local_x: f32, local_y: f32) -> Self {
        let should_draw_below = local_y < TOOLTIP_HEIGHT + TOOLTIP_PADDING;
        let should_draw_left = local_x > bounds.width - (TOOLTIP_WIDTH + TOOLTIP_PADDING);

        let x = if should_draw_left {
            local_x - TOOLTIP_WIDTH - TOOLTIP_PADDING
        } else {
            local_x + TOOLTIP_PADDING
        };

        let y = if should_draw_below {
            local_y + TOOLTIP_PADDING
        } else {
            local_y - TOOLTIP_HEIGHT - TOOLTIP_PADDING
        };

        let rect = Rectangle {
            x: x.max(0.0),
            y: y.max(0.0),
            width: TOOLTIP_WIDTH,
            height: TOOLTIP_HEIGHT,
        };

        let col_count = TOOLTIP_COL_OFFSETS.len() as f32;
        let col_gap = TOOLTIP_COL_GAP_PX;
        let cell_w = (TOOLTIP_WIDTH - ((col_count - 1.0) * col_gap)) / col_count;
        let cell_h = TOOLTIP_HEIGHT / (TOOLTIP_ROW_OFFSETS.len() as f32);

        Self {
            rect,
            cell_w,
            cell_h,
            col_gap,
        }
    }

    fn cell_center(&self, row_idx: usize, col_idx: usize) -> Point {
        let x = self.rect.x + ((col_idx as f32) * (self.cell_w + self.col_gap)) + self.cell_w / 2.0;
        let y = self.rect.y + ((row_idx as f32) * self.cell_h) + self.cell_h / 2.0;
        Point::new(x, y)
    }

    fn avoid_overlap(mut self, bounds: Rectangle, blocked: Rectangle) -> Self {
        if !Self::rects_overlap(self.rect, blocked) {
            return self;
        }

        let max_x = (bounds.width - self.rect.width).max(0.0);
        let max_y = (bounds.height - self.rect.height).max(0.0);

        let move_left_x = (blocked.x - TOOLTIP_PADDING - self.rect.width).clamp(0.0, max_x);
        let left_rect = Rectangle {
            x: move_left_x,
            ..self.rect
        };
        if !Self::rects_overlap(left_rect, blocked) {
            self.rect = left_rect;
            return self;
        }

        let move_down_y = (blocked.y + blocked.height + TOOLTIP_PADDING).clamp(0.0, max_y);
        let down_rect = Rectangle {
            y: move_down_y,
            ..self.rect
        };
        if !Self::rects_overlap(down_rect, blocked) {
            self.rect = down_rect;
            return self;
        }

        let move_up_y = (blocked.y - TOOLTIP_PADDING - self.rect.height).clamp(0.0, max_y);
        self.rect.y = move_up_y;
        self
    }

    fn rects_overlap(a: Rectangle, b: Rectangle) -> bool {
        let a_right = a.x + a.width;
        let a_bottom = a.y + a.height;
        let b_right = b.x + b.width;
        let b_bottom = b.y + b.height;

        a.x < b_right && a_right > b.x && a.y < b_bottom && a_bottom > b.y
    }
}

pub struct OverlayCanvas<'a> {
    pub tooltip_cache: &'a iced::widget::canvas::Cache,
    pub scale_labels_cache: &'a iced::widget::canvas::Cache,

    pub scene: &'a Scene,
    pub depth_grid: &'a GridRing,
    pub base_price: Option<Price>,
    pub step: PriceStep,
    pub scroll_ref_bucket: i64,
    pub qty_scale: f32,

    pub geometry: Option<view::OverlayGeometry>,

    /// Max qty used to scale the volume strip bars (display units).
    pub volume_strip_max_qty: Option<Qty>,
    /// Max qty used to scale the latest profile bars (display units).
    pub depth_profile_max_qty: Option<Qty>,
    /// Max qty used to scale the volume profile bars (display units, total=buy+sell).
    pub volume_profile_max_qty: Option<Qty>,

    pub is_paused: bool,

    pub liquidity: &'a LiquidityTracker,
    pub show_walls: bool,
    pub show_icebergs: bool,
    /// Width of a time bucket.
    pub interval_ms: u64,
    pub price_precision: MinTicksize,
    pub latest_bucket: i64,
}

impl<'a> canvas::Program<Message> for OverlayCanvas<'a> {
    type State = Interaction;

    fn update(
        &self,
        interaction: &mut Interaction,
        event: &iced::Event,
        bounds: Rectangle,
        cursor: iced_core::mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        match event {
            iced::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(cursor_in_abs) = cursor.position_over(bounds) {
                    if self.is_paused && self.paused_control_contains(bounds, cursor_in_abs) {
                        return Some(canvas::Action::publish(Message::PauseBtnClicked));
                    }

                    *interaction = Interaction::Panning {
                        last_position: cursor_in_abs,
                    };
                }
                None
            }
            iced::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                *interaction = Interaction::Hovering;
                None
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        interaction: &Interaction,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        if bounds.width <= 1.0 || bounds.height <= 1.0 {
            return vec![];
        }

        let scale_labels = self
            .scale_labels_cache
            .draw(renderer, bounds.size(), |frame| {
                let palette = theme.extended_palette();

                if self.is_paused {
                    self.draw_paused_control(frame, theme, bounds, cursor);
                }

                let strip_h_px = self
                    .geometry
                    .map(|g| (g.volume_strip_height_world * self.scene.camera.scale()).max(0.0))
                    .unwrap_or(0.0)
                    .clamp(0.0, bounds.height);
                let strip_top_y = (bounds.height - strip_h_px).clamp(0.0, bounds.height);

                // Volume strip denom label:
                // HUD-anchored to the overlay bounds (top-right of the whole overlay).
                if let Some(qty) = self.volume_strip_max_qty
                    && strip_h_px >= 16.0
                {
                    let x_pos = bounds.width - OVERLAY_LABEL_PAD_PX;

                    frame.fill_text(canvas::Text {
                        content: abbr_large_numbers(f64::from(qty)),
                        position: Point::new(x_pos, strip_top_y),
                        size: iced::Pixels(OVERLAY_SCALE_LABEL_TEXT_SIZE),
                        color: palette.background.base.text.scale_alpha(0.85),
                        font: style::AZERET_MONO,
                        align_x: Alignment::End.into(),
                        align_y: Alignment::Center.into(),
                        ..canvas::Text::default()
                    });
                }

                // Depth profile denom label:
                // anchored to the *world-space end* of the profile scale (x = profile_max_w_world).
                if let Some(qty) = self.depth_profile_max_qty {
                    let vw_px = bounds.width;

                    let profile_max_w_world = self
                        .geometry
                        .map(|g| g.depth_profile_max_width_world)
                        .unwrap_or(0.0);

                    if profile_max_w_world > 0.0 {
                        // Profile ends at world x = profile_max_w_world (since it starts at x=0)
                        let profile_end_px_x = self
                            .scene
                            .camera
                            .world_to_screen_x(profile_max_w_world, vw_px);

                        // Only draw if visible.
                        if (0.0..=vw_px).contains(&profile_end_px_x) {
                            let tx = profile_end_px_x;
                            let ty = OVERLAY_LABEL_PAD_PX;

                            frame.fill_text(canvas::Text {
                                content: abbr_large_numbers(f64::from(qty)),
                                position: Point::new(tx, ty),
                                size: iced::Pixels(OVERLAY_SCALE_LABEL_TEXT_SIZE),
                                color: palette.background.base.text.scale_alpha(0.85),
                                font: style::AZERET_MONO,
                                align_x: Alignment::End.into(),
                                align_y: Alignment::Start.into(),
                                ..canvas::Text::default()
                            });
                        }
                    }
                }

                // Trade profile denom label:
                // anchored to the *world-space end* of the volume-profile zone.
                if let Some(qty) = self.volume_profile_max_qty {
                    let vw_px = bounds.width;

                    let left_edge_world = self.geometry.map(|g| g.left_edge_world);
                    let volume_profile_max_w_world =
                        self.geometry.map(|g| g.volume_profile_max_width_world);

                    if let (Some(left_edge_world), Some(volume_profile_max_w_world)) =
                        (left_edge_world, volume_profile_max_w_world)
                        && left_edge_world.is_finite()
                        && volume_profile_max_w_world.is_finite()
                        && volume_profile_max_w_world > 0.0
                    {
                        let volume_profile_end_world_x =
                            left_edge_world + volume_profile_max_w_world;

                        let end_px_x = self
                            .scene
                            .camera
                            .world_to_screen_x(volume_profile_end_world_x, vw_px);

                        if end_px_x.is_finite() && (0.0..=vw_px).contains(&end_px_x) {
                            let tx = (end_px_x - OVERLAY_LABEL_PAD_PX).clamp(0.0, vw_px);
                            let ty = OVERLAY_LABEL_PAD_PX;

                            frame.fill_text(canvas::Text {
                                content: abbr_large_numbers(f64::from(qty)),
                                position: Point::new(tx, ty),
                                size: iced::Pixels(OVERLAY_SCALE_LABEL_TEXT_SIZE),
                                color: palette.background.base.text.scale_alpha(0.85),
                                font: style::AZERET_MONO,
                                align_x: Alignment::Start.into(),
                                align_y: Alignment::Start.into(),
                                ..canvas::Text::default()
                            });
                        }
                    }
                }
            });

        // Walls and candidates are few and bounded, so they are not cached.
        let markers = self.draw_markers(renderer, theme, bounds, cursor);
        let base =
            |markers: Option<canvas::Geometry>| markers.into_iter().chain([scale_labels]).collect();

        let Some(pos) = cursor.position_over(bounds) else {
            return base(markers);
        };

        if self.is_paused && self.paused_control_contains(bounds, pos) {
            return base(markers);
        }

        let tooltip = self.tooltip_cache.draw(renderer, bounds.size(), |frame| {
            let cell_width = self.scene.cell.width_world();
            let cell_height = self.scene.cell.height_world();

            let tex_w = self.depth_grid.tex_w() as i64;
            let tex_h = self.depth_grid.tex_h() as i64;

            if tex_w <= 0 || tex_h <= 0 {
                return;
            }

            let origin0 = self.scene.params.origin_x();
            if !origin0.is_finite() || cell_width <= 0.0 || cell_height <= 0.0 {
                return;
            }

            let local_x = pos.x - bounds.x;
            let local_y = pos.y - bounds.y;

            let [world_x, world_y] =
                self.scene
                    .camera
                    .screen_to_world(local_x, local_y, bounds.width, bounds.height);

            let x_bin_rel_f = (world_x / cell_width) + origin0;
            if !x_bin_rel_f.is_finite() {
                return;
            }

            let x_bin_rel = x_bin_rel_f.floor();
            let snapped_world_x = (x_bin_rel - origin0) * cell_width;

            let steps_per_y_bin = self.scene.params.steps_per_y_bin();
            let y_phase_steps = self.scene.params.y_phase_steps();
            let base_rel_y_bin = {
                let steps_at_y = super::step_floor_from_world_y(world_y, cell_height);
                (steps_at_y + y_phase_steps).div_euclid(steps_per_y_bin.max(1))
            };

            let snapped_world_y = super::world_y_for_y_bin_center(
                base_rel_y_bin,
                steps_per_y_bin,
                y_phase_steps,
                cell_height,
            );

            let snap_px_x = self
                .scene
                .camera
                .world_to_screen_x(snapped_world_x, bounds.width);
            let snap_px_y =
                self.scene
                    .camera
                    .world_to_screen_y(snapped_world_y, bounds.width, bounds.height);

            let x = (snap_px_x.round() + 0.5).clamp(0.0, bounds.width);
            let y = (snap_px_y.round() + 0.5).clamp(0.0, bounds.height);

            if let Interaction::Panning { .. } = interaction {
                self.draw_full_crosshair(frame, theme, bounds, x, y);
                return;
            }

            let base_bucket_abs = self.scroll_ref_bucket.saturating_add(x_bin_rel as i64);

            let y_start_bin = self.scene.params.heatmap_start_bin();

            let any_nonzero = self.tooltip_neighborhood_has_data(
                tex_w,
                tex_h,
                base_rel_y_bin,
                base_bucket_abs,
                y_start_bin,
            );

            if !any_nonzero {
                self.draw_full_crosshair(frame, theme, bounds, x, y);
                return;
            }

            if let Some(neighborhood_rect) = self.tooltip_neighborhood_rect_px(
                bounds,
                origin0,
                cell_width,
                cell_height,
                steps_per_y_bin,
                base_rel_y_bin,
                base_bucket_abs,
            ) {
                self.draw_crosshair_around_rect(frame, theme, bounds, x, y, neighborhood_rect);
                self.draw_neighborhood_outline(frame, theme, neighborhood_rect);
            } else {
                self.draw_full_crosshair(frame, theme, bounds, x, y);
            }

            let palette = theme.extended_palette();
            let bg = palette.background.weakest.color.scale_alpha(0.90);
            let mut layout = TooltipLayout::from_cursor(bounds, local_x, local_y);

            if self.is_paused {
                layout = layout.avoid_overlap(bounds, self.paused_control_local_rect(bounds));
            }

            frame.fill_rectangle(layout.rect.position(), layout.rect.size(), bg);

            let oldest_bucket = self.latest_bucket.saturating_sub(tex_w.saturating_sub(1));

            for (row_idx, &dy) in TOOLTIP_ROW_OFFSETS.iter().enumerate() {
                let rel_y_bin = base_rel_y_bin.saturating_add(dy);
                let y_tex = rel_y_bin.saturating_sub(y_start_bin);
                if y_tex < 0 || y_tex >= tex_h {
                    continue;
                }

                for (col_idx, &dx) in TOOLTIP_COL_OFFSETS.iter().enumerate() {
                    let bucket = base_bucket_abs.saturating_add(dx);
                    if bucket < oldest_bucket || bucket > self.latest_bucket {
                        continue;
                    }
                    let x_ring = self.depth_grid.ring_x_for_bucket(bucket) as i64;
                    if x_ring < 0 || x_ring >= tex_w {
                        continue;
                    }

                    let idx = (y_tex as usize) * (tex_w as usize) + (x_ring as usize);
                    if idx >= self.depth_grid.bids_len() || idx >= self.depth_grid.asks_len() {
                        continue;
                    }

                    let (bid_u32, ask_u32) =
                        match (self.depth_grid.get_bid(idx), self.depth_grid.get_ask(idx)) {
                            (Some(b), Some(a)) => (b, a),
                            _ => continue,
                        };

                    if bid_u32 == 0 && ask_u32 == 0 {
                        continue;
                    }

                    let (is_bid, qty_u32) = if bid_u32 >= ask_u32 {
                        (true, bid_u32)
                    } else {
                        (false, ask_u32)
                    };

                    let qty: f32 = (qty_u32 as f32) / self.qty_scale;
                    let color = if is_bid {
                        palette.success.strong.color
                    } else {
                        palette.danger.strong.color
                    };

                    frame.fill_text(canvas::Text {
                        content: abbr_large_numbers(qty as f64),
                        position: layout.cell_center(row_idx, col_idx),
                        size: iced::Pixels(crate::style::text_size::TINY),
                        color: color.scale_alpha(0.95),
                        align_x: Alignment::Center.into(),
                        align_y: Alignment::Center.into(),
                        font: crate::style::AZERET_MONO,
                        ..canvas::Text::default()
                    });
                }
            }
        });

        std::iter::once(tooltip)
            .chain(base(markers))
            .collect::<Vec<_>>()
    }

    fn mouse_interaction(
        &self,
        interaction: &Interaction,
        bounds: iced::Rectangle,
        cursor: mouse::Cursor,
    ) -> mouse::Interaction {
        if let Some(pos) = cursor.position_over(bounds) {
            if self.is_paused && self.paused_control_contains(bounds, pos) {
                return mouse::Interaction::Pointer;
            }

            if let Interaction::Panning { .. } = interaction {
                mouse::Interaction::Grabbing
            } else {
                mouse::Interaction::Crosshair
            }
        } else {
            mouse::Interaction::default()
        }
    }
}

impl<'a> OverlayCanvas<'a> {
    /// Screen position of a price row and of the start of a time bucket.
    fn marker_point(
        &self,
        base_price: Price,
        price: Price,
        time: UnixMs,
        bounds: Rectangle,
    ) -> Option<Point> {
        let origin = self.scene.params.origin_x();
        let cell_width = self.scene.cell.width_world();
        if !origin.is_finite() || cell_width <= 0.0 || self.interval_ms == 0 {
            return None;
        }
        let bucket = (time.as_u64() / self.interval_ms) as i64;
        let world_x = ((bucket - self.scroll_ref_bucket) as f32 - origin) * cell_width;
        let steps = (price.units - base_price.units) / self.step.units.max(1);
        let world_y = -((steps as f32 + 0.5) * self.scene.cell.height_world());
        let [x, y] =
            self.scene
                .camera
                .world_to_screen(world_x, world_y, bounds.width, bounds.height);
        (x.is_finite() && y.is_finite()).then_some(Point::new(x, y))
    }

    fn draw_markers(
        &self,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) -> Option<canvas::Geometry> {
        if !self.show_walls && !self.show_icebergs {
            return None;
        }
        let base_price = self.base_price?;
        let palette = theme.extended_palette();
        let hover = cursor.position_in(bounds);
        let row_half = |a: Price| {
            let next = Price::from_units(a.units.saturating_add(self.step.units));
            let time = UnixMs::new(0);
            self.marker_point(base_price, a, time, bounds)
                .zip(self.marker_point(base_price, next, time, bounds))
                .map_or(MARKER_HOVER_PX, |(a, b)| {
                    ((a.y - b.y).abs() * 0.5).max(MARKER_HOVER_PX)
                })
        };

        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let mut info = Vec::new();
        let side_color = |is_bid: bool| {
            if is_bid {
                palette.success.strong.color
            } else {
                palette.danger.strong.color
            }
        };
        // A label that would cover an earlier one is left out; hover still works.
        let mut placed: Vec<Rectangle> = Vec::new();
        let mut label = |frame: &mut canvas::Frame,
                         content: String,
                         position: Point,
                         color,
                         side: LabelSide,
                         align_y: iced::alignment::Vertical| {
            let size = style::text_size::TINY;
            let width = marker_label_width(&content);
            let top = match align_y {
                iced::alignment::Vertical::Bottom => position.y - size,
                iced::alignment::Vertical::Center => position.y - size * 0.5,
                _ => position.y,
            };
            let left = match side {
                LabelSide::Before => position.x - width,
                LabelSide::After => position.x,
            };
            let area = Rectangle::new(Point::new(left, top), iced::Size::new(width, size));
            if placed.iter().any(|other| other.intersects(&area)) {
                return;
            }
            placed.push(area);
            frame.fill_rectangle(
                Point::new(left, top),
                iced::Size::new(width, size),
                iced::Color::BLACK.scale_alpha(MARKER_LABEL_BG_ALPHA),
            );
            let (text_x, align_x) = match side {
                LabelSide::Before => (position.x - MARKER_LABEL_PAD_PX, Alignment::End),
                LabelSide::After => (position.x + MARKER_LABEL_PAD_PX, Alignment::Start),
            };
            frame.fill_text(canvas::Text {
                content,
                position: Point::new(text_x, position.y),
                color,
                size: iced::Pixels(size),
                font: style::AZERET_MONO,
                align_x: align_x.into(),
                align_y,
                ..canvas::Text::default()
            });
        };

        if self.show_icebergs {
            for iceberg in self.liquidity.icebergs() {
                let now = UnixMs::new(
                    (self.latest_bucket.max(0) as u64).saturating_mul(self.interval_ms),
                );
                let Some(point) = self.marker_point(base_price, iceberg.price, now, bounds) else {
                    continue;
                };
                if point.y < 0.0 || point.y > bounds.height {
                    continue;
                }
                // Right of the row's marker while it fits in the plot,
                // otherwise left of it.
                let content = format!("Iceberg candidate {}", iceberg.score);
                let width = marker_label_width(&content);
                let (x, side) = if point.x + MARKER_LABEL_GAP_PX + width <= bounds.width {
                    (point.x + MARKER_LABEL_GAP_PX, LabelSide::After)
                } else {
                    (
                        (point.x - MARKER_LABEL_GAP_PX).max(width),
                        LabelSide::Before,
                    )
                };
                label(
                    &mut frame,
                    content,
                    Point::new(x, point.y),
                    side_color(iceberg.is_bid),
                    side,
                    Alignment::Center.into(),
                );
                if hover.is_some_and(|hover| {
                    (hover.y - point.y).abs() <= row_half(iceberg.price)
                        && (x - hover.x).abs() <= 48.0
                }) {
                    info = self.iceberg_info(iceberg);
                }
            }
        }

        if self.show_walls {
            for wall in self.liquidity.walls() {
                let end = UnixMs::new(wall.last_seen.as_u64().saturating_add(self.interval_ms));
                let (Some(from), Some(to)) = (
                    self.marker_point(base_price, wall.price, wall.first_seen, bounds),
                    self.marker_point(base_price, wall.price, end, bounds),
                ) else {
                    continue;
                };
                if to.x < 0.0 || from.x > bounds.width || to.y < 0.0 || to.y > bounds.height {
                    continue;
                }
                let state = wall.state();
                let active = state == WallState::Active;
                let color = side_color(wall.is_bid).scale_alpha(if active { 0.95 } else { 0.55 });
                frame.stroke(
                    &Path::line(from, to),
                    canvas::Stroke::default()
                        .with_color(color)
                        .with_width(WALL_LINE_WIDTH_PX),
                );
                let text = if active {
                    format!("Wall {}", abbr_large_numbers(wall.last.to_f64()))
                } else {
                    format!("Wall {}", state.label())
                };
                label(
                    &mut frame,
                    text,
                    Point::new(to.x.min(bounds.width), to.y),
                    color,
                    LabelSide::Before,
                    Alignment::End.into(),
                );
                if hover.is_some_and(|hover| {
                    (from.x..=to.x).contains(&hover.x)
                        && (hover.y - to.y).abs() <= row_half(wall.price)
                }) {
                    info = self.wall_info(wall);
                }
            }
        }

        if !info.is_empty() {
            let chars = info.iter().map(|line| line.chars().count()).max();
            let width = chars.unwrap_or(0) as f32 * style::text_size::TINY * MARKER_INFO_CHAR_WIDTH
                + 2.0 * MARKER_INFO_PADDING;
            let height = info.len() as f32 * MARKER_INFO_LINE_HEIGHT + 2.0 * MARKER_INFO_PADDING;
            // Away from the cursor, so it does not cover the depth tooltip.
            let top = if hover.is_some_and(|hover| hover.y < bounds.height * 0.5) {
                (bounds.height - height - MARKER_INFO_PADDING).max(0.0)
            } else {
                MARKER_INFO_PADDING
            };
            frame.fill_rectangle(
                Point::new(MARKER_INFO_PADDING, top),
                iced::Size::new(width, height),
                palette.background.weakest.color.scale_alpha(0.92),
            );
            for (row, line) in info.into_iter().enumerate() {
                frame.fill_text(canvas::Text {
                    content: line,
                    position: Point::new(
                        2.0 * MARKER_INFO_PADDING,
                        top + MARKER_INFO_PADDING + row as f32 * MARKER_INFO_LINE_HEIGHT,
                    ),
                    color: palette.background.base.text,
                    size: iced::Pixels(style::text_size::TINY),
                    font: style::AZERET_MONO,
                    ..canvas::Text::default()
                });
            }
        }

        Some(frame.into_geometry())
    }

    fn wall_info(&self, wall: &Wall) -> Vec<String> {
        let quantity = |qty: Qty| abbr_large_numbers(qty.to_f64());
        let side = if wall.is_bid { Side::Bid } else { Side::Ask };
        vec![
            format!(
                "{} wall {}  {}",
                if side.is_bid() { "Bid" } else { "Ask" },
                wall.price.to_string(self.price_precision),
                wall.state().label()
            ),
            format!(
                "peak {}  avg {}  last {}",
                quantity(wall.peak),
                quantity(wall.average()),
                quantity(wall.last)
            ),
            format!("lasted {:.1} s", wall.duration_ms() as f64 / 1_000.0),
            format!(
                "traded {}  pulled (inferred) {}",
                quantity(wall.traded),
                quantity(wall.pulled())
            ),
            format!("replenished {}x", wall.replenished),
        ]
    }

    fn iceberg_info(&self, iceberg: IcebergCandidate) -> Vec<String> {
        let quantity = |qty: Qty| abbr_large_numbers(qty.to_f64());
        let mut lines = vec![
            format!(
                "Iceberg candidate {}  score {}",
                iceberg.price.to_string(self.price_precision),
                iceberg.score
            ),
            format!(
                "traded {}  max shown {}  refills {}",
                quantity(iceberg.traded),
                quantity(iceberg.max_displayed),
                iceberg.refills
            ),
        ];
        lines.extend(
            ICEBERG_CAVEAT
                .split_inclusive(". ")
                .map(|sentence| sentence.trim_end().to_owned()),
        );
        lines
    }

    fn paused_control_contains(&self, bounds: Rectangle, point_abs: Point) -> bool {
        ui::paused_control_rect(bounds).contains(point_abs)
    }

    fn paused_control_local_rect(&self, bounds: Rectangle) -> Rectangle {
        let control_abs = ui::paused_control_rect(bounds);

        Rectangle {
            x: control_abs.x - bounds.x,
            y: control_abs.y - bounds.y,
            width: control_abs.width,
            height: control_abs.height,
        }
    }

    fn draw_paused_control(
        &self,
        frame: &mut canvas::Frame,
        theme: &Theme,
        bounds: Rectangle,
        cursor: mouse::Cursor,
    ) {
        let palette = theme.extended_palette();
        let control_rect = self.paused_control_local_rect(bounds);

        let icon_size = ui::pause_icon_size(bounds);
        let icon_rect = Rectangle {
            x: control_rect.x + control_rect.width - PAUSED_CTRL_BG_PAD_X - icon_size,
            y: control_rect.y + ((control_rect.height - icon_size) * 0.5),
            width: icon_size,
            height: icon_size,
        };

        let hovered = cursor
            .position_over(bounds)
            .map(|p| self.paused_control_contains(bounds, p))
            .unwrap_or(false);

        let alpha = if hovered { 0.72 } else { 0.50 };
        let bg_alpha = if hovered { 0.66 } else { 0.54 };

        frame.fill_rectangle(
            control_rect.position(),
            control_rect.size(),
            if palette.is_dark {
                palette.background.weak.color.scale_alpha(bg_alpha)
            } else {
                palette.background.strong.color.scale_alpha(bg_alpha)
            },
        );

        let inset = (icon_rect.width * 0.18).max(1.0);
        let left = icon_rect.x + inset;
        let right = icon_rect.x + icon_rect.width - inset;
        let top = icon_rect.y + inset;
        let bottom = icon_rect.y + icon_rect.height - inset;
        let mid_y = (top + bottom) * 0.5;

        let mut b = canvas::path::Builder::new();
        b.move_to(Point::new(left, top));
        b.line_to(Point::new(right, mid_y));
        b.line_to(Point::new(left, bottom));
        b.close();

        frame.fill(&b.build(), palette.primary.strong.color.scale_alpha(alpha));

        frame.fill_text(canvas::Text {
            content: PAUSED_CTRL_TEXT.to_owned(),
            position: Point::new(
                icon_rect.x - PAUSED_CTRL_ICON_GAP_PX,
                control_rect.y + (control_rect.height * 0.5),
            ),
            size: iced::Pixels(PAUSED_CTRL_LABEL_TEXT_SIZE),
            color: palette.background.base.text.scale_alpha(0.82),
            font: style::AZERET_MONO,
            align_x: Alignment::End.into(),
            align_y: Alignment::Center.into(),
            ..canvas::Text::default()
        });
    }

    fn draw_full_crosshair(
        &self,
        frame: &mut canvas::Frame,
        theme: &Theme,
        bounds: Rectangle,
        x: f32,
        y: f32,
    ) {
        let stroke = style::chart_crosshair(theme);

        frame.stroke(
            &Path::line(Point::new(x, 0.0), Point::new(x, bounds.height)),
            stroke,
        );
        frame.stroke(
            &Path::line(Point::new(0.0, y), Point::new(bounds.width, y)),
            stroke,
        );
    }

    fn draw_crosshair_around_rect(
        &self,
        frame: &mut canvas::Frame,
        theme: &Theme,
        bounds: Rectangle,
        x: f32,
        y: f32,
        rect: Rectangle,
    ) {
        let stroke = style::chart_crosshair(theme);

        let cut_left = (rect.x - HIGHLIGHT_CROSSHAIR_GAP_PX).clamp(0.0, bounds.width);
        let cut_right = (rect.x + rect.width + HIGHLIGHT_CROSSHAIR_GAP_PX).clamp(0.0, bounds.width);
        let cut_top = (rect.y - HIGHLIGHT_CROSSHAIR_GAP_PX).clamp(0.0, bounds.height);
        let cut_bottom =
            (rect.y + rect.height + HIGHLIGHT_CROSSHAIR_GAP_PX).clamp(0.0, bounds.height);

        if (cut_left..=cut_right).contains(&x) {
            if cut_top > 0.0 {
                frame.stroke(
                    &Path::line(Point::new(x, 0.0), Point::new(x, cut_top)),
                    stroke,
                );
            }
            if cut_bottom < bounds.height {
                frame.stroke(
                    &Path::line(Point::new(x, cut_bottom), Point::new(x, bounds.height)),
                    stroke,
                );
            }
        } else {
            frame.stroke(
                &Path::line(Point::new(x, 0.0), Point::new(x, bounds.height)),
                stroke,
            );
        }

        if (cut_top..=cut_bottom).contains(&y) {
            if cut_left > 0.0 {
                frame.stroke(
                    &Path::line(Point::new(0.0, y), Point::new(cut_left, y)),
                    stroke,
                );
            }
            if cut_right < bounds.width {
                frame.stroke(
                    &Path::line(Point::new(cut_right, y), Point::new(bounds.width, y)),
                    stroke,
                );
            }
        } else {
            frame.stroke(
                &Path::line(Point::new(0.0, y), Point::new(bounds.width, y)),
                stroke,
            );
        }
    }

    fn draw_neighborhood_outline(&self, frame: &mut canvas::Frame, theme: &Theme, rect: Rectangle) {
        let mut rect_w = rect.width.max(0.0);
        let mut rect_h = rect.height.max(0.0);

        if rect_w < 1.0 || rect_h < 1.0 {
            return;
        }

        let palette = theme.extended_palette();

        let stroke = canvas::Stroke {
            style: canvas::Style::Solid(
                palette
                    .secondary
                    .strong
                    .color
                    .scale_alpha(HIGHLIGHT_BORDER_ALPHA),
            ),
            width: HIGHLIGHT_BORDER_WIDTH_PX,
            ..canvas::Stroke::default()
        };

        let x = rect.x.round() + 0.5;
        let y = rect.y.round() + 0.5;
        rect_w = (rect_w.round() - 1.0).max(0.0);
        rect_h = (rect_h.round() - 1.0).max(0.0);

        frame.stroke(
            &Path::rectangle(Point::new(x, y), iced::Size::new(rect_w, rect_h)),
            stroke,
        );
    }

    fn tooltip_neighborhood_has_data(
        &self,
        tex_w: i64,
        tex_h: i64,
        base_rel_y_bin: i64,
        base_bucket_abs: i64,
        y_start_bin: i64,
    ) -> bool {
        let oldest_bucket = self.latest_bucket.saturating_sub(tex_w.saturating_sub(1));

        for &dy in &TOOLTIP_ROW_OFFSETS {
            let rel_y_bin = base_rel_y_bin.saturating_add(dy);
            let y_tex = rel_y_bin.saturating_sub(y_start_bin);
            if y_tex < 0 || y_tex >= tex_h {
                continue;
            }

            for &dx in &TOOLTIP_COL_OFFSETS {
                let bucket = base_bucket_abs.saturating_add(dx);
                if bucket < oldest_bucket || bucket > self.latest_bucket {
                    continue;
                }
                let x_ring = self.depth_grid.ring_x_for_bucket(bucket) as i64;
                if x_ring < 0 || x_ring >= tex_w {
                    continue;
                }

                let idx = (y_tex as usize) * (tex_w as usize) + (x_ring as usize);

                if let Some((bid, ask)) = self.depth_grid.get_pair(idx)
                    && (bid != 0 || ask != 0)
                {
                    return true;
                }
            }
        }

        false
    }

    fn tooltip_neighborhood_rect_px(
        &self,
        bounds: Rectangle,
        origin0: f32,
        cell_width: f32,
        cell_height: f32,
        steps_per_y_bin: i64,
        base_rel_y_bin: i64,
        base_bucket_abs: i64,
    ) -> Option<Rectangle> {
        let min_col = TOOLTIP_COL_OFFSETS.iter().copied().min()?;
        let max_col = TOOLTIP_COL_OFFSETS.iter().copied().max()?;
        let min_row = TOOLTIP_ROW_OFFSETS.iter().copied().min()?;
        let max_row = TOOLTIP_ROW_OFFSETS.iter().copied().max()?;

        let left_bucket = base_bucket_abs.saturating_add(min_col);
        let right_bucket_excl = base_bucket_abs.saturating_add(max_col.saturating_add(1));

        let left_world_x = (((left_bucket - self.scroll_ref_bucket) as f32) - origin0) * cell_width;
        let right_world_x =
            (((right_bucket_excl - self.scroll_ref_bucket) as f32) - origin0) * cell_width;

        let min_rel_y_bin = base_rel_y_bin.saturating_add(min_row);
        let max_rel_y_bin = base_rel_y_bin.saturating_add(max_row);
        let y_bin_h_world = (steps_per_y_bin.max(1) as f32) * cell_height;
        let y_phase_world = self.scene.params.y_phase_steps() as f32 * cell_height;

        let top_world_y = y_phase_world - (max_rel_y_bin as f32 + 1.0) * y_bin_h_world;
        let bottom_world_y = y_phase_world - (min_rel_y_bin as f32) * y_bin_h_world;

        let [x0_px, y0_px] = self.scene.camera.world_to_screen(
            left_world_x,
            top_world_y,
            bounds.width,
            bounds.height,
        );
        let [x1_px, y1_px] = self.scene.camera.world_to_screen(
            right_world_x,
            bottom_world_y,
            bounds.width,
            bounds.height,
        );

        if !x0_px.is_finite() || !y0_px.is_finite() || !x1_px.is_finite() || !y1_px.is_finite() {
            return None;
        }

        let left_px = x0_px.min(x1_px).clamp(0.0, bounds.width);
        let right_px = x0_px.max(x1_px).clamp(0.0, bounds.width);
        let top_px = y0_px.min(y1_px).clamp(0.0, bounds.height);
        let bottom_px = y0_px.max(y1_px).clamp(0.0, bounds.height);

        let rect_w = (right_px - left_px).max(0.0);
        let rect_h = (bottom_px - top_px).max(0.0);

        if rect_w < 1.0 || rect_h < 1.0 {
            return None;
        }

        Some(Rectangle {
            x: left_px,
            y: top_px,
            width: rect_w,
            height: rect_h,
        })
    }
}
