use crate::widget::chart::heatmap::scene::{
    camera::Camera,
    cell::{Cell, MIN_ROW_PX},
};
use data::chart::heatmap::HistoricalDepth;
use exchange::UnixMs;
use exchange::adapter::MarketKind;
use exchange::unit::{Price, PriceStep, Qty};

#[derive(Clone, Copy)]
pub struct TimeView<'a> {
    pub camera: &'a Camera,
    pub latest_bucket: i64,
    pub interval_ms: u64,
    pub column_world: f32,
    pub phase: f32,
}

impl TimeView<'_> {
    pub fn screen_x(self, time: UnixMs, width: f32) -> f32 {
        let bucket = (time.as_u64() / self.interval_ms.max(1)) as i64;
        self.camera.world_to_screen_x(
            ((bucket - self.latest_bucket) as f32 - self.phase) * self.column_world,
            width,
        )
    }

    pub fn time_at_x(self, x: f32, width: f32) -> UnixMs {
        let world = self.camera.screen_to_world_x(x, width);
        let relative = (world / self.column_world.max(f32::EPSILON) + self.phase).round() as i64;
        UnixMs::new(
            (self.latest_bucket.saturating_add(relative).max(0) as u64)
                .saturating_mul(self.interval_ms),
        )
    }
}

use iced::time::Instant;

/// Throttle depth denom recompute while interacting (keeps zoom smooth)
const NORM_RECOMPUTE_THROTTLE_MS: u64 = 100;
/// Share of visible order sizes that reach full colour. Bigger orders are clipped.
const SCALE_QUANTILE: f64 = 0.97;
/// Time constant (ms) of the colour scale smoothing.
const SCALE_EMA_MS: f64 = 1000.0;
const SKETCH_BINS: usize = 1024;
const SKETCH_BINS_PER_DOUBLING: f64 = 16.0;
const DEPTH_PROFILE_RIGHT_PAD_PX: f32 = 8.0;

#[derive(Debug, Clone, Copy)]
pub enum Anchor {
    Live {
        scroll_ref_bucket: i64,
        render_latest_time: u64,
        x_phase_bucket: f32,
    },
    Paused {
        scroll_ref_bucket: i64,
        render_latest_time: u64,
        x_phase_bucket: f32,
        frozen_base_price: Option<Price>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowStateChange {
    Unchanged,
    PausedFromLive,
    ResumedToLive,
}

impl Default for Anchor {
    fn default() -> Self {
        Anchor::Live {
            scroll_ref_bucket: 0,
            render_latest_time: 0,
            x_phase_bucket: 0.0,
        }
    }
}

impl Anchor {
    pub fn is_paused(&self) -> bool {
        matches!(self, Anchor::Paused { .. })
    }

    pub fn scroll_ref_bucket(&self) -> i64 {
        match self {
            Anchor::Live {
                scroll_ref_bucket, ..
            } => *scroll_ref_bucket,
            Anchor::Paused {
                scroll_ref_bucket, ..
            } => *scroll_ref_bucket,
        }
    }

    pub fn set_scroll_ref_bucket_if_zero(&mut self, v: i64) {
        let slot = match self {
            Anchor::Live {
                scroll_ref_bucket, ..
            } => scroll_ref_bucket,
            Anchor::Paused {
                scroll_ref_bucket, ..
            } => scroll_ref_bucket,
        };
        if *slot == 0 {
            *slot = v;
        }
    }

    pub fn render_latest_time(&self) -> u64 {
        match self {
            Anchor::Live {
                render_latest_time, ..
            } => *render_latest_time,
            Anchor::Paused {
                render_latest_time, ..
            } => *render_latest_time,
        }
    }

    pub fn x_phase_bucket(&self) -> f32 {
        match self {
            Anchor::Live { x_phase_bucket, .. } => *x_phase_bucket,
            Anchor::Paused { x_phase_bucket, .. } => *x_phase_bucket,
        }
    }

    /// Update monotonic render time + phase while Live.
    pub fn update_live_timing(&mut self, bucketed_time: u64, phase_bucket: f32) {
        if let Anchor::Live {
            render_latest_time,
            x_phase_bucket,
            ..
        } = self
        {
            *render_latest_time = (*render_latest_time).max(bucketed_time);
            *x_phase_bucket = phase_bucket;
        }
    }

    /// Render time used for view/overlay computations.
    /// While paused, clamp to the latest bucket we actually have data for to avoid "future" drift.
    pub fn effective_render_latest_time(&self, latest_time: u64) -> u64 {
        let render_latest_time = self.render_latest_time();
        if self.is_paused() && render_latest_time > 0 && latest_time > 0 {
            render_latest_time.min(latest_time)
        } else {
            render_latest_time
        }
    }

    /// Base price used for rendering.
    /// While paused, use the frozen base-price snapshot.
    pub fn effective_base_price(&self, live_base_price: Option<Price>) -> Option<Price> {
        match self {
            Anchor::Live { .. } => live_base_price,
            Anchor::Paused {
                frozen_base_price, ..
            } => *frozen_base_price,
        }
    }

    /// Updates anchor state based on x=0 visibility.
    /// Returns true if follow state changed.
    pub fn update_auto_follow(
        &mut self,
        x0_visible: bool,
        live_render_latest_time: u64,
        live_x_phase_bucket: f32,
        current_base_price: Option<Price>,
    ) -> bool {
        match self {
            Anchor::Live {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                if !x0_visible {
                    // Transition to Paused
                    *self = Anchor::Paused {
                        render_latest_time: live_render_latest_time.max(*render_latest_time),
                        x_phase_bucket: live_x_phase_bucket.max(*x_phase_bucket),
                        frozen_base_price: current_base_price,
                        scroll_ref_bucket: *scroll_ref_bucket,
                    };
                    true
                } else {
                    false
                }
            }
            Anchor::Paused {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                if x0_visible {
                    // Transition to Live
                    *self = Anchor::Live {
                        scroll_ref_bucket: *scroll_ref_bucket,
                        render_latest_time: *render_latest_time,
                        x_phase_bucket: *x_phase_bucket,
                    };

                    true
                } else {
                    false
                }
            }
        }
    }

    /// Advance live timing, apply x=0 auto-follow, and if we resumed this frame,
    /// immediately align Live timing to the current bucket/phase.
    pub fn tick_live_and_auto_follow(
        &mut self,
        exchange_now_ms: u64,
        aggr_time: u64,
        x0_visible: bool,
        current_base_price: Option<Price>,
    ) -> FollowStateChange {
        let (bucketed_time, render_latest_time, phase_bucket) =
            self.live_timing(exchange_now_ms, aggr_time);

        self.update_live_timing(bucketed_time, phase_bucket);

        let changed = self.update_auto_follow(
            x0_visible,
            render_latest_time,
            phase_bucket,
            current_base_price,
        );

        if !changed {
            return FollowStateChange::Unchanged;
        }

        let state_change = if self.is_paused() {
            FollowStateChange::PausedFromLive
        } else {
            FollowStateChange::ResumedToLive
        };

        if state_change == FollowStateChange::ResumedToLive {
            self.update_live_timing(bucketed_time, phase_bucket);
        }

        state_change
    }

    /// Explicitly resume from paused state (used by pause/resume button).
    pub fn resume_to_live(&mut self) -> bool {
        match self {
            Anchor::Paused {
                scroll_ref_bucket,
                render_latest_time,
                x_phase_bucket,
                ..
            } => {
                *self = Anchor::Live {
                    scroll_ref_bucket: *scroll_ref_bucket,
                    render_latest_time: *render_latest_time,
                    x_phase_bucket: *x_phase_bucket,
                };

                true
            }
            Anchor::Live { .. } => false,
        }
    }

    /// Apply a new mid price update.
    /// Keep live base price updated regardless of pause state.
    pub fn apply_mid_price(&mut self, mid_rounded: Price, base_price: &mut Option<Price>) {
        let _ = self;
        *base_price = Some(mid_rounded);
    }

    /// Ensure scroll_ref_bucket is initialized and compute origin.x (bucket delta + phase).
    /// Returns (scroll_ref_bucket, origin_x).
    pub fn sync_scroll_ref_and_origin_x(&mut self, render_bucket: i64) -> (i64, f32) {
        self.set_scroll_ref_bucket_if_zero(render_bucket);
        let scroll_ref_bucket = self.scroll_ref_bucket();

        let delta_buckets: i64 = render_bucket - scroll_ref_bucket;
        let origin_x: f32 = (delta_buckets as f32) + self.x_phase_bucket();

        (scroll_ref_bucket, origin_x)
    }

    /// Computes "live" render timing from an exchange clock
    ///
    /// Returns:
    /// - `bucketed`: exchange_now rounded down to bucket start
    /// - `live_render_latest_time`: monotonic render latest time while live (paused stays frozen)
    /// - `live_phase_bucket`: fractional phase within the current bucket [0, 1)
    fn live_timing(&self, exchange_now_ms: u64, aggr_time: u64) -> (u64, u64, f32) {
        let aggr_time = aggr_time.max(1);
        let bucketed = round_time_to_bucket(exchange_now_ms, aggr_time);

        let live_render_latest_time = match &self {
            Anchor::Live {
                render_latest_time, ..
            } => render_latest_time.max(&bucketed),
            Anchor::Paused {
                render_latest_time, ..
            } => render_latest_time,
        };

        let live_phase_ms = exchange_now_ms.saturating_sub(*live_render_latest_time);
        let live_phase_bucket = (live_phase_ms as f32 / aggr_time as f32).clamp(0.0, 0.999_999);

        (bucketed, *live_render_latest_time, live_phase_bucket)
    }
}

#[derive(Default, Debug, Clone, Copy)]
pub enum RebuildPolicy {
    /// Full rebuild should run immediately
    Immediate { force_rebuild_from_historical: bool },
    /// Full rebuild should run once interaction settles
    Debounced {
        last_input: Instant,
        force_rebuild_from_historical: bool,
    },
    /// No pending rebuild requested.
    #[default]
    Idle,
}

impl RebuildPolicy {
    #[inline]
    pub fn immediate() -> Self {
        RebuildPolicy::Immediate {
            force_rebuild_from_historical: false,
        }
    }

    /// Promote current policy to Immediate while preserving any pending "force from historical".
    #[inline]
    pub fn promote_to_immediate(self) -> Self {
        match self {
            RebuildPolicy::Idle => RebuildPolicy::immediate(),
            RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            } => RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            },
            RebuildPolicy::Debounced {
                force_rebuild_from_historical,
                ..
            } => RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            },
        }
    }

    /// Request that the next full rebuild is done by rebuilding from historical (one-shot).
    /// If currently Idle, this also schedules an Immediate rebuild.
    #[inline]
    pub fn request_rebuild_from_historical(self) -> Self {
        match self {
            RebuildPolicy::Idle => RebuildPolicy::Immediate {
                force_rebuild_from_historical: true,
            },
            RebuildPolicy::Immediate { .. } => RebuildPolicy::Immediate {
                force_rebuild_from_historical: true,
            },
            RebuildPolicy::Debounced { last_input, .. } => RebuildPolicy::Debounced {
                last_input,
                force_rebuild_from_historical: true,
            },
        }
    }

    /// Consume the one-shot directive (used by `rebuild_all()`).
    #[inline]
    pub fn take_force_rebuild_from_historical(&mut self) -> bool {
        match self {
            RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            } => std::mem::replace(force_rebuild_from_historical, false),
            RebuildPolicy::Debounced {
                force_rebuild_from_historical,
                ..
            } => std::mem::replace(force_rebuild_from_historical, false),
            RebuildPolicy::Idle => false,
        }
    }

    pub fn mark_input(self, now: Instant) -> Self {
        match self {
            RebuildPolicy::Immediate {
                force_rebuild_from_historical,
            } => RebuildPolicy::Debounced {
                last_input: now,
                force_rebuild_from_historical,
            },
            RebuildPolicy::Debounced {
                force_rebuild_from_historical,
                ..
            } => RebuildPolicy::Debounced {
                last_input: now,
                force_rebuild_from_historical,
            },
            RebuildPolicy::Idle => RebuildPolicy::Debounced {
                last_input: now,
                force_rebuild_from_historical: false,
            },
        }
    }

    #[inline]
    pub fn decide(self, now: Instant, debounce_ms: u64) -> (bool, bool, RebuildPolicy) {
        match self {
            RebuildPolicy::Immediate { .. } => (false, true, RebuildPolicy::Idle),
            RebuildPolicy::Idle => (false, false, RebuildPolicy::Idle),
            RebuildPolicy::Debounced {
                last_input,
                force_rebuild_from_historical,
            } => {
                let due =
                    (now.saturating_duration_since(last_input).as_millis() as u64) >= debounce_ms;
                if due {
                    (true, true, RebuildPolicy::Idle)
                } else {
                    (
                        true,
                        false,
                        RebuildPolicy::Debounced {
                            last_input,
                            force_rebuild_from_historical,
                        },
                    )
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ExchangeClock {
    Uninit,
    Anchored {
        anchor_exchange_ms: u64,
        anchor_instant: Instant,
        monotonic_estimate_ms: u64,
    },
}

impl ExchangeClock {
    pub fn anchor_with_update(self, depth_update_t: u64) -> Self {
        let now = Instant::now();

        let predicted = match self {
            ExchangeClock::Anchored {
                anchor_exchange_ms,
                anchor_instant,
                monotonic_estimate_ms,
            } => {
                let elapsed_ms = now.saturating_duration_since(anchor_instant).as_millis() as u64;
                let p = anchor_exchange_ms.saturating_add(elapsed_ms);
                p.max(monotonic_estimate_ms)
            }
            ExchangeClock::Uninit => 0,
        };

        let monotonic = depth_update_t.max(predicted);

        ExchangeClock::Anchored {
            anchor_exchange_ms: monotonic,
            anchor_instant: now,
            monotonic_estimate_ms: monotonic,
        }
    }

    pub fn estimate_now_ms(self, now: Instant) -> Option<u64> {
        match self {
            ExchangeClock::Uninit => None,
            ExchangeClock::Anchored {
                anchor_exchange_ms,
                anchor_instant,
                monotonic_estimate_ms,
            } => {
                let elapsed_ms = now.saturating_duration_since(anchor_instant).as_millis() as u64;
                Some(
                    anchor_exchange_ms
                        .saturating_add(elapsed_ms)
                        .max(monotonic_estimate_ms),
                )
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ViewConfig {
    // Overlays
    pub depth_profile_col_width_px: f32,
    pub volume_strip_height_pct: f32,
    pub volume_profile_width_pct: f32,

    // Y downsampling
    pub max_steps_per_y_bin: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct OverlayGeometryConfig {
    pub depth_profile_col_width_px: f32,
    pub volume_strip_height_pct: f32,
    pub volume_profile_width_pct: f32,
}

impl ViewConfig {
    fn overlay_geometry_config(&self) -> OverlayGeometryConfig {
        OverlayGeometryConfig {
            depth_profile_col_width_px: self.depth_profile_col_width_px,
            volume_strip_height_pct: self.volume_strip_height_pct,
            volume_profile_width_pct: self.volume_profile_width_pct,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct OverlayGeometry {
    pub left_edge_world: f32,
    pub right_edge_world: f32,
    pub top_edge_world: f32,
    pub bottom_edge_world: f32,

    pub depth_profile_max_width_world: f32,
    pub volume_profile_max_width_world: f32,
    pub volume_strip_height_world: f32,
}

impl OverlayGeometry {
    pub fn compute(
        camera: &Camera,
        viewport_px: iced::Size,
        cfg: OverlayGeometryConfig,
    ) -> Option<Self> {
        let [vw_px, vh_px] = viewport_px.into();

        if !vw_px.is_finite() || vw_px <= 1.0 || !vh_px.is_finite() || vh_px <= 1.0 {
            return None;
        }

        let cam_scale = camera.scale();
        if !cam_scale.is_finite() || cam_scale <= 0.0 {
            return None;
        }

        let right_edge_world = camera.right_edge(vw_px);
        let left_edge_world = right_edge_world - (vw_px / cam_scale);

        let y_center = camera.offset[1];
        let half_h_world = (vh_px / cam_scale) * 0.5;
        let top_edge_world = y_center - half_h_world;
        let bottom_edge_world = y_center + half_h_world;

        let visible_space_right_of_zero_world = right_edge_world.max(0.0);

        let depth_profile_max_width_world = {
            let desired_profile_w_world = cfg.depth_profile_col_width_px.max(0.0) / cam_scale;
            let visible_space_right_of_zero_world = visible_space_right_of_zero_world.max(0.0);

            if desired_profile_w_world > visible_space_right_of_zero_world {
                let pad_world = DEPTH_PROFILE_RIGHT_PAD_PX / cam_scale;
                (visible_space_right_of_zero_world - pad_world).max(0.0)
            } else {
                desired_profile_w_world
            }
        };

        let visible_w_world = vw_px / cam_scale;

        let volume_profile_width_pct = if cfg.volume_profile_width_pct.is_finite() {
            cfg.volume_profile_width_pct.max(0.0)
        } else {
            0.0
        };

        let volume_strip_height_pct = if cfg.volume_strip_height_pct.is_finite() {
            cfg.volume_strip_height_pct.max(0.0)
        } else {
            0.0
        };

        Some(Self {
            left_edge_world,
            right_edge_world,
            top_edge_world,
            bottom_edge_world,
            depth_profile_max_width_world,
            volume_profile_max_width_world: (visible_w_world * volume_profile_width_pct).max(0.0),
            volume_strip_height_world: ((vh_px * volume_strip_height_pct) / cam_scale).max(0.0),
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ViewInputs {
    pub aggr_time: u64,
    pub latest_time_data: u64,
    pub latest_time_render: u64,

    pub base_price: Price,
    pub step: PriceStep,

    pub cell: Cell,
}

#[derive(Debug, Clone, Copy)]
pub struct ViewWindow {
    // Derived time window (padded; used for building buffers/textures safely)
    pub aggr_time: u64,
    pub earliest: u64,
    pub latest_vis: u64,

    // Derived price window
    pub lowest: Price,
    pub highest: Price,
    pub row_h: f32,

    // Camera scale (world->px)
    pub cam_scale: f32,
    pub column_width_world: f32,

    // Overlays
    pub volume_profile_max_width: f32,
    pub depth_profile_max_width: f32,
    pub volume_area_max_height: f32,
    pub volume_area_bottom_y: f32,

    // World x bounds
    pub left_edge_world: f32,

    // Y downsampling
    pub steps_per_y_bin: i64,
    pub y_bin_h_world: f32,
}

fn steps_from(price: Price, origin: Price, step: PriceStep) -> i64 {
    price
        .saturating_sub(origin)
        .units
        .div_euclid(step.units.max(1))
}

impl ViewWindow {
    pub fn compute(
        cfg: ViewConfig,
        camera: &Camera,
        viewport_px: iced::Size,
        input: ViewInputs,
    ) -> Option<Self> {
        if input.aggr_time == 0 || input.latest_time_data == 0 {
            return None;
        }

        let cam_scale = camera.scale();

        let overlay = OverlayGeometry::compute(camera, viewport_px, cfg.overlay_geometry_config())?;

        // world x-range visible (plus margins)
        let x_max = overlay.right_edge_world;
        let x_min = overlay.left_edge_world;

        let col_w_world = input.cell.width_world();
        if !(col_w_world > 0.0 && col_w_world.is_finite()) {
            return None;
        }

        // Strict buckets (what is actually visible)
        let bucket_min_strict = (x_min / col_w_world).floor() as i64;
        let bucket_max_strict = (x_max / col_w_world).ceil() as i64;

        // Padded buckets (used for building content without edge artifacts)
        let bucket_min = bucket_min_strict.saturating_sub(2);
        let bucket_max = bucket_max_strict.saturating_add(2);

        // world y-range visible
        let y_min = overlay.top_edge_world;
        let y_max = overlay.bottom_edge_world;

        // time range derived from buckets
        let latest_time_for_view: u64 = input.latest_time_render.max(input.latest_time_data);

        let clamp_bucket_time = |bucket: i64| -> u64 {
            if bucket >= 0 {
                latest_time_for_view
            } else {
                latest_time_for_view
                    .saturating_sub(bucket.unsigned_abs().saturating_mul(input.aggr_time))
            }
        };

        let earliest = clamp_bucket_time(bucket_min);
        let latest_vis = clamp_bucket_time(bucket_max);

        if earliest >= latest_vis {
            return None;
        }

        let row_h = input.cell.height_world();
        if !(row_h > 0.0 && row_h.is_finite()) {
            return None;
        }

        let min_steps = (-(y_max) / row_h).floor() as i64;
        let max_steps = (-(y_min) / row_h).ceil() as i64;

        let lowest = input.base_price.checked_add_steps(min_steps, input.step)?;
        let highest = input.base_price.checked_add_steps(max_steps, input.step)?;

        // y-downsampling
        let px_per_step = row_h * cam_scale;
        let mut steps_per_y_bin: i64 = 1;
        if px_per_step.is_finite() && px_per_step > 0.0 {
            steps_per_y_bin = (MIN_ROW_PX / px_per_step).ceil() as i64;
            steps_per_y_bin = steps_per_y_bin.clamp(1, cfg.max_steps_per_y_bin.max(1));
        }
        let y_bin_h_world = row_h * steps_per_y_bin as f32;

        Some(ViewWindow {
            aggr_time: input.aggr_time,
            earliest,
            latest_vis,
            lowest,
            highest,
            row_h,
            cam_scale,
            column_width_world: col_w_world,
            volume_profile_max_width: overlay.volume_profile_max_width_world,
            depth_profile_max_width: overlay.depth_profile_max_width_world,
            volume_area_max_height: overlay.volume_strip_height_world,
            volume_area_bottom_y: overlay.bottom_edge_world,
            left_edge_world: overlay.left_edge_world,
            steps_per_y_bin,
            y_bin_h_world,
        })
    }

    /// Texture-aligned mapping: price -> y-bin in the same relative frame used by heatmap texture.
    pub fn y_bin_for_price_texture_aligned(
        &self,
        price: Price,
        base_price: Price,
        step: PriceStep,
        y_anchor: Option<Price>,
    ) -> i64 {
        let anchor = y_anchor.unwrap_or(base_price);
        let steps_per = self.steps_per_y_bin.max(1);
        let bin = |p: Price| steps_from(p, anchor, step).div_euclid(steps_per);

        bin(price).saturating_sub(bin(base_price))
    }

    /// Shader-consistent y-center for a y-bin (center of the bin).
    pub fn y_center_for_bin(
        &self,
        y_bin: i64,
        base_price: Price,
        step: PriceStep,
        y_anchor: Option<Price>,
    ) -> f32 {
        let steps_per = self.steps_per_y_bin.max(1);
        let phase = y_anchor.map_or(0, |anchor| {
            steps_from(base_price, anchor, step).rem_euclid(steps_per)
        });
        let phase_bins = phase as f32 / steps_per as f32;

        -((y_bin as f32 + 0.5 - phase_bins) * self.y_bin_h_world)
    }

    /// Texture-aligned convenience: price -> y-center in world coordinates.
    pub fn y_center_for_price_texture_aligned(
        &self,
        price: Price,
        base_price: Price,
        step: PriceStep,
        y_anchor: Option<Price>,
    ) -> f32 {
        let yb = self.y_bin_for_price_texture_aligned(price, base_price, step, y_anchor);
        self.y_center_for_bin(yb, base_price, step, y_anchor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NormKey {
    start_bucket: i64,
    end_bucket_excl: i64,
    y0_bin: i64,
    y1_bin: i64,
    order_filter_bits: u32,
}

/// Fixed-size log histogram that estimates a quantile of order sizes.
/// Each doubling of size has 16 bins, so the estimate is within about 4.4 percent.
struct QuantileSketch {
    bins: [u32; SKETCH_BINS],
    count: u64,
    max: f64,
}

impl QuantileSketch {
    fn new() -> Self {
        Self {
            bins: [0; SKETCH_BINS],
            count: 0,
            max: 0.0,
        }
    }

    /// Adds one size. Non-finite and zero or negative sizes are ignored.
    fn insert(&mut self, qty: f64) {
        if !qty.is_finite() || qty <= 0.0 {
            return;
        }

        let index =
            (qty.log2() * SKETCH_BINS_PER_DOUBLING).floor() as i64 + (SKETCH_BINS as i64 / 2);
        let index = index.clamp(0, SKETCH_BINS as i64 - 1) as usize;

        self.bins[index] = self.bins[index].saturating_add(1);
        self.count += 1;
        self.max = self.max.max(qty);
    }

    /// Returns the upper edge of the bin that holds rank ceil(q * n).
    /// The result is never more than the largest size seen. None when empty.
    fn quantile(&self, q: f64) -> Option<f64> {
        if self.count == 0 {
            return None;
        }

        let rank = ((q.clamp(0.0, 1.0) * self.count as f64).ceil() as u64).clamp(1, self.count);

        let mut seen = 0u64;
        for (index, bin) in self.bins.iter().enumerate() {
            seen += u64::from(*bin);
            if seen >= rank {
                let exponent =
                    (index as f64 + 1.0 - (SKETCH_BINS / 2) as f64) / SKETCH_BINS_PER_DOUBLING;
                return Some(exponent.exp2().min(self.max));
            }
        }

        Some(self.max)
    }
}

#[derive(Debug)]
/// Cache for depth normalization denom (colour scale) to avoid per-frame scans.
pub struct DepthNormCache {
    key: Option<NormKey>,
    value: f32,
    target: Option<f32>,
    generation: u64,
    last_recompute: Option<Instant>,
    last_step: Option<Instant>,
}

impl DepthNormCache {
    pub fn new() -> Self {
        Self {
            key: None,
            value: 1.0,
            target: None,
            generation: 0,
            last_recompute: None,
            last_step: None,
        }
    }

    fn make_key(
        &self,
        w: &ViewWindow,
        latest_incl: u64,
        step: PriceStep,
        order_size_filter: f32,
    ) -> NormKey {
        let aggr = w.aggr_time.max(1);
        let start_bucket = (w.earliest / aggr) as i64;
        let end_bucket_excl = latest_incl.div_ceil(aggr) as i64;

        let step_units = step.units.max(1);
        let y_div = w.steps_per_y_bin.max(1);

        let mut y0_bin = (w.lowest.units / step_units).div_euclid(y_div);
        let mut y1_bin = (w.highest.units / step_units).div_euclid(y_div);
        if y0_bin > y1_bin {
            std::mem::swap(&mut y0_bin, &mut y1_bin);
        }

        NormKey {
            start_bucket,
            end_bucket_excl,
            y0_bin,
            y1_bin,
            order_filter_bits: order_size_filter.max(0.0).to_bits(),
        }
    }

    pub fn compute_throttled(
        &mut self,
        hist: &HistoricalDepth,
        w: &ViewWindow,
        latest_incl: u64,
        step: PriceStep,
        market_type: &MarketKind,
        order_size_filter: f32,
        data_gen: u64,
        now: Instant,
        is_interacting: bool,
    ) -> f32 {
        let key = self.make_key(w, latest_incl, step, order_size_filter);
        let key_changed = self.key != Some(key);

        let throttle_ms = if is_interacting {
            NORM_RECOMPUTE_THROTTLE_MS
        } else {
            w.aggr_time.max(1)
        };

        let dt_ms = self
            .last_recompute
            .map(|last| now.saturating_duration_since(last).as_millis() as u64)
            .unwrap_or(u64::MAX);

        if key_changed || dt_ms >= throttle_ms {
            self.last_recompute = Some(now);
            self.compute_with_key(
                hist,
                w,
                latest_incl,
                key,
                market_type,
                order_size_filter,
                data_gen,
            );
        }

        // Settle every call, so the scale keeps moving even without a rescan.
        self.settle(now);
        self.value.max(1e-6)
    }

    /// Moves the value toward the target. The first target is taken directly.
    fn settle(&mut self, now: Instant) {
        let Some(target) = self.target else {
            return;
        };

        let Some(last) = self.last_step.replace(now) else {
            self.value = target;
            return;
        };

        let dt_ms = now.saturating_duration_since(last).as_secs_f64() * 1000.0;
        let alpha = 1.0 - (-dt_ms / SCALE_EMA_MS).exp();
        let value = f64::from(self.value);
        let next = value + alpha * (f64::from(target) - value);
        self.value = next as f32;

        // Snap to the target when it is close enough.
        if (self.value - target).abs() <= target.abs() * 0.001 {
            self.value = target;
        }
    }

    fn compute_with_key(
        &mut self,
        hist: &HistoricalDepth,
        w: &ViewWindow,
        latest_incl: u64,
        key: NormKey,
        market_type: &MarketKind,
        order_size_filter: f32,
        data_gen: u64,
    ) {
        if self.key == Some(key) && self.generation == data_gen {
            return;
        }

        let mut sketch = QuantileSketch::new();
        hist.for_each_qty_in_range(
            UnixMs::new(w.earliest),
            UnixMs::new(latest_incl),
            w.highest,
            w.lowest,
            *market_type,
            order_size_filter,
            |qty| {
                // Zero is not counted. Its scale value would be the fallback 1.0.
                if qty > Qty::ZERO {
                    sketch.insert(qty.to_scale_or_one());
                }
            },
        );

        // With no visible order, the previous target is kept.
        if let Some(target) = sketch.quantile(SCALE_QUANTILE) {
            let target = target as f32;
            if target.is_finite() && target > 0.0 {
                self.target = Some(target);
            }
        }

        self.key = Some(key);
        self.generation = data_gen;
    }
}

/// Round a millisecond timestamp down to the start of its aggregation bucket
pub fn round_time_to_bucket(t_ms: u64, aggr_time: u64) -> u64 {
    let aggr_time = aggr_time.max(1);
    (t_ms / aggr_time) * aggr_time
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widget::chart::heatmap::scene::depth_grid::GridRing;
    use data::chart::Basis;
    use exchange::Timeframe;
    use exchange::depth::Depth;
    use exchange::unit::MinQtySize;
    use std::time::Duration;

    fn window(steps_per_y_bin: i64) -> ViewWindow {
        ViewWindow {
            aggr_time: 100,
            earliest: 0,
            latest_vis: 0,
            lowest: Price::from_units(0),
            highest: Price::from_units(0),
            row_h: 1.0,
            cam_scale: 1.0,
            column_width_world: 1.0,
            volume_profile_max_width: 0.0,
            depth_profile_max_width: 0.0,
            volume_area_max_height: 0.0,
            volume_area_bottom_y: 0.0,
            left_edge_world: 0.0,
            steps_per_y_bin,
            y_bin_h_world: steps_per_y_bin as f32,
        }
    }

    /// Every price must be drawn inside the row of the bin that holds it.
    #[test]
    fn prices_land_in_their_own_row_on_both_sides_of_the_anchor() {
        let step = PriceStep { units: 10 };
        let price = |steps: i64| Price::from_units(1_000_000 + steps * step.units);
        for steps_per in [1, 2, 4, 7] {
            let w = window(steps_per);
            for base in -9..=9 {
                let grid = GridRing::with_y_layout(steps_per, price(0));
                let start = grid.heatmap_y_start_bin(price(base), step) as i64;
                let phase = grid.heatmap_y_phase(price(base), step);
                for p in -40..=40 {
                    let bin = w.y_bin_for_price_texture_aligned(
                        price(p),
                        price(base),
                        step,
                        Some(price(0)),
                    );
                    // Same arithmetic as the shader and the tooltip.
                    let shader_bin = (p - base + phase).div_euclid(steps_per);
                    assert_eq!(bin, shader_bin, "n={steps_per} base={base} p={p}");
                    // The texture row depends on the price alone.
                    let half = i64::from(grid.tex_h()) / 2;
                    assert_eq!(shader_bin - start, half + p.div_euclid(steps_per));

                    let center = -w.y_center_for_bin(bin, price(base), step, Some(price(0)));
                    let price_y = (p - base) as f32 + 0.5;
                    assert!((price_y - center).abs() < steps_per as f32 / 2.0);
                }
            }
        }
    }

    const SCALE_LATEST: u64 = 120_000;

    /// One bid level per size, all in one snapshot at 60 s.
    fn scale_hist(qtys: &[f64]) -> HistoricalDepth {
        let mut hist = HistoricalDepth::new(
            MinQtySize::new(0),
            PriceStep { units: 1 },
            Basis::Time(Timeframe::M1),
        );
        let mut depth = Depth::default();
        for (i, qty) in qtys.iter().enumerate() {
            depth.bids.insert(
                Price::from_units(1_000_000 + i as i64 * 10),
                Qty::from_f64(*qty),
            );
        }
        hist.insert_latest_depth(&depth, UnixMs::new(60_000));
        hist
    }

    fn scale_window() -> ViewWindow {
        let mut w = window(1);
        w.earliest = 0;
        w.lowest = Price::from_units(0);
        w.highest = Price::from_units(10_000_000_000);
        w
    }

    fn scale_value(
        cache: &mut DepthNormCache,
        hist: &HistoricalDepth,
        w: &ViewWindow,
        data_gen: u64,
        now: Instant,
        order_size_filter: f32,
    ) -> f32 {
        cache.compute_throttled(
            hist,
            w,
            SCALE_LATEST,
            PriceStep { units: 1 },
            &MarketKind::Spot,
            order_size_filter,
            data_gen,
            now,
            false,
        )
    }

    fn close(a: f32, b: f32, rel: f32) -> bool {
        (a - b).abs() <= b.abs() * rel
    }

    #[test]
    fn one_huge_order_does_not_set_the_scale() {
        let mut qtys = vec![10.0; 200];
        qtys.push(1000.0);
        let hist = scale_hist(&qtys);
        let mut cache = DepthNormCache::new();
        let v = scale_value(&mut cache, &hist, &scale_window(), 0, Instant::now(), 0.0);
        assert!(close(v, 10.0, 0.05), "scale was {v}");
    }

    #[test]
    fn scale_is_the_97th_percentile_of_sizes() {
        let qtys: Vec<f64> = (1..=100).map(f64::from).collect();
        let hist = scale_hist(&qtys);
        let mut cache = DepthNormCache::new();
        let v = scale_value(&mut cache, &hist, &scale_window(), 0, Instant::now(), 0.0);
        assert!(close(v, 97.0, 0.05), "scale was {v}");
    }

    #[test]
    fn fewer_than_twenty_sizes_use_the_largest() {
        let qtys: Vec<f64> = (1..=19).map(f64::from).collect();
        let hist = scale_hist(&qtys);
        let mut cache = DepthNormCache::new();
        let v = scale_value(&mut cache, &hist, &scale_window(), 0, Instant::now(), 0.0);
        assert!((v - 19.0).abs() < 1e-4, "scale was {v}");
    }

    #[test]
    fn empty_view_keeps_the_previous_value() {
        let hist = scale_hist(&[10.0; 5]);
        let mut cache = DepthNormCache::new();
        let now = Instant::now();
        let w = scale_window();
        assert_eq!(
            scale_value(&mut cache, &scale_hist(&[]), &w, 0, now, 0.0),
            1.0
        );

        let later = now + Duration::from_millis(200);
        assert!(close(
            scale_value(&mut cache, &hist, &w, 1, later, 0.0),
            10.0,
            1e-4
        ));

        let mut empty_view = scale_window();
        empty_view.highest = Price::from_units(1);
        let v = scale_value(
            &mut cache,
            &hist,
            &empty_view,
            2,
            later + Duration::from_millis(200),
            0.0,
        );
        assert!(close(v, 10.0, 1e-4), "scale was {v}");
    }

    #[test]
    fn a_target_jump_settles_with_the_time_constant() {
        let mut cache = DepthNormCache::new();
        let t0 = Instant::now();
        let w = scale_window();
        let v0 = scale_value(&mut cache, &scale_hist(&[10.0]), &w, 0, t0, 0.0);
        assert!((v0 - 10.0).abs() < 1e-4);

        let t1 = t0 + Duration::from_millis(100);
        let v1 = scale_value(&mut cache, &scale_hist(&[100.0]), &w, 1, t1, 0.0);
        let expected = 10.0 + (1.0 - (-0.1f64).exp()) * 90.0;
        assert!((f64::from(v1) - expected).abs() < 0.01, "scale was {v1}");
    }

    #[test]
    fn cached_key_call_still_settles() {
        let mut cache = DepthNormCache::new();
        let t0 = Instant::now();
        let w = scale_window();
        let hist = scale_hist(&[10.0]);
        scale_value(&mut cache, &hist, &w, 0, t0, 0.0);
        cache.target = Some(100.0);

        let v = scale_value(
            &mut cache,
            &hist,
            &w,
            0,
            t0 + Duration::from_millis(100),
            0.0,
        );
        let expected = 10.0 + (1.0 - (-0.1f64).exp()) * 90.0;
        assert!((f64::from(v) - expected).abs() < 0.01, "scale was {v}");
    }

    #[test]
    fn same_instant_twice_changes_nothing() {
        let mut cache = DepthNormCache::new();
        let t0 = Instant::now();
        let w = scale_window();
        let hist = scale_hist(&[10.0]);
        let first = scale_value(&mut cache, &hist, &w, 0, t0, 0.0);
        cache.target = Some(100.0);
        let second = scale_value(&mut cache, &hist, &w, 0, t0, 0.0);
        assert_eq!(first, second);
    }

    #[test]
    fn size_filter_excludes_small_orders() {
        let mut qtys = vec![1.0; 50];
        qtys.push(10.0);
        let hist = scale_hist(&qtys);
        let w = scale_window();

        let mut unfiltered = DepthNormCache::new();
        let v = scale_value(&mut unfiltered, &hist, &w, 0, Instant::now(), 0.0);
        assert!(v < 1.1, "unfiltered scale was {v}");

        let mut filtered = DepthNormCache::new();
        let v = scale_value(&mut filtered, &hist, &w, 0, Instant::now(), 5.0);
        assert!(close(v, 10.0, 1e-4), "filtered scale was {v}");
    }
}
