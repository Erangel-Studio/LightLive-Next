//! Concrete [`CaptureManager`] implementing [`ll_proto::VideoCapturePort`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{
    DisplayBounds, ErrorCode, LlError, QualityPresetId, ShareSourceKind, VideoCapturePort,
};

use crate::anti_mirror::is_window_mostly_on_display;
use crate::backend::{
    CaptureEvent, CaptureEventCallback, CaptureOsBackend, CapturedRawFrame, EncodeFeedbackCallback,
    EncodedFrameCallback, FrameCallback, NativeCaptureDiagnostics,
};

#[cfg(target_os = "macos")]
pub type NativeCaptureBackend = crate::mac_sck::MacSckBackend;

#[cfg(target_os = "windows")]
pub type NativeCaptureBackend = crate::win_wgc::WinWgcBackend;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub type NativeCaptureBackend = crate::mock::MockCaptureBackend;

/// Capture manager lifecycle notifications carry the exact committed generation.
/// OS backends emit unscoped events; the manager adds the generation before dispatch.
pub type ManagedCaptureEventCallback = Arc<dyn Fn(u64, CaptureEvent) + Send + Sync>;

#[derive(Default)]
struct ManagerState {
    self_window_bounds: Option<DisplayBounds>,
    cached_sources: Vec<CaptureSourceInfo>,
    active_source: Option<CaptureSourceInfo>,
    active_preset: Option<QualityPresetId>,
    generation: u64,
    closed_generation: Option<u64>,
    local_preview: crate::local_preview::LocalPreview,
    frame_callback: Option<FrameCallback>,
    encoded_frame_callback: Option<EncodedFrameCallback>,
    native_encoded_active: bool,
    event_callback: Option<ManagedCaptureEventCallback>,
}

/// High-level screen/window capture manager wrapping any [`CaptureOsBackend`].
///
/// Tracks the application's own window bounds for anti-Hall-of-Mirrors checks,
/// caches enumerated display bounds, and dispatches captured raw frames and
/// source-closed events to registered callbacks.
pub struct CaptureManager<B: CaptureOsBackend> {
    backend: B,
    state: Arc<RwLock<ManagerState>>,
    next_generation: AtomicU64,
    operation: tokio::sync::Mutex<()>,
}

impl CaptureManager<NativeCaptureBackend> {
    /// Creates a [`CaptureManager`] backed by the current OS native implementation
    /// (`MacSckBackend` on macOS, `WinWgcBackend` on Windows).
    pub fn new_native() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::new_with_backend(crate::mac_sck::MacSckBackend::new())
        }
        #[cfg(target_os = "windows")]
        {
            Self::new_with_backend(crate::win_wgc::WinWgcBackend::new())
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self::new_with_backend(crate::mock::MockCaptureBackend::default())
        }
    }
}

impl<B: CaptureOsBackend> CaptureManager<B> {
    /// Creates a [`CaptureManager`] with an explicit backend (e.g., [`crate::mock::MockCaptureBackend`]).
    pub fn new_with_backend(backend: B) -> Self {
        Self {
            backend,
            state: Arc::new(RwLock::new(ManagerState::default())),
            next_generation: AtomicU64::new(1),
            operation: tokio::sync::Mutex::new(()),
        }
    }

    /// Returns a reference to the underlying OS or mock backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Returns whether OS screen capture permission is currently granted.
    pub fn has_screen_capture_permission(&self) -> bool {
        self.backend.has_screen_capture_permission()
    }

    pub fn native_capture_diagnostics(&self) -> Option<NativeCaptureDiagnostics> {
        self.backend.native_capture_diagnostics()
    }

    /// Updates the current bounds of LightLive's own window for anti-Hall-of-Mirrors checks.
    pub fn set_self_window_bounds(&self, bounds: Option<DisplayBounds>) {
        if let Ok(mut guard) = self.state.write() {
            guard.self_window_bounds = bounds;
        }
    }

    /// Returns the last configured self-window bounds, or the backend's OS-reported fallback.
    pub fn self_window_bounds(&self) -> Option<DisplayBounds> {
        let configured = self.state.read().ok().and_then(|g| g.self_window_bounds);
        configured.or_else(|| self.backend.query_self_window_bounds())
    }

    /// Enable preview only for the currently authorized native source.
    pub fn enable_local_preview(&self, epoch: u32, kind: ShareSourceKind, source_id: &str) {
        if let Ok(mut guard) = self.state.write() {
            if epoch != 0
                && guard.generation != 0
                && guard
                    .active_source
                    .as_ref()
                    .is_some_and(|s| s.kind == kind && s.id == source_id)
            {
                guard.local_preview.enable(epoch);
            }
        }
    }

    pub fn clear_local_preview(&self) {
        if let Ok(mut guard) = self.state.write() {
            guard.local_preview.clear();
        }
    }

    pub fn local_preview_packet(&self, epoch: u32) -> Option<Vec<u8>> {
        self.state.read().ok()?.local_preview.packet(epoch)
    }

    /// Registers or clears the callback receiving raw captured frames.
    pub fn set_frame_callback(&self, cb: Option<FrameCallback>) {
        if let Ok(mut guard) = self.state.write() {
            guard.frame_callback = cb;
        }
    }

    pub fn set_encoded_frame_callback(&self, cb: Option<EncodedFrameCallback>) {
        if let Ok(mut guard) = self.state.write() {
            guard.encoded_frame_callback = cb;
        }
    }

    pub fn set_encode_feedback_callback(&self, cb: Option<EncodeFeedbackCallback>) {
        self.backend.set_encode_feedback_callback(cb);
    }

    /// Registers or clears the callback receiving capture lifecycle events (e.g., `SourceClosed`).
    pub fn set_event_callback(&self, cb: Option<ManagedCaptureEventCallback>) {
        if let Ok(mut guard) = self.state.write() {
            guard.event_callback = cb;
        }
    }

    /// The generation of the committed live source, if any.
    pub fn active_generation(&self) -> Option<u64> {
        let state = self.state.read().ok()?;
        (state.generation != 0 && state.active_source.is_some()).then_some(state.generation)
    }

    /// A queued close event is authoritative only until a replacement or explicit
    /// stop supersedes it. Source IDs may be reused even within the same room.
    pub fn is_current_closed_generation(&self, generation: u64) -> bool {
        self.state
            .read()
            .is_ok_and(|state| state.generation == 0 && state.closed_generation == Some(generation))
    }

    /// Returns the currently captured source, if a capture session is active.
    pub fn active_source(&self) -> Option<CaptureSourceInfo> {
        self.state.read().ok().and_then(|g| g.active_source.clone())
    }

    /// Returns the active quality preset, if a capture session is active.
    pub fn active_preset(&self) -> Option<QualityPresetId> {
        self.state.read().ok().and_then(|g| g.active_preset)
    }

    fn resolve_display_bounds(&self, display_id: &str) -> Option<DisplayBounds> {
        if let Ok(guard) = self.state.read() {
            if let Some(active) = &guard.active_source {
                if active.kind == ShareSourceKind::Display && active.id == display_id {
                    return Some(active.bounds);
                }
            }
            if let Some(cached) = guard
                .cached_sources
                .iter()
                .find(|s| s.kind == ShareSourceKind::Display && s.id == display_id)
            {
                return Some(cached.bounds);
            }
        }
        self.backend.find_display_bounds(display_id)
    }
}

#[async_trait]
impl<B: CaptureOsBackend> VideoCapturePort for CaptureManager<B> {
    fn active_capture_source(&self) -> Option<CaptureSourceInfo> {
        self.active_source()
    }

    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError> {
        let sources = self.backend.list_sources().await?;
        if let Ok(mut guard) = self.state.write() {
            guard.cached_sources = sources.clone();
        }
        Ok(sources)
    }

    async fn start_capture(
        &self,
        source_kind: ShareSourceKind,
        source_id: &str,
        preset: QualityPresetId,
    ) -> Result<CaptureSourceInfo, LlError> {
        let _operation = self.operation.lock().await;
        self.clear_local_preview();
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let closed = Arc::new(AtomicBool::new(false));
        let closed_event = Arc::clone(&closed);
        let state_for_frame = Arc::clone(&self.state);
        let pending_frame = Arc::new(StdMutex::new(None));
        let pending_cb = Arc::clone(&pending_frame);
        let pending_encoded_frame = Arc::new(StdMutex::new(None));
        let pending_encoded_cb = Arc::clone(&pending_encoded_frame);
        let initialized = Arc::new(AtomicBool::new(false));
        let initialized_cb = Arc::clone(&initialized);
        let on_frame: FrameCallback = Arc::new(move |frame: CapturedRawFrame| {
            let cb = state_for_frame.write().ok().and_then(|mut g| {
                if g.generation == generation {
                    g.local_preview.accept(&frame);
                    if g.native_encoded_active {
                        g.native_encoded_active = false;
                    }
                    g.frame_callback.clone()
                } else {
                    None
                }
            });
            if let Some(callback) = cb {
                callback(frame);
            } else if !initialized_cb.load(Ordering::Acquire) {
                // Startup frames are not forwarded until successful commit; keep only latest.
                if let Ok(mut pending) = pending_cb.lock() {
                    *pending = Some(frame);
                }
            }
        });

        let state_for_encoded = Arc::clone(&self.state);
        let initialized_for_encoded = Arc::clone(&initialized);
        let on_encoded: EncodedFrameCallback = Arc::new(move |frame| {
            let mut guard = match state_for_encoded.write() {
                Ok(guard) => guard,
                Err(_) => return,
            };
            if guard.generation != generation {
                drop(guard);
                if !initialized_for_encoded.load(Ordering::Acquire) {
                    if let Ok(mut pending) = pending_encoded_cb.lock() {
                        *pending = Some(frame);
                    }
                }
                return;
            }
            guard.native_encoded_active = true;
            let callback = guard.encoded_frame_callback.clone();
            drop(guard);
            if let Some(callback) = callback {
                callback(frame);
            }
        });

        let state_for_event = Arc::clone(&self.state);
        let on_event: CaptureEventCallback = Arc::new(move |event: CaptureEvent| {
            closed_event.store(true, Ordering::Release);
            let cb = {
                let mut guard = match state_for_event.write() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                if guard.generation != generation {
                    return;
                }
                match event {
                    CaptureEvent::SourceClosed {
                        source_id: ref closed_id,
                    } => {
                        if guard
                            .active_source
                            .as_ref()
                            .map(|s| s.id == *closed_id)
                            .unwrap_or(false)
                        {
                            guard.active_source = None;
                            guard.active_preset = None;
                            guard.generation = 0;
                            guard.closed_generation = Some(generation);
                            guard.native_encoded_active = false;
                            guard.local_preview.clear();
                        } else {
                            return;
                        }
                        guard.cached_sources.retain(|s| s.id != *closed_id);
                    }
                }
                guard.event_callback.clone()
            };
            if let Some(callback) = cb {
                callback(generation, event);
            }
        });

        self.backend.set_encoded_frame_callback(Some(on_encoded));
        let source = match self
            .backend
            .start_capture(source_kind, source_id, preset, on_frame, on_event)
            .await
        {
            Ok(source) => source,
            Err(error) => {
                // Backend start is transactional and preserves an existing capture on replacement failure.
                self.backend.set_encoded_frame_callback(None);
                self.backend.set_encode_feedback_callback(None);
                return Err(error);
            }
        };

        if closed.load(Ordering::Acquire) {
            {
                let mut guard = self.state.write().map_err(|_| {
                    LlError::with_detail(ErrorCode::Internal, "capture state lock poisoned")
                })?;
                guard.active_source = None;
                guard.active_preset = None;
                guard.generation = 0;
                guard.local_preview.clear();
            }
            let _ = self.backend.stop_capture().await;
            self.backend.set_encoded_frame_callback(None);
            self.backend.set_encode_feedback_callback(None);
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "capture source closed during initialization",
            ));
        }
        let mut guard = self.state.write().map_err(|_| {
            LlError::with_detail(ErrorCode::Internal, "capture state lock poisoned")
        })?;
        guard.generation = generation;
        guard.closed_generation = None;
        guard.native_encoded_active = false;
        guard.local_preview.prepare();
        let startup = pending_frame.lock().ok().and_then(|mut g| g.take());
        let startup_encoded = pending_encoded_frame.lock().ok().and_then(|mut g| g.take());
        if let Some(frame) = startup.as_ref() {
            guard.local_preview.accept(frame);
        }
        if startup_encoded.is_some() {
            guard.native_encoded_active = true;
        }
        guard.active_source = Some(source.clone());
        guard.active_preset = Some(preset);
        if let Some(existing) = guard
            .cached_sources
            .iter_mut()
            .find(|s| s.kind == source.kind && s.id == source.id)
        {
            *existing = source.clone();
        } else {
            guard.cached_sources.push(source.clone());
        }

        initialized.store(true, Ordering::Release);
        let cb = guard.frame_callback.clone();
        let encoded_cb = guard.encoded_frame_callback.clone();
        drop(guard);
        if let (Some(callback), Some(frame)) = (cb, startup) {
            callback(frame);
        }
        if let (Some(callback), Some(frame)) = (encoded_cb, startup_encoded) {
            callback(frame);
        }
        Ok(source)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        let _operation = self.operation.lock().await;
        // Invalidate before asynchronous OS teardown so no late frame is delivered.
        if let Ok(mut guard) = self.state.write() {
            guard.generation = 0;
            guard.closed_generation = None;
            guard.local_preview.clear();
        }
        // Teardown is best-effort at the OS layer, but the manager must always
        // forget the committed source and detach callbacks.  Returning early on
        // a backend error leaves `active_source` populated with generation 0,
        // which makes a subsequent source/resolution switch look committed even
        // though no capture thread is usable.
        let backend_result = self.backend.stop_capture().await;
        self.backend.set_encoded_frame_callback(None);
        self.backend.set_encode_feedback_callback(None);
        let mut guard = self.state.write().map_err(|_| {
            LlError::with_detail(ErrorCode::Internal, "capture state lock poisoned")
        })?;
        guard.active_source = None;
        guard.active_preset = None;
        guard.native_encoded_active = false;
        backend_result
    }

    fn is_self_window_on_display(&self, display_id: &str) -> bool {
        let Some(window_bounds) = self.self_window_bounds() else {
            return false;
        };
        let Some(display_bounds) = self.resolve_display_bounds(display_id) else {
            return false;
        };
        is_window_mostly_on_display(window_bounds, display_bounds)
    }

    fn native_encoder_active(&self) -> Option<bool> {
        self.native_capture_diagnostics().map(|diagnostics| diagnostics.active)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use ll_proto::DisplayCoordSpace;

    use super::*;
    use crate::mock::MockCaptureBackend;

    #[tokio::test]
    async fn mock_multi_monitor_negative_coord_listing_and_anti_mirror() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_windows_dual_monitor());
        let sources = manager.list_sources().await.expect("list sources");

        let left_2k = sources
            .iter()
            .find(|s| s.id == "display:win-left-2k")
            .expect("left 2K display present");
        assert_eq!(left_2k.bounds.x, -2560);
        assert_eq!(left_2k.bounds.width, 2560);
        assert_eq!(left_2k.bounds.height, 1440);
        assert_eq!(left_2k.bounds.coord_space, DisplayCoordSpace::WinVirtualPx);
        assert!(!left_2k.is_primary);

        let primary_4k = sources
            .iter()
            .find(|s| s.id == "display:win-primary")
            .expect("primary 4K display present");
        assert_eq!(primary_4k.bounds.x, 0);
        assert_eq!(primary_4k.bounds.width, 3840);
        assert_eq!(primary_4k.bounds.height, 2160);
        assert!(primary_4k.is_primary);

        // No self window bounds configured yet -> false
        assert!(!manager.is_self_window_on_display("display:win-primary"));
        assert!(!manager.is_self_window_on_display("display:win-left-2k"));

        // Move LightLive window mostly onto the left negative-coord monitor
        manager.set_self_window_bounds(Some(DisplayBounds {
            x: -1800,
            y: 200,
            width: 1280,
            height: 800,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }));
        assert!(manager.is_self_window_on_display("display:win-left-2k"));
        assert!(!manager.is_self_window_on_display("display:win-primary"));

        // Move LightLive window to straddle boundary with 70% on primary
        manager.set_self_window_bounds(Some(DisplayBounds {
            x: -300,
            y: 200,
            width: 1000,
            height: 800,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }));
        assert!(!manager.is_self_window_on_display("display:win-left-2k"));
        assert!(manager.is_self_window_on_display("display:win-primary"));
    }

    #[tokio::test]
    async fn macos_retina_mock_preserves_logical_points_and_scale_factor() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_macos_retina_dual_monitor());
        let sources = manager.list_sources().await.expect("list mac sources");

        let retina = sources
            .iter()
            .find(|s| s.id == "display:mac-1")
            .expect("retina display");
        assert_eq!(retina.bounds.coord_space, DisplayCoordSpace::MacGlobalPt);
        assert_eq!(retina.bounds.width, 1512);
        assert_eq!(retina.bounds.height, 982);
        assert_eq!(retina.scale_factor_pct, 200);

        // Window on Retina in MacGlobalPt
        manager.set_self_window_bounds(Some(DisplayBounds {
            x: 100,
            y: 100,
            width: 1200,
            height: 760,
            coord_space: DisplayCoordSpace::MacGlobalPt,
        }));
        assert!(manager.is_self_window_on_display("display:mac-1"));
        assert!(!manager.is_self_window_on_display("display:mac-2"));
    }

    #[tokio::test]
    async fn retina_screen_capture_uses_backing_pixels_without_changing_geometry() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_macos_retina_dual_monitor());
        let source = manager
            .start_capture(
                ShareSourceKind::Display,
                "display:mac-1",
                QualityPresetId::Ultra4k60,
            )
            .await
            .expect("start Retina capture");
        let frame = manager.backend().emit_synthetic_frame().expect("frame");
        assert_eq!((frame.width, frame.height), (3024, 1964));
        assert_eq!((source.bounds.width, source.bounds.height), (1512, 982));
        assert_eq!(source.bounds.coord_space, DisplayCoordSpace::MacGlobalPt);
        assert_eq!(frame.i420_or_bgra.len(), frame.expected_byte_len());
    }

    #[test]
    fn anti_mirror_works_before_list_sources_via_backend_fallback() {
        let backend = MockCaptureBackend::new_windows_dual_monitor();
        backend.set_self_window_bounds(Some(DisplayBounds {
            x: -2000,
            y: 100,
            width: 1200,
            height: 800,
            coord_space: DisplayCoordSpace::WinVirtualPx,
        }));
        let manager = CaptureManager::new_with_backend(backend);

        assert!(manager.is_self_window_on_display("display:win-left-2k"));
        assert!(!manager.is_self_window_on_display("display:win-primary"));
    }

    #[tokio::test]
    async fn start_stop_capture_lifecycle_and_frame_delivery() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_windows_dual_monitor());
        let frames: Arc<Mutex<Vec<CapturedRawFrame>>> = Arc::new(Mutex::new(Vec::new()));
        let frames_sink = Arc::clone(&frames);
        manager.set_frame_callback(Some(Arc::new(move |frame| {
            frames_sink.lock().unwrap().push(frame);
        })));

        let started = manager
            .start_capture(
                ShareSourceKind::Display,
                "display:win-primary",
                QualityPresetId::Game1080p60,
            )
            .await
            .expect("start capture");
        assert_eq!(started.id, "display:win-primary");
        assert_eq!(manager.active_preset(), Some(QualityPresetId::Game1080p60));
        assert!(manager.backend().is_capturing());

        // Emit one more synthetic frame deterministically
        let extra = manager
            .backend()
            .emit_synthetic_frame()
            .expect("extra synthetic frame");
        assert_eq!(extra.width, 1920);
        assert_eq!(extra.height, 1080);
        assert_eq!(extra.i420_or_bgra.len(), extra.expected_byte_len());

        {
            let captured = frames.lock().unwrap();
            assert_eq!(captured.len(), 2);
            assert!(captured[1].timestamp_us > captured[0].timestamp_us);
        }

        // Switching capture source to left 2K with I420 format
        manager
            .backend()
            .set_frame_format(crate::backend::RawFrameFormat::I420);
        let switched = manager
            .start_capture(
                ShareSourceKind::Display,
                "display:win-left-2k",
                QualityPresetId::Saver720p30,
            )
            .await
            .expect("switch capture source");
        assert_eq!(switched.id, "display:win-left-2k");
        assert_eq!(manager.active_preset(), Some(QualityPresetId::Saver720p30));
        {
            let captured = frames.lock().unwrap();
            let last = captured.last().expect("i420 frame delivered");
            assert_eq!(last.format, crate::backend::RawFrameFormat::I420);
            assert_eq!(last.width, 1280);
            assert_eq!(last.height, 720);
            assert_eq!(last.i420_or_bgra.len(), last.expected_byte_len());
        }

        manager.stop_capture().await.expect("stop capture");
        assert!(manager.active_source().is_none());
        assert!(manager.active_preset().is_none());
        assert!(!manager.backend().is_capturing());

        // Stopping again is idempotent
        manager.stop_capture().await.expect("idempotent stop");
    }

    #[tokio::test]
    async fn local_preview_requires_active_source_and_clears_at_switch_stop_and_close() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_windows_dual_monitor());
        manager
            .start_capture(
                ShareSourceKind::Display,
                "display:win-primary",
                QualityPresetId::Saver720p30,
            )
            .await
            .unwrap();
        manager.backend().emit_synthetic_frame();
        assert!(manager.local_preview_packet(7).is_none());
        manager.enable_local_preview(7, ShareSourceKind::Display, "wrong-id");
        manager.backend().emit_synthetic_frame();
        assert!(manager.local_preview_packet(7).is_none());
        manager.enable_local_preview(7, ShareSourceKind::Display, "display:win-primary");
        assert!(manager.local_preview_packet(7).is_some()); // static initial frame suffices.
        assert!(manager.local_preview_packet(8).is_none());

        manager
            .start_capture(
                ShareSourceKind::Window,
                "window:game-1001",
                QualityPresetId::Saver720p30,
            )
            .await
            .unwrap();
        assert!(manager.local_preview_packet(7).is_none());
        manager.enable_local_preview(8, ShareSourceKind::Window, "window:game-1001");
        manager.backend().emit_synthetic_frame();
        assert!(manager.local_preview_packet(8).is_some());
        manager.backend().simulate_source_closed("window:game-1001");
        assert!(manager.local_preview_packet(8).is_none());

        manager
            .start_capture(
                ShareSourceKind::Display,
                "display:win-primary",
                QualityPresetId::Saver720p30,
            )
            .await
            .unwrap();
        manager.enable_local_preview(9, ShareSourceKind::Display, "display:win-primary");
        manager.backend().emit_synthetic_frame();
        assert!(manager.local_preview_packet(9).is_some());
        manager.stop_capture().await.unwrap();
        assert!(manager.local_preview_packet(9).is_none());
    }

    #[tokio::test]
    async fn source_closed_event_clears_active_capture() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_windows_dual_monitor());
        let events: Arc<Mutex<Vec<(u64, CaptureEvent)>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        manager.set_event_callback(Some(Arc::new(move |generation, ev| {
            events_sink.lock().unwrap().push((generation, ev));
        })));

        manager
            .start_capture(
                ShareSourceKind::Window,
                "window:game-1001",
                QualityPresetId::Office1080p30,
            )
            .await
            .expect("start window capture");
        assert!(manager.active_source().is_some());
        let old_generation = manager.active_generation().unwrap();
        let sources = manager.list_sources().await.unwrap();

        manager.backend().simulate_source_closed("window:game-1001");

        assert!(manager.active_source().is_none());
        assert!(manager.active_preset().is_none());
        assert!(manager.is_current_closed_generation(old_generation));
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[(
                old_generation,
                CaptureEvent::SourceClosed {
                    source_id: "window:game-1001".to_owned()
                }
            )]
        );

        // The window ID can be reused by an OS or by a source-switch rollback.
        // A close notification already queued on the app's room lock must not
        // become authoritative once the new capture has committed.
        manager.backend().set_sources(sources);
        manager
            .start_capture(
                ShareSourceKind::Window,
                "window:game-1001",
                QualityPresetId::Office1080p30,
            )
            .await
            .unwrap();
        let new_generation = manager.active_generation().unwrap();
        assert_ne!(old_generation, new_generation);
        assert!(!manager.is_current_closed_generation(old_generation));
        manager.backend().simulate_source_closed("window:game-1001");
        assert!(!manager.is_current_closed_generation(old_generation));
        assert!(manager.is_current_closed_generation(new_generation));
        manager.stop_capture().await.unwrap();
        assert!(!manager.is_current_closed_generation(new_generation));
    }

    #[tokio::test]
    async fn failed_replacement_preserves_committed_capture_generation() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_windows_dual_monitor());
        manager
            .start_capture(
                ShareSourceKind::Display,
                "display:win-primary",
                QualityPresetId::Ultra4k60,
            )
            .await
            .unwrap();
        let generation = manager.active_generation().unwrap();
        // A disappearing window must not force a restart of the already healthy display.
        assert!(manager
            .start_capture(
                ShareSourceKind::Window,
                "window:missing",
                QualityPresetId::Ultra4k60,
            )
            .await
            .is_err());
        assert_eq!(manager.active_generation(), Some(generation));
        assert_eq!(manager.active_source().unwrap().id, "display:win-primary");
        assert!(manager.backend().is_capturing());
        assert!(manager.backend().emit_synthetic_frame().is_some());
    }

    #[tokio::test]
    async fn source_not_found_and_permission_denied_errors() {
        let manager =
            CaptureManager::new_with_backend(MockCaptureBackend::new_windows_dual_monitor());

        // Unknown source ID
        let err = manager
            .start_capture(
                ShareSourceKind::Display,
                "display:non-existent",
                QualityPresetId::Office1080p30,
            )
            .await
            .expect_err("unknown display should fail");
        assert_eq!(err.code, ErrorCode::InvalidState);

        // Wrong source kind for an existing display ID
        let err_kind = manager
            .start_capture(
                ShareSourceKind::Window,
                "display:win-primary",
                QualityPresetId::Office1080p30,
            )
            .await
            .expect_err("mismatched kind should fail");
        assert_eq!(err_kind.code, ErrorCode::InvalidState);

        // Permission denied
        manager.backend().set_permission_granted(false);
        assert!(!manager.has_screen_capture_permission());
        let err_perm = manager
            .start_capture(
                ShareSourceKind::Display,
                "display:win-primary",
                QualityPresetId::Office1080p30,
            )
            .await
            .expect_err("permission denied should fail");
        assert_eq!(err_perm.code, ErrorCode::ScreenPermDenied);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_macos_manager_lists_sources_without_panic() {
        let manager = CaptureManager::new_native();
        let sources = manager
            .list_sources()
            .await
            .expect("native macOS source listing should succeed");
        for src in sources
            .iter()
            .filter(|s| s.kind == ShareSourceKind::Display)
        {
            assert_eq!(src.bounds.coord_space, DisplayCoordSpace::MacGlobalPt);
            assert!(src.bounds.width > 0 && src.bounds.height > 0);
        }
    }
}
