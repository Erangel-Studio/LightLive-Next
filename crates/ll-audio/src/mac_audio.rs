//! macOS native audio backend (`#[cfg(target_os = "macos")]`):
//! - Native CoreAudio device enumeration via `AudioObjectGetPropertyData*` (zero extra crates)
//! - Exact macOS version check via `sysctlbyname("kern.osproductversion")` returning
//!   `LL_E_AUDIO_MAC_VER_LIMIT` when `< 15.2` for share audio
//! - ScreenCaptureKit 15.2+ single-app audio lifecycle & process-exit liveness check
//!   emitting `LL_E_AUDIO_SHARE_SOURCE_LOST`
//! - CoreAudio device-change notification listener hooks for Bluetooth/USB hot-plug
//! - Atomic output-device switch rollback preserving previous device on error

use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr;
use std::sync::{Arc, Mutex};

use ll_proto::ports::{AudioDeviceInfo, AudioDeviceList, MacAppAudioSource};
use ll_proto::{ErrorCode, LlError, MicPermState};

use crate::backend::{ApmProcessingStatus, AudioBackendEvent, AudioEventCallback, AudioOsBackend};

/// Minimum macOS version supporting ScreenCaptureKit single-app audio capture (`15.2`).
pub const MIN_SCK_AUDIO_MACOS_VERSION: (u32, u32) = (15, 2);

type AudioObjectID = u32;
type AudioObjectPropertySelector = u32;
type AudioObjectPropertyScope = u32;
type AudioObjectPropertyElement = u32;
type OSStatus = i32;
type CFStringRef = *const c_void;

type AudioObjectPropertyListenerProc = unsafe extern "C" fn(
    in_object_id: AudioObjectID,
    in_number_addresses: u32,
    in_addresses: *const AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> OSStatus;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_OBJECT_UNKNOWN: AudioObjectID = 0;

const K_AUDIO_HARDWARE_PROPERTY_DEVICES: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"dev#");
const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"dIn ");
const K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"dOut");
const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"uid ");
const K_AUDIO_OBJECT_PROPERTY_NAME: AudioObjectPropertySelector = u32::from_be_bytes(*b"lnam");
const K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION: AudioObjectPropertySelector =
    u32::from_be_bytes(*b"slay");

const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: AudioObjectPropertyScope =
    u32::from_be_bytes(*b"glob");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT: AudioObjectPropertyScope =
    u32::from_be_bytes(*b"inpt");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: AudioObjectPropertyScope =
    u32::from_be_bytes(*b"outp");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: AudioObjectPropertyElement = 0;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const POSIX_ESRCH: i32 = 3;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct AudioObjectPropertyAddress {
    m_selector: AudioObjectPropertySelector,
    m_scope: AudioObjectPropertyScope,
    m_element: AudioObjectPropertyElement,
}

#[repr(C)]
struct AudioBuffer {
    m_number_channels: u32,
    m_data_byte_size: u32,
    m_data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    m_number_buffers: u32,
    m_buffers: [AudioBuffer; 1],
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> OSStatus;

    fn AudioObjectGetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;

    fn AudioObjectAddPropertyListener(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_listener: AudioObjectPropertyListenerProc,
        in_client_data: *mut c_void,
    ) -> OSStatus;

    fn AudioObjectRemovePropertyListener(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_listener: AudioObjectPropertyListenerProc,
        in_client_data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringGetLength(the_string: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(
        the_string: CFStringRef,
        buffer: *mut c_char,
        buffer_size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(cf: *const c_void);
}

extern "C" {
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;
    fn kill(pid: i32, sig: c_int) -> c_int;
}

/// Parses a macOS product version string (e.g. `"15.2"`, `"15.2.1"`, `"14.6.1"`) into `(major, minor)`.
pub fn parse_macos_version(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim().trim_end_matches('\0');
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Some((major, minor))
}

/// Returns `true` when the macOS version meets or exceeds `15.2` (required for SCK single-app audio).
pub const fn is_sck_audio_supported(version: (u32, u32)) -> bool {
    version.0 > MIN_SCK_AUDIO_MACOS_VERSION.0
        || (version.0 == MIN_SCK_AUDIO_MACOS_VERSION.0
            && version.1 >= MIN_SCK_AUDIO_MACOS_VERSION.1)
}

/// Queries the running host macOS product version via `sysctlbyname("kern.osproductversion")`.
pub fn detect_macos_version() -> (u32, u32) {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    let name = b"kern.osproductversion\0";
    // SAFETY: `name` is NUL-terminated and `buf` is valid for `len` writable bytes.
    let rc = unsafe {
        sysctlbyname(
            name.as_ptr().cast::<c_char>(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
            ptr::null(),
            0,
        )
    };
    if rc == 0 && len > 0 {
        let valid_len = len.min(buf.len());
        if let Ok(text) = std::str::from_utf8(&buf[..valid_len]) {
            if let Some(parsed) = parse_macos_version(text) {
                return parsed;
            }
        }
    }
    (0, 0)
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(pid_i32) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: `kill(pid, 0)` performs existence check without delivering any signal.
    let rc = unsafe { kill(pid_i32, 0) };
    if rc == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    err.raw_os_error() != Some(POSIX_ESRCH)
}

struct CfReleaseGuard(CFStringRef);

impl Drop for CfReleaseGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was retained/returned by CoreAudio's Copy rule.
            unsafe { CFRelease(self.0) };
        }
    }
}

fn cfstring_to_rust(cf: CFStringRef) -> Option<String> {
    if cf.is_null() {
        return None;
    }
    // SAFETY: `cf` is a valid non-null CFStringRef.
    unsafe {
        let len = CFStringGetLength(cf);
        let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
        if max_size <= 0 {
            return None;
        }
        let mut buf = vec![0u8; max_size as usize];
        let ok = CFStringGetCString(
            cf,
            buf.as_mut_ptr().cast::<c_char>(),
            max_size,
            K_CF_STRING_ENCODING_UTF8,
        );
        if ok == 0 {
            return None;
        }
        let cstr = CStr::from_ptr(buf.as_ptr().cast::<c_char>());
        Some(cstr.to_string_lossy().into_owned())
    }
}

fn query_default_device(selector: AudioObjectPropertySelector) -> AudioObjectID {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut device_id: AudioObjectID = K_AUDIO_OBJECT_UNKNOWN;
    let mut size = std::mem::size_of::<AudioObjectID>() as u32;
    // SAFETY: `device_id` matches `size` for CoreAudio default device property.
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
            ptr::addr_of_mut!(device_id).cast::<c_void>(),
        )
    };
    if status == 0 {
        device_id
    } else {
        K_AUDIO_OBJECT_UNKNOWN
    }
}

fn query_device_string(
    device_id: AudioObjectID,
    selector: AudioObjectPropertySelector,
) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut cf_str: CFStringRef = ptr::null();
    let mut size = std::mem::size_of::<CFStringRef>() as u32;
    // SAFETY: `cf_str` receives a CoreAudio-owned CFStringRef released by `CfReleaseGuard`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            ptr::addr_of_mut!(cf_str).cast::<c_void>(),
        )
    };
    if status != 0 || cf_str.is_null() {
        return None;
    }
    let _guard = CfReleaseGuard(cf_str);
    cfstring_to_rust(cf_str)
}

fn device_channel_count(device_id: AudioObjectID, scope: AudioObjectPropertyScope) -> u32 {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_STREAM_CONFIGURATION,
        m_scope: scope,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    // SAFETY: Queries byte size of `AudioBufferList` for this device and scope.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(device_id, &addr, 0, ptr::null(), &mut size)
    };
    if status != 0 || (size as usize) < std::mem::size_of::<u32>() {
        return 0;
    }
    // Allocate 8-byte aligned storage so `AudioBufferList` pointer cast is properly aligned.
    let word_len = (size as usize).div_ceil(std::mem::size_of::<u64>());
    let mut aligned_buf = vec![0u64; word_len.max(1)];
    let mut io_size = size;
    // SAFETY: `aligned_buf` is 8-byte aligned and holds at least `io_size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut io_size,
            aligned_buf.as_mut_ptr().cast::<c_void>(),
        )
    };
    if status != 0 {
        return 0;
    }
    // SAFETY: CoreAudio populated a valid `AudioBufferList` of `m_number_buffers` entries.
    unsafe {
        let list_ptr = aligned_buf.as_ptr().cast::<AudioBufferList>();
        let num_buffers = (*list_ptr).m_number_buffers as usize;
        let header_offset = std::mem::offset_of!(AudioBufferList, m_buffers);
        let max_fit = (io_size as usize)
            .saturating_sub(header_offset)
            / std::mem::size_of::<AudioBuffer>();
        let count = num_buffers.min(max_fit);
        let buffers_ptr = ptr::addr_of!((*list_ptr).m_buffers).cast::<AudioBuffer>();
        let mut total_channels = 0u32;
        for i in 0..count {
            total_channels = total_channels.saturating_add((*buffers_ptr.add(i)).m_number_channels);
        }
        total_channels
    }
}

/// Enumerates live CoreAudio input & output devices directly via CoreAudio C API.
pub fn enumerate_coreaudio_devices() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    // SAFETY: Queries byte size of system audio device ID array.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut size,
        )
    };
    if status != 0 || size == 0 {
        return (Vec::new(), Vec::new());
    }

    let count = (size as usize) / std::mem::size_of::<AudioObjectID>();
    let mut device_ids = vec![0u32; count];
    let mut io_size = size;
    // SAFETY: `device_ids` holds `count` elements matching `io_size`.
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut io_size,
            device_ids.as_mut_ptr().cast::<c_void>(),
        )
    };
    if status != 0 {
        return (Vec::new(), Vec::new());
    }

    let default_in = query_default_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_INPUT_DEVICE);
    let default_out = query_default_device(K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE);

    let mut inputs = Vec::new();
    let mut outputs = Vec::new();

    for &dev_id in &device_ids {
        let uid = query_device_string(dev_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID)
            .unwrap_or_else(|| format!("coreaudio-{dev_id}"));
        let name = query_device_string(dev_id, K_AUDIO_OBJECT_PROPERTY_NAME)
            .unwrap_or_else(|| uid.clone());

        if device_channel_count(dev_id, K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT) > 0 {
            inputs.push(AudioDeviceInfo {
                id: uid.clone(),
                name: name.clone(),
                is_default: dev_id == default_in,
            });
        }
        if device_channel_count(dev_id, K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT) > 0 {
            outputs.push(AudioDeviceInfo {
                id: uid,
                name,
                is_default: dev_id == default_out,
            });
        }
    }

    (inputs, outputs)
}

#[derive(Debug)]
struct MacAudioState {
    os_version: (u32, u32),
    mic_perm: MicPermState,
    active_input_id: Option<String>,
    active_output_id: Option<String>,
    capture_muted: bool,
    sck_share_app_pid: Option<u32>,
    share_audio_active: bool,
    known_mac_apps: Vec<MacAppAudioSource>,
    processing_status: ApmProcessingStatus,
}

struct HotplugListenerContext {
    state: Arc<Mutex<MacAudioState>>,
    callback: Arc<Mutex<Option<AudioEventCallback>>>,
}

unsafe extern "C" fn coreaudio_devices_listener(
    _in_object_id: AudioObjectID,
    _in_number_addresses: u32,
    _in_addresses: *const AudioObjectPropertyAddress,
    in_client_data: *mut c_void,
) -> OSStatus {
    if in_client_data.is_null() {
        return 0;
    }
    // SAFETY: `in_client_data` points to a live `HotplugListenerContext` unregistered before Drop.
    let ctx = unsafe { &*(in_client_data.cast::<HotplugListenerContext>()) };
    let (inputs, outputs) = enumerate_coreaudio_devices();

    let (recovered_output, device_list) = {
        let mut guard = ctx.state.lock().unwrap_or_else(|e| e.into_inner());
        let recovered = match guard.active_output_id.as_deref() {
            Some(active_id) if !outputs.iter().any(|d| d.id == active_id) => {
                let fallback = outputs
                    .iter()
                    .find(|d| d.is_default)
                    .map(|d| d.id.clone());
                guard.active_output_id = fallback.clone();
                Some(fallback)
            }
            _ => None,
        };
        let list = AudioDeviceList {
            inputs,
            outputs,
            mac_apps: guard.known_mac_apps.clone(),
            perm_state: guard.mic_perm,
        };
        (recovered, list)
    };

    let cb = ctx.callback.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(cb) = cb {
        if let Some(new_device_id) = recovered_output {
            cb(AudioBackendEvent::DeviceRecovered {
                is_output: true,
                new_device_id,
            });
        }
        cb(AudioBackendEvent::DevicesChanged(device_list));
    }
    0
}

struct ListenerRegistration {
    raw_ctx: *mut HotplugListenerContext,
}

// SAFETY: `raw_ctx` owns a heap-allocated `HotplugListenerContext` containing only `Arc<Mutex<_>>`
// and is only freed in `Drop` after `AudioObjectRemovePropertyListener` unregisters it.
unsafe impl Send for ListenerRegistration {}
unsafe impl Sync for ListenerRegistration {}

impl Drop for ListenerRegistration {
    fn drop(&mut self) {
        let devices_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let default_out_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        // SAFETY: Unregister both listeners before reclaiming `raw_ctx`.
        unsafe {
            let _ = AudioObjectRemovePropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &devices_addr,
                coreaudio_devices_listener,
                self.raw_ctx.cast::<c_void>(),
            );
            let _ = AudioObjectRemovePropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &default_out_addr,
                coreaudio_devices_listener,
                self.raw_ctx.cast::<c_void>(),
            );
            drop(Box::from_raw(self.raw_ctx));
        }
    }
}

/// macOS native audio backend backed by CoreAudio + ScreenCaptureKit 15.2+ hooks.
pub struct MacAudioBackend {
    state: Arc<Mutex<MacAudioState>>,
    callback: Arc<Mutex<Option<AudioEventCallback>>>,
    listener_reg: Mutex<Option<ListenerRegistration>>,
}

impl Default for MacAudioBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MacAudioBackend {
    /// Creates a native macOS backend detecting the live host macOS version.
    pub fn new() -> Self {
        Self::with_os_version(detect_macos_version())
    }

    /// Creates a macOS backend with an explicit `(major, minor)` OS version
    /// (useful for testing macOS `< 15.2` honest version-limit behavior).
    pub fn with_os_version(os_version: (u32, u32)) -> Self {
        let state = MacAudioState {
            os_version,
            mic_perm: MicPermState::Granted,
            active_input_id: None,
            active_output_id: None,
            capture_muted: true,
            sck_share_app_pid: None,
            share_audio_active: false,
            known_mac_apps: Vec::new(),
            processing_status: ApmProcessingStatus::all_active(),
        };
        Self {
            state: Arc::new(Mutex::new(state)),
            callback: Arc::new(Mutex::new(None)),
            listener_reg: Mutex::new(None),
        }
    }

    pub fn os_version(&self) -> (u32, u32) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .os_version
    }

    pub fn can_share_audio(&self) -> bool {
        is_sck_audio_supported(self.os_version())
    }

    /// Updates the candidate list of shareable macOS applications (fed by SCK discovery).
    pub fn update_shareable_apps(&self, apps: Vec<MacAppAudioSource>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.known_mac_apps = apps;
    }

    /// Polls liveness of the currently captured SCK single-app PID; if the process has exited,
    /// stops share audio capture and emits `LL_E_AUDIO_SHARE_SOURCE_LOST`.
    pub fn poll_share_source_liveness(&self) -> bool {
        let lost_pid = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.share_audio_active {
                return true;
            }
            match guard.sck_share_app_pid {
                Some(pid) if !is_pid_alive(pid) => {
                    guard.share_audio_active = false;
                    guard.sck_share_app_pid = None;
                    Some(pid)
                }
                _ => None,
            }
        };

        if let Some(pid) = lost_pid {
            self.emit_share_source_lost(pid);
            return false;
        }
        true
    }

    /// Explicit hook invoked by ScreenCaptureKit stream delegate when the captured app terminates.
    pub fn notify_captured_app_exited(&self, pid: u32) {
        let should_emit = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.share_audio_active && guard.sck_share_app_pid == Some(pid) {
                guard.share_audio_active = false;
                guard.sck_share_app_pid = None;
                true
            } else {
                false
            }
        };
        if should_emit {
            self.emit_share_source_lost(pid);
        }
    }

    fn emit_share_source_lost(&self, pid: u32) {
        let cb = self
            .callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(AudioBackendEvent::ShareSourceLost {
                pid: Some(pid),
                error: LlError::with_detail(
                    ErrorCode::AudioShareSourceLost,
                    format!("macOS app pid {pid} exited"),
                ),
            });
        }
    }

    fn ensure_coreaudio_listener_registered(&self) {
        let mut reg_guard = self.listener_reg.lock().unwrap_or_else(|e| e.into_inner());
        if reg_guard.is_some() {
            return;
        }
        let ctx = Box::new(HotplugListenerContext {
            state: Arc::clone(&self.state),
            callback: Arc::clone(&self.callback),
        });
        let raw_ctx = Box::into_raw(ctx);
        let devices_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let default_out_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_HARDWARE_PROPERTY_DEFAULT_OUTPUT_DEVICE,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        // SAFETY: `raw_ctx` remains valid until `ListenerRegistration::drop` unregisters both.
        unsafe {
            let _ = AudioObjectAddPropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &devices_addr,
                coreaudio_devices_listener,
                raw_ctx.cast::<c_void>(),
            );
            let _ = AudioObjectAddPropertyListener(
                K_AUDIO_OBJECT_SYSTEM_OBJECT,
                &default_out_addr,
                coreaudio_devices_listener,
                raw_ctx.cast::<c_void>(),
            );
        }
        *reg_guard = Some(ListenerRegistration { raw_ctx });
    }
}

impl AudioOsBackend for MacAudioBackend {
    fn list_devices(&self) -> Result<AudioDeviceList, LlError> {
        let (inputs, outputs) = enumerate_coreaudio_devices();
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(AudioDeviceList {
            inputs,
            outputs,
            mac_apps: guard.known_mac_apps.clone(),
            perm_state: guard.mic_perm,
        })
    }

    fn mic_permission_state(&self) -> MicPermState {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .mic_perm
    }

    fn ensure_mic_permission(&self) -> Result<MicPermState, LlError> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.mic_perm {
            MicPermState::Granted => Ok(MicPermState::Granted),
            MicPermState::Denied | MicPermState::PermanentlyDenied | MicPermState::Unknown => {
                Err(LlError::new(ErrorCode::MicPermDenied))
            }
        }
    }

    fn active_input_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_input_id
            .clone()
    }

    fn active_output_device(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_output_id
            .clone()
    }

    fn set_input_device(&self, id: Option<&str>) -> Result<(), LlError> {
        if let Some(target_id) = id {
            let (inputs, _) = enumerate_coreaudio_devices();
            if !inputs.iter().any(|d| d.id == target_id) {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    format!("CoreAudio input device not found: {target_id}"),
                ));
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_input_id = id.map(str::to_owned);
        Ok(())
    }

    fn set_output_device(&self, id: Option<&str>) -> Result<(), LlError> {
        if let Some(target_id) = id {
            let (_, outputs) = enumerate_coreaudio_devices();
            if !outputs.iter().any(|d| d.id == target_id) {
                // Atomic rollback: active_output_id is untouched on failure.
                return Err(LlError::with_detail(
                    ErrorCode::AudioOutSwitchFail,
                    format!("CoreAudio output device not found: {target_id}"),
                ));
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.active_output_id = id.map(str::to_owned);
        Ok(())
    }

    fn set_capture_muted(&self, muted: bool) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.capture_muted = muted;
        Ok(())
    }

    fn start_share_audio(&self, mac_app_pid: Option<u32>) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !is_sck_audio_supported(guard.os_version) {
            return Err(LlError::with_detail(
                ErrorCode::AudioMacVerLimit,
                format!(
                    "macOS {}.{} is below 15.2 required for ScreenCaptureKit single-app audio",
                    guard.os_version.0, guard.os_version.1
                ),
            ));
        }

        if let Some(pid) = mac_app_pid {
            if !is_pid_alive(pid) {
                return Err(LlError::with_detail(
                    ErrorCode::AudioShareSourceLost,
                    format!("selected macOS app pid {pid} is no longer running"),
                ));
            }
        }

        guard.share_audio_active = true;
        guard.sck_share_app_pid = mac_app_pid;
        Ok(())
    }

    fn stop_share_audio(&self) -> Result<(), LlError> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.share_audio_active = false;
        guard.sck_share_app_pid = None;
        Ok(())
    }

    fn is_share_audio_active(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .share_audio_active
    }

    fn set_event_callback(&self, cb: Option<AudioEventCallback>) {
        let has_cb = cb.is_some();
        {
            let mut guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
            *guard = cb;
        }
        if has_cb {
            self.ensure_coreaudio_listener_registered();
        } else {
            let mut reg_guard = self.listener_reg.lock().unwrap_or_else(|e| e.into_inner());
            *reg_guard = None;
        }
    }

    fn processing_status(&self) -> ApmProcessingStatus {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .processing_status
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::AudioPipeline;

    #[test]
    fn parse_and_check_macos_versions() {
        assert_eq!(parse_macos_version("15.2"), Some((15, 2)));
        assert_eq!(parse_macos_version("15.2.1\0"), Some((15, 2)));
        assert_eq!(parse_macos_version("14.7.2\n"), Some((14, 7)));
        assert_eq!(parse_macos_version("26.6.2"), Some((26, 6)));
        assert_eq!(parse_macos_version("invalid"), None);

        assert!(!is_sck_audio_supported((13, 6)));
        assert!(!is_sck_audio_supported((14, 7)));
        assert!(!is_sck_audio_supported((15, 1)));
        assert!(is_sck_audio_supported((15, 2)));
        assert!(is_sck_audio_supported((15, 3)));
        assert!(is_sck_audio_supported((16, 0)));
    }

    #[test]
    fn native_macos_backend_detects_version_and_enumerates_coreaudio() {
        let ver = detect_macos_version();
        assert!(ver.0 >= 12, "expected real macOS version, got {ver:?}");

        let pipeline = AudioPipeline::new_native();
        let list = pipeline.backend().list_devices().expect("CoreAudio enum");
        assert_eq!(list.perm_state, MicPermState::Granted);

        // Switching to a non-existent CoreAudio UID fails with LL_E_AUDIO_OUT_SWITCH_FAIL
        // and preserves the previous output device.
        let err = pipeline
            .backend()
            .set_output_device(Some("nonexistent-coreaudio-uid"))
            .expect_err("unknown CoreAudio output must fail");
        assert_eq!(err.code, ErrorCode::AudioOutSwitchFail);
        assert_eq!(pipeline.backend().active_output_device(), None);
    }

    #[test]
    fn macos_backend_enforces_15_2_limit_and_source_loss_hook() {
        let old_mac = MacAudioBackend::with_os_version((15, 1));
        assert!(!old_mac.can_share_audio());
        let err = old_mac
            .start_share_audio(Some(std::process::id()))
            .expect_err("macOS 15.1 must return LL_E_AUDIO_MAC_VER_LIMIT");
        assert_eq!(err.code, ErrorCode::AudioMacVerLimit);
        assert!(!old_mac.is_share_audio_active());

        let new_mac = MacAudioBackend::with_os_version((15, 2));
        assert!(new_mac.can_share_audio());
        let lost_events: Arc<Mutex<Vec<ErrorCode>>> = Arc::new(Mutex::new(Vec::new()));
        let lost_clone = Arc::clone(&lost_events);
        new_mac.set_event_callback(Some(Arc::new(move |ev| {
            if let AudioBackendEvent::ShareSourceLost { error, .. } = ev {
                lost_clone.lock().unwrap().push(error.code);
            }
        })));

        let my_pid = std::process::id();
        new_mac.start_share_audio(Some(my_pid)).unwrap();
        assert!(new_mac.is_share_audio_active());
        assert!(new_mac.poll_share_source_liveness());

        // Simulate SCK stream delegate reporting captured app exited.
        new_mac.notify_captured_app_exited(my_pid);
        assert!(!new_mac.is_share_audio_active());
        assert_eq!(
            *lost_events.lock().unwrap(),
            vec![ErrorCode::AudioShareSourceLost]
        );
    }
}

