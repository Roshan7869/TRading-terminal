use super::{DEFAULT_HORIZONTAL_OFFSET_UNITS, DEFAULT_HORIZONTAL_SPACING_PX};

// Layout constants mirrored from the widget footprint renderer
// (`src/widget/chart/kline/footprint.rs`); the renderer gate itself stays
// single-sourced there and is selected in `painting::plot`. The widget
// footprint module is private to its subtree, so the pane layer mirrors
// these values for fit sizing only.
const FOOTPRINT_MIN_COLUMN_WIDTH_PX: f32 = 24.0;
const FOOTPRINT_CELL_INSET_PX: f32 = 2.0;
const FOOTPRINT_TEXT_HORIZONTAL_INSET_PX: f32 = 2.0;
const FOOTPRINT_TEXT_MIN_SIZE_PX: f32 = 5.0;
const FOOTPRINT_TEXT_MAX_SIZE_PX: f32 = 11.0;
const FOOTPRINT_TEXT_MIN_WIDTH_CHARS: usize = 4;
/// LEGEND_CHAR_WIDTH / LEGEND_TEXT_SIZE in the widget chart module.
const FOOTPRINT_CHAR_WIDTH_RATIO: f32 = 0.64;
use data::chart::kline::viewport::{MAX_HORIZONTAL_SPACING_PX, PrimaryViewportState, YUnitRange};
use data::chart::kline::{
    HorizontalWorld,
    composition::{ChartComposition, PanelId, PanelScaleMode},
};

/// Empty columns kept right of the newest bar when a footprint fit is applied.
const FOOTPRINT_OFFSET_UNITS: f32 = 1.0;

/// Available chart width (plot + drawing sidebar) below which the drawing
/// sidebar auto-collapses so the chart stays readable at laptop widths
/// (e.g. 1366x768) instead of pushing the footprint gate out of reach.
pub(super) const LAPTOP_COMPACT_AVAILABLE_WIDTH_PX: f32 = 900.0;

/// Per-side allowance for the imbalance marker lanes reserved by
/// `FootprintColumnLayout` (marker up to 3px + gap up to 1.5px per side).
const FOOTPRINT_MARKER_ALLOWANCE_PER_SIDE_PX: f32 = 4.5;
/// The candle beside the rows and its gap.
const FOOTPRINT_CANDLE_ALLOWANCE_PX: f32 = 12.0;
/// Rows are joined until they are this tall, whatever the chart's own row.
const FOOTPRINT_ROW_READABLE_PX: f32 = 14.0;

/// Measured inputs for a footprint fit. `plot_height_px` is the measured
/// primary plot height, `visible_range_ticks` is the visible price range
/// expressed in chart ticks, and `row_height_px` is the measured
/// pixels-per-tick row height derived from those two (`plot_height_px /
/// visible_range_ticks`, 0 when either is unmeasured). `tick_size` is the
/// price step the visible range was measured in; `max_label_chars` is the
/// widest formatted footprint label.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct FootprintFitInputs {
    pub(super) plot_width_px: f32,
    pub(super) plot_height_px: f32,
    pub(super) row_height_px: f32,
    pub(super) tick_size: f64,
    pub(super) visible_range_ticks: f32,
    pub(super) max_label_chars: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum FootprintFitOutcome {
    Footprint { spacing_px: f32 },
    ClusterOverview { required_spacing_px: f32 },
}

/// Trader-visible state derived from the last fit and the live spacing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum FootprintStatus {
    CandleOnly,
    Footprint,
    ClusterOverview { required_spacing_px: f32 },
}

impl FootprintStatus {
    pub(super) fn label(self) -> String {
        match self {
            Self::CandleOnly => "Candle only".to_string(),
            Self::Footprint => "Footprint".to_string(),
            Self::ClusterOverview {
                required_spacing_px,
            } => {
                format!("Cluster overview — pane too narrow (needs {required_spacing_px:.0}px/bar)")
            }
        }
    }
}

/// Compute the spacing that lets qualifying footprint rows clear the
/// renderer's gate (`FOOTPRINT_MIN_COLUMN_WIDTH_PX`, unchanged) and fit
/// their labels. The gate is a floor, never lowered: the spacing is the
/// maximum of the gate and the width the measured labels need at the
/// text size the measured row height allows. When even two columns of
/// that width cannot fit the pane, report the cluster-overview state
/// instead of pretending the footprint is readable.
pub(super) fn compute_footprint_fit(inputs: &FootprintFitInputs) -> FootprintFitOutcome {
    // The row height must come from measurement (plot height over the
    // visible price range, supplied as `row_height_px`); it is never
    // derived from the pane width. Without a measured row height the
    // text falls back to the minimum size below.
    let has_measured_geometry = inputs.tick_size.is_finite()
        && inputs.tick_size > 0.0
        && inputs.visible_range_ticks.is_finite()
        && inputs.visible_range_ticks >= 0.0
        && inputs.plot_height_px.is_finite()
        && inputs.plot_height_px >= 0.0;
    let row_height_px = if has_measured_geometry
        && inputs.row_height_px.is_finite()
        && inputs.row_height_px > 0.0
    {
        inputs.row_height_px.max(FOOTPRINT_ROW_READABLE_PX)
    } else {
        0.0
    };
    let text_size_px = if row_height_px > 0.0 {
        (row_height_px - 1.0)
            .floor()
            .clamp(FOOTPRINT_TEXT_MIN_SIZE_PX, FOOTPRINT_TEXT_MAX_SIZE_PX)
    } else {
        FOOTPRINT_TEXT_MIN_SIZE_PX
    };
    let chars = inputs.max_label_chars.max(FOOTPRINT_TEXT_MIN_WIDTH_CHARS) as f32;
    let required_cluster_px = FOOTPRINT_TEXT_HORIZONTAL_INSET_PX * 2.0
        + chars * FOOTPRINT_CHAR_WIDTH_RATIO * text_size_px;
    let required_spacing_px = (2.0 * required_cluster_px
        + 2.0 * FOOTPRINT_MARKER_ALLOWANCE_PER_SIDE_PX
        + FOOTPRINT_CANDLE_ALLOWANCE_PX
        + FOOTPRINT_CELL_INSET_PX * 2.0)
        .clamp(FOOTPRINT_MIN_COLUMN_WIDTH_PX, MAX_HORIZONTAL_SPACING_PX);

    let can_fit =
        inputs.plot_width_px.is_finite() && inputs.plot_width_px >= required_spacing_px * 2.0;
    if can_fit {
        FootprintFitOutcome::Footprint {
            spacing_px: required_spacing_px,
        }
    } else {
        FootprintFitOutcome::ClusterOverview {
            required_spacing_px,
        }
    }
}

/// Whether the (toggleable) drawing sidebar should auto-collapse for the
/// effective available width. Based on plot + sidebar width so collapsing
/// does not oscillate as the plot re-measures.
pub(super) fn drawing_sidebar_collapsed(
    plot_width_px: f32,
    sidebar_width_px: f32,
    sidebar_visible: bool,
) -> bool {
    sidebar_visible
        && plot_width_px.is_finite()
        && plot_width_px > 0.0
        && plot_width_px + sidebar_width_px.max(0.0) < LAPTOP_COMPACT_AVAILABLE_WIDTH_PX
}

pub(super) struct ViewportState {
    pub(super) horizontal_world: HorizontalWorld,
    pub(super) primary: PrimaryViewportState,
    pub(super) primary_scale_inverted: bool,
    pub(super) indicator_y_ranges: PanelViewportStore,
    pub(super) plot_width: Option<f32>,
    pub(super) plot_height: Option<f32>,
    manual_horizontal: bool,
    initial_fit_pending: bool,
}

impl ViewportState {
    pub(super) fn set_panel_range(
        &mut self,
        composition: &ChartComposition,
        panel_id: PanelId,
        range: YUnitRange,
    ) -> bool {
        if !allows_panel_range(composition, panel_id) {
            return false;
        }
        if composition.primary_panel_id() == Some(panel_id) {
            self.primary.set_range(range)
        } else {
            self.indicator_y_ranges.set(panel_id, range)
        }
    }

    pub(super) fn reset_panel_range(
        &mut self,
        composition: &ChartComposition,
        panel_id: PanelId,
    ) -> bool {
        if !allows_panel_range(composition, panel_id) {
            return false;
        }
        if composition.primary_panel_id() == Some(panel_id) {
            self.primary.reset()
        } else {
            self.indicator_y_ranges.reset(panel_id)
        }
    }

    pub(super) fn toggle_primary_autoscale(&mut self, composition: &ChartComposition) -> bool {
        composition.primary_panel_id().is_some_and(|panel_id| {
            allows_panel_range(composition, panel_id) && self.primary.toggle()
        })
    }

    pub(super) fn reset_autoscale(&mut self) {
        self.primary.reset();
        self.indicator_y_ranges = PanelViewportStore::default();
    }

    /// Record a user zoom/pan: afterwards automatic fits never override it.
    pub(super) fn mark_manual_horizontal(&mut self, world: HorizontalWorld) {
        self.horizontal_world = world;
        self.manual_horizontal = true;
        self.initial_fit_pending = false;
    }

    pub(super) fn mark_manual_offset(&mut self, offset: f32) {
        self.horizontal_world = self.horizontal_world.with_offset(offset);
        self.manual_horizontal = true;
        self.initial_fit_pending = false;
    }

    /// Re-arm the one-time initial fit (fresh chart/data) unless the user
    /// has already taken manual control of the horizontal viewport.
    pub(super) fn arm_initial_fit_if_not_manual(&mut self) {
        if !self.manual_horizontal {
            self.initial_fit_pending = true;
        }
    }

    pub(super) fn reset_for_new_data(&mut self) {
        self.arm_initial_fit_if_not_manual();
    }

    fn apply_footprint_fit(&mut self, inputs: &FootprintFitInputs) -> FootprintFitOutcome {
        let outcome = compute_footprint_fit(inputs);
        self.horizontal_world = match outcome {
            FootprintFitOutcome::Footprint { spacing_px } => {
                // The default margin is counted in candle-wide columns; at
                // footprint width it would push the newest bars off screen.
                let offset = self.horizontal_world.offset();
                let offset = if offset == DEFAULT_HORIZONTAL_OFFSET_UNITS {
                    FOOTPRINT_OFFSET_UNITS
                } else {
                    offset
                };
                HorizontalWorld::new(spacing_px, offset)
            }
            FootprintFitOutcome::ClusterOverview { .. } => HorizontalWorld::new(
                DEFAULT_HORIZONTAL_SPACING_PX,
                self.horizontal_world.offset(),
            ),
        };
        outcome
    }

    /// First-open fit only: runs at most once, only when footprint mode is
    /// wanted, the pane size and row height are measured, trade-derived
    /// label widths exist, and the user has not zoomed or panned. Until
    /// those measured inputs are available the fit stays pending (a live
    /// chart can receive klines before its first trades). Returns whether
    /// the fit was applied.
    pub(super) fn maybe_apply_initial_footprint_fit(
        &mut self,
        inputs: &FootprintFitInputs,
        footprint_wanted: bool,
    ) -> bool {
        if !footprint_wanted
            || !self.initial_fit_pending
            || self.manual_horizontal
            || !inputs.plot_width_px.is_finite()
            || inputs.plot_width_px <= 0.0
            || !inputs.row_height_px.is_finite()
            || inputs.row_height_px <= 0.0
            || inputs.max_label_chars == 0
        {
            return false;
        }
        self.initial_fit_pending = false;
        self.apply_footprint_fit(inputs);
        true
    }

    /// Explicit Fit action: recomputes from the same measured inputs and
    /// is treated as manual control afterwards (no automatic re-fit).
    pub(super) fn apply_explicit_footprint_fit(
        &mut self,
        inputs: &FootprintFitInputs,
    ) -> FootprintFitOutcome {
        self.initial_fit_pending = false;
        self.manual_horizontal = true;
        self.apply_footprint_fit(inputs)
    }

    /// Status from the current geometry, recomputed from the measured
    /// inputs on every call: the footprint fits when at least two columns
    /// of the required width fit the current pane width. This reflects a
    /// manual zoom in a wide pane as "fits" and a shrunk pane as "too
    /// narrow" immediately, without waiting for another Fit.
    pub(super) fn footprint_status(
        &self,
        footprint_wanted: bool,
        inputs: &FootprintFitInputs,
    ) -> FootprintStatus {
        if !footprint_wanted {
            return FootprintStatus::CandleOnly;
        }
        match compute_footprint_fit(inputs) {
            FootprintFitOutcome::Footprint { .. } => FootprintStatus::Footprint,
            FootprintFitOutcome::ClusterOverview {
                required_spacing_px,
            } => FootprintStatus::ClusterOverview {
                required_spacing_px,
            },
        }
    }
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            horizontal_world: HorizontalWorld::new(
                DEFAULT_HORIZONTAL_SPACING_PX,
                DEFAULT_HORIZONTAL_OFFSET_UNITS,
            ),
            primary: PrimaryViewportState::Auto,
            primary_scale_inverted: false,
            indicator_y_ranges: PanelViewportStore::default(),
            plot_width: None,
            plot_height: None,
            manual_horizontal: false,
            initial_fit_pending: true,
        }
    }
}

#[derive(Default)]
pub(super) struct PanelViewportStore {
    values: Vec<(PanelId, YUnitRange)>,
}

impl PanelViewportStore {
    pub(super) fn as_slice(&self) -> &[(PanelId, YUnitRange)] {
        &self.values
    }

    pub(super) fn set(&mut self, panel_id: PanelId, range: YUnitRange) -> bool {
        if let Some((_, current)) = self
            .values
            .iter_mut()
            .find(|(current_id, _)| *current_id == panel_id)
        {
            if *current == range {
                return false;
            }

            *current = range;
            return true;
        }

        self.values.push((panel_id, range));
        true
    }

    pub(super) fn reset(&mut self, panel_id: PanelId) -> bool {
        let Some(index) = self
            .values
            .iter()
            .position(|(current_id, _)| *current_id == panel_id)
        else {
            return false;
        };

        self.values.remove(index);
        true
    }

    pub(super) fn retain(&mut self, mut should_retain: impl FnMut(PanelId) -> bool) {
        self.values.retain(|(panel_id, _)| should_retain(*panel_id));
    }
}

pub(super) fn allows_panel_range(composition: &ChartComposition, panel_id: PanelId) -> bool {
    composition.primary_panel_id() != Some(panel_id)
        || composition.panel_effective_scale_mode(panel_id) != Some(PanelScaleMode::PercentFromBase)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> FootprintFitInputs {
        FootprintFitInputs {
            plot_width_px: 900.0,
            plot_height_px: 400.0,
            row_height_px: 16.0,
            tick_size: 0.1,
            visible_range_ticks: 20.0,
            max_label_chars: 6,
        }
    }

    #[test]
    fn footprint_fit_keeps_the_newest_bars_on_screen() {
        let mut viewport = ViewportState::default();
        assert!(viewport.maybe_apply_initial_footprint_fit(&inputs(), true));
        let world = viewport.horizontal_world;
        assert!(world.spacing() > DEFAULT_HORIZONTAL_SPACING_PX);
        assert!(world.offset() * world.spacing() < inputs().plot_width_px / 2.0);
    }

    #[test]
    fn footprint_fit_keeps_a_panned_offset() {
        let mut viewport = ViewportState::default();
        viewport.mark_manual_offset(-12.0);
        viewport.apply_explicit_footprint_fit(&inputs());
        assert_eq!(viewport.horizontal_world.offset(), -12.0);
    }
}
