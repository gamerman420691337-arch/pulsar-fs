//! Ephemeral, host-owned Desktop player controls; no project mutation or model actions.
use crate::*;

pub const DESKTOP_SYNC_OFFSET_LIMIT_MS: i16 = 2_000;

/// A Handy connection key. Debug output is redacted so it never reaches logs.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HandyConnectionKey(String);

impl HandyConnectionKey {
    pub fn new(key: &str) -> Result<Self, ProtocolError> {
        let key = key.trim();
        if key.is_empty() || key.len() > 64 || !key.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(ProtocolError::invalid(
                "The Handy connection key should be letters and numbers, as shown in the Handy app",
            ));
        }
        Ok(Self(key.to_string()))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for HandyConnectionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HandyConnectionKey(redacted)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClimaxMotion {
    /// The whole stroke, at a constant speed.
    Full,
    /// Short strokes at the top.
    Short,
    /// The whole stroke, rising from half speed to full speed over 30 seconds.
    Build,
}

/// Motion that replaces the script while the climax button is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClimaxPreset {
    /// Up-and-down strokes per minute (30–240), still bounded by the speed cap.
    pub strokes_per_min: u16,
    pub motion: ClimaxMotion,
}

impl Default for ClimaxPreset {
    fn default() -> Self {
        Self {
            strokes_per_min: 120,
            motion: ClimaxMotion::Full,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopRange {
    pub start_ms: u64,
    /// `None` loops at the end of the video.
    pub end_ms: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum DesktopPlaybackAction {
    /// Use this Handy connection key for later Arm requests (instead of the environment).
    SetHandyConnection {
        connection_key: HandyConnectionKey,
    },
    /// Device stroke length in percent (10–100). Applied by the Handy firmware at once,
    /// so it works as an instant intensity/speed control during playback.
    SetStroke {
        percent: u8,
    },
    /// Change speed and stroke range while enabled or playing.
    SetLimits {
        max_speed: u16,
        min_pct: u8,
        max_pct: u8,
    },
    /// Repeat the video or a section of it; `None` turns looping off.
    SetLoop {
        range: Option<LoopRange>,
    },
    /// Replace the script with a preset motion; `None` returns to the script.
    SetClimax {
        preset: Option<ClimaxPreset>,
    },
    /// Turn every position sent to the device upside down (0 becomes 100), for a
    /// script made the other way up. Stays on across videos until turned off.
    SetInvert {
        on: bool,
    },
    Open {
        video: PathBuf,
        script: PathBuf,
    },
    OpenMedia {
        video: PathBuf,
    },
    /// Host-owned playback of the exact bytes identified during media review.
    OpenReviewedMedia {
        video: PathBuf,
        sha256: String,
    },
    PrepareMediaReview {
        video: PathBuf,
        consent: PathBuf,
    },
    ConfirmMediaReview {
        review: EffectReview,
    },
    Arm {
        enabled: bool,
        max_speed: u16,
        min_pct: u8,
        max_pct: u8,
    },
    ArmAssistant {
        project: ProjectId,
        consent: PathBuf,
        max_speed: u16,
        min_pct: u8,
        max_pct: u8,
        sync_offset_ms: i16,
    },
    AssistantPlay {
        grant: SessionId,
        project: ProjectId,
        consent: PathBuf,
    },
    Play {
        /// Negative advances the Handy; positive delays it.
        #[serde(default, skip_serializing_if = "is_zero_offset")]
        sync_offset_ms: i16,
    },
    Pause,
    PausePresentation,
    Seek {
        position_ms: u64,
    },
    Stop,
    Status,
    Close,
}

fn is_zero_offset(offset: &i16) -> bool {
    *offset == 0
}

fn validate_local_path(path: &std::path::Path) -> Result<(), ProtocolError> {
    if !path.is_absolute() || path.as_os_str().len() > 4096 {
        return Err(ProtocolError::invalid(
            "player needs bounded absolute local paths",
        ));
    }
    Ok(())
}

impl DesktopPlaybackAction {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        match self {
            Self::Open { video, script } => {
                validate_local_path(video)?;
                validate_local_path(script)?;
            }
            Self::OpenMedia { video } => validate_local_path(video)?,
            Self::OpenReviewedMedia { video, sha256 } => {
                validate_local_path(video)?;
                if sha256.len() != 64
                    || !sha256
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                {
                    return Err(ProtocolError::invalid(
                        "reviewed video needs a lowercase SHA-256 digest",
                    ));
                }
            }
            Self::PrepareMediaReview { video, consent } => {
                validate_local_path(video)?;
                validate_local_path(consent)?;
            }
            Self::AssistantPlay { consent, .. } => validate_local_path(consent)?,
            Self::ArmAssistant {
                consent,
                max_speed,
                min_pct,
                max_pct,
                sync_offset_ms,
                ..
            } => {
                validate_local_path(consent)?;
                Self::Arm {
                    enabled: true,
                    max_speed: *max_speed,
                    min_pct: *min_pct,
                    max_pct: *max_pct,
                }
                .validate()?;
                Self::Play {
                    sync_offset_ms: *sync_offset_ms,
                }
                .validate()?;
            }
            Self::Arm {
                enabled: true,
                max_speed,
                min_pct,
                max_pct,
            } => {
                if !(1..=400).contains(max_speed)
                    || min_pct >= max_pct
                    || *max_pct > 100
                {
                    return Err(ProtocolError::invalid(
                        "Speed must be between 1 and 400, and the stroke range must go from low to high",
                    ));
                }
            }
            Self::Seek { position_ms } if *position_ms > 86_400_000 => {
                return Err(ProtocolError::invalid("player seek exceeds 24 hours"));
            }
            Self::Play { sync_offset_ms }
                if sync_offset_ms.unsigned_abs() > DESKTOP_SYNC_OFFSET_LIMIT_MS as u16 =>
            {
                return Err(ProtocolError::invalid(
                    "player sync offset must be within ±2000 ms",
                ));
            }
            Self::SetLimits {
                max_speed,
                min_pct,
                max_pct,
            } => {
                Self::Arm {
                    enabled: true,
                    max_speed: *max_speed,
                    min_pct: *min_pct,
                    max_pct: *max_pct,
                }
                .validate()?;
            }
            Self::SetStroke { percent } if !(10..=100).contains(percent) => {
                return Err(ProtocolError::invalid("stroke must be between 10% and 100%"));
            }
            Self::SetLoop { range: Some(range) }
                if range.start_ms > 86_400_000
                    || range
                        .end_ms
                        .is_some_and(|end| end > 86_400_000 || end < range.start_ms + 1_000) =>
            {
                return Err(ProtocolError::invalid(
                    "A loop section must be at least 1 second long",
                ));
            }
            Self::SetClimax {
                preset: Some(preset),
            } if !(30..=240).contains(&preset.strokes_per_min) => {
                return Err(ProtocolError::invalid(
                    "Climax speed must be between 30 and 240 strokes per minute",
                ));
            }
            Self::SetHandyConnection { connection_key } => {
                HandyConnectionKey::new(connection_key.expose())?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopMediaReview {
    pub review: EffectReview,
    pub consent_path: PathBuf,
    pub video_name: String,
    pub sha256: String,
    pub byte_len: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopPlaybackStatus {
    pub loaded: bool,
    pub armed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limits_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_grant: Option<SessionId>,
    pub playing: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub presentation_playing: bool,
    pub connected: bool,
    pub busy: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub expires_in_ms: u64,
    pub message: String,
    pub video_name: String,
    pub script_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_range: Option<LoopRange>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub climax: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inverted: bool,
    /// The Handy is on Bluetooth; otherwise a connected one goes through the cloud.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bluetooth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_review: Option<DesktopMediaReview>,
}

pub(crate) fn validate_request(request: &Request) -> Result<(), ProtocolError> {
    if let Command::DesktopPlayback {
        action,
        owner_proof,
    } = &request.command
    {
        if request.project.is_some() || request.expected_revision.is_some() {
            return Err(ProtocolError::invalid(
                "Desktop player is not project-scoped",
            ));
        }
        bounded_text(owner_proof, 64, "host-local player owner capability")?;
        action.validate()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn video_only_open_rejects_urls_and_script_arguments() {
        let url = DesktopPlaybackAction::OpenMedia {
            video: "https://example.test/video.mp4".into(),
        };
        assert!(url.validate().is_err());
        assert!(
            serde_json::from_value::<DesktopPlaybackAction>(serde_json::json!({
                "action": "open_media", "video": "video.mp4", "script": "video.funscript"
            }))
            .is_err()
        );
    }

    #[test]
    fn play_offset_is_signed_bounded_and_defaults_to_zero_on_the_wire() {
        let old_play = serde_json::json!({"action": "play"});
        let decoded: DesktopPlaybackAction = serde_json::from_value(old_play.clone()).unwrap();
        assert!(matches!(
            decoded,
            DesktopPlaybackAction::Play { sync_offset_ms: 0 }
        ));
        assert_eq!(serde_json::to_value(decoded).unwrap(), old_play);
        for sync_offset_ms in [-2_000, 2_000] {
            assert!(DesktopPlaybackAction::Play { sync_offset_ms }
                .validate()
                .is_ok());
        }
        for sync_offset_ms in [-2_001, 2_001, i16::MIN] {
            assert!(DesktopPlaybackAction::Play { sync_offset_ms }
                .validate()
                .is_err());
        }
    }

    #[test]
    fn limits_and_paths_are_checked_without_effects() {
        assert!(DesktopPlaybackAction::Arm {
            enabled: true,
            max_speed: 150,
            min_pct: 35,
            max_pct: 65
        }
        .validate()
        .is_ok());
        assert!(DesktopPlaybackAction::Arm {
            enabled: true,
            max_speed: 401,
            min_pct: 0,
            max_pct: 100
        }
        .validate()
        .is_err());
        assert!(DesktopPlaybackAction::Open {
            video: "relative.mp4".into(),
            script: "relative.funscript".into()
        }
        .validate()
        .is_err());
        assert!(DesktopPlaybackAction::Seek {
            position_ms: 86_400_001
        }
        .validate()
        .is_err());
    }
}
