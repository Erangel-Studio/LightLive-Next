#include "livekit/nvenc_d3d11_encoder.h"

#include <d3d11.h>
#include <algorithm>
#include <memory>
#include <deque>
#include <vector>

#include "NvEncoder.h"

bool ContainsIdr(const std::vector<uint8_t>& bytes) {
  for (size_t i = 0; i + 4 < bytes.size(); ++i) {
    if (bytes[i] == 0 && bytes[i + 1] == 0 &&
        ((bytes[i + 2] == 1) ||
         (bytes[i + 2] == 0 && bytes[i + 3] == 1))) {
      const size_t offset = bytes[i + 2] == 1 ? i + 3 : i + 4;
      if (offset < bytes.size() && (bytes[offset] & 0x1f) == 5) return true;
    }
  }
  return false;
}
struct NvencD3D11Encoder {
  ID3D11Device* device = nullptr;
  std::unique_ptr<NvEncoder> encoder;
  NvencD3D11EncodedCallback callback = nullptr;
  void* user = nullptr;
  uint32_t width = 0, height = 0, fps = 60, bitrate = 0;
  int32_t last_error = 0;
  int32_t last_stage = 0;
  struct Resource { void* texture; NV_ENC_REGISTERED_PTR registered; };
  std::deque<Resource> resources;
  uint64_t origin_us = 0;
  bool have_origin = false;
};

class NvEncoderD3D11Impl final : public NvEncoder {
 public:
  NvEncoderD3D11Impl(void* device, uint32_t width, uint32_t height)
      : NvEncoder(NV_ENC_DEVICE_TYPE_DIRECTX, device, width, height,
                  NV_ENC_BUFFER_FORMAT_NV12, 0, false, false, false) {}

 private:
  void AllocateInputBuffers(int32_t) override {}
  void ReleaseInputBuffers() override {}
};

extern "C" NvencD3D11Encoder* nvenc_d3d11_encoder_create(
    void* raw_device, void* raw_texture, uint32_t width, uint32_t height, uint32_t fps,
    uint32_t bitrate_bps, NvencD3D11EncodedCallback cb, void* user) {
  if (!raw_device || !raw_texture || width < 2 || height < 2 || (width & 1) || (height & 1) ||
      !cb) return nullptr;
  auto* out = new NvencD3D11Encoder();
  out->device = static_cast<ID3D11Device*>(raw_device);
  out->device->AddRef();
  out->callback = cb;
  out->user = user;
  out->width = width;
  out->height = height;
  out->fps = std::max<uint32_t>(fps, 1);
  out->bitrate = bitrate_bps;
  try {
    out->encoder = std::make_unique<NvEncoderD3D11Impl>(out->device, width,
                                                         height);
    NV_ENC_INITIALIZE_PARAMS init = {NV_ENC_INITIALIZE_PARAMS_VER};
    NV_ENC_CONFIG config = {NV_ENC_CONFIG_VER};
    init.encodeConfig = &config;
    out->encoder->CreateDefaultEncoderParams(
        &init, NV_ENC_CODEC_H264_GUID, NV_ENC_PRESET_P4_GUID,
        NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY);
    init.frameRateNum = out->fps;
    init.frameRateDen = 1;
    init.bufferFormat = NV_ENC_BUFFER_FORMAT_NV12;
    config.gopLength = NVENC_INFINITE_GOPLENGTH;
    config.frameIntervalP = 1;
    config.encodeCodecConfig.h264Config.repeatSPSPPS = 1;
    config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
    config.rcParams.averageBitRate = bitrate_bps;
    config.rcParams.maxBitRate = bitrate_bps;
    out->encoder->CreateEncoder(&init);
    auto registered = out->encoder->RegisterExternalResource(
        raw_texture, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX, width, height, 0,
        NV_ENC_BUFFER_FORMAT_NV12);
    out->resources.push_back({raw_texture, registered});
    return out;
  } catch (const NVENCException& e) {
    out->last_error = static_cast<int32_t>(e.getErrorCode());
    out->device->Release();
    delete out;
    return nullptr;
  }
}

extern "C" bool nvenc_d3d11_encoder_submit(
    NvencD3D11Encoder* encoder, void* texture, uint64_t timestamp_us,
    bool force_keyframe, uint32_t bitrate_bps) {
  if (!encoder || !encoder->encoder || !texture) return false;
  try {
    std::vector<std::vector<uint8_t>> packets;
    auto it = std::find_if(encoder->resources.begin(), encoder->resources.end(),
                           [&](const auto& r) { return r.texture == texture; });
    if (it == encoder->resources.end()) {
      auto registered = encoder->encoder->RegisterExternalResource(
          texture, NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX,
          static_cast<int>(encoder->width), static_cast<int>(encoder->height), 0,
          NV_ENC_BUFFER_FORMAT_NV12);
      encoder->resources.push_back({texture, registered});
      it = std::prev(encoder->resources.end());
      while (encoder->resources.size() > 3) {
        auto old = encoder->resources.front();
        encoder->resources.pop_front();
        encoder->encoder->UnregisterResource(old.registered);
      }
    }
    encoder->encoder->EncodeMappedRegisteredResource(
        packets, it->registered, static_cast<int>(encoder->width),
        static_cast<int>(encoder->height), force_keyframe, &encoder->last_stage);
    if (!encoder->have_origin) {
      encoder->origin_us = timestamp_us;
      encoder->have_origin = true;
    }
    for (const auto& packet : packets) {
      if (!packet.empty()) {
        // force_keyframe is only a request. Derive the frame type from the
        // actual Annex-B access unit so SPS/PPS packets are not mislabelled as
        // IDR and every packet in a forced-IDR burst is not marked Key.
        const bool packet_keyframe = ContainsIdr(packet);
        encoder->callback(encoder->user, encoder->width, encoder->height,
                          packet.data(), packet.size(), timestamp_us,
                          packet_keyframe);
      }
    }
    return true;
  } catch (const NVENCException& e) {
    encoder->last_error = static_cast<int32_t>(e.getErrorCode());
    return false;
  }
}

extern "C" int32_t nvenc_d3d11_encoder_error(NvencD3D11Encoder* encoder) {
  return encoder ? encoder->last_error : -1;
}

extern "C" int32_t nvenc_d3d11_encoder_stage(NvencD3D11Encoder* encoder) {
  return encoder ? encoder->last_stage : 0;
}

extern "C" void nvenc_d3d11_encoder_destroy(NvencD3D11Encoder* encoder) {
  if (!encoder) return;
  if (encoder->encoder) for (const auto& r : encoder->resources) {
    try { encoder->encoder->UnregisterResource(r.registered); } catch (...) { }
  }
  encoder->encoder.reset();
  if (encoder->device) encoder->device->Release();
  delete encoder;
}
