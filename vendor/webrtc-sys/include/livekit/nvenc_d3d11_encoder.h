#pragma once

#include <stdint.h>

extern "C" {
struct NvencD3D11Encoder;
typedef void (*NvencD3D11EncodedCallback)(void* user, uint32_t width,
                                          uint32_t height, const uint8_t* data,
                                          size_t len, uint64_t timestamp_us,
                                          bool keyframe);
NvencD3D11Encoder* nvenc_d3d11_encoder_create(void* d3d11_device, void* texture,
                                              uint32_t width,
                                              uint32_t height, uint32_t fps,
                                              uint32_t bitrate_bps,
                                              NvencD3D11EncodedCallback cb,
                                              void* user);
bool nvenc_d3d11_encoder_submit(NvencD3D11Encoder* encoder, void* texture,
                                uint64_t timestamp_us, bool force_keyframe,
                                uint32_t bitrate_bps);
int32_t nvenc_d3d11_encoder_error(NvencD3D11Encoder* encoder);
int32_t nvenc_d3d11_encoder_stage(NvencD3D11Encoder* encoder);
void nvenc_d3d11_encoder_destroy(NvencD3D11Encoder* encoder);
}
