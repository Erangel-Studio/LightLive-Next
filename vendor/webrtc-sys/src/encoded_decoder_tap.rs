// LightLive-Next passthrough compressed video decoder tap (H.264 / HEVC Annex-B)

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    unsafe extern "C++" {
        include!("livekit/encoded_decoder_tap.h");

        /// Enable passthrough compressed-frame tap on VideoDecoderFactory.
        /// Callback args: (codec: 1=H264|2=HEVC, is_keyframe, width, height, timestamp_us, payload).
        fn set_encoded_video_tap(enabled: bool, cb: fn(u8, bool, u16, u16, u64, &[u8]));

        fn set_bound_encoded_video_tap(cb: fn(u64, u8, bool, u16, u16, u64, &[u8]));
        fn set_next_decoder_tap_source(source: u64);
        fn request_decoder_keyframe(source: u64);
        fn forget_decoder_source(source: u64);
        fn generate_tap_sender_keyframe(source: u64) -> bool;
        fn clear_encoded_video_tap();
        fn is_encoded_video_tap_enabled() -> bool;
        fn tap_decode_invocations() -> u64;
        fn tap_decode_keyframes() -> u64;
        fn tap_keyframe_requests() -> u64;
        fn tap_keyframe_request_successes() -> u64;
        fn tap_configured_decoders() -> u64;
    }
}
