//! Cross-platform OS capture backend abstraction and raw video frame types.

use std::sync::Arc;

use async_trait::async_trait;
use ll_proto::ports::CaptureSourceInfo;
use ll_proto::{DisplayBounds, LlError, QualityPresetId, ShareSourceKind};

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

/// Callback invoked when capture lifecycle events occur (such as source closure).
pub type CaptureEventCallback = Arc<dyn Fn(CaptureEvent) + Send + Sync>;

/// Computes output dimensions that fit within `(max_w, max_h)` while preserving
/// the source aspect ratio and rounding down to even dimensions (`>= 2`) for video encoders.
pub fn fit_dimensions_to_preset(src_w: u32, src_h: u32, preset: QualityPresetId) -> (u32, u32) {
    let spec = preset.spec();
    let sw = src_w.max(2);
    let sh = src_h.max(2);
    let mw = spec.width.max(2);
    let mh = spec.height.max(2);

    if sw <= mw && sh <= mh {
        return (even_floor(sw), even_floor(sh));
    }

    let scale_w = f64::from(mw) / f64::from(sw);
    let scale_h = f64::from(mh) / f64::from(sh);
    let scale = scale_w.min(scale_h);

    let out_w = ((f64::from(sw) * scale).floor() as u32).clamp(2, mw);
    let out_h = ((f64::from(sh) * scale).floor() as u32).clamp(2, mh);
    (even_floor(out_w), even_floor(out_h))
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
