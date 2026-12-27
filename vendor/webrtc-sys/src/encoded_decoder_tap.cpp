/*
 * LightLive-Next minimal passthrough VideoDecoder tap for webrtc-sys 0.4.2.
 */

#include "livekit/encoded_decoder_tap.h"

#include <atomic>
#include <chrono>
#include <deque>
#include <mutex>
#include <optional>
#include <set>
#include <map>
#include <vector>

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
using BoundTapCallback = rust::Fn<void(uint64_t, uint8_t, bool, uint16_t, uint16_t, uint64_t, rust::Slice<const uint8_t>)>;
std::optional<BoundTapCallback> g_bound_cb;
std::set<uint64_t> g_pending_keyframes;
std::map<uint64_t, webrtc::scoped_refptr<webrtc::RtpSenderInterface>> g_video_senders;
// Decoder factories run on WebRTC worker threads, while peer setup calls
// set_next_decoder_tap_source on the signaling thread. A thread-local handoff
// loses the source tag and routes frames through the legacy callback (which is
// unset in production), producing decoded-but-never-dispatched video.
std::deque<uint64_t> g_next_sources;
std::atomic<uint64_t> g_decode_invocations{0};
std::atomic<uint64_t> g_decode_keyframes{0};
std::atomic<uint64_t> g_keyframe_requests{0};
std::atomic<uint64_t> g_keyframe_request_successes{0};
std::atomic<uint64_t> g_configured_decoders{0};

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
  explicit PassthroughTapVideoDecoder(uint8_t codec_byte, uint64_t source)
      : codec_byte_(codec_byte), source_(source) {}

  bool Configure(const Settings& settings) override {
    g_configured_decoders.fetch_add(1, std::memory_order_relaxed);
    settings_ = settings;
    last_width_ = 0;
    last_height_ = 0;
    // A decoder instance can be reconfigured for a new room epoch, source,
    // or resolution. Never carry SPS/PPS from the previous stream into a new
    // keyframe, otherwise a missing-parameter-set recovery path can prepend
    // stale dimensions/profile data and leave the receiver black.
    sps_.clear();
    pps_.clear();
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
    g_decode_invocations.fetch_add(1, std::memory_order_relaxed);
    if (is_keyframe) g_decode_keyframes.fetch_add(1, std::memory_order_relaxed);
    // WebRTC H.264 depacketizer typically sets _encodedWidth/_encodedHeight only on
    // keyframes (from SPS) and leaves them 0 on delta frames. Cache the last known
    // coded dimensions so delta frames do not flip back to stale max_render_resolution().
    if (input_image._encodedWidth > 0 && input_image._encodedHeight > 0 &&
        input_image._encodedWidth <= 65535 &&
        input_image._encodedHeight <= 65535) {
      last_width_ = static_cast<uint16_t>(input_image._encodedWidth);
      last_height_ = static_cast<uint16_t>(input_image._encodedHeight);
    }
    const uint16_t width =
        last_width_ > 0
            ? last_width_
            : static_cast<uint16_t>(settings_.max_render_resolution().Width());
    const uint16_t height =
        last_height_ > 0
            ? last_height_
            : static_cast<uint16_t>(settings_.max_render_resolution().Height());

    uint64_t ts_us = 0;
    if (render_time_ms > 0) {
      ts_us = static_cast<uint64_t>(render_time_ms) * 1000ULL;
    } else {
      auto now = std::chrono::steady_clock::now().time_since_epoch();
      ts_us = static_cast<uint64_t>(
          std::chrono::duration_cast<std::chrono::microseconds>(now).count());
    }

    // A decoder belongs to exactly one peer factory. Snapshot callback state under
    // the native mutex and release it before crossing into Rust (AB-BA prevention).
    std::optional<EncodedTapCallback> legacy;
    std::optional<BoundTapCallback> bound;
    bool request = false;
    {
      std::lock_guard<std::mutex> lock(g_tap_mutex);
      if (g_tap_enabled.load(std::memory_order_acquire)) {
        if (source_ == 0) legacy = g_tap_cb;
        else bound = g_bound_cb;
        request = g_pending_keyframes.erase(source_) != 0;
      }
    }
    // Cache H.264 parameter sets per decoder/stream, never across peer factories.
    // Annex-B NALs may use 3- or 4-byte start codes.
    std::vector<uint8_t> rebuilt;
    if (codec_byte_ == 1) {
      auto prefix = [&](size_t i) -> size_t {
        if (i + 3 <= size && data[i] == 0 && data[i+1] == 0 && data[i+2] == 1) return 3;
        if (i + 4 <= size && data[i] == 0 && data[i+1] == 0 && data[i+2] == 0 && data[i+3] == 1) return 4;
        return 0;
      };
      bool sps = false, pps = false;
      for (size_t i = 0; i + 3 < size;) {
        const auto start = prefix(i);
        if (!start) { ++i; continue; }
        size_t end = i + start + 1;
        while (end < size && !prefix(end)) ++end;
        const auto nal = data[i + start] & 31;
        // Bound parameter set allocation against malformed frames.
        if (end - i <= 65536 && nal == 7) { sps_ = std::vector<uint8_t>(data + i, data + end); sps = true; }
        if (end - i <= 65536 && nal == 8) { pps_ = std::vector<uint8_t>(data + i, data + end); pps = true; }
        i = end;
      }
      if (is_keyframe && (!sps || !pps)) {
        if (!sps_.empty() && !pps_.empty()) {
          // Prefix both sets in SPS/PPS order, including if just one was missing.
          rebuilt.insert(rebuilt.end(), sps_.begin(), sps_.end());
          rebuilt.insert(rebuilt.end(), pps_.begin(), pps_.end());
          rebuilt.insert(rebuilt.end(), data, data + size);
        } else {
          // An undecodable IDR is not a successful frame. Request a new one.
          return WEBRTC_VIDEO_CODEC_OK_REQUEST_KEYFRAME;
        }
      }
    }
    const auto* payload = rebuilt.empty() ? data : rebuilt.data();
    const auto bytes = rebuilt.empty() ? size : rebuilt.size();
    if (bound) (*bound)(source_, codec_byte_, is_keyframe, width, height, ts_us,
                        rust::Slice<const uint8_t>(payload, bytes));
    if (legacy) (*legacy)(codec_byte_, is_keyframe, width, height, ts_us,
                          rust::Slice<const uint8_t>(payload, bytes));

    // Feed a cached 2x2 dummy frame so WebRTC internal stats (framesDecoded /
    // jitterBufferDelay) continue advancing at ~0 CPU cost.
    if (callback_ && dummy_buffer_) {
      auto frame = webrtc::VideoFrame::Builder()
                       .set_video_frame_buffer(dummy_buffer_)
                       .set_timestamp_rtp(input_image.RtpTimestamp())
                       .build();
      callback_->Decoded(frame);
    }

    return request && !is_keyframe ? WEBRTC_VIDEO_CODEC_OK_REQUEST_KEYFRAME : WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    callback_ = nullptr;
    last_width_ = 0;
    last_height_ = 0;
    sps_.clear();
    pps_.clear();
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
  const uint64_t source_;
  uint16_t last_width_ = 0;
  uint16_t last_height_ = 0;
  std::vector<uint8_t> sps_, pps_;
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

void set_bound_encoded_video_tap(BoundTapCallback cb) {
  std::lock_guard<std::mutex> lock(g_tap_mutex);
  g_bound_cb = cb;
  g_tap_enabled.store(true, std::memory_order_release);
}
void set_next_decoder_tap_source(uint64_t source) {
  std::lock_guard<std::mutex> lock(g_tap_mutex);
  g_next_sources.push_back(source);
}
uint64_t take_next_decoder_tap_source() {
  std::lock_guard<std::mutex> lock(g_tap_mutex);
  if (g_next_sources.empty()) return 0;
  const auto source = g_next_sources.front();
  g_next_sources.pop_front();
  return source;
}
void request_decoder_keyframe(uint64_t source) {
  if (source == 0) return;
  std::lock_guard<std::mutex> lock(g_tap_mutex);
  g_pending_keyframes.insert(source);
}
void register_tap_video_sender(uint64_t source, webrtc::scoped_refptr<webrtc::RtpSenderInterface> sender) {
  if (source == 0) return;
  webrtc::scoped_refptr<webrtc::RtpSenderInterface> previous;
  webrtc::scoped_refptr<webrtc::RtpSenderInterface> pending_sender;
  {
    std::lock_guard<std::mutex> lock(g_tap_mutex);
    auto it = g_video_senders.find(source);
    if (it != g_video_senders.end()) { previous = std::move(it->second); g_video_senders.erase(it); }
    if (sender) {
      const bool had_pending_request = g_pending_keyframes.erase(source) != 0;
      g_video_senders.emplace(source, sender);
      if (had_pending_request) pending_sender = sender;
    }
  }
  // Generate outside the mutex. A route/decoder can request an IDR before
  // the RtpSender is registered; replay that request as soon as registration
  // completes instead of dropping it during peer setup.
  if (pending_sender && pending_sender->GenerateKeyFrame({}).ok()) {
    g_keyframe_request_successes.fetch_add(1, std::memory_order_relaxed);
  }
}
bool generate_tap_sender_keyframe(uint64_t source) {
  g_keyframe_requests.fetch_add(1, std::memory_order_relaxed);
  webrtc::scoped_refptr<webrtc::RtpSenderInterface> sender;
  {
    std::lock_guard<std::mutex> lock(g_tap_mutex);
    auto it = g_video_senders.find(source);
    if (it != g_video_senders.end()) sender = it->second;
    else if (source != 0) g_pending_keyframes.insert(source);
  }
  const bool ok = sender && sender->GenerateKeyFrame({}).ok();
  if (ok) g_keyframe_request_successes.fetch_add(1, std::memory_order_relaxed);
  return ok;
}
void forget_decoder_source(uint64_t source) {
  {
    std::lock_guard<std::mutex> lock(g_tap_mutex);
    g_pending_keyframes.erase(source);
    // A peer can leave between source registration and factory construction.
    // Remove any not-yet-consumed handoff so a later peer cannot inherit the
    // departed peer's decoder source tag.
    for (auto it = g_next_sources.begin(); it != g_next_sources.end();) {
      if (*it == source) {
        it = g_next_sources.erase(it);
      } else {
        ++it;
      }
    }
  }
  register_tap_video_sender(source, nullptr);
}

void clear_encoded_video_tap() {
  decltype(g_video_senders) senders;
  {
    std::lock_guard<std::mutex> lock(g_tap_mutex);
    g_tap_enabled.store(false, std::memory_order_release);
    g_tap_cb.reset();
    g_bound_cb.reset();
    g_pending_keyframes.clear();
    g_next_sources.clear();
    senders.swap(g_video_senders);
  }
}

bool is_encoded_video_tap_enabled() {
  return g_tap_enabled.load(std::memory_order_acquire);
}

uint64_t tap_decode_invocations() { return g_decode_invocations.load(std::memory_order_relaxed); }
uint64_t tap_decode_keyframes() { return g_decode_keyframes.load(std::memory_order_relaxed); }
uint64_t tap_keyframe_requests() { return g_keyframe_requests.load(std::memory_order_relaxed); }
uint64_t tap_keyframe_request_successes() { return g_keyframe_request_successes.load(std::memory_order_relaxed); }
uint64_t tap_configured_decoders() { return g_configured_decoders.load(std::memory_order_relaxed); }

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
      // 3840x2160 at 60 fps commonly negotiates H.264 level 5.2
      // (profile-level-id ...34). Keep the tap decoder in the codec
      // intersection instead of silently rejecting the video m-line before
      // PassthroughTapVideoDecoder::Configure is ever called.
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileConstrainedBaseline,
                               webrtc::H264Level::kLevel5_2, "1"),
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileBaseline,
                               webrtc::H264Level::kLevel5_2, "1"),
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileMain,
                               webrtc::H264Level::kLevel5_2, "1"),
      webrtc::CreateH264Format(webrtc::H264Profile::kProfileHigh,
                               webrtc::H264Level::kLevel5_2, "1"),
      webrtc::SdpVideoFormat("H265"),
      webrtc::SdpVideoFormat("HEVC"),
  };
}

std::unique_ptr<webrtc::VideoDecoder> create_encoded_tap_video_decoder(
    const webrtc::SdpVideoFormat& format, uint64_t source) {
  const uint8_t codec = CodecByteFromName(format.name);
  if (codec == 0) {
    return nullptr;
  }
  return std::make_unique<PassthroughTapVideoDecoder>(codec, source);
}

}  // namespace livekit_ffi
