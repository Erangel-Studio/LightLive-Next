#include "mf_h264_encoder_factory.h"

#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <windows.h>
#include <wrl/client.h>

#include <algorithm>
#include <cmath>
#include <mutex>
#include <string>
#include <vector>

#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "api/video_codecs/h264_profile_level_id.h"
#include "api/video_codecs/video_encoder.h"
#include "common_video/h264/h264_bitstream_parser.h"
#include "common_video/libyuv/include/webrtc_libyuv.h"
#include "common_video/h264/h264_common.h"
#include "modules/video_coding/include/video_codec_interface.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "third_party/libyuv/include/libyuv/convert.h"

namespace webrtc {
namespace {

using Microsoft::WRL::ComPtr;

constexpr char kImplementationName[] = "MediaFoundationH264";

// MFT enumeration/activation is COM based.  WebRTC's worker threads are not
// guaranteed to have entered an apartment, so establish an MTA for each call
// site and only undo the initialization owned by this guard.  If the thread
// already entered a different apartment, keep running (some Windows builds
// still permit MFT enumeration there) but make the limitation visible.
class ScopedComMta final {
 public:
  ScopedComMta() : hr_(CoInitializeEx(nullptr, COINIT_MULTITHREADED)) {
    if (hr_ == RPC_E_CHANGED_MODE) {
      RTC_LOG(LS_WARNING)
          << "Media Foundation encoder thread is not an MTA (CoInitializeEx="
          << std::hex << hr_ << ")";
    } else if (FAILED(hr_)) {
      RTC_LOG(LS_WARNING) << "Media Foundation COM initialization failed: 0x"
                          << std::hex << hr_;
    }
  }

  ~ScopedComMta() {
    if (hr_ == S_OK || hr_ == S_FALSE) {
      CoUninitialize();
    }
  }

 private:
  HRESULT hr_;
};

void EnsureMediaFoundation() {
  static std::once_flag once;
  std::call_once(once, [] {
    const HRESULT hr = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    if (FAILED(hr)) {
      RTC_LOG(LS_WARNING) << "Media Foundation startup failed: 0x" << std::hex
                          << hr;
    }
  });
}

ComPtr<IMFActivate> FindHardwareH264Encoder() {
  ScopedComMta com;
  EnsureMediaFoundation();

  MFT_REGISTER_TYPE_INFO input_type = {MFMediaType_Video, MFVideoFormat_NV12};
  MFT_REGISTER_TYPE_INFO output_type = {MFMediaType_Video, MFVideoFormat_H264};

  IMFActivate** activates = nullptr;
  UINT32 count = 0;
  const HRESULT hr = MFTEnumEx(
      MFT_CATEGORY_VIDEO_ENCODER,
      MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
      &input_type, &output_type, &activates, &count);
  RTC_LOG(LS_INFO) << "Media Foundation H264 MFTEnumEx hr=0x" << std::hex << hr
                   << " count=" << std::dec << count;
  if (FAILED(hr) || count == 0 || !activates) {
    if (activates) {
      CoTaskMemFree(activates);
    }
    return nullptr;
  }
  ComPtr<IMFActivate> result;
  result.Attach(activates[0]);
  for (UINT32 i = 1; i < count; ++i) {
    activates[i]->Release();
  }
  CoTaskMemFree(activates);
  return result;
}

bool IsHardwareH264Available() {
  return FindHardwareH264Encoder() != nullptr;
}

class MediaFoundationH264VideoEncoder final : public VideoEncoder {
 public:
  MediaFoundationH264VideoEncoder(const Environment& env,
                                  const SdpVideoFormat& format)
      : env_(env), format_(format) {}
  ~MediaFoundationH264VideoEncoder() override { Release(); }

  int32_t InitEncode(const VideoCodec* codec,
                     const Settings& settings) override {
    if (!codec || codec->codecType != kVideoCodecH264 || codec->width <= 0 ||
        codec->height <= 0 || codec->maxFramerate <= 0) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    Release();
    width_ = codec->width;
    height_ = codec->height;
    fps_ = std::max<int>(1, static_cast<int>(codec->maxFramerate));
    bitrate_bps_ = std::max<uint32_t>(100000u, codec->startBitrate * 1000u);
    codec_ = *codec;

    ComPtr<IMFActivate> activate = FindHardwareH264Encoder();
    if (!activate) {
      RTC_LOG(LS_WARNING) << "No Windows Media Foundation hardware H264 encoder";
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    ScopedComMta com;
    const HRESULT activate_hr = activate->ActivateObject(
        IID_PPV_ARGS(transform_.ReleaseAndGetAddressOf()));
    if (FAILED(activate_hr)) {
      RTC_LOG(LS_WARNING)
          << "Media Foundation H264 ActivateObject failed: 0x" << std::hex
          << activate_hr;
      return WEBRTC_VIDEO_CODEC_ERROR;
    }

    ComPtr<IMFMediaType> input_type;
    ComPtr<IMFMediaType> output_type;
    if (FAILED(MFCreateMediaType(&input_type)) ||
        FAILED(MFCreateMediaType(&output_type))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    ConfigureVideoType(input_type.Get(), MFVideoFormat_NV12);
    ConfigureVideoType(output_type.Get(), MFVideoFormat_H264);
    input_type->SetUINT32(MF_LOW_LATENCY, TRUE);
    output_type->SetUINT32(MF_LOW_LATENCY, TRUE);
    if (FAILED(transform_->SetInputType(0, input_type.Get(), 0)) ||
        FAILED(transform_->SetOutputType(0, output_type.Get(), 0))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    MFT_OUTPUT_STREAM_INFO stream_info{};
    if (FAILED(transform_->GetOutputStreamInfo(0, &stream_info))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    output_provides_samples_ =
        (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES) != 0;
    if (FAILED(transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
                                          0)) ||
        FAILED(transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM,
                                          0))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(EncodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    if (transform_) {
      transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
      transform_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
    }
    transform_.Reset();
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Encode(const VideoFrame& frame,
                 const std::vector<VideoFrameType>* frame_types) override {
    if (!transform_ || !callback_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    scoped_refptr<I420BufferInterface> i420 =
        frame.video_frame_buffer()->ToI420();
    if (!i420) {
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    const size_t y_size = static_cast<size_t>(width_) * height_;
    const size_t nv12_size = y_size + y_size / 2;
    std::vector<uint8_t> nv12(nv12_size);
    libyuv::I420ToNV12(i420->DataY(), i420->StrideY(), i420->DataU(),
                      i420->StrideU(), i420->DataV(), i420->StrideV(),
                      nv12.data(), width_, nv12.data() + y_size, width_,
                      width_, height_);

    ComPtr<IMFMediaBuffer> buffer;
    if (FAILED(MFCreateMemoryBuffer(static_cast<DWORD>(nv12.size()),
                                    &buffer))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    BYTE* data = nullptr;
    DWORD max_length = 0;
    DWORD current_length = 0;
    if (FAILED(buffer->Lock(&data, &max_length, &current_length)) ||
        max_length < nv12.size()) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    memcpy(data, nv12.data(), nv12.size());
    buffer->Unlock();
    buffer->SetCurrentLength(static_cast<DWORD>(nv12.size()));

    ComPtr<IMFSample> sample;
    if (FAILED(MFCreateSample(&sample)) || FAILED(sample->AddBuffer(buffer.Get()))) {
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    const LONGLONG time_100ns =
        static_cast<LONGLONG>(frame.rtp_timestamp()) * 10000000LL / 90000LL;
    sample->SetSampleTime(time_100ns);
    sample->SetSampleDuration(10000000LL / fps_);
    HRESULT hr = transform_->ProcessInput(0, sample.Get(), 0);
    if (FAILED(hr) && hr != MF_E_NOTACCEPTING) {
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    return DrainOutput(frame);
  }

  void SetRates(const RateControlParameters& parameters) override {
    if (parameters.bitrate.get_sum_bps() > 0) {
      bitrate_bps_ = parameters.bitrate.get_sum_bps();
    }
    if (std::isfinite(parameters.framerate_fps) && parameters.framerate_fps >= 1) {
      fps_ = static_cast<int>(std::round(parameters.framerate_fps));
    }
  }

  EncoderInfo GetEncoderInfo() const override {
    EncoderInfo info;
    info.implementation_name = kImplementationName;
    info.is_hardware_accelerated = true;
    info.supports_native_handle = false;
    info.supports_simulcast = false;
    info.scaling_settings = ScalingSettings::kOff;
    info.preferred_pixel_formats = {VideoFrameBuffer::Type::kI420};
    return info;
  }

 private:
  void ConfigureVideoType(IMFMediaType* type, const GUID& subtype) {
    type->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video);
    type->SetGUID(MF_MT_SUBTYPE, subtype);
    MFSetAttributeSize(type, MF_MT_FRAME_SIZE, width_, height_);
    MFSetAttributeRatio(type, MF_MT_FRAME_RATE, fps_, 1);
    MFSetAttributeRatio(type, MF_MT_PIXEL_ASPECT_RATIO, 1, 1);
    type->SetUINT32(MF_MT_AVG_BITRATE, bitrate_bps_);
    type->SetUINT32(MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive);
  }

  int32_t DrainOutput(const VideoFrame& frame) {
    for (int attempt = 0; attempt < 4; ++attempt) {
      MFT_OUTPUT_DATA_BUFFER output{};
      ComPtr<IMFSample> sample;
      if (!output_provides_samples_) {
        if (FAILED(MFCreateSample(&sample))) return WEBRTC_VIDEO_CODEC_ERROR;
        ComPtr<IMFMediaBuffer> buffer;
        if (FAILED(MFCreateMemoryBuffer(2 * 1024 * 1024, &buffer)))
          return WEBRTC_VIDEO_CODEC_ERROR;
        sample->AddBuffer(buffer.Get());
        output.pSample = sample.Get();
      }
      DWORD status = 0;
      const HRESULT hr = transform_->ProcessOutput(0, 1, &output, &status);
      if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return WEBRTC_VIDEO_CODEC_OK;
      if (FAILED(hr)) return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
      if (!output.pSample) return WEBRTC_VIDEO_CODEC_OK;
      ComPtr<IMFMediaBuffer> out_buffer;
      if (FAILED(output.pSample->ConvertToContiguousBuffer(&out_buffer)))
        return WEBRTC_VIDEO_CODEC_ERROR;
      BYTE* bytes = nullptr;
      DWORD max_length = 0, current_length = 0;
      if (FAILED(out_buffer->Lock(&bytes, &max_length, &current_length)))
        return WEBRTC_VIDEO_CODEC_ERROR;
      EncodedImage image;
      image.SetEncodedData(EncodedImageBuffer::Create(bytes, current_length));
      image.set_size(current_length);
      image._encodedWidth = width_;
      image._encodedHeight = height_;
      image.SetRtpTimestamp(frame.rtp_timestamp());
      image.capture_time_ms_ = frame.render_time_ms();
      image._frameType = VideoFrameType::kVideoFrameDelta;
      std::vector<uint8_t> encoded(bytes, bytes + current_length);
      std::vector<H264::NaluIndex> indices = H264::FindNaluIndices(encoded);
      for (const auto& index : indices) {
        if (H264::ParseNaluType(encoded[index.payload_start_offset]) == H264::kIdr) {
          image._frameType = VideoFrameType::kVideoFrameKey;
          break;
        }
      }
      CodecSpecificInfo info;
      info.codecType = kVideoCodecH264;
      info.codecSpecific.H264.packetization_mode = H264PacketizationMode::NonInterleaved;
      out_buffer->Unlock();
      callback_->OnEncodedImage(image, &info);
      if (output.pSample != sample.Get()) output.pSample->Release();
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  const Environment& env_;
  const SdpVideoFormat format_;
  ComPtr<IMFTransform> transform_;
  EncodedImageCallback* callback_ = nullptr;
  VideoCodec codec_{};
  int width_ = 0;
  int height_ = 0;
  int fps_ = 30;
  uint32_t bitrate_bps_ = 2000000;
  bool output_provides_samples_ = false;
};

}  // namespace

MediaFoundationH264VideoEncoderFactory::MediaFoundationH264VideoEncoderFactory() {
  supported_formats_.push_back(SdpVideoFormat(
      "H264", {{"profile-level-id", "42e01f"},
                {"level-asymmetry-allowed", "1"},
                {"packetization-mode", "1"}}));
}

bool MediaFoundationH264VideoEncoderFactory::IsSupported() {
  return IsHardwareH264Available();
}

std::unique_ptr<VideoEncoder> MediaFoundationH264VideoEncoderFactory::Create(
    const Environment& env, const SdpVideoFormat& format) {
  if (!format.IsSameCodec(supported_formats_[0]) || !IsSupported()) return nullptr;
  return std::make_unique<MediaFoundationH264VideoEncoder>(env, format);
}

std::vector<SdpVideoFormat>
MediaFoundationH264VideoEncoderFactory::GetSupportedFormats() const {
  return supported_formats_;
}

std::vector<SdpVideoFormat>
MediaFoundationH264VideoEncoderFactory::GetImplementations() const {
  return supported_formats_;
}

}  // namespace webrtc
