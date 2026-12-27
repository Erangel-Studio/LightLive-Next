#pragma once

#include <cstddef>
#include <cstdint>

namespace livekit {

using NativeTextureEncodedCallback = void (*)(void* user_data,
                                              uint32_t width,
                                              uint32_t height,
                                              const uint8_t* data,
                                              size_t size,
                                              uint64_t timestamp_us,
                                              bool keyframe);

struct NativeTextureEncoder;

extern "C" NativeTextureEncoder* native_texture_encoder_create(
    void* d3d11_device,
    uint32_t input_width,
    uint32_t input_height,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    NativeTextureEncodedCallback callback,
    void* user_data);
extern "C" bool native_texture_encoder_submit(NativeTextureEncoder* encoder,
                                   void* bgra_texture,
                                   uint64_t timestamp_us,
                                   bool force_keyframe,
                                   uint32_t bitrate_bps);
extern "C" bool native_texture_encoder_poll(NativeTextureEncoder* encoder);
extern "C" int32_t native_texture_encoder_error(NativeTextureEncoder* encoder);
extern "C" int32_t native_texture_encoder_nvenc_stage(NativeTextureEncoder* encoder);
extern "C" int32_t native_texture_encoder_backend(NativeTextureEncoder* encoder);
extern "C" uint32_t native_texture_encoder_pending(NativeTextureEncoder* encoder);
extern "C" void native_texture_encoder_destroy(NativeTextureEncoder* encoder);

}  // namespace livekit
