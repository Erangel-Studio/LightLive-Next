#include "livekit/native_texture_encoder.h"

#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <codecapi.h>
#include <strmif.h>
#include <d3d11.h>
#include <dxgi.h>
#include <wrl/client.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <deque>
#include <vector>

#include "api/video_codecs/h264_profile_level_id.h"
#include "rtc_base/logging.h"
#include "livekit/nvenc_d3d11_encoder.h"

using Microsoft::WRL::ComPtr;

namespace livekit {
namespace {

const GUID& kNv12 = MFVideoFormat_NV12;
const GUID& kH264 = MFVideoFormat_H264;
constexpr size_t kMaxPendingSamples = 4;

struct PendingSample {
  LONGLONG time = 0;
  uint64_t timestamp_us = 0;
  size_t surface = 0;
};

void SetVideoType(IMFMediaType* type, const GUID& subtype, uint32_t width,
                  uint32_t height, uint32_t fps, uint32_t bitrate) {
  type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
  type->SetGUID(MF_MT_SUBTYPE, subtype);
  MFSetAttributeSize(type, MF_MT_FRAME_SIZE, width, height);
  MFSetAttributeRatio(type, MF_MT_FRAME_RATE, fps, 1);
  MFSetAttributeRatio(type, MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
  type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
  type->SetUINT32(MF_MT_AVG_BITRATE, bitrate);
}

std::vector<uint8_t> NormalizeAnnexB(const BYTE* bytes, DWORD length) {
  std::vector<uint8_t> result;
  if (!bytes || length == 0) return result;
  const bool annex_b =
      (length >= 3 && bytes[0] == 0 && bytes[1] == 0 && bytes[2] == 1) ||
      (length >= 4 && bytes[0] == 0 && bytes[1] == 0 && bytes[2] == 0 &&
       bytes[3] == 1);
  if (annex_b) {
    result.assign(bytes, bytes + length);
    return result;
  }

  // MFTs may return AVC/AVCC length-prefixed NAL units. WebRTC's pre-encoded
  // input path expects Annex-B start codes, so normalize without exposing raw
  // pixels to the CPU. If the payload is not valid AVCC, preserve it for
  // diagnostics rather than silently dropping the encoded access unit.
  size_t offset = 0;
  while (offset + 4 <= length) {
    const uint32_t nal_length = (static_cast<uint32_t>(bytes[offset]) << 24) |
                                (static_cast<uint32_t>(bytes[offset + 1]) << 16) |
                                (static_cast<uint32_t>(bytes[offset + 2]) << 8) |
                                static_cast<uint32_t>(bytes[offset + 3]);
    offset += 4;
    if (nal_length == 0 || offset + nal_length > length) {
      result.assign(bytes, bytes + length);
      return result;
    }
    static constexpr uint8_t kStartCode[] = {0, 0, 0, 1};
    result.insert(result.end(), std::begin(kStartCode), std::end(kStartCode));
    result.insert(result.end(), bytes + offset, bytes + offset + nal_length);
    offset += nal_length;
  }
  if (offset != length || result.empty()) result.assign(bytes, bytes + length);
  return result;
}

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

struct NativeTextureEncoderImpl {
  void* user_data = nullptr;
  NativeTextureEncodedCallback callback = nullptr;
  uint32_t input_width = 0;
  uint32_t input_height = 0;
  uint32_t width = 0;
  uint32_t height = 0;
  uint32_t fps = 60;
  uint32_t bitrate = 20'000'000;
  uint64_t origin_us = 0;
  bool have_origin = false;
  bool force_keyframe = true;
  HRESULT last_error = S_OK;
  bool mf_started = false;
  ComPtr<ID3D11Device> device;
  ComPtr<ID3D11DeviceContext> context;
  ComPtr<ID3D11VideoDevice> video_device;
  ComPtr<ID3D11VideoContext> video_context;
  ComPtr<ID3D11VideoProcessorEnumerator> processor_enum;
  ComPtr<ID3D11VideoProcessor> processor;
  ComPtr<ID3D11Texture2D> nv12_texture;
  ComPtr<ID3D11VideoProcessorInputView> input_view;
  ComPtr<ID3D11VideoProcessorOutputView> output_view;
  // An asynchronous MFT retains the DXGI surface until its output is drained.
  // Keep one surface per pending sample so a later capture cannot overwrite
  // pixels still owned by the transform.
  std::array<ComPtr<ID3D11Texture2D>, kMaxPendingSamples> mft_textures;
  std::array<ComPtr<ID3D11VideoProcessorOutputView>, kMaxPendingSamples>
      mft_output_views;
  ComPtr<IMFDXGIDeviceManager> dxgi_manager;
  UINT dxgi_reset_token = 0;
  ComPtr<IMFTransform> transform;
  NvencD3D11Encoder* nvenc = nullptr;
  ComPtr<IMFMediaEventGenerator> event_generator;
  ComPtr<IMFActivate> activation;
  DWORD input_id = 0;
  DWORD output_id = 0;
  MFT_OUTPUT_STREAM_INFO output_info{};
  std::deque<PendingSample> pending_samples;
  bool last_poll_produced = false;
  bool async_mft = false;
  bool need_input = true;
  bool have_output = false;

  bool pump_events() {
    if (!event_generator) return true;
    for (int i = 0; i < 16; ++i) {
      ComPtr<IMFMediaEvent> event;
      const HRESULT hr = event_generator->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
      if (hr == MF_E_NO_EVENTS_AVAILABLE) return true;
      if (FAILED(hr)) { last_error = hr; return false; }
      MediaEventType type = MEUnknown;
      if (FAILED(event->GetType(&type))) continue;
      if (type == METransformNeedInput) need_input = true;
      else if (type == METransformHaveOutput) have_output = true;
      else if (type == MEError) { last_error = E_FAIL; return false; }
    }
    return true;
  }

  ~NativeTextureEncoderImpl() {
    if (nvenc) nvenc_d3d11_encoder_destroy(nvenc);
    if (transform) {
      transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
      transform->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
      transform->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    }
    if (activation) activation->ShutdownObject();
    if (mf_started) MFShutdown();
  }

  bool initialize(void* raw_device) {
    if (!raw_device || !callback || input_width < 2 || input_height < 2 ||
        width < 2 || height < 2 || (input_width & 1) || (input_height & 1) ||
        (width & 1) || (height & 1))
      return false;
    if (FAILED(MFStartup(MF_VERSION, MFSTARTUP_FULL))) return false;
    mf_started = true;
    device = static_cast<ID3D11Device*>(raw_device);
    device->GetImmediateContext(&context);
    if (!context || FAILED(device.As(&video_device)) ||
        FAILED(context.As(&video_context)))
      return false;

    if (FAILED(MFCreateDXGIDeviceManager(&dxgi_reset_token, &dxgi_manager)) ||
        FAILED(dxgi_manager->ResetDevice(device.Get(), dxgi_reset_token)))
      return false;

    D3D11_VIDEO_PROCESSOR_CONTENT_DESC desc{};
    desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
    desc.InputFrameRate = {fps, 1};
    desc.InputWidth = input_width;
    desc.InputHeight = input_height;
    desc.OutputFrameRate = {fps, 1};
    desc.OutputWidth = width;
    desc.OutputHeight = height;
    if (FAILED(video_device->CreateVideoProcessorEnumerator(
            &desc, &processor_enum)) ||
        FAILED(video_device->CreateVideoProcessor(processor_enum.Get(), 0,
                                                  &processor)))
      return false;

    D3D11_TEXTURE2D_DESC texture_desc{};
    texture_desc.Width = width;
    texture_desc.Height = height;
    texture_desc.MipLevels = 1;
    texture_desc.ArraySize = 1;
    texture_desc.Format = DXGI_FORMAT_NV12;
    texture_desc.SampleDesc.Count = 1;
    texture_desc.Usage = D3D11_USAGE_DEFAULT;
    // NVENC's D3D11 registration path requires the resource to be a regular
    // shader-readable/render-target texture. WGC's BGRA input is converted by
    // the video processor into this NV12 surface before registration.
    texture_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
    if (FAILED(device->CreateTexture2D(&texture_desc, nullptr, &nv12_texture)))
      return false;

    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC output_desc{};
    output_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
    if (FAILED(video_device->CreateVideoProcessorOutputView(
            nv12_texture.Get(), processor_enum.Get(), &output_desc,
            &output_view)))
      return false;
    mft_textures[0] = nv12_texture;
    mft_output_views[0] = output_view;

    // Prefer direct NVENC once the shared D3D11 BGRA->NV12 conversion surface
    // is ready. MF remains the fallback when the NVIDIA driver/session is not
    // available.
    nvenc = nvenc_d3d11_encoder_create(raw_device, nv12_texture.Get(), width, height, fps, bitrate,
                                       callback, user_data);
    if (nvenc) return true;

    MFT_REGISTER_TYPE_INFO input_info{MFMediaType_Video, kNv12};
    MFT_REGISTER_TYPE_INFO output_registration{MFMediaType_Video, kH264};
    IMFActivate** activates = nullptr;
    UINT32 count = 0;
    HRESULT hr = MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER,
                           MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                           &input_info, &output_registration, &activates, &count);
    if (FAILED(hr) || count == 0) return false;
    activation.Attach(activates[0]);
    for (UINT32 i = 1; i < count; ++i) activates[i]->Release();
    CoTaskMemFree(activates);
    if (FAILED(activation->ActivateObject(IID_PPV_ARGS(&transform))))
      return false;

    ComPtr<IMFAttributes> attributes;
    if (SUCCEEDED(transform.As(&attributes))) {
      attributes->SetUINT32(MF_SA_D3D11_AWARE, TRUE);
      attributes->SetUINT32(MF_LOW_LATENCY, TRUE);
      // Hardware H.264 MFTs on current Windows/NVIDIA drivers are commonly
      // asynchronous.  When an async MFT is used outside the Media Foundation
      // pipeline it starts locked and every ProcessInput/ProcessOutput call
      // returns MF_E_TRANSFORM_ASYNC_LOCKED until the client explicitly opts
      // in.  The old native-texture path omitted this unlock, which made the
      // supposedly zero-copy path fail on every frame and silently fall back
      // to CPU readback.
      UINT32 asynchronous = FALSE;
      const HRESULT async_attr_hr =
          attributes->GetUINT32(MF_TRANSFORM_ASYNC, &asynchronous);
      // A few vendor MFTs return the async-lock error but omit
      // MF_TRANSFORM_ASYNC from their attribute store. Set the unlock flag
      // unconditionally; it is harmless for a synchronous transform and
      // allows those hardware MFTs to run outside the MF pipeline.
      const HRESULT unlock_hr =
          attributes->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
      if (FAILED(unlock_hr)) {
        last_error = unlock_hr;
        return false;
      }
      RTC_LOG(LS_INFO) << "Native texture H264 MFT async=" << asynchronous
                       << " attr_hr=0x" << std::hex << async_attr_hr
                       << " unlocked for GPU input";
      async_mft = asynchronous != FALSE;
    }
    const HRESULT event_generator_hr = transform.As(&event_generator);
    // Some vendor transforms expose the event interface but omit the
    // MF_TRANSFORM_ASYNC attribute. Treat the event interface as authoritative
    // so they still use the asynchronous path instead of calling ProcessInput
    // with the legacy synchronous model.
    if (!async_mft && SUCCEEDED(event_generator_hr) && event_generator)
      async_mft = true;
    if (async_mft && FAILED(event_generator_hr)) {
      last_error = event_generator_hr;
      return false;
    }
    if (FAILED(transform->ProcessMessage(
            MFT_MESSAGE_SET_D3D_MANAGER,
            reinterpret_cast<ULONG_PTR>(dxgi_manager.Get()))))
      return false;

    DWORD input_streams = 0;
    DWORD output_streams = 0;
    if (SUCCEEDED(transform->GetStreamCount(&input_streams, &output_streams)) &&
        (input_streams != 1 || output_streams != 1))
      return false;
    const HRESULT stream_ids =
        transform->GetStreamIDs(1, &input_id, 1, &output_id);
    if (FAILED(stream_ids) && stream_ids != E_NOTIMPL) return false;
    ComPtr<IMFMediaType> input_type;
    ComPtr<IMFMediaType> output_type;
    if (FAILED(MFCreateMediaType(&input_type)) ||
        FAILED(MFCreateMediaType(&output_type)))
      return false;
    SetVideoType(input_type.Get(), kNv12, width, height, fps, bitrate);
    SetVideoType(output_type.Get(), kH264, width, height, fps, bitrate);
    output_type->SetUINT32(MF_MT_MPEG2_PROFILE,
                           eAVEncH264VProfile_ConstrainedBase);
    if (FAILED(transform->SetOutputType(output_id, output_type.Get(), 0)) ||
        FAILED(transform->SetInputType(input_id, input_type.Get(), 0)) ||
        FAILED(transform->GetOutputStreamInfo(output_id, &output_info)) ||
        FAILED(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                                         0)) ||
        FAILED(transform->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                                         0)))
      return false;
    for (size_t i = 1; i < kMaxPendingSamples; ++i) {
      if (FAILED(device->CreateTexture2D(&texture_desc, nullptr,
                                         &mft_textures[i])))
        return false;
      if (FAILED(video_device->CreateVideoProcessorOutputView(
              mft_textures[i].Get(), processor_enum.Get(), &output_desc,
              &mft_output_views[i])))
        return false;
    }
    if (async_mft && !pump_events()) return false;
    return true;
  }

  bool submit(void* raw_texture, uint64_t timestamp_us, bool force,
              uint32_t bitrate_bps) {
    if (nvenc) {
      auto* texture = static_cast<ID3D11Texture2D*>(raw_texture);
      D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC input_desc{};
      input_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
      const HRESULT input_view_hr = video_device->CreateVideoProcessorInputView(
          texture, processor_enum.Get(), &input_desc, &input_view);
      if (FAILED(input_view_hr)) {
        last_error = input_view_hr;
        return false;
      }
      D3D11_VIDEO_PROCESSOR_STREAM stream{};
      stream.Enable = TRUE;
      stream.pInputSurface = input_view.Get();
      video_context->VideoProcessorSetStreamFrameFormat(
          processor.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
      const HRESULT blt_hr = video_context->VideoProcessorBlt(
          processor.Get(), output_view.Get(), 0, 1, &stream);
      if (FAILED(blt_hr)) {
        last_error = blt_hr;
        return false;
      }
      if (nvenc_d3d11_encoder_submit(nvenc, nv12_texture.Get(), timestamp_us, force,
                                     bitrate_bps)) {
        return true;
      }
      last_error = nvenc_d3d11_encoder_error(nvenc);
      return false;
    }
    if (!transform || !raw_texture) {
      last_error = E_INVALIDARG;
      return false;
    }
    size_t surface_index = kMaxPendingSamples;
    for (size_t i = 0; i < kMaxPendingSamples; ++i) {
      const bool in_flight = std::any_of(
          pending_samples.begin(), pending_samples.end(),
          [i](const PendingSample& pending) { return pending.surface == i; });
      if (!in_flight) {
        surface_index = i;
        break;
      }
    }
    if (surface_index == kMaxPendingSamples) {
      // All GPU surfaces are still owned by the MFT. This is bounded
      // backpressure, not an encoder failure; drop this capture frame.
      last_error = S_OK;
      return true;
    }
    if (bitrate_bps > 0 && bitrate_bps != bitrate) bitrate = bitrate_bps;
    if (async_mft) {
      if (!pump_events() || !need_input) {
        // A temporarily busy async MFT is backpressure, not encoder failure:
        // drop this capture frame and keep the zero-copy path alive instead
        // of returning false and making the Rust layer perform CPU readback.
        last_error = S_OK;
        return true;
      }
    }
    auto* texture = static_cast<ID3D11Texture2D*>(raw_texture);
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC input_desc{};
    input_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
    const HRESULT input_view_hr = video_device->CreateVideoProcessorInputView(
        texture, processor_enum.Get(), &input_desc, &input_view);
    if (FAILED(input_view_hr)) {
      last_error = input_view_hr;
      return false;
    }
    D3D11_VIDEO_PROCESSOR_STREAM stream{};
    stream.Enable = TRUE;
    stream.pInputSurface = input_view.Get();
    video_context->VideoProcessorSetStreamFrameFormat(
        processor.Get(), 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
    const HRESULT blt_hr = video_context->VideoProcessorBlt(
        processor.Get(), mft_output_views[surface_index].Get(), 0, 1, &stream);
    if (FAILED(blt_hr)) {
      last_error = blt_hr;
      return false;
    }

    ComPtr<IMFMediaBuffer> buffer;
    const HRESULT surface_hr = MFCreateDXGISurfaceBuffer(
        IID_ID3D11Texture2D, mft_textures[surface_index].Get(), 0, FALSE,
        &buffer);
    if (FAILED(surface_hr)) {
      last_error = surface_hr;
      return false;
    }
    ComPtr<IMFSample> sample;
    const HRESULT sample_hr = MFCreateSample(&sample);
    const HRESULT add_buffer_hr = SUCCEEDED(sample_hr)
                                      ? sample->AddBuffer(buffer.Get())
                                      : sample_hr;
    if (FAILED(add_buffer_hr)) {
      last_error = add_buffer_hr;
      return false;
    }
    if (!have_origin) {
      origin_us = timestamp_us;
      have_origin = true;
    }
    const LONGLONG time = static_cast<LONGLONG>(timestamp_us - origin_us) * 10;
    sample->SetSampleTime(time);
    sample->SetSampleDuration(10'000'000LL / std::max<uint32_t>(fps, 1));
    if (force || force_keyframe) {
      ComPtr<ICodecAPI> codec;
      if (SUCCEEDED(transform.As(&codec))) {
        VARIANT value{};
        value.vt = VT_UI4;
        value.ulVal = 1;
        codec->SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &value);
      }
    }
    force_keyframe = false;
    if (pending_samples.size() >= kMaxPendingSamples) {
      const auto pending = pending_samples.front();
      if (!drain(pending.time, pending.timestamp_us) || !last_poll_produced) {
        last_error = MF_E_NOTACCEPTING;
        return false;
      }
      pending_samples.pop_front();
    }
    HRESULT hr = transform->ProcessInput(input_id, sample.Get(), 0);
    if (hr == MF_E_NOTACCEPTING && !pending_samples.empty()) {
      // Drain one completed access unit before retrying input. This keeps the
      // capture thread from synchronously waiting for the encoder on every
      // frame while still respecting the MFT's bounded input queue.
      const auto pending = pending_samples.front();
      if (!drain(pending.time, pending.timestamp_us) || !last_poll_produced) {
        last_error = hr;
        return false;
      }
      pending_samples.pop_front();
      hr = transform->ProcessInput(input_id, sample.Get(), 0);
    }
    if (FAILED(hr)) {
      if (async_mft && hr == MF_E_NOTACCEPTING) {
        // Event timing can race the capture callback. This is temporary
        // backpressure, not a reason to fall back to CPU readback.
        last_error = S_OK;
        return true;
      }
      last_error = hr;
      return false;
    }
    pending_samples.push_back(PendingSample{time, timestamp_us, surface_index});
    if (async_mft) {
      need_input = false;
      pump_events();
    }
    last_error = S_OK;
    return true;
  }

  bool drain(LONGLONG time, uint64_t timestamp_us) {
    last_poll_produced = false;
    if (async_mft) have_output = false;
    MFT_OUTPUT_DATA_BUFFER output{};
    output.dwStreamID = output_id;
    ComPtr<IMFSample> sample;
    if (!(output_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
                                 MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
      if (FAILED(MFCreateSample(&sample))) return false;
      ComPtr<IMFMediaBuffer> buffer;
      if (FAILED(MFCreateMemoryBuffer(std::max<DWORD>(output_info.cbSize, 1),
                                      &buffer)) ||
          FAILED(sample->AddBuffer(buffer.Get())))
        return false;
      output.pSample = sample.Get();
    }
    DWORD status = 0;
    HRESULT hr = transform->ProcessOutput(0, 1, &output, &status);
    if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return true;
    if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
      ComPtr<IMFMediaType> changed_type;
      if (FAILED(transform->GetOutputAvailableType(output_id, 0,
                                                   &changed_type)) ||
          FAILED(transform->SetOutputType(output_id, changed_type.Get(), 0)) ||
          FAILED(transform->GetOutputStreamInfo(output_id, &output_info)))
        return false;
      return true;
    }
    if (FAILED(hr)) return false;
    if (output.pSample != sample.Get()) sample.Attach(output.pSample);
    if (!sample) return true;
    ComPtr<IMFMediaBuffer> out_buffer;
    if (FAILED(sample->ConvertToContiguousBuffer(&out_buffer))) return false;
    BYTE* bytes = nullptr;
    DWORD length = 0;
    if (FAILED(out_buffer->Lock(&bytes, nullptr, &length))) return false;
    const auto annex_b = NormalizeAnnexB(bytes, length);
    const bool idr = ContainsIdr(annex_b);
    if (callback && !annex_b.empty())
      callback(user_data, width, height, annex_b.data(), annex_b.size(),
               timestamp_us, idr);
    last_poll_produced = !annex_b.empty();
    out_buffer->Unlock();
    return true;
  }
};

}  // namespace

struct NativeTextureEncoder {
  NativeTextureEncoderImpl impl;
    NativeTextureEncoder(void* device, uint32_t input_w, uint32_t input_h,
                         uint32_t w, uint32_t h, uint32_t f,
                       uint32_t b, NativeTextureEncodedCallback cb, void* user)
      : impl() {
    impl.user_data = user;
    impl.callback = cb;
    impl.input_width = input_w;
    impl.input_height = input_h;
    impl.width = w;
    impl.height = h;
    impl.fps = f;
    impl.bitrate = b;
    impl.initialize(device);
  }
};

extern "C" NativeTextureEncoder* native_texture_encoder_create(
    void* d3d11_device, uint32_t input_width, uint32_t input_height,
    uint32_t width, uint32_t height, uint32_t fps,
    uint32_t bitrate_bps, NativeTextureEncodedCallback callback, void* user_data) {
  auto* encoder = new NativeTextureEncoder(
      d3d11_device, input_width, input_height, width, height, fps, bitrate_bps,
      callback, user_data);
  if (!encoder->impl.transform && !encoder->impl.nvenc) {
    delete encoder;
    return nullptr;
  }
  return encoder;
}

extern "C" bool native_texture_encoder_submit(NativeTextureEncoder* encoder, void* texture,
                                   uint64_t timestamp_us, bool force_keyframe,
                                   uint32_t bitrate_bps) {
  return encoder && encoder->impl.submit(texture, timestamp_us, force_keyframe, bitrate_bps);
}

// Submit only feeds the GPU-backed MFT. Poll drains completed access units so
// WGC capture does not synchronously wait for MF ProcessOutput on every frame.
extern "C" bool native_texture_encoder_poll(NativeTextureEncoder* encoder) {
  if (!encoder) return false;
  if (encoder->impl.async_mft && !encoder->impl.pump_events()) return false;
  bool produced_any = false;
  // Drain all access units already available from this bounded queue. Limiting
  // one output per poll would artificially cap the stream when MF finishes
  // several queued frames between WGC iterations.
  for (size_t drained = 0;
       drained < kMaxPendingSamples && !encoder->impl.pending_samples.empty();
       ++drained) {
    const auto pending = encoder->impl.pending_samples.front();
    if (encoder->impl.async_mft && !encoder->impl.have_output) break;
    if (!encoder->impl.drain(pending.time, pending.timestamp_us) ||
        !encoder->impl.last_poll_produced) {
      break;
    }
    encoder->impl.pending_samples.pop_front();
    produced_any = true;
  }
  return produced_any;
}

extern "C" int32_t native_texture_encoder_error(NativeTextureEncoder* encoder) {
  return encoder ? static_cast<int32_t>(encoder->impl.last_error) : E_POINTER;
}

extern "C" int32_t native_texture_encoder_nvenc_stage(
    NativeTextureEncoder* encoder) {
  return encoder && encoder->impl.nvenc
             ? nvenc_d3d11_encoder_stage(encoder->impl.nvenc)
             : 0;
}

extern "C" int32_t native_texture_encoder_backend(NativeTextureEncoder* encoder) {
  return encoder && encoder->impl.nvenc ? 1 : 2;
}

extern "C" uint32_t native_texture_encoder_pending(NativeTextureEncoder* encoder) {
  return encoder ? static_cast<uint32_t>(encoder->impl.pending_samples.size()) : 0;
}

extern "C" void native_texture_encoder_destroy(NativeTextureEncoder* encoder) { delete encoder; }

}  // namespace livekit
