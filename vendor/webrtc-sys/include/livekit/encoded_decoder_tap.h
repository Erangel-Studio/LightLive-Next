/*
 * LightLive-Next minimal passthrough VideoDecoder tap for webrtc-sys 0.4.2.
 * Emits compressed H.264 / HEVC Annex-B frames before CPU/GPU decode so
 * WebView WebCodecs VideoDecoder can hardware-decode directly to <canvas>.
 */

#pragma once

#include <cstdint>
#include <memory>
#include <vector>

#include "api/video_codecs/sdp_video_format.h"
#include "api/rtp_sender_interface.h"
#include "api/video_codecs/video_decoder.h"
#include "rust/cxx.h"

namespace livekit_ffi {

void set_encoded_video_tap(
    bool enabled,
    rust::Fn<void(uint8_t,
                  bool,
                  uint16_t,
                  uint16_t,
                  uint64_t,
                  rust::Slice<const uint8_t>)> cb);

void set_bound_encoded_video_tap(rust::Fn<void(uint64_t, uint8_t, bool, uint16_t, uint16_t, uint64_t, rust::Slice<const uint8_t>)> cb);
void set_next_decoder_tap_source(uint64_t source);
uint64_t take_next_decoder_tap_source();
void request_decoder_keyframe(uint64_t source);
void forget_decoder_source(uint64_t source);
void register_tap_video_sender(uint64_t source, webrtc::scoped_refptr<webrtc::RtpSenderInterface> sender);
bool generate_tap_sender_keyframe(uint64_t source);
void clear_encoded_video_tap();

bool is_encoded_video_tap_enabled();
uint64_t tap_decode_invocations();
uint64_t tap_decode_keyframes();
uint64_t tap_keyframe_requests();
uint64_t tap_keyframe_request_successes();
uint64_t tap_configured_decoders();

std::vector<webrtc::SdpVideoFormat> get_encoded_tap_supported_formats();

std::unique_ptr<webrtc::VideoDecoder> create_encoded_tap_video_decoder(
    const webrtc::SdpVideoFormat& format, uint64_t source);

}  // namespace livekit_ffi
