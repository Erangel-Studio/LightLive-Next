//! Cross-platform OS capture backend abstraction and raw video frame types.

use std::sync::Arc;

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{DisplayBounds, DisplayCoordSpace, LlError, QualityPresetId, ShareSourceKind};

/// Pixel layout of [`CapturedRawFrame::i420_or_bgra`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawFrameFormat {
    /// 32-bit BGRA packed buffer (`width * height * 4` bytes).
    Bgra,
    /// Planar 4:2:0 YUV buffer (`width * height * 3 / 2` bytes).
    I420,
}

/// Raw uncompressed video frame emitted by a capture backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedRawFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub format: RawFrameFormat,
    pub i420_or_bgra: Vec<u8>,
}

/// An encoded H.264 access unit from a native GPU capture/encoder path.
/// This bypasses the CPU I420 bridge while preserving raw-frame fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedEncodedFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u64,
    pub keyframe: bool,
    pub annex_b: Vec<u8>,
}

impl CapturedRawFrame {
    /// Expected tight buffer size in bytes for the frame dimensions and format.
    pub fn expected_byte_len(&self) -> usize {
        let pixels = (self.width as usize).saturating_mul(self.height as usize);
        match self.format {
            RawFrameFormat::Bgra => pixels.saturating_mul(4),
            RawFrameFormat::I420 => pixels.saturating_mul(3) / 2,
        }
    }
}

/// Asynchronous lifecycle events emitted by an active capture session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    /// The captured display was disconnected or the captured window was closed.
    SourceClosed { source_id: String },
}

/// Callback invoked for each captured raw video frame.
pub type FrameCallback = Arc<dyn Fn(CapturedRawFrame) + Send + Sync>;

/// Callback invoked for an H.264 access unit produced directly from a native capture texture.
pub type EncodedFrameCallback = Arc<dyn Fn(CapturedEncodedFrame) + Send + Sync>;
pub type EncodeFeedbackCallback = Arc<dyn Fn() -> (bool, Option<(u32, u32)>) + Send + Sync>;

/// Callback invoked when capture lifecycle events occur (such as source closure).
pub type CaptureEventCallback = Arc<dyn Fn(CaptureEvent) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct NativeCaptureDiagnostics {
    pub active: bool,
    pub input_path: Option<String>,
    pub encoder_backend: Option<String>,
    pub source_width: Option<u32>,
    pub source_height: Option<u32>,
    pub source_format: Option<u32>,
    pub target_width: Option<u32>,
    pub target_height: Option<u32>,
    pub pending_frames: u32,
    pub submit_last_ms: Option<f64>,
    pub poll_last_ms: Option<f64>,
    pub submit_count: u64,
    pub poll_count: u64,
    pub output_count: u64,
    pub submit_failures: u64,
    pub last_hresult: Option<i32>,
    pub nvenc_stage: Option<i32>,
    pub cpu_fallback_active: bool,
}

/// Computes physical output dimensions within the preset while preserving
/// aspect ratio and even alignment. Ultra retains native non-16:9 sizes inside
/// its 4K pixel budget and encoder axis limit; other presets use their width/height box.
pub fn fit_dimensions_to_preset(src_w: u32, src_h: u32, preset: QualityPresetId) -> (u32, u32) {
    let spec = preset.spec();
    let sw = src_w.max(2);
    let sh = src_h.max(2);
    let mw = spec.width.max(2);
    let mh = spec.height.max(2);

    if preset.allows_native_ultra_dimensions(sw, sh) || (sw <= mw && sh <= mh) {
        return (even_floor(sw), even_floor(sh));
    }

    let scale_w = f64::from(mw) / f64::from(sw);
    let scale_h = f64::from(mh) / f64::from(sh);
    let scale = scale_w.min(scale_h);

    let out_w = ((f64::from(sw) * scale).floor() as u32).clamp(2, mw);
    let out_h = ((f64::from(sh) * scale).floor() as u32).clamp(2, mh);
    (even_floor(out_w), even_floor(out_h))
}

/// Fits a capture source's backing pixels to the encoder preset. macOS bounds
/// are logical points; Windows bounds already represent physical pixels even
/// when its UI DPI scale is greater than 100%. Never mutate input geometry.
pub fn fit_source_dimensions_to_preset(
    source: &CaptureSourceInfo,
    preset: QualityPresetId,
) -> (u32, u32) {
    let scale = match source.bounds.coord_space {
        DisplayCoordSpace::MacGlobalPt if (50..=400).contains(&source.scale_factor_pct) => {
            source.scale_factor_pct
        }
        _ => 100,
    };
    let to_pixels = |dimension: i32| {
        let pixels = (dimension.max(2) as u64) * u64::from(scale) / 100;
        pixels.min(u64::from(u32::MAX)) as u32
    };
    let width = to_pixels(source.bounds.width);
    let height = to_pixels(source.bounds.height);
    // Both OSes use the same physical-frame budget, including WGC's actual
    // frame dimensions. DPI scale is applied only to macOS logical bounds.
    fit_dimensions_to_preset(width, height, preset)
}

fn even_floor(v: u32) -> u32 {
    if v <= 2 {
        2
    } else {
        v & !1
    }
}

/// Platform-specific capture backend trait implemented by macOS SCK/CG, Windows WGC, and Mock.
#[async_trait]
pub trait CaptureOsBackend: Send + Sync {
    /// Returns whether OS screen capture permission is currently granted.
    fn has_screen_capture_permission(&self) -> bool;

    /// Enumerates all currently available display and window sources.
    async fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, LlError>;

    /// Starts capturing the specified source at the given quality preset.
    async fn start_capture(
        &self,
        source_kind: ShareSourceKind,
        source_id: &str,
        preset: QualityPresetId,
        on_frame: FrameCallback,
        on_event: CaptureEventCallback,
    ) -> Result<CaptureSourceInfo, LlError>;

    /// Stops any active capture session. Must be idempotent.
    async fn stop_capture(&self) -> Result<(), LlError>;

    /// Synchronous display bounds lookup fallback used by anti-mirror checks
    /// when a caller queries a display ID prior to calling `list_sources()`.
    fn find_display_bounds(&self, _display_id: &str) -> Option<DisplayBounds> {
        None
    }

    /// Optional OS-reported bounds of LightLive's own window.
    fn query_self_window_bounds(&self) -> Option<DisplayBounds> {
        None
    }

    /// Installs the optional native encoded-frame sink. Backends without a native encoder
    /// ignore it and continue to emit raw frames through `FrameCallback`.
    fn set_encoded_frame_callback(&self, _callback: Option<EncodedFrameCallback>) {}
    fn set_encode_feedback_callback(&self, _callback: Option<EncodeFeedbackCallback>) {}
    fn native_capture_diagnostics(&self) -> Option<NativeCaptureDiagnostics> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_dimensions_use_macos_backing_pixels_but_not_windows_dpi() {
        let mut source = CaptureSourceInfo {
            id: "display:test".into(),
            name: "Test display".into(),
            kind: ShareSourceKind::Display,
            is_primary: true,
            bounds: DisplayBounds {
                x: -1728,
                y: 0,
                width: 1728,
                height: 1117,
                coord_space: DisplayCoordSpace::MacGlobalPt,
            },
            scale_factor_pct: 200,
            thumb_data_url: None,
        };
        // Native 3456×2234 Retina panel fits within the 4K pixel budget.
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (3456, 2234)
        );
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Office1080p30),
            (1670, 1080)
        );
        assert_eq!(source.bounds.width, 1728);
        assert_eq!(source.bounds.x, -1728);
        // A 5K Mac display exceeds both the pixel budget and safe axis cap.
        source.bounds.width = 2560;
        source.bounds.height = 1440;
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (3840, 2160)
        );
        // A 4:3 Mac display can exceed the pixel budget within the axis cap.
        source.bounds.width = 1800;
        source.bounds.height = 1350;
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (2880, 2160)
        );
        // Axis limit also applies to an extreme aspect ratio below the pixel budget.
        source.bounds.width = 2000;
        source.bounds.height = 400;
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (3840, 768)
        );
        source.bounds.width = 1728;
        source.bounds.height = 1117;
        // Same bounds in the WinVirtualPx space are already pixels.
        source.bounds.coord_space = DisplayCoordSpace::WinVirtualPx;
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (1728, 1116)
        );
        // Windows preserves the same physical size within the Ultra budget;
        // the DPI metadata must neither multiply capture dimensions nor move the source.
        source.bounds.width = 3456;
        source.bounds.height = 2234;
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (3456, 2234)
        );
        assert_eq!(source.bounds.x, -1728);
        assert_eq!(source.scale_factor_pct, 200);
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Office1080p30),
            (1670, 1080)
        );
        source.bounds.width = 1728;
        source.bounds.height = 1117;
        // Missing/invalid scale gracefully uses a 1x source, not a 0px capture.
        source.bounds.coord_space = DisplayCoordSpace::MacGlobalPt;
        source.scale_factor_pct = 0;
        assert_eq!(
            fit_source_dimensions_to_preset(&source, QualityPresetId::Ultra4k60),
            (1728, 1116)
        );
    }

    #[test]
    fn native_ultra_budget_applies_to_actual_win_wgc_physical_frames() {
        let ultra = QualityPresetId::Ultra4k60;
        // WGC supplies physical ContentSize independently of DPI metadata.
        assert_eq!(fit_dimensions_to_preset(3456, 2234, ultra), (3456, 2234));
        assert_eq!(fit_dimensions_to_preset(2160, 3840, ultra), (2160, 3840));
        assert_eq!(fit_dimensions_to_preset(3457, 2235, ultra), (3456, 2234));
        // Exceeding pixel or axis caps falls back to the existing preset box.
        assert_eq!(fit_dimensions_to_preset(3840, 2400, ultra), (3456, 2160));
        assert_eq!(fit_dimensions_to_preset(4000, 800, ultra), (3840, 768));
    }

    #[test]
    fn preset_dimension_scaling_preserves_aspect_and_even_alignment() {
        // 4K -> 1080p preset
        assert_eq!(
            fit_dimensions_to_preset(3840, 2160, QualityPresetId::Office1080p30),
            (1920, 1080)
        );
        // Ultrawide 3440x1440 -> 1080p preset fits width 1920 and even height
        let (w, h) = fit_dimensions_to_preset(3440, 1440, QualityPresetId::Office1080p30);
        assert_eq!(w, 1920);
        assert_eq!(h % 2, 0);
        assert!((800..=1080).contains(&h));
        // Smaller than preset -> keeps original even dimensions without upscaling
        assert_eq!(
            fit_dimensions_to_preset(1281, 721, QualityPresetId::Ultra4k60),
            (1280, 720)
        );
    }
}
