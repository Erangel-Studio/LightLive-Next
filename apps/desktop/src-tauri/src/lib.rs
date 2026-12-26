//! LightLive-Next thin Tauri v2 desktop shell.
//!
//! Responsibilities:
//! - Single-instance lock (`tauri-plugin-single-instance`) focusing existing window on relaunch.
//! - Multi-monitor clamped window bounds restore + atomic `settings.json` persistence.
//! - Custom `ll-img` RAM-only chat image protocol with per-room session nonce.
//! - Window close = full cleanup (revoke control, stop share/media, clear chat/keys, release
//!   wake lock) and clean process exit with zero background residue.

pub mod commands;
mod control_latency;
mod controller_focus;
mod mic_test;
pub mod protocols;
pub mod remote_pill;
pub mod remote_safety;
pub mod settings;
mod v3;
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod voice_runtime;
pub mod wiring;

use std::sync::Arc;

use ll_proto::WindowBoundsSetting;
use tauri::{
    Emitter, LogicalPosition, LogicalSize, Manager, PhysicalPosition, PhysicalSize, WindowEvent,
};

use crate::protocols::{build_http_response, resolve_ll_img_request};
use crate::settings::{
    resolve_restored_window_bounds, save_settings_atomic, should_persist_window_bounds,
    MonitorWorkArea,
};
use crate::wiring::AppRuntime;

fn collect_monitor_work_areas(window: &tauri::WebviewWindow) -> Vec<MonitorWorkArea> {
    let Ok(monitors) = window.available_monitors() else {
        return Vec::new();
    };
    monitors
        .into_iter()
        .enumerate()
        .map(|(idx, m)| {
            let area = m.work_area();
            MonitorWorkArea {
                name: m
                    .name()
                    .cloned()
                    .unwrap_or_else(|| format!("DISPLAY{}", idx + 1)),
                x: area.position.x,
                y: area.position.y,
                width: area.size.width,
                height: area.size.height,
            }
        })
        .collect()
}

fn restore_window_bounds(window: &tauri::WebviewWindow, runtime: &AppRuntime) {
    let saved = runtime
        .settings
        .read()
        .ok()
        .and_then(|s| s.window_bounds.clone());
    let monitors = collect_monitor_work_areas(window);
    if let Some(restored) = resolve_restored_window_bounds(saved.as_ref(), &monitors) {
        let _ = window.set_size(PhysicalSize::new(restored.width, restored.height));
        let _ = window.set_position(PhysicalPosition::new(restored.x, restored.y));
    } else {
        let _ = window.set_size(LogicalSize::new(1280.0, 800.0));
        let _ = window.center();
    }
}

fn persist_current_window_bounds(window: &tauri::WebviewWindow, runtime: &AppRuntime) {
    let is_minimized = window.is_minimized().unwrap_or(false);
    let is_maximized = window.is_maximized().unwrap_or(false);
    let is_fullscreen = window.is_fullscreen().unwrap_or(false);
    if !should_persist_window_bounds(is_minimized, is_maximized, is_fullscreen) {
        return;
    }

    let Ok(pos) = window.outer_position() else {
        return;
    };
    let Ok(size) = window.outer_size() else {
        return;
    };
    let monitor_name = window
        .current_monitor()
        .ok()
        .flatten()
        .and_then(|m| m.name().cloned())
        .unwrap_or_else(|| "DISPLAY1".to_owned());

    let bounds = WindowBoundsSetting {
        x: pos.x,
        y: pos.y,
        width: size.width,
        height: size.height,
        monitor_name,
    };

    {
        let Ok(mut guard) = runtime.settings.write() else {
            return;
        };
        let mut next = guard.clone();
        next.window_bounds = Some(bounds);
        if save_settings_atomic(&runtime.settings_path, &next).is_ok() {
            *guard = next;
        }
    };
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[allow(unused_mut)]
    let builder = tauri::Builder::default();
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_global_shortcut::Builder::new().build());
    #[allow(unused_mut)]
    let mut builder = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .register_uri_scheme_protocol("ll-img", |ctx, request| {
            let app = ctx.app_handle();
            let resp = if let Some(runtime) = app.try_state::<Arc<AppRuntime>>() {
                let nonce = runtime.active_nonce.read().ok().and_then(|g| g.clone());
                if let Ok(sess) = runtime.session.read() {
                    resolve_ll_img_request(request.uri().path(), nonce.as_deref(), &sess.chat)
                } else {
                    resolve_ll_img_request("", None, &ll_room::ChatStore::new())
                }
            } else {
                resolve_ll_img_request("", None, &ll_room::ChatStore::new())
            };
            build_http_response(resp)
        })
        .setup(|app| {
            let config_dir = app
                .path()
                .app_config_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("lightlive-config"));
            let cache_dir = app
                .path()
                .app_cache_dir()
                .unwrap_or_else(|_| std::env::temp_dir().join("lightlive-cache"));

            let runtime = Arc::new(AppRuntime::new_with_defaults(
                config_dir.join("settings.json"),
                cache_dir.join("updates"),
                true,
            ));
            runtime.set_app_handle(app.handle().clone());
            runtime.start_inbound_media_pump();
            runtime.bind_capture_events();
            runtime.bind_share_audio();
            runtime.bind_updater_progress();
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                let weak = Arc::downgrade(&runtime);
                let registered =
                    remote_safety::register_emergency_shortcut(app.handle(), move || {
                        if let Some(rt) = weak.upgrade() {
                            rt.emergency_remote_stop();
                        }
                    });
                if let Ok(mut session) = runtime.session.write() {
                    session.guard.set_hotkey_registered(registered.is_ok());
                }
            }
            runtime.start_remote_watchdog();
            runtime.start_power_monitor();
            let pill = remote_pill::ensure_mini_pill_window(
                app.handle(),
                &remote_pill::MiniPillSpec::default(),
            );
            runtime
                .pill_ready
                .store(pill.is_ok(), std::sync::atomic::Ordering::Release);

            runtime.start_stats_emitter();
            v3::start(&runtime);

            if let Some(window) = app.get_webview_window("main") {
                restore_window_bounds(&window, &runtime);
                let _ = window.set_min_size(Some(LogicalSize::new(960.0, 640.0)));
                let _ = LogicalPosition::new(0.0, 0.0);
            }

            app.manage(runtime);

            #[cfg(all(debug_assertions, feature = "pilot"))]
            app.add_capability(
                tauri::ipc::CapabilityBuilder::new("pilot")
                    .window("main")
                    .window(remote_pill::MINI_PILL_LABEL)
                    .permission("pilot:default"),
            )?;

            Ok(())
        })
        .on_window_event(|window, event| {
            let app = window.app_handle();
            if window.label() == remote_pill::MINI_PILL_LABEL {
                if let (Some(wv), Some(runtime)) = (
                    app.get_webview_window(remote_pill::MINI_PILL_LABEL),
                    app.try_state::<Arc<AppRuntime>>(),
                ) {
                    remote_pill::handle_mini_pill_window_event(&wv, event, |bounds| {
                        runtime.on_control_pill_rect(bounds);
                    });
                }
                return;
            }
            if window.label() != "main" {
                return;
            }
            match event {
                WindowEvent::Focused(false) => {
                    if let Some(runtime) = app.try_state::<Arc<AppRuntime>>() {
                        runtime.controller_blur();
                    }
                }
                WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
                    if let Some(wv) = app.get_webview_window("main") {
                        if let Ok(actual) = wv.is_fullscreen() {
                            let _ = app.emit("ll://window_fullscreen", actual);
                        }
                    }
                    if let (Some(wv), Some(runtime)) = (
                        app.get_webview_window("main"),
                        app.try_state::<Arc<AppRuntime>>(),
                    ) {
                        persist_current_window_bounds(&wv, &runtime);
                    }
                }
                WindowEvent::CloseRequested { api, .. } => {
                    // Intercept close to guarantee deterministic teardown before process exit.
                    api.prevent_close();
                    if let (Some(wv), Some(runtime)) = (
                        app.get_webview_window("main"),
                        app.try_state::<Arc<AppRuntime>>(),
                    ) {
                        persist_current_window_bounds(&wv, &runtime);
                        let rt = Arc::clone(&runtime);
                        let app_handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            rt.shutdown_all().await;
                            app_handle.exit(0);
                        });
                    } else {
                        app.exit(0);
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_get_bootstrap,
            commands::settings_update,
            commands::window_set_fullscreen,
            commands::room_generate_key,
            commands::room_join,
            commands::room_cancel_join,
            commands::room_leave,
            commands::room_reset_reconnect,
            commands::room_reveal_key,
            commands::audio_set_muted,
            commands::audio_list_devices,
            commands::audio_mic_test_start,
            commands::audio_mic_test_stop,
            commands::audio_mic_test_status,
            commands::audio_speaker_test,
            commands::audio_set_devices,
            commands::audio_set_gains,
            commands::chat_send_text,
            commands::chat_send_image,
            commands::chat_retry_or_delete,
            commands::chat_save_image,
            commands::share_list_sources,
            commands::share_start,
            commands::share_switch_source,
            commands::share_stop,
            commands::share_set_sender_preset,
            commands::share_swap_request,
            commands::share_swap_decide,
            commands::share_swap_commit,
            commands::share_swap_cancel,
            commands::share_takeover_coord,
            commands::share_set_viewer_preset,
            commands::video_attach_channel,
            commands::video_local_preview,
            commands::video_detach_channel,
            commands::video_ack_channel,
            commands::video_channel_stats,
            commands::video_request_keyframe,
            commands::ctrl_request,
            commands::ctrl_cancel,
            commands::ctrl_decide,
            commands::ctrl_grant_direct,
            commands::ctrl_set_focus,
            commands::ctrl_send_input,
            commands::ctrl_pause,
            commands::ctrl_resume,
            commands::ctrl_revoke_only,
            commands::ctrl_stop_all,
            commands::ctrl_dismiss_emergency_banner,
            commands::ctrl_report_decoder_stall,
            commands::diag_export_sanitized,
            commands::perm_check_all,
            commands::perm_request_screen,
            commands::perm_request_accessibility,
            commands::perm_open_settings,
            commands::updater_check,
            commands::updater_download,
            commands::updater_cancel,
            commands::updater_install,
            commands::gamepad_get_slots,
            commands::gamepad_revoke_slot,
            v3::tools_v3_status,
            v3::tools_set_file_transfer_enabled,
            v3::tools_file_offer,
            v3::tools_file_decide,
            v3::tools_file_save,
            v3::tools_ping_request,
            v3::tools_ping_decide,
            v3::tools_ping_disconnect,
            v3::crash_consent,
            v3::crash_set_consent,
            v3::crash_preview,
            commands::crash_list_reports,
            commands::crash_clear_reports,
            commands::invite_list,
            commands::invite_create,
            commands::invite_revoke,
            commands::room_approval_config,
            commands::room_entry_decide,
        ]);

    #[cfg(all(debug_assertions, feature = "pilot"))]
    {
        builder = builder.plugin(tauri_plugin_pilot::init());
    }

    builder
        .run(tauri::generate_context!())
        .expect("error while running LightLive desktop application");
}
