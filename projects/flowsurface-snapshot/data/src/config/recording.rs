//! User settings for live market recording and raw frame capture.
//!
//! Both switches are off by default. Values are sanitised when deserialised,
//! so an edited or damaged state file can never make the recorder run with a
//! zero or absurd limit.

use crate::raw_frames;
use crate::recorder::RetentionLimits;

use serde::{Deserialize, Deserializer, Serialize};
use std::time::Duration;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
const TIB: u64 = 1024 * GIB;
const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_SECS: u64 = 24 * 60 * 60;

/// Accepted ranges. Values outside them fall back to the default.
const RETENTION_BYTES: (u64, u64) = (MIB, TIB);
const RETENTION_AGE_MS: (u64, u64) = (HOUR_MS, 3650 * 24 * HOUR_MS);
const RAW_FILE_BYTES: (u64, u64) = (MIB, 4 * GIB);
const RAW_TOTAL_BYTES: (u64, u64) = (16 * MIB, TIB);
const RAW_AGE_SECS: (u64, u64) = (60, 3650 * DAY_SECS);

/// Raw frame capture bounds, in plain units so they can be stored as JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RawFrameLimits {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_age_secs: u64,
}

impl Default for RawFrameLimits {
    fn default() -> Self {
        let limits = raw_frames::Limits::default();
        Self {
            max_file_bytes: limits.max_file_bytes,
            max_total_bytes: limits.max_total_bytes,
            max_age_secs: limits.max_age.as_secs(),
        }
    }
}

impl RawFrameLimits {
    pub fn to_limits(self) -> raw_frames::Limits {
        let defaults = raw_frames::Limits::default();
        raw_frames::Limits {
            max_file_bytes: self.max_file_bytes,
            max_total_bytes: self.max_total_bytes,
            max_age: Duration::from_secs(self.max_age_secs),
            ..defaults
        }
    }

    fn sanitised(self) -> Self {
        let defaults = Self::default();
        Self {
            max_file_bytes: in_range(self.max_file_bytes, RAW_FILE_BYTES, defaults.max_file_bytes),
            max_total_bytes: in_range(
                self.max_total_bytes,
                RAW_TOTAL_BYTES,
                defaults.max_total_bytes,
            ),
            max_age_secs: in_range(self.max_age_secs, RAW_AGE_SECS, defaults.max_age_secs),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RecordingSettings {
    /// Record live market data into replay segments.
    pub enabled: bool,
    /// Capture raw websocket frames alongside the recorder.
    pub raw_frames: bool,
    pub retention: RetentionLimits,
    pub raw_limits: RawFrameLimits,
}

impl RecordingSettings {
    /// Replaces every out-of-range limit with its default.
    pub fn sanitised(self) -> Self {
        let defaults = RetentionLimits::default();
        Self {
            retention: RetentionLimits {
                max_total_bytes: in_range(
                    self.retention.max_total_bytes,
                    RETENTION_BYTES,
                    defaults.max_total_bytes,
                ),
                max_age_ms: in_range(
                    self.retention.max_age_ms,
                    RETENTION_AGE_MS,
                    defaults.max_age_ms,
                ),
            },
            raw_limits: self.raw_limits.sanitised(),
            ..self
        }
    }
}

/// Deserialises and then sanitises, so every load path gets valid limits.
pub fn deserialize_sanitised<'de, D>(deserializer: D) -> Result<RecordingSettings, D::Error>
where
    D: Deserializer<'de>,
{
    RecordingSettings::deserialize(deserializer).map(RecordingSettings::sanitised)
}

fn in_range(value: u64, (min, max): (u64, u64), default: u64) -> u64 {
    if (min..=max).contains(&value) {
        value
    } else {
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_switches_are_off_by_default() {
        let settings = RecordingSettings::default();
        assert!(!settings.enabled);
        assert!(!settings.raw_frames);
        assert_eq!(settings.retention, RetentionLimits::default());
        assert_eq!(
            settings.raw_limits.max_total_bytes,
            raw_frames::Limits::default().max_total_bytes
        );
    }

    #[test]
    fn empty_object_loads_defaults() {
        let settings: RecordingSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, RecordingSettings::default());
    }

    #[test]
    fn zero_and_absurd_limits_fall_back_to_defaults() {
        let json = r#"{
            "enabled": true,
            "retention": { "max_total_bytes": 0, "max_age_ms": 1 },
            "raw_limits": {
                "max_file_bytes": 0,
                "max_total_bytes": 18446744073709551615,
                "max_age_secs": 0
            }
        }"#;
        let settings: RecordingSettings = serde_json::from_str::<RecordingSettings>(json)
            .unwrap()
            .sanitised();
        assert!(settings.enabled);
        assert_eq!(settings.retention, RetentionLimits::default());
        assert_eq!(settings.raw_limits, RawFrameLimits::default());
    }

    #[test]
    fn plausible_limits_are_kept() {
        let settings = RecordingSettings {
            retention: RetentionLimits {
                max_total_bytes: 5 * GIB,
                max_age_ms: 7 * 24 * HOUR_MS,
            },
            raw_limits: RawFrameLimits {
                max_file_bytes: 8 * MIB,
                max_total_bytes: 512 * MIB,
                max_age_secs: 3 * DAY_SECS,
            },
            ..RecordingSettings::default()
        };
        assert_eq!(settings.sanitised(), settings);
    }

    #[test]
    fn deserialize_path_sanitises() {
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(deserialize_with = "deserialize_sanitised")]
            recording: RecordingSettings,
        }
        let wrapper: Wrapper =
            serde_json::from_str(r#"{"recording":{"retention":{"max_total_bytes":0}}}"#).unwrap();
        assert_eq!(wrapper.recording.retention, RetentionLimits::default());
    }

    #[test]
    fn raw_limits_convert_to_capture_limits() {
        let limits = RawFrameLimits {
            max_file_bytes: 8 * MIB,
            max_total_bytes: 256 * MIB,
            max_age_secs: 3600,
        }
        .to_limits();
        assert_eq!(limits.max_file_bytes, 8 * MIB);
        assert_eq!(limits.max_total_bytes, 256 * MIB);
        assert_eq!(limits.max_age, Duration::from_secs(3600));
    }
}
