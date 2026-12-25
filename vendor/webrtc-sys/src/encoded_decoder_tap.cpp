/*
 * LightLive-Next minimal passthrough VideoDecoder tap for webrtc-sys 0.4.2.
 */

#include "livekit/encoded_decoder_tap.h"

#include <atomic>
#include <chrono>
#include <mutex>
#include <optional>

#include "absl/strings/match.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "media/base/media_constants.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/include/video_error_codes.h"

namespace livekit_ffi {

namespace {

using EncodedTapCallback = rust::Fn<void(uint8_t,
                                         bool,
                                         uint16_t,
                                         uint16_t,
                                         uint64_t,
                                         rust::Slice<const uint8_t>)>;

std::mutex g_tap_mutex;
std::atomic<bool> g_tap_enabled{false};
std::optional<EncodedTapCallback> g_tap_cb;

uint8_t CodecByteFromName(const std::string& name) {
  if (absl::EqualsIgnoreCase(name, webrtc::kH264CodecName)) {
    return 1;
  }
  if (absl::EqualsIgnoreCase(name, "H265") ||
      absl::EqualsIgnoreCase(name, "HEVC")) {
    return 2;
  }
  return 0;
}

class PassthroughTapVideoDecoder : public webrtc::VideoDecoder {
 public:
  explicit PassthroughTapVideoDecoder(uint8_t codec_byte)
      : codec_byte_(codec_byte) {}

  bool Configure(const Settings& settings) override {
    settings_ = settings;
    auto buf = webrtc::I420Buffer::Create(2, 2);
    webrtc::I420Buffer::SetBlack(buf.get());
    dummy_buffer_ = buf;
    return true;
  }

  int32_t Decode(const webrtc::EncodedImage& input_image,
                 bool /*missing_frames*/,
                 int64_t render_time_ms) override {
    const uint8_t* data = input_image.data();
    const size_t size = input_image.size();
    if (!data || size == 0) {
      return WEBRTC_VIDEO_CODEC_OK;
    }

    const bool is_keyframe =
        input_image._frameType == webrtc::VideoFrameType::kVideoFrameKey;
    const uint16_t width =
        static_cast<uint16_t>(input_image._encodedWidth > 0
                                  ? input_image._encodedWidth
                                  : settings_.max_render_resolution().Width());
    const uint16_t height =
        static_cast<uint16_t>(input_image._encodedHeight > 0
                                  ? input_image._encodedHeight
                                  : settings_.max_render_resolution().Height());

    uint64_t ts_us = 0;
    if (render_time_ms > 0) {
      ts_us = static_cast<uint64_t>(render_time_ms) * 1000ULL;
    } else {
      auto now = std::chrono::steady_clock::now().time_since_epoch();
      ts_us = static_cast<uint64_t>(
          std::chrono::duration_cast<std::chrono::microseconds>(now).count());
    }

    {
      std::lock_guard<std::mutex> lock(g_tap_mutex);
      if (g_tap_enabled.load(std::memory_order_acquire) && g_tap_cb.has_value()) {
        (*g_tap_cb)(codec_byte_, is_keyframe, width, height, ts_us,
                    rust::Slice<const uint8_t>(data, size));
      }
    }

    // Feed a cached 2x2 dummy frame so WebRTC internal stats (framesDecoded /
    // jitterBufferDelay) continue advancing at ~0 CPU cost.
    if (callback_ && dummy_buffer_) {
      auto frame = webrtc::VideoFrame::Builder()
                       .set_video_frame_buffer(dummy_buffer_)
                       .set_timestamp_rtp(input_image.RtpTimestamp())
                       .build();
      callback_->Decoded(frame);
    }

    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    callback_ = nullptr;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "LightLivePassthroughDecoder";
    info.is_hardware_accelerated = true;
    return info;
  }

 private:
  uint8_t codec_byte_;
  Settings settings_;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  webrtc::scoped_refptr<webrtc::I420Buffer> dummy_buffer_;
};

}  // namespace

void set_encoded_video_tap(bool enabled, EncodedTapCallback cb) {
  std::lock_guard<std::mutex> lock(g_tap_mutex);
  g_tap_cb = cb;
  g_tap_enabled.store(enabled, std::memory_order_release);
}

void clear_encoded_video_tap() {
  std::lock_guard<std::mutex> lock(g_tap_mutex);
  g_tap_enabled.store(false, std::memory_order_release);
  g_tap_cb.reset();
}

bool is_encoded_video_tap_enabled() {
  return g_tap_enabled.load(std::memory_order_acquire);
}

std::vector<webrtc::SdpVideoFormat> get_encoded_tap_supported_formats() {
  return {
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileConstrainedBaseline,
                               webrtc::H264Level::kLevel5_1, "1"),
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileBaseline,
                               webrtc::H264Level::kLevel5_1, "1"),
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileMain,
                               webrtc::H264Level::kLevel5_1, "1"),
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileHigh,
                               webrtc::H264Level::kLevel5_1, "1"),
      webrtc::SdpVideoFormat("H265"),
      webrtc::SdpVideoFormat("HEVC"),
  };
}

std::unique_ptr<webrtc::VideoDecoder> create_encoded_tap_video_decoder(
    const webrtc::SdpVideoFormat& format) {
  const uint8_t codec = CodecByteFromName(format.name);
  if (codec == 0) {
    return nullptr;
  }
  return std::make_unique<PassthroughTapVideoDecoder>(codec);
}

}  // namespace livekit_ffi
