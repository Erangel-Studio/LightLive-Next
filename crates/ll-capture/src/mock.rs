//! Deterministic mock capture backend for unit/integration testing across
//! multi-monitor negative coordinates, macOS Retina logical points, window sources,
//! anti-Hall-of-Mirrors checks, and synthetic frame / source-closed generation.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{DisplayBounds, DisplayCoordSpace, ErrorCode, LlError, QualityPresetId, ShareSourceKind};

use crate::backend::{
    fit_dimensions_to_preset, CaptureEvent, CaptureEventCallback, CaptureOsBackend,
    CapturedRawFrame, FrameCallback, RawFrameFormat,
};

struct ActiveMockSession {
    source: CaptureSourceInfo,
    preset: QualityPresetId,
    on_frame: FrameCallback,
    on_event: CaptureEventCallback,
}

/// Deterministic, thread-safe mock implementation of [`CaptureOsBackend`].
pub struct MockCaptureBackend {
    sources: RwLock<Vec<CaptureSourceInfo>>,
    self_window_bounds: RwLock<Option<DisplayBounds>>,
    permission_granted: AtomicBool,
    active: RwLock<Option<ActiveMockSession>>,
    frame_counter: AtomicU64,
    emit_initial_frame: AtomicBool,
    frame_format: RwLock<RawFrameFormat>,
}

impl MockCaptureBackend {
    /// Creates a Windows multi-monitor fixture:
    /// - Left 2K display at negative coordinates `x = -2560, y = 0` (`2560x1440`, 100%)
    /// - Primary 4K display at `x = 0, y = 0` (`3840x2160`, 150%)
    /// - One window source on the primary display
    pub fn new_windows_dual_monitor() -> Self {
        let sources = vec![
            CaptureSourceInfo {
                id: "display:win-primary".to_owned(),
                name: "显示器 1（主屏 4K）".to_owned(),
                kind: ShareSourceKind::Display,
                is_primary: true,
                bounds: DisplayBounds {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                    coord_space: DisplayCoordSpace::WinVirtualPx,
                },
                scale_factor_pct: 150,
                thumb_data_url: Some(Self::synthetic_thumb_svg("4K Primary")),
            },
            CaptureSourceInfo {
                id: "display:win-left-2k".to_owned(),
                name: "显示器 2（左侧 2K）".to_owned(),
                kind: ShareSourceKind::Display,
                is_primary: false,
                bounds: DisplayBounds {
                    x: -2560,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    coord_space: DisplayCoordSpace::WinVirtualPx,
                },
                scale_factor_pct: 100,
                thumb_data_url: Some(Self::synthetic_thumb_svg("Left 2K")),
            },
            CaptureSourceInfo {
                id: "window:game-1001".to_owned(),
                name: "Demo Game Window".to_owned(),
                kind: ShareSourceKind::Window,
                is_primary: false,
                bounds: DisplayBounds {
                    x: 320,
                    y: 180,
                    width: 1920,
                    height: 1080,
                    coord_space: DisplayCoordSpace::WinVirtualPx,
                },
                scale_factor_pct: 150,
                thumb_data_url: Some(Self::synthetic_thumb_svg("Game")),
            },
        ];

        Self::with_sources(sources)
    }

    /// Creates a macOS Retina dual-monitor fixture using `MacGlobalPt` logical points:
    /// - Primary built-in Retina display (`1512x982 pt`, `scale_factor_pct = 200`)
    /// - External 4K display to the left (`x = -1920, y = 0, 1920x1080 pt`, `scale_factor_pct = 200`)
    /// - One macOS application window
    pub fn new_macos_retina_dual_monitor() -> Self {
        let sources = vec![
            CaptureSourceInfo {
                id: "display:mac-1".to_owned(),
                name: "内建视网膜显示器".to_owned(),
                kind: ShareSourceKind::Display,
                is_primary: true,
                bounds: DisplayBounds {
                    x: 0,
                    y: 0,
                    width: 1512,
                    height: 982,
                    coord_space: DisplayCoordSpace::MacGlobalPt,
                },
                scale_factor_pct: 200,
                thumb_data_url: Some(Self::synthetic_thumb_svg("Mac Retina")),
            },
            CaptureSourceInfo {
                id: "display:mac-2".to_owned(),
                name: "外接显示器（左侧）".to_owned(),
                kind: ShareSourceKind::Display,
                is_primary: false,
                bounds: DisplayBounds {
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    coord_space: DisplayCoordSpace::MacGlobalPt,
                },
                scale_factor_pct: 200,
                thumb_data_url: Some(Self::synthetic_thumb_svg("Mac Left")),
            },
            CaptureSourceInfo {
                id: "window:mac-browser".to_owned(),
                name: "Safari — LightLive".to_owned(),
                kind: ShareSourceKind::Window,
                is_primary: false,
                bounds: DisplayBounds {
                    x: 100,
                    y: 80,
                    width: 1200,
                    height: 760,
                    coord_space: DisplayCoordSpace::MacGlobalPt,
                },
                scale_factor_pct: 200,
                thumb_data_url: Some(Self::synthetic_thumb_svg("Safari")),
            },
        ];

        Self::with_sources(sources)
    }

    /// Creates a mock backend with an arbitrary caller-supplied source list.
    pub fn with_sources(sources: Vec<CaptureSourceInfo>) -> Self {
        Self {
            sources: RwLock::new(sources),
            self_window_bounds: RwLock::new(None),
            permission_granted: AtomicBool::new(true),
            active: RwLock::new(None),
            frame_counter: AtomicU64::new(0),
            emit_initial_frame: AtomicBool::new(true),
            frame_format: RwLock::new(RawFrameFormat::Bgra),
        }
    }

    /// Configures whether screen capture permission is granted.
    pub fn set_permission_granted(&self, granted: bool) {
        self.permission_granted.store(granted, Ordering::SeqCst);
    }

    /// Configures the simulated OS bounds of LightLive's own window.
    pub fn set_self_window_bounds(&self, bounds: Option<DisplayBounds>) {
        if let Ok(mut guard) = self.self_window_bounds.write() {
            *guard = bounds;
        }
    }

    /// Replaces the enumerated sources (e.g., to simulate display hotplug or window close).
    pub fn set_sources(&self, sources: Vec<CaptureSourceInfo>) {
        if let Ok(mut guard) = self.sources.write() {
            *guard = sources;
        }
    }

    /// Controls whether `start_capture` immediately emits one deterministic synthetic frame.
    pub fn set_emit_initial_frame(&self, enabled: bool) {
        self.emit_initial_frame.store(enabled, Ordering::SeqCst);
    }

    /// Chooses the pixel format (`Bgra` or `I420`) of generated synthetic frames.
    pub fn set_frame_format(&self, format: RawFrameFormat) {
        if let Ok(mut guard) = self.frame_format.write() {
            *guard = format;
        }
    }

    /// Returns whether the mock currently has an active capture session.
    pub fn is_capturing(&self) -> bool {
        self.active.read().map(|g| g.is_some()).unwrap_or(false)
    }

    /// Returns the total count of synthetic frames emitted so far.
    pub fn emitted_frame_count(&self) -> u64 {
        self.frame_counter.load(Ordering::SeqCst)
    }

    /// Emits a single deterministic synthetic frame to the active capture callback.
    pub fn emit_synthetic_frame(&self) -> Option<CapturedRawFrame> {
        let (source, preset, cb) = {
            let guard = self.active.read().ok()?;
            let session = guard.as_ref()?;
            (
                session.source.clone(),
                session.preset,
                Arc::clone(&session.on_frame),
            )
        };

        let format = self
            .frame_format
            .read()
            .map(|f| *f)
            .unwrap_or(RawFrameFormat::Bgra);
        let frame = self.build_synthetic_frame(&source, preset, format);
        cb(frame.clone());
        Some(frame)
    }

    /// Simulates the OS closing or disconnecting a capture source.
    /// Removes the source from the list and emits [`CaptureEvent::SourceClosed`] if active.
    pub fn simulate_source_closed(&self, source_id: &str) {
        if let Ok(mut list) = self.sources.write() {
            list.retain(|s| s.id != source_id);
        }

        let callback = {
            let mut active_guard = match self.active.write() {
                Ok(g) => g,
                Err(_) => return,
            };
            let matches_active = active_guard
                .as_ref()
                .map(|s| s.source.id == source_id)
                .unwrap_or(false);
            if matches_active {
                active_guard.take().map(|s| s.on_event)
            } else {
                None
            }
        };

        if let Some(on_event) = callback {
            on_event(CaptureEvent::SourceClosed {
                source_id: source_id.to_owned(),
            });
        }
    }

    fn build_synthetic_frame(
        &self,
        source: &CaptureSourceInfo,
        preset: QualityPresetId,
        format: RawFrameFormat,
    ) -> CapturedRawFrame {
        let seq = self.frame_counter.fetch_add(1, Ordering::SeqCst);
        let src_w = u32::try_from(source.bounds.width.max(2)).unwrap_or(2);
        let src_h = u32::try_from(source.bounds.height.max(2)).unwrap_or(2);
        let (width, height) = fit_dimensions_to_preset(src_w, src_h, preset);
        let fps = u64::from(preset.spec().fps.max(1));
        let timestamp_us = seq.saturating_mul(1_000_000 / fps);

        let pattern = ((seq % 251) as u8).wrapping_add(16);
        let buf_len = match format {
            RawFrameFormat::Bgra => (width as usize) * (height as usize) * 4,
            RawFrameFormat::I420 => (width as usize) * (height as usize) * 3 / 2,
        };
        let i420_or_bgra = vec![pattern; buf_len];

        CapturedRawFrame {
            width,
            height,
            timestamp_us,
            format,
            i420_or_bgra,
        }
    }

    fn synthetic_thumb_svg(label: &str) -> String {
        format!(
            "data:image/svg+xml;utf8,<svg xmlns='http://www.w3.org/2000/svg' width='160' height='90'><rect width='160' height='90' fill='%231e293b'/><text x='80' y='50' fill='%23f8fafc' font-size='12' text-anchor='middle'>{label}</text></svg>"
        )
    }
}

impl Default for MockCaptureBackend {
    fn default() -> Self {
        Self::new_windows_dual_monitor()
    }
}

#[async_trait]
impl CaptureOsBackend for MockCaptureBackend {
    fn has_screen_capture_permission(&self) -> bool {
        self.permission_granted.load(Ordering::SeqCst)
    }

    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError> {
        let sources = self
            .sources
            .read()
            .map_err(|_| LlError::with_detail(ErrorCode::Internal, "mock sources lock poisoned"))?;
        Ok(sources.clone())
    }

    async fn start_capture(
        &self,
        source_kind: ShareSourceKind,
        source_id: &str,
        preset: QualityPresetId,
        on_frame: FrameCallback,
        on_event: CaptureEventCallback,
    ) -> Result<CaptureSourceInfo, LlError> {
        if !self.has_screen_capture_permission() {
            return Err(LlError::new(ErrorCode::ScreenPermDenied));
        }

        let found = {
            let sources = self
                .sources
                .read()
                .map_err(|_| LlError::with_detail(ErrorCode::Internal, "mock sources lock poisoned"))?;
            sources
                .iter()
                .find(|s| s.kind == source_kind && s.id == source_id)
                .cloned()
        };

        let Some(source) = found else {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("capture source not found: {source_kind:?}/{source_id}"),
            ));
        };

        {
            let mut active = self
                .active
                .write()
                .map_err(|_| LlError::with_detail(ErrorCode::Internal, "mock active lock poisoned"))?;
            *active = Some(ActiveMockSession {
                source: source.clone(),
                preset,
                on_frame,
                on_event,
            });
        }

        if self.emit_initial_frame.load(Ordering::SeqCst) {
            let _ = self.emit_synthetic_frame();
        }

        Ok(source)
    }

    async fn stop_capture(&self) -> Result<(), LlError> {
        let mut active = self
            .active
            .write()
            .map_err(|_| LlError::with_detail(ErrorCode::Internal, "mock active lock poisoned"))?;
        *active = None;
        Ok(())
    }

    fn find_display_bounds(&self, display_id: &str) -> Option<DisplayBounds> {
        let sources = self.sources.read().ok()?;
        sources
            .iter()
            .find(|s| s.kind == ShareSourceKind::Display && s.id == display_id)
            .map(|s| s.bounds)
    }

    fn query_self_window_bounds(&self) -> Option<DisplayBounds> {
        self.self_window_bounds.read().ok().and_then(|g| *g)
    }
}
