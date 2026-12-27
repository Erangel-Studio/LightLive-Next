//! All Tauri v2 IPC commands frozen in `docs/06-Detailed-Design.md § 6.3`.
//!
//! Business logic is exposed via `*_impl` functions operating on `&AppRuntime` so it can be
//! verified directly in headless unit tests, while `#[tauri::command]` wrappers emit
//! `ll://state_snapshot` after state transitions.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use ll_crypto::{derive_room_keys, generate_random_room_key, validate_room_key};
use ll_media::{
    connect_and_drive_signaling, connect_and_drive_signaling_with_resume, SignalingConnectParams,
    SignalingEvent,
};
use ll_proto::ports::{AudioDeviceList, CaptureSourceInfo};
use ll_proto::{
    AppUiSnapshot, ControlCoordState, ControlCoordStatus, ControlScopeMask, ControlViewMode,
    CtrlReliableMsg, ErrorCode, LlError, LocalSettings, MediaEnginePort, MicPermState,
    PeerCapabilities, PeerId, PeerSummary, PendingControlRequest, PendingSwapState, Platform,
    QualityPresetId, RoomCoordSnapshot, RoomPhase, ShareCoordState, ShareCoordStatus, ShareEpoch,
    ShareSourceKind, ThemeMode, UpdateChannel, UpdateManifest, UpdaterStatusKind,
    WindowBoundsSetting, REQUEST_TTL_MS, SCOPE_KM, SCOPE_NONE,
};
use ll_room::{ChatStore, RevokeReason};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::ipc::{Channel, Response};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::protocols::platform_img_base_url;
use crate::settings::{
    apply_partial_settings, save_settings_atomic, PartialAdvancedSettings, PartialAudioSettings,
    PartialLocalSettings, PartialUpdaterSettings,
};
use crate::wiring::{os_version_string, AppRuntime};

pub const EVENT_STATE_SNAPSHOT: &str = "ll://state_snapshot";

fn emit_snapshot(app: &AppHandle, snapshot: &AppUiSnapshot) {
    let _ = app.emit(EVENT_STATE_SNAPSHOT, snapshot);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsStatus {
    pub mic: MicPermState,
    pub screen: MicPermState,
    pub accessibility: MicPermState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac_control_permissions: Option<MacControlPermissionDetails>,
    pub remote_control_ready: bool,
    pub remote_control_blocker: Option<ErrorCode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacControlPermissionDetails {
    pub ax_trusted: bool,
    pub post_event_allowed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapPayload {
    pub version: String,
    pub platform: Platform,
    pub os_version: String,
    pub settings: LocalSettings,
    pub permissions: PermissionsStatus,
    pub ui_snapshot: AppUiSnapshot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomLeaveResult {
    pub ui_snapshot: AppUiSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevealKeyResult {
    pub raw_key: String,
    pub expires_in_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagExportResult {
    pub json: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_path: Option<String>,
}

// ============================================================================
// 1. Bootstrap & Settings
// ============================================================================

pub async fn perm_check_all_impl(runtime: &AppRuntime) -> PermissionsStatus {
    use ll_audio::AudioOsBackend;
    // Permission checking must not enumerate devices, scan running applications,
    // start a stream, or invoke an OS prompt. Query the native backend directly.
    let mic = if let Some(native) = &runtime.native_audio {
        native.backend().mic_permission_state()
    } else {
        runtime
            .audio
            .list_devices()
            .await
            .map(|d| d.perm_state)
            .unwrap_or(MicPermState::Unknown)
    };
    let screen = runtime
        .real_capture
        .as_ref()
        .map(|capture| {
            if capture.has_screen_capture_permission() {
                MicPermState::Granted
            } else {
                MicPermState::Denied
            }
        })
        .unwrap_or(MicPermState::Unknown);
    #[cfg(target_os = "macos")]
    let mac_control_permissions = runtime.real_media.as_ref().map(|_| {
        let status = ll_input::mac_inject::mac_control_permission_status();
        MacControlPermissionDetails {
            ax_trusted: status.ax_trusted,
            post_event_allowed: status.post_event_allowed,
        }
    });
    #[cfg(not(target_os = "macos"))]
    let mac_control_permissions: Option<MacControlPermissionDetails> = None;
    let accessibility = match &mac_control_permissions {
        Some(status) if status.ax_trusted && status.post_event_allowed => MicPermState::Granted,
        Some(_) => MicPermState::Denied,
        None => MicPermState::Unknown,
    };
    if let Ok(mut session) = runtime.session.write() {
        session.local_voice.mic_perm = mic;
    }
    let mut remote_control_blocker = runtime.host_control_blocker();
    // Never publish ready if the sampled process permissions already failed,
    // even if the second native gate observed a change during the check.
    if remote_control_blocker.is_none() && accessibility == MicPermState::Denied {
        remote_control_blocker = Some(ErrorCode::CtrlAccessibilityDenied);
    }
    PermissionsStatus {
        mic,
        screen,
        accessibility,
        mac_control_permissions,
        remote_control_ready: remote_control_blocker.is_none(),
        remote_control_blocker,
    }
}

pub async fn app_get_bootstrap_impl(runtime: &AppRuntime) -> BootstrapPayload {
    let settings = runtime
        .settings
        .read()
        .map(|s| s.clone())
        .unwrap_or_default();
    let permissions = perm_check_all_impl(runtime).await;
    let ui_snapshot = runtime.ui_snapshot();
    BootstrapPayload {
        version: runtime.app_version.clone(),
        platform: AppRuntime::current_platform(),
        os_version: os_version_string(),
        settings,
        permissions,
        ui_snapshot,
    }
}

#[tauri::command]
pub async fn app_get_bootstrap(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<BootstrapPayload, LlError> {
    Ok(app_get_bootstrap_impl(&runtime).await)
}

pub fn settings_update_impl(
    runtime: &AppRuntime,
    patch: PartialLocalSettings,
) -> Result<LocalSettings, LlError> {
    let updated = {
        let mut guard = runtime
            .settings
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let mut next = guard.clone();
        apply_partial_settings(&mut next, patch);
        save_settings_atomic(&runtime.settings_path, &next)?;
        *guard = next.clone();
        next
    };
    if let Some(r2) = &runtime.r2_updater {
        r2.update_policy(
            updated.updater.skipped_version.clone(),
            updated.updater.snooze_until_ms,
        );
    }
    runtime
        .media
        .set_video_encoder_preference(updated.advanced.video_encoder);
    Ok(updated)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn settings_update(
    runtime: State<'_, Arc<AppRuntime>>,
    patch: Option<PartialLocalSettings>,
    theme: Option<ThemeMode>,
    self_nickname: Option<String>,
    window_bounds: Option<Option<WindowBoundsSetting>>,
    audio: Option<PartialAudioSettings>,
    advanced: Option<PartialAdvancedSettings>,
    updater: Option<PartialUpdaterSettings>,
) -> Result<LocalSettings, LlError> {
    let merged = match patch {
        Some(p) => p,
        None => PartialLocalSettings {
            theme,
            self_nickname,
            window_bounds,
            audio,
            advanced,
            updater,
        },
    };
    settings_update_impl(&runtime, merged)
}

#[tauri::command]
pub async fn window_set_fullscreen(app: AppHandle, enabled: bool) -> Result<bool, LlError> {
    let win = app
        .get_webview_window("main")
        .ok_or_else(|| LlError::with_detail(ErrorCode::Internal, "main window not found"))?;
    win.set_fullscreen(enabled).map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("set_fullscreen failed: {e}"))
    })?;
    let actual = win.is_fullscreen().map_err(|e| {
        LlError::with_detail(ErrorCode::Internal, format!("fullscreen query failed: {e}"))
    })?;
    let _ = app.emit("ll://window_fullscreen", actual);
    Ok(actual)
}

// ============================================================================
// 2. Room & Key Management
// ============================================================================

#[tauri::command]
pub fn room_generate_key() -> String {
    generate_random_room_key()
}

pub async fn room_join_impl(
    runtime: &AppRuntime,
    raw_key: String,
    nickname: Option<String>,
) -> Result<AppUiSnapshot, LlError> {
    let effective_key = if raw_key.trim().is_empty() {
        generate_random_room_key()
    } else {
        raw_key
    };
    let validated = validate_room_key(&effective_key)?;
    let key_for_kdf = (*validated).clone();

    let derived = tokio::task::spawn_blocking(move || derive_room_keys(&key_for_kdf))
        .await
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("kdf join: {e}")))??;

    let nonce = runtime.rotate_nonce();
    let img_base_url = platform_img_base_url(&nonce);

    let effective_nick = nickname
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .or_else(|| {
            runtime
                .settings
                .read()
                .ok()
                .map(|s| s.self_nickname.clone())
                .filter(|n| !n.is_empty())
        })
        .unwrap_or_else(|| "成员 A".to_owned());

    let self_peer_id = format!("peer-{}", &Uuid::now_v7().simple().to_string()[..8]);
    let now_ms = AppRuntime::now_ms();

    {
        let mut key_slot = runtime
            .raw_room_key
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        *key_slot = Some(validated);
    }
    {
        let mut rid_slot = runtime
            .derived_room_id
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        *rid_slot = Some(derived.room_id);
    }

    let snapshot = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let hotkey = sess.guard.host_hotkey_registered;
        sess.guard = ll_room::RemoteGuard::default();
        sess.guard.set_hotkey_registered(hotkey);
        sess.begin_join("••••-••••".to_owned(), img_base_url);

        let coord = RoomCoordSnapshot {
            proto_version: 1,
            state_epoch: 1,
            coordinator_peer_id: self_peer_id.clone(),
            peers: vec![PeerSummary {
                peer_id: self_peer_id.clone(),
                avatar_slot: 0,
                nickname: effective_nick,
                platform: AppRuntime::current_platform(),
                capabilities: PeerCapabilities {
                    can_share_audio: true,
                    can_be_controlled_km: true,
                    can_be_controlled_gamepad: false,
                    can_decode_hevc: true,
                    app_version: runtime.app_version.clone(),
                },
                voice_muted: true,
                joined_at_ms: now_ms,
            }],
            share: ShareCoordState::default(),
            control: ControlCoordState::default(),
        };
        sess.on_welcome(self_peer_id, coord);
        sess.ui_snapshot()
    };

    let _ = runtime.audio.set_muted(true).await;
    runtime.refresh_wake_lock();
    runtime.record_event("info", "room.joined", None);
    Ok(snapshot)
}

pub async fn room_join_live_impl(
    runtime: &Arc<AppRuntime>,
    raw_key: String,
    nickname: Option<String>,
) -> Result<AppUiSnapshot, LlError> {
    room_join_with_invite(runtime, raw_key, nickname, None).await
}

async fn room_join_with_invite(
    runtime: &Arc<AppRuntime>,
    raw_key: String,
    nickname: Option<String>,
    invite_code: Option<String>,
) -> Result<AppUiSnapshot, LlError> {
    if invite_code.is_some() && raw_key.trim().is_empty() {
        return Err(LlError::new(ErrorCode::KeyTooShort));
    }
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    if runtime.ui_snapshot().phase != RoomPhase::Lobby {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let expected = runtime.begin_room_operation();
    let mut generation = runtime.room_generation.subscribe();
    if *generation.borrow() != expected {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let result = tokio::select! {
        biased;
        _ = generation.changed() => Err(LlError::with_detail(ErrorCode::InvalidState, "join cancelled")),
        result = join_room_locked(runtime, raw_key, nickname, invite_code, expected) => result,
    };
    if result.is_err() {
        runtime.invalidate_room_operation();
        runtime.shutdown_room_locked().await;
        runtime.emit_current_snapshot();
    }
    result
}

async fn join_room_locked(
    runtime: &Arc<AppRuntime>,
    raw_key: String,
    nickname: Option<String>,
    invite_code: Option<String>,
    expected_generation: u64,
) -> Result<AppUiSnapshot, LlError> {
    let (Some(base_url), Some(real_media), Some(outbound_sig_rx)) = (
        runtime.effective_signaling_base_url(),
        runtime.real_media.clone(),
        runtime.outbound_signal_rx.clone(),
    ) else {
        return room_join_impl(runtime, raw_key, nickname).await;
    };

    let effective_key = if raw_key.trim().is_empty() {
        generate_random_room_key()
    } else {
        raw_key
    };
    let validated = validate_room_key(&effective_key)?;
    let key_for_kdf = (*validated).clone();

    let nonce = runtime.rotate_nonce();
    let img_base_url = platform_img_base_url(&nonce);

    let effective_nick = nickname
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .or_else(|| {
            runtime
                .settings
                .read()
                .ok()
                .map(|s| s.self_nickname.clone())
                .filter(|n| !n.is_empty())
        })
        .unwrap_or_else(|| "成员 A".to_owned());

    {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let hotkey = sess.guard.host_hotkey_registered;
        sess.guard = ll_room::RemoteGuard::default();
        sess.guard.set_hotkey_registered(hotkey);
        sess.begin_join("••••-••••".to_owned(), img_base_url);
    }
    runtime.emit_current_snapshot();

    let derived = tokio::task::spawn_blocking(move || derive_room_keys(&key_for_kdf))
        .await
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("kdf join: {e}")))??;
    // Tear down any prior signaling session cleanly before starting a new one.
    runtime.close_signaling();
    real_media.shutdown_all().await;

    let (sig_event_tx, mut sig_event_rx) = mpsc::unbounded_channel();
    let params = SignalingConnectParams {
        base_url,
        room_id: derived.room_id.clone(),
        room_auth_key: Arc::new(derived.room_auth_key),
        nickname: effective_nick,
        platform: AppRuntime::current_platform(),
        capabilities: PeerCapabilities {
            can_share_audio: true,
            // A peer advertises implemented protocol capability, not a
            // cached authorization. Native readiness and explicit consent
            // are still checked on every host grant/input.
            can_be_controlled_km: runtime.supports_native_control(),
            can_be_controlled_gamepad: false,
            can_decode_hevc: true,
            app_version: runtime.app_version.clone(),
        },
        invite_code,
    };

    let connect = connect_and_drive_signaling(
        params.clone(),
        real_media.clone(),
        outbound_sig_rx.clone(),
        sig_event_tx,
    );
    tokio::pin!(connect);
    let mut pending_events = std::collections::VecDeque::new();
    let joined = loop {
        tokio::select! {
            biased;
            result = &mut connect => break result,
            Some(event) = sig_event_rx.recv() => buffer_join_event(runtime, &mut pending_events, event),
        }
    };
    let handle = match joined {
        Ok(h) => Arc::new(h),
        Err(err) => {
            if let Ok(mut sess) = runtime.session.write() {
                let _ = sess.leave_room();
            }
            runtime.clear_nonce();
            runtime.emit_current_snapshot();
            return Err(err);
        }
    };

    {
        let mut key_slot = runtime
            .raw_room_key
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        *key_slot = Some(validated);
    }
    {
        let mut rid_slot = runtime
            .derived_room_id
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        *rid_slot = Some(derived.room_id);
    }
    {
        let mut sig_slot = runtime
            .signaling
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        *sig_slot = Some(Arc::clone(&handle));
    }

    let snapshot = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        sess.on_welcome(handle.self_peer_id.clone(), handle.initial_snapshot.clone());
        sess.ui_snapshot()
    };

    // A single generation-bound driver coordinates both automatic and manual reconnect.
    let rt_bg = Arc::clone(runtime);
    let mut generation = runtime.room_generation.subscribe();
    if *generation.borrow() != expected_generation {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let mut live_handle = handle.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = if let Some(event) = pending_events.pop_front() {
                if *generation.borrow() != expected_generation {
                    break;
                }
                event
            } else {
                tokio::select! {
                    biased;
                    _ = generation.changed() => break,
                    _ = rt_bg.room_reset.notified() => {
                        if !rt_bg.room_reset_matches(expected_generation) { continue; }
                        SignalingEvent::Disconnected { reason: "local reset".into() }
                    },
                    ev = sig_event_rx.recv() => ev.unwrap_or(SignalingEvent::Disconnected { reason: "driver ended".into() }),
                }
            };
            match event {
                SignalingEvent::StateSync { snapshot, reason } => {
                    let Some(cleanup) =
                        apply_room_state_sync(&rt_bg, expected_generation, *snapshot, &reason)
                    else {
                        break;
                    };
                    if let Some(token) = cleanup {
                        // State/ACK delivery must never wait for a capture operation which
                        // itself expects an ACK. Cut synchronously, then clean only the
                        // exact old pipeline under room_op.
                        let rt = Arc::clone(&rt_bg);
                        tauri::async_runtime::spawn(async move {
                            cleanup_revoked_share(&rt, token).await;
                        });
                    }
                }
                SignalingEvent::Disconnected { reason } => {
                    if rt_bg
                        .with_current_room_sync(expected_generation, || {
                            rt_bg.controller_focus.invalidate(false);
                            crate::v3::reset(&rt_bg);
                            rt_bg.reconnect_started(&reason);
                            {
                                if let Ok(mut sess) = rt_bg.session.write() {
                                    let releases = sess.on_network_reconnecting();
                                    let _ = crate::remote_safety::release_locked(
                                        &mut sess,
                                        rt_bg.input.as_ref(),
                                        &releases,
                                    );
                                }
                            }
                            rt_bg.cut_local_sender();
                            rt_bg.stop_live_mic();
                            rt_bg.emit_current_snapshot();
                        })
                        .is_none()
                    {
                        break;
                    }
                    let _operation = tokio::select! {
                        biased;
                        _ = generation.changed() => break,
                        guard = rt_bg.room_op.lock() => guard,
                    };
                    rt_bg.close_signaling();
                    rt_bg.stop_live_audio_io();
                    rt_bg.stop_local_share().await;
                    let _ = rt_bg.audio.set_muted(true).await;
                    rt_bg.mic_muted.store(true, Ordering::Release);
                    let _ = rt_bg.session.write().map(|mut sess| sess.set_muted(true));
                    rt_bg.media.shutdown_all().await;
                    rt_bg.refresh_wake_lock();
                    rt_bg.emit_current_snapshot();
                    for attempt in 0u32.. {
                        let delay =
                            std::time::Duration::from_secs((1u64 << attempt.min(4)).min(15));
                        tokio::select! {
                            biased;
                            _ = generation.changed() => return,
                            _ = tokio::time::sleep(delay) => {},
                        }
                        let (tx, rx) = mpsc::unbounded_channel();
                        if rt_bg
                            .with_current_room_sync(expected_generation, || {
                                rt_bg.reconnect_attempt_started()
                            })
                            .is_none()
                        {
                            return;
                        }
                        let result = tokio::select! {
                            biased;
                            _ = generation.changed() => return,
                            result = connect_and_drive_signaling_with_resume(
                                SignalingConnectParams { invite_code: None, ..params.clone() },
                                real_media.clone(), outbound_sig_rx.clone(), tx,
                                Some((&live_handle.self_peer_id, &live_handle.resume_token))
                            ) => result,
                        };
                        match result {
                            Ok(new_handle) => {
                                live_handle = Arc::new(new_handle);
                                if rt_bg
                                    .with_current_room_sync(expected_generation, || {
                                        if let Ok(mut sess) = rt_bg.session.write() {
                                            sess.self_peer_id =
                                                Some(live_handle.self_peer_id.clone());
                                            sess.on_network_reconnected(
                                                live_handle.initial_snapshot.clone(),
                                            );
                                        }
                                        if let Ok(mut slot) = rt_bg.signaling.write() {
                                            *slot = Some(live_handle.clone());
                                        }
                                        rt_bg.reconnect_succeeded();
                                    })
                                    .is_none()
                                {
                                    live_handle.close();
                                    return;
                                }
                                if let Err(err) = rt_bg.start_live_audio_io() {
                                    rt_bg.emit_custom_event("ll://signaling_error", err);
                                }
                                rt_bg.refresh_wake_lock();
                                rt_bg.emit_current_snapshot();
                                sig_event_rx = rx;
                                break;
                            }
                            Err(err) => {
                                if rt_bg
                                    .with_current_room_sync(expected_generation, || {
                                        rt_bg.reconnect_attempt_failed(err.code);
                                        rt_bg.emit_custom_event("ll://signaling_error", err);
                                    })
                                    .is_none()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
                other => {
                    if rt_bg
                        .with_current_room_sync(expected_generation, || {
                            emit_join_event(&rt_bg, other)
                        })
                        .is_none()
                    {
                        break;
                    }
                }
            }
        }
    });

    let _ = runtime.audio.set_muted(true).await;
    runtime.mic_muted.store(true, Ordering::Release);
    runtime.start_live_audio_io()?;
    runtime.refresh_wake_lock();
    eprintln!(
        "[LightLive] Joined room live as {} (peers={})",
        handle.self_peer_id,
        handle.initial_snapshot.peers.len()
    );
    runtime.record_event("info", "room.joined_live", None);
    Ok(snapshot)
}

/// Approval/error events are visible during connect; authoritative state and
/// disconnect must survive the welcome race and be processed by the room driver.
fn buffer_join_event(
    runtime: &AppRuntime,
    pending: &mut std::collections::VecDeque<SignalingEvent>,
    event: SignalingEvent,
) {
    match event {
        SignalingEvent::StateSync { .. } | SignalingEvent::Disconnected { .. } => {
            pending.push_back(event)
        }
        other => emit_join_event(runtime, other),
    }
}

fn apply_room_state_sync(
    runtime: &AppRuntime,
    generation: u64,
    snapshot: RoomCoordSnapshot,
    reason: &str,
) -> Option<Option<(u64, u64)>> {
    runtime.with_current_room_sync(generation, || {
        let previous = runtime.ui_snapshot();
        if reason == "peer_resumed" {
            crate::v3::reset(runtime);
        } else if reason == "peer_left" {
            if let Some(old) = &previous.coord {
                for p in &old.peers {
                    if !snapshot.peers.iter().any(|q| q.peer_id == p.peer_id) {
                        crate::v3::departed(runtime, &p.peer_id);
                    }
                }
            }
        }
        if let Some(old) = previous
            .coord
            .as_ref()
            .and_then(|c| c.share.sharer_peer_id.as_ref())
        {
            if snapshot.share.sharer_peer_id.as_ref() != Some(old) {
                runtime.clear_playout_for_peer(&format!("screen:{old}"));
            }
        }
        let cleanup = if previous.coord.as_ref().is_some_and(|c| {
            c.share.status == ShareCoordStatus::Active
                && c.share.sharer_peer_id == previous.self_peer_id
        }) && (snapshot.share.status != ShareCoordStatus::Active
            || snapshot.share.sharer_peer_id != previous.self_peer_id)
        {
            Some(runtime.cut_local_sender_for_cleanup())
        } else {
            None
        };
        runtime.apply_authoritative_snapshot(snapshot);
        runtime.refresh_wake_lock();
        runtime.record_event("info", &format!("room.sync.{reason}"), None);
        runtime.emit_current_snapshot();
        cleanup
    })
}

async fn cleanup_revoked_share(runtime: &AppRuntime, token: (u64, u64)) {
    let _operation = runtime.room_op.lock().await;
    if runtime.share_transition_current(token) {
        runtime.stop_local_share().await;
    }
}

fn emit_join_event(runtime: &AppRuntime, event: SignalingEvent) {
    match event {
        SignalingEvent::ServerError(err) => runtime.emit_custom_event("ll://signaling_error", err),
        SignalingEvent::InviteState(payload) => {
            runtime.emit_custom_event("ll://invite_state", payload)
        }
        SignalingEvent::EntryWaiting(payload) => {
            runtime.emit_custom_event("ll://entry_waiting", payload)
        }
        SignalingEvent::EntryRequest(payload) => {
            runtime.emit_custom_event("ll://entry_request", payload)
        }
        SignalingEvent::EntryRejected(payload) => {
            runtime.emit_custom_event("ll://entry_rejected", payload)
        }
        SignalingEvent::EntryResolved(payload) => {
            runtime.emit_custom_event("ll://entry_resolved", payload)
        }
        _ => {}
    }
}

#[tauri::command]
pub async fn room_join(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    raw_key: String,
    nickname: Option<String>,
    invite_code: Option<String>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = room_join_with_invite(&runtime, raw_key, nickname, invite_code).await?;
    emit_snapshot(&app, &runtime.ui_snapshot());
    Ok(snap)
}

pub async fn room_cancel_join_impl(runtime: &AppRuntime) -> AppUiSnapshot {
    runtime.shutdown_all().await;
    runtime.record_event("info", "room.join_cancelled", None);
    runtime.ui_snapshot()
}

#[tauri::command]
pub async fn room_cancel_join(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = room_cancel_join_impl(&runtime).await;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub async fn room_leave_impl(runtime: &AppRuntime, keep_key: bool) -> RoomLeaveResult {
    let kept_key = if keep_key {
        runtime
            .raw_room_key
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|z| (**z).clone()))
    } else {
        None
    };

    runtime.shutdown_all().await;
    runtime.record_event("info", "room.left", None);
    RoomLeaveResult {
        ui_snapshot: runtime.ui_snapshot(),
        kept_key,
    }
}

#[tauri::command]
pub async fn room_leave(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    keep_key: bool,
) -> Result<RoomLeaveResult, LlError> {
    let res = room_leave_impl(&runtime, keep_key).await;
    emit_snapshot(&app, &res.ui_snapshot);
    Ok(res)
}

#[cfg(test)]
pub async fn room_reset_reconnect_impl(runtime: &AppRuntime) -> Result<AppUiSnapshot, LlError> {
    // Room state-sync/reconnect can briefly hold this gate while voice remains
    // usable. Wait briefly for the serialized operation, but still fail closed
    // if it is genuinely stuck.
    let _operation =
        tokio::time::timeout(std::time::Duration::from_secs(5), runtime.room_op.lock())
            .await
            .map_err(|_| LlError::new(ErrorCode::ShareStartTimeout))?;
    {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let releases = sess.on_network_reconnecting();
        let _ = crate::remote_safety::release_locked(&mut sess, runtime.input.as_ref(), &releases);
    }
    runtime.stop_local_share().await;
    runtime.audio.set_muted(true).await?;
    runtime.mic_muted.store(true, Ordering::Release);
    let mut sess = runtime
        .session
        .write()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    let mut coord = sess
        .coord
        .clone()
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    coord.share = ShareCoordState::default();
    coord.control = ControlCoordState::default();
    sess.on_network_reconnected(coord);
    Ok(sess.ui_snapshot())
}

#[tauri::command]
pub async fn room_reset_reconnect(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.ui_snapshot().phase != RoomPhase::Active {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    if !runtime.has_live_signaling() {
        return Err(LlError::new(ErrorCode::SignalingTimeout));
    }
    let generation = *runtime.room_generation.borrow();
    if !runtime.request_room_reset(generation) {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    runtime.record_event("info", "room.reset_reconnect", None);
    let snap = runtime.ui_snapshot();
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub fn room_reveal_key_impl(runtime: &AppRuntime) -> Result<RevealKeyResult, LlError> {
    {
        let sess = runtime
            .session
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        sess.request_reveal_key()?;
    }
    let raw_key = runtime
        .raw_room_key
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|z| (**z).clone()))
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;

    runtime.key_reveal_generation.fetch_add(1, Ordering::SeqCst);
    Ok(RevealKeyResult {
        raw_key,
        expires_in_ms: 10_000,
    })
}

#[tauri::command]
pub async fn room_reveal_key(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<RevealKeyResult, LlError> {
    room_reveal_key_impl(&runtime)
}

// ============================================================================
// 3. Audio Controls
// ============================================================================

pub async fn audio_set_muted_impl(
    runtime: &AppRuntime,
    muted: bool,
) -> Result<AppUiSnapshot, LlError> {
    if !muted && runtime.ui_snapshot().phase != RoomPhase::Active {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    runtime.audio.set_muted(muted).await?;
    {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        sess.set_muted(muted)?;
    }
    runtime.mic_muted.store(muted, Ordering::Release);
    eprintln!("[LightLive] Mic muted={muted}");
    if muted {
        runtime.emit_custom_event(
            crate::wiring::EVENT_AUDIO_LEVELS,
            json!({
                "selfRms": 0.0,
                "selfSpeaking": false,
                "peerSpeaking": {},
            }),
        );
    }
    if runtime.real_media.is_some() && runtime.ui_snapshot().phase == RoomPhase::Active {
        if let Err(err) = runtime.send_signaling_checked("voice_state", json!({"muted": muted})) {
            runtime.stop_live_mic();
            let _ = runtime.audio.set_muted(true).await;
            if let Ok(mut sess) = runtime.session.write() {
                let _ = sess.set_muted(true);
            }
            runtime.emit_current_snapshot();
            return Err(err);
        }
    }
    runtime.refresh_wake_lock();
    Ok(runtime.ui_snapshot())
}

#[tauri::command]
pub async fn audio_set_muted(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    muted: bool,
) -> Result<AppUiSnapshot, LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    runtime.stop_mic_test();
    if runtime.real_media.is_some() && !muted {
        if runtime.ui_snapshot().phase != RoomPhase::Active {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if let Err(err) = runtime.audio.set_muted(false).await {
            runtime.stop_live_mic();
            let _ = perm_check_all_impl(&runtime).await;
            runtime.emit_current_snapshot();
            return Err(err);
        }
        let device = runtime
            .settings
            .read()
            .ok()
            .and_then(|s| s.audio.preferred_input_id.clone());
        if let Err(err) = runtime.restart_live_audio_input(device.as_deref()) {
            let _ = runtime.audio.set_muted(true).await;
            runtime.stop_live_mic();
            let _ = perm_check_all_impl(&runtime).await;
            runtime.emit_current_snapshot();
            return Err(err);
        }
        if let Ok(mut session) = runtime.session.write() {
            session.local_voice.mic_perm = MicPermState::Granted;
        }
    }
    if muted {
        runtime.stop_live_mic();
    }
    let snap = match audio_set_muted_impl(&runtime, muted).await {
        Ok(snap) => snap,
        Err(err) => {
            runtime.stop_live_mic();
            let _ = runtime.audio.set_muted(true).await;
            return Err(err);
        }
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn audio_list_devices(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AudioDeviceList, LlError> {
    runtime.audio.list_devices().await
}

/// Explicit, local-only microphone meter, never connected to the media engine.
#[tauri::command]
pub async fn audio_mic_test_start(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<crate::mic_test::MicTestSnapshot, LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    if !runtime.mic_muted.load(Ordering::Acquire)
        || !matches!(
            runtime.ui_snapshot().phase,
            RoomPhase::Active | RoomPhase::Lobby
        )
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let native = runtime
        .native_audio
        .as_ref()
        .filter(|_| runtime.real_media.is_some())
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    let request = runtime
        .mic_test_request_generation
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1);
    // Do not call audio.set_muted(false) or ever create a network sender here.
    use ll_audio::AudioOsBackend;
    native.backend().ensure_mic_permission()?;
    if runtime.mic_test_request_generation.load(Ordering::Acquire) != request
        || !runtime.mic_muted.load(Ordering::Acquire)
        || !matches!(
            runtime.ui_snapshot().phase,
            RoomPhase::Active | RoomPhase::Lobby
        )
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let input_id = runtime
        .settings
        .read()
        .map_err(|_| LlError::new(ErrorCode::Internal))?
        .audio
        .preferred_input_id
        .clone();
    runtime.mic_test.start(input_id.as_deref())?;
    // A close/leave while native startup ran must not leave the microphone open.
    if runtime.mic_test_request_generation.load(Ordering::Acquire) != request {
        runtime.mic_test.stop();
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    Ok(runtime.mic_test.snapshot())
}

#[tauri::command]
pub fn audio_mic_test_stop(
    runtime: State<'_, Arc<AppRuntime>>,
) -> crate::mic_test::MicTestSnapshot {
    runtime.stop_mic_test();
    runtime.mic_test.snapshot()
}

#[tauri::command]
pub fn audio_mic_test_status(
    runtime: State<'_, Arc<AppRuntime>>,
) -> crate::mic_test::MicTestSnapshot {
    runtime.mic_test.snapshot()
}

/// Quiet, short synthetic output check, local only. No microphone or media track.
#[tauri::command]
pub async fn audio_speaker_test(runtime: State<'_, Arc<AppRuntime>>) -> Result<(), LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    let snap = runtime.ui_snapshot();
    if runtime.real_media.is_none()
        || !runtime.mic_muted.load(Ordering::Acquire)
        || runtime.mic_test.snapshot().running
        || !matches!(snap.phase, RoomPhase::Active | RoomPhase::Lobby)
        || snap
            .coord
            .as_ref()
            .is_some_and(|coord| coord.share.status == ShareCoordStatus::Active)
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let room = *runtime.room_generation.borrow();
        let device = runtime
            .settings
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?
            .audio
            .preferred_output_id
            .clone();
        let temporary = if snap.phase == RoomPhase::Lobby {
            Some(
                ll_audio::NativeSpeakerPlayback::start(device.as_deref())
                    .map_err(|_| LlError::new(ErrorCode::AudioOutSwitchFail))?,
            )
        } else {
            None
        };
        let source = "local-speaker-test";
        let mut result = Ok(());
        for frame_index in 0..30 {
            if *runtime.room_generation.borrow() != room
                || !runtime.mic_muted.load(Ordering::Acquire)
            {
                result = Err(LlError::new(ErrorCode::InvalidState));
                break;
            }
            let frame = speaker_test_frame(frame_index);
            let queued = if let Some(output) = temporary.as_ref() {
                output.play_peer_pcm(source, &frame)
            } else {
                runtime
                    .native_speaker
                    .lock()
                    .ok()
                    .and_then(|output| {
                        output
                            .as_ref()
                            .map(|output| output.play_peer_pcm(source, &frame))
                    })
                    .unwrap_or(false)
            };
            if !queued {
                result = Err(LlError::new(ErrorCode::AudioOutSwitchFail));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if result.is_ok() {
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        }
        if let Some(output) = temporary.as_ref() {
            output.clear_peer(source);
        } else if let Ok(output) = runtime.native_speaker.lock() {
            if let Some(output) = output.as_ref() {
                output.clear_peer(source);
            }
        }
        result
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    Err(LlError::new(ErrorCode::InvalidState))
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn speaker_test_frame(frame_index: usize) -> [i16; 480] {
    let mut pcm = [0; 480];
    for (i, sample) in pcm.iter_mut().enumerate() {
        let n = frame_index * 480 + i;
        let envelope = (n as f32 / 480.0)
            .min((14_399usize.saturating_sub(n)) as f32 / 480.0)
            .clamp(0.0, 1.0);
        *sample = ((n as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin() * envelope * 3_900.0)
            .round() as i16;
    }
    pcm
}

#[tauri::command]
pub async fn audio_set_devices(
    runtime: State<'_, Arc<AppRuntime>>,
    input_id: Option<String>,
    output_id: Option<String>,
    mac_app_pid: Option<u32>,
) -> Result<(), LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    runtime.stop_mic_test();
    if let Some(id) = input_id {
        let candidate = if id.is_empty() { None } else { Some(id) };
        let old = runtime
            .settings
            .read()
            .map(|s| s.audio.preferred_input_id.clone())
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let open = !runtime.mic_muted.load(Ordering::Acquire);
        if open {
            runtime.restart_live_audio_input(candidate.as_deref())?;
        }
        let result = async {
            runtime.audio.set_input_device(candidate.clone()).await?;
            settings_update_impl(
                &runtime,
                PartialLocalSettings {
                    audio: Some(PartialAudioSettings {
                        preferred_input_id: Some(candidate),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )?;
            Ok::<_, LlError>(())
        }
        .await;
        if let Err(err) = result {
            let _ = runtime.audio.set_input_device(old.clone()).await;
            if open && runtime.restart_live_audio_input(old.as_deref()).is_err() {
                runtime.stop_live_mic();
                let _ = runtime.audio.set_muted(true).await;
                if let Ok(mut session) = runtime.session.write() {
                    let _ = session.set_muted(true);
                }
                runtime.emit_current_snapshot();
            }
            return Err(err);
        }
    }
    if let Some(id) = output_id {
        let candidate = if id.is_empty() { None } else { Some(id) };
        let old = runtime
            .settings
            .read()
            .map(|s| s.audio.preferred_output_id.clone())
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let open = runtime.ui_snapshot().phase == RoomPhase::Active;
        if open {
            runtime.restart_live_audio_output(candidate.as_deref())?;
        }
        let result = async {
            runtime.audio.set_output_device(candidate.clone()).await?;
            settings_update_impl(
                &runtime,
                PartialLocalSettings {
                    audio: Some(PartialAudioSettings {
                        preferred_output_id: Some(candidate),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )?;
            Ok::<_, LlError>(())
        }
        .await;
        if let Err(err) = result {
            let _ = runtime.audio.set_output_device(old.clone()).await;
            if open && runtime.restart_live_audio_output(old.as_deref()).is_err() {
                runtime.emit_custom_event(
                    "ll://signaling_error",
                    LlError::new(ErrorCode::AudioOutSwitchFail),
                );
            }
            return Err(err);
        }
        runtime.output_switched_count.fetch_add(1, Ordering::SeqCst);
    }
    if let Some(pid) = mac_app_pid {
        // Device preference never authorizes capture. The share picker supplies explicit source selection.
        if !runtime
            .audio
            .list_devices()
            .await?
            .mac_apps
            .iter()
            .any(|app| app.pid == pid)
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        *runtime
            .selected_share_audio_pid
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))? = Some(pid);
    }
    Ok(())
}

pub async fn audio_set_gains_impl(
    runtime: &AppRuntime,
    peer_volumes: Option<BTreeMap<PeerId, f32>>,
    peer_muted: Option<BTreeMap<PeerId, bool>>,
    send_share_gain: Option<f32>,
    recv_share_gain: Option<f32>,
) -> Result<AppUiSnapshot, LlError> {
    if let Some(vols) = &peer_volumes {
        for (peer_id, &gain) in vols {
            let clamped = gain.clamp(0.0, 2.0);
            runtime.audio.set_peer_volume(peer_id, clamped).await?;
            if clamped <= 0.001 {
                runtime.clear_playout_for_peer(peer_id);
            }
        }
    }
    if let Some(mutes) = &peer_muted {
        for (peer_id, &muted) in mutes {
            runtime.audio.set_peer_muted(peer_id, muted).await?;
            if muted {
                runtime.clear_playout_for_peer(peer_id);
            }
        }
    }
    if let Some(g) = send_share_gain {
        runtime.audio.set_send_share_gain(g.clamp(0.0, 1.0)).await?;
    }
    if let Some(g) = recv_share_gain {
        runtime.audio.set_recv_share_gain(g.clamp(0.0, 1.0)).await?;
    }

    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if let Some(vols) = peer_volumes {
            for (peer_id, gain) in vols {
                sess.set_peer_volume(peer_id, gain);
            }
        }
        if let Some(mutes) = peer_muted {
            for (peer_id, muted) in mutes {
                sess.local_voice.peer_muted.insert(peer_id, muted);
            }
        }
        sess.set_share_gains(send_share_gain, recv_share_gain);
        sess.ui_snapshot()
    };
    Ok(snap)
}

#[tauri::command]
pub async fn audio_set_gains(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    peer_volumes: Option<BTreeMap<PeerId, f32>>,
    peer_muted: Option<BTreeMap<PeerId, bool>>,
    send_share_gain: Option<f32>,
    recv_share_gain: Option<f32>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = audio_set_gains_impl(
        &runtime,
        peer_volumes,
        peer_muted,
        send_share_gain,
        recv_share_gain,
    )
    .await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

// ============================================================================
// 4. Ephemeral Chat
// ============================================================================

pub async fn chat_send_text_impl(runtime: &AppRuntime, text: String) -> Result<String, LlError> {
    ChatStore::validate_text(&text)?;
    let msg_id = Uuid::now_v7().to_string();
    let now_ms = AppRuntime::now_ms();

    let (target_peers, _self_id) = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if sess.phase != RoomPhase::Active {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let self_id = sess
            .self_peer_id
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let targets: Vec<PeerId> = sess
            .coord
            .as_ref()
            .map(|c| {
                c.peers
                    .iter()
                    .filter(|p| p.peer_id != self_id)
                    .map(|p| p.peer_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        if targets.is_empty() {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        sess.chat.push_text(
            msg_id.clone(),
            self_id.clone(),
            now_ms,
            text.clone(),
            &targets,
            true,
        )?;
        (targets, self_id)
    };

    if let Err(err) = runtime
        .media
        .send_chat_text(&target_peers, &msg_id, &text)
        .await
    {
        if let Ok(mut session) = runtime.session.write() {
            session.chat.mark_send_timeout(&msg_id);
        }
        runtime.emit_current_snapshot();
        return Err(err);
    }
    Ok(msg_id)
}

fn schedule_chat_ack_timeout(runtime: &Arc<AppRuntime>, msg_id: String) {
    let weak = Arc::downgrade(runtime);
    let room = runtime.ui_snapshot().img_base_url;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;
        let Some(rt) = weak.upgrade() else {
            return;
        };
        let changed = rt
            .session
            .write()
            .map(|mut session| {
                if session.img_base_url != room {
                    return false;
                }
                !session.chat.mark_send_timeout(&msg_id).is_empty()
            })
            .unwrap_or(false);
        if changed {
            rt.emit_current_snapshot();
        }
    });
}

#[tauri::command]
pub async fn chat_send_text(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    text: String,
) -> Result<String, LlError> {
    let msg_id = chat_send_text_impl(&runtime, text).await?;
    schedule_chat_ack_timeout(&runtime, msg_id.clone());
    emit_snapshot(&app, &runtime.ui_snapshot());
    Ok(msg_id)
}

pub async fn chat_send_image_impl(
    runtime: &AppRuntime,
    file_path: Option<String>,
    bytes: Option<Vec<u8>>,
    mime: String,
) -> Result<String, LlError> {
    let payload = match (bytes, file_path) {
        (Some(b), _) => b,
        (None, Some(path)) => {
            use tokio::io::AsyncReadExt;
            let file = tokio::fs::File::open(&path).await.map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("read image file: {e}"))
            })?;
            let mut payload = Vec::new();
            file.take(10 * 1024 * 1024 + 1)
                .read_to_end(&mut payload)
                .await
                .map_err(|e| {
                    LlError::with_detail(ErrorCode::Internal, format!("read image file: {e}"))
                })?;
            payload
        }
        (None, None) => return Err(LlError::new(ErrorCode::InvalidState)),
    };

    ChatStore::validate_image(&mime, payload.len())?;
    let msg_id = Uuid::now_v7().to_string();
    let now_ms = AppRuntime::now_ms();

    let target_peers = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if sess.phase != RoomPhase::Active {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let self_id = sess
            .self_peer_id
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let targets: Vec<PeerId> = sess
            .coord
            .as_ref()
            .map(|c| {
                c.peers
                    .iter()
                    .filter(|p| p.peer_id != self_id)
                    .map(|p| p.peer_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        if targets.is_empty() {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        sess.chat.push_image(
            msg_id.clone(),
            self_id,
            now_ms,
            mime.clone(),
            0,
            0,
            payload.clone(),
            payload.clone(),
            &targets,
            true,
        )?;
        targets
    };

    if let Err(err) = runtime
        .media
        .send_chat_image(&target_peers, &msg_id, &mime, &payload)
        .await
    {
        if let Ok(mut session) = runtime.session.write() {
            session.chat.mark_send_timeout(&msg_id);
        }
        runtime.emit_current_snapshot();
        return Err(err);
    }
    Ok(msg_id)
}

#[tauri::command]
pub async fn chat_send_image(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    file_path: Option<String>,
    bytes: Option<Vec<u8>>,
    mime: String,
) -> Result<String, LlError> {
    if file_path.is_some() && bytes.is_none() {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let msg_id = chat_send_image_impl(&runtime, None, bytes, mime).await?;
    schedule_chat_ack_timeout(&runtime, msg_id.clone());
    emit_snapshot(&app, &runtime.ui_snapshot());
    Ok(msg_id)
}

pub async fn chat_retry_or_delete_impl(
    runtime: &AppRuntime,
    msg_id: String,
    action: String,
) -> Result<AppUiSnapshot, LlError> {
    match action.as_str() {
        "delete" => {
            let mut sess = runtime
                .session
                .write()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            if !sess.chat.delete_failed(&msg_id) {
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            Ok(sess.ui_snapshot())
        }
        "retry" => {
            let (targets, text_opt, img_opt) = {
                let mut sess = runtime
                    .session
                    .write()
                    .map_err(|_| LlError::new(ErrorCode::Internal))?;
                let targets = sess
                    .chat
                    .prepare_retry(&msg_id)
                    .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                let text = sess
                    .chat
                    .messages_meta()
                    .into_iter()
                    .find(|m| m.msg_id == msg_id)
                    .and_then(|m| m.text);
                let img = sess.chat.read_full_or_thumb(&msg_id);
                (targets, text, img)
            };
            let sent = if let Some(text) = text_opt {
                runtime.media.send_chat_text(&targets, &msg_id, &text).await
            } else if let Some(img) = img_opt {
                runtime
                    .media
                    .send_chat_image(&targets, &msg_id, &img.mime, &img.bytes)
                    .await
            } else {
                Err(LlError::new(ErrorCode::InvalidState))
            };
            if let Err(err) = sent {
                if let Ok(mut session) = runtime.session.write() {
                    session.chat.mark_send_timeout(&msg_id);
                }
                runtime.emit_current_snapshot();
                return Err(err);
            }
            Ok(runtime.ui_snapshot())
        }
        _ => Err(LlError::new(ErrorCode::InvalidState)),
    }
}

#[tauri::command]
pub async fn chat_retry_or_delete(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    msg_id: String,
    action: String,
) -> Result<AppUiSnapshot, LlError> {
    let snap = chat_retry_or_delete_impl(&runtime, msg_id.clone(), action.clone()).await?;
    if action == "retry" {
        schedule_chat_ack_timeout(&runtime, msg_id);
    }
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub async fn chat_save_image_impl(
    runtime: &AppRuntime,
    msg_id: String,
    save_path: Option<String>,
) -> Result<String, LlError> {
    let img = {
        let sess = runtime
            .session
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        sess.chat
            .read_full_or_thumb(&msg_id)
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?
    };

    let ext = match img.mime.as_str() {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };

    let dest = match save_path {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p),
        _ => std::env::temp_dir().join(format!("lightlive-{msg_id}.{ext}")),
    };

    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("create save dir: {e}"))
        })?;
    }
    tokio::fs::write(&dest, &img.bytes)
        .await
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("write image: {e}")))?;
    Ok(dest.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn chat_save_image(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    msg_id: String,
) -> Result<Option<String>, LlError> {
    use tauri_plugin_dialog::DialogExt;
    let (bytes, extension) = {
        let session = runtime
            .session
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let image = session
            .chat
            .read_full_or_thumb(&msg_id)
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let extension = match image.mime.as_str() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "png",
        };
        (image.bytes, extension)
    };
    let selected = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_file_name(format!("lightlive-image.{extension}"))
            .add_filter("Image", &[extension])
            .blocking_save_file()
    })
    .await
    .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("save dialog: {e}")))?;
    let Some(selected) = selected else {
        return Ok(None);
    };
    let path = selected
        .into_path()
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("save path: {e}")))?;
    tokio::fs::write(&path, &bytes)
        .await
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("write image: {e}")))?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

// ============================================================================
// 5. Screen Share & Video Channel
// ============================================================================

#[tauri::command]
pub async fn share_list_sources(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<Vec<CaptureSourceInfo>, LlError> {
    runtime.capture.list_sources().await
}

#[allow(clippy::too_many_arguments)]
pub async fn wait_for_share_ack(
    runtime: &AppRuntime,
    token: (u64, u64),
    min_epoch: u32,
    prev_state_epoch: u32,
    kind: ShareSourceKind,
    source_id: &str,
    width: u32,
    height: u32,
    with_audio: bool,
) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if !runtime.share_transition_current(token)
                || runtime.ui_snapshot().phase != RoomPhase::Active
            {
                return false;
            }
            if runtime.open_share_if_current(
                token,
                min_epoch,
                prev_state_epoch.saturating_add(1),
                kind,
                source_id,
                width,
                height,
                with_audio,
            ) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or(false)
}

fn sender_preset_for_capability(
    requested: QualityPresetId,
    windows_hw_h264: Option<bool>,
) -> QualityPresetId {
    if requested == QualityPresetId::Ultra4k60 && windows_hw_h264 == Some(false) {
        QualityPresetId::High1440p60
    } else {
        requested
    }
}

// Resolve at the epoch boundary. Source switches deliberately re-use the
// authoritative, already-resolved preset; source_change cannot change presets.
fn effective_sender_preset(runtime: &AppRuntime, requested: QualityPresetId) -> QualityPresetId {
    if !cfg!(windows) || requested != QualityPresetId::Ultra4k60 {
        return requested;
    }
    let supported = runtime
        .real_media
        .as_ref()
        .map(|engine| engine.advertises_hardware_h264());
    let effective = sender_preset_for_capability(requested, supported);
    if effective != requested {
        runtime.record_event(
            "warn",
            "share.fallback.no_h264_hardware.ultra_to_high",
            None,
        );
    }
    effective
}

async fn cleanup_failed_share_pipeline(runtime: &AppRuntime) {
    let _ = runtime.audio.stop_share_audio().await;
    if let Some(engine) = &runtime.real_media {
        let _ = engine.stop_screen_video().await;
    }
    let _ = runtime.capture.stop_capture().await;
}
async fn configure_share_pipeline(
    runtime: &AppRuntime,
    token: (u64, u64),
    kind: ShareSourceKind,
    id: &str,
    preset: QualityPresetId,
    with_audio: bool,
    pid: Option<u32>,
) -> Result<(u32, u32), LlError> {
    // Preflight before touching the current sender. In a share swap, an
    // unavailable hardware encoder must leave the existing share intact.
    if cfg!(windows)
        && runtime
            .settings
            .read()
            .map(|s| s.advanced.video_encoder == ll_proto::VideoEncoderPreference::Hardware)
            .unwrap_or(true)
        && runtime
            .real_media
            .as_ref()
            .is_some_and(|engine| !engine.advertises_hardware_h264())
    {
        return Err(LlError::new(ErrorCode::EncoderUnavailable));
    }
    runtime.reset_share_pipeline(token)?;
    runtime.audio.stop_share_audio().await?;
    let source = runtime
        .capture
        .start_capture(kind, id, preset)
        .await
        .inspect_err(|err| {
            runtime.record_event("warn", "share.pipeline.capture_failed", Some(err.code));
        })?;
    runtime.record_event("info", "share.pipeline.capture_ready", None);
    if cfg!(windows)
        && runtime
            .settings
            .read()
            .map(|s| s.advanced.video_encoder == ll_proto::VideoEncoderPreference::Hardware)
            .unwrap_or(true)
        && runtime.capture.native_encoder_active() == Some(false)
    {
        let _ = runtime.capture.stop_capture().await;
        runtime.record_event("warn", "share.pipeline.native_encoder_unavailable", None);
        return Err(LlError::new(ErrorCode::EncoderUnavailable));
    }
    let (w, h) = ll_capture::fit_source_dimensions_to_preset(&source, preset);
    if let Some(engine) = &runtime.real_media {
        if let Err(err) = engine.start_screen_video(w, h, preset).await {
            runtime.record_event("warn", "share.pipeline.media_failed", Some(err.code));
            cleanup_failed_share_pipeline(runtime).await;
            return Err(err);
        }
        engine.set_share_audio_active(with_audio);
        // Request an IDR at the transition boundary. Track replacement and
        // receiver PLI can race, leaving a new decoder with only delta frames.
        // The authoritative ACK path performs bounded retries after the new
        // epoch is open.
        let _ = engine.request_keyframe().await;
    }
    if let Err(err) = runtime.media.set_share_preset(preset).await {
        cleanup_failed_share_pipeline(runtime).await;
        return Err(err);
    }
    if with_audio {
        if let Err(err) = runtime.prepare_share_audio_pcm() {
            cleanup_failed_share_pipeline(runtime).await;
            return Err(err);
        }
        if let Err(err) = runtime.audio.start_share_audio(pid).await {
            cleanup_failed_share_pipeline(runtime).await;
            return Err(err);
        }
    } else if let Err(err) = runtime.audio.stop_share_audio().await {
        cleanup_failed_share_pipeline(runtime).await;
        return Err(err);
    }
    runtime.record_event("info", "share.pipeline.ready", None);
    Ok((w, h))
}

/// Restore the existing sender after a source selection failed *before* native
/// capture committed a replacement. Re-starting a healthy capture is both slow
/// and can lose access to the original source. Only reuse the exact generation;
/// the standard authority gate still validates the original epoch and source.
async fn restore_unchanged_share_pipeline(
    runtime: &AppRuntime,
    token: (u64, u64),
    capture_generation: Option<u64>,
    source: &CaptureSourceInfo,
    coord: &RoomCoordSnapshot,
    audio_pid: Option<u32>,
) -> bool {
    let Some(capture_generation) = capture_generation else {
        return false;
    };
    if !runtime
        .real_capture
        .as_ref()
        .is_some_and(|capture| capture.active_generation() == Some(capture_generation))
        || runtime.reset_share_pipeline(token).is_err()
    {
        return false;
    }
    let audio_restored = async {
        runtime.audio.stop_share_audio().await?;
        if coord.share.has_audio {
            runtime.prepare_share_audio_pcm()?;
            runtime.audio.start_share_audio(audio_pid).await?;
        }
        Ok::<(), LlError>(())
    }
    .await;
    if audio_restored.is_err() {
        return false;
    }
    if let Some(engine) = &runtime.real_media {
        engine.set_share_audio_active(coord.share.has_audio);
    }
    runtime.open_share_if_current(
        token,
        coord.share.share_epoch,
        coord.state_epoch,
        source.kind,
        &source.id,
        coord.share.display_width,
        coord.share.display_height,
        coord.share.has_audio,
    )
}

fn share_gate_error(runtime: &AppRuntime) -> LlError {
    if runtime.ui_snapshot().phase == RoomPhase::Reconnecting {
        LlError::new(ErrorCode::SignalingTimeout)
    } else {
        runtime.record_event("warn", "share.room_busy", Some(ErrorCode::InvalidState));
        LlError::new(ErrorCode::InvalidState)
    }
}

pub async fn share_start_impl(
    runtime: &AppRuntime,
    preset_id: QualityPresetId,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
) -> Result<AppUiSnapshot, LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| share_gate_error(runtime))?;
    share_start_locked(
        runtime,
        preset_id,
        source_kind,
        source_id,
        with_audio,
        mac_app_pid,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn share_start_locked(
    runtime: &AppRuntime,
    preset_id: QualityPresetId,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
    expected_generation: Option<u64>,
) -> Result<AppUiSnapshot, LlError> {
    let snapshot = runtime.ui_snapshot();
    if snapshot.phase == RoomPhase::Reconnecting {
        return Err(LlError::new(ErrorCode::SignalingTimeout));
    }
    // Idempotence guard: reconnect/source-change retries can replay the same
    // start command after the authoritative snapshot is already active. Do
    // not tear down the capture, peer mesh, or renderer channel for an
    // identical (epoch, source, preset, audio) request.
    if snapshot
        .coord
        .as_ref()
        .is_some_and(|coord| {
            coord.share.status == ShareCoordStatus::Active
                && coord.share.sharer_peer_id == snapshot.self_peer_id
                && coord.share.preset_id == preset_id
                && coord.share.source_kind == Some(source_kind)
                && coord.share.source_display_id.as_deref()
                    == (source_kind == ShareSourceKind::Display).then_some(source_id.as_str())
                && coord.share.has_audio == with_audio
                && expected_generation.is_none()
        })
    {
        return Ok(snapshot);
    }
    if expected_generation.is_some_and(|generation| generation != *runtime.room_generation.borrow())
        || snapshot.phase != RoomPhase::Active
        || snapshot
            .coord
            .as_ref()
            .is_some_and(|c| c.share.status == ShareCoordStatus::Active)
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    // A native room can remain visible while its signaling transport is
    // reconnecting. Do not expose that as a generic state error: the caller
    // should wait for the transport to recover, not retry source selection.
    if runtime.real_media.is_some() && !runtime.has_live_signaling() {
        runtime.record_event("warn", "share.start.signaling_unavailable", None);
        return Err(LlError::new(ErrorCode::SignalingTimeout));
    }
    let preset_id = effective_sender_preset(runtime, preset_id);
    let token = runtime.begin_share_transition()?;
    if expected_generation.is_some_and(|generation| generation != token.0) {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let started = configure_share_pipeline(
        runtime,
        token,
        source_kind,
        &source_id,
        preset_id,
        with_audio,
        mac_app_pid,
    )
    .await;
    let (width, height) = match started {
        Ok(value) => value,
        Err(err) => {
            runtime.stop_local_share().await;
            return Err(err);
        }
    };
    if !runtime.share_transition_current(token) {
        runtime.stop_local_share().await;
        return Err(LlError::new(ErrorCode::ShareStartTimeout));
    }
    if let Ok(mut slot) = runtime.share_audio_pid.lock() {
        *slot = mac_app_pid;
    }
    let hide_mirror = source_kind == ShareSourceKind::Display
        && runtime.capture.is_self_window_on_display(&source_id);

    if runtime.has_live_signaling() && !runtime.send_signaling(
            "share_start",
            json!({
                "presetId": preset_id,
                "sourceKind": source_kind,
                "sourceDisplayId": if source_kind == ShareSourceKind::Display { Some(source_id.clone()) } else { None },
                "displayWidth": width,
                "displayHeight": height,
                "hasAudio": with_audio,
            }),
        ) {
        runtime.stop_local_share().await;
        return Err(LlError::new(ErrorCode::SignalingTimeout));
    }

    if runtime.real_media.is_some() {
        let initial = snapshot
            .coord
            .as_ref()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let authorized = wait_for_share_ack(
            runtime,
            token,
            initial.share.share_epoch.saturating_add(1),
            initial.state_epoch,
            source_kind,
            &source_id,
            width,
            height,
            with_audio,
        )
        .await;
        if !authorized
            || (with_audio
                && runtime
                    .native_audio
                    .as_ref()
                    .is_some_and(|p| !p.is_share_audio_active()))
        {
            runtime.stop_local_share().await;
            return Err(LlError::new(ErrorCode::ShareStartTimeout));
        }
    }

    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if !runtime.has_live_signaling() {
            let self_id = sess
                .self_peer_id
                .clone()
                .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
            if let Some(mut coord) = sess.coord.clone() {
                coord.state_epoch = coord.state_epoch.saturating_add(1);
                coord.share = ShareCoordState {
                    status: ShareCoordStatus::Active,
                    share_epoch: coord.share.share_epoch.saturating_add(1),
                    sharer_peer_id: Some(self_id),
                    preset_id,
                    source_kind: Some(source_kind),
                    source_display_id: if source_kind == ShareSourceKind::Display {
                        Some(source_id)
                    } else {
                        None
                    },
                    display_width: width,
                    display_height: height,
                    has_audio: with_audio,
                    pending_swap: None,
                };
                sess.apply_coord_snapshot(coord);
            }
        }
        sess.local_share.hide_local_mirror = hide_mirror;
        sess.ui_snapshot()
    };

    runtime.refresh_wake_lock();
    runtime.record_event("info", "share.started", None);
    Ok(snap)
}

#[tauri::command]
pub async fn share_start(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    preset_id: QualityPresetId,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = share_start_impl(
        &runtime,
        preset_id,
        source_kind,
        source_id,
        with_audio,
        mac_app_pid,
    )
    .await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub async fn share_switch_source_impl(
    runtime: &AppRuntime,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        let _operation = runtime
            .room_op
            .try_lock()
            .map_err(|_| share_gate_error(runtime))?;
        let snap = runtime.ui_snapshot();
        if snap.phase == RoomPhase::Reconnecting
            || (snap.phase == RoomPhase::Active && !runtime.has_live_signaling())
        {
            return Err(LlError::new(ErrorCode::SignalingTimeout));
        }
        let coord = snap
            .coord
            .as_ref()
            .filter(|c| {
                c.share.status == ShareCoordStatus::Active
                    && c.share.sharer_peer_id == snap.self_peer_id
            })
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        if snap.phase != RoomPhase::Active {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        let old_source = runtime
            .real_capture
            .as_ref()
            .and_then(|m| m.active_source())
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let old_capture_generation = runtime
            .real_capture
            .as_ref()
            .and_then(|capture| capture.active_generation());
        let old_pid = *runtime
            .share_audio_pid
            .lock()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let preset = coord.share.preset_id;
        // Revoke any held inputs before moving to another source.
        {
            let mut session = runtime
                .session
                .write()
                .map_err(|_| LlError::new(ErrorCode::Internal))?;
            crate::remote_safety::revoke_locked(
                &mut session,
                runtime.input.as_ref(),
                RevokeReason::SourceChanged,
            )?;
        }
        let token = runtime.begin_share_transition()?;
        let new_source = configure_share_pipeline(
            runtime,
            token,
            source_kind,
            &source_id,
            preset,
            with_audio,
            mac_app_pid,
        )
        .await;
        let mut signaled = false;
        let result=match new_source {
            Ok((w,h)) if runtime.share_transition_current(token) => match runtime.send_signaling_checked("share_source_change",json!({
                "sourceKind":source_kind,"sourceDisplayId":if source_kind==ShareSourceKind::Display {Some(source_id.clone())} else {None},
                "displayWidth":w,"displayHeight":h,"hasAudio":with_audio})) {
                Ok(()) => {
                    signaled=true;
                    runtime.record_event("info", "share.switch.signaled", None);
                    if wait_for_share_ack(runtime,token,coord.share.share_epoch.saturating_add(1),coord.state_epoch,source_kind,&source_id,w,h,with_audio).await {Ok(())}
                    else {
                        runtime.record_event("warn", "share.switch.ack_failed", Some(ErrorCode::ShareStartTimeout));
                        Err(LlError::new(ErrorCode::ShareStartTimeout))
                    }
                }
                Err(err)=>Err(err),
            },
            Ok(_) => Err(LlError::new(ErrorCode::InvalidState)),
            Err(err)=>Err(err),
        };
        if let Err(err) = result {
            let rolled_back = if !runtime.share_transition_current(token) {
                false
            } else if !signaled
                && restore_unchanged_share_pipeline(
                    runtime,
                    token,
                    old_capture_generation,
                    &old_source,
                    coord,
                    old_pid,
                )
                .await
            {
                runtime.record_event("info", "share.switch.existing_restored", None);
                true
            } else {
                match configure_share_pipeline(
                    runtime,
                    token,
                    old_source.kind,
                    &old_source.id,
                    preset,
                    coord.share.has_audio,
                    old_pid,
                )
                .await
                {
                    Ok((w, h)) if signaled => {
                        let current = runtime.ui_snapshot();
                        let prev = current
                            .coord
                            .as_ref()
                            .map(|c| c.state_epoch)
                            .unwrap_or(coord.state_epoch);
                        let expected = current
                            .coord
                            .as_ref()
                            .map(|c| c.share.share_epoch.saturating_add(1))
                            .unwrap_or(coord.share.share_epoch.saturating_add(1));
                        runtime.send_signaling_checked("share_source_change",json!({
                            "sourceKind":old_source.kind,"sourceDisplayId":if old_source.kind==ShareSourceKind::Display{Some(old_source.id.clone())}else{None},
                            "displayWidth":w,"displayHeight":h,"hasAudio":coord.share.has_audio
                        })).is_ok() && wait_for_share_ack(runtime,token,expected,prev,old_source.kind,&old_source.id,w,h,coord.share.has_audio).await
                    }
                    Ok((w, h)) => runtime.open_share_if_current(
                        token,
                        coord.share.share_epoch,
                        coord.state_epoch,
                        old_source.kind,
                        &old_source.id,
                        w,
                        h,
                        coord.share.has_audio,
                    ),
                    Err(_) => false,
                }
            };
            runtime.record_event(
                if rolled_back { "info" } else { "warn" },
                if rolled_back {
                    "share.switch.rolled_back"
                } else {
                    "share.switch.rollback_failed"
                },
                Some(err.code),
            );
            if !rolled_back {
                runtime.stop_local_share().await;
                let epoch = runtime
                    .ui_snapshot()
                    .coord
                    .map(|c| c.share.share_epoch)
                    .unwrap_or(coord.share.share_epoch);
                let _ = runtime.send_signaling_checked(
                    "share_stop",
                    json!({"shareEpoch":epoch,"reason":"user"}),
                );
            }
            return Err(err);
        }
        if let Ok(mut slot) = runtime.share_audio_pid.lock() {
            *slot = mac_app_pid;
        }
        if let Ok(mut sess) = runtime.session.write() {
            sess.local_share.hide_local_mirror = source_kind == ShareSourceKind::Display
                && runtime.capture.is_self_window_on_display(&source_id);
        }
        return Ok(runtime.ui_snapshot());
    }
    let preset = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        // Switching source MUST revoke any active remote control first.
        crate::remote_safety::revoke_locked(
            &mut sess,
            runtime.input.as_ref(),
            RevokeReason::SourceChanged,
        )?;
        if let Some(mut coord) = sess.coord.clone() {
            if coord.control.status != ControlCoordStatus::None {
                coord.control.status = ControlCoordStatus::None;
                coord.control.control_epoch = coord.control.control_epoch.saturating_add(1);
                coord.control.controller_peer_id = None;
                coord.control.granted_scope = SCOPE_NONE;
                sess.apply_coord_snapshot(coord);
            }
        }
        sess.coord
            .as_ref()
            .map(|c| c.share.preset_id)
            .unwrap_or_default()
    };

    let src = runtime
        .capture
        .start_capture(source_kind, &source_id, preset)
        .await?;
    if with_audio {
        runtime.audio.start_share_audio(mac_app_pid).await?;
    } else {
        runtime.audio.stop_share_audio().await?;
    }

    let hide_mirror = source_kind == ShareSourceKind::Display
        && runtime.capture.is_self_window_on_display(&source_id);
    let (width, height) = ll_capture::fit_source_dimensions_to_preset(&src, preset);
    if let Some(engine) = &runtime.real_media {
        let _ = engine.start_screen_video(width, height, preset).await;
    }

    if runtime.has_live_signaling() {
        runtime.send_signaling(
            "share_source_change",
            json!({
                "sourceKind": source_kind,
                "sourceDisplayId": if source_kind == ShareSourceKind::Display { Some(source_id.clone()) } else { None },
                "displayWidth": width,
                "displayHeight": height,
                "hasAudio": with_audio,
            }),
        );
    }

    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if !runtime.has_live_signaling() {
            if let Some(mut coord) = sess.coord.clone() {
                coord.state_epoch = coord.state_epoch.saturating_add(1);
                coord.share.source_kind = Some(source_kind);
                coord.share.source_display_id = if source_kind == ShareSourceKind::Display {
                    Some(source_id)
                } else {
                    None
                };
                coord.share.display_width = width;
                coord.share.display_height = height;
                coord.share.has_audio = with_audio;
                sess.apply_coord_snapshot(coord);
            }
        }
        sess.local_share.hide_local_mirror = hide_mirror;
        sess.ui_snapshot()
    };
    Ok(snap)
}

#[tauri::command]
pub async fn share_switch_source(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
) -> Result<AppUiSnapshot, LlError> {
    let snap =
        share_switch_source_impl(&runtime, source_kind, source_id, with_audio, mac_app_pid).await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub async fn share_stop_impl(runtime: &AppRuntime) -> Result<AppUiSnapshot, LlError> {
    // User intent to stop is immediate even while source change owns room_op.
    // Cut transmission and fence all ACK/prepare continuations before waiting.
    let stop = runtime.begin_user_share_stop()?;
    let _operation = runtime.room_op.lock().await;
    if !stop.is_current() {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let generation = *runtime.room_generation.borrow();
    share_stop_locked(runtime, generation).await
}

async fn share_stop_locked(
    runtime: &AppRuntime,
    generation: u64,
) -> Result<AppUiSnapshot, LlError> {
    runtime.stop_local_share().await;
    if *runtime.room_generation.borrow() != generation {
        return Err(LlError::new(ErrorCode::InvalidState));
    }

    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let local_epoch = sess
            .coord
            .as_ref()
            .filter(|c| {
                c.share.status == ShareCoordStatus::Active
                    && sess.self_peer_id.is_some()
                    && c.share.sharer_peer_id == sess.self_peer_id
            })
            .map(|c| c.share.share_epoch);
        if let Some(share_epoch) = local_epoch {
            crate::remote_safety::revoke_locked(
                &mut sess,
                runtime.input.as_ref(),
                RevokeReason::StopShare,
            )?;
            if runtime.has_live_signaling() {
                runtime.send_signaling_checked(
                    "share_stop",
                    json!({"shareEpoch":share_epoch,"reason":"user"}),
                )?;
            } else if let Some(mut coord) = sess.coord.clone() {
                coord.state_epoch = coord.state_epoch.saturating_add(1);
                coord.control = ControlCoordState {
                    control_epoch: coord.control.control_epoch.saturating_add(1),
                    ..ControlCoordState::default()
                };
                coord.share = ShareCoordState {
                    share_epoch,
                    ..ShareCoordState::default()
                };
                sess.apply_coord_snapshot(coord);
            }
        }
        sess.ui_snapshot()
    };
    runtime.refresh_wake_lock();
    runtime.record_event("info", "share.stopped", None);
    Ok(snap)
}

/// Reconfigure the exact existing source via the already-deployed share
/// stop/start protocol. Keep room_op held; a user stop still cuts transmission
/// immediately, and its pending barrier prevents a cancelled switch restarting.
pub async fn share_set_sender_preset_impl(
    runtime: &AppRuntime,
    preset_id: QualityPresetId,
) -> Result<AppUiSnapshot, LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    let generation = *runtime.room_generation.borrow();
    let snapshot = runtime.ui_snapshot();
    let coord = snapshot
        .coord
        .as_ref()
        .filter(|c| {
            snapshot.phase == RoomPhase::Active
                && c.share.status == ShareCoordStatus::Active
                && snapshot.self_peer_id.is_some()
                && c.share.sharer_peer_id == snapshot.self_peer_id
        })
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    let preset_id = effective_sender_preset(runtime, preset_id);
    if coord.share.preset_id == preset_id {
        return Ok(snapshot);
    }
    let source = runtime.capture.active_capture_source().ok_or_else(|| {
        LlError::with_detail(
            ErrorCode::InvalidState,
            "No active capture source; choose a source again",
        )
    })?;
    let with_audio = coord.share.has_audio;
    let mac_app_pid = *runtime
        .share_audio_pid
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    let old_epoch = coord.share.share_epoch;
    share_stop_locked(runtime, generation).await?;
    // The existing authoritative worker acknowledges idle with the previous
    // share epoch. Never steal the room if someone else starts sharing.
    let idle = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let current = runtime.ui_snapshot();
            if *runtime.room_generation.borrow() != generation || current.phase != RoomPhase::Active
            {
                return false;
            }
            let Some(coord) = current.coord else {
                return false;
            };
            if coord.share.share_epoch != old_epoch {
                return false;
            }
            // The signaling coordinator's share-stop transition is the
            // authority.  Some compatible coordinators update the share
            // state without advancing the room-wide state_epoch, so using
            // `state_epoch > old_state` as an ACK requirement can leave a
            // quality switch stuck for five seconds even though the room is
            // already idle.  The old epoch plus Idle status is sufficient:
            // the request was sent only after an active local share, and the
            // local sender/capture gate was cut before entering this loop.
            if coord.share.status == ShareCoordStatus::Idle {
                return true;
            }
            if coord.share.sharer_peer_id != current.self_peer_id {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or(false);
    if !idle {
        return Err(LlError::new(ErrorCode::ShareStartTimeout));
    }
    share_start_locked(
        runtime,
        preset_id,
        source.kind,
        source.id,
        with_audio,
        mac_app_pid,
        Some(generation),
    )
    .await
}

#[tauri::command]
pub async fn share_set_sender_preset(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    preset_id: QualityPresetId,
) -> Result<AppUiSnapshot, LlError> {
    let snap = share_set_sender_preset_impl(&runtime, preset_id).await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn share_stop(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = share_stop_impl(&runtime).await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

// Keep the native commands as authoritative as the UI; a stale/injected
// click must not start capture, approve someone else's request, or take over
// a remote share when signaling is reconnecting.
fn active_share_coord(snapshot: &AppUiSnapshot) -> Result<&RoomCoordSnapshot, LlError> {
    snapshot
        .coord
        .as_ref()
        .filter(|coord| {
            snapshot.phase == RoomPhase::Active
                && snapshot.self_peer_id.is_some()
                && coord.share.status == ShareCoordStatus::Active
                && coord.share.sharer_peer_id.is_some()
        })
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))
}

fn approved_swap_coord<'a>(
    snapshot: &'a AppUiSnapshot,
    swap_id: &str,
    now_ms: u64,
) -> Result<&'a RoomCoordSnapshot, LlError> {
    let coord = active_share_coord(snapshot)?;
    if coord.share.sharer_peer_id == snapshot.self_peer_id
        || !coord.share.pending_swap.as_ref().is_some_and(|p| {
            p.swap_id == swap_id
                && p.approved
                && p.expires_at_ms > now_ms
                && Some(&p.requester_peer_id) == snapshot.self_peer_id.as_ref()
        })
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    Ok(coord)
}

#[tauri::command]
pub async fn share_swap_request(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    target_share_epoch: ShareEpoch,
) -> Result<AppUiSnapshot, LlError> {
    let snapshot = runtime.ui_snapshot();
    let coord = active_share_coord(&snapshot)?;
    if coord.share.sharer_peer_id == snapshot.self_peer_id
        || coord.share.share_epoch != target_share_epoch
        || coord.share.pending_swap.is_some()
        || (runtime.real_media.is_some() && !runtime.has_live_signaling())
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    if runtime.has_live_signaling() {
        runtime.send_signaling_checked(
            "share_swap_req",
            json!({ "targetShareEpoch": target_share_epoch }),
        )?;
        return Ok(runtime.ui_snapshot());
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let self_id = sess
            .self_peer_id
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        if let Some(mut coord) = sess.coord.clone() {
            if coord.share.status != ShareCoordStatus::Active
                || coord.share.share_epoch != target_share_epoch
            {
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            coord.state_epoch = coord.state_epoch.saturating_add(1);
            coord.share.pending_swap = Some(PendingSwapState {
                swap_id: Uuid::now_v7().to_string(),
                requester_peer_id: self_id,
                expires_at_ms: AppRuntime::now_ms().saturating_add(REQUEST_TTL_MS),
                approved: false,
            });
            sess.apply_coord_snapshot(coord);
        }
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn share_swap_decide(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    swap_id: String,
    decision: String,
) -> Result<AppUiSnapshot, LlError> {
    let snapshot = runtime.ui_snapshot();
    let coord = active_share_coord(&snapshot)?;
    if coord.share.sharer_peer_id != snapshot.self_peer_id
        || !matches!(decision.as_str(), "approve" | "reject")
        || !coord.share.pending_swap.as_ref().is_some_and(|p| {
            p.swap_id == swap_id && !p.approved && p.expires_at_ms > AppRuntime::now_ms()
        })
        || (runtime.real_media.is_some() && !runtime.has_live_signaling())
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    if runtime.has_live_signaling() {
        runtime.send_signaling_checked(
            "share_swap_decide",
            json!({ "swapId": swap_id, "decision": decision }),
        )?;
        return Ok(runtime.ui_snapshot());
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if let Some(mut coord) = sess.coord.clone() {
            if coord
                .share
                .pending_swap
                .as_ref()
                .is_none_or(|p| p.swap_id != swap_id)
            {
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            coord.state_epoch = coord.state_epoch.saturating_add(1);
            match decision.as_str() {
                "approve" => {
                    if let Some(ref mut pending) = coord.share.pending_swap {
                        pending.approved = true;
                        pending.expires_at_ms = AppRuntime::now_ms().saturating_add(REQUEST_TTL_MS);
                    }
                }
                "reject" => {
                    coord.share.pending_swap = None;
                }
                _ => return Err(LlError::new(ErrorCode::InvalidState)),
            }
            sess.apply_coord_snapshot(coord);
        }
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn share_swap_commit(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    swap_id: String,
    preset_id: QualityPresetId,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = share_swap_commit_impl(
        &runtime,
        swap_id,
        preset_id,
        source_kind,
        source_id,
        with_audio,
        mac_app_pid,
    )
    .await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

// Caller owns room_op. A same-generation user stop or rejected prepare
// still needs to release this staging pipeline. Generation invalidation
// has already cut the sender and queued shutdown_room_locked; leave that
// full teardown to its owner instead of mutating the next room's state.
async fn cleanup_failed_swap_locked(runtime: &AppRuntime, token: (u64, u64)) {
    if *runtime.room_generation.borrow() == token.0 {
        runtime.stop_local_share().await;
    }
}

fn cancel_failed_swap(runtime: &AppRuntime, token: (u64, u64), swap_id: &str) {
    let _ = runtime.with_current_room_sync(token.0, || {
        let _ = runtime.send_signaling_checked("share_swap_cancel", json!({"swapId":swap_id}));
    });
}

pub async fn share_swap_commit_impl(
    runtime: &AppRuntime,
    swap_id: String,
    preset_id: QualityPresetId,
    source_kind: ShareSourceKind,
    source_id: String,
    with_audio: bool,
    mac_app_pid: Option<u32>,
) -> Result<AppUiSnapshot, LlError> {
    let _operation = runtime
        .room_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    let snapshot = runtime.ui_snapshot();
    let prior = approved_swap_coord(&snapshot, &swap_id, AppRuntime::now_ms())?.clone();
    let live = runtime.has_live_signaling();
    if runtime.real_media.is_some() && !live {
        return Err(LlError::new(ErrorCode::InvalidState));
    }

    let token = runtime.begin_share_transition()?;
    let expected_epoch = prior.share.share_epoch.saturating_add(1);
    let preset_id = effective_sender_preset(runtime, preset_id);
    let prepared = configure_share_pipeline(
        runtime,
        token,
        source_kind,
        &source_id,
        preset_id,
        with_audio,
        mac_app_pid,
    )
    .await;

    // Acquiring permissions, choosing a source and starting capture can take
    // time. Revalidate consent, old ownership and the actual source immediately
    // before submitting the atomic commit. Until ACK the sending gate is closed.
    let still_approved = || {
        let current = runtime.ui_snapshot();
        runtime.share_transition_current(token)
            && approved_swap_coord(&current, &swap_id, AppRuntime::now_ms()).is_ok_and(|coord| {
                coord.share.share_epoch == prior.share.share_epoch
                    && coord.share.sharer_peer_id == prior.share.sharer_peer_id
                    && current.self_peer_id == snapshot.self_peer_id
            })
            && runtime
                .capture
                .active_capture_source()
                .is_some_and(|src| src.kind == source_kind && src.id == source_id)
            && (!with_audio
                || !runtime
                    .native_audio
                    .as_ref()
                    .is_some_and(|p| !p.is_share_audio_active()))
    };
    let (width, height) = match prepared {
        Ok(dims) if still_approved() => dims,
        Ok(_) => {
            cleanup_failed_swap_locked(runtime, token).await;
            if live {
                cancel_failed_swap(runtime, token, &swap_id);
            }
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        Err(err) => {
            cleanup_failed_swap_locked(runtime, token).await;
            if live {
                cancel_failed_swap(runtime, token, &swap_id);
            }
            return Err(err);
        }
    };
    if live {
        let sent = runtime.with_current_room_sync(token.0, || {
            if !still_approved() {
                return Err(LlError::new(ErrorCode::InvalidState));
            }
            runtime.send_signaling_checked("share_swap_commit",json!({
            "swapId":swap_id,"presetId":preset_id,"sourceKind":source_kind,
            "sourceDisplayId":if source_kind==ShareSourceKind::Display {Some(source_id.clone())} else {None},
            "displayWidth":width,"displayHeight":height,"hasAudio":with_audio
            }))
        }).unwrap_or_else(|| Err(LlError::new(ErrorCode::InvalidState)));
        if let Err(err) = sent {
            cleanup_failed_swap_locked(runtime, token).await;
            cancel_failed_swap(runtime, token, &swap_id);
            return Err(err);
        }
        let committed = wait_for_share_ack(
            runtime,
            token,
            expected_epoch,
            prior.state_epoch,
            source_kind,
            &source_id,
            width,
            height,
            with_audio,
        )
        .await;
        if !committed {
            cleanup_failed_swap_locked(runtime, token).await;
            let _ = runtime.with_current_room_sync(token.0, || {
                // A successfully processed but delayed commit ACK must not
                // leave the room advertising a dead capture. Stop only the
                // exact new epoch (the server also verifies sender ownership).
                // If commit was rejected, cancel the pending request instead.
                let current = runtime.ui_snapshot();
                if current.coord.as_ref().is_some_and(|coord| {
                    coord.share.share_epoch == expected_epoch
                        && coord.share.sharer_peer_id == current.self_peer_id
                }) {
                    let _ = runtime.send_signaling_checked(
                        "share_stop",
                        json!({"shareEpoch":expected_epoch,"reason":"source_closed"}),
                    );
                } else {
                    let _ = runtime
                        .send_signaling_checked("share_swap_cancel", json!({"swapId":swap_id}));
                    // The coordinator may have accepted the commit but its ACK
                    // has not arrived locally yet. Exact new epoch/owner checks
                    // prevent this redundant stop from affecting the old share.
                    let _ = runtime.send_signaling_checked(
                        "share_stop",
                        json!({"shareEpoch":expected_epoch,"reason":"source_closed"}),
                    );
                }
            });
            return Err(LlError::new(ErrorCode::ShareStartTimeout));
        }
        // The prepare phase can negotiate a video encoder before we own the
        // share. The old epoch's keyframe is not usable by the new viewer;
        // request a fresh IDR only after the matched ACK opens the sender.
        if runtime.share_transition_current(token) {
            if let Some(engine) = &runtime.real_media {
                if engine.share_epoch() == expected_epoch {
                    let _ = engine.request_keyframe().await;
                }
            }
        }
    } else {
        // The isolated/mock runtime follows the same two-phase ownership
        // change without starting an ordinary share (which rejects active shares).
        let applied = runtime.with_current_room_sync(token.0, || {
            if !runtime.share_transition_current(token) {
                return false;
            }
            let current = runtime.ui_snapshot();
            let Ok(coord) = approved_swap_coord(&current, &swap_id, AppRuntime::now_ms()) else {
                return false;
            };
            if coord.share.share_epoch != prior.share.share_epoch
                || coord.share.sharer_peer_id != prior.share.sharer_peer_id
            {
                return false;
            }
            let mut coord = coord.clone();
            coord.state_epoch = coord.state_epoch.saturating_add(1);
            coord.control = ControlCoordState {
                control_epoch: coord.control.control_epoch.saturating_add(1),
                ..ControlCoordState::default()
            };
            coord.share = ShareCoordState {
                status: ShareCoordStatus::Active,
                share_epoch: expected_epoch,
                sharer_peer_id: current.self_peer_id,
                preset_id,
                source_kind: Some(source_kind),
                source_display_id: (source_kind == ShareSourceKind::Display)
                    .then(|| source_id.clone()),
                display_width: width,
                display_height: height,
                has_audio: with_audio,
                pending_swap: None,
            };
            runtime.apply_authoritative_snapshot(coord);
            true
        });
        if applied != Some(true) {
            cleanup_failed_swap_locked(runtime, token).await;
            return Err(LlError::new(ErrorCode::InvalidState));
        }
    }
    runtime
        .with_current_room_sync(token.0, || {
            if let Ok(mut slot) = runtime.share_audio_pid.lock() {
                *slot = mac_app_pid;
            }
            if let Ok(mut sess) = runtime.session.write() {
                sess.local_share.hide_local_mirror = source_kind == ShareSourceKind::Display
                    && runtime.capture.is_self_window_on_display(&source_id);
            }
            runtime.refresh_wake_lock();
            runtime.ui_snapshot()
        })
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))
}

#[tauri::command]
pub async fn share_swap_cancel(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    swap_id: String,
) -> Result<AppUiSnapshot, LlError> {
    let snapshot = runtime.ui_snapshot();
    let coord = active_share_coord(&snapshot)?;
    if !coord.share.pending_swap.as_ref().is_some_and(|p| {
        p.swap_id == swap_id
            && Some(&p.requester_peer_id) == snapshot.self_peer_id.as_ref()
            && p.expires_at_ms > AppRuntime::now_ms()
    }) || (runtime.real_media.is_some() && !runtime.has_live_signaling())
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    if runtime.has_live_signaling() {
        runtime.send_signaling_checked("share_swap_cancel", json!({ "swapId": swap_id }))?;
        return Ok(runtime.ui_snapshot());
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if let Some(mut coord) = sess.coord.clone() {
            if coord
                .share
                .pending_swap
                .as_ref()
                .is_some_and(|p| p.swap_id == swap_id)
            {
                coord.state_epoch = coord.state_epoch.saturating_add(1);
                coord.share.pending_swap = None;
                sess.apply_coord_snapshot(coord);
            }
        }
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn share_takeover_coord(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "共享接管尚未通过真实验收",
        ));
    }
    if runtime.has_live_signaling() {
        runtime.send_signaling(
            "share_takeover_coord",
            json!({ "reason": "orphan_recovery" }),
        );
        return Ok(runtime.ui_snapshot());
    }
    let snap = share_stop_impl(&runtime).await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn share_set_viewer_preset(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    max_preset_id: Option<QualityPresetId>,
) -> Result<AppUiSnapshot, LlError> {
    let (snap, sharer_and_epoch) = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        sess.set_viewer_max_preset(max_preset_id);
        let target = sess.coord.as_ref().and_then(|c| {
            if c.share.status == ShareCoordStatus::Active {
                c.share
                    .sharer_peer_id
                    .clone()
                    .map(|id| (id, c.share.share_epoch))
            } else {
                None
            }
        });
        (sess.ui_snapshot(), target)
    };
    if let (Some(preset), Some((sharer_id, share_epoch))) = (max_preset_id, sharer_and_epoch) {
        let _ = runtime
            .media
            .send_ctrl_reliable(
                &sharer_id,
                &CtrlReliableMsg::ViewerQualityPref {
                    share_epoch,
                    max_preset_id: preset,
                },
            )
            .await;
    }
    emit_snapshot(&app, &snap);
    Ok(snap)
}

/// Raw IPC body avoids decimal JSON-array expansion on every compressed frame.
fn send_video_packet(
    channel: &Channel<Response>,
    packet: &ll_proto::VideoFramePacket,
) -> tauri::Result<()> {
    channel.send(Response::new(packet.encode()))
}

// Tauri's Channel queues raw bodies before the WebView fetch completes and
// delivers strictly in index order. Keep the native outstanding window
// bounded independently of WebCodecs' decoder queue.
// Eight frames cover up to ~133 ms at 60 fps (observed ACK age 125 ms).
// Both count and age limits remain independent of payload size.
const VIDEO_IPC_MAX_PENDING: usize = 8;
const VIDEO_IPC_MAX_AGE_MS: u64 = 150;
const VIDEO_IPC_MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;
const VIDEO_IPC_STUCK_MS: u64 = 500;

#[derive(Default)]
pub struct VideoIpcFlow {
    subscription: u32,
    room_generation: u64,
    pending: std::collections::VecDeque<(std::time::Instant, usize)>,
    pending_bytes: usize,
    sent: u64,
    consumed: u64,
    dropped_frames: u64,
    dropped_window: u64,
    dropped_bytes: u64,
    dropped_age: u64,
    dropped_waiting_keyframe: u64,
    dropped_poisoned: u64,
    max_ack_age_ms: u64,
    max_dispatch_us: u64,
    dispatch_failed: u64,
    renderer: Option<FrontendVideoLatency>,
    renderer_at: Option<std::time::Instant>,
    awaiting_keyframe: bool,
    poisoned: bool,
}

impl VideoIpcFlow {
    fn new(subscription: u32, room_generation: u64) -> Self {
        Self {
            subscription,
            room_generation,
            awaiting_keyframe: true,
            ..Self::default()
        }
    }

    fn admit(&mut self, keyframe: bool, bytes: usize, now: std::time::Instant) -> bool {
        let reason = if self.poisoned {
            Some(&mut self.dropped_poisoned)
        } else if self
            .oldest_pending_ms(now)
            .is_some_and(|age| age >= VIDEO_IPC_MAX_AGE_MS)
        {
            Some(&mut self.dropped_age)
        } else if self.pending.len() >= VIDEO_IPC_MAX_PENDING {
            Some(&mut self.dropped_window)
        } else if self.pending_bytes.saturating_add(bytes) > VIDEO_IPC_MAX_PENDING_BYTES {
            Some(&mut self.dropped_bytes)
        } else if self.awaiting_keyframe && !keyframe {
            Some(&mut self.dropped_waiting_keyframe)
        } else {
            None
        };
        if let Some(reason) = reason {
            *reason = reason.saturating_add(1);
            self.awaiting_keyframe = true;
            self.dropped_frames = self.dropped_frames.saturating_add(1);
            return false;
        }
        true
    }

    /// Reserve capacity before handing a frame to the dispatcher. Count and
    /// bytes include both queued Rust frames and outstanding WebView bodies.
    fn mark_enqueued(&mut self, at: std::time::Instant, keyframe: bool, bytes: usize) {
        self.pending.push_back((at, bytes));
        self.pending_bytes += bytes;
        if keyframe {
            self.awaiting_keyframe = false;
        }
    }

    /// Only dispatched Channel indices can be acknowledged, not queued frames.
    fn mark_dispatching(&mut self) {
        self.sent = self.sent.saturating_add(1);
    }

    fn queued(&self) -> usize {
        self.pending
            .len()
            .saturating_sub(self.sent.saturating_sub(self.consumed) as usize)
    }

    /// Poisoning requires a new Channel, so release all undispatched payload
    /// reservations. Dispatched indices remain for legitimate cumulative ACKs.
    fn discard_queued(&mut self, stale: bool) {
        let queued = self.queued();
        for _ in 0..queued {
            if let Some((_, bytes)) = self.pending.pop_back() {
                self.pending_bytes = self.pending_bytes.saturating_sub(bytes);
            }
        }
        let count = queued as u64;
        self.dropped_frames = self.dropped_frames.saturating_add(count);
        if stale {
            self.dropped_age = self.dropped_age.saturating_add(count);
        } else {
            self.dropped_poisoned = self.dropped_poisoned.saturating_add(count);
        }
        self.poisoned = true;
        self.awaiting_keyframe = true;
    }

    fn acknowledge(&mut self, consumed: u64, now: std::time::Instant) -> Result<(), LlError> {
        // A cumulative acknowledgement may repeat but may not acknowledge a
        // message that was never sent on this subscription.
        if consumed > self.sent {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if consumed <= self.consumed {
            return Ok(());
        }
        for _ in self.consumed..consumed {
            if let Some((at, bytes)) = self.pending.pop_front() {
                self.pending_bytes = self.pending_bytes.saturating_sub(bytes);
                self.max_ack_age_ms = self
                    .max_ack_age_ms
                    .max(now.saturating_duration_since(at).as_millis() as u64);
            }
        }
        self.consumed = consumed;
        Ok(())
    }

    fn oldest_pending_ms(&self, now: std::time::Instant) -> Option<u64> {
        self.pending
            .front()
            .map(|(at, _)| now.saturating_duration_since(*at).as_millis() as u64)
    }

    fn diagnostics(&self, now: std::time::Instant) -> serde_json::Value {
        self.diagnostics_for_generation(now, self.room_generation)
    }

    fn diagnostics_for_generation(&self, now: std::time::Instant, current_room_generation: u64) -> serde_json::Value {
        let age = self.oldest_pending_ms(now);
        let stale_room_generation = self.room_generation != current_room_generation;
        let renderer_sample_age_ms = self
            .renderer_at
            .map(|at| now.saturating_duration_since(at).as_millis() as u64);
        json!({
            "consumed":self.consumed,
            "inFlight":self.pending.len(),
            "pendingBytes":self.pending_bytes,
            "oldestPendingMs":age,
            "maxAckAgeMs":self.max_ack_age_ms,
            "droppedFrames":self.dropped_frames,
            "droppedWindow":self.dropped_window,
            "droppedBytes":self.dropped_bytes,
            "droppedAge":self.dropped_age,
            "droppedWaitingKeyframe":self.dropped_waiting_keyframe,
            "droppedPoisoned":self.dropped_poisoned,
            "queued":self.queued(),
            "maxDispatchUs":self.max_dispatch_us,
            "dispatchFailed":self.dispatch_failed,
            "rendererSampleAgeMs":renderer_sample_age_ms,
            "renderer":self.renderer.as_ref().filter(|_| renderer_sample_age_ms.is_some_and(|age| age < 1_000)),
            "awaitingKeyframe":self.awaiting_keyframe,
            "roomGeneration":self.room_generation,
            "staleRoomGeneration":stale_room_generation,
            "needsReattach":stale_room_generation || self.poisoned || age.is_some_and(|age| age >= VIDEO_IPC_STUCK_MS),
        })
    }
}

pub fn video_ipc_diagnostics(runtime: &AppRuntime) -> serde_json::Value {
    runtime
        .video_ipc_flow
        .lock()
        .ok()
        .filter(|flow| {
            flow.subscription == runtime.video_channel_generation.load(Ordering::Acquire)
        })
        .map(|flow| flow.diagnostics_for_generation(std::time::Instant::now(), *runtime.room_generation.borrow()))
        .unwrap_or(serde_json::Value::Null)
}

#[tauri::command]
pub fn video_ack_channel(
    runtime: State<'_, Arc<AppRuntime>>,
    share_epoch: ShareEpoch,
    subscription: u32,
    consumed: u64,
    renderer: Option<FrontendVideoLatency>,
) -> Result<serde_json::Value, LlError> {
    runtime.validate_video_epoch(share_epoch)?;
    let mut flow = runtime
        .video_ipc_flow
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    if subscription != flow.subscription
        || subscription != runtime.video_channel_generation.load(Ordering::Acquire)
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let now = std::time::Instant::now();
    if flow.room_generation != *runtime.room_generation.borrow() {
        return Ok(flow.diagnostics_for_generation(now, *runtime.room_generation.borrow()));
    }
    flow.acknowledge(consumed, now)?;
    if let Some(renderer) = renderer {
        flow.renderer = Some(renderer);
        flow.renderer_at = Some(now);
    }
    Ok(flow.diagnostics(now))
}

fn video_attach_channel_impl(
    runtime: &Arc<AppRuntime>,
    share_epoch: ShareEpoch,
    on_frame: Channel<Response>,
) -> Result<u32, LlError> {
    let _lock = runtime
        .video_channel_op
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    runtime.validate_video_epoch(share_epoch)?;
    let room_generation = *runtime.room_generation.borrow();
    let subscription = runtime
        .video_channel_generation
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    runtime.video_channel_sent.store(0, Ordering::Release);
    runtime.video_channel_failed.store(0, Ordering::Release);
    *runtime
        .video_ipc_flow
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))? = VideoIpcFlow::new(subscription, room_generation);
    let weak = Arc::downgrade(runtime);
    // Never call WebView eval synchronously on the native WebRTC decoder
    // thread. This queue shares the existing flow window: admission reserves
    // count/bytes for both Rust queue and pending WebView Channel bodies.
    let (dispatch_tx, mut dispatch_rx) = tokio::sync::mpsc::channel::<(
        ll_proto::VideoFramePacket,
        std::time::Instant,
    )>(VIDEO_IPC_MAX_PENDING);
    let dispatch_weak = weak.clone();
    tauri::async_runtime::spawn(async move {
        while let Some((pkt, queued_at)) = dispatch_rx.recv().await {
            let Some(rt) = dispatch_weak.upgrade() else {
                break;
            };
            if rt.video_channel_generation.load(Ordering::Acquire) != subscription
                || *rt.room_generation.borrow() != room_generation
                || rt.validate_video_epoch(share_epoch).is_err()
            {
                break;
            }
            {
                let Ok(mut flow) = rt.video_ipc_flow.lock() else {
                    break;
                };
                if flow.subscription != subscription
                    || rt.video_channel_generation.load(Ordering::Acquire) != subscription
                    || flow.poisoned
                {
                    break;
                }
                // Do not play catch-up on frames blocked behind a stalled
                // platform WebView. Reattach rather than replay old deltas.
                if queued_at.elapsed().as_millis() >= u128::from(VIDEO_IPC_MAX_AGE_MS) {
                    flow.discard_queued(true);
                    break;
                }
                // ACK may arrive as soon as eval reaches the WebView: mark the
                // index before dispatch, but never hold the flow lock in eval.
                flow.mark_dispatching();
            }
            let started = std::time::Instant::now();
            let result = send_video_packet(&on_frame, &pkt);
            let dispatch_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            let Ok(mut flow) = rt.video_ipc_flow.lock() else {
                break;
            };
            if flow.subscription != subscription
                || rt.video_channel_generation.load(Ordering::Acquire) != subscription
            {
                break;
            }
            flow.max_dispatch_us = flow.max_dispatch_us.max(dispatch_us);
            if result.is_err() {
                // A failed Channel index would block every subsequent index.
                flow.dispatch_failed = flow.dispatch_failed.saturating_add(1);
                flow.discard_queued(false);
                let failures = rt.video_channel_failed.fetch_add(1, Ordering::Relaxed) + 1;
                if failures == 1 {
                    eprintln!("[LightLive] video IPC delivery failed");
                }
                break;
            }
            let sent = rt.video_channel_sent.fetch_add(1, Ordering::Relaxed) + 1;
            if sent == 1 {
                eprintln!("[LightLive] video IPC first packet sent (epoch={share_epoch})");
            }
        }
    });
    // set_encoded_video_callback may synchronously replay the cached IDR
    // from an earlier GOP. That is not a continuous stream: its intervening
    // delta frames were not delivered to this subscription. Wait for a new IDR
    // after attachment instead of accidentally decoding disconnected deltas.
    let live_only = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback_live = Arc::clone(&live_only);
    runtime
        .media
        .set_encoded_video_callback(Some(Arc::new(move |mut pkt| {
            if !callback_live.load(Ordering::Acquire) {
                return;
            }
            let Some(rt) = weak.upgrade() else {
                return;
            };
            if rt.video_channel_generation.load(Ordering::Acquire) != subscription
                || *rt.room_generation.borrow() != room_generation
                || pkt.share_epoch != share_epoch
                || rt.validate_video_epoch(share_epoch).is_err()
            {
                return;
            }
            let Ok(mut flow) = rt.video_ipc_flow.lock() else {
                return;
            };
            if flow.subscription != subscription
                || rt.video_channel_generation.load(Ordering::Acquire) != subscription
            {
                return;
            }
            let keyframe = pkt.flags & ll_proto::VIDEO_FLAG_KEYFRAME != 0;
            let bytes = pkt
                .payload
                .len()
                .saturating_add(ll_proto::VIDEO_FRAME_HEADER_LEN);
            let at = std::time::Instant::now();
            if !flow.admit(keyframe, bytes, at) {
                return;
            }
            // After dropping an encoded delta, none of its dependent pictures
            // are safe to decode. A fresh complete keyframe resets the WebView
            // decoder, including any old queued outputs.
            if flow.awaiting_keyframe && keyframe {
                pkt.flags |= ll_proto::VIDEO_FLAG_CONFIG_RESET;
            }
            if dispatch_tx.try_send((pkt, at)).is_ok() {
                flow.mark_enqueued(at, keyframe, bytes);
            } else {
                // Normally impossible: the queue is no larger than the flow
                // window. Fail closed if its dispatcher is gone.
                flow.dropped_frames = flow.dropped_frames.saturating_add(1);
                flow.dropped_poisoned = flow.dropped_poisoned.saturating_add(1);
                flow.discard_queued(false);
            }
        })));
    live_only.store(true, Ordering::Release);
    // The callback intentionally drops any cached IDR replayed before
    // `live_only` became true. Request a fresh IDR now, otherwise the receiver
    // can see only dependent deltas and remain permanently awaitingKeyframe.
    let media_for_keyframe = Arc::clone(&runtime.media);
    tauri::async_runtime::spawn(async move {
        let _ = media_for_keyframe.request_keyframe().await;
    });
    Ok(subscription)
}

/// Latest local-only preview; never subscribes to or sends a WebRTC video frame.
#[tauri::command]
pub fn video_local_preview(
    runtime: State<'_, Arc<AppRuntime>>,
    share_epoch: ShareEpoch,
) -> Response {
    Response::new(
        runtime
            .local_preview_packet(share_epoch)
            .unwrap_or_default(),
    )
}

#[tauri::command]
pub async fn video_attach_channel(
    runtime: State<'_, Arc<AppRuntime>>,
    share_epoch: ShareEpoch,
    on_frame: Channel<Response>,
) -> Result<u32, LlError> {
    video_attach_channel_impl(&runtime, share_epoch, on_frame)
}

#[tauri::command]
pub fn video_detach_channel(runtime: State<'_, Arc<AppRuntime>>, subscription: u32) {
    runtime.detach_video_channel(Some(subscription));
}

#[tauri::command]
pub fn video_channel_stats(runtime: State<'_, Arc<AppRuntime>>) -> serde_json::Value {
    json!({"subscription":runtime.video_channel_generation.load(Ordering::Acquire),
        "sent":runtime.video_channel_sent.load(Ordering::Relaxed),
        "failed":runtime.video_channel_failed.load(Ordering::Relaxed)})
}

pub async fn video_request_keyframe_impl(
    runtime: &AppRuntime,
    share_epoch: ShareEpoch,
) -> Result<(), LlError> {
    runtime.validate_video_epoch(share_epoch)?;
    runtime.media.request_keyframe().await
}

#[tauri::command]
pub async fn video_request_keyframe(
    runtime: State<'_, Arc<AppRuntime>>,
    share_epoch: ShareEpoch,
) -> Result<(), LlError> {
    video_request_keyframe_impl(&runtime, share_epoch).await
}

// ============================================================================
// 6. Safe Remote Control
// ============================================================================

#[tauri::command]
pub async fn ctrl_request(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    target_peer_id: PeerId,
    requested_scope: ControlScopeMask,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        let snap = runtime.ui_snapshot();
        let target = snap
            .coord
            .as_ref()
            .and_then(|c| c.peers.iter().find(|p| p.peer_id == target_peer_id));
        if snap.phase != RoomPhase::Active
            || requested_scope != SCOPE_KM
            || !target.is_some_and(|p| p.capabilities.can_be_controlled_km)
        {
            return Err(LlError::new(ErrorCode::CtrlPrivilegeEscalation));
        }
    }
    if runtime.has_live_signaling() {
        runtime.send_signaling_checked(
            "ctrl_req",
            json!({ "targetPeerId": target_peer_id, "requestedScope": requested_scope }),
        )?;
        return Ok(runtime.ui_snapshot());
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let self_id = sess
            .self_peer_id
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let now_ms = AppRuntime::now_ms();
        sess.guard.can_accept_request_from(&self_id, now_ms)?;
        if let Some(mut coord) = sess.coord.clone() {
            if coord.share.status == ShareCoordStatus::Active
                && coord.share.sharer_peer_id.as_deref() != Some(target_peer_id.as_str())
            {
                return Err(LlError::new(ErrorCode::CtrlConflictSharer));
            }
            coord.state_epoch = coord.state_epoch.saturating_add(1);
            coord.control.status = ControlCoordStatus::Pending;
            coord.control.pending_request = Some(PendingControlRequest {
                request_id: Uuid::now_v7().to_string(),
                requester_peer_id: self_id,
                target_peer_id,
                requested_scope,
                expires_at_ms: now_ms.saturating_add(REQUEST_TTL_MS),
            });
            sess.apply_coord_snapshot(coord);
        }
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_cancel(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    request_id: String,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.has_live_signaling() {
        runtime.send_signaling("ctrl_cancel", json!({ "requestId": request_id }));
        return Ok(runtime.ui_snapshot());
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if let Some(mut coord) = sess.coord.clone() {
            if coord
                .control
                .pending_request
                .as_ref()
                .is_some_and(|r| r.request_id == request_id)
            {
                coord.state_epoch = coord.state_epoch.saturating_add(1);
                coord.control.status = ControlCoordStatus::None;
                coord.control.pending_request = None;
                sess.apply_coord_snapshot(coord);
            }
        }
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_decide(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    request_id: String,
    decision: String,
    granted_scope: ControlScopeMask,
    display_id: Option<String>,
    block_future: Option<bool>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        let _operation = runtime
            .room_op
            .try_lock()
            .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
        let snap = runtime.ui_snapshot();
        let coord = snap
            .coord
            .as_ref()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let pending = coord
            .control
            .pending_request
            .as_ref()
            .filter(|p| {
                p.request_id == request_id
                    && Some(&p.target_peer_id) == snap.self_peer_id.as_ref()
                    && p.expires_at_ms > AppRuntime::now_ms()
            })
            .ok_or_else(|| LlError::new(ErrorCode::CtrlRequestTimeout))?;
        if !matches!(
            decision.as_str(),
            "approve" | "reject" | "downgrade_share_only"
        ) || (granted_scope & !pending.requested_scope) != 0
        {
            return Err(LlError::new(ErrorCode::CtrlPrivilegeEscalation));
        }
        let mut payload = json!({"requestId":request_id,"decision":decision,"grantedScope": if decision=="approve" {granted_scope} else {SCOPE_NONE},
            "blockFuture":block_future.unwrap_or(false)});
        let new_share = coord.share.status == ShareCoordStatus::Idle && decision != "reject";
        if decision == "reject" {
            runtime.send_signaling_checked("ctrl_decide", payload)?;
            return Ok(runtime.ui_snapshot());
        }
        let display = if new_share {
            display_id.ok_or_else(|| LlError::new(ErrorCode::CtrlWindowOnlyDeny))?
        } else {
            if coord.share.sharer_peer_id != snap.self_peer_id
                || coord.share.source_kind != Some(ShareSourceKind::Display)
            {
                return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
            }
            let actual = coord
                .share
                .source_display_id
                .clone()
                .ok_or_else(|| LlError::new(ErrorCode::CtrlWindowOnlyDeny))?;
            if display_id.is_some_and(|id| id != actual) {
                return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
            }
            actual
        };
        let share_token = if new_share {
            Some(runtime.begin_share_transition()?)
        } else {
            None
        };
        let share_epoch = coord.share.share_epoch.saturating_add(u32::from(new_share));
        let expected_epoch = coord.control.control_epoch.saturating_add(1);
        if decision == "approve" {
            runtime
                .prepare_control_grant(
                    pending.requester_peer_id.clone(),
                    granted_scope,
                    &display,
                    share_epoch,
                    expected_epoch,
                )
                .await?;
        }
        if new_share {
            let requested = runtime
                .settings
                .read()
                .map(|s| s.audio.default_share_preset)
                .unwrap_or_default();
            let preset = effective_sender_preset(&runtime, requested);
            match configure_share_pipeline(
                &runtime,
                share_token.ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                ShareSourceKind::Display,
                &display,
                preset,
                false,
                None,
            )
            .await
            {
                Ok((width, height)) => {
                    payload["sharePayload"] = json!({"presetId":preset,"sourceKind":"display","sourceDisplayId":display,"displayWidth":width,"displayHeight":height,"hasAudio":false})
                }
                Err(err) => {
                    runtime.stop_local_share().await;
                    return Err(err);
                }
            }
        }
        if share_token.is_some_and(|token| !runtime.share_transition_current(token))
            || (decision == "approve" && !runtime.has_pending_local_grant(expected_epoch))
        {
            if new_share {
                runtime.stop_local_share().await;
            }
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if let Err(err) = runtime.send_signaling_checked("ctrl_decide", payload.clone()) {
            runtime.clear_local_grant();
            if new_share {
                runtime.stop_local_share().await;
            }
            return Err(err);
        }
        let accepted = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let snap = runtime.ui_snapshot();
                if snap.phase != RoomPhase::Active {
                    return false;
                }
                if let Some(c) = snap.coord.as_ref() {
                    if decision == "approve"
                        && c.control.status == ControlCoordStatus::Active
                        && c.control.control_epoch == expected_epoch
                    {
                        return runtime
                            .session
                            .read()
                            .map(|s| {
                                s.guard.status == ll_room::GuardStatus::Active
                                    && s.guard.control_epoch == expected_epoch
                            })
                            .unwrap_or(false);
                    }
                    if decision == "downgrade_share_only"
                        && c.share.sharer_peer_id == snap.self_peer_id
                        && c.share.status == ShareCoordStatus::Active
                        && c.control.pending_request.is_none()
                    {
                        return true;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or(false);
        if !accepted {
            runtime.clear_local_grant();
            if new_share {
                runtime.stop_local_share().await;
            }
            return Err(LlError::new(ErrorCode::CtrlRequestTimeout));
        }
        if let Some(token) = share_token {
            let width = payload["sharePayload"]["displayWidth"]
                .as_u64()
                .unwrap_or(0) as u32;
            let height = payload["sharePayload"]["displayHeight"]
                .as_u64()
                .unwrap_or(0) as u32;
            if !runtime.open_share_if_current(
                token,
                share_epoch,
                coord.state_epoch.saturating_add(1),
                ShareSourceKind::Display,
                &display,
                width,
                height,
                false,
            ) {
                runtime.clear_local_grant();
                runtime.stop_local_share().await;
                return Err(LlError::new(ErrorCode::ShareStartTimeout));
            }
        }
        return Ok(runtime.ui_snapshot());
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let now_ms = AppRuntime::now_ms();
        let mut coord = sess
            .coord
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let pending = coord
            .control
            .pending_request
            .clone()
            .filter(|r| r.request_id == request_id)
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;

        match decision.as_str() {
            "reject" => {
                sess.guard.record_rejection(
                    pending.requester_peer_id,
                    now_ms,
                    block_future.unwrap_or(false),
                );
                coord.control.status = ControlCoordStatus::None;
                coord.control.pending_request = None;
            }
            "downgrade_share_only" => {
                coord.control.status = ControlCoordStatus::None;
                coord.control.pending_request = None;
            }
            "approve" => {
                if (granted_scope & !pending.requested_scope) != 0 || granted_scope == SCOPE_NONE {
                    return Err(LlError::new(ErrorCode::CtrlPrivilegeEscalation));
                }
                if (granted_scope & SCOPE_KM) != 0 && display_id.is_none() {
                    return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
                }
                coord.control.status = ControlCoordStatus::Active;
                coord.control.control_epoch = coord.control.control_epoch.saturating_add(1);
                coord.control.host_peer_id = sess.self_peer_id.clone();
                coord.control.controller_peer_id = Some(pending.requester_peer_id);
                coord.control.granted_scope = granted_scope;
                coord.control.pending_request = None;
            }
            _ => return Err(LlError::new(ErrorCode::InvalidState)),
        }
        coord.state_epoch = coord.state_epoch.saturating_add(1);
        sess.apply_coord_snapshot(coord);
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_grant_direct(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    controller_peer_id: PeerId,
    granted_scope: ControlScopeMask,
    display_id: Option<String>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        let _operation = runtime
            .room_op
            .try_lock()
            .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
        let snap = runtime.ui_snapshot();
        let coord = snap
            .coord
            .as_ref()
            .filter(|c| {
                c.share.status == ShareCoordStatus::Active
                    && c.share.sharer_peer_id == snap.self_peer_id
                    && c.share.source_kind == Some(ShareSourceKind::Display)
                    && c.peers.iter().any(|p| p.peer_id == controller_peer_id)
            })
            .ok_or_else(|| LlError::new(ErrorCode::CtrlWindowOnlyDeny))?;
        let display = coord
            .share
            .source_display_id
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::CtrlWindowOnlyDeny))?;
        if display_id.is_some_and(|id| id != display)
            || Some(&controller_peer_id) == snap.self_peer_id.as_ref()
        {
            return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
        }
        let expected_epoch = coord.control.control_epoch.saturating_add(1);
        runtime
            .prepare_control_grant(
                controller_peer_id.clone(),
                granted_scope,
                &display,
                coord.share.share_epoch,
                expected_epoch,
            )
            .await?;
        if !runtime.has_pending_local_grant(expected_epoch) {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if let Err(err) = runtime.send_signaling_checked(
            "ctrl_grant_direct",
            json!({"controllerPeerId":controller_peer_id,"grantedScope":granted_scope}),
        ) {
            runtime.clear_local_grant();
            return Err(err);
        }
        if tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if runtime
                    .session
                    .read()
                    .map(|s| {
                        s.guard.status == ll_room::GuardStatus::Active
                            && s.guard.control_epoch == expected_epoch
                    })
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .is_err()
        {
            runtime.clear_local_grant();
            return Err(LlError::new(ErrorCode::CtrlRequestTimeout));
        }
        return Ok(runtime.ui_snapshot());
    }
    if (granted_scope & SCOPE_KM) != 0 && display_id.is_none() {
        return Err(LlError::new(ErrorCode::CtrlWindowOnlyDeny));
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let mut coord = sess
            .coord
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        coord.state_epoch = coord.state_epoch.saturating_add(1);
        coord.control.status = ControlCoordStatus::Active;
        coord.control.control_epoch = coord.control.control_epoch.saturating_add(1);
        coord.control.host_peer_id = sess.self_peer_id.clone();
        coord.control.controller_peer_id = Some(controller_peer_id);
        coord.control.granted_scope = granted_scope;
        coord.control.pending_request = None;
        sess.apply_coord_snapshot(coord);
        sess.ui_snapshot()
    };
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_set_focus(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    focused: bool,
    relative_mouse: bool,
    smart_cross_os_map: Option<bool>,
    binding: Option<crate::controller_focus::ControllerFocusStamp>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        if focused && relative_mouse {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "相对锁鼠标尚未通过真实验收",
            ));
        }
        let binding = binding.ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let (target, token) = runtime.begin_stamped_controller_transition(&binding, focused)?;
        runtime.emit_current_snapshot();
        return runtime
            .controller_focus_request(target, token, focused, smart_cross_os_map)
            .await;
    }
    let snap = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        sess.set_control_focus(focused, relative_mouse)?;
        sess.local_control.focus_generation = runtime.controller_focus.invalidate(true);
        if relative_mouse && focused {
            // Game relative mouse lock forces raw scancodes without cross-OS modifier rewrite.
            sess.local_control.smart_cross_os_map = false;
        } else if let Some(smart) = smart_cross_os_map {
            sess.local_control.smart_cross_os_map = smart;
        }
        sess.ui_snapshot()
    };

    if runtime.real_media.is_none() {
        if let Some(win) = app.get_webview_window("main") {
            let grab = focused && relative_mouse;
            let _ = win.set_cursor_grab(grab);
            let _ = win.set_cursor_visible(!grab);
        }
    }

    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_send_input(
    runtime: State<'_, Arc<AppRuntime>>,
    event: serde_json::Value,
) -> Result<(), LlError> {
    let _send = runtime.controller_focus.send_gate.lock().await;
    let target = runtime
        .controller_target()
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    let (focus_generation, smart_cross_os) = {
        let sess = runtime
            .session
            .read()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        if sess.local_control.view_mode != ControlViewMode::L3bActive
            || !runtime.controller_focus.ready()
            || !runtime
                .controller_focus
                .is_current(sess.local_control.focus_generation)
        {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        (
            sess.local_control.focus_generation,
            sess.local_control.smart_cross_os_map,
        )
    };
    if event.get("roomSessionId").and_then(|v| v.as_str()) != Some(target.session_id.as_str())
        || event.get("shareEpoch").and_then(|v| v.as_u64()) != Some(u64::from(target.share_epoch))
        || event.get("controlEpoch").and_then(|v| v.as_u64())
            != Some(u64::from(target.control_epoch))
        || event.get("focusGeneration").and_then(|v| v.as_u64()) != Some(focus_generation)
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let frontend_seq = event
        .get("seq")
        .and_then(|v| v.as_u64())
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    if !runtime
        .controller_focus
        .accept_frontend_seq(focus_generation, frontend_seq)
        || !runtime.controller_target_is_current(&target)
        || !runtime.controller_focus.is_current(focus_generation)
        || !runtime.controller_focus.ready()
    {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let host_peer_id = target.host.clone();
    let control_epoch = target.control_epoch;
    let seq = runtime.ctrl_input_seq.fetch_add(1, Ordering::Relaxed);
    let kind = event
        .get("t")
        .or_else(|| event.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if kind == "key" {
        let code = event
            .get("code")
            .and_then(|v| v.as_str())
            .filter(|code| !code.is_empty() && code.len() <= 64)
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let mapped = ll_input::map_key_code_cross_os(code, smart_cross_os, target.host_platform);
        if !ll_input::is_supported_key(mapped, target.host_platform) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "此按键在被控系统上尚不支持",
            ));
        }
    }
    let result: Result<(), LlError> =
        tokio::time::timeout(std::time::Duration::from_millis(600), async {
            match kind {
                "absMove" => {
                    let x_norm = event
                        .get("xNorm")
                        .and_then(|v| v.as_f64())
                        .filter(|v| v.is_finite())
                        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                    let y_norm = event
                        .get("yNorm")
                        .and_then(|v| v.as_f64())
                        .filter(|v| v.is_finite())
                        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                    let pkt = ll_proto::CtrlRealtimePacket {
                        flags: 0,
                        control_epoch,
                        seq,
                        payload: ll_proto::CtrlRealtimePayload::AbsMove {
                            x_u16: (x_norm.clamp(0.0, 1.0) * 65535.0).round() as u16,
                            y_u16: (y_norm.clamp(0.0, 1.0) * 65535.0).round() as u16,
                        },
                    };
                    runtime
                        .media
                        .send_ctrl_realtime(&host_peer_id, &pkt)
                        .await?;
                }
                "relDelta" => {
                    if runtime.real_media.is_some() {
                        return Err(LlError::new(ErrorCode::InvalidState));
                    }
                    let dx = event
                        .get("dx")
                        .and_then(|v| v.as_i64())
                        .map(|v| v.clamp(i16::MIN as i64, i16::MAX as i64) as i16)
                        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                    let dy = event
                        .get("dy")
                        .and_then(|v| v.as_i64())
                        .map(|v| v.clamp(i16::MIN as i64, i16::MAX as i64) as i16)
                        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                    let pkt = ll_proto::CtrlRealtimePacket {
                        flags: 1,
                        control_epoch,
                        seq,
                        payload: ll_proto::CtrlRealtimePayload::RelDelta { dx, dy },
                    };
                    runtime
                        .media
                        .send_ctrl_realtime(&host_peer_id, &pkt)
                        .await?;
                }
                "key" => {
                    let code = event
                        .get("code")
                        .and_then(|v| v.as_str())
                        .filter(|code| !code.is_empty())
                        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
                    let msg = ll_proto::CtrlReliableMsg::Key {
                        control_epoch,
                        seq,
                        down: event
                            .get("down")
                            .and_then(|v| v.as_bool())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                        code: code.to_owned(),
                        repeat: event
                            .get("repeat")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false),
                        smart_cross_os_map: smart_cross_os,
                    };
                    runtime
                        .media
                        .send_ctrl_reliable(&host_peer_id, &msg)
                        .await?;
                }
                "mouseBtn" => {
                    let btn = match event
                        .get("button")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?
                    {
                        "right" => ll_proto::MouseButton::Right,
                        "middle" => ll_proto::MouseButton::Middle,
                        "x1" => ll_proto::MouseButton::X1,
                        "x2" => ll_proto::MouseButton::X2,
                        "left" => ll_proto::MouseButton::Left,
                        _ => return Err(LlError::new(ErrorCode::InvalidState)),
                    };
                    let msg = ll_proto::CtrlReliableMsg::MouseBtn {
                        control_epoch,
                        seq,
                        down: event
                            .get("down")
                            .and_then(|v| v.as_bool())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                        button: btn,
                        x_norm: event
                            .get("xNorm")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                        y_norm: event
                            .get("yNorm")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                    };
                    runtime
                        .media
                        .send_ctrl_reliable(&host_peer_id, &msg)
                        .await?;
                }
                "wheel" => {
                    let msg = ll_proto::CtrlReliableMsg::Wheel {
                        control_epoch,
                        seq,
                        dx: event
                            .get("dx")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                        dy: event
                            .get("dy")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                        x_norm: event
                            .get("xNorm")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                        y_norm: event
                            .get("yNorm")
                            .and_then(|v| v.as_f64())
                            .filter(|v| v.is_finite())
                            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?,
                    };
                    runtime
                        .media
                        .send_ctrl_reliable(&host_peer_id, &msg)
                        .await?;
                }
                "imeCommit" => {
                    let msg = ll_proto::CtrlReliableMsg::ImeCommit {
                        control_epoch,
                        seq,
                        text: event
                            .get("text")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned(),
                    };
                    runtime
                        .media
                        .send_ctrl_reliable(&host_peer_id, &msg)
                        .await?;
                }
                _ => return Err(LlError::new(ErrorCode::InvalidState)),
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|_| {
            Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "远程输入发送超时，已停止发送输入",
            ))
        });
    if result.is_err() {
        runtime.fail_controller_focus_if_current(&target, focus_generation);
    }
    result
}

#[tauri::command]
pub async fn ctrl_pause(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    let (snap, control_epoch, release_result) = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let mut coord = sess
            .coord
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let is_host = coord.control.host_peer_id.as_deref() == sess.self_peer_id.as_deref();
        if !is_host {
            return Err(LlError::new(ErrorCode::CtrlHostOnly));
        }
        let prev_epoch = coord.control.control_epoch;
        let (_, releases) = sess.guard.pause(true)?;
        let release_result =
            crate::remote_safety::release_locked(&mut sess, runtime.input.as_ref(), &releases);
        if !runtime.has_live_signaling() {
            coord.state_epoch = coord.state_epoch.saturating_add(1);
            coord.control.control_epoch = coord.control.control_epoch.saturating_add(1);
            coord.control.status = ControlCoordStatus::Paused;
            sess.apply_coord_snapshot(coord);
        }
        (sess.ui_snapshot(), prev_epoch, release_result)
    };
    let signaling_result = if runtime.has_live_signaling() {
        runtime.send_signaling_checked("ctrl_pause", json!({ "controlEpoch": control_epoch }))
    } else {
        Ok(())
    };
    emit_snapshot(&app, &snap);
    release_result?;
    signaling_result?;
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_resume(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.real_media.is_some() {
        let _op = runtime
            .room_op
            .try_lock()
            .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
        let snap = runtime.ui_snapshot();
        let c = snap
            .coord
            .as_ref()
            .filter(|c| {
                c.control.status == ControlCoordStatus::Paused
                    && c.control.host_peer_id == snap.self_peer_id
                    && c.share.sharer_peer_id == snap.self_peer_id
                    && c.share.source_kind == Some(ShareSourceKind::Display)
            })
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let display = c
            .share
            .source_display_id
            .as_ref()
            .ok_or_else(|| LlError::new(ErrorCode::CtrlWindowOnlyDeny))?;
        let controller = c
            .control
            .controller_peer_id
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let expected = c.control.control_epoch.saturating_add(1);
        runtime
            .prepare_control_grant(
                controller,
                c.control.granted_scope,
                display,
                c.share.share_epoch,
                expected,
            )
            .await?;
        if !runtime.has_pending_local_grant(expected) {
            return Err(LlError::new(ErrorCode::InvalidState));
        }
        if let Err(err) = runtime.send_signaling_checked(
            "ctrl_resume",
            json!({"controlEpoch":c.control.control_epoch}),
        ) {
            runtime.clear_local_grant();
            return Err(err);
        }
        if tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if runtime
                    .session
                    .read()
                    .map(|s| {
                        s.guard.status == ll_room::GuardStatus::Active
                            && s.guard.control_epoch == expected
                    })
                    .unwrap_or(false)
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .is_err()
        {
            runtime.clear_local_grant();
            return Err(LlError::new(ErrorCode::CtrlRequestTimeout));
        }
        return Ok(runtime.ui_snapshot());
    }
    let (snap, control_epoch) = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let mut coord = sess
            .coord
            .clone()
            .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
        let is_host = coord.control.host_peer_id.as_deref() == sess.self_peer_id.as_deref();
        if !is_host {
            return Err(LlError::new(ErrorCode::CtrlHostOnly));
        }
        let prev_epoch = coord.control.control_epoch;
        sess.guard.resume(true, runtime.control_now_ms())?;
        if !runtime.has_live_signaling() {
            coord.state_epoch = coord.state_epoch.saturating_add(1);
            coord.control.control_epoch = coord.control.control_epoch.saturating_add(1);
            coord.control.status = ControlCoordStatus::Active;
            sess.apply_coord_snapshot(coord);
        }
        (sess.ui_snapshot(), prev_epoch)
    };
    if runtime.has_live_signaling() {
        runtime.send_signaling("ctrl_resume", json!({ "controlEpoch": control_epoch }));
    }
    emit_snapshot(&app, &snap);
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_revoke_only(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    let (snap, control_epoch, release_result) = {
        let mut sess = runtime
            .session
            .write()
            .map_err(|_| LlError::new(ErrorCode::Internal))?;
        let prev_epoch = sess
            .coord
            .as_ref()
            .map(|c| c.control.control_epoch)
            .unwrap_or(0);
        let release_result = crate::remote_safety::revoke_locked(
            &mut sess,
            runtime.input.as_ref(),
            RevokeReason::UserRevokeOnly,
        );
        if !runtime.has_live_signaling() {
            if let Some(mut coord) = sess.coord.clone() {
                coord.state_epoch = coord.state_epoch.saturating_add(1);
                coord.control = ControlCoordState {
                    control_epoch: coord.control.control_epoch.saturating_add(1),
                    ..ControlCoordState::default()
                };
                sess.apply_coord_snapshot(coord);
            }
        }
        (sess.ui_snapshot(), prev_epoch, release_result)
    };
    runtime.controller_focus.invalidate(false);
    let signaling_result = if runtime.has_live_signaling() {
        runtime.send_signaling_checked(
            "ctrl_revoke",
            json!({
                "controlEpoch": control_epoch,
                "reason": "user_revoke_only",
                "nextLevel": "L2",
            }),
        )
    } else {
        Ok(())
    };
    emit_snapshot(&app, &snap);
    release_result?;
    signaling_result?;
    Ok(snap)
}

#[tauri::command]
pub async fn ctrl_stop_all(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    if runtime.has_live_signaling() {
        let control_epoch = runtime
            .session
            .read()
            .ok()
            .and_then(|s| s.coord.as_ref().map(|c| c.control.control_epoch))
            .unwrap_or(0);
        runtime.send_signaling(
            "ctrl_revoke",
            json!({
                "controlEpoch": control_epoch,
                "reason": "stop_share",
                "nextLevel": "L1",
            }),
        );
    }
    let snap = share_stop_impl(&runtime).await?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub fn ctrl_dismiss_emergency_banner_impl(runtime: &AppRuntime) -> Result<AppUiSnapshot, LlError> {
    let mut sess = runtime
        .session
        .write()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    sess.dismiss_emergency_banner();
    Ok(sess.ui_snapshot())
}

#[tauri::command]
pub async fn ctrl_dismiss_emergency_banner(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<AppUiSnapshot, LlError> {
    let snap = ctrl_dismiss_emergency_banner_impl(&runtime)?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

pub fn ctrl_report_decoder_stall_impl(
    runtime: &AppRuntime,
    stalled_ms: u64,
) -> Result<AppUiSnapshot, LlError> {
    let mut sess = runtime
        .session
        .write()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    if stalled_ms >= 2_000 && sess.local_control.view_mode == ControlViewMode::L3bActive {
        let _ = sess.set_control_focus(false, false);
    }
    Ok(sess.ui_snapshot())
}

#[tauri::command]
pub async fn ctrl_report_decoder_stall(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    stalled_ms: u64,
) -> Result<AppUiSnapshot, LlError> {
    if stalled_ms >= 2_000 && runtime.real_media.is_some() {
        runtime.controller_blur();
    }
    let snap = ctrl_report_decoder_stall_impl(&runtime, stalled_ms)?;
    emit_snapshot(&app, &snap);
    Ok(snap)
}

// ============================================================================
// 7. Diagnostics, Permissions & Updater
// ============================================================================

pub async fn diag_export_sanitized_impl(
    runtime: &AppRuntime,
    mode: String,
    save_path: Option<String>,
) -> Result<DiagExportResult, LlError> {
    let json = runtime.build_sanitized_diagnostic_pair_json().await;
    let saved_path = if mode == "saveFile" {
        let dest = match save_path {
            Some(p) if !p.trim().is_empty() => PathBuf::from(p),
            _ => std::env::temp_dir().join(format!(
                "lightlive-diagnostic-{}.json",
                AppRuntime::now_ms()
            )),
        };
        tokio::fs::write(&dest, json.as_bytes())
            .await
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("write diagnostic: {e}"))
            })?;
        Some(dest.to_string_lossy().into_owned())
    } else {
        None
    };
    Ok(DiagExportResult { json, saved_path })
}

// The frontend can contribute only fixed numeric counters and durations.
// IDs, event payloads, arbitrary strings and raw input are not accepted.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendLatencyDurations {
    count: u64,
    sampled: u64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: Option<f64>,
    max_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendControlLatency {
    active: Option<bool>,
    enqueued: u64,
    ipc_completed: u64,
    ipc_failed: u64,
    coalesced_motion: u64,
    stale_motion_dropped: u64,
    stale_reliable_aborts: u64,
    queue_overflow_aborts: u64,
    cancelled_queued: u64,
    queue_depth: u64,
    queue_max_depth: u64,
    queue_age_ms: Option<FrontendLatencyDurations>,
    ipc_roundtrip_ms: Option<FrontendLatencyDurations>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendVideoLatency {
    decode_to_output_p95_ms: Option<f64>,
    canvas_draw_p95_ms: Option<f64>,
    decode_pending: Option<u64>,
    decoder_resets: Option<u64>,
    decode_drops: Option<u64>,
    stale_outputs: Option<u64>,
    ipc_reattaches: Option<u64>,
    input_fps: Option<u64>,
    decoded_fps: Option<u64>,
    rendered_fps: Option<u64>,
    received_frames: Option<u64>,
    submitted_frames: Option<u64>,
    rendered_frames: Option<u64>,
}

fn append_frontend_latency(
    json: String,
    frontend: Option<FrontendControlLatency>,
    video: Option<FrontendVideoLatency>,
) -> String {
    if frontend.is_none() && video.is_none() {
        return json;
    }
    let Ok(mut report) = serde_json::from_str::<serde_json::Value>(&json) else {
        return json;
    };
    let is_pair = report.get("local").is_some();
    let target = if is_pair {
        report
            .get_mut("local")
            .and_then(|v| v.as_array_mut())
            .and_then(|items| items.first_mut())
    } else {
        Some(&mut report)
    };
    let Some(target) = target else {
        return json;
    };
    if target.get("inRoom").and_then(|v| v.as_bool()) != Some(true) {
        return json;
    }
    if let Some(remote) = target
        .get_mut("remoteControl")
        .and_then(|v| v.as_object_mut())
    {
        if let Some(frontend) = frontend {
            remote.insert(
                "controllerInput".into(),
                serde_json::to_value(frontend).unwrap_or_default(),
            );
        }
        if let Some(video) = video {
            remote.insert(
                "videoRenderer".into(),
                serde_json::to_value(video).unwrap_or_default(),
            );
        }
    }
    serde_json::to_string_pretty(&report).unwrap_or(json)
}

#[tauri::command]
pub async fn diag_export_sanitized(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    mode: String,
    frontend_latency: Option<FrontendControlLatency>,
    video_latency: Option<FrontendVideoLatency>,
) -> Result<DiagExportResult, LlError> {
    use tauri_plugin_dialog::DialogExt;
    let room_generation = *runtime.room_generation.borrow();
    let json = runtime.build_sanitized_diagnostic_pair_json().await;
    let json = if *runtime.room_generation.borrow() == room_generation {
        append_frontend_latency(json, frontend_latency, video_latency)
    } else {
        json
    };
    if mode == "clipboard" {
        return Ok(DiagExportResult {
            json,
            saved_path: None,
        });
    }
    if mode != "saveFile" {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let choice = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_file_name("lightlive-diagnostic.json")
            .add_filter("JSON", &["json"])
            .blocking_save_file()
    })
    .await
    .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("diagnostic dialog: {e}")))?;
    let Some(choice) = choice else {
        return Ok(DiagExportResult {
            json,
            saved_path: None,
        });
    };
    let path = choice
        .into_path()
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("diagnostic path: {e}")))?;
    tokio::fs::write(&path, json.as_bytes())
        .await
        .map_err(|e| LlError::with_detail(ErrorCode::Internal, format!("diagnostic save: {e}")))?;
    Ok(DiagExportResult {
        json,
        saved_path: Some(path.to_string_lossy().into_owned()),
    })
}

#[tauri::command]
pub async fn perm_check_all(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<PermissionsStatus, LlError> {
    Ok(perm_check_all_impl(&runtime).await)
}

// Only the explicit permission button invokes this request path. In particular,
// enumerating sources and preflighting permissions must never trigger consent.
#[cfg(target_os = "macos")]
fn request_permission_if_needed(check: impl Fn() -> bool, request: impl FnOnce()) -> MicPermState {
    if !check() {
        request();
    }
    // A positive request result alone does not mean this running process can
    // capture: macOS may require a full relaunch (or a new app code identity).
    if check() {
        MicPermState::Granted
    } else {
        MicPermState::Denied
    }
}

#[tauri::command]
pub async fn perm_request_screen(
    _app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<MicPermState, LlError> {
    #[cfg(target_os = "macos")]
    if let Some(capture) = runtime.real_capture.clone() {
        // CGRequestScreenCaptureAccess is an OS UI operation; dispatch it to
        // the application main thread, never a worker or capture callback.
        let (tx, rx) = tokio::sync::oneshot::channel();
        _app.run_on_main_thread(move || {
            let status = request_permission_if_needed(
                || capture.has_screen_capture_permission(),
                || {
                    ll_capture::mac_sck::MacSckBackend::request_screen_capture_access();
                },
            );
            let _ = tx.send(status);
        })
        .map_err(|e| {
            LlError::with_detail(
                ErrorCode::Internal,
                format!("request screen recording permission: {e}"),
            )
        })?;
        return rx.await.map_err(|_| LlError::new(ErrorCode::Internal));
    }
    // Windows has no equivalent prompt; mock and unsupported backends must
    // not invoke the OS prompt or pretend to have been authorized.
    let _ = runtime;
    Ok(MicPermState::Unknown)
}

// Only the explicitly clicked local button can request authorization. No
// remote request, bootstrap, recheck, or input injection can trigger a prompt.
#[tauri::command]
pub async fn perm_request_accessibility(
    _app: AppHandle,
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<MicPermState, LlError> {
    if window.label() != "main" {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    #[cfg(target_os = "macos")]
    if runtime.real_media.is_some() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        _app.run_on_main_thread(move || {
            // An OS prompt may be asynchronous. Recheck effective permissions
            // now and again when the user returns from System Settings.
            let status = request_permission_if_needed(
                ll_input::mac_inject::is_accessibility_trusted,
                ll_input::mac_inject::request_accessibility_access,
            );
            let _ = tx.send(status);
        })
        .map_err(|e| {
            LlError::with_detail(
                ErrorCode::Internal,
                format!("request accessibility permission: {e}"),
            )
        })?;
        return rx.await.map_err(|_| LlError::new(ErrorCode::Internal));
    }
    let _ = runtime;
    Ok(MicPermState::Unknown)
}

/// Use AppKit's public NSWorkspace URL launcher rather than a child
/// `open` command (which can produce unrelated AppleEvents authorization
/// errors under Hardened Runtime). This only opens Settings; it grants nothing.
#[cfg(target_os = "macos")]
fn open_macos_settings_url(uri: &str) -> bool {
    use std::ffi::{c_char, c_void};
    use std::ptr;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFURLCreateWithBytes(
            allocator: *const c_void,
            bytes: *const u8,
            length: isize,
            encoding: u32,
            base_url: *const c_void,
        ) -> *const c_void;
        fn CFRelease(value: *const c_void);
    }
    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
    }
    #[cfg(target_arch = "aarch64")]
    type ObjcBool = bool;
    #[cfg(not(target_arch = "aarch64"))]
    type ObjcBool = i8;

    // SAFETY: executed on the main thread. CFURL is toll-free bridged to
    // NSURL. objc_msgSend is cast to the documented selector signatures:
    // +[NSWorkspace sharedWorkspace] and -[NSWorkspace openURL:]. The URL
    // is retained for the call and released once afterwards.
    unsafe {
        let url = CFURLCreateWithBytes(
            ptr::null(),
            uri.as_ptr(),
            uri.len() as isize,
            0x0800_0100,
            ptr::null(),
        );
        if url.is_null() {
            return false;
        }
        let workspace_class = objc_getClass(c"NSWorkspace".as_ptr());
        let shared_selector = sel_registerName(c"sharedWorkspace".as_ptr());
        let open_selector = sel_registerName(c"openURL:".as_ptr());
        type SharedWorkspace = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
        type OpenUrl = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> ObjcBool;
        let shared_workspace: SharedWorkspace =
            std::mem::transmute::<*const (), SharedWorkspace>(objc_msgSend as *const ());
        let open: OpenUrl = std::mem::transmute::<*const (), OpenUrl>(objc_msgSend as *const ());
        let workspace = if workspace_class.is_null() || shared_selector.is_null() {
            ptr::null_mut()
        } else {
            shared_workspace(workspace_class, shared_selector)
        };
        let success = if workspace.is_null() || open_selector.is_null() {
            false
        } else {
            #[cfg(target_arch = "aarch64")]
            {
                open(workspace, open_selector, url)
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                open(workspace, open_selector, url) != 0
            }
        };
        CFRelease(url);
        success
    }
}

#[tauri::command]
pub async fn perm_open_settings(_app: AppHandle, kind: String) -> Result<(), LlError> {
    #[cfg(target_os = "macos")]
    {
        let uri = match kind.as_str() {
            "mic" => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            "screen" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            "accessibility" => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            _ => return Err(LlError::new(ErrorCode::InvalidState)),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        _app.run_on_main_thread(move || {
            let opened = open_macos_settings_url(uri)
                || open_macos_settings_url(
                    "x-apple.systempreferences:com.apple.preference.security",
                );
            let _ = tx.send(opened);
        })
        .map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("open system settings: {e}"))
        })?;
        if rx.await.map_err(|_| LlError::new(ErrorCode::Internal))? {
            Ok(())
        } else {
            Err(LlError::with_detail(
                ErrorCode::Internal,
                "无法打开系统隐私与安全性设置",
            ))
        }
    }

    #[cfg(target_os = "windows")]
    {
        let uri = match kind.as_str() {
            "mic" => "ms-settings:privacy-microphone",
            "screen" => "ms-settings:display",
            "accessibility" => "ms-settings:easeofaccess",
            _ => return Err(LlError::new(ErrorCode::InvalidState)),
        };
        std::process::Command::new("cmd")
            .args(["/C", "start", "", uri])
            .spawn()
            .map_err(|e| {
                LlError::with_detail(ErrorCode::Internal, format!("open system settings: {e}"))
            })?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = kind;
        Ok(())
    }
}

pub async fn updater_check_impl(
    runtime: &AppRuntime,
    channel: Option<UpdateChannel>,
) -> Result<Option<UpdateManifest>, LlError> {
    let _operation = runtime
        .update_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    let ch = channel.unwrap_or_else(|| {
        runtime
            .settings
            .read()
            .map(|s| s.updater.channel)
            .unwrap_or_default()
    });

    if let Ok(mut sess) = runtime.session.write() {
        sess.updater.status = UpdaterStatusKind::Checking;
        sess.updater.error_code = None;
        sess.updater.latest_version = None;
        sess.updater.notes_md = None;
        sess.updater.size_bytes = None;
    }

    if let Ok(mut slot) = runtime.latest_manifest.write() {
        *slot = None;
    }
    if let Ok(mut slot) = runtime.downloaded_installer_path.write() {
        *slot = None;
    }
    runtime.emit_current_snapshot();
    match runtime.updater.check(ch).await {
        Ok(Some(manifest)) => {
            if let Ok(mut slot) = runtime.latest_manifest.write() {
                *slot = Some(manifest.clone());
            }
            if let Ok(mut sess) = runtime.session.write() {
                sess.updater.status = UpdaterStatusKind::Available;
                sess.updater.latest_version = Some(manifest.version.clone());
                sess.updater.notes_md = Some(manifest.notes_md.clone());
                sess.updater.size_bytes = manifest
                    .assets
                    .get(ll_updater::current_platform_key())
                    .map(|a| a.size_bytes);
                sess.updater.download_pct = None;
                sess.updater.error_code = None;
            }
            Ok(Some(manifest))
        }
        Ok(None) => {
            if let Ok(mut sess) = runtime.session.write() {
                sess.updater.status = UpdaterStatusKind::Idle;
                sess.updater.latest_version = None;
                sess.updater.error_code = None;
            }
            Ok(None)
        }
        Err(err) => {
            if let Ok(mut sess) = runtime.session.write() {
                sess.updater.status = if err.code == ErrorCode::UpdateUnconfigured {
                    UpdaterStatusKind::Unconfigured
                } else {
                    UpdaterStatusKind::Error
                };
                sess.updater.error_code = serde_json::to_value(err.code)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned));
            }
            Err(err)
        }
    }
}

#[tauri::command]
pub async fn updater_check(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    channel: Option<UpdateChannel>,
) -> Result<Option<UpdateManifest>, LlError> {
    let res = updater_check_impl(&runtime, channel).await;
    emit_snapshot(&app, &runtime.ui_snapshot());
    res
}

pub async fn updater_download_impl(
    runtime: &AppRuntime,
    manifest: Option<UpdateManifest>,
) -> Result<String, LlError> {
    let _operation = runtime
        .update_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    let target = runtime
        .latest_manifest
        .read()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    if manifest.as_ref().is_some_and(|m| m != &target) {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    let channel = runtime
        .settings
        .read()
        .map(|settings| settings.updater.channel)
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    if channel != target.channel {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    if let Ok(mut slot) = runtime.downloaded_installer_path.write() {
        *slot = None;
    }

    if let Ok(mut sess) = runtime.session.write() {
        sess.updater.status = UpdaterStatusKind::Downloading;
        sess.updater.download_pct = Some(0);
        sess.updater.error_code = None;
    }

    runtime.emit_current_snapshot();
    let result = if let Some(r2) = &runtime.r2_updater {
        r2.download_for_channel(channel, &target).await
    } else {
        runtime.updater.download(&target).await
    };
    match result {
        Ok(path) => {
            if let Ok(mut slot) = runtime.downloaded_installer_path.write() {
                *slot = Some(path.clone());
            }
            if let Ok(mut sess) = runtime.session.write() {
                sess.updater.status = UpdaterStatusKind::Ready;
                sess.updater.download_pct = Some(100);
            }
            Ok(path)
        }
        Err(err) => {
            if let Ok(mut sess) = runtime.session.write() {
                sess.updater.status = UpdaterStatusKind::Error;
                sess.updater.error_code = serde_json::to_value(err.code)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned));
            }
            Err(err)
        }
    }
}

#[tauri::command]
pub async fn updater_download(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    manifest: Option<UpdateManifest>,
) -> Result<String, LlError> {
    let res = updater_download_impl(&runtime, manifest).await;
    emit_snapshot(&app, &runtime.ui_snapshot());
    res
}

#[tauri::command]
pub async fn updater_cancel(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<(), LlError> {
    runtime.updater.cancel_download().await?;
    if let Ok(mut sess) = runtime.session.write() {
        sess.updater.status = UpdaterStatusKind::Idle;
        sess.updater.download_pct = None;
    }
    emit_snapshot(&app, &runtime.ui_snapshot());
    Ok(())
}

#[tauri::command]
pub async fn updater_install(
    app: AppHandle,
    runtime: State<'_, Arc<AppRuntime>>,
    confirmed_in_room: Option<bool>,
) -> Result<(), LlError> {
    let _operation = runtime
        .update_op
        .try_lock()
        .map_err(|_| LlError::new(ErrorCode::InvalidState))?;
    if runtime.ui_snapshot().phase != RoomPhase::Lobby && confirmed_in_room != Some(true) {
        return Err(LlError::with_detail(
            ErrorCode::InvalidState,
            "通话中安装须先确认退出房间",
        ));
    }
    let path = runtime
        .downloaded_installer_path
        .read()
        .ok()
        .and_then(|g| g.clone())
        .ok_or_else(|| LlError::new(ErrorCode::InvalidState))?;
    runtime.shutdown_all().await;
    runtime.updater.install_and_restart(&path).await?;
    app.exit(0);
    Ok(())
}

// ============================================================================
// 9. Wave 3 Extensions (4-Slot Gamepad, File Transfer, F8 Ping, Crash Reports)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GamepadSlotDto {
    pub slot: u8,
    pub peer_id: String,
    pub control_epoch: u32,
    pub last_seq: Option<u32>,
    pub last_activity_ms: u64,
}

impl From<ll_input::GamepadSlotState> for GamepadSlotDto {
    fn from(s: ll_input::GamepadSlotState) -> Self {
        Self {
            slot: s.slot,
            peer_id: s.peer_id,
            control_epoch: s.control_epoch,
            last_seq: s.last_seq,
            last_activity_ms: s.last_activity_ms,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrashSummaryDto {
    pub id: String,
    pub created_at_ms: u64,
    pub app_version: String,
    pub platform: String,
    pub panic_location: String,
    pub sanitized_message: String,
    pub backtrace_frames: Vec<String>,
}

impl From<ll_updater::CrashSummaryRecord> for CrashSummaryDto {
    fn from(r: ll_updater::CrashSummaryRecord) -> Self {
        Self {
            id: r.id,
            created_at_ms: r.created_at_ms,
            app_version: r.app_version,
            platform: r.platform,
            panic_location: r.panic_location,
            sanitized_message: r.sanitized_message,
            backtrace_frames: r.backtrace_frames,
        }
    }
}

#[tauri::command]
pub fn gamepad_get_slots(
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<Vec<GamepadSlotDto>, LlError> {
    let slots = runtime
        .gamepad_slots
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    Ok(slots.snapshot().into_iter().map(Into::into).collect())
}

#[tauri::command]
pub fn gamepad_revoke_slot(
    runtime: State<'_, Arc<AppRuntime>>,
    slot: u8,
) -> Result<Vec<GamepadSlotDto>, LlError> {
    let mut slots = runtime
        .gamepad_slots
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    slots.release_slot(slot);
    if let Ok(mut wd) = runtime.gamepad_watchdog.lock() {
        let _ = wd.on_controller_disconnect(slot, AppRuntime::now_ms());
    }
    Ok(slots.snapshot().into_iter().map(Into::into).collect())
}

#[tauri::command]
pub fn crash_list_reports(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<Vec<CrashSummaryDto>, LlError> {
    crate::v3::require_main(&window)?;
    let _guard = runtime
        .crash_io
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    Ok(runtime
        .crash_store
        .list_reports()?
        .into_iter()
        .map(Into::into)
        .collect())
}

#[tauri::command]
pub fn crash_clear_reports(
    window: tauri::WebviewWindow,
    runtime: State<'_, Arc<AppRuntime>>,
) -> Result<(), LlError> {
    crate::v3::require_main(&window)?;
    let _guard = runtime
        .crash_io
        .lock()
        .map_err(|_| LlError::new(ErrorCode::Internal))?;
    runtime.crash_store.clear_all()
}

#[tauri::command]
pub fn invite_list(runtime: State<'_, Arc<AppRuntime>>) -> Result<(), LlError> {
    runtime.send_signaling_checked("invite_list", json!({}))
}

#[tauri::command]
pub fn invite_create(
    runtime: State<'_, Arc<AppRuntime>>,
    ttl_sec: u64,
    max_uses: u32,
    require_approval: bool,
) -> Result<(), LlError> {
    runtime.send_signaling_checked(
        "invite_create",
        json!({"ttlSec": ttl_sec, "maxUses": max_uses, "requireApproval": require_approval}),
    )
}

#[tauri::command]
pub fn invite_revoke(runtime: State<'_, Arc<AppRuntime>>, code: String) -> Result<(), LlError> {
    runtime.send_signaling_checked("invite_revoke", json!({ "code": code }))
}

#[tauri::command]
pub fn room_approval_config(
    runtime: State<'_, Arc<AppRuntime>>,
    enabled: bool,
) -> Result<(), LlError> {
    runtime.send_signaling_checked("room_approval_config", json!({ "enabled": enabled }))
}

#[tauri::command]
pub fn room_entry_decide(
    runtime: State<'_, Arc<AppRuntime>>,
    request_id: String,
    decision: String,
) -> Result<(), LlError> {
    if !matches!(decision.as_str(), "approve" | "deny") {
        return Err(LlError::new(ErrorCode::InvalidState));
    }
    runtime.send_signaling_checked(
        "entry_decide",
        json!({"requestId": request_id, "decision": decision}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_runtime(tag: &str) -> (AppRuntime, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ll-tauri-cmd-{tag}-{nanos}"));
        let rt =
            AppRuntime::new_with_defaults(dir.join("settings.json"), dir.join("downloads"), false);
        (rt, dir)
    }

    #[tokio::test]
    async fn reconnect_blocks_share_even_while_busy_and_reports_retries() {
        let (rt, dir) = test_runtime("reconnect");
        let generation = rt.begin_room_operation();
        rt.session.write().unwrap().phase = RoomPhase::Reconnecting;
        rt.reconnect_started("ws error: sensitive_fixture");
        rt.reconnect_attempt_started();
        rt.reconnect_attempt_failed(ErrorCode::RoomFull);
        let start = || {
            share_start_impl(
                &rt,
                QualityPresetId::Office1080p30,
                ShareSourceKind::Display,
                "fixture".into(),
                false,
                None,
            )
        };
        let guard = rt.room_op.lock().await;
        assert_eq!(start().await.unwrap_err().code, ErrorCode::SignalingTimeout);
        drop(guard);
        assert_eq!(start().await.unwrap_err().code, ErrorCode::SignalingTimeout);
        let report = rt.build_sanitized_diagnostic_json().await;
        assert!(!report.contains("sensitive_fixture"));
        let value: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(value["reconnect"]["lastFailureCode"], "LL_E_ROOM_FULL");
        assert_eq!(value["reconnect"]["consecutiveFailures"], 1);
        rt.reconnect_attempt_started();
        rt.reconnect_succeeded();
        rt.reconnect_started("local reset");
        rt.invalidate_room_operation();
        assert!(rt
            .with_current_room_sync(generation, || rt.reconnect_succeeded())
            .is_none());
        let value: serde_json::Value =
            serde_json::from_str(&rt.build_sanitized_diagnostic_json().await).unwrap();
        let stats = &value["reconnect"];
        assert_eq!(stats["episodesLast5Min"], 2);
        assert_eq!(stats["attempts"], 2);
        assert_eq!(stats["successes"], 1);
        assert_eq!(stats["active"], false);
        assert_eq!(stats["consecutiveFailures"], 0);
        rt.begin_room_operation();
        let value: serde_json::Value =
            serde_json::from_str(&rt.build_sanitized_diagnostic_json().await).unwrap();
        assert_eq!(value["reconnect"]["episodes"], 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn screen_permission_request_rechecks_effective_access_without_os_prompt() {
        use std::cell::Cell;
        let granted = Cell::new(false);
        let calls = Cell::new(0);
        let status = request_permission_if_needed(
            || granted.get(),
            || {
                calls.set(calls.get() + 1);
            },
        );
        assert_eq!(status, MicPermState::Denied); // still requires settings/quit
        let status = request_permission_if_needed(
            || granted.get(),
            || {
                calls.set(calls.get() + 1);
                granted.set(true);
            },
        );
        assert_eq!(status, MicPermState::Granted);
        let status = request_permission_if_needed(
            || granted.get(),
            || panic!("already authorized must not request again"),
        );
        assert_eq!(status, MicPermState::Granted);
        assert_eq!(calls.get(), 2);
    }

    #[tokio::test]
    async fn mock_permission_preflight_never_advertises_native_control() {
        let (rt, dir) = test_runtime("permission-preflight");
        let permissions = perm_check_all_impl(&rt).await;
        assert_eq!(permissions.mic, MicPermState::Granted);
        assert_eq!(permissions.accessibility, MicPermState::Unknown);
        assert!(!permissions.remote_control_ready);
        assert!(!rt.supports_native_control());
        assert!(!rt.can_host_control());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn join_operation_rejects_duplicate_and_cancel_cleans_room() {
        let (rt, dir) = test_runtime("join-generation");
        let rt = Arc::new(rt);
        let lock = rt.room_op.lock().await;
        assert_eq!(
            room_join_live_impl(&rt, "TEAM-ABC".into(), None)
                .await
                .unwrap_err()
                .code,
            ErrorCode::InvalidState
        );
        drop(lock);
        room_join_live_impl(&rt, "TEAM-ABC".into(), None)
            .await
            .unwrap();
        assert_eq!(
            room_join_live_impl(&rt, "TEAM-NEW".into(), None)
                .await
                .unwrap_err()
                .code,
            ErrorCode::InvalidState
        );
        let before = *rt.room_generation.borrow();
        let snap = room_cancel_join_impl(&rt).await;
        assert_eq!(snap.phase, RoomPhase::Lobby);
        assert_ne!(*rt.room_generation.borrow(), before);
        assert!(rt.raw_room_key.read().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_channel_transports_raw_binary_not_json() {
        let captured = Arc::new(std::sync::Mutex::new(None));
        let out = captured.clone();
        let channel = Channel::<Response>::new(move |body| {
            *out.lock().unwrap() = Some(body);
            Ok(())
        });
        let packet = ll_proto::VideoFramePacket {
            codec: ll_proto::VIDEO_CODEC_H264_ANNEXB,
            flags: ll_proto::VIDEO_FLAG_KEYFRAME,
            share_epoch: 7,
            width: 640,
            height: 360,
            timestamp_us: 42,
            payload: vec![0, 0, 0, 1, 0x65, 0xff, 0x80],
        };
        send_video_packet(&channel, &packet).unwrap();
        let body = captured.lock().unwrap().take().unwrap();
        match body {
            tauri::ipc::InvokeResponseBody::Raw(bytes) => {
                assert_eq!(ll_proto::VideoFramePacket::decode(&bytes), Some(packet))
            }
            _ => panic!("video frame must be a raw IPC payload"),
        }
    }

    #[tokio::test]
    async fn video_channel_attachment_and_keyframe_are_epoch_scoped() {
        let (rt, dir) = test_runtime("video-channel-epoch");
        let rt = Arc::new(rt);
        room_join_impl(&rt, "TEAM-ABC".into(), Some("Alice".into()))
            .await
            .unwrap();
        let snap = share_start_impl(
            &rt,
            QualityPresetId::Office1080p30,
            ShareSourceKind::Display,
            "display-1".into(),
            false,
            None,
        )
        .await
        .unwrap();
        let epoch = snap.coord.unwrap().share.share_epoch;
        assert!(video_request_keyframe_impl(&rt, epoch + 1).await.is_err());
        assert!(video_request_keyframe_impl(&rt, epoch).await.is_ok());
        let make_channel = || Channel::<Response>::new(|_| Ok(()));
        assert!(video_attach_channel_impl(&rt, epoch + 1, make_channel()).is_err());
        let first = video_attach_channel_impl(&rt, epoch, make_channel()).unwrap();
        let second = video_attach_channel_impl(&rt, epoch, make_channel()).unwrap();
        assert_ne!(first, second);
        assert_eq!(rt.video_ipc_flow.lock().unwrap().subscription, second);
        rt.detach_video_channel(Some(first));
        assert_eq!(rt.video_channel_generation.load(Ordering::Acquire), second);
        rt.detach_video_channel(Some(second));
        assert_ne!(rt.video_channel_generation.load(Ordering::Acquire), second);
        assert!(video_ipc_diagnostics(&rt).is_null());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn video_ipc_window_ack_is_bounded_and_recovers_only_on_keyframe() {
        use std::time::{Duration, Instant};
        let mut flow = VideoIpcFlow::new(1, 0);
        let now = Instant::now();
        assert!(!flow.admit(false, 100, now)); // No GOP base on new subscriber.
        assert!(flow.admit(true, 100, now));
        flow.mark_enqueued(now, true, 100);
        flow.mark_dispatching();
        for _ in 1..VIDEO_IPC_MAX_PENDING {
            assert!(flow.admit(false, 100, now));
            flow.mark_enqueued(now, false, 100);
            flow.mark_dispatching();
        }
        assert!(!flow.admit(false, 100, now));
        assert!(!flow.admit(true, 100, now));
        assert_eq!(flow.pending.len(), VIDEO_IPC_MAX_PENDING);
        assert!(flow.acknowledge(flow.sent + 1, now).is_err());
        let late = now + Duration::from_millis(VIDEO_IPC_STUCK_MS);
        assert_eq!(flow.diagnostics(late)["needsReattach"], true);
        flow.acknowledge(2, late).unwrap();
        flow.acknowledge(1, late).unwrap(); // stale cumulative ACK is harmless
        assert_eq!(flow.consumed, 2);
        assert_eq!(flow.pending.len(), VIDEO_IPC_MAX_PENDING - 2);
        assert_eq!(flow.pending_bytes, (VIDEO_IPC_MAX_PENDING - 2) * 100);
        assert!(!flow.admit(false, 100, late)); // Old pending is too stale.
        flow.acknowledge(flow.sent, late).unwrap();
        assert!(!flow.admit(false, 100, late)); // Missing dependent frame.
        assert!(!flow.admit(true, VIDEO_IPC_MAX_PENDING_BYTES + 1, late));
        assert!(flow.admit(true, 100, late));
        flow.mark_enqueued(late, true, 100);
        flow.mark_dispatching();
        assert!(!flow.awaiting_keyframe);
        assert!(flow.admit(false, 100, late));
        flow.acknowledge(flow.sent, late).unwrap();
        assert_eq!(flow.pending.len(), 0);
        assert_eq!(flow.pending_bytes, 0);
        assert_eq!(flow.diagnostics(late)["needsReattach"], false);
        flow.poisoned = true;
        assert!(!flow.admit(true, 100, now));
        assert_eq!(flow.diagnostics(late)["needsReattach"], true);
    }

    #[test]
    fn video_ipc_slow_ack_keeps_60fps_bounded_and_queued_frames_unacknowledgeable() {
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let mut flow = VideoIpcFlow::new(1, 0);
        for i in 0..8 {
            let at = now + Duration::from_millis(i * 16);
            assert!(flow.admit(i == 0, 1000, at));
            flow.mark_enqueued(at, i == 0, 1000);
            assert!(flow.acknowledge(flow.sent + 1, at).is_err());
            flow.mark_dispatching();
        }
        let ack_at = now + Duration::from_millis(125);
        flow.acknowledge(8, ack_at).unwrap();
        assert_eq!(flow.diagnostics(ack_at)["maxAckAgeMs"], 125);
        assert!(flow.admit(false, 1000, ack_at));
        flow.mark_enqueued(ack_at, false, 1000);
        let late = ack_at + Duration::from_millis(VIDEO_IPC_MAX_AGE_MS);
        assert!(!flow.admit(false, 1000, late));
        assert_eq!(flow.diagnostics(late)["droppedAge"], 1);
        assert_eq!(flow.diagnostics(late)["queued"], 1);
        assert!(flow.acknowledge(9, late).is_err());
        flow.mark_dispatching();
        flow.acknowledge(9, late).unwrap();
        assert!(!flow.admit(false, 1000, late));
        assert_eq!(flow.diagnostics(late)["droppedWaitingKeyframe"], 1);
        assert!(flow.admit(true, 1000, late));
    }

    #[test]
    fn video_ipc_stale_queued_discard_preserves_dispatched_ack_indices() {
        let now = std::time::Instant::now();
        let mut flow = VideoIpcFlow::new(1, 0);
        for i in 0..4 {
            assert!(flow.admit(i == 0, 100, now));
            flow.mark_enqueued(now, i == 0, 100);
        }
        flow.mark_dispatching();
        flow.discard_queued(true);
        assert_eq!(flow.queued(), 0);
        assert_eq!(flow.pending_bytes, 100);
        assert_eq!(flow.dropped_frames, 3);
        assert_eq!(flow.dropped_age, 3);
        assert!(flow.acknowledge(2, now).is_err());
        assert!(flow.acknowledge(1, now).is_ok());
        assert_eq!(flow.pending_bytes, 0);
        assert_eq!(flow.diagnostics(now)["needsReattach"], true);
    }

    #[tokio::test]
    async fn live_join_duplicate_and_cancel_close_delayed_local_websocket() {
        use std::{
            io::{BufRead, BufReader},
            process::{Child, Command, Stdio},
        };
        // The loopback server completes the real WebSocket handshake, reads one
        // actual HELLO, then deliberately withholds WELCOME. No TURN, external
        // signaling, capture, input or system audio device is opened.
        const SCRIPT: &str = r#"
          const http = require('node:http');
          const crypto = require('node:crypto');
          const server = http.createServer((req,res)=>{res.statusCode=404;res.end();});
          server.on('upgrade',(req,socket,head)=>{
            const key=req.headers['sec-websocket-key'];
            if(!key){socket.destroy();return;}
            const accept=crypto.createHash('sha1').update(key+'258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
            socket.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: '+accept+'\r\n\r\n');
            let bytes=Buffer.alloc(0), seen=false;
            function receive(chunk){
              bytes=Buffer.concat([bytes,chunk]);
              if(seen || bytes.length<2)return;
              let n=bytes[1]&127, start=2;
              if(n===126){if(bytes.length<4)return;n=bytes.readUInt16BE(2);start=4;}
              if(n===127){socket.destroy();return;}
              if(!(bytes[1]&128)||bytes.length<start+4+n)return;
              const mask=bytes.subarray(start,start+4);
              const payload=Buffer.from(bytes.subarray(start+4,start+4+n));
              for(let i=0;i<n;i++)payload[i]^=mask[i%4];
              try {
                const msg=JSON.parse(payload.toString());
                if(msg.type!=='hello'){console.log('unexpected');socket.destroy();return;}
                seen=true;console.log('hello');
              } catch {console.log('invalid');socket.destroy();}
            }
            socket.on('data',receive);
            if(head.length)receive(head);
            let reported=false;
            function disconnected(){if(seen&&!reported){reported=true;console.log('closed-before-welcome');}}
            socket.on('end',()=>{disconnected();socket.destroy();});
            socket.on('error',()=>{});
            socket.on('close',disconnected);
          });
          server.listen(0,'127.0.0.1',()=>console.log(server.address().port));
        "#;
        struct Fixture(Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut fixture = Fixture(
            Command::new("node")
                .args(["-e", SCRIPT])
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()
                .expect("local Node WS fixture (CI installs Node)"),
        );
        let stdout = fixture.0.stdout.take().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let port = tokio::time::timeout(std::time::Duration::from_secs(8), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let (mut rt, dir) = test_runtime("local-delayed-welcome");
        let engine = Arc::new(ll_media::MediaEngine::new(
            ll_media::MediaEngineConfig::default(),
        ));
        rt.signaling_base_url = Some(format!("http://127.0.0.1:{port}"));
        rt.outbound_signal_rx = Some(Arc::new(tokio::sync::Mutex::new(
            engine.take_outbound_signals().unwrap(),
        )));
        rt.media = engine.clone();
        rt.real_media = Some(engine);
        let rt = Arc::new(rt);
        let joining = tokio::spawn({
            let rt = rt.clone();
            async move { room_join_live_impl(&rt, "TEAM-ABC".into(), Some("Synthetic".into())).await }
        });
        let hello = tokio::time::timeout(std::time::Duration::from_secs(8), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hello, "hello");
        assert_eq!(rt.ui_snapshot().phase, RoomPhase::Connecting);
        assert_eq!(
            room_join_live_impl(&rt, "TEAM-NEW".into(), None)
                .await
                .unwrap_err()
                .code,
            ErrorCode::InvalidState
        );
        let canceled = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            room_cancel_join_impl(&rt),
        )
        .await
        .unwrap();
        assert_eq!(canceled.phase, RoomPhase::Lobby);
        let join_result = tokio::time::timeout(std::time::Duration::from_secs(5), joining)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(join_result.unwrap_err().code, ErrorCode::InvalidState);
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
                .await
                .unwrap()
                .unwrap(),
            "closed-before-welcome"
        );
        assert_eq!(rt.ui_snapshot().phase, RoomPhase::Lobby);
        assert!(rt.raw_room_key.read().unwrap().is_none());
        assert!(!rt.has_live_signaling());
        assert!(rt.ui_snapshot().coord.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn welcome_adjacent_authoritative_events_are_not_discarded() {
        let (rt, dir) = test_runtime("welcome-adjacent");
        let generation = rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), None).await.unwrap();
        let initial = rt.ui_snapshot().coord.unwrap();
        let mut next = initial.clone();
        next.state_epoch += 1;
        let mut pending = std::collections::VecDeque::new();
        buffer_join_event(
            &rt,
            &mut pending,
            SignalingEvent::StateSync {
                snapshot: Box::new(next.clone()),
                reason: "peer_joined".into(),
            },
        );
        buffer_join_event(
            &rt,
            &mut pending,
            SignalingEvent::Disconnected {
                reason: "fixture".into(),
            },
        );
        let Some(SignalingEvent::StateSync { snapshot, reason }) = pending.pop_front() else {
            panic!("welcome-adjacent snapshot lost");
        };
        assert_eq!(
            rt.ui_snapshot().coord.unwrap().state_epoch,
            initial.state_epoch
        );
        assert!(apply_room_state_sync(&rt, generation, *snapshot, &reason).is_some());
        assert_eq!(
            rt.ui_snapshot().coord.unwrap().state_epoch,
            next.state_epoch
        );
        assert!(matches!(
            pending.pop_front(),
            Some(SignalingEvent::Disconnected { .. })
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_reset_permit_cannot_target_new_room() {
        let (rt, dir) = test_runtime("reset-generation");
        let old = rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), None).await.unwrap();
        assert!(rt.request_room_reset(old));
        rt.shutdown_all().await;
        let new = rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-NEW".into(), None).await.unwrap();
        assert!(!rt.request_room_reset(old));
        assert_ne!(rt.room_reset_generation.load(Ordering::Acquire), new);
        assert!(rt.request_room_reset(new));
        assert_eq!(rt.room_reset_generation.load(Ordering::Acquire), new);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn old_share_sync_cleanup_cannot_touch_rejoined_room() {
        let (rt, dir) = test_runtime("stale-share-cleanup");
        let generation = rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), None).await.unwrap();
        let initial = share_start_impl(
            &rt,
            QualityPresetId::Office1080p30,
            ShareSourceKind::Display,
            "display-1".into(),
            false,
            None,
        )
        .await
        .unwrap()
        .coord
        .unwrap();
        let op = rt.room_op.lock().await;
        let pending_token = rt.begin_share_transition().unwrap();
        let mut stopped = initial.clone();
        stopped.state_epoch += 1;
        stopped.share.status = ShareCoordStatus::Idle;
        stopped.share.sharer_peer_id = None;
        // The old implementation awaited capture stop before applying this
        // snapshot, blocking the state driver. Authority changes immediately.
        let cleanup = apply_room_state_sync(&rt, generation, stopped, "share_stopped")
            .unwrap()
            .unwrap();
        assert_eq!(
            rt.ui_snapshot().coord.unwrap().share.status,
            ShareCoordStatus::Idle
        );
        assert!(!rt.share_transition_current(pending_token));
        let mut task = std::pin::pin!(cleanup_revoked_share(&rt, cleanup));
        tokio::select! {
            biased;
            _=&mut task => panic!("cleanup must serialize on room_op"),
            _=tokio::task::yield_now()=>{},
        }
        // Model the leave/new join winning room_op before deferred cleanup.
        rt.invalidate_room_operation();
        rt.shutdown_room_locked().await;
        let new_generation = rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-NEW".into(), None).await.unwrap();
        let new_token = rt.begin_share_transition().unwrap();
        rt.session.write().unwrap().local_share.hide_local_mirror = true;
        drop(op);
        task.await;
        assert!(rt.share_transition_current(new_token));
        assert!(rt.ui_snapshot().local_share.hide_local_mirror);
        let before = rt.ui_snapshot().coord.unwrap();
        assert!(apply_room_state_sync(&rt, generation, initial, "late_sync").is_none());
        assert_eq!(rt.ui_snapshot().coord.unwrap(), before);
        assert_eq!(*rt.room_generation.borrow(), new_generation);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn share_ack_requires_every_authority_field_and_cancellation_returns_immediately() {
        let (rt, dir) = test_runtime("share-ack-exact");
        rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), None).await.unwrap();
        let valid = {
            let mut session = rt.session.write().unwrap();
            let peer = session.self_peer_id.clone();
            let coord = session.coord.as_mut().unwrap();
            coord.state_epoch = 5;
            coord.share.status = ShareCoordStatus::Active;
            coord.share.sharer_peer_id = peer;
            coord.share.share_epoch = 3;
            coord.share.source_kind = Some(ShareSourceKind::Display);
            coord.share.source_display_id = Some("test-display".into());
            coord.share.display_width = 1920;
            coord.share.display_height = 1080;
            coord.share.has_audio = false;
            coord.clone()
        };
        let open = |token| {
            rt.open_share_if_current(
                token,
                3,
                5,
                ShareSourceKind::Display,
                "test-display",
                1920,
                1080,
                false,
            )
        };
        let token = rt.begin_share_transition().unwrap();
        for case in 0..9 {
            let mut mismatch = valid.clone();
            match case {
                0 => mismatch.state_epoch = 4,
                1 => mismatch.share.share_epoch = 4,
                2 => mismatch.share.sharer_peer_id = Some("wrong-peer".into()),
                3 => mismatch.share.status = ShareCoordStatus::Idle,
                4 => mismatch.share.source_kind = Some(ShareSourceKind::Window),
                5 => mismatch.share.source_display_id = Some("other-display".into()),
                6 => mismatch.share.display_width = 1280,
                7 => mismatch.share.display_height = 720,
                8 => mismatch.share.has_audio = true,
                _ => unreachable!(),
            }
            rt.session.write().unwrap().coord = Some(mismatch);
            assert!(!open(token), "ack mismatch case {case}");
        }
        rt.session.write().unwrap().coord = Some(valid);
        assert!(
            wait_for_share_ack(
                &rt,
                token,
                3,
                4,
                ShareSourceKind::Display,
                "test-display",
                1920,
                1080,
                false
            )
            .await
        );
        rt.cut_local_sender();
        assert!(
            !tokio::time::timeout(
                std::time::Duration::from_millis(100),
                wait_for_share_ack(
                    &rt,
                    token,
                    3,
                    4,
                    ShareSourceKind::Display,
                    "test-display",
                    1920,
                    1080,
                    false
                )
            )
            .await
            .unwrap(),
            "a stale token must not wait for the full acknowledgement deadline"
        );
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn share_swap_commit_preserves_old_owner_on_invalid_consent_or_capture_failure() {
        let (mut rt, dir) = test_runtime("approved-swap");
        // Use the real CaptureManager with a deterministic synthetic OS
        // backend. The desktop's permissive MockVideoCapture accepts any
        // source ID and cannot exercise a missing-source failure.
        let sources = rt.capture.list_sources().await.unwrap();
        rt.capture = Arc::new(ll_capture::CaptureManager::new_with_backend(
            ll_capture::MockCaptureBackend::with_sources(sources),
        ));
        rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), None).await.unwrap();
        let original = {
            let mut session = rt.session.write().unwrap();
            let self_id = session.self_peer_id.clone().unwrap();
            let coord = session.coord.as_mut().unwrap();
            coord.state_epoch = 10;
            coord.share.status = ShareCoordStatus::Active;
            coord.share.share_epoch = 3;
            let mut other = coord.peers[0].clone();
            other.peer_id = "old-owner".into();
            other.nickname = "Remote fixture".into();
            other.avatar_slot = 1;
            coord.peers.push(other);
            coord.share.sharer_peer_id = Some("old-owner".into());
            coord.share.pending_swap = Some(PendingSwapState {
                swap_id: "approved-swap".into(),
                requester_peer_id: self_id,
                expires_at_ms: AppRuntime::now_ms().saturating_add(30_000),
                approved: false,
            });
            coord.clone()
        };
        let attempt = |source: &str| {
            share_swap_commit_impl(
                &rt,
                "approved-swap".into(),
                QualityPresetId::Office1080p30,
                ShareSourceKind::Display,
                source.to_string(),
                false,
                None,
            )
        };
        assert_eq!(
            attempt("display-1").await.unwrap_err().code,
            ErrorCode::InvalidState
        );
        assert!(rt.capture.active_capture_source().is_none());
        assert_eq!(rt.ui_snapshot().coord.unwrap().share, original.share);
        let mut expired = original.clone();
        let pending = expired.share.pending_swap.as_mut().unwrap();
        pending.approved = true;
        pending.expires_at_ms = 0;
        rt.session.write().unwrap().coord = Some(expired);
        assert_eq!(
            attempt("display-1").await.unwrap_err().code,
            ErrorCode::InvalidState
        );
        assert!(rt.capture.active_capture_source().is_none());

        let mut approved = original.clone();
        approved.share.pending_swap.as_mut().unwrap().approved = true;
        rt.session.write().unwrap().coord = Some(approved.clone());
        assert!(attempt("missing-display").await.is_err());
        assert!(rt.capture.active_capture_source().is_none());
        assert_eq!(rt.ui_snapshot().coord.unwrap().share, approved.share);

        let completed = attempt("display-1").await.unwrap();
        let coord = completed.coord.unwrap();
        assert_eq!(coord.share.sharer_peer_id, completed.self_peer_id);
        assert_eq!(coord.share.share_epoch, 4);
        assert!(coord.share.pending_swap.is_none());
        assert_eq!(coord.share.source_display_id.as_deref(), Some("display-1"));
        assert!(rt.capture.active_capture_source().is_some());
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_swap_cleanup_cannot_touch_a_new_generation() {
        let (rt, dir) = test_runtime("stale-swap-cleanup");
        rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), None).await.unwrap();
        let stale = rt.begin_share_transition().unwrap();
        rt.invalidate_room_operation();
        rt.shutdown_room_locked().await;
        rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-NEW".into(), None).await.unwrap();
        share_start_impl(
            &rt,
            QualityPresetId::Office1080p30,
            ShareSourceKind::Display,
            "display-1".into(),
            false,
            None,
        )
        .await
        .unwrap();
        let current = rt.ui_snapshot();
        let _op = rt.room_op.lock().await;
        cleanup_failed_swap_locked(&rt, stale).await;
        assert_eq!(rt.ui_snapshot().coord, current.coord);
        assert!(rt.capture.active_capture_source().is_some());
        drop(_op);
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_share_ack_cannot_reopen_after_cut_or_room_leave() {
        let (rt, dir) = test_runtime("share-ack-fence");
        rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), Some("Alice".into()))
            .await
            .unwrap();
        {
            let mut session = rt.session.write().unwrap();
            let peer = session.self_peer_id.clone();
            let coord = session.coord.as_mut().unwrap();
            coord.state_epoch = 5;
            coord.share.status = ShareCoordStatus::Active;
            coord.share.sharer_peer_id = peer;
            coord.share.share_epoch = 3;
            coord.share.source_kind = Some(ShareSourceKind::Display);
            coord.share.source_display_id = Some("test-display".into());
            coord.share.display_width = 1920;
            coord.share.display_height = 1080;
            coord.share.has_audio = false;
        }
        let open = |token| {
            rt.open_share_if_current(
                token,
                3,
                5,
                ShareSourceKind::Display,
                "test-display",
                1920,
                1080,
                false,
            )
        };
        let token = rt.begin_share_transition().unwrap();
        assert!(open(token));
        // A same-room source cutoff is enough to invalidate an outstanding ACK.
        rt.cut_local_sender();
        assert!(!open(token));
        let current = rt.begin_share_transition().unwrap();
        assert!(open(current));
        // Recreate the cancellation interval: coordinator still says we own the
        // old share, because shutdown has not yet acquired room_op.
        let op = rt.room_op.lock().await;
        rt.invalidate_room_operation();
        assert!(!open(current));
        assert!(rt.begin_share_transition().is_err());
        assert_eq!(rt.ui_snapshot().coord.unwrap().share.share_epoch, 3);
        drop(op);
        rt.shutdown_all().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn user_stop_cuts_pending_share_before_waiting_for_room_operation() {
        let (rt, dir) = test_runtime("pending-share-stop");
        rt.begin_room_operation();
        room_join_impl(&rt, "TEAM-ABC".into(), Some("Alice".into()))
            .await
            .unwrap();
        share_start_impl(
            &rt,
            QualityPresetId::Office1080p30,
            ShareSourceKind::Display,
            "display-1".into(),
            false,
            None,
        )
        .await
        .unwrap();
        let initial = rt.ui_snapshot().coord.unwrap();
        let room = *rt.room_generation.borrow();
        let op = rt.room_op.lock().await;
        let token = rt.begin_share_transition().unwrap();
        let mut stop = std::pin::pin!(share_stop_impl(&rt));
        tokio::select! {
            biased;
            _=&mut stop => panic!("cleanup must wait for pending source operation"),
            _=tokio::task::yield_now()=>{},
        }
        assert!(!rt.share_transition_current(token));
        assert!(rt.begin_share_transition().is_err());
        assert_eq!(*rt.room_generation.borrow(), room);
        assert_eq!(
            rt.ui_snapshot().coord.unwrap().share.share_epoch,
            initial.share.share_epoch
        );
        assert!(!rt.open_share_if_current(
            token,
            initial.share.share_epoch,
            initial.state_epoch,
            ShareSourceKind::Display,
            "display-1",
            initial.share.display_width,
            initial.share.display_height,
            false
        ));
        drop(op);
        let stopped = stop.await.unwrap();
        assert_eq!(stopped.coord.unwrap().share.status, ShareCoordStatus::Idle);
        assert_eq!(stopped.phase, RoomPhase::Active);
        assert_eq!(*rt.room_generation.borrow(), room);
        assert!(rt.begin_share_transition().is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn manual_reconnect_keeps_existing_chat_and_mutes() {
        let (rt, dir) = test_runtime("reconnect");
        room_join_impl(&rt, "TEAM-ABC".into(), Some("Alice".into()))
            .await
            .unwrap();
        {
            let mut session = rt.session.write().unwrap();
            let peer = session.self_peer_id.clone().unwrap();
            session
                .chat
                .push_text(
                    "msg-retained".into(),
                    peer,
                    0,
                    "existing".into(),
                    &[],
                    false,
                )
                .unwrap();
            session.local_voice.muted = false;
        }
        let snapshot = room_reset_reconnect_impl(&rt).await.unwrap();
        assert_eq!(snapshot.phase, RoomPhase::Active);
        assert!(snapshot.local_voice.muted);
        assert_eq!(snapshot.chat.messages.len(), 1);
        assert_eq!(snapshot.chat.messages[0].msg_id, "msg-retained");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_failure_preserves_previous_memory_value() {
        let (rt, dir) = test_runtime("settings-failure");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&rt.settings_path).unwrap(); // file rename onto directory fails
        let before = rt.settings.read().unwrap().clone();
        assert!(settings_update_impl(
            &rt,
            PartialLocalSettings {
                self_nickname: Some("new nick".into()),
                ..Default::default()
            }
        )
        .is_err());
        assert_eq!(
            rt.settings.read().unwrap().self_nickname,
            before.self_nickname
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sender_fallback_preserves_hardware_or_unknown_and_only_limits_ultra() {
        use QualityPresetId::{High1440p60, Office1080p30, Ultra4k60};
        assert_eq!(
            sender_preset_for_capability(Ultra4k60, Some(false)),
            High1440p60
        );
        assert_eq!(
            sender_preset_for_capability(Ultra4k60, Some(true)),
            Ultra4k60
        );
        assert_eq!(sender_preset_for_capability(Ultra4k60, None), Ultra4k60);
        assert_eq!(
            sender_preset_for_capability(Office1080p30, Some(false)),
            Office1080p30
        );
    }

    #[tokio::test]
    async fn share_start_and_source_switch_advertise_native_retina_or_safe_4k() {
        let (mut rt, dir) = test_runtime("retina-native-share");
        let make_source = |id: &str, width, height| CaptureSourceInfo {
            id: id.into(),
            name: id.into(),
            kind: ShareSourceKind::Display,
            is_primary: id == "display:retina",
            bounds: ll_proto::DisplayBounds {
                x: 0,
                y: 0,
                width,
                height,
                coord_space: ll_proto::DisplayCoordSpace::MacGlobalPt,
            },
            scale_factor_pct: 200,
            thumb_data_url: None,
        };
        let capture = Arc::new(ll_capture::CaptureManager::new_with_backend(
            ll_capture::MockCaptureBackend::with_sources(vec![
                make_source("display:retina", 1728, 1117),
                make_source("display:5k", 2560, 1440),
            ]),
        ));
        rt.capture = capture.clone();
        room_join_impl(&rt, "RETINA-SHARE-TEST".into(), None)
            .await
            .unwrap();
        let started = share_start_impl(
            &rt,
            QualityPresetId::Ultra4k60,
            ShareSourceKind::Display,
            "display:retina".into(),
            false,
            None,
        )
        .await
        .unwrap()
        .coord
        .unwrap()
        .share;
        assert_eq!(
            (started.display_width, started.display_height),
            (3456, 2234)
        );
        let frame = capture.backend().emit_synthetic_frame().unwrap();
        assert_eq!((frame.width, frame.height), (3456, 2234));
        assert_eq!(capture.active_source().unwrap().bounds.width, 1728);

        // Switching the sender's active preset uses the same source, not a
        // new source picker/default. Capture and authoritative geometry are
        // reconfigured for each new sharing epoch.
        let room_generation = *rt.room_generation.borrow();
        let mut previous_epoch = started.share_epoch;
        for (preset, expected) in [
            (QualityPresetId::High1440p60, (2226, 1440)),
            (QualityPresetId::Office1080p30, (1670, 1080)),
            (QualityPresetId::Ultra4k60, (3456, 2234)),
        ] {
            let switched = share_set_sender_preset_impl(&rt, preset)
                .await
                .unwrap()
                .coord
                .unwrap()
                .share;
            assert_eq!(switched.preset_id, preset);
            assert_eq!((switched.display_width, switched.display_height), expected);
            assert_eq!(
                switched.source_display_id.as_deref(),
                Some("display:retina")
            );
            assert!(switched.share_epoch > previous_epoch);
            previous_epoch = switched.share_epoch;
            assert_eq!(*rt.room_generation.borrow(), room_generation);
            let frame = capture.backend().emit_synthetic_frame().unwrap();
            assert_eq!((frame.width, frame.height), expected);
            assert_eq!(capture.active_preset(), Some(preset));
        }
        let same = share_set_sender_preset_impl(&rt, QualityPresetId::Ultra4k60)
            .await
            .unwrap()
            .coord
            .unwrap()
            .share;
        assert_eq!(same.share_epoch, previous_epoch);

        let switched = share_switch_source_impl(
            &rt,
            ShareSourceKind::Display,
            "display:5k".into(),
            false,
            None,
        )
        .await
        .unwrap()
        .coord
        .unwrap()
        .share;
        assert_eq!(
            (switched.display_width, switched.display_height),
            (3840, 2160)
        );
        let frame = capture.backend().emit_synthetic_frame().unwrap();
        assert_eq!((frame.width, frame.height), (3840, 2160));
        room_leave_impl(&rt, false).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn room_lifecycle_key_reveal_share_and_sanitized_diag() {
        let (rt, dir) = test_runtime("lifecycle");

        // Short key rejected
        let err = room_join_impl(&rt, "abc".into(), None).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::KeyTooShort);

        // Join with valid key
        let secret_key = "TEAM-SECRET-2026";
        let snap = room_join_impl(&rt, secret_key.into(), Some("AliceDev".into()))
            .await
            .unwrap();
        assert_eq!(snap.phase, RoomPhase::Active);
        assert!(snap.can_reveal_key);
        assert!(snap.img_base_url.is_some());
        assert!(snap.local_voice.muted);
        assert!(!rt.wake_lock.is_active());

        // Reveal key allowed in L1 voice-only
        let revealed = room_reveal_key_impl(&rt).unwrap();
        assert_eq!(revealed.raw_key, secret_key);
        assert_eq!(revealed.expires_in_ms, 10_000);

        // Unmute activates wake lock
        let snap_unmuted = audio_set_muted_impl(&rt, false).await.unwrap();
        assert!(!snap_unmuted.local_voice.muted);
        assert!(rt.wake_lock.is_active());

        // Start screen share blocks key reveal & sets mirror protection
        let snap_share = share_start_impl(
            &rt,
            QualityPresetId::Office1080p30,
            ShareSourceKind::Display,
            "display-1".into(),
            true,
            None,
        )
        .await
        .unwrap();
        assert!(!snap_share.can_reveal_key);
        assert!(snap_share.local_share.hide_local_mirror);
        assert_eq!(
            room_reveal_key_impl(&rt).unwrap_err().code,
            ErrorCode::KeyHiddenInShare
        );

        // Emergency banner persists until explicit ctrl_dismiss_emergency_banner
        {
            let mut sess = rt.session.write().unwrap();
            let _ = sess.on_emergency_hotkey();
            assert!(sess.local_control.emergency_still_sharing_banner);
        }
        let dismissed = ctrl_dismiss_emergency_banner_impl(&rt).unwrap();
        assert!(!dismissed.local_control.emergency_still_sharing_banner);

        // Sanitized diagnostic report MUST NOT leak room key or nickname
        let diag = diag_export_sanitized_impl(&rt, "clipboard".into(), None)
            .await
            .unwrap();
        assert!(!diag.json.contains(secret_key));
        assert!(!diag.json.contains("AliceDev"));

        // Leave room with keep_key=true wipes session/nonce/wake_lock and returns form key
        let left = room_leave_impl(&rt, true).await;
        assert_eq!(left.ui_snapshot.phase, RoomPhase::Lobby);
        assert_eq!(left.kept_key.as_deref(), Some(secret_key));
        assert!(rt.active_nonce.read().unwrap().is_none());
        assert!(!rt.wake_lock.is_active());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn updater_check_unconfigured_sets_unconfigured_state() {
        let (rt, dir) = test_runtime("upd-unconf");
        let err = updater_check_impl(&rt, Some(UpdateChannel::Stable))
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::UpdateUnconfigured);
        assert_eq!(
            rt.ui_snapshot().updater.status,
            UpdaterStatusKind::Unconfigured
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
