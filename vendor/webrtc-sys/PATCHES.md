# LightLive-Next Local Patch over `webrtc-sys 0.4.2`

Upstream crate: `webrtc-sys = "0.4.2"` (`https://github.com/livekit/rust-sdks`, Apache-2.0).

## Minimal Patch Scope (~120 LOC)
- Added `include/livekit/encoded_decoder_tap.h`, `src/encoded_decoder_tap.rs`, `src/encoded_decoder_tap.cpp`.
- Wired `encoded_decoder_tap` into `build.rs`, `src/lib.rs`, and `src/video_decoder_factory.cpp`.

## Why
1. Stock `webrtc-sys 0.4.2` does not expose pre-decode compressed H.264/HEVC frames to Rust, and its Windows prebuilt `VideoDecoderFactory` lacks a non-NVIDIA H.264 decoder (FFmpeg H.264 disabled).
2. With `set_encoded_video_tap(true, cb)`, `VideoDecoderFactory` advertises H.264 (up to High L5.1 for 4K60) + HEVC on both Windows (NVIDIA/AMD/Intel) and macOS, forwards raw compressed Annex-B frames zero-copy to Rust for WebView `WebCodecs VideoDecoder -> <canvas>`, and keeps 100% of Google `libwebrtc`'s Jitter Buffer, NACK, FEC, PLI/FIR, and GCC congestion control.
3. Still downloads official prebuilt Google `libwebrtc` static libraries via `webrtc-sys-build` (zero Google WebRTC C++ rebuild).
