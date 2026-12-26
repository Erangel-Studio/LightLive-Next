//! Low-latency Windows 48 kHz mono 16-bit PCM microphone capture & speaker playback
//! using standard `winmm` (`waveIn` / `waveOut`) APIs with zero extra crate dependencies.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use ll_proto::ports::AudioDeviceInfo;

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_MAPPER: u32 = u32::MAX;
const CALLBACK_EVENT: u32 = 0x0005_0000;
const WHDR_DONE: u32 = 0x0000_0001;
const MMSYSERR_NOERROR: u32 = 0;
const WAIT_TIMEOUT_MS: u32 = 100;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 1;
pub const AUDIO_FRAME_SAMPLES: usize = 480; // 10ms @ 48kHz mono
const CAPTURE_BUFFER_COUNT: usize = 6;
const PLAYBACK_BUFFER_COUNT: usize = 8;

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

/// Live Windows microphone capture stream (`waveIn`, 48 kHz mono 16-bit 10ms frames).
pub struct WinMicCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WinMicCapture {
    pub fn start(device_id: Option<&str>, on_frame: MicPcmCallback) -> Result<Self, String> {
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
                    CloseHandle(event);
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
                    waveInReset(hwi);
                    for hdr in headers.iter_mut().take(prepared) {
                        waveInUnprepareHeader(hwi, hdr, hdr_size);
                    }
                    waveInClose(hwi);
                    CloseHandle(event);
                    let _ = ready_tx.send(Err(format!(
                        "waveInPrepareHeader/AddBuffer failed: code {error}"
                    )));
                    return;
                }

                let start_res = waveInStart(hwi);
                if start_res != MMSYSERR_NOERROR {
                    waveInReset(hwi);
                    for hdr in &mut headers {
                        waveInUnprepareHeader(hwi, hdr, hdr_size);
                    }
                    waveInClose(hwi);
                    CloseHandle(event);
                    let _ = ready_tx.send(Err(format!("waveInStart failed: code {start_res}")));
                    return;
                }

                let _ = ready_tx.send(Ok(()));

                while !stop_thread.load(Ordering::Acquire) {
                    WaitForSingleObject(event, WAIT_TIMEOUT_MS);
                    if stop_thread.load(Ordering::Acquire) {
                        break;
                    }
                    for (idx, hdr) in headers.iter_mut().enumerate() {
                        if (hdr.dw_flags & WHDR_DONE) != 0 {
                            let samples =
                                (hdr.dw_bytes_recorded as usize / 2).min(AUDIO_FRAME_SAMPLES);
                            if samples == AUDIO_FRAME_SAMPLES {
                                on_frame(&buffers[idx]);
                            }
                            hdr.dw_bytes_recorded = 0;
                            waveInAddBuffer(hwi, hdr, hdr_size);
                        }
                    }
                }

                waveInStop(hwi);
                waveInReset(hwi);
                for hdr in &mut headers {
                    waveInUnprepareHeader(hwi, hdr, hdr_size);
                }
                waveInClose(hwi);
                CloseHandle(event);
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

/// Live Windows speaker playback stream (`waveOut`, 48 kHz mono 16-bit 10ms frames).
pub struct WinSpeakerPlayback {
    tx: Option<mpsc::SyncSender<[i16; AUDIO_FRAME_SAMPLES]>>,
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
        let (tx, rx) = mpsc::sync_channel::<[i16; AUDIO_FRAME_SAMPLES]>(16);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);

        let handle = thread::Builder::new()
            .name("ll-win-spk".to_owned())
            .spawn(move || {
                unsafe {
                    let event = CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null());
                    if event.is_null() {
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
                        CloseHandle(event);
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

                    let _ = ready_tx.send(Ok(()));

                    while !stop_thread.load(Ordering::Acquire) {
                        let pcm = match rx.recv_timeout(std::time::Duration::from_millis(50)) {
                            Ok(frame) => frame,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        };

                        // Find a free buffer slot
                        let mut slot_idx = None;
                        for _ in 0..4 {
                            for (i, hdr) in headers.iter().enumerate() {
                                if !prepared[i] || (hdr.dw_flags & WHDR_DONE) != 0 {
                                    slot_idx = Some(i);
                                    break;
                                }
                            }
                            if slot_idx.is_some() {
                                break;
                            }
                            WaitForSingleObject(event, 20);
                        }

                        let Some(i) = slot_idx else {
                            continue;
                        };
                        if prepared[i] {
                            waveOutUnprepareHeader(hwo, &mut headers[i], hdr_size);
                            prepared[i] = false;
                        }

                        buffers[i].copy_from_slice(&pcm);
                        headers[i].lp_data = buffers[i].as_mut_ptr() as *mut u8;
                        headers[i].dw_buffer_length = byte_len;
                        headers[i].dw_flags = 0;

                        if waveOutPrepareHeader(hwo, &mut headers[i], hdr_size) == MMSYSERR_NOERROR
                        {
                            prepared[i] = true;
                            if waveOutWrite(hwo, &mut headers[i], hdr_size) == MMSYSERR_NOERROR {
                                if let Some(callback) = reference.as_mut() {
                                    // Reference only driver-accepted PCM (not
                                    // pending or dropped Rust queue frames).
                                    // Timestamp is submission, not acoustic render.
                                    crate::pcm_playout::dispatch_render_reference(
                                        callback,
                                        &pcm,
                                        Instant::now(),
                                    );
                                }
                            }
                        }
                    }

                    SetEvent(event);
                    waveOutReset(hwo);
                    for (i, hdr) in headers.iter_mut().enumerate() {
                        if prepared[i] {
                            waveOutUnprepareHeader(hwo, hdr, hdr_size);
                        }
                    }
                    waveOutClose(hwo);
                    CloseHandle(event);
                }
            })
            .map_err(|e| format!("spawn speaker thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx: Some(tx),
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

    /// Enqueues a 10ms mono 48 kHz PCM frame for non-blocking speaker playback.
    pub fn play_pcm(&self, samples: &[i16]) {
        let Ok(frame) = <[i16; AUDIO_FRAME_SAMPLES]>::try_from(samples) else {
            return;
        };
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(frame);
        }
    }
}

impl Drop for WinSpeakerPlayback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
