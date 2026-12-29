/*
 * Copyright 2025 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#include "mf_decoder_factory.h"

#include <wmcodecdsp.h>

#include <memory>

#include <modules/video_coding/codecs/h264/include/h264.h>

#include "h264_decoder_impl.h"
#include "mf_common.h"
#include "rtc_base/logging.h"

namespace webrtc {

using livekit_ffi::ComPtr;

namespace {

// The inbox decoder MFT (msmpeg2vdec.dll) decodes with DXVA when a
// video-capable D3D11 device exists and on the CPU otherwise. This build has
// no other H264 decoder, so it registers in both cases;
// MFH264DecoderImpl::Configure picks the mode.
bool ProbeDecodeSupport() {
  if (!livekit_ffi::EnsureComInitialized() || !livekit_ffi::EnsureMFStarted()) {
    return false;
  }

  ComPtr<IMFTransform> transform;
  HRESULT hr =
      CoCreateInstance(CLSID_CMSH264DecoderMFT, nullptr, CLSCTX_INPROC_SERVER,
                       IID_PPV_ARGS(&transform));
  if (FAILED(hr)) {
    RTC_LOG(LS_WARNING) << "Inbox H264 decoder MFT unavailable: "
                        << livekit_ffi::HResultToString(hr);
    return false;
  }

  return true;
}

}  // namespace

MFVideoDecoderFactory::MFVideoDecoderFactory() {
  // DXVA H264 decode is >= level 4.1 on any hardware that gets this far;
  // advertise 5.1 like the NVDEC factory. Both packetization modes are
  // supported (the depacketized Annex-B stream looks the same to the MFT).
  for (const char* packetization_mode : {"1", "0"}) {
    supported_formats_.push_back(
        CreateH264Format(webrtc::H264Profile::kProfileConstrainedBaseline,
                         webrtc::H264Level::kLevel5_1, packetization_mode));
    supported_formats_.push_back(
        CreateH264Format(webrtc::H264Profile::kProfileBaseline,
                         webrtc::H264Level::kLevel5_1, packetization_mode));
    supported_formats_.push_back(
        CreateH264Format(webrtc::H264Profile::kProfileMain,
                         webrtc::H264Level::kLevel5_1, packetization_mode));
    supported_formats_.push_back(
        CreateH264Format(webrtc::H264Profile::kProfileHigh,
                         webrtc::H264Level::kLevel5_1, packetization_mode));
  }
}

MFVideoDecoderFactory::~MFVideoDecoderFactory() {}

bool MFVideoDecoderFactory::IsSupported() {
  if (livekit_ffi::IsMfDisabledByEnv()) {
    return false;
  }
  static const bool supported = [] {
    if (!ProbeDecodeSupport()) {
      return false;
    }
    RTC_LOG(LS_INFO) << "MediaFoundation H264 decoder is available.";
    return true;
  }();
  return supported;
}

std::unique_ptr<VideoDecoder> MFVideoDecoderFactory::Create(
    const Environment& env,
    const SdpVideoFormat& format) {
  for (const auto& supported_format : supported_formats_) {
    if (format.IsSameCodec(supported_format)) {
      if (format.name == "H264") {
        RTC_LOG(LS_INFO) << "Using MediaFoundation decoder for H264";
        return std::make_unique<MFH264DecoderImpl>();
      }
    }
  }
  return nullptr;
}

std::vector<SdpVideoFormat> MFVideoDecoderFactory::GetSupportedFormats()
    const {
  return supported_formats_;
}

}  // namespace webrtc
