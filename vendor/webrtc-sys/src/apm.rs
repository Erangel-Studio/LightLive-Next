// Copyright 2025 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::impl_thread_safety;

#[cxx::bridge(namespace = "livekit_ffi")]
pub mod ffi {
    // NaN / negative delay indicate an unavailable native statistic. The safe
    // consumer must convert these sentinels to optional values before JSON.
    #[derive(Debug, Clone, Copy)]
    struct EchoStatistics {
        return_loss_enhancement_db: f64,
        delay_ms: i32,
        return_loss_db: f64,
    }

    unsafe extern "C++" {
        include!("livekit/apm.h");

        type AudioProcessingModule;

        unsafe fn process_stream(
            self: Pin<&mut AudioProcessingModule>,
            src: *const i16,
            src_len: usize,
            dst: *mut i16,
            dst_len: usize,
            sample_rate: i32,
            num_channels: i32,
        ) -> i32;

        unsafe fn process_reverse_stream(
            self: Pin<&mut AudioProcessingModule>,
            src: *const i16,
            src_len: usize,
            dst: *mut i16,
            dst_len: usize,
            sample_rate: i32,
            num_channels: i32,
        ) -> i32;

        fn set_stream_delay_ms(self: Pin<&mut AudioProcessingModule>, delay: i32) -> i32;

        fn echo_statistics(self: Pin<&mut AudioProcessingModule>) -> EchoStatistics;

        fn create_apm(
            echo_canceller_enabled: bool,
            gain_controller_enabled: bool,
            high_pass_filter_enabled: bool,
            noise_suppression_enabled: bool,
        ) -> UniquePtr<AudioProcessingModule>;
    }
}

impl_thread_safety!(ffi::AudioProcessingModule, Send + Sync);

/// Safe, fixed-format adapter for the application's 48kHz mono 10ms native
/// pipeline. Keep CXX raw pointer handling at the bridge boundary.
pub struct MonoVoiceApm {
    inner: cxx::UniquePtr<ffi::AudioProcessingModule>,
}

impl MonoVoiceApm {
    pub fn new(echo: bool, gain: bool, noise: bool) -> Self {
        Self {
            inner: ffi::create_apm(echo, gain, true, noise),
        }
    }

    pub fn process_capture(&mut self, frame: &mut [i16; 480]) -> bool {
        let ptr = frame.as_mut_ptr();
        // SAFETY: pointers alias exactly one in-place 480-sample frame; the
        // native API supports in-place processing and does not retain them.
        unsafe {
            self.inner
                .pin_mut()
                .process_stream(ptr, 480, ptr, 480, 48_000, 1)
                == 0
        }
    }

    pub fn process_render(&mut self, frame: &mut [i16; 480]) -> bool {
        let ptr = frame.as_mut_ptr();
        // SAFETY: as above; reverse processing is on a disposable PCM copy.
        unsafe {
            self.inner
                .pin_mut()
                .process_reverse_stream(ptr, 480, ptr, 480, 48_000, 1)
                == 0
        }
    }

    pub fn set_stream_delay_ms(&mut self, delay: i32) -> bool {
        self.inner.pin_mut().set_stream_delay_ms(delay) == 0
    }

    pub fn echo_statistics(&mut self) -> ffi::EchoStatistics {
        self.inner.pin_mut().echo_statistics()
    }
}
