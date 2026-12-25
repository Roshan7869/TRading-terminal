use super::ScaleFactor;
use super::recording::{RecordingSettings, deserialize_sanitised};
use super::sidebar::Sidebar;
use super::timezone::UserTimezone;
use crate::config::network::Network;
use crate::layout::WindowSpec;
use crate::{AudioStream, Layout, Theme};

use serde::{Deserialize, Serialize};

/// Settings that must exist before the running application state does.
///
/// iced consumes these while the daemon is being constructed, so they are read
/// once before `Flowsurface` exists and never mutated in place. Everything the
/// running app reads and writes belongs in `State` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct BootSettings {
    pub antialiasing: bool,
}

impl Default for BootSettings {
    fn default() -> Self {
        Self { antialiasing: true }
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Layouts {
    pub layouts: Vec<Layout>,
    pub active_layout: Option<String>,
    #[serde(default)]
    pub chart_presets: Vec<crate::chart::kline::ChartPreset>,
}

pub const SAVED_STATE_VERSION: u32 = 2;

const fn legacy_state_version() -> u32 {
    1
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct State {
    #[serde(default = "legacy_state_version")]
    pub version: u32,
    pub layout_manager: Layouts,
    pub selected_theme: Theme,
    pub custom_theme: Option<Theme>,
    pub main_window: Option<WindowSpec>,
    pub timezone: UserTimezone,
    pub sidebar: Sidebar,
    pub scale_factor: ScaleFactor,
    pub audio_cfg: AudioStream,
    pub network: Network,
    pub size_in_quote_ccy: exchange::SizeUnit,
    pub cache_market_metadata: bool,
    #[serde(default, deserialize_with = "deserialize_sanitised")]
    pub recording: RecordingSettings,
    #[serde(flatten)]
    pub boot: BootSettings,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: SAVED_STATE_VERSION,
            layout_manager: Layouts::default(),
            selected_theme: Theme::default(),
            custom_theme: None,
            main_window: None,
            timezone: UserTimezone::default(),
            sidebar: Sidebar::default(),
            scale_factor: ScaleFactor::default(),
            audio_cfg: AudioStream::default(),
            network: Network::default(),
            size_in_quote_ccy: exchange::SizeUnit::default(),
            cache_market_metadata: false,
            recording: RecordingSettings::default(),
            boot: BootSettings::default(),
        }
    }
}

impl State {
    pub fn from_parts(
        layout_manager: Layouts,
        selected_theme: Theme,
        custom_theme: Option<Theme>,
        main_window: Option<WindowSpec>,
        timezone: UserTimezone,
        sidebar: Sidebar,
        scale_factor: ScaleFactor,
        audio_cfg: AudioStream,
        network: Network,
        volume_size_unit: exchange::SizeUnit,
        cache_market_metadata: bool,
        recording: RecordingSettings,
        boot: BootSettings,
    ) -> Self {
        State {
            version: SAVED_STATE_VERSION,
            layout_manager,
            selected_theme: Theme(selected_theme.0),
            custom_theme: custom_theme.map(|t| Theme(t.0)),
            main_window,
            timezone,
            sidebar,
            scale_factor,
            audio_cfg,
            network,
            size_in_quote_ccy: volume_size_unit,
            cache_market_metadata,
            recording,
            boot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_without_recording_field_loads_with_defaults() {
        let mut value = serde_json::to_value(State::default()).unwrap();
        value.as_object_mut().unwrap().remove("recording");

        let state: State = serde_json::from_value(value).unwrap();
        assert_eq!(state.recording, RecordingSettings::default());
        assert!(!state.recording.enabled);
        assert!(!state.recording.raw_frames);
    }

    #[test]
    fn recording_settings_round_trip_through_state() {
        let mut state = State::default();
        state.recording.enabled = true;
        state.recording.raw_frames = true;

        let json = serde_json::to_string(&state).unwrap();
        let loaded: State = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.recording, state.recording);
    }

    #[test]
    fn invalid_recording_limits_in_state_are_sanitised_on_load() {
        let mut value = serde_json::to_value(State::default()).unwrap();
        value["recording"] = serde_json::json!({
            "enabled": true,
            "retention": { "max_total_bytes": 0 }
        });

        let state: State = serde_json::from_value(value).unwrap();
        assert!(state.recording.enabled);
        assert_eq!(
            state.recording.retention,
            crate::recorder::RetentionLimits::default()
        );
    }
}
