use super::YUnit;
use super::composition::PanelId;
use super::studies::analysis::{AnalysisCache, NodeSettings};
use crate::config::theme::{ThemeAccent, ThemeColorShade};
use exchange::UnixMs;
use serde::{Deserialize, Serialize};

pub const MIN_DRAWING_STROKE_WIDTH: f32 = 0.5;
pub const MAX_DRAWING_STROKE_WIDTH: f32 = 4.0;

/// Reward distance, as a multiple of the risk, given to a newly placed position.
pub const DEFAULT_POSITION_REWARD_RATIO: i64 = 2;

pub const MAX_NOTE_CHARS: usize = 200;
pub const NOTE_WRAP_COLUMNS: usize = 32;
/// Shown in place of a note that has no text yet, so it stays selectable.
pub const EMPTY_NOTE_PLACEHOLDER: &str = "Note";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoteSize {
    Small,
    #[default]
    Medium,
    Large,
}

impl NoteSize {
    pub const ALL: [Self; 3] = [Self::Small, Self::Medium, Self::Large];

    pub const fn points(self) -> f32 {
        match self {
            Self::Small => 11.0,
            Self::Medium => 14.0,
            Self::Large => 20.0,
        }
    }
}

impl std::fmt::Display for NoteSize {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Small => "Small",
            Self::Medium => "Medium",
            Self::Large => "Large",
        })
    }
}

/// Which of the 1, 2 and 3 standard deviation bands of an anchored VWAP are drawn.
pub type VwapBands = [bool; 3];

/// Limits note text to [`MAX_NOTE_CHARS`], counted in characters.
pub fn clamp_note(text: &str) -> String {
    text.chars().take(MAX_NOTE_CHARS).collect()
}

/// Greedy word wrap of a note. Words longer than a line are split.
pub fn note_lines(text: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut length = 0;
    for word in text.split_whitespace() {
        let mut word_length = word.chars().count();
        if length > 0 && length + 1 + word_length > columns {
            lines.push(std::mem::take(&mut line));
            length = 0;
        }
        if length > 0 {
            line.push(' ');
            length += 1;
        }
        let mut rest = word.chars();
        while length + word_length > columns {
            line.extend(rest.by_ref().take(columns - length));
            word_length -= columns - length;
            lines.push(std::mem::take(&mut line));
            length = 0;
        }
        line.extend(rest);
        length += word_length;
    }
    if length > 0 {
        lines.push(line);
    }
    lines
}

/// Ratios measured back from the end of the move (0) to its start (1).
const FIB_RETRACEMENT_RATIOS: [f64; 7] = [0.0, 0.236, 0.382, 0.5, 0.618, 0.786, 1.0];
/// Ratios past the start of the move.
const FIB_EXTENSION_RATIOS: [f64; 2] = [1.272, 1.618];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DrawingId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DrawingTool {
    #[default]
    Cursor,
    Trendline,
    HorizontalLine,
    VerticalLine,
    Box,
    FibRetracement,
    ParallelChannel,
    LongPosition,
    ShortPosition,
    Measure,
    TextNote,
    RangeProfile,
    AnchoredProfile,
    AnchoredVwap,
}

impl DrawingTool {
    pub fn allows_panning(self) -> bool {
        matches!(self, Self::Cursor)
    }

    pub const fn supports_magnet(self) -> bool {
        !matches!(self, Self::Cursor | Self::Measure)
    }

    pub const fn all() -> &'static [Self] {
        &[
            Self::Cursor,
            Self::Trendline,
            Self::HorizontalLine,
            Self::VerticalLine,
            Self::Box,
            Self::FibRetracement,
            Self::ParallelChannel,
            Self::LongPosition,
            Self::ShortPosition,
            Self::Measure,
            Self::TextNote,
            Self::RangeProfile,
            Self::AnchoredProfile,
            Self::AnchoredVwap,
        ]
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Cursor => "Crosshair",
            Self::Trendline => "Trendline",
            Self::Box => "Box",
            Self::HorizontalLine => "Horizontal line",
            Self::VerticalLine => "Vertical line",
            Self::FibRetracement => "Fibonacci retracement",
            Self::ParallelChannel => "Parallel channel",
            Self::LongPosition => "Long position",
            Self::ShortPosition => "Short position",
            Self::Measure => "Measure",
            Self::TextNote => "Text note",
            Self::RangeProfile => "Fixed range volume profile",
            Self::AnchoredProfile => "Anchored volume profile",
            Self::AnchoredVwap => "Anchored VWAP",
        }
    }

    pub fn default_style(self) -> DrawingStyle {
        let mut style = DrawingStyle::default();

        match self {
            Self::Cursor | Self::Measure => {}
            Self::Trendline => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
                style.stroke_width = 1.2;
            }
            Self::Box => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
                style.stroke_width = 1.2;
                style.fill_color = Some(DrawingColor::accent(ThemeAccent::One, 0.16));
            }
            Self::FibRetracement | Self::ParallelChannel => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
                style.stroke_width = 1.0;
                style.fill_color = Some(DrawingColor::accent(ThemeAccent::One, 0.16));
            }
            Self::TextNote | Self::AnchoredVwap => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
            }
            Self::RangeProfile | Self::AnchoredProfile => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
                style.stroke_width = 1.0;
            }
            Self::HorizontalLine | Self::LongPosition | Self::ShortPosition => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
                style.stroke_width = 1.0;
            }
            Self::VerticalLine => {
                style.stroke_color = DrawingColor::accent(ThemeAccent::One, 1.0);
                style.stroke_width = 1.0;
            }
        }

        style
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DrawingColor {
    pub accent: ThemeAccent,
    #[serde(default)]
    pub shade: ThemeColorShade,
    pub alpha: f32,
}

impl DrawingColor {
    pub const fn accent(accent: ThemeAccent, alpha: f32) -> Self {
        Self::themed(accent, ThemeColorShade::Base, alpha)
    }

    pub const fn themed(accent: ThemeAccent, shade: ThemeColorShade, alpha: f32) -> Self {
        Self {
            accent,
            shade,
            alpha,
        }
    }

    pub fn with_accent(self, accent: ThemeAccent, alpha: f32) -> Self {
        Self {
            accent,
            alpha,
            ..self
        }
    }

    pub fn scale_alpha(self, factor: f32) -> Self {
        Self {
            alpha: self.alpha * factor,
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawingX {
    Time(UnixMs),
    Tick(f64),
}

impl Default for DrawingX {
    fn default() -> Self {
        Self::Time(UnixMs::new(0))
    }
}

impl Serialize for DrawingX {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Time(time) => time.serialize(serializer),
            Self::Tick(_) => Err(serde::ser::Error::custom("tick drawings are session-only")),
        }
    }
}

impl<'de> Deserialize<'de> for DrawingX {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        UnixMs::deserialize(deserializer).map(Self::Time)
    }
}

impl PartialOrd for DrawingX {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (*self, *other) {
            (Self::Time(a), Self::Time(b)) => a.partial_cmp(&b),
            (Self::Tick(a), Self::Tick(b)) if a.is_finite() && b.is_finite() => a.partial_cmp(&b),
            _ => None,
        }
    }
}

impl DrawingX {
    pub fn is_time(self) -> bool {
        matches!(self, Self::Time(_))
    }

    pub fn is_valid(self) -> bool {
        match self {
            Self::Time(_) => true,
            Self::Tick(position) => position.is_finite(),
        }
    }

    /// Position on a continuous axis, comparable only within one [`Self::compatible`] basis.
    fn scalar(self) -> f64 {
        match self {
            Self::Time(time) => time.as_u64() as f64,
            Self::Tick(position) => position,
        }
    }

    pub fn compatible(self, other: Self) -> bool {
        self.partial_cmp(&other).is_some()
    }

    pub fn min(self, other: Self) -> Self {
        if self <= other { self } else { other }
    }

    pub fn max(self, other: Self) -> Self {
        if self >= other { self } else { other }
    }

    pub fn tick_bar_position(self, trades_per_bar: u64) -> Option<f64> {
        match self {
            Self::Tick(position) if position.is_finite() && trades_per_bar > 0 => {
                Some(position / trades_per_bar as f64)
            }
            _ => None,
        }
    }

    fn translated(self, origin: Self, current: Self) -> Option<Self> {
        match (self, origin, current) {
            (Self::Time(time), Self::Time(origin), Self::Time(current)) => {
                Some(Self::Time(if current >= origin {
                    time.saturating_add(current.saturating_diff(origin))
                } else {
                    time.saturating_sub(origin.saturating_diff(current))
                }))
            }
            (Self::Tick(position), Self::Tick(origin), Self::Tick(current))
                if position.is_finite() && origin.is_finite() && current.is_finite() =>
            {
                let translated = position + (current - origin);
                translated.is_finite().then_some(Self::Tick(translated))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DrawingAnchor {
    pub panel_id: PanelId,
    #[serde(rename = "time")]
    pub x: DrawingX,
    pub y_unit: YUnit,
}

#[derive(Debug, Clone, PartialEq)]
pub enum KlineWidgetDrawingEvent {
    MagnetModifierChanged(bool),
    Selected(Option<DrawingId>),
    MarqueeSelected(Vec<DrawingId>),
    AnchorPressed(DrawingAnchor),
    AnchorMoved(DrawingAnchor),
    DragStarted {
        id: DrawingId,
        target: DrawingDragTarget,
        operation: DrawingDragOperation,
        anchor: DrawingAnchor,
    },
    DragMoved {
        id: DrawingId,
        target: DrawingDragTarget,
        anchor: DrawingAnchor,
    },
    DragFinished {
        id: DrawingId,
    },
    MeasureClick(DrawingAnchor),
    MeasureMove(DrawingAnchor),
    MeasureCanceled,
    DraftCanceled,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasureState {
    pub panel_id: PanelId,
    pub start: DrawingAnchor,
    pub end: DrawingAnchor,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DrawingMeasure {
    Pending(MeasureState),
    Committed(MeasureState),
}

impl DrawingMeasure {
    pub fn state(self) -> MeasureState {
        match self {
            Self::Pending(state) | Self::Committed(state) => state,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct DrawingSnapshot<'a> {
    pub active_tool: DrawingTool,
    pub magnet_enabled: bool,
    pub entities: &'a [DrawingEntity],
    pub selected_drawings: &'a [DrawingId],
    pub drawing_draft: Option<&'a DrawingDraft>,
    pub measure: Option<DrawingMeasure>,
    /// Cache for the drawings computed from bars.
    pub analysis: Option<&'a AnalysisCache>,
}

impl<'a> DrawingSnapshot<'a> {
    pub const fn new(
        active_tool: DrawingTool,
        magnet_enabled: bool,
        entities: &'a [DrawingEntity],
        selected_drawings: &'a [DrawingId],
        drawing_draft: Option<&'a DrawingDraft>,
        measure: Option<DrawingMeasure>,
    ) -> Self {
        Self {
            active_tool,
            magnet_enabled,
            entities,
            selected_drawings,
            drawing_draft,
            measure,
            analysis: None,
        }
    }

    pub const fn with_analysis(mut self, analysis: &'a AnalysisCache) -> Self {
        self.analysis = Some(analysis);
        self
    }

    /// Whether a note's text box is showing, so keyboard shortcuts must stay off.
    pub fn is_editing_note(&self) -> bool {
        self.selected_drawings.len() == 1
            && self.selected_visible_drawings().any(|drawing| {
                !drawing.locked && matches!(drawing.object, DrawingObject::Text { .. })
            })
    }

    pub fn allows_panning(&self) -> bool {
        self.active_tool.allows_panning()
    }

    pub fn has_state(&self) -> bool {
        !self.entities.is_empty()
            || !self.selected_drawings.is_empty()
            || self.drawing_draft.is_some()
            || self.measure.is_some()
    }

    pub fn draft_panel_id(&self) -> Option<PanelId> {
        self.drawing_draft.map(DrawingDraft::panel_id)
    }

    pub fn selected_visible_drawings(&self) -> impl Iterator<Item = &'a DrawingEntity> {
        self.entities
            .iter()
            .filter(|drawing| drawing.visible && self.selected_drawings.contains(&drawing.id))
    }

    fn selected_visible_drawing(&self) -> Option<&'a DrawingEntity> {
        if self.selected_drawings.len() == 1 {
            self.selected_visible_drawings().next()
        } else {
            None
        }
    }

    pub fn active_axis_labeled_object(&self) -> Option<DrawingObject> {
        if let Some(draft) = self.drawing_draft {
            return Some(draft.preview_object());
        }

        self.selected_visible_drawing()
            .map(|drawing| drawing.object.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DrawingStyle {
    pub stroke_color: DrawingColor,
    pub stroke_width: f32,
    pub fill_color: Option<DrawingColor>,
}

impl Default for DrawingStyle {
    fn default() -> Self {
        Self {
            stroke_color: DrawingColor::accent(ThemeAccent::One, 1.0),
            stroke_width: 1.2,
            fill_color: None,
        }
    }
}

impl DrawingStyle {
    pub fn normalized_stroke_width(self) -> f32 {
        Self::normalize_stroke_width(self.stroke_width)
    }

    pub fn set_stroke_width(&mut self, width: f32) -> bool {
        let width = Self::normalize_stroke_width(width);

        if self.stroke_width == width {
            return false;
        }

        self.stroke_width = width;
        true
    }

    fn normalize_stroke_width(width: f32) -> f32 {
        if width.is_finite() {
            width.clamp(MIN_DRAWING_STROKE_WIDTH, MAX_DRAWING_STROKE_WIDTH)
        } else {
            Self::default().stroke_width
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DrawingStyleDefaults {
    pub trendline: DrawingStyle,
    pub box_drawing: DrawingStyle,
    pub horizontal_line: DrawingStyle,
    pub vertical_line: DrawingStyle,
    pub fib_retracement: DrawingStyle,
    pub parallel_channel: DrawingStyle,
    pub position: DrawingStyle,
    pub text_note: DrawingStyle,
    pub volume_profile: DrawingStyle,
    pub anchored_vwap: DrawingStyle,
}

impl Default for DrawingStyleDefaults {
    fn default() -> Self {
        Self {
            trendline: DrawingTool::Trendline.default_style(),
            box_drawing: DrawingTool::Box.default_style(),
            horizontal_line: DrawingTool::HorizontalLine.default_style(),
            vertical_line: DrawingTool::VerticalLine.default_style(),
            fib_retracement: DrawingTool::FibRetracement.default_style(),
            parallel_channel: DrawingTool::ParallelChannel.default_style(),
            position: DrawingTool::LongPosition.default_style(),
            text_note: DrawingTool::TextNote.default_style(),
            volume_profile: DrawingTool::RangeProfile.default_style(),
            anchored_vwap: DrawingTool::AnchoredVwap.default_style(),
        }
    }
}

impl DrawingStyleDefaults {
    pub fn style_for(self, tool: DrawingTool) -> DrawingStyle {
        match tool {
            DrawingTool::Trendline => self.trendline,
            DrawingTool::Box => self.box_drawing,
            DrawingTool::HorizontalLine => self.horizontal_line,
            DrawingTool::VerticalLine => self.vertical_line,
            DrawingTool::FibRetracement => self.fib_retracement,
            DrawingTool::ParallelChannel => self.parallel_channel,
            DrawingTool::LongPosition | DrawingTool::ShortPosition => self.position,
            DrawingTool::TextNote => self.text_note,
            DrawingTool::RangeProfile | DrawingTool::AnchoredProfile => self.volume_profile,
            DrawingTool::AnchoredVwap => self.anchored_vwap,
            DrawingTool::Cursor | DrawingTool::Measure => tool.default_style(),
        }
    }

    pub fn set_style(&mut self, tool: DrawingTool, style: DrawingStyle) -> bool {
        let stored_style = match tool {
            DrawingTool::Trendline => &mut self.trendline,
            DrawingTool::Box => &mut self.box_drawing,
            DrawingTool::HorizontalLine => &mut self.horizontal_line,
            DrawingTool::VerticalLine => &mut self.vertical_line,
            DrawingTool::FibRetracement => &mut self.fib_retracement,
            DrawingTool::ParallelChannel => &mut self.parallel_channel,
            DrawingTool::LongPosition | DrawingTool::ShortPosition => &mut self.position,
            DrawingTool::TextNote => &mut self.text_note,
            DrawingTool::RangeProfile | DrawingTool::AnchoredProfile => &mut self.volume_profile,
            DrawingTool::AnchoredVwap => &mut self.anchored_vwap,
            DrawingTool::Cursor | DrawingTool::Measure => return false,
        };

        if *stored_style == style {
            return false;
        }

        *stored_style = style;
        true
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DrawingSettings {
    pub style_defaults: DrawingStyleDefaults,
    pub horizontal_line_ray: bool,
    pub box_extend_right: bool,
    pub trendline_extend: LineExtend,
    pub fib_extend_right: bool,
    pub fib_extensions: bool,
    pub profile_nodes: NodeSettings,
    pub vwap_bands: VwapBands,
    pub note_size: NoteSize,
}

/// How far a trendline is drawn past its two anchors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineExtend {
    #[default]
    Segment,
    /// Past the end anchor only.
    Ray,
    /// Past both anchors.
    Extended,
}

impl LineExtend {
    pub const ALL: [Self; 3] = [Self::Segment, Self::Ray, Self::Extended];
}

impl std::fmt::Display for LineExtend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Segment => "Segment",
            Self::Ray => "Ray",
            Self::Extended => "Extended",
        })
    }
}

/// Price levels of a retracement as `(ratio, level)`, ordered from the end of the move.
pub fn fib_levels(
    start: YUnit,
    end: YUnit,
    extensions: bool,
) -> impl Iterator<Item = (f64, YUnit)> {
    let span = start.0 as f64 - end.0 as f64;
    let extension_count = if extensions {
        FIB_EXTENSION_RATIOS.len()
    } else {
        0
    };

    FIB_RETRACEMENT_RATIOS
        .into_iter()
        .chain(FIB_EXTENSION_RATIOS.into_iter().take(extension_count))
        .map(move |ratio| {
            let offset = (span * ratio).round() as i64;
            (ratio, YUnit(end.0.saturating_add(offset)))
        })
}

/// Reward divided by risk, or `None` when the stop sits on the entry.
pub fn position_reward_ratio(entry: YUnit, stop: YUnit, target: YUnit) -> Option<f64> {
    let risk = entry.0.abs_diff(stop.0);
    (risk > 0).then(|| entry.0.abs_diff(target.0) as f64 / risk as f64)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DrawingObject {
    Trendline {
        start: DrawingAnchor,
        end: DrawingAnchor,
        #[serde(default)]
        extend: LineExtend,
    },
    Box {
        start: DrawingAnchor,
        end: DrawingAnchor,
        #[serde(default)]
        extend_right: bool,
    },
    HorizontalLine {
        panel_id: PanelId,
        y_unit: YUnit,
        #[serde(default)]
        #[serde(rename = "time")]
        x: DrawingX,
        #[serde(default)]
        ray: bool,
    },
    VerticalLine {
        #[serde(rename = "time")]
        x: DrawingX,
    },
    FibRetracement {
        start: DrawingAnchor,
        end: DrawingAnchor,
        #[serde(default)]
        extend_right: bool,
        #[serde(default)]
        extensions: bool,
    },
    ParallelChannel {
        start: DrawingAnchor,
        end: DrawingAnchor,
        /// Vertical distance from the base line to the parallel line, in y units.
        offset: i64,
    },
    /// A planned trade. It is long when the target is above the entry.
    Position {
        entry: DrawingAnchor,
        end: DrawingX,
        stop: YUnit,
        target: YUnit,
    },
    Text {
        anchor: DrawingAnchor,
        #[serde(default)]
        text: String,
        #[serde(default)]
        size: NoteSize,
    },
    /// Volume profile of the bars between two points in time.
    RangeProfile {
        start: DrawingAnchor,
        end: DrawingAnchor,
        #[serde(default)]
        nodes: NodeSettings,
    },
    /// Volume profile from one point in time to the latest bar.
    AnchoredProfile {
        start: DrawingAnchor,
        #[serde(default)]
        nodes: NodeSettings,
    },
    AnchoredVwap {
        start: DrawingAnchor,
        #[serde(default)]
        bands: VwapBands,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DrawingEntity {
    pub id: DrawingId,
    pub object: DrawingObject,
    pub style: DrawingStyle,
    pub locked: bool,
    pub visible: bool,
}

/// Result of placing a point on a [`DrawingDraft`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftStep {
    /// The point is not usable, or more points are needed.
    Pending,
    /// The draft can be committed.
    Ready,
}

/// A drawing that is still being placed. `current` follows the pointer.
#[derive(Debug, Clone, PartialEq)]
pub struct DrawingDraft {
    start: DrawingAnchor,
    current: DrawingAnchor,
    style: DrawingStyle,
    shape: DraftShape,
}

#[derive(Debug, Clone, PartialEq)]
enum DraftShape {
    Trendline {
        extend: LineExtend,
    },
    Box {
        extend_right: bool,
    },
    FibRetracement {
        extend_right: bool,
        extensions: bool,
    },
    ParallelChannel {
        /// Set by the second point; the third one places the parallel line.
        base_end: Option<DrawingAnchor>,
    },
    Position {
        long: bool,
    },
    RangeProfile {
        nodes: NodeSettings,
    },
}

impl DrawingDraft {
    /// Starts a multi-point drawing, or returns `None` for tools placed by a single point.
    pub fn begin(
        tool: DrawingTool,
        start: DrawingAnchor,
        settings: &DrawingSettings,
    ) -> Option<Self> {
        let shape = match tool {
            DrawingTool::Trendline => DraftShape::Trendline {
                extend: settings.trendline_extend,
            },
            DrawingTool::Box => DraftShape::Box {
                extend_right: settings.box_extend_right,
            },
            DrawingTool::FibRetracement => DraftShape::FibRetracement {
                extend_right: settings.fib_extend_right,
                extensions: settings.fib_extensions,
            },
            DrawingTool::ParallelChannel => DraftShape::ParallelChannel { base_end: None },
            DrawingTool::LongPosition => DraftShape::Position { long: true },
            DrawingTool::ShortPosition => DraftShape::Position { long: false },
            DrawingTool::RangeProfile => DraftShape::RangeProfile {
                nodes: settings.profile_nodes,
            },
            DrawingTool::Cursor
            | DrawingTool::HorizontalLine
            | DrawingTool::VerticalLine
            | DrawingTool::Measure
            | DrawingTool::TextNote
            | DrawingTool::AnchoredProfile
            | DrawingTool::AnchoredVwap => return None,
        };

        Some(Self {
            start,
            current: start,
            style: settings.style_defaults.style_for(tool),
            shape,
        })
    }

    pub fn update_anchor(&mut self, anchor: DrawingAnchor) -> bool {
        if anchor.panel_id != self.start.panel_id {
            return false;
        }

        self.current = anchor;
        true
    }

    /// Places the next point. A point that would collapse the drawing keeps the draft open.
    pub fn place(&mut self, anchor: DrawingAnchor) -> DraftStep {
        if !self.start.x.compatible(anchor.x) || !self.update_anchor(anchor) {
            return DraftStep::Pending;
        }

        let start = self.start;
        let usable = match &mut self.shape {
            DraftShape::Trendline { .. } | DraftShape::Box { .. } => true,
            DraftShape::RangeProfile { .. } => anchor.x != start.x,
            DraftShape::FibRetracement { .. } | DraftShape::Position { .. } => {
                anchor.y_unit != start.y_unit
            }
            DraftShape::ParallelChannel { base_end } => match base_end {
                None => {
                    if anchor.x != start.x {
                        *base_end = Some(anchor);
                    }
                    false
                }
                Some(end) => channel_offset(start, *end, anchor) != 0,
            },
        };

        if usable {
            DraftStep::Ready
        } else {
            DraftStep::Pending
        }
    }

    pub fn style(&self) -> DrawingStyle {
        self.style
    }

    pub fn preview_object(&self) -> DrawingObject {
        let Self { start, current, .. } = *self;

        match self.shape {
            DraftShape::RangeProfile { nodes } => DrawingObject::RangeProfile {
                start,
                end: current,
                nodes,
            },
            DraftShape::Trendline { extend } => DrawingObject::Trendline {
                start,
                end: current,
                extend,
            },
            DraftShape::Box { extend_right } => {
                DrawingObject::normalized_box(start, current, extend_right)
            }
            DraftShape::FibRetracement {
                extend_right,
                extensions,
            } => DrawingObject::FibRetracement {
                start,
                end: current,
                extend_right,
                extensions,
            },
            DraftShape::ParallelChannel { base_end: None } => DrawingObject::ParallelChannel {
                start,
                end: current,
                offset: 0,
            },
            DraftShape::ParallelChannel {
                base_end: Some(end),
            } => DrawingObject::ParallelChannel {
                start,
                end,
                offset: channel_offset(start, end, current),
            },
            DraftShape::Position { long } => {
                let risk = start.y_unit.0.saturating_sub(current.y_unit.0).abs();
                let risk = if long { risk } else { -risk };
                let reward = risk.saturating_mul(DEFAULT_POSITION_REWARD_RATIO);

                DrawingObject::Position {
                    entry: start,
                    end: current.x,
                    stop: YUnit(start.y_unit.0.saturating_sub(risk)),
                    target: YUnit(start.y_unit.0.saturating_add(reward)),
                }
            }
        }
    }

    pub fn panel_id(&self) -> PanelId {
        self.start.panel_id
    }

    pub fn belongs_to_panel(&self, panel_id: PanelId) -> bool {
        self.start.panel_id == panel_id
    }

    pub fn commit(self) -> (DrawingObject, DrawingStyle) {
        (self.preview_object(), self.style)
    }
}

/// Vertical distance from the line through `start` and `end` to `anchor`.
fn channel_offset(start: DrawingAnchor, end: DrawingAnchor, anchor: DrawingAnchor) -> i64 {
    let run = end.x.scalar() - start.x.scalar();
    let progress = if run == 0.0 {
        0.0
    } else {
        (anchor.x.scalar() - start.x.scalar()) / run
    };
    let rise = end.y_unit.0 as f64 - start.y_unit.0 as f64;
    let base = start.y_unit.0.saturating_add((rise * progress) as i64);

    anchor.y_unit.0.saturating_sub(base)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawingHandleKind {
    TrendlineStart,
    TrendlineEnd,
    HorizontalLineStart,
    BoxTopLeft,
    BoxTopRight,
    BoxBottomRight,
    BoxBottomLeft,
    ChannelOffset,
    PositionEntry,
    PositionEnd,
    PositionStop,
    PositionTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawingDragTarget {
    Translate,
    Handle(DrawingHandleKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawingDragOperation {
    Move,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AxisLabelAnchor {
    X { x: DrawingX },
    Y { panel_id: PanelId, y_unit: YUnit },
}

impl DrawingObject {
    fn normalized_box(
        mut start: DrawingAnchor,
        mut end: DrawingAnchor,
        extend_right: bool,
    ) -> Self {
        if extend_right && end.x < start.x {
            std::mem::swap(&mut start.x, &mut end.x);
        }

        Self::Box {
            start,
            end,
            extend_right,
        }
    }

    pub fn tool(&self) -> DrawingTool {
        match self {
            Self::Trendline { .. } => DrawingTool::Trendline,
            Self::Box { .. } => DrawingTool::Box,
            Self::HorizontalLine { .. } => DrawingTool::HorizontalLine,
            Self::VerticalLine { .. } => DrawingTool::VerticalLine,
            Self::FibRetracement { .. } => DrawingTool::FibRetracement,
            Self::ParallelChannel { .. } => DrawingTool::ParallelChannel,
            Self::Position { entry, target, .. } if target.0 >= entry.y_unit.0 => {
                DrawingTool::LongPosition
            }
            Self::Position { .. } => DrawingTool::ShortPosition,
            Self::Text { .. } => DrawingTool::TextNote,
            Self::RangeProfile { .. } => DrawingTool::RangeProfile,
            Self::AnchoredProfile { .. } => DrawingTool::AnchoredProfile,
            Self::AnchoredVwap { .. } => DrawingTool::AnchoredVwap,
        }
    }

    /// Whether the style's fill color is drawn for this object.
    pub fn supports_fill(&self) -> bool {
        matches!(
            self,
            Self::Box { .. } | Self::FibRetracement { .. } | Self::ParallelChannel { .. }
        )
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::Box { .. } => "Box",
            Self::Trendline { .. } => "Trendline",
            Self::HorizontalLine { .. } => "Horizontal Line",
            Self::VerticalLine { .. } => "Vertical Line",
            Self::FibRetracement { .. } => "Fib Retracement",
            Self::ParallelChannel { .. } => "Parallel Channel",
            Self::Position { entry, target, .. } if target.0 >= entry.y_unit.0 => "Long Position",
            Self::Position { .. } => "Short Position",
            Self::Text { .. } => "Text Note",
            Self::RangeProfile { .. } => "Range Profile",
            Self::AnchoredProfile { .. } => "Anchored Profile",
            Self::AnchoredVwap { .. } => "Anchored VWAP",
        }
    }

    pub fn panel_id(&self) -> Option<PanelId> {
        match self {
            Self::Trendline { start, .. }
            | Self::Box { start, .. }
            | Self::FibRetracement { start, .. }
            | Self::ParallelChannel { start, .. }
            | Self::Position { entry: start, .. }
            | Self::Text { anchor: start, .. }
            | Self::RangeProfile { start, .. }
            | Self::AnchoredProfile { start, .. }
            | Self::AnchoredVwap { start, .. } => Some(start.panel_id),
            Self::HorizontalLine { panel_id, .. } => Some(*panel_id),
            Self::VerticalLine { .. } => None,
        }
    }

    pub fn handle_panel_id(&self) -> Option<PanelId> {
        match self {
            Self::Trendline { start, end, .. }
            | Self::Box { start, end, .. }
            | Self::FibRetracement { start, end, .. }
            | Self::ParallelChannel { start, end, .. } => {
                (start.panel_id == end.panel_id).then_some(start.panel_id)
            }
            Self::Position { entry, .. } => Some(entry.panel_id),
            Self::Text { anchor: start, .. }
            | Self::RangeProfile { start, .. }
            | Self::AnchoredProfile { start, .. }
            | Self::AnchoredVwap { start, .. } => Some(start.panel_id),
            Self::HorizontalLine { panel_id, .. } => Some(*panel_id),
            Self::VerticalLine { .. } => None,
        }
    }

    pub fn axis_label_anchors(&self) -> Vec<AxisLabelAnchor> {
        match self {
            Self::Trendline { start, end, .. }
            | Self::FibRetracement { start, end, .. }
            | Self::ParallelChannel { start, end, .. } => vec![
                AxisLabelAnchor::X { x: start.x },
                AxisLabelAnchor::Y {
                    panel_id: start.panel_id,
                    y_unit: start.y_unit,
                },
                AxisLabelAnchor::X { x: end.x },
                AxisLabelAnchor::Y {
                    panel_id: end.panel_id,
                    y_unit: end.y_unit,
                },
            ],
            Self::Box {
                start,
                end,
                extend_right,
            } => {
                let panel_id = start.panel_id;
                let left = start.x.min(end.x);
                let top = YUnit(start.y_unit.0.max(end.y_unit.0));
                let bottom = YUnit(start.y_unit.0.min(end.y_unit.0));

                let mut anchors = vec![
                    AxisLabelAnchor::X { x: left },
                    AxisLabelAnchor::Y {
                        panel_id,
                        y_unit: top,
                    },
                    AxisLabelAnchor::Y {
                        panel_id,
                        y_unit: bottom,
                    },
                ];

                if !extend_right {
                    anchors.push(AxisLabelAnchor::X {
                        x: start.x.max(end.x),
                    });
                }

                anchors
            }
            Self::HorizontalLine {
                panel_id,
                y_unit,
                x,
                ray,
            } => {
                let mut anchors = Vec::with_capacity(2);
                if *ray {
                    anchors.push(AxisLabelAnchor::X { x: *x });
                }
                anchors.push(AxisLabelAnchor::Y {
                    panel_id: *panel_id,
                    y_unit: *y_unit,
                });
                anchors
            }
            Self::VerticalLine { x } => vec![AxisLabelAnchor::X { x: *x }],
            Self::Text { anchor, .. } => vec![
                AxisLabelAnchor::X { x: anchor.x },
                AxisLabelAnchor::Y {
                    panel_id: anchor.panel_id,
                    y_unit: anchor.y_unit,
                },
            ],
            Self::RangeProfile { start, end, .. } => vec![
                AxisLabelAnchor::X { x: start.x },
                AxisLabelAnchor::X { x: end.x },
            ],
            Self::AnchoredProfile { start, .. } | Self::AnchoredVwap { start, .. } => {
                vec![AxisLabelAnchor::X { x: start.x }]
            }
            Self::Position {
                entry,
                end,
                stop,
                target,
            } => {
                let y = |y_unit| AxisLabelAnchor::Y {
                    panel_id: entry.panel_id,
                    y_unit,
                };
                vec![
                    AxisLabelAnchor::X { x: entry.x },
                    AxisLabelAnchor::X { x: *end },
                    y(entry.y_unit),
                    y(*stop),
                    y(*target),
                ]
            }
        }
    }

    pub fn belongs_to_panel(&self, panel_id: PanelId) -> bool {
        match self {
            Self::Trendline { start, end, .. }
            | Self::Box { start, end, .. }
            | Self::FibRetracement { start, end, .. }
            | Self::ParallelChannel { start, end, .. } => {
                start.panel_id == panel_id || end.panel_id == panel_id
            }
            Self::Position { entry, .. } => entry.panel_id == panel_id,
            Self::Text { anchor: start, .. }
            | Self::RangeProfile { start, .. }
            | Self::AnchoredProfile { start, .. }
            | Self::AnchoredVwap { start, .. } => start.panel_id == panel_id,
            Self::HorizontalLine {
                panel_id: drawing_panel,
                ..
            } => *drawing_panel == panel_id,
            Self::VerticalLine { .. } => false,
        }
    }

    pub fn coordinates_match(&self, x: DrawingX) -> bool {
        match self {
            Self::Trendline { start, end, .. }
            | Self::Box { start, end, .. }
            | Self::FibRetracement { start, end, .. }
            | Self::ParallelChannel { start, end, .. } => {
                start.x.compatible(x) && end.x.compatible(x)
            }
            Self::Position { entry, end, .. } => entry.x.compatible(x) && end.compatible(x),
            Self::RangeProfile { start, end, .. } => start.x.compatible(x) && end.x.compatible(x),
            Self::Text { anchor: start, .. }
            | Self::AnchoredProfile { start, .. }
            | Self::AnchoredVwap { start, .. } => start.x.compatible(x),
            Self::HorizontalLine { x: origin, .. } | Self::VerticalLine { x: origin } => {
                origin.compatible(x)
            }
        }
    }

    pub fn translated(&self, origin: DrawingAnchor, current: DrawingAnchor) -> Option<Self> {
        let delta_y = current.y_unit.0.saturating_sub(origin.y_unit.0);
        let shift = |anchor: DrawingAnchor| -> Option<DrawingAnchor> {
            Some(DrawingAnchor {
                x: anchor.x.translated(origin.x, current.x)?,
                y_unit: Self::shift_y_by_delta(anchor.y_unit, delta_y),
                ..anchor
            })
        };
        Some(match self {
            Self::Trendline { start, end, extend } => Self::Trendline {
                start: shift(*start)?,
                end: shift(*end)?,
                extend: *extend,
            },
            Self::FibRetracement {
                start,
                end,
                extend_right,
                extensions,
            } => Self::FibRetracement {
                start: shift(*start)?,
                end: shift(*end)?,
                extend_right: *extend_right,
                extensions: *extensions,
            },
            Self::ParallelChannel { start, end, offset } => Self::ParallelChannel {
                start: shift(*start)?,
                end: shift(*end)?,
                offset: *offset,
            },
            Self::Position {
                entry,
                end,
                stop,
                target,
            } => Self::Position {
                entry: shift(*entry)?,
                end: end.translated(origin.x, current.x)?,
                stop: Self::shift_y_by_delta(*stop, delta_y),
                target: Self::shift_y_by_delta(*target, delta_y),
            },
            Self::Box {
                start,
                end,
                extend_right,
            } => Self::Box {
                start: shift(*start)?,
                end: shift(*end)?,
                extend_right: *extend_right,
            },
            Self::HorizontalLine {
                panel_id,
                y_unit,
                x,
                ray,
            } => Self::HorizontalLine {
                panel_id: *panel_id,
                y_unit: Self::shift_y_by_delta(*y_unit, delta_y),
                x: x.translated(origin.x, current.x)?,
                ray: *ray,
            },
            Self::VerticalLine { x } => Self::VerticalLine {
                x: x.translated(origin.x, current.x)?,
            },
            Self::Text { anchor, text, size } => Self::Text {
                anchor: shift(*anchor)?,
                text: text.clone(),
                size: *size,
            },
            Self::RangeProfile { start, end, nodes } => Self::RangeProfile {
                start: shift(*start)?,
                end: shift(*end)?,
                nodes: *nodes,
            },
            Self::AnchoredProfile { start, nodes } => Self::AnchoredProfile {
                start: shift(*start)?,
                nodes: *nodes,
            },
            Self::AnchoredVwap { start, bands } => Self::AnchoredVwap {
                start: shift(*start)?,
                bands: *bands,
            },
        })
    }

    pub fn handle_dragged(
        &self,
        handle: DrawingHandleKind,
        origin: DrawingAnchor,
        mut anchor: DrawingAnchor,
    ) -> Option<Self> {
        if !self.coordinates_match(anchor.x) || !origin.x.compatible(anchor.x) {
            return None;
        }
        if matches!(anchor.x, DrawingX::Tick(_)) {
            let x = match (self, handle) {
                (
                    Self::Trendline { start, .. }
                    | Self::FibRetracement { start, .. }
                    | Self::ParallelChannel { start, .. },
                    DrawingHandleKind::TrendlineStart,
                ) => start.x,
                (
                    Self::Trendline { end, .. }
                    | Self::FibRetracement { end, .. }
                    | Self::ParallelChannel { end, .. },
                    DrawingHandleKind::TrendlineEnd,
                ) => end.x,
                // The pointer picks the distance from the base line, so its own x is used.
                (Self::ParallelChannel { .. }, DrawingHandleKind::ChannelOffset) => origin.x,
                (Self::Position { end, .. }, DrawingHandleKind::PositionEnd) => *end,
                (
                    Self::Position { entry, .. },
                    DrawingHandleKind::PositionEntry
                    | DrawingHandleKind::PositionStop
                    | DrawingHandleKind::PositionTarget,
                ) => entry.x,
                (Self::HorizontalLine { x, .. }, DrawingHandleKind::HorizontalLineStart) => *x,
                (
                    Self::Text { anchor: start, .. }
                    | Self::RangeProfile { start, .. }
                    | Self::AnchoredProfile { start, .. }
                    | Self::AnchoredVwap { start, .. },
                    DrawingHandleKind::TrendlineStart,
                ) => start.x,
                (Self::RangeProfile { end, .. }, DrawingHandleKind::TrendlineEnd) => end.x,
                (
                    Self::Box { start, end, .. },
                    DrawingHandleKind::BoxTopLeft | DrawingHandleKind::BoxBottomLeft,
                ) => start.x.min(end.x),
                (
                    Self::Box { start, end, .. },
                    DrawingHandleKind::BoxTopRight | DrawingHandleKind::BoxBottomRight,
                ) => start.x.max(end.x),
                _ => return None,
            };
            anchor.x = x.translated(origin.x, anchor.x)?;
        }
        match (self, handle) {
            (
                Self::Text { .. }
                | Self::RangeProfile { .. }
                | Self::AnchoredProfile { .. }
                | Self::AnchoredVwap { .. },
                DrawingHandleKind::TrendlineStart | DrawingHandleKind::TrendlineEnd,
            ) => {
                let mut edited = self.clone();
                let point = match (&mut edited, handle) {
                    (Self::RangeProfile { end, .. }, DrawingHandleKind::TrendlineEnd) => end,
                    (
                        Self::Text { anchor: start, .. }
                        | Self::RangeProfile { start, .. }
                        | Self::AnchoredProfile { start, .. }
                        | Self::AnchoredVwap { start, .. },
                        DrawingHandleKind::TrendlineStart,
                    ) => start,
                    _ => return None,
                };
                *point = DrawingAnchor {
                    panel_id: point.panel_id,
                    ..anchor
                };
                Some(edited)
            }
            (
                Self::Trendline { .. } | Self::FibRetracement { .. } | Self::ParallelChannel { .. },
                DrawingHandleKind::TrendlineStart | DrawingHandleKind::TrendlineEnd,
            ) => {
                let mut edited = self.clone();
                let (Self::Trendline { start, end, .. }
                | Self::FibRetracement { start, end, .. }
                | Self::ParallelChannel { start, end, .. }) = &mut edited
                else {
                    return None;
                };
                let point = if handle == DrawingHandleKind::TrendlineStart {
                    start
                } else {
                    end
                };
                *point = DrawingAnchor {
                    panel_id: point.panel_id,
                    ..anchor
                };
                Some(edited)
            }
            (Self::ParallelChannel { start, end, .. }, DrawingHandleKind::ChannelOffset) => {
                Some(Self::ParallelChannel {
                    start: *start,
                    end: *end,
                    offset: channel_offset(*start, *end, anchor),
                })
            }
            (
                Self::Position {
                    entry,
                    end,
                    stop,
                    target,
                },
                handle,
            ) => Self::resized_position(*entry, *end, *stop, *target, handle, anchor),
            (
                Self::HorizontalLine {
                    panel_id,
                    ray: true,
                    ..
                },
                DrawingHandleKind::HorizontalLineStart,
            ) if anchor.panel_id == *panel_id => Some(Self::HorizontalLine {
                panel_id: *panel_id,
                y_unit: anchor.y_unit,
                x: anchor.x,
                ray: true,
            }),
            (
                Self::Box {
                    start,
                    end,
                    extend_right,
                },
                corner,
            ) => Self::resized_box(*start, *end, *extend_right, corner, anchor),
            _ => None,
        }
    }

    /// Moves one position handle while the entry stays strictly between stop and target.
    fn resized_position(
        mut entry: DrawingAnchor,
        mut end: DrawingX,
        mut stop: YUnit,
        mut target: YUnit,
        handle: DrawingHandleKind,
        anchor: DrawingAnchor,
    ) -> Option<Self> {
        if anchor.panel_id != entry.panel_id {
            return None;
        }

        let y = anchor.y_unit.0;
        let direction = if target.0 >= entry.y_unit.0 { 1 } else { -1 };
        let beyond = |value: i64, limit: i64, side: i64| {
            if side > 0 {
                value.max(limit.saturating_add(1))
            } else {
                value.min(limit.saturating_sub(1))
            }
        };

        match handle {
            DrawingHandleKind::PositionEntry => {
                let inside = beyond(beyond(y, stop.0, direction), target.0, -direction);
                if (inside > stop.0) != (direction > 0) || inside == stop.0 {
                    return None;
                }
                entry.x = anchor.x;
                entry.y_unit = YUnit(inside);
            }
            DrawingHandleKind::PositionEnd => end = anchor.x,
            DrawingHandleKind::PositionStop => {
                stop = YUnit(beyond(y, entry.y_unit.0, -direction));
            }
            DrawingHandleKind::PositionTarget => {
                target = YUnit(beyond(y, entry.y_unit.0, direction));
            }
            _ => return None,
        }

        Some(Self::Position {
            entry,
            end,
            stop,
            target,
        })
    }

    fn resized_box(
        start: DrawingAnchor,
        end: DrawingAnchor,
        extend_right: bool,
        corner: DrawingHandleKind,
        anchor: DrawingAnchor,
    ) -> Option<Self> {
        if start.panel_id != end.panel_id {
            return None;
        }

        let panel_id = start.panel_id;
        if anchor.panel_id != panel_id {
            return None;
        }

        if extend_right {
            return Self::resized_extended_box(start, end, corner, anchor);
        }

        let mut left = if start.x <= end.x { start.x } else { end.x };
        let mut right = if start.x <= end.x { end.x } else { start.x };

        let mut top = start.y_unit.0.max(end.y_unit.0);
        let mut bottom = start.y_unit.0.min(end.y_unit.0);

        match corner {
            DrawingHandleKind::BoxTopLeft => {
                left = anchor.x;
                top = anchor.y_unit.0;
            }
            DrawingHandleKind::BoxTopRight => {
                right = anchor.x;
                top = anchor.y_unit.0;
            }
            DrawingHandleKind::BoxBottomRight => {
                right = anchor.x;
                bottom = anchor.y_unit.0;
            }
            DrawingHandleKind::BoxBottomLeft => {
                left = anchor.x;
                bottom = anchor.y_unit.0;
            }
            _ => return None,
        }

        Some(Self::Box {
            start: DrawingAnchor {
                panel_id,
                x: left,
                y_unit: YUnit(top),
            },
            end: DrawingAnchor {
                panel_id,
                x: right,
                y_unit: YUnit(bottom),
            },
            extend_right,
        })
    }

    fn resized_extended_box(
        start: DrawingAnchor,
        end: DrawingAnchor,
        corner: DrawingHandleKind,
        anchor: DrawingAnchor,
    ) -> Option<Self> {
        let top = start.y_unit.0.max(end.y_unit.0);
        let bottom = start.y_unit.0.min(end.y_unit.0);
        let (top, bottom) = match corner {
            DrawingHandleKind::BoxTopLeft => (anchor.y_unit.0, bottom),
            DrawingHandleKind::BoxBottomLeft => (top, anchor.y_unit.0),
            _ => return None,
        };

        Some(Self::Box {
            start: DrawingAnchor {
                panel_id: start.panel_id,
                x: anchor.x,
                y_unit: YUnit(top),
            },
            end: DrawingAnchor {
                panel_id: end.panel_id,
                x: end.x,
                y_unit: YUnit(bottom),
            },
            extend_right: true,
        })
    }

    fn shift_y_by_delta(y_unit: YUnit, delta_y: i64) -> YUnit {
        YUnit(y_unit.0.saturating_add(delta_y))
    }
}

impl DrawingEntity {
    pub fn belongs_to_panel(&self, panel_id: PanelId) -> bool {
        self.object.belongs_to_panel(panel_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(time: u64, y: i64) -> DrawingAnchor {
        DrawingAnchor {
            panel_id: PanelId::Main,
            x: DrawingX::Time(UnixMs::new(time)),
            y_unit: YUnit(y),
        }
    }

    fn draw(tool: DrawingTool, points: &[DrawingAnchor]) -> DrawingObject {
        let mut draft = DrawingDraft::begin(tool, points[0], &DrawingSettings::default())
            .expect("multi-point tool");
        let (last, middle) = points[1..].split_last().expect("at least two points");
        for point in middle {
            assert_eq!(draft.place(*point), DraftStep::Pending);
        }
        assert_eq!(draft.place(*last), DraftStep::Ready);
        draft.commit().0
    }

    fn levels(object: &DrawingObject) -> (i64, i64, i64) {
        let DrawingObject::Position {
            entry,
            stop,
            target,
            ..
        } = object
        else {
            panic!("not a position: {object:?}");
        };
        (stop.0, entry.y_unit.0, target.0)
    }

    #[test]
    fn fib_levels_run_from_the_end_of_the_move_to_its_start() {
        let levels = |start, end, extensions| {
            fib_levels(YUnit(start), YUnit(end), extensions)
                .map(|(ratio, level)| (ratio, level.0))
                .collect::<Vec<_>>()
        };

        let up = levels(1_000, 2_000, true);
        assert_eq!(up[0], (0.0, 2_000));
        assert_eq!(up[4], (0.618, 1_382));
        assert_eq!(up[6], (1.0, 1_000));
        assert_eq!(up[8], (1.618, 382));

        let down = levels(2_000, 1_000, false);
        assert_eq!(down.len(), 7);
        assert_eq!(down[4], (0.618, 1_618));
    }

    #[test]
    fn position_tools_place_the_stop_on_the_losing_side_wherever_the_pointer_is() {
        for y in [900, 1_100] {
            let long = draw(DrawingTool::LongPosition, &[at(10, 1_000), at(50, y)]);
            assert_eq!(levels(&long), (900, 1_000, 1_200));
            assert_eq!(long.tool(), DrawingTool::LongPosition);

            let short = draw(DrawingTool::ShortPosition, &[at(10, 1_000), at(50, y)]);
            assert_eq!(levels(&short), (1_100, 1_000, 800));
            assert_eq!(short.tool(), DrawingTool::ShortPosition);
        }
        assert_eq!(
            position_reward_ratio(YUnit(1_000), YUnit(900), YUnit(1_250)),
            Some(2.5)
        );
        assert_eq!(
            position_reward_ratio(YUnit(1_000), YUnit(1_000), YUnit(1_250)),
            None
        );
    }

    #[test]
    fn position_handles_never_flip_the_trade() {
        for (tool, stop_drag, target_drag, expected) in [
            (DrawingTool::LongPosition, 1_500, 500, (999, 1_000, 1_001)),
            (DrawingTool::ShortPosition, 500, 1_500, (1_001, 1_000, 999)),
        ] {
            let object = draw(tool, &[at(10, 1_000), at(50, 900)]);
            let object = object
                .handle_dragged(
                    DrawingHandleKind::PositionStop,
                    at(10, 0),
                    at(10, stop_drag),
                )
                .unwrap();
            let object = object
                .handle_dragged(
                    DrawingHandleKind::PositionTarget,
                    at(10, 0),
                    at(10, target_drag),
                )
                .unwrap();
            assert_eq!(levels(&object), expected);
            assert_eq!(object.tool(), tool);
        }

        let long = draw(DrawingTool::LongPosition, &[at(10, 1_000), at(50, 900)]);
        for (y, entry) in [(5_000, 1_199), (0, 901), (1_050, 1_050)] {
            let moved = long
                .handle_dragged(DrawingHandleKind::PositionEntry, at(10, 1_000), at(20, y))
                .unwrap();
            assert_eq!(levels(&moved), (900, entry, 1_200));
        }
    }

    #[test]
    fn channel_takes_three_points_and_keeps_its_offset_when_the_base_moves() {
        let mut draft = DrawingDraft::begin(
            DrawingTool::ParallelChannel,
            at(0, 100),
            &DrawingSettings::default(),
        )
        .unwrap();
        // A vertical base line has no parallel offset, so the second point is asked for again.
        assert_eq!(draft.place(at(0, 300)), DraftStep::Pending);
        assert_eq!(draft.place(at(100, 200)), DraftStep::Pending);
        // On the base line: the channel would have no width.
        assert_eq!(draft.place(at(50, 150)), DraftStep::Pending);
        assert_eq!(draft.place(at(50, 190)), DraftStep::Ready);

        let (channel, _) = draft.commit();
        assert_eq!(
            channel,
            DrawingObject::ParallelChannel {
                start: at(0, 100),
                end: at(100, 200),
                offset: 40,
            }
        );
        let edited = channel
            .handle_dragged(DrawingHandleKind::TrendlineEnd, at(100, 200), at(100, 500))
            .unwrap();
        assert!(matches!(
            edited,
            DrawingObject::ParallelChannel { offset: 40, .. }
        ));
        let widened = channel
            .handle_dragged(DrawingHandleKind::ChannelOffset, at(50, 190), at(50, 50))
            .unwrap();
        assert!(matches!(
            widened,
            DrawingObject::ParallelChannel { offset: -100, .. }
        ));
    }

    #[test]
    fn collapsed_points_keep_the_draft_open() {
        for tool in [
            DrawingTool::FibRetracement,
            DrawingTool::LongPosition,
            DrawingTool::ShortPosition,
        ] {
            let mut draft =
                DrawingDraft::begin(tool, at(10, 1_000), &DrawingSettings::default()).unwrap();
            assert_eq!(draft.place(at(40, 1_000)), DraftStep::Pending);
            assert_eq!(draft.place(at(40, 900)), DraftStep::Ready);
        }
    }

    #[test]
    fn moving_a_drawing_shifts_every_point() {
        let origin = at(100, 1_000);
        let current = at(130, 1_010);
        let position = draw(DrawingTool::LongPosition, &[at(10, 1_000), at(50, 900)]);
        assert_eq!(
            position.translated(origin, current),
            Some(DrawingObject::Position {
                entry: at(40, 1_010),
                end: DrawingX::Time(UnixMs::new(80)),
                stop: YUnit(910),
                target: YUnit(1_210),
            })
        );
    }

    #[test]
    fn note_lines_wrap_words_and_split_overlong_ones() {
        assert_eq!(note_lines("", 8), Vec::<String>::new());
        assert_eq!(note_lines("   ", 8), Vec::<String>::new());
        assert_eq!(note_lines("buy the dip", 8), ["buy the", "dip"]);
        assert_eq!(note_lines("abcdefghij k", 4), ["abcd", "efgh", "ij k"]);
        assert_eq!(clamp_note(&"é".repeat(500)).chars().count(), MAX_NOTE_CHARS);
    }

    #[test]
    fn only_one_selected_unlocked_note_counts_as_editing_text() {
        let note = |id, locked, visible| DrawingEntity {
            id: DrawingId(id),
            object: DrawingObject::Text {
                anchor: at(1, 2),
                text: String::new(),
                size: NoteSize::Medium,
            },
            style: DrawingTool::TextNote.default_style(),
            locked,
            visible,
        };
        let line = DrawingEntity {
            id: DrawingId(9),
            object: DrawingObject::HorizontalLine {
                panel_id: PanelId::Main,
                y_unit: YUnit(2),
                x: DrawingX::Time(UnixMs::new(1)),
                ray: false,
            },
            style: DrawingTool::HorizontalLine.default_style(),
            locked: false,
            visible: true,
        };
        let editing = |entities: &[DrawingEntity], selected: &[DrawingId]| {
            DrawingSnapshot::new(DrawingTool::Cursor, false, entities, selected, None, None)
                .is_editing_note()
        };

        assert!(editing(&[note(1, false, true)], &[DrawingId(1)]));
        assert!(!editing(&[note(1, true, true)], &[DrawingId(1)]));
        assert!(!editing(&[note(1, false, false)], &[DrawingId(1)]));
        assert!(!editing(&[note(1, false, true)], &[]));
        assert!(!editing(
            &[note(1, false, true), line.clone()],
            &[DrawingId(1), DrawingId(9)]
        ));
        assert!(!editing(&[line], &[DrawingId(9)]));
    }

    #[test]
    fn range_profile_needs_two_times_and_its_handles_move_one_end() {
        let mut draft = DrawingDraft::begin(
            DrawingTool::RangeProfile,
            at(10, 1),
            &DrawingSettings::default(),
        )
        .unwrap();
        assert_eq!(draft.place(at(10, 9)), DraftStep::Pending);
        assert_eq!(draft.place(at(50, 1)), DraftStep::Ready);
        let (profile, _) = draft.commit();
        let moved = profile
            .handle_dragged(DrawingHandleKind::TrendlineEnd, at(50, 1), at(90, 1))
            .unwrap();
        assert_eq!(
            moved,
            DrawingObject::RangeProfile {
                start: at(10, 1),
                end: at(90, 1),
                nodes: NodeSettings::default(),
            }
        );
    }

    #[test]
    fn new_drawings_round_trip_and_old_settings_still_load() {
        for object in [
            DrawingObject::Text {
                anchor: at(1, 2),
                text: "level".into(),
                size: NoteSize::Large,
            },
            DrawingObject::AnchoredProfile {
                start: at(1, 2),
                nodes: NodeSettings::default(),
            },
            DrawingObject::AnchoredVwap {
                start: at(1, 2),
                bands: [true, false, true],
            },
        ] {
            let json = serde_json::to_string(&object).unwrap();
            assert_eq!(
                serde_json::from_str::<DrawingObject>(&json).unwrap(),
                object
            );
        }
        let old: DrawingSettings =
            serde_json::from_str(r#"{"style_defaults":{},"box_extend_right":false}"#).unwrap();
        assert_eq!(old, DrawingSettings::default());
    }

    #[test]
    fn saved_drawings_load_with_and_without_the_new_fields() {
        let old = r#"{"Trendline":{"start":{"panel_id":PANEL,"time":1,"y_unit":2},"end":{"panel_id":PANEL,"time":3,"y_unit":4}}}"#
            .replace("PANEL", &serde_json::to_string(&PanelId::Main).unwrap());
        assert_eq!(
            serde_json::from_str::<DrawingObject>(&old).unwrap(),
            DrawingObject::Trendline {
                start: at(1, 2),
                end: at(3, 4),
                extend: LineExtend::Segment,
            }
        );
        assert_eq!(
            serde_json::from_str::<DrawingSettings>(r#"{"box_extend_right":true}"#).unwrap(),
            DrawingSettings {
                box_extend_right: true,
                ..DrawingSettings::default()
            }
        );

        for object in [
            draw(DrawingTool::FibRetracement, &[at(1, 10), at(9, 90)]),
            draw(DrawingTool::ShortPosition, &[at(1, 10), at(9, 90)]),
            draw(
                DrawingTool::ParallelChannel,
                &[at(1, 10), at(9, 90), at(5, 0)],
            ),
        ] {
            let json = serde_json::to_string(&object).unwrap();
            assert_eq!(
                serde_json::from_str::<DrawingObject>(&json).unwrap(),
                object
            );
        }
    }
}
