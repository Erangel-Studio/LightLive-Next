#include "mf_h264_encoder_factory.h"

#include <mfapi.h>
#include <codecapi.h>
#include <strmif.h>
#include <mferror.h>
#include <mfidl.h>
#include <mftransform.h>
#include <windows.h>
#include <wrl/client.h>

#include <algorithm>
#include <cmath>
#include <mutex>
#include <map>
#include <iterator>
#include <optional>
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

// Caller keeps its COM apartment alive while enumerating and releasing
// the returned activation object.
ComPtr<IMFActivate> FindHardwareH264Encoder() {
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
  ScopedComMta com;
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

    ScopedComMta com;
    // Keep the process MTA alive between WebRTC encoder queue callbacks.
    // The per-call apartment guard alone can otherwise tear it down.
    HRESULT hr = CoIncrementMTAUsage(&mta_cookie_);
    if (FAILED(hr)) return InitFailed("CoIncrementMTAUsage", hr);
    ComPtr<IMFActivate> activate = FindHardwareH264Encoder();
    if (!activate) {
      RTC_LOG(LS_WARNING) << "No Windows Media Foundation hardware H264 encoder";
      return InitFailed("enumerate hardware encoder", E_FAIL);
    }
    activation_ = activate;
    hr = activate->ActivateObject(
        IID_PPV_ARGS(transform_.ReleaseAndGetAddressOf()));
    if (FAILED(hr)) return InitFailed("ActivateObject", hr);

    ComPtr<IMFAttributes> attrs;
    if (SUCCEEDED(transform_->GetAttributes(&attrs))) {
      UINT32 asynchronous = FALSE;
      attrs->GetUINT32(MF_TRANSFORM_ASYNC, &asynchronous);
      if (asynchronous) {
        hr = attrs->SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK, TRUE);
        if (FAILED(hr)) return InitFailed("async unlock", hr);
        hr = transform_.As(&events_);
        if (FAILED(hr)) return InitFailed("event generator", hr);
      }
      attrs->SetUINT32(MF_LOW_LATENCY, TRUE);
    }
    hr = transform_->GetStreamIDs(1, &input_id_, 1, &output_id_);
    if (hr == E_NOTIMPL) {
      input_id_ = output_id_ = 0;
    } else if (FAILED(hr)) {
      return InitFailed("GetStreamIDs", hr);
    }

    transform_.As(&codec_api_);
    SetCodecUInt(CODECAPI_AVEncCommonRateControlMode,
                 eAVEncCommonRateControlMode_CBR);
    SetCodecUInt(CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    if (codec_api_) {
      VARIANT low_latency{};
      low_latency.vt = VT_BOOL;
      low_latency.boolVal = VARIANT_TRUE;
      codec_api_->SetValue(&CODECAPI_AVLowLatencyMode, &low_latency);
    }

    ComPtr<IMFMediaType> input_type;
    ComPtr<IMFMediaType> output_type;
    hr = MFCreateMediaType(&input_type);
    if (FAILED(hr)) return InitFailed("create input type", hr);
    hr = MFCreateMediaType(&output_type);
    if (FAILED(hr)) return InitFailed("create output type", hr);
    ConfigureVideoType(input_type.Get(), MFVideoFormat_NV12);
    ConfigureVideoType(output_type.Get(), MFVideoFormat_H264);
    input_type->SetUINT32(MF_MT_DEFAULT_STRIDE, width_);
    input_type->SetUINT32(MF_MT_SAMPLE_SIZE, width_ * height_ * 3 / 2);
    input_type->SetUINT32(MF_MT_FIXED_SIZE_SAMPLES, TRUE);
    // The encoder requires output-first negotiation. Match the constrained
    // baseline SDP profile advertised by our factory.
    output_type->SetUINT32(MF_MT_MPEG2_PROFILE,
                           eAVEncH264VProfile_ConstrainedBase);
    hr = transform_->SetOutputType(output_id_, output_type.Get(), 0);
    if (FAILED(hr)) return InitFailed("SetOutputType", hr);
    hr = transform_->SetInputType(input_id_, input_type.Get(), 0);
    if (FAILED(hr)) return InitFailed("SetInputType", hr);
    hr = RefreshOutputInfo();
    if (FAILED(hr)) return InitFailed("GetOutputStreamInfo", hr);
    hr = transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
    if (FAILED(hr)) return InitFailed("BEGIN_STREAMING", hr);
    hr = transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    if (FAILED(hr)) return InitFailed("START_OF_STREAM", hr);
    force_keyframe_ = true;
    RTC_LOG(LS_INFO) << "Media Foundation H264 initialized " << width_
                     << "x" << height_ << " async=" << !!events_;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t RegisterEncodeCompleteCallback(EncodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    ScopedComMta com;
    if (transform_) {
      transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, input_id_);
      transform_->ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
      transform_->ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
    }
    events_.Reset();
    codec_api_.Reset();
    transform_.Reset();
    if (activation_) {
      activation_->ShutdownObject();
      activation_.Reset();
    }
    if (mta_cookie_) {
      CoDecrementMTAUsage(mta_cookie_);
      mta_cookie_ = nullptr;
    }
    pending_.clear();
    sequence_header_.clear();
    encoded_buffer_.clear();
    need_input_ = 0;
    no_input_ticks_ = 0;
    input_id_ = output_id_ = 0;
    origin_us_.reset();
    last_sample_time_ = -1;
    force_keyframe_ = false;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Encode(const VideoFrame& frame,
                 const std::vector<VideoFrameType>* frame_types) override {
    if (!transform_ || !callback_) return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    ScopedComMta com;
    if (frame_types &&
        std::find(frame_types->begin(), frame_types->end(),
                  VideoFrameType::kVideoFrameKey) != frame_types->end()) {
      force_keyframe_ = true;
    }
    // Hardware MFTs are normally asynchronous. Never call ProcessInput before
    // its NeedInput event or ProcessOutput before its HaveOutput event.
    if (events_) {
      const HRESULT events_hr = PumpEvents();
      if (FAILED(events_hr)) {
        RTC_LOG(LS_ERROR) << "Media Foundation H264 event failed: 0x"
                          << std::hex << events_hr;
        return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
      }
      if (need_input_ == 0) {
        if (++no_input_ticks_ > static_cast<unsigned>(std::max(30, fps_ * 2))) {
          RTC_LOG(LS_ERROR) << "Media Foundation H264 stopped requesting input";
          return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
        }
        return WEBRTC_VIDEO_CODEC_OK;
      }
      no_input_ticks_ = 0;
    } else {
      if (FAILED(DrainSyncOutput())) return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    if (pending_.size() >= 32) {
      RTC_LOG(LS_ERROR) << "Media Foundation H264 stalled: 32 inputs without output";
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    scoped_refptr<I420BufferInterface> i420 =
        frame.video_frame_buffer()->ToI420();
    if (!i420 || i420->width() != width_ || i420->height() != height_ ||
        width_ % 2 || height_ % 2) {
      return WEBRTC_VIDEO_CODEC_ERR_PARAMETER;
    }
    const size_t y_size = static_cast<size_t>(width_) * height_;
    const size_t nv12_size = y_size + y_size / 2;

    ComPtr<IMFMediaBuffer> buffer;
    if (FAILED(MFCreateMemoryBuffer(static_cast<DWORD>(nv12_size), &buffer)))
      return WEBRTC_VIDEO_CODEC_ERROR;
    BYTE* data = nullptr;
    DWORD max_length = 0;
    if (FAILED(buffer->Lock(&data, &max_length, nullptr)))
      return WEBRTC_VIDEO_CODEC_ERROR;
    if (max_length < nv12_size) {
      buffer->Unlock();
      return WEBRTC_VIDEO_CODEC_ERROR;
    }
    const int converted = libyuv::I420ToNV12(
        i420->DataY(), i420->StrideY(), i420->DataU(), i420->StrideU(),
        i420->DataV(), i420->StrideV(), data, width_, data + y_size, width_,
        width_, height_);
    buffer->Unlock();
    if (converted != 0 ||
        FAILED(buffer->SetCurrentLength(static_cast<DWORD>(nv12_size))))
      return WEBRTC_VIDEO_CODEC_ERROR;

    ComPtr<IMFSample> sample;
    if (FAILED(MFCreateSample(&sample)) || FAILED(sample->AddBuffer(buffer.Get())))
      return WEBRTC_VIDEO_CODEC_ERROR;
    // RTP timestamps are 32-bit and wrap. Use relative monotonic capture time
    // for MFT sample identity; retain the exact original RTP timestamp until
    // the corresponding (possibly delayed) output sample arrives.
    if (!origin_us_) origin_us_ = frame.timestamp_us();
    const LONGLONG time_100ns = std::max<LONGLONG>(
        last_sample_time_ + 1,
        (frame.timestamp_us() - *origin_us_) * 10);
    if (FAILED(sample->SetSampleTime(time_100ns)) ||
        FAILED(sample->SetSampleDuration(10000000LL / fps_)))
      return WEBRTC_VIDEO_CODEC_ERROR;
    if (force_keyframe_) {
      SetCodecUInt(CODECAPI_AVEncVideoForceKeyFrame, 1);
    }
    HRESULT hr = transform_->ProcessInput(input_id_, sample.Get(), 0);
    if (hr == MF_E_NOTACCEPTING && !events_) {
      if (FAILED(DrainSyncOutput())) return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
      hr = transform_->ProcessInput(input_id_, sample.Get(), 0);
    }
    if (FAILED(hr)) {
      RTC_LOG(LS_ERROR) << "Media Foundation H264 ProcessInput failed: 0x"
                        << std::hex << hr;
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    if (events_) --need_input_;
    last_sample_time_ = time_100ns;
    pending_.emplace(time_100ns,
                     FrameIdentity{frame.rtp_timestamp(), frame.render_time_ms()});
    force_keyframe_ = false;
    hr = events_ ? PumpEvents() : DrainSyncOutput();
    if (FAILED(hr)) {
      RTC_LOG(LS_ERROR) << "Media Foundation H264 output failed: 0x" << std::hex << hr;
      return WEBRTC_VIDEO_CODEC_ENCODER_FAILURE;
    }
    return WEBRTC_VIDEO_CODEC_OK;
  }

  void SetRates(const RateControlParameters& parameters) override {
    ScopedComMta com;
    const uint32_t bitrate = parameters.bitrate.get_sum_bps();
    if (bitrate > 0 && bitrate != bitrate_bps_) {
      bitrate_bps_ = bitrate;
      SetCodecUInt(CODECAPI_AVEncCommonMeanBitRate, bitrate_bps_);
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

  int32_t InitFailed(const char* stage, HRESULT hr) {
    RTC_LOG(LS_ERROR) << "Media Foundation H264 " << stage
                       << " failed: 0x" << std::hex << hr;
    Release();
    return WEBRTC_VIDEO_CODEC_ERROR;
  }

  void SetCodecUInt(const GUID& property, ULONG value) {
    if (!codec_api_) return;
    VARIANT setting{};
    setting.vt = VT_UI4;
    setting.ulVal = value;
    const HRESULT hr = codec_api_->SetValue(&property, &setting);
    if (FAILED(hr)) {
      RTC_LOG(LS_WARNING) << "Media Foundation H264 codec property failed: 0x"
                          << std::hex << hr;
    }
  }

  HRESULT RefreshOutputInfo() {
    return transform_->GetOutputStreamInfo(output_id_, &output_info_);
  }

  HRESULT PumpEvents() {
    for (int count = 0; count < 32; ++count) {
      ComPtr<IMFMediaEvent> event;
      HRESULT hr = events_->GetEvent(MF_EVENT_FLAG_NO_WAIT, &event);
      if (hr == MF_E_NO_EVENTS_AVAILABLE) return S_OK;
      if (FAILED(hr)) return hr;
      HRESULT event_status = S_OK;
      hr = event->GetStatus(&event_status);
      if (FAILED(hr)) return hr;
      if (FAILED(event_status)) return event_status;
      MediaEventType type = MEUnknown;
      hr = event->GetType(&type);
      if (FAILED(hr)) return hr;
      if (type == METransformNeedInput) {
        UINT32 stream = input_id_;
        event->GetUINT32(MF_EVENT_MFT_INPUT_STREAM_ID, &stream);
        if (stream == input_id_) ++need_input_;
      } else if (type == METransformHaveOutput) {
        hr = ReadOutput();
        if (FAILED(hr)) return hr;
      } else if (type == MEError) {
        return E_FAIL;
      }
    }
    return S_OK;
  }

  HRESULT DrainSyncOutput() {
    for (int i = 0; i < 32; ++i) {
      const HRESULT hr = ReadOutput();
      if (hr == MF_E_TRANSFORM_NEED_MORE_INPUT) return S_OK;
      if (FAILED(hr)) return hr;
    }
    return S_OK;
  }

  HRESULT ReadOutput() {
    MFT_OUTPUT_DATA_BUFFER output{};
    output.dwStreamID = output_id_;
    ComPtr<IMFSample> supplied;
    if (!(output_info_.dwFlags &
          (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES |
           MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES))) {
      HRESULT hr = MFCreateSample(&supplied);
      if (FAILED(hr)) return hr;
      ComPtr<IMFMediaBuffer> buffer;
      hr = MFCreateAlignedMemoryBuffer(
          std::max<DWORD>(output_info_.cbSize, 1),
          output_info_.cbAlignment ? output_info_.cbAlignment - 1 : 0,
          &buffer);
      if (FAILED(hr)) return hr;
      hr = supplied->AddBuffer(buffer.Get());
      if (FAILED(hr)) return hr;
      output.pSample = supplied.Get();
    }
    DWORD status = 0;
    HRESULT hr = transform_->ProcessOutput(0, 1, &output, &status);
    ComPtr<IMFCollection> output_events;
    output_events.Attach(output.pEvents);
    ComPtr<IMFSample> sample;
    if (output.pSample == supplied.Get()) {
      sample = supplied;
    } else {
      sample.Attach(output.pSample);
    }
    if (hr == MF_E_TRANSFORM_STREAM_CHANGE) {
      // Only accept a new H.264 media type with the same encoded dimensions.
      ComPtr<IMFMediaType> type;
      hr = transform_->GetOutputAvailableType(output_id_, 0, &type);
      if (FAILED(hr)) return hr;
      GUID subtype{};
      UINT32 width = 0, height = 0;
      if (FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype)) ||
          subtype != MFVideoFormat_H264 ||
          FAILED(MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &width, &height)) ||
          width != static_cast<UINT32>(width_) || height != static_cast<UINT32>(height_))
        return MF_E_INVALIDMEDIATYPE;
      hr = transform_->SetOutputType(output_id_, type.Get(), 0);
      if (FAILED(hr)) return hr;
      sequence_header_.clear();
      return RefreshOutputInfo();
    }
    if (FAILED(hr)) return hr;
    if (!sample) return S_OK;

    ComPtr<IMFMediaBuffer> out_buffer;
    hr = sample->ConvertToContiguousBuffer(&out_buffer);
    if (FAILED(hr)) return hr;
    BYTE* bytes = nullptr;
    DWORD current_length = 0;
    hr = out_buffer->Lock(&bytes, nullptr, &current_length);
    if (FAILED(hr)) return hr;
    // EncodedImageBuffer::Create copies the payload before callback returns,
    // so this storage is safe to reuse on the next output. Avoid a fresh heap
    // allocation for every 4K frame while retaining MFT sample ownership.
    encoded_buffer_.assign(bytes, bytes + current_length);
    auto& encoded = encoded_buffer_;
    out_buffer->Unlock();
    if (encoded.empty()) return S_OK;

    const auto indices = H264::FindNaluIndices(encoded);
    if (indices.empty()) {
      RTC_LOG(LS_ERROR) << "Media Foundation H264 output is not Annex-B";
      return MF_E_INVALIDMEDIATYPE;
    }
    bool idr = false, sps = false, pps = false, has_picture = false;
    for (const auto& index : indices) {
      if (index.payload_size == 0) continue;
      const auto type = H264::ParseNaluType(encoded[index.payload_start_offset]);
      idr |= type == H264::kIdr;
      sps |= type == H264::kSps;
      pps |= type == H264::kPps;
      has_picture |= type == H264::kIdr || type == H264::kSlice;
    }
    if (!has_picture) {
      if ((sps || pps) && encoded.size() <= 65536) {
        if (sps || sequence_header_.size() + encoded.size() > 65536)
          sequence_header_.clear();
        sequence_header_.insert(sequence_header_.end(), encoded.begin(), encoded.end());
      }
      return S_OK;
    }
    if (idr && (!sps || !pps) && !sequence_header_.empty()) {
      bool cached_sps = sps, cached_pps = pps;
      for (const auto& index : H264::FindNaluIndices(sequence_header_)) {
        if (index.payload_size == 0) continue;
        const auto nal = H264::ParseNaluType(sequence_header_[index.payload_start_offset]);
        cached_sps |= nal == H264::kSps;
        cached_pps |= nal == H264::kPps;
      }
      if (cached_sps && cached_pps) {
        encoded.insert(encoded.begin(), sequence_header_.begin(), sequence_header_.end());
        sps = pps = true;
      }
    }
    if (idr && (!sps || !pps)) {
      ComPtr<IMFMediaType> type;
      UINT32 size = 0;
      if (SUCCEEDED(transform_->GetOutputCurrentType(output_id_, &type)) &&
          SUCCEEDED(type->GetBlobSize(MF_MT_MPEG_SEQUENCE_HEADER, &size)) &&
          size > 0 && size <= 65536) {
        std::vector<uint8_t> header(size);
        if (SUCCEEDED(type->GetBlob(MF_MT_MPEG_SEQUENCE_HEADER, header.data(),
                                    size, nullptr))) {
          for (const auto& index : H264::FindNaluIndices(header)) {
            if (index.payload_size == 0) continue;
            const auto nal = H264::ParseNaluType(header[index.payload_start_offset]);
            if (nal == H264::kSps && !sps) sps = true;
            if (nal == H264::kPps && !pps) pps = true;
          }
          if (sps && pps)
            encoded.insert(encoded.begin(), header.begin(), header.end());
        }
      }
    }
    if (idr && (!sps || !pps)) {
      RTC_LOG(LS_ERROR) << "Media Foundation H264 IDR missing SPS/PPS";
      return MF_E_INVALIDMEDIATYPE;
    }
    LONGLONG time = 0;
    hr = sample->GetSampleTime(&time);
    if (FAILED(hr)) return hr;
    auto pending = pending_.find(time);
    if (pending == pending_.end()) {
      RTC_LOG(LS_ERROR) << "Media Foundation H264 output has unknown sample time";
      return E_UNEXPECTED;
    }
    const FrameIdentity identity = pending->second;
    // Low-latency constrained-baseline output is ordered (no B frames).
    // If the driver skipped earlier frames to meet its bitrate, retire those
    // input identities too rather than accumulating them until the queue stalls.
    pending_.erase(pending_.begin(), std::next(pending));
    EncodedImage image;
    image.SetEncodedData(EncodedImageBuffer::Create(encoded.data(), encoded.size()));
    image.set_size(encoded.size());
    image._encodedWidth = width_;
    image._encodedHeight = height_;
    image.SetRtpTimestamp(identity.rtp_timestamp);
    image.capture_time_ms_ = identity.capture_time_ms;
    image._frameType = idr ? VideoFrameType::kVideoFrameKey
                           : VideoFrameType::kVideoFrameDelta;
    CodecSpecificInfo info;
    info.codecType = kVideoCodecH264;
    info.codecSpecific.H264.packetization_mode = H264PacketizationMode::NonInterleaved;
    info.codecSpecific.H264.temporal_idx = 0xff;  // No temporal layering.
    info.codecSpecific.H264.idr_frame = idr;
    callback_->OnEncodedImage(image, &info);
    return S_OK;
  }

  struct FrameIdentity {
    uint32_t rtp_timestamp;
    int64_t capture_time_ms;
  };
  CO_MTA_USAGE_COOKIE mta_cookie_ = nullptr;
  ComPtr<IMFActivate> activation_;
  ComPtr<IMFMediaEventGenerator> events_;
  ComPtr<ICodecAPI> codec_api_;
  MFT_OUTPUT_STREAM_INFO output_info_{};
  DWORD input_id_ = 0, output_id_ = 0;
  unsigned need_input_ = 0;
  unsigned no_input_ticks_ = 0;
  std::optional<int64_t> origin_us_;
  LONGLONG last_sample_time_ = -1;
  std::map<LONGLONG, FrameIdentity> pending_;
  std::vector<uint8_t> sequence_header_;
  std::vector<uint8_t> encoded_buffer_;
  bool force_keyframe_ = false;
  const Environment& env_;
  const SdpVideoFormat format_;
  ComPtr<IMFTransform> transform_;
  EncodedImageCallback* callback_ = nullptr;
  VideoCodec codec_{};
  int width_ = 0;
  int height_ = 0;
  int fps_ = 30;
  uint32_t bitrate_bps_ = 2000000;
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
