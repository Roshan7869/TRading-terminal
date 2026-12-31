use super::painting::PaintInputs;
mod big_trades;
mod developing;
mod liquidity;
mod liquidity_marks;
mod nodes;
mod readout;
mod tpo;
mod volume_profile;

use super::interaction::{LayerContext, LayerEffects};
use super::painting::PixelGeometry;
pub use big_trades::BigTradesObject;
use data::chart::kline::KlineStudyId;
use data::config::theme::ACCENT_COUNT;
use iced::advanced::mouse::Interaction;
use iced::theme::palette::Extended;
pub(super) use liquidity::fill_liquidity;
pub use liquidity::{LiquidityPaint, LiquiditySource};
pub use liquidity_marks::LiquidityMarksObject;
use rustc_hash::FxHashMap;
pub use tpo::{TpoInteraction, TpoObject};
pub use volume_profile::{ProfileBarSource, VolumeProfileObject};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StudyObjectKey {
    Study(KlineStudyId),
    VolumeProfiles,
    LiquidityMarks,
    BigTrades,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerHit {
    pub(super) key: StudyObjectKey,
    pub(super) priority: i16,
    pub(super) precedes_tools: bool,
    pub(super) readouts_visible: bool,
    pub(super) cursor: Interaction,
}

#[derive(Debug, Clone, Copy)]
pub enum LayerPointerInput {
    /// Clear selection outside the target after a confirmed plot click.
    PlotClicked {
        target: Option<StudyObjectKey>,
    },
    Pressed,
    Moved,
    Clicked {
        confirmed: bool,
    },
    DragReleased,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerPaintPhase {
    Underlay,
    BeforeIndicators,
    AfterIndicators,
    Overlay,
}

#[derive(Debug, Clone, Copy)]
pub enum StudyObjectEvent {
    Tpo(TpoInteraction),
    /// A big-trade bubble was clicked: the time of its first trade.
    BigTradeClicked(exchange::UnixMs),
}

pub enum StudyObject<'a> {
    Tpo(TpoObject<'a>),
    VolumeProfiles(VolumeProfileObject<'a>),
    BigTrades(BigTradesObject),
    LiquidityMarks(LiquidityMarksObject<'a>),
}

pub(super) enum StudyObjectState {
    Tpo(tpo::TpoState),
    VolumeProfiles(volume_profile::VolumeProfileState),
}

impl StudyObject<'_> {
    fn key(&self) -> StudyObjectKey {
        match self {
            Self::Tpo(object) => object.key(),
            Self::VolumeProfiles(_) => StudyObjectKey::VolumeProfiles,
            Self::BigTrades(_) => StudyObjectKey::BigTrades,
            Self::LiquidityMarks(_) => StudyObjectKey::LiquidityMarks,
        }
    }

    fn new_state(&self) -> Option<StudyObjectState> {
        match self {
            Self::Tpo(_) => Some(StudyObjectState::Tpo(tpo::TpoState::default())),
            Self::VolumeProfiles(_) => Some(StudyObjectState::VolumeProfiles(
                volume_profile::VolumeProfileState::default(),
            )),
            Self::BigTrades(_) | Self::LiquidityMarks(_) => None,
        }
    }

    pub(super) fn matches_state(&self, state: &StudyObjectState) -> bool {
        matches!(
            (self, state),
            (Self::Tpo(_), StudyObjectState::Tpo(_))
                | (Self::VolumeProfiles(_), StudyObjectState::VolumeProfiles(_))
        )
    }

    fn hit_test(
        &self,
        context: LayerContext<'_>,
        state: Option<&StudyObjectState>,
    ) -> Option<LayerHit> {
        match (self, state) {
            (Self::Tpo(object), Some(StudyObjectState::Tpo(state))) => {
                object.hit_test(context, state)
            }
            (Self::BigTrades(object), _) => object.hit_test(context),
            _ => None,
        }
    }

    fn pointer(
        &self,
        input: LayerPointerInput,
        context: LayerContext<'_>,
        state: Option<&mut StudyObjectState>,
    ) -> LayerEffects<StudyObjectEvent> {
        match (self, state) {
            (Self::Tpo(object), Some(StudyObjectState::Tpo(state))) => object
                .pointer(input, context, state)
                .map_events(StudyObjectEvent::Tpo),
            (Self::BigTrades(object), _) => object
                .pointer(input, context)
                .map_events(StudyObjectEvent::BigTradeClicked),
            _ => LayerEffects::default(),
        }
    }

    fn paint(
        &self,
        phase: LayerPaintPhase,
        context: LayerContext<'_>,
        state: Option<&StudyObjectState>,
        frame: &mut PaintInputs,
        palette: &Extended,
        accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        match self {
            Self::Tpo(object) => {
                if let Some(StudyObjectState::Tpo(state)) = state {
                    object.paint(phase, context, state, frame, palette, accents, pixels);
                }
            }
            Self::VolumeProfiles(object) => {
                if let Some(StudyObjectState::VolumeProfiles(state)) = state {
                    object.paint(phase, context, state, frame, palette, accents, pixels);
                }
            }
            Self::BigTrades(object) => {
                object.paint(phase, context, frame, palette, accents, pixels);
            }
            Self::LiquidityMarks(object) => {
                object.paint(phase, context, frame, palette, pixels);
            }
        }
    }
}

pub(super) type StudyStates = FxHashMap<StudyObjectKey, StudyObjectState>;

#[derive(Default)]
pub(super) struct StudyObjects<'a> {
    objects: Vec<StudyObject<'a>>,
}

impl<'a> StudyObjects<'a> {
    pub(super) fn register(&mut self, object: StudyObject<'a>) {
        let key = object.key();
        assert!(
            self.objects
                .iter()
                .all(|registered| registered.key() != key)
        );
        self.objects.push(object);
    }

    pub(super) fn get(&self, key: StudyObjectKey) -> Option<&StudyObject<'a>> {
        self.objects.iter().find(|object| object.key() == key)
    }

    pub(super) fn hit_test(
        &self,
        context: LayerContext<'_>,
        states: &StudyStates,
    ) -> Option<LayerHit> {
        self.objects
            .iter()
            .filter_map(|object| object.hit_test(context, states.get(&object.key())))
            .max_by_key(|hit| hit.priority)
    }

    pub(super) fn pointer(
        &self,
        key: StudyObjectKey,
        input: LayerPointerInput,
        context: LayerContext<'_>,
        states: &mut StudyStates,
    ) -> Option<LayerEffects<StudyObjectEvent>> {
        let object = self.get(key)?;
        Some(object.pointer(input, context, states.get_mut(&key)))
    }

    pub(super) fn pointer_all(
        &self,
        input: LayerPointerInput,
        context: LayerContext<'_>,
        states: &mut StudyStates,
    ) -> Vec<LayerEffects<StudyObjectEvent>> {
        self.objects
            .iter()
            .map(|object| object.pointer(input, context, states.get_mut(&object.key())))
            .collect()
    }

    pub(super) fn paint(
        &self,
        phase: LayerPaintPhase,
        context: LayerContext<'_>,
        states: &StudyStates,
        frame: &mut PaintInputs,
        palette: &Extended,
        accents: &[iced::Color; ACCENT_COUNT],
        pixels: PixelGeometry,
    ) {
        // One tooltip at a time: a bubble covers the wall it sits on.
        let bubble_hovered = phase == LayerPaintPhase::Overlay
            && self.objects.iter().any(|object| {
                matches!(object, StudyObject::BigTrades(bubbles) if bubbles.is_hovered(context))
            });
        for object in &self.objects {
            if bubble_hovered && matches!(object, StudyObject::LiquidityMarks(_)) {
                continue;
            }
            object.paint(
                phase,
                context,
                states.get(&object.key()),
                frame,
                palette,
                accents,
                pixels,
            );
        }
    }

    pub(super) fn prepare_controls(
        &self,
        context: LayerContext<'_>,
        states: &StudyStates,
        controls: &mut super::chrome::PreparedChrome,
        palette: &Extended,
        pixels: PixelGeometry,
    ) {
        for object in &self.objects {
            if let StudyObject::Tpo(object) = object
                && let Some(StudyObjectState::Tpo(state)) = states.get(&object.key())
            {
                object.prepare_controls(context, state, controls, palette, pixels);
            }
        }
    }

    pub(super) fn reconcile_states(&self, states: &mut StudyStates) {
        states.retain(|key, state| {
            self.objects
                .iter()
                .find(|object| object.key() == *key)
                .is_some_and(|object| object.matches_state(state))
        });
        for object in &self.objects {
            if let Some(new_state) = object.new_state() {
                states.entry(object.key()).or_insert(new_state);
            }
        }
    }
}
