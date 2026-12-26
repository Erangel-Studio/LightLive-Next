//! A bounded local-only frame slot. Never forwards frames via the network.
use std::time::{Duration, Instant};

use crate::{CapturedRawFrame, RawFrameFormat};

const MAX_WIDTH: u32 = 640;
const MAX_HEIGHT: u32 = 360;
const UPDATE_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(crate) struct LocalPreview {
    epoch: Option<u32>,
    collecting: bool,
    last_frame: Option<(Instant, Vec<u8>)>,
}

impl LocalPreview {
    /// Capture startup may produce just one complete frame for a static source.
    /// Keep a bounded candidate, but it cannot be read before share authorization.
    pub fn prepare(&mut self) {
        self.clear();
        self.collecting = true;
    }

    pub fn enable(&mut self, epoch: u32) {
        if self.epoch != Some(epoch) && self.epoch.is_some() {
            self.last_frame = None;
        }
        self.collecting = true;
        self.epoch = Some(epoch);
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn accept(&mut self, frame: &CapturedRawFrame) {
        if !self.collecting {
            return;
        }
        let now = Instant::now();
        if self
            .last_frame
            .as_ref()
            .is_some_and(|(at, _)| now.duration_since(*at) < UPDATE_INTERVAL)
        {
            return;
        }
        if let Some(packet) = encode_preview(frame) {
            self.last_frame = Some((now, packet));
        }
    }

    pub fn packet(&self, epoch: u32) -> Option<Vec<u8>> {
        if self.epoch != Some(epoch) {
            return None;
        }
        // ScreenCaptureKit and WGC can emit no additional complete frame for an
        // unchanged screen. Keep the last complete frame while the authorized
        // capture is active; lifecycle cutoffs clear it synchronously.
        let mut packet = self.last_frame.as_ref()?.1.clone();
        packet[..4].copy_from_slice(&epoch.to_le_bytes());
        Some(packet)
    }
}

// 12-byte little-endian header (epoch, width, height), followed by tight RGBA8.
fn encode_preview(frame: &CapturedRawFrame) -> Option<Vec<u8>> {
    let (w, h) = (frame.width, frame.height);
    if frame.format != RawFrameFormat::Bgra
        || !(1..=8192).contains(&w)
        || !(1..=8192).contains(&h)
        || frame.i420_or_bgra.len() != w as usize * h as usize * 4
    {
        return None;
    }
    let factor = (MAX_WIDTH as f64 / w as f64)
        .min(MAX_HEIGHT as f64 / h as f64)
        .min(1.0);
    let pw = ((w as f64 * factor) as u32).max(1);
    let ph = ((h as f64 * factor) as u32).max(1);
    let mut packet = Vec::with_capacity(12 + pw as usize * ph as usize * 4);
    packet.extend_from_slice(&0u32.to_le_bytes());
    packet.extend_from_slice(&pw.to_le_bytes());
    packet.extend_from_slice(&ph.to_le_bytes());
    for y in 0..ph {
        let sy = y as usize * h as usize / ph as usize;
        for x in 0..pw {
            let sx = x as usize * w as usize / pw as usize;
            let at = (sy * w as usize + sx) * 4;
            let pixel = &frame.i420_or_bgra[at..at + 4];
            packet.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
    }
    Some(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_rgba_preview_is_epoch_scoped_and_keeps_static_candidate() {
        let mut slot = LocalPreview::default();
        let mut f = CapturedRawFrame {
            width: 1280,
            height: 720,
            timestamp_us: 0,
            format: RawFrameFormat::Bgra,
            i420_or_bgra: [1, 2, 3, 0].repeat(1280 * 720),
        };
        slot.accept(&f);
        assert!(slot.packet(5).is_none());
        slot.prepare();
        slot.accept(&f);
        assert!(slot.packet(5).is_none());
        slot.enable(5);
        let pkt = slot.packet(5).unwrap();
        assert_eq!(&pkt[..12], &[5, 0, 0, 0, 128, 2, 0, 0, 104, 1, 0, 0]);
        assert_eq!(pkt.len(), 12 + 640 * 360 * 4);
        assert_eq!(&pkt[12..16], &[3, 2, 1, 255]);
        assert!(slot.packet(6).is_none());
        f.i420_or_bgra.fill(4);
        slot.accept(&f);
        assert_eq!(slot.packet(5).unwrap(), pkt); // bounded update rate.
        slot.last_frame.as_mut().unwrap().0 -= Duration::from_secs(30);
        assert_eq!(slot.packet(5).unwrap(), pkt); // static source may remain unchanged.
        slot.clear();
        slot.accept(&f);
        assert!(slot.packet(5).is_none());
    }
}
