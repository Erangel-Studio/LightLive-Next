//! Windows process-loopback stream. No endpoint-wide fallback: if activation
//! with PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE fails (including older
//! Windows builds), the caller receives an error rather than echoing voice.
use std::mem::{size_of, ManuallyDrop};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::core::{implement, IUnknown, Interface, Ref, HRESULT};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl, BLOB, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VT_BLOB;

pub type PcmCallback = Arc<dyn Fn(&[i16]) + Send + Sync>;
pub type EndCallback = Arc<dyn Fn() + Send + Sync>;

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Completion {
    tx: mpsc::SyncSender<()>,
    // Windows owns the completion handler until asynchronous activation ends;
    // retain the input BLOB even if our worker times out before the callback.
    _activation: Arc<ActivationStorage>,
}
impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _op: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.tx.try_send(());
        Ok(())
    }
}
impl IAgileObject_Impl for Completion_Impl {}

struct Com;
impl Com {
    fn new() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
            .map_err(|e| format!("COM initialization: {e}"))?;
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

fn build_activation_params(pid: u32) -> AUDIOCLIENT_ACTIVATION_PARAMS {
    AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    }
}
struct ActivationStorage {
    params: *mut AUDIOCLIENT_ACTIVATION_PARAMS,
    // ManuallyDrop prevents `PROPVARIANT::drop` from calling `PropVariantClear`
    // (`CoTaskMemFree`) on our Rust-allocated `params` pointer.
    variant: ManuallyDrop<PROPVARIANT>,
}
// SAFETY: `params` points to a heap-allocated `AUDIOCLIENT_ACTIVATION_PARAMS` exclusively
// owned by `ActivationStorage`, never mutated after construction, and freed once in `Drop`
// when the final `Arc` reference ends.
unsafe impl Send for ActivationStorage {}
// SAFETY: Shared references only read immutable activation parameters.
unsafe impl Sync for ActivationStorage {}
impl ActivationStorage {
    fn new() -> Arc<Self> {
        let params = Box::into_raw(Box::new(build_activation_params(std::process::id())));
        let variant = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: params.cast(),
                        },
                    },
                }),
            },
        });
        Arc::new(Self { params, variant })
    }
}
impl Drop for ActivationStorage {
    fn drop(&mut self) {
        // SAFETY: `params` was created via `Box::into_raw` and `variant` is `ManuallyDrop`,
        // so `params` has not been freed by `PropVariantClear` and is freed once here.
        unsafe {
            drop(Box::from_raw(self.params));
        }
    }
}

fn activate() -> Result<IAudioClient, String> {
    let (tx, rx) = mpsc::sync_channel(1);
    let storage = ActivationStorage::new();
    let handler: IActivateAudioInterfaceCompletionHandler = Completion {
        tx,
        _activation: storage.clone(),
    }
    .into();
    // SAFETY: `storage` stays alive inside `handler` and in this frame until activation completes,
    // and `ActivateAudioInterfaceAsync` only reads the input `PROPVARIANT` without clearing it.
    let operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*storage.variant),
            &handler,
        )
    }
    .map_err(|e| format!("Process loopback unavailable (Windows build 20348+ required): {e}"))?;
    // Waiting happens off the UI thread, bounded so a missing completion
    // doesn't wedge share start. The COM handler retains the input parameters.
    rx.recv_timeout(Duration::from_secs(8))
        .map_err(|_| "Process loopback activation timed out".to_owned())?;
    let mut status = HRESULT(0);
    let mut unknown: Option<IUnknown> = None;
    unsafe {
        operation
            .GetActivateResult(&mut status, &mut unknown)
            .map_err(|e| format!("Loopback activation completion: {e}"))?;
        status
            .ok()
            .map_err(|e| format!("Loopback activation failed: {e}"))?;
    }
    unknown
        .ok_or_else(|| "No loopback audio interface returned".to_owned())?
        .cast::<IAudioClient>()
        .map_err(|e| format!("Loopback audio client: {e}"))
}

const FRAME: usize = crate::MONO_SAMPLES_10MS;
struct PcmFramer {
    samples: [i16; FRAME],
    used: usize,
}
impl PcmFramer {
    fn new() -> Self {
        Self {
            samples: [0; FRAME],
            used: 0,
        }
    }
    fn push(&mut self, sample: i16, callback: &PcmCallback) {
        self.samples[self.used] = sample;
        self.used += 1;
        if self.used == FRAME {
            callback(&self.samples);
            self.used = 0;
        }
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        attributes: *mut core::ffi::c_void,
        manual_reset: i32,
        initial_state: i32,
        name: *const u16,
    ) -> *mut core::ffi::c_void;
    fn WaitForSingleObject(handle: *mut core::ffi::c_void, millis: u32) -> u32;
    fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
}
struct ReadyEvent(HANDLE);
impl ReadyEvent {
    fn new() -> Result<Self, String> {
        let raw = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null()) };
        if raw.is_null() {
            return Err("Process loopback event creation failed".to_owned());
        }
        Ok(Self(HANDLE(raw)))
    }
    fn wait(&self) -> Result<(), String> {
        let status = unsafe { WaitForSingleObject(self.0 .0, 100) };
        if status == 0 || status == 258 {
            Ok(())
        } else {
            Err("Process loopback event wait failed".to_owned())
        }
    }
}
impl Drop for ReadyEvent {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0 .0);
        }
    }
}

fn configure(client: &IAudioClient) -> Result<(IAudioCaptureClient, ReadyEvent), String> {
    // Loopback virtual endpoint may not implement GetMixFormat. Request PCM
    // stereo 48 kHz explicitly, asking the shared audio engine to convert.
    // Downmix to mono losslessly in the capture thread before handing frames off.
    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let event = ReadyEvent::new()?;
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
                &fmt,
                None,
            )
            .map_err(|e| format!("Process loopback format initialization failed: {e}"))?;
        client
            .SetEventHandle(event.0)
            .map_err(|e| format!("Process loopback ready event: {e}"))?;
        let capture = client
            .GetService::<IAudioCaptureClient>()
            .map_err(|e| format!("Process loopback capture service: {e}"))?;
        Ok((capture, event))
    }
}

fn capture(
    client: &IAudioCaptureClient,
    ready: &ReadyEvent,
    stop: &AtomicBool,
    callback: &PcmCallback,
) -> Result<(), String> {
    let mut framer = PcmFramer::new();
    while !stop.load(Ordering::Acquire) {
        let available =
            unsafe { client.GetNextPacketSize() }.map_err(|e| format!("Loopback packet: {e}"))?;
        if available == 0 {
            ready.wait()?;
            continue;
        }
        let mut data = std::ptr::null_mut();
        let mut frames = 0u32;
        let mut flags = 0u32;
        unsafe { client.GetBuffer(&mut data, &mut frames, &mut flags, None, None) }
            .map_err(|e| format!("Loopback buffer: {e}"))?;
        let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
        // Limit anomalous packets, and release driver memory before invoking callbacks.
        let mut mono = Vec::new();
        if frames <= 48_000 && (silent || !data.is_null()) {
            mono.reserve(frames as usize);
            for i in 0..frames as usize {
                let value = if silent {
                    0
                } else {
                    // SAFETY: IAudioCaptureClient returned `frames` stereo 16-bit frames.
                    unsafe {
                        let p = data.cast::<i16>().add(i * 2);
                        (i32::from(p.read_unaligned()) + i32::from(p.add(1).read_unaligned())) / 2
                    }
                };
                mono.push(value as i16);
            }
        }
        unsafe { client.ReleaseBuffer(frames) }
            .map_err(|e| format!("Loopback release buffer: {e}"))?;
        for sample in mono {
            if stop.load(Ordering::Acquire) {
                break;
            }
            framer.push(sample, callback);
        }
    }
    Ok(())
}

pub struct WinLoopbackCapture {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl WinLoopbackCapture {
    pub fn start(callback: PcmCallback, on_stopped: EndCallback) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("ll-win-process-loopback".into())
            .spawn(move || {
                let com = match Com::new() {
                    Ok(com) => com,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let _com = com;
                let (audio, client, event) = match activate().and_then(|audio| {
                    configure(&audio).map(|(client, event)| (audio, client, event))
                }) {
                    Ok(stream) => stream,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if let Err(err) = unsafe { audio.Start() } {
                    let _ = ready_tx.send(Err(format!("Process loopback start failed: {err}")));
                    return;
                }
                if ready_tx.send(Ok(())).is_err() {
                    let _ = unsafe { audio.Stop() };
                    return;
                }
                let result = capture(&client, &event, &thread_stop, &callback);
                let _ = unsafe { audio.Stop() };
                if result.is_err() && !thread_stop.load(Ordering::Acquire) {
                    on_stopped();
                }
            })
            .map_err(|e| format!("start process loopback worker: {e}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                // A stalled native driver must not hold up the desktop's command forever.
                stop.store(true, Ordering::Release);
                Err("Process loopback start timed out".to_owned())
            }
        }
    }
}
impl Drop for WinLoopbackCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn actual_activation_blob_excludes_target_process_tree() {
        let params = build_activation_params(42);
        assert_eq!(
            params.ActivationType,
            AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK
        );
        let process = unsafe { params.Anonymous.ProcessLoopbackParams };
        assert_eq!(process.TargetProcessId, 42);
        assert_eq!(
            process.ProcessLoopbackMode,
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        );
    }
    #[test]
    fn loopback_chunk_framing_keeps_10ms_quantum() {
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let copy = frames.clone();
        let cb: PcmCallback = Arc::new(move |pcm| copy.lock().unwrap().push(pcm.to_vec()));
        let mut framer = PcmFramer::new();
        for n in 0..(FRAME + 5) {
            framer.push(n as i16, &cb);
        }
        assert_eq!(
            frames.lock().unwrap().as_slice(),
            &[(0..FRAME as i16).collect::<Vec<_>>()]
        );
        assert_eq!(framer.used, 5);
    }

    #[test]
    fn activation_storage_drop_does_not_corrupt_heap() {
        for _ in 0..16 {
            let storage = ActivationStorage::new();
            let ptr = unsafe { storage.variant.Anonymous.Anonymous.Anonymous.blob.pBlobData };
            assert!(!ptr.is_null());
            drop(storage);
        }
    }

    #[test]
    #[ignore = "requires interactive Windows build 20348+ audio service"]
    fn live_process_loopback_starts_and_stops_without_crash() {
        let cap = WinLoopbackCapture::start(Arc::new(|_| {}), Arc::new(|| {}))
            .expect("Windows process loopback should start");
        thread::sleep(Duration::from_millis(150));
        drop(cap);
    }
}
