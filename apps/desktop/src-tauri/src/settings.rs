//! Atomic `settings.json` persistence and multi-monitor clamped window restoration
//! (docs/06-Detailed-Design.md § 8.1).
//!
//! Security invariant: `settings.json` NEVER stores room keys, chat history, or other peers'
//! nicknames.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use ll_proto::{
    ErrorCode, LlError, LocalSettings, QualityPresetId, ThemeMode, UpdateChannel,
    WindowBoundsSetting,
};
use serde::{Deserialize, Serialize};

const MAX_NICKNAME_CHARS: usize = 24;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialAudioSettings {
    pub preferred_input_id: Option<Option<String>>,
    pub preferred_output_id: Option<Option<String>>,
    pub default_share_preset: Option<QualityPresetId>,
    pub voice_processing: Option<PartialVoiceProcessingSettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialVoiceProcessingSettings {
    pub echo_cancellation: Option<bool>,
    pub noise_suppression: Option<bool>,
    pub automatic_gain: Option<bool>,
    pub input_gain_percent: Option<u16>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialAdvancedSettings {
    pub custom_signaling_url: Option<Option<String>>,
    pub custom_turn_urls: Option<Vec<String>>,
    pub video_encoder: Option<ll_proto::VideoEncoderPreference>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialUpdaterSettings {
    pub channel: Option<UpdateChannel>,
    pub skipped_version: Option<Option<String>>,
    pub snooze_until_ms: Option<u64>,
}

/// Partial update payload matching `settings_update(Partial<LocalSettings>)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialLocalSettings {
    pub theme: Option<ThemeMode>,
    pub self_nickname: Option<String>,
    pub window_bounds: Option<Option<WindowBoundsSetting>>,
    pub audio: Option<PartialAudioSettings>,
    pub advanced: Option<PartialAdvancedSettings>,
    pub updater: Option<PartialUpdaterSettings>,
}

/// Online monitor work area used to validate and clamp restored window geometry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorWorkArea {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl MonitorWorkArea {
    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        let right = self.x.saturating_add(self.width as i32);
        let bottom = self.y.saturating_add(self.height as i32);
        px >= self.x && px < right && py >= self.y && py < bottom
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoredWindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub monitor_name: String,
}

/// Loads `settings.json`, falling back cleanly to `LocalSettings::default()` if absent or corrupt.
pub fn load_settings(path: &Path) -> LocalSettings {
    let Ok(raw) = fs::read_to_string(path) else {
        return LocalSettings::default();
    };
    let Ok(mut parsed) = serde_json::from_str::<LocalSettings>(&raw) else {
        return LocalSettings::default();
    };
    sanitize_settings(&mut parsed);
    parsed
}

/// Atomically persists `settings.json` by writing `<path>.tmp`, flushing + `sync_all`, then rename.
pub fn save_settings_atomic(path: &Path, settings: &LocalSettings) -> Result<(), LlError> {
    let mut clean = settings.clone();
    sanitize_settings(&mut clean);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("create settings dir: {e}"))
        })?;
    }

    let tmp_path = path.with_extension("json.tmp");
    let serialized = serde_json::to_vec_pretty(&clean).map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("serialize settings: {e}"))
    })?;

    let mut file = File::create(&tmp_path).map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("create settings tmp: {e}"))
    })?;
    file.write_all(&serialized).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        LlError::with_detail(ErrorCode::Internal, format!("write settings tmp: {e}"))
    })?;
    file.flush().map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        LlError::with_detail(ErrorCode::Internal, format!("flush settings tmp: {e}"))
    })?;
    file.sync_all().map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        LlError::with_detail(ErrorCode::Internal, format!("sync settings tmp: {e}"))
    })?;
    drop(file);

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        LlError::with_detail(ErrorCode::Internal, format!("atomic rename settings: {e}"))
    })?;

    Ok(())
}

pub fn apply_partial_settings(target: &mut LocalSettings, patch: PartialLocalSettings) {
    if let Some(theme) = patch.theme {
        target.theme = theme;
    }
    if let Some(nick) = patch.self_nickname {
        target.self_nickname = nick;
    }
    if let Some(bounds) = patch.window_bounds {
        target.window_bounds = bounds;
    }
    if let Some(audio) = patch.audio {
        if let Some(input) = audio.preferred_input_id {
            target.audio.preferred_input_id = input;
        }
        if let Some(output) = audio.preferred_output_id {
            target.audio.preferred_output_id = output;
        }
        if let Some(preset) = audio.default_share_preset {
            target.audio.default_share_preset = preset;
        }
        if let Some(voice) = audio.voice_processing {
            let current = &mut target.audio.voice_processing;
            if let Some(value) = voice.echo_cancellation {
                current.echo_cancellation = value;
            }
            if let Some(value) = voice.noise_suppression {
                current.noise_suppression = value;
            }
            if let Some(value) = voice.automatic_gain {
                current.automatic_gain = value;
            }
            if let Some(value) = voice.input_gain_percent {
                current.input_gain_percent = value;
            }
        }
    }
    if let Some(adv) = patch.advanced {
        if let Some(sig) = adv.custom_signaling_url {
            target.advanced.custom_signaling_url = sig;
        }
        if let Some(turns) = adv.custom_turn_urls {
            target.advanced.custom_turn_urls = turns;
        }
        if let Some(encoder) = adv.video_encoder {
            target.advanced.video_encoder = encoder;
        }
    }
    if let Some(upd) = patch.updater {
        if let Some(ch) = upd.channel {
            target.updater.channel = ch;
        }
        if let Some(skip) = upd.skipped_version {
            target.updater.skipped_version = skip;
        }
        if let Some(snooze) = upd.snooze_until_ms {
            target.updater.snooze_until_ms = snooze;
        }
    }
    sanitize_settings(target);
}

fn sanitize_settings(settings: &mut LocalSettings) {
    settings.schema_version = 1;
    settings.audio.voice_processing.input_gain_percent =
        settings.audio.voice_processing.input_gain_percent.min(200);
    let trimmed = settings.self_nickname.trim();
    settings.self_nickname = trimmed.chars().take(MAX_NICKNAME_CHARS).collect();
    if let Some(ref mut url) = settings.advanced.custom_signaling_url {
        let t = url.trim().to_owned();
        if t.is_empty() {
            settings.advanced.custom_signaling_url = None;
        } else {
            *url = t;
        }
    }
    settings
        .advanced
        .custom_turn_urls
        .retain(|u| !u.trim().is_empty());
}

/// Do not overwrite saved `windowBounds` while minimized, maximized, or fullscreen.
pub fn should_persist_window_bounds(
    is_minimized: bool,
    is_maximized: bool,
    is_fullscreen: bool,
) -> bool {
    !(is_minimized || is_maximized || is_fullscreen)
}

/// Resolves safe restored window bounds across current online monitors:
/// - Checks whether the saved window center falls inside any online monitor work area.
/// - If yes, clamps dimensions via [`WindowBoundsSetting::clamp_to_work_area`] and keeps it in-bounds.
/// - If no (e.g., unplugged external display), clamps dimensions against the primary monitor work area
///   and centers it cleanly.
pub fn resolve_restored_window_bounds(
    saved: Option<&WindowBoundsSetting>,
    monitors: &[MonitorWorkArea],
) -> Option<RestoredWindowBounds> {
    let saved = saved?;
    let primary = monitors.first()?;

    let center_x = saved.x.saturating_add((saved.width / 2) as i32);
    let center_y = saved.y.saturating_add((saved.height / 2) as i32);

    if let Some(target) = monitors
        .iter()
        .find(|m| m.contains_point(center_x, center_y))
    {
        let (w, h) = WindowBoundsSetting::clamp_to_work_area(
            saved.width,
            saved.height,
            target.width,
            target.height,
        );
        let max_x = target
            .x
            .saturating_add(target.width.saturating_sub(w) as i32);
        let max_y = target
            .y
            .saturating_add(target.height.saturating_sub(h) as i32);
        let x = saved.x.clamp(target.x, max_x);
        let y = saved.y.clamp(target.y, max_y);
        Some(RestoredWindowBounds {
            x,
            y,
            width: w,
            height: h,
            monitor_name: target.name.clone(),
        })
    } else {
        let (w, h) = WindowBoundsSetting::clamp_to_work_area(
            saved.width,
            saved.height,
            primary.width,
            primary.height,
        );
        let x = primary
            .x
            .saturating_add((primary.width.saturating_sub(w) / 2) as i32);
        let y = primary
            .y
            .saturating_add((primary.height.saturating_sub(h) / 2) as i32);
        Some(RestoredWindowBounds {
            x,
            y,
            width: w,
            height: h,
            monitor_name: primary.name.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_settings_path(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("ll-settings-test-{tag}-{nanos}"))
            .join("settings.json")
    }

    #[test]
    fn atomic_save_load_and_partial_update() {
        let path = tmp_settings_path("atomic");
        let mut settings = load_settings(&path);
        assert_eq!(settings.schema_version, 1);
        assert_eq!(settings.theme, ThemeMode::System);

        apply_partial_settings(
            &mut settings,
            PartialLocalSettings {
                theme: Some(ThemeMode::Dark),
                self_nickname: Some("  测试昵称  ".into()),
                updater: Some(PartialUpdaterSettings {
                    channel: Some(UpdateChannel::Beta),
                    skipped_version: Some(Some("1.0.1".into())),
                    snooze_until_ms: Some(123456),
                }),
                ..Default::default()
            },
        );

        save_settings_atomic(&path, &settings).unwrap();
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());

        let reloaded = load_settings(&path);
        assert_eq!(reloaded.theme, ThemeMode::Dark);
        assert_eq!(reloaded.self_nickname, "测试昵称");
        assert_eq!(reloaded.updater.channel, UpdateChannel::Beta);
        assert_eq!(reloaded.updater.skipped_version.as_deref(), Some("1.0.1"));
        assert_eq!(reloaded.updater.snooze_until_ms, 123456);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn legacy_audio_preferences_and_voice_processing_patch_roundtrip() {
        let path = tmp_settings_path("voice");
        let mut legacy = serde_json::to_value(LocalSettings::default()).unwrap();
        let audio = legacy["audio"].as_object_mut().unwrap();
        audio.remove("voiceProcessing");
        audio.insert("preferredInputId".into(), serde_json::json!("selected-mic"));
        audio.insert(
            "preferredOutputId".into(),
            serde_json::json!("selected-speaker"),
        );
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let mut loaded = load_settings(&path);
        assert_eq!(
            loaded.audio.preferred_input_id.as_deref(),
            Some("selected-mic")
        );
        assert_eq!(
            loaded.audio.preferred_output_id.as_deref(),
            Some("selected-speaker")
        );
        assert_eq!(
            loaded.audio.voice_processing,
            ll_proto::VoiceProcessingSettings::default()
        );

        let patch: PartialLocalSettings = serde_json::from_value(serde_json::json!({
            "audio": {"voiceProcessing": {"echoCancellation": false,
                "noiseSuppression": true, "automaticGain": false, "inputGainPercent": 350}}
        }))
        .unwrap();
        let share_preset = loaded.audio.default_share_preset;
        apply_partial_settings(&mut loaded, patch);
        assert_eq!(
            loaded.audio.voice_processing,
            ll_proto::VoiceProcessingSettings {
                echo_cancellation: false,
                noise_suppression: true,
                automatic_gain: false,
                input_gain_percent: 200,
            }
        );
        assert_eq!(loaded.audio.default_share_preset, share_preset);
        assert_eq!(
            loaded.audio.preferred_input_id.as_deref(),
            Some("selected-mic")
        );
        assert_eq!(
            loaded.audio.preferred_output_id.as_deref(),
            Some("selected-speaker")
        );
        let partial = serde_json::from_value(
            serde_json::json!({"audio":{"voiceProcessing":{"noiseSuppression":false}}}),
        )
        .unwrap();
        apply_partial_settings(&mut loaded, partial);
        assert_eq!(
            loaded.audio.voice_processing,
            ll_proto::VoiceProcessingSettings {
                echo_cancellation: false,
                noise_suppression: false,
                automatic_gain: false,
                input_gain_percent: 200,
            }
        );
        save_settings_atomic(&path, &loaded).unwrap();
        assert_eq!(load_settings(&path), loaded);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn window_restore_clamps_and_centers_when_secondary_unplugged() {
        let primary = MonitorWorkArea {
            name: "DISPLAY1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1040,
        };
        // Previously on an unplugged left monitor with oversized 4K dimensions
        let saved_unplugged = WindowBoundsSetting {
            x: -2560,
            y: 100,
            width: 2400,
            height: 1400,
            monitor_name: "DISPLAY2".into(),
        };
        let restored =
            resolve_restored_window_bounds(Some(&saved_unplugged), std::slice::from_ref(&primary))
                .expect("restored");
        assert_eq!(restored.width, 1920);
        assert_eq!(restored.height, 1040);
        assert_eq!(restored.x, 0);
        assert_eq!(restored.y, 0);
        assert_eq!(restored.monitor_name, "DISPLAY1");

        // Tiny laptop screen (<960x640) clamps to work area instead of overflowing
        let tiny = MonitorWorkArea {
            name: "SMALL".into(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        let saved_norm = WindowBoundsSetting {
            x: 100,
            y: 100,
            width: 1280,
            height: 800,
            monitor_name: "SMALL".into(),
        };
        let restored_tiny = resolve_restored_window_bounds(Some(&saved_norm), &[tiny]).unwrap();
        assert_eq!(restored_tiny.width, 800);
        assert_eq!(restored_tiny.height, 600);
        assert_eq!(restored_tiny.x, 0);
        assert_eq!(restored_tiny.y, 0);

        // Maximized/minimized/fullscreen must never overwrite windowBounds
        assert!(should_persist_window_bounds(false, false, false));
        assert!(!should_persist_window_bounds(true, false, false));
        assert!(!should_persist_window_bounds(false, true, false));
        assert!(!should_persist_window_bounds(false, false, true));
    }
}
