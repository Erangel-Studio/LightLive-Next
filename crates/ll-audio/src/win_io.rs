//! Low-latency Windows 48 kHz mono 16-bit PCM microphone capture & speaker playback
//! using standard `winmm` (`waveIn` / `waveOut`) APIs with zero extra crate dependencies.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ll_proto::ports::AudioDeviceInfo;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_MAPPER: u32 = u32::MAX;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const WHDR_DONE: u32 = 0x0000_0001;
const MMSYSERR_NOERROR: u32 = 0;
const WAIT_TIMEOUT_MS: u32 = 100;
const WAIT_FAILED: u32 = u32::MAX;
const TIME_SAMPLES: u32 = 0x0002;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 1;
pub const AUDIO_FRAME_SAMPLES: usize = 480; // 10ms @ 48kHz mono
const CAPTURE_BUFFER_COUNT: usize = 6;
// The hardware completion event, not the incoming packet or mixer timer,
// replenishes this small queue. A separate bounded handoff absorbs drift.
// Keep enough bounded slack for a short scheduler/network burst without
// allowing unbounded live-audio latency. Older values (3/4) caused frequent
// device starvation when the UI or WebRTC worker was briefly descheduled.
const PLAYBACK_BUFFER_COUNT: usize = 6;
// Keep enough bounded slack for a short scheduler/CPU burst. The waveOut
// device already has up to 60 ms queued, so a 40 ms wall-clock age rejected
// frames that were still valid on the device timeline and replaced them with
// silence. 120 ms remains bounded while preventing that false-stale path.
const PLAYBACK_HANDOFF_CAPACITY: usize = 16;
const MAX_PLAYBACK_FRAME_AGE: Duration = Duration::from_millis(120);
const PLAYBACK_WAIT_MS: u32 = 10;

type Hwavein = *mut c_void;
type Hwaveout = *mut c_void;
type Handle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

// MMTIME has a UINT discriminator and a union whose largest member (SMPTE)
// is eight bytes; TIME_SAMPLES occupies the first DWORD.
#[repr(C)]
struct MmTime {
    w_type: u32,
    value: [u32; 2],
}

#[repr(C)]
struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[repr(C)]
struct WaveInCapsW {
    w_mid: u16,
    w_pid: u16,
    v_driver_version: u32,
    sz_pname: [u16; 32],
    dw_formats: u32,
    w_channels: u16,
    w_reserved1: u16,
}

#[repr(C)]
struct WaveOutCapsW {
    w_mid: u16,
    w_pid: u16,
    v_driver_version: u32,
    sz_pname: [u16; 32],
    dw_formats: u32,
    w_channels: u16,
    w_reserved1: u16,
    dw_support: u32,
}

#[link(name = "winmm")]
extern "system" {
    fn waveInGetNumDevs() -> u32;
    fn waveInGetDevCapsW(u_device_id: usize, pwic: *mut WaveInCapsW, cbwic: u32) -> u32;
    fn waveInOpen(
        phwi: *mut Hwavein,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveInPrepareHeader(hwi: Hwavein, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveInUnprepareHeader(hwi: Hwavein, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveInAddBuffer(hwi: Hwavein, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveInStart(hwi: Hwavein) -> u32;
    fn waveInStop(hwi: Hwavein) -> u32;
    fn waveInReset(hwi: Hwavein) -> u32;
    fn waveInClose(hwi: Hwavein) -> u32;

    fn waveOutGetNumDevs() -> u32;
    fn waveOutGetDevCapsW(u_device_id: usize, pwoc: *mut WaveOutCapsW, cbwoc: u32) -> u32;
    fn waveOutOpen(
        phwo: *mut Hwaveout,
        u_device_id: u32,
        pwfx: *const WaveFormatEx,
        dw_callback: usize,
        dw_instance: usize,
        fdw_open: u32,
    ) -> u32;
    fn waveOutPrepareHeader(hwo: Hwaveout, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutUnprepareHeader(hwo: Hwaveout, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: Hwaveout, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutGetPosition(hwo: Hwaveout, time: *mut MmTime, size: u32) -> u32;
    fn waveOutReset(hwo: Hwaveout) -> u32;
    fn waveOutClose(hwo: Hwaveout) -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        lp_event_attributes: *mut c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> Handle;
    fn SetEvent(h_event: Handle) -> i32;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
    fn CloseHandle(h_object: Handle) -> i32;
}

// Windows Multimedia Class Scheduler Service.  The speaker worker is a
// real-time audio producer and must not lose its 10 ms wakeups when the UI or
// video encoder consumes all ordinary thread time.  The Pro Audio profile is
// the supported way to request this scheduling class; it is reverted before
// the worker exits.
const AVRT_PRIORITY_HIGH: u32 = 2;
#[link(name = "avrt")]
extern "system" {
    fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> Handle;
    fn AvSetMmThreadPriority(task_handle: Handle, priority: u32) -> i32;
    fn AvRevertMmThreadCharacteristics(task_handle: Handle) -> i32;
}

fn enter_pro_audio_thread() -> Option<Handle> {
    let task: Vec<u16> = "Pro Audio".encode_utf16().chain(std::iter::once(0)).collect();
    let mut index = 0u32;
    let handle = unsafe { AvSetMmThreadCharacteristicsW(task.as_ptr(), &mut index) };
    if handle.is_null() {
        eprintln!("[LightLive] Windows speaker MMCSS Pro Audio registration failed");
        return None;
    }
    if unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) } == 0 {
        eprintln!("[LightLive] Windows speaker MMCSS priority elevation failed");
    }
    Some(handle)
}

/// Always attempt every prepared header exactly once per cleanup pass:
/// a short-circuiting `all` would leave subsequent driver-owned headers
/// untouched. Native error codes are logged without PCM/user data.
fn all_headers_unprepared(kind: &str, results: impl IntoIterator<Item = u32>) -> bool {
    let mut all_released = true;
    for result in results {
        if result != MMSYSERR_NOERROR {
            eprintln!("[LightLive] Windows {kind} cleanup unprepare failed: code {result}");
            all_released = false;
        }
    }
    all_released
}

fn native_ownership_released(headers_released: bool, close_result: u32) -> bool {
    headers_released && close_result == MMSYSERR_NOERROR
}

/// Must be called after stopping/resetting and attempting all unprepares and
/// close. If ownership is uncertain, deliberately retain the allocations and
/// callback event for the process lifetime: freeing them could let the driver
/// access released PCM or signal a recycled handle.
unsafe fn finish_wave_cleanup(
    kind: &str,
    event: Handle,
    headers: Vec<WaveHdr>,
    buffers: Vec<Vec<i16>>,
    released: bool,
    close_result: u32,
) {
    if !native_ownership_released(released, close_result) {
        eprintln!(
            "[LightLive] Windows {kind} cleanup retained native buffers/event: headersReleased={released}, closeCode={close_result}"
        );
        std::mem::forget(headers);
        std::mem::forget(buffers);
        return;
    }
    if CloseHandle(event) == 0 {
        eprintln!("[LightLive] Windows {kind} cleanup event close failed");
    }
}

unsafe fn cleanup_wave_in(
    hwi: Hwavein,
    event: Handle,
    mut headers: Vec<WaveHdr>,
    buffers: Vec<Vec<i16>>,
    prepared: usize,
) {
    let stop = waveInStop(hwi);
    if stop != MMSYSERR_NOERROR {
        eprintln!("[LightLive] Windows microphone cleanup stop failed: code {stop}");
    }
    let reset = waveInReset(hwi);
    if reset != MMSYSERR_NOERROR {
        eprintln!("[LightLive] Windows microphone cleanup reset failed: code {reset}");
    }
    let size = std::mem::size_of::<WaveHdr>() as u32;
    let released = all_headers_unprepared(
        "microphone",
        headers
            .iter_mut()
            .take(prepared)
            .map(|hdr| waveInUnprepareHeader(hwi, hdr, size)),
    );
    let closed = waveInClose(hwi);
    finish_wave_cleanup("microphone", event, headers, buffers, released, closed);
}

unsafe fn cleanup_wave_out(
    hwo: Hwaveout,
    event: Handle,
    mut headers: Vec<WaveHdr>,
    buffers: Vec<Vec<i16>>,
    prepared: [bool; PLAYBACK_BUFFER_COUNT],
) {
    let reset = waveOutReset(hwo);
    if reset != MMSYSERR_NOERROR {
        eprintln!("[LightLive] Windows speaker cleanup reset failed: code {reset}");
    }
    let size = std::mem::size_of::<WaveHdr>() as u32;
    let released = all_headers_unprepared(
        "speaker",
        headers
            .iter_mut()
            .zip(prepared)
            .filter(|(_, prepared)| *prepared)
            .map(|(hdr, _)| waveOutUnprepareHeader(hwo, hdr, size)),
    );
    let closed = waveOutClose(hwo);
    finish_wave_cleanup("speaker", event, headers, buffers, released, closed);
}

fn pcm_48k_mono_format() -> WaveFormatEx {
    WaveFormatEx {
        w_format_tag: WAVE_FORMAT_PCM,
        n_channels: AUDIO_CHANNELS,
        n_samples_per_sec: AUDIO_SAMPLE_RATE,
        n_avg_bytes_per_sec: AUDIO_SAMPLE_RATE * u32::from(AUDIO_CHANNELS) * 2,
        n_block_align: AUDIO_CHANNELS * 2,
        w_bits_per_sample: 16,
        cb_size: 0,
    }
}

fn decode_utf16_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_owned()
}

fn parse_device_id(id: Option<&str>, prefix: &str, default_id: &str) -> Result<u32, String> {
    match id {
        None => Ok(WAVE_MAPPER),
        Some(id) if id == default_id => Ok(WAVE_MAPPER),
        Some(id) => id
            .strip_prefix(prefix)
            .and_then(|num| num.parse::<u32>().ok())
            .filter(|&n| n != WAVE_MAPPER)
            .ok_or_else(|| "Invalid or stale Windows audio device ID".to_owned()),
    }
}

/// Enumerates real Windows microphone input devices (system default first).
pub fn enumerate_winmm_inputs() -> Vec<AudioDeviceInfo> {
    let mut list = vec![AudioDeviceInfo {
        id: "wasapi-default-capture".to_owned(),
        name: "系统默认麦克风".to_owned(),
        is_default: true,
    }];
    let count = unsafe { waveInGetNumDevs() };
    for idx in 0..count {
        let mut caps = WaveInCapsW {
            w_mid: 0,
            w_pid: 0,
            v_driver_version: 0,
            sz_pname: [0u16; 32],
            dw_formats: 0,
            w_channels: 0,
            w_reserved1: 0,
        };
        let res = unsafe {
            waveInGetDevCapsW(
                idx as usize,
                std::ptr::addr_of_mut!(caps),
                std::mem::size_of::<WaveInCapsW>() as u32,
            )
        };
        if res == MMSYSERR_NOERROR {
            let name = decode_utf16_nul(&caps.sz_pname);
            if !name.is_empty() {
                list.push(AudioDeviceInfo {
                    id: format!("winmm-in-{idx}"),
                    name,
                    is_default: false,
                });
            }
        }
    }
    list
}

/// Enumerates real Windows speaker/headset output devices (system default first).
pub fn enumerate_winmm_outputs() -> Vec<AudioDeviceInfo> {
    let mut list = vec![AudioDeviceInfo {
        id: "wasapi-default-render".to_owned(),
        name: "系统默认扬声器".to_owned(),
        is_default: true,
    }];
    let count = unsafe { waveOutGetNumDevs() };
    for idx in 0..count {
        let mut caps = WaveOutCapsW {
            w_mid: 0,
            w_pid: 0,
            v_driver_version: 0,
            sz_pname: [0u16; 32],
            dw_formats: 0,
            w_channels: 0,
            w_reserved1: 0,
            dw_support: 0,
        };
        let res = unsafe {
            waveOutGetDevCapsW(
                idx as usize,
                std::ptr::addr_of_mut!(caps),
                std::mem::size_of::<WaveOutCapsW>() as u32,
            )
        };
        if res == MMSYSERR_NOERROR {
            let name = decode_utf16_nul(&caps.sz_pname);
            if !name.is_empty() {
                list.push(AudioDeviceInfo {
                    id: format!("winmm-out-{idx}"),
                    name,
                    is_default: false,
                });
            }
        }
    }
    list
}

/// Callback invoked every 10ms with 480 mono 48 kHz `i16` microphone samples.
pub type MicPcmCallback = Arc<dyn Fn(&[i16]) + Send + Sync>;
pub type TimedMicPcmCallback = Arc<dyn Fn(&[i16], Instant) + Send + Sync>;

fn samples_duration(samples: usize) -> Duration {
    Duration::from_nanos(samples as u64 * 1_000_000_000 / u64::from(AUDIO_SAMPLE_RATE))
}

fn recorded_sample_count(bytes: u32) -> Option<usize> {
    let count = bytes as usize / 2;
    ((bytes & 1) == 0 && count <= AUDIO_FRAME_SAMPLES).then_some(count)
}

/// Capture headers are submitted and requeued in a circular FIFO. When the
/// event is coalesced, consume the oldest outstanding header first, including
/// across the end-of-array wrap.
#[derive(Default)]
struct CaptureOrder {
    next: usize,
}

impl CaptureOrder {
    fn take_completed(&mut self, completed: impl FnOnce(usize) -> bool) -> Option<usize> {
        let idx = self.next;
        if !completed(idx) {
            return None;
        }
        self.next = (idx + 1) % CAPTURE_BUFFER_COUNT;
        Some(idx)
    }
}

/// Drivers can report short reads. Preserve valid samples until a full 10ms
/// frame is available, without padding or allocating on the capture thread.
struct CaptureFramer {
    pcm: [i16; AUDIO_FRAME_SAMPLES],
    used: usize,
    last_end: Option<Instant>,
}

impl Default for CaptureFramer {
    fn default() -> Self {
        Self {
            pcm: [0; AUDIO_FRAME_SAMPLES],
            used: 0,
            last_end: None,
        }
    }
}

impl CaptureFramer {
    fn push_recorded(
        &mut self,
        buffer: &[i16],
        bytes: u32,
        header_end: Instant,
        mut on_frame: impl FnMut(&[i16], Instant),
    ) -> Result<(), &'static str> {
        let bytes = bytes as usize;
        if (bytes & 1) != 0 || bytes / 2 > buffer.len() {
            // A malformed report cannot be trusted. Discard the partial frame
            // rather than joining samples across an unknown discontinuity.
            self.used = 0;
            return Err("invalid waveIn capture byte count");
        }
        let mut samples = &buffer[..bytes / 2];
        while !samples.is_empty() {
            let count = samples.len().min(AUDIO_FRAME_SAMPLES - self.used);
            self.pcm[self.used..self.used + count].copy_from_slice(&samples[..count]);
            self.used += count;
            samples = &samples[count..];
            if self.used == AUDIO_FRAME_SAMPLES {
                // If this quantum ends inside a header, its timestamp
                // precedes that of the header by the remaining samples.
                let estimate = header_end
                    .checked_sub(samples_duration(samples.len()))
                    .unwrap_or(header_end);
                let end = self.last_end.map_or(estimate, |last| last.max(estimate));
                self.last_end = Some(end);
                on_frame(&self.pcm, end);
                self.used = 0;
            }
        }
        Ok(())
    }
}

/// Live Windows microphone capture stream (`waveIn`, 48 kHz mono 16-bit 10ms frames).
pub struct WinMicCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WinMicCapture {
    pub fn start(device_id: Option<&str>, on_frame: MicPcmCallback) -> Result<Self, String> {
        Self::start_with_timestamps(device_id, Arc::new(move |pcm, _at| on_frame(pcm)))
    }

    /// The timestamp estimates frame-end host time using the observation of
    /// driver completions and the amount of PCM captured. It is not a hardware
    /// timestamp and does not include physical microphone latency.
    pub fn start_with_timestamps(
        device_id: Option<&str>,
        on_frame: TimedMicPcmCallback,
    ) -> Result<Self, String> {
        let dev_idx = parse_device_id(device_id, "winmm-in-", "wasapi-default-capture")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("ll-win-mic".to_owned())
            .spawn(move || unsafe {
                let event = CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null());
                if event.is_null() {
                    let _ = ready_tx.send(Err("CreateEventW failed for mic".to_owned()));
                    return;
                }
                let fmt = pcm_48k_mono_format();
                let mut hwi: Hwavein = std::ptr::null_mut();
                let open_res = waveInOpen(
                    std::ptr::addr_of_mut!(hwi),
                    dev_idx,
                    std::ptr::addr_of!(fmt),
                    event as usize,
                    0,
                    CALLBACK_EVENT,
                );
                if open_res != MMSYSERR_NOERROR || hwi.is_null() {
                    // Ordinarily failure leaves the handle NULL. If the
                    // driver returned one, don't close its callback event
                    // unless the handle has been released successfully.
                    if hwi.is_null() || waveInClose(hwi) == MMSYSERR_NOERROR {
                        CloseHandle(event);
                    } else {
                        eprintln!("[LightLive] Windows microphone startup retained callback event");
                    }
                    let _ = ready_tx.send(Err(format!("waveInOpen failed: code {open_res}")));
                    return;
                }

                let byte_len = (AUDIO_FRAME_SAMPLES * 2) as u32;
                let mut buffers: Vec<Vec<i16>> = (0..CAPTURE_BUFFER_COUNT)
                    .map(|_| vec![0i16; AUDIO_FRAME_SAMPLES])
                    .collect();
                let mut headers: Vec<WaveHdr> = buffers
                    .iter_mut()
                    .map(|b| WaveHdr {
                        lp_data: b.as_mut_ptr() as *mut u8,
                        dw_buffer_length: byte_len,
                        dw_bytes_recorded: 0,
                        dw_user: 0,
                        dw_flags: 0,
                        dw_loops: 0,
                        lp_next: std::ptr::null_mut(),
                        reserved: 0,
                    })
                    .collect();

                let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
                let mut prepared = 0usize;
                let mut initialization_error = None;
                for hdr in &mut headers {
                    let prep = waveInPrepareHeader(hwi, hdr, hdr_size);
                    if prep != MMSYSERR_NOERROR {
                        initialization_error = Some(prep);
                        break;
                    }
                    prepared += 1;
                    let add = waveInAddBuffer(hwi, hdr, hdr_size);
                    if add != MMSYSERR_NOERROR {
                        initialization_error = Some(add);
                        break;
                    }
                }
                if let Some(error) = initialization_error {
                    cleanup_wave_in(hwi, event, headers, buffers, prepared);
                    let _ = ready_tx.send(Err(format!(
                        "waveInPrepareHeader/AddBuffer failed: code {error}"
                    )));
                    return;
                }

                let start_res = waveInStart(hwi);
                if start_res != MMSYSERR_NOERROR {
                    cleanup_wave_in(hwi, event, headers, buffers, prepared);
                    let _ = ready_tx.send(Err(format!("waveInStart failed: code {start_res}")));
                    return;
                }

                let _ = ready_tx.send(Ok(()));

                let mut order = CaptureOrder::default();
                let mut framer = CaptureFramer::default();
                'capture: while !stop_thread.load(Ordering::Acquire) {
                    if WaitForSingleObject(event, WAIT_TIMEOUT_MS) == WAIT_FAILED {
                        eprintln!("[LightLive] Windows microphone event wait failed");
                        break;
                    }
                    // Snapshot one chronological batch before requeueing
                    // anything. A coalesced wake can contain several captured
                    // quanta that must not all have the same timestamp.
                    let mut batch = [(0usize, 0u32); CAPTURE_BUFFER_COUNT];
                    let mut len = 0;
                    let mut trailing_samples = 0usize;
                    for entry in &mut batch {
                        let Some(idx) = order.take_completed(|idx| {
                            // The driver updates these fields asynchronously.
                            std::ptr::read_volatile(std::ptr::addr_of!(headers[idx].dw_flags))
                                & WHDR_DONE
                                != 0
                        }) else {
                            break;
                        };
                        let bytes = std::ptr::read_volatile(std::ptr::addr_of!(
                            headers[idx].dw_bytes_recorded
                        ));
                        *entry = (idx, bytes);
                        len += 1;
                        trailing_samples += recorded_sample_count(bytes).unwrap_or(0);
                    }
                    let observed = Instant::now();
                    for (idx, bytes) in batch.into_iter().take(len) {
                        if stop_thread.load(Ordering::Acquire) {
                            break 'capture;
                        }
                        trailing_samples -= recorded_sample_count(bytes).unwrap_or(0);
                        let header_end = observed
                            .checked_sub(samples_duration(trailing_samples))
                            .unwrap_or(observed);
                        let hdr = &mut headers[idx];
                        // A Rust callback panic must never bypass the
                        // native stop/reset/unprepare ownership check.
                        let delivered =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                framer.push_recorded(
                                    &buffers[idx],
                                    bytes,
                                    header_end,
                                    on_frame.as_ref(),
                                )
                            }));
                        match delivered {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => eprintln!("[LightLive] Windows microphone: {error}"),
                            Err(_) => {
                                eprintln!("[LightLive] Windows microphone callback panicked");
                                break 'capture;
                            }
                        }
                        hdr.dw_bytes_recorded = 0;
                        let add = waveInAddBuffer(hwi, hdr, hdr_size);
                        if add != MMSYSERR_NOERROR {
                            // Continuing would silently shrink the live
                            // capture ring and invalidate its FIFO order.
                            // The normal stop/reset/unprepare path owns cleanup.
                            eprintln!("[LightLive] Windows microphone requeue failed: code {add}");
                            break 'capture;
                        }
                    }
                }

                stop_thread.store(true, Ordering::Release);
                cleanup_wave_in(hwi, event, headers, buffers, prepared);
            })
            .map_err(|e| format!("spawn mic thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("mic thread exited prematurely".to_owned())
            }
        }
    }
}

impl Drop for WinMicCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

type PlaybackPcm = [i16; AUDIO_FRAME_SAMPLES];

struct TimedPlaybackFrame {
    pcm: PlaybackPcm,
    at: Instant,
}

#[derive(Default)]
struct PlaybackHandoff {
    frames: Mutex<VecDeque<TimedPlaybackFrame>>,
    dropped: AtomicU64,
    contention: AtomicU64,
    stale: AtomicU64,
    underrun_frames: AtomicU64,
}

impl PlaybackHandoff {
    fn push(&self, pcm: PlaybackPcm, at: Instant) {
        // A transient lock collision must not turn into a 10 ms hole in the
        // speaker stream.  The critical section only moves one bounded frame;
        // wait for it rather than dropping fresh PCM and forcing waveOut to
        // insert silence.  Keep the metric so we can still see scheduler
        // pressure in diagnostics.
        let mut frames = match self.frames.try_lock() {
            Ok(frames) => frames,
            Err(std::sync::TryLockError::WouldBlock) => {
                self.contention.fetch_add(1, Ordering::Relaxed);
                self.frames.lock().unwrap_or_else(|e| e.into_inner())
            }
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        };
        // For live voice, discard oldest audio instead of growing latency or
        // dropping fresh input while stale frames remain queued.
        if frames.len() == PLAYBACK_HANDOFF_CAPACITY {
            frames.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        frames.push_back(TimedPlaybackFrame { pcm, at });
    }

    fn pop_fresh(&self, now: Instant) -> Option<PlaybackPcm> {
        let mut frames = self.frames.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(frame) = frames.pop_front() {
            if now.saturating_duration_since(frame.at) <= MAX_PLAYBACK_FRAME_AGE {
                return Some(frame.pcm);
            }
            self.stale.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    fn stats(&self) -> WinPlayoutStats {
        let [dropped, contention, stale] = self.drop_counts();
        let frame_samples = AUDIO_FRAME_SAMPLES as u64;
        WinPlayoutStats {
            underrun_samples: self
                .underrun_frames
                .load(Ordering::Relaxed)
                .saturating_mul(AUDIO_FRAME_SAMPLES as u64),
            overflow_samples: dropped
                .saturating_add(contention)
                .saturating_add(stale)
                .saturating_mul(frame_samples),
            handoff_dropped_samples: dropped.saturating_mul(frame_samples),
            handoff_contention_samples: contention.saturating_mul(frame_samples),
            handoff_stale_samples: stale.saturating_mul(frame_samples),
            // There is no native reference ring: accepted PCM is dispatched
            // synchronously from the playback worker. Drops after dispatch
            // belong to the downstream reference queue.
            reference_drops: 0,
        }
    }

    fn drop_counts(&self) -> [u64; 3] {
        [
            self.dropped.load(Ordering::Relaxed),
            self.contention.load(Ordering::Relaxed),
            self.stale.load(Ordering::Relaxed),
        ]
    }
}

/// TIME_SAMPLES is a 32-bit sample position reset on device open/reset.
/// Wrapping subtraction is valid because our native queue is tightly bounded.
fn queued_device_samples(submitted: u32, played: u32) -> Option<usize> {
    let queued = submitted.wrapping_sub(played) as usize;
    (queued <= PLAYBACK_BUFFER_COUNT * AUDIO_FRAME_SAMPLES).then_some(queued)
}

unsafe fn device_sample_position(hwo: Hwaveout) -> Option<u32> {
    let mut time = MmTime {
        w_type: TIME_SAMPLES,
        value: [0; 2],
    };
    (waveOutGetPosition(hwo, &mut time, std::mem::size_of::<MmTime>() as u32) == MMSYSERR_NOERROR
        && time.w_type == TIME_SAMPLES)
        .then_some(time.value[0])
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WinPlayoutStats {
    pub underrun_samples: u64,
    /// Backwards-compatible total of all handoff drops.
    pub overflow_samples: u64,
    /// Handoff queue was full and the oldest frame was discarded.
    pub handoff_dropped_samples: u64,
    /// Producer could not acquire the handoff lock immediately.
    pub handoff_contention_samples: u64,
    /// Frames exceeded the live playout age and were discarded.
    pub handoff_stale_samples: u64,
    pub reference_drops: u64,
}

/// Live Windows speaker playback stream (`waveOut`, 48 kHz mono 16-bit 10ms frames).
pub struct WinSpeakerPlayback {
    handoff: Arc<PlaybackHandoff>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WinSpeakerPlayback {
    pub fn start(device_id: Option<&str>) -> Result<Self, String> {
        Self::start_inner(device_id, None)
    }
    pub(crate) fn start_with_render_reference(
        device_id: Option<&str>,
        callback: crate::pcm_playout::RenderReferenceCallback,
    ) -> Result<Self, String> {
        Self::start_inner(device_id, Some(callback))
    }
    fn start_inner(
        device_id: Option<&str>,
        mut reference: Option<crate::pcm_playout::RenderReferenceCallback>,
    ) -> Result<Self, String> {
        let dev_idx = parse_device_id(device_id, "winmm-out-", "wasapi-default-render")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handoff = Arc::new(PlaybackHandoff {
            frames: Mutex::new(VecDeque::with_capacity(PLAYBACK_HANDOFF_CAPACITY)),
            ..PlaybackHandoff::default()
        });
        let thread_handoff = Arc::clone(&handoff);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("ll-win-spk".to_owned())
            .spawn(move || {
                unsafe {
                    let mmcss = enter_pro_audio_thread();
                    let event = CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null());
                    if event.is_null() {
                        if let Some(mmcss) = mmcss {
                            AvRevertMmThreadCharacteristics(mmcss);
                        }
                        let _ = ready_tx.send(Err("CreateEventW failed for speaker".to_owned()));
                        return;
                    }
                    let fmt = pcm_48k_mono_format();
                    let mut hwo: Hwaveout = std::ptr::null_mut();
                    let open_res = waveOutOpen(
                        std::ptr::addr_of_mut!(hwo),
                        dev_idx,
                        std::ptr::addr_of!(fmt),
                        event as usize,
                        0,
                        CALLBACK_EVENT,
                    );
                    if open_res != MMSYSERR_NOERROR || hwo.is_null() {
                        if hwo.is_null() || waveOutClose(hwo) == MMSYSERR_NOERROR {
                            CloseHandle(event);
                        } else {
                            eprintln!("[LightLive] Windows speaker startup retained callback event");
                        }
                        if let Some(mmcss) = mmcss {
                            AvRevertMmThreadCharacteristics(mmcss);
                        }
                        let _ = ready_tx.send(Err(format!("waveOutOpen failed: code {open_res}")));
                        return;
                    }

                    let byte_len = (AUDIO_FRAME_SAMPLES * 2) as u32;
                    let mut buffers: Vec<Vec<i16>> = (0..PLAYBACK_BUFFER_COUNT)
                        .map(|_| vec![0i16; AUDIO_FRAME_SAMPLES])
                        .collect();
                    let mut headers: Vec<WaveHdr> = buffers
                        .iter_mut()
                        .map(|b| WaveHdr {
                            lp_data: b.as_mut_ptr() as *mut u8,
                            dw_buffer_length: byte_len,
                            dw_bytes_recorded: 0,
                            dw_user: 0,
                            dw_flags: WHDR_DONE,
                            dw_loops: 0,
                            lp_next: std::ptr::null_mut(),
                            reserved: 0,
                        })
                        .collect();
                    let mut prepared = [false; PLAYBACK_BUFFER_COUNT];
                    let hdr_size = std::mem::size_of::<WaveHdr>() as u32;

                    let mut ready = Some(ready_tx);

                    let mut submitted_samples = 0u32;
                    let mut last_ref_end = None::<Instant>;
                    let mut received_pcm = false;
                    let mut silence_frames = 0u64;
                    let mut device_empty = 0u64;
                    let mut clock_fallback = 0u64;
                    let mut last_report = Instant::now();
                    let mut last_counts = [0u64; 6];
                    'playback: while !stop_thread.load(Ordering::Acquire) {
                        // Snapshot free slots at the device completion event.
                        // A producer can be late, but never block the driver
                        // waiting for the producer: output silence in that case.
                        let free = std::array::from_fn::<_, PLAYBACK_BUFFER_COUNT, _>(|i| {
                            !prepared[i]
                                || std::ptr::read_volatile(std::ptr::addr_of!(headers[i].dw_flags))
                                    & WHDR_DONE
                                    != 0
                        });
                        if received_pcm && free.iter().all(|slot| *slot) {
                            device_empty += 1;
                        }
                        for (i, is_free) in free.into_iter().enumerate() {
                            if !is_free {
                                continue;
                            }
                            if stop_thread.load(Ordering::Acquire) {
                                break 'playback;
                            }
                            if prepared[i] {
                                let result = waveOutUnprepareHeader(hwo, &mut headers[i], hdr_size);
                                if result != MMSYSERR_NOERROR {
                                    eprintln!("[LightLive] Windows speaker unprepare failed: code {result}");
                                    break 'playback;
                                }
                                prepared[i] = false;
                            }

                            let pcm = match thread_handoff.pop_fresh(Instant::now()) {
                                Some(pcm) => {
                                    received_pcm = true;
                                    pcm
                                }
                                None => {
                                    if received_pcm {
                                        silence_frames += 1;
                                        thread_handoff.underrun_frames.fetch_add(1, Ordering::Relaxed);
                                    }
                                    [0; AUDIO_FRAME_SAMPLES]
                                }
                            };
                            buffers[i].copy_from_slice(&pcm);
                            headers[i].lp_data = buffers[i].as_mut_ptr() as *mut u8;
                            headers[i].dw_buffer_length = byte_len;
                            headers[i].dw_flags = 0;

                            let result = waveOutPrepareHeader(hwo, &mut headers[i], hdr_size);
                            if result != MMSYSERR_NOERROR {
                                eprintln!("[LightLive] Windows speaker prepare failed: code {result}");
                                break 'playback;
                            }
                            prepared[i] = true;
                            let result = waveOutWrite(hwo, &mut headers[i], hdr_size);
                            if result != MMSYSERR_NOERROR {
                                eprintln!("[LightLive] Windows speaker write failed: code {result}");
                                break 'playback;
                            }
                            submitted_samples =
                                submitted_samples.wrapping_add(AUDIO_FRAME_SAMPLES as u32);

                            if let Some(callback) = reference.as_mut() {
                                // Estimate end-of-frame host time from the
                                // driver's sample position. This is a queued
                                // device timeline, NOT acoustic speaker delay.
                                let queued = device_sample_position(hwo)
                                    .and_then(|played| queued_device_samples(submitted_samples, played));
                                let now = Instant::now();
                                let estimate = if let Some(queued) = queued {
                                    now + samples_duration(queued)
                                } else {
                                    // Some drivers return another time format.
                                    // Use a conservative header-count estimate
                                    // instead and expose that it was a fallback.
                                    clock_fallback += 1;
                                    let outstanding = (0..PLAYBACK_BUFFER_COUNT)
                                        .filter(|&idx| {
                                            prepared[idx]
                                                && std::ptr::read_volatile(std::ptr::addr_of!(
                                                    headers[idx].dw_flags
                                                )) & WHDR_DONE == 0
                                        })
                                        .count();
                                    now + samples_duration(outstanding * AUDIO_FRAME_SAMPLES)
                                };
                                let end = last_ref_end.map_or(estimate, |last| last.max(estimate));
                                last_ref_end = Some(end);
                                crate::pcm_playout::dispatch_render_reference(callback, &pcm, end);
                            }
                        }

                        if let Some(ready_tx) = ready.take() {
                            // Only advertise live playback after priming the
                            // driver successfully, not merely opening it.
                            let _ = ready_tx.send(Ok(()));
                        }
                        if last_report.elapsed() >= Duration::from_secs(10) {
                            let [overflow, contention, stale] = thread_handoff.drop_counts();
                            let counts = [
                                overflow,
                                contention,
                                stale,
                                silence_frames,
                                device_empty,
                                clock_fallback,
                            ];
                            if counts != last_counts {
                                eprintln!(
                                    "[LightLive] Windows speaker cumulative: handoffOverflow={overflow}, contention={contention}, stale={stale}, insertedSilence={silence_frames}, deviceEmpty={device_empty}, clockFallback={clock_fallback}"
                                );
                                last_counts = counts;
                            }
                            last_report = Instant::now();
                        }
                        if WaitForSingleObject(event, PLAYBACK_WAIT_MS) == WAIT_FAILED {
                            eprintln!("[LightLive] Windows speaker event wait failed");
                            break;
                        }
                    }

                    stop_thread.store(true, Ordering::Release);
                    SetEvent(event);
                    cleanup_wave_out(hwo, event, headers, buffers, prepared);
                    if let Some(mmcss) = mmcss {
                        AvRevertMmThreadCharacteristics(mmcss);
                    }
                }
            })
            .map_err(|e| format!("spawn speaker thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                handoff,
                stop,
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("speaker thread exited prematurely".to_owned())
            }
        }
    }

    pub fn stats(&self) -> WinPlayoutStats {
        self.handoff.stats()
    }

    /// Enqueues a 10ms mono 48 kHz PCM frame for non-blocking speaker playback.
    pub fn play_pcm(&self, samples: &[i16]) {
        let Ok(frame) = <[i16; AUDIO_FRAME_SAMPLES]>::try_from(samples) else {
            return;
        };
        if !self.stop.load(Ordering::Acquire) {
            self.handoff.push(frame, Instant::now());
        }
    }
}

impl Drop for WinSpeakerPlayback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_attempts_every_header_and_requires_known_close() {
        let mut attempted = Vec::new();
        let results = [0, 33, 0].into_iter().enumerate().map(|(idx, code)| {
            attempted.push(idx);
            code
        });
        let released = all_headers_unprepared("test", results);
        assert_eq!(attempted, vec![0, 1, 2]);
        assert!(!native_ownership_released(released, MMSYSERR_NOERROR));
        assert!(!native_ownership_released(true, 33));
        assert!(native_ownership_released(true, MMSYSERR_NOERROR));
    }

    #[test]
    fn output_handoff_preserves_freshest_bounded_frames() {
        let queue = PlaybackHandoff::default();
        let base = Instant::now();
        for n in 1..=18 {
            queue.push([n; AUDIO_FRAME_SAMPLES], base);
        }
        assert_eq!(queue.drop_counts(), [2, 0, 0]);
        for n in 3..=18 {
            assert_eq!(queue.pop_fresh(base), Some([n; AUDIO_FRAME_SAMPLES]));
        }
        assert_eq!(queue.pop_fresh(base), None);
        queue.push([1; AUDIO_FRAME_SAMPLES], base);
        queue.push([2; AUDIO_FRAME_SAMPLES], base + Duration::from_millis(150));
        assert_eq!(
            queue.pop_fresh(base + Duration::from_millis(150)),
            Some([2; AUDIO_FRAME_SAMPLES])
        );
        assert_eq!(queue.drop_counts(), [2, 0, 1]);
        queue.underrun_frames.fetch_add(2, Ordering::Relaxed);
        assert_eq!(
            queue.stats(),
            WinPlayoutStats {
                underrun_samples: 960,
                overflow_samples: 1440,
                handoff_dropped_samples: 960,
                handoff_contention_samples: 0,
                handoff_stale_samples: 480,
                reference_drops: 0,
            }
        );
    }

    #[test]
    fn output_handoff_remains_bounded_with_clock_drift() {
        for producer_us in [9_999, 10_001] {
            let queue = PlaybackHandoff::default();
            let base = Instant::now();
            let mut next_input_us = 0u64;
            let mut underruns = 0;
            let mut previous = 0i16;
            // Relative clocks diverge by 100ppm. A deterministic producer /
            // consumer exercise runs 100 seconds without waiting or sleeping.
            for tick in 1..=10_000 {
                let output_us = tick * 10_000;
                while next_input_us <= output_us {
                    let value = (next_input_us / producer_us + 1) as i16;
                    queue.push(
                        [value; AUDIO_FRAME_SAMPLES],
                        base + Duration::from_micros(next_input_us),
                    );
                    next_input_us += producer_us;
                }
                if let Some(pcm) = queue.pop_fresh(base + Duration::from_micros(output_us)) {
                    assert!(pcm[0] > previous);
                    previous = pcm[0];
                } else {
                    underruns += 1;
                }
                assert!(queue.frames.lock().unwrap().len() <= PLAYBACK_HANDOFF_CAPACITY);
            }
            assert!(underruns <= 2);
            assert!(queue.drop_counts()[0] <= 2);
        }
    }

    #[test]
    fn device_position_bounds_reference_delay_even_at_counter_wrap() {
        assert_eq!(std::mem::size_of::<MmTime>(), 12);
        assert_eq!(queued_device_samples(1440, 720), Some(720));
        assert_eq!(samples_duration(720), Duration::from_millis(15));
        assert_eq!(queued_device_samples(239, u32::MAX - 240), Some(480));
        assert_eq!(queued_device_samples(1440, 1441), None);
        assert_eq!(queued_device_samples(2881, 0), None);
    }

    #[test]
    fn capture_completion_order_survives_coalesced_wrap() {
        let mut order = CaptureOrder::default();
        for idx in 0..CAPTURE_BUFFER_COUNT - 1 {
            assert_eq!(order.take_completed(|slot| slot == idx), Some(idx));
        }
        // A later slot must not be delivered ahead of the outstanding tail.
        assert_eq!(order.take_completed(|slot| slot == 0), None);
        let done = [true, false, false, false, false, true];
        assert_eq!(order.take_completed(|slot| done[slot]), Some(5));
        assert_eq!(order.take_completed(|slot| done[slot]), Some(0));
        assert_eq!(order.take_completed(|slot| done[slot]), None);
    }

    #[test]
    fn capture_short_reads_form_contiguous_ten_ms_frames() {
        let mut framer = CaptureFramer::default();
        let mut frames = Vec::new();
        let first = [1; 480];
        let second = [2; 480];
        assert!(framer
            .push_recorded(&first, 600, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_ok());
        assert!(frames.is_empty());
        assert!(framer
            .push_recorded(&second, 960, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_ok());
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0],
            [[1; 300].as_slice(), [2; 180].as_slice()].concat()
        );
        assert!(framer
            .push_recorded(&[3; 180], 360, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_ok());
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[1],
            [[2; 300].as_slice(), [3; 180].as_slice()].concat()
        );
    }

    #[test]
    fn capture_frame_end_follows_samples_not_callback_delivery() {
        let mut framer = CaptureFramer::default();
        let base = Instant::now();
        let mut at = Vec::new();
        // 300 samples followed by 480 leaves another 300 pending.
        framer
            .push_recorded(&[1; 480], 600, base, |_, time| at.push(time))
            .unwrap();
        framer
            .push_recorded(
                &[2; 480],
                960,
                base + Duration::from_millis(10),
                |_, time| {
                    at.push(time);
                },
            )
            .unwrap();
        assert_eq!(at, vec![base + Duration::from_micros(3750)]);
        framer
            .push_recorded(
                &[3; 180],
                360,
                base + Duration::from_micros(13750),
                |_, time| {
                    at.push(time);
                },
            )
            .unwrap();
        assert_eq!(at[1] - at[0], Duration::from_millis(10));
    }

    #[test]
    fn malformed_capture_byte_count_cannot_bridge_audio_discontinuity() {
        let mut framer = CaptureFramer::default();
        let mut frames = Vec::new();
        assert!(framer
            .push_recorded(&[1; 480], 400, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_ok());
        assert!(framer
            .push_recorded(&[2; 480], 959, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_err());
        assert!(framer
            .push_recorded(&[2; 480], 962, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_err());
        assert!(framer
            .push_recorded(&[3; 480], 960, Instant::now(), |pcm, _at| frames
                .push(pcm.to_vec()))
            .is_ok());
        assert_eq!(frames, vec![vec![3; 480]]);
    }

    #[test]
    fn malformed_device_never_opens_default() {
        assert_eq!(
            parse_device_id(None, "winmm-in-", "wasapi-default-capture"),
            Ok(WAVE_MAPPER)
        );
        assert_eq!(
            parse_device_id(
                Some("wasapi-default-capture"),
                "winmm-in-",
                "wasapi-default-capture"
            ),
            Ok(WAVE_MAPPER)
        );
        assert_eq!(
            parse_device_id(Some("winmm-in-42"), "winmm-in-", "wasapi-default-capture"),
            Ok(42)
        );
        assert!(
            parse_device_id(Some("winmm-out-42"), "winmm-in-", "wasapi-default-capture").is_err()
        );
        assert!(parse_device_id(Some("garbage"), "winmm-in-", "wasapi-default-capture").is_err());
        assert!(parse_device_id(
            Some("winmm-in-4294967295"),
            "winmm-in-",
            "wasapi-default-capture"
        )
        .is_err());
    }
}
