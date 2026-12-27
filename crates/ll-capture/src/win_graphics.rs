//! Windows Graphics Capture (WinRT) -> D3D11 staging read-back.
//! Only the selected GraphicsCaptureItem is captured; no desktop-region fallback.
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::core::{factory, Interface};
use windows::Foundation::{EventRegistrationToken, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat};
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1, IDXGIDevice};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::{
    Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
    Graphics::Capture::IGraphicsCaptureItemInterop,
    RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
};

use crate::backend::{
    fit_dimensions_to_preset, CapturedEncodedFrame, CapturedRawFrame, EncodeFeedbackCallback,
    EncodedFrameCallback, NativeCaptureDiagnostics, RawFrameFormat,
};
use crate::staging_order::StagingOrder;
use ll_proto::{ErrorCode, LlError, QualityPresetId};

/// `S_OK` / `windows::core::Error::empty()` returned when `TryGetNextFrame` yields a null frame.
const S_OK_CODE: i32 = 0;
/// `E_POINTER`, returned by older `windows-core` bindings for a null WinRT reference.
const E_POINTER_CODE: i32 = 0x8000_4003_u32 as i32;
/// `RPC_E_CHANGED_MODE`, returned when a reused blocking worker already initialized STA.
const RPC_E_CHANGED_MODE_CODE: i32 = 0x8001_0106_u32 as i32;

fn is_idle_frame_error(err: &windows::core::Error) -> bool {
    matches!(err.code().0, S_OK_CODE | E_POINTER_CODE)
}

fn error(where_: &str, e: windows::core::Error) -> LlError {
    LlError::with_detail(
        ErrorCode::InvalidState,
        format!("Windows Graphics Capture {where_}: {e}"),
    )
}

struct Apartment {
    should_uninitialize: bool,
}
impl Apartment {
    fn new() -> Result<Self, LlError> {
        // SAFETY: Initializes WinRT on this thread; `Drop` calls `RoUninitialize` only on success.
        match unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
            Ok(()) => Ok(Self {
                should_uninitialize: true,
            }),
            Err(e) if e.code().0 == RPC_E_CHANGED_MODE_CODE => Ok(Self {
                should_uninitialize: false,
            }),
            Err(e) => Err(error("initialize WinRT", e)),
        }
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        if self.should_uninitialize {
            // SAFETY: Paired 1:1 with the successful `RoInitialize` on this thread.
            unsafe { RoUninitialize() };
        }
    }
}

struct StagingTextures {
    width: u32,
    height: u32,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    textures: [ID3D11Texture2D; 2],
    order: StagingOrder,
}

struct NativeTextureEncoder {
    raw: *mut c_void,
    _callback: Box<EncodedFrameCallback>,
    bitrate_bps: u32,
}

impl NativeTextureEncoder {
    fn new(
        device: &ID3D11Device,
        input_width: u32,
        input_height: u32,
        width: u32,
        height: u32,
        preset: QualityPresetId,
        callback: EncodedFrameCallback,
    ) -> Option<Self> {
        unsafe extern "C" fn on_encoded(
            user: *mut c_void,
            width: u32,
            height: u32,
            data: *const u8,
            len: usize,
            timestamp_us: u64,
            keyframe: bool,
        ) {
            if user.is_null() || data.is_null() || len == 0 {
                return;
            }
            let callback = unsafe { &*(user as *const EncodedFrameCallback) };
            let payload = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
            callback(CapturedEncodedFrame {
                width,
                height,
                timestamp_us,
                keyframe,
                annex_b: payload,
            });
        }

        let spec = preset.spec();
        let bitrate_bps = spec.max_bitrate_kbps.saturating_mul(1000);
        let mut callback = Box::new(callback);
        let raw = unsafe {
            webrtc_sys::native_texture_encoder::native_texture_encoder_create(
                device.as_raw(),
                input_width,
                input_height,
                width,
                height,
                spec.fps,
                bitrate_bps,
                Some(on_encoded),
                (&mut *callback as *mut EncodedFrameCallback).cast(),
            )
        };
        (!raw.is_null()).then_some(Self {
            raw,
            _callback: callback,
            bitrate_bps,
        })
    }

    fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp_us: u64,
        force_keyframe: bool,
        bitrate_bps: u32,
    ) -> bool {
        self.bitrate_bps = bitrate_bps;
        unsafe {
            webrtc_sys::native_texture_encoder::native_texture_encoder_submit(
                self.raw,
                texture.as_raw(),
                timestamp_us,
                force_keyframe,
                self.bitrate_bps,
            )
        }
    }

    fn poll(&self) -> bool {
        unsafe { webrtc_sys::native_texture_encoder::native_texture_encoder_poll(self.raw) }
    }

    fn error(&self) -> i32 {
        unsafe { webrtc_sys::native_texture_encoder::native_texture_encoder_error(self.raw) }
    }

    fn pending(&self) -> u32 {
        unsafe { webrtc_sys::native_texture_encoder::native_texture_encoder_pending(self.raw) }
    }

    fn backend(&self) -> &'static str {
        let kind = unsafe {
            webrtc_sys::native_texture_encoder::native_texture_encoder_backend(self.raw)
        };
        if kind == 1 { "nvidia_nvenc_d3d11" } else { "media_foundation_gpu_mft" }
    }

    fn nvenc_stage(&self) -> Option<i32> {
        let stage = unsafe {
            webrtc_sys::native_texture_encoder::native_texture_encoder_nvenc_stage(self.raw)
        };
        (stage > 0).then_some(stage)
    }
}

impl Drop for NativeTextureEncoder {
    fn drop(&mut self) {
        unsafe { webrtc_sys::native_texture_encoder::native_texture_encoder_destroy(self.raw) };
    }
}

pub(super) struct WgcCapture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    closed_token: EventRegistrationToken,
    closed: Arc<AtomicBool>,
    native_device: ID3D11Device,
    context: ID3D11DeviceContext,
    device: IDirect3DDevice,
    size: SizeInt32,
    staging: Option<StagingTextures>,
    encoder: Option<NativeTextureEncoder>,
    // Keep the callback separately from the native encoder so a WGC resize can
    // rebuild the encoder with the new input dimensions. The encoder owns its
    // boxed FFI callback, so it cannot be safely extracted during recreation.
    encoder_callback: Option<EncodedFrameCallback>,
    feedback_callback: Option<EncodeFeedbackCallback>,
    encoded_since_poll: bool,
    native_encoder_failures: u32,
    // Native encoding consumes the WGC texture without producing a raw frame.
    // Sample a low-rate CPU readback only for the local preview; the transport
    // path remains GPU-native and never depends on this preview copy.
    last_preview_readback: Option<Instant>,
    diagnostics: Arc<std::sync::Mutex<NativeCaptureDiagnostics>>,
    _apartment: Apartment,
}

impl WgcCapture {
    pub(super) fn start(
        window: bool,
        handle: *mut c_void,
        preset: QualityPresetId,
        encoded_callback: Option<EncodedFrameCallback>,
        feedback_callback: Option<EncodeFeedbackCallback>,
        diagnostics: Arc<std::sync::Mutex<NativeCaptureDiagnostics>>,
    ) -> Result<Self, LlError> {
        let apartment = Apartment::new()?;
        if !GraphicsCaptureSession::IsSupported().map_err(|e| error("check support", e))? {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "Windows Graphics Capture is not supported on this OS",
            ));
        }
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|e| error("create factory", e))?;
        let item: GraphicsCaptureItem = if window {
            unsafe { interop.CreateForWindow(HWND(handle)) }
        } else {
            unsafe { interop.CreateForMonitor(HMONITOR(handle)) }
        }
        .map_err(|e| error("select source", e))?;
        let size = item.Size().map_err(|e| error("source dimensions", e))?;
        if size.Width <= 1 || size.Height <= 1 || size.Width > 8192 || size.Height > 8192 {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "capture source has unsupported dimensions",
            ));
        }
        // A display capture surface belongs to the adapter driving that
        // HMONITOR. Creating the default adapter can produce a valid WGC item
        // whose frames are black on hybrid-GPU systems. Match the output first;
        // window capture intentionally keeps the default adapter behavior.
        let display_adapter: Option<IDXGIAdapter> = if !window {
            let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }
                .map_err(|e| error("create DXGI factory", e))?;
            let monitor = HMONITOR(handle);
            let mut matched = None;
            for index in 0..32u32 {
                let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else { break };
                for output_index in 0..32u32 {
                    let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else { break };
                    let desc = unsafe { output.GetDesc() }
                        .map_err(|e| error("describe DXGI output", e))?;
                    if desc.Monitor == monitor {
                        info!(adapter = index, output = output_index, "matched display capture adapter");
                        matched = Some(adapter);
                        break;
                    }
                }
                if matched.is_some() { break; }
            }
            if matched.is_none() {
                return Err(LlError::with_detail(
                    ErrorCode::InvalidState,
                    "no DXGI output matched display adapter; refusing unsafe fallback",
                ));
            }
            matched.map(Into::into)
        } else {
            None
        };
        let mut native_device = None;
        let mut context = None;
        let create = |driver,
                      dev: &mut Option<ID3D11Device>,
                      ctx: &mut Option<ID3D11DeviceContext>| unsafe {
            D3D11CreateDevice(
                display_adapter.as_ref(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(dev),
                None,
                Some(ctx),
            )
        };
        let driver = if display_adapter.is_some() {
            D3D_DRIVER_TYPE(0)
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        if let Err(create_error) = create(driver, &mut native_device, &mut context) {
            if !window {
                // A monitor frame belongs to the adapter that drives that
                // monitor. Falling back to the default adapter can produce a
                // valid stream of all-black frames on hybrid-GPU systems.
                return Err(error("display capture D3D11 device", create_error));
            }
            create(D3D_DRIVER_TYPE_WARP, &mut native_device, &mut context)
                .map_err(|e| error("D3D11 device", e))?;
        }
        let native_device = native_device.ok_or_else(|| LlError::new(ErrorCode::Internal))?;
        let context = context.ok_or_else(|| LlError::new(ErrorCode::Internal))?;
        let dxgi: IDXGIDevice = native_device.cast().map_err(|e| error("DXGI device", e))?;
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .and_then(|i| i.cast())
            .map_err(|e| error("WinRT D3D device", e))?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| error("frame pool", e))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|e| error("session", e))?;
        let closed = Arc::new(AtomicBool::new(false));
        let closed_cb = Arc::clone(&closed);
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                closed_cb.store(true, Ordering::Release);
                Ok(())
            }))
            .map_err(|e| error("source closure callback", e))?;
        // Never disable Windows' default capture border or user permission mechanisms.
        let (width, height) =
            fit_dimensions_to_preset(size.Width as u32, size.Height as u32, preset);
        let encoder_callback = encoded_callback.clone();
        let encoder = encoded_callback.and_then(|callback| {
            let encoder = NativeTextureEncoder::new(
                &native_device,
                size.Width as u32,
                size.Height as u32,
                width,
                height,
                preset,
                callback,
            );
            if encoder.is_some() {
                info!(width, height, "WGC native D3D11 texture encoder enabled");
            } else {
                warn!(
                    width,
                    height, "WGC native texture encoder unavailable, using CPU readback fallback"
                );
            }
            encoder
        });
        if let Ok(mut d) = diagnostics.lock() {
            d.active = encoder.is_some();
            d.input_path = encoder.as_ref().map(|_| "d3d11_nv12".into());
            d.encoder_backend = encoder.as_ref().map(|e| e.backend().into());
            d.nvenc_stage = encoder.as_ref().and_then(|e| e.nvenc_stage());
            d.source_width = Some(size.Width as u32);
            d.source_height = Some(size.Height as u32);
            d.target_width = Some(width);
            d.target_height = Some(height);
            d.cpu_fallback_active = encoder.is_none();
        }
        let ret = Self {
            item,
            pool,
            session,
            closed_token,
            closed,
            native_device,
            context,
            device,
            size,
            staging: None,
            encoder,
            encoder_callback,
            feedback_callback,
            encoded_since_poll: false,
            native_encoder_failures: 0,
            last_preview_readback: None,
            diagnostics,
            _apartment: apartment,
        };
        ret.session.StartCapture().map_err(|e| error("start", e))?;
        Ok(ret)
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn take_encoded_ready(&mut self) -> bool {
        let ready = self.encoded_since_poll;
        self.encoded_since_poll = false;
        ready
    }

    pub(super) fn poll_encoder(&mut self) -> bool {
        let Some(encoder) = self.encoder.as_ref() else {
            return false;
        };
        let started = Instant::now();
        let ready = encoder.poll();
        let pending = encoder.pending();
        if let Ok(mut d) = self.diagnostics.lock() {
            d.poll_count = d.poll_count.saturating_add(1);
            d.poll_last_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
            d.pending_frames = pending;
            if ready {
                d.output_count = d.output_count.saturating_add(1);
            }
        }
        if !ready {
            let code = encoder.error();
            if code != 0 {
                warn!(hresult = code, "native texture encoder reported an error");
            }
        }
        self.encoded_since_poll |= ready;
        ready
    }

    pub(super) fn next_frame(
        &mut self,
        preset: QualityPresetId,
    ) -> Result<Option<CapturedRawFrame>, LlError> {
        if self.is_closed() {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "capture source closed",
            ));
        }
        // TryGetNextFrame returns S_OK with a null WinRT reference until a frame is available.
        // windows-core 0.58 maps a null interface pointer to `Error::empty()` (`HRESULT(0)`),
        // while older bindings map it to `E_POINTER`. Treat both as idle.
        let mut frame = match self.pool.TryGetNextFrame() {
            Ok(f) => Some(f),
            Err(e) if is_idle_frame_error(&e) => None,
            Err(e) => return Err(error("get frame", e)),
        };
        // The pool contains at most two frames. If the polling thread was late,
        // prefer the newer snapshot rather than knowingly encoding a stale one.
        // Bound the drain to one extra frame so a busy producer cannot starve
        // the capture thread. Keep the pending readback available on idle polls.
        if let Some(old) = frame.as_ref() {
            match self.pool.TryGetNextFrame() {
                Ok(newer) => {
                    old.Close().map_err(|e| error("close stale frame", e))?;
                    frame = Some(newer);
                }
                Err(e) if is_idle_frame_error(&e) => {}
                Err(e) => return Err(error("get newest frame", e)),
            }
        }
        if let Some(frame) = frame {
            self.stage_frame(frame, preset)?;
        }
        self.read_ready_frame(preset)
    }

    fn stage_frame(
        &mut self,
        frame: windows::Graphics::Capture::Direct3D11CaptureFrame,
        preset: QualityPresetId,
    ) -> Result<(), LlError> {
        let size = frame
            .ContentSize()
            .map_err(|e| error("frame dimensions", e))?;
        if size.Width <= 1 || size.Height <= 1 {
            let _ = frame.Close();
            self.staging = None;
            return Ok(());
        }
        if size.Width > 8192 || size.Height > 8192 {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "capture frame exceeds safe dimensions",
            ));
        }
        if size != self.size {
            // Recreate to avoid stale texture contents beyond the visible resized source.
            // The native encoder's VideoProcessorEnumerator is dimension-bound;
            // retaining it across a WGC resize can make input-view/Blt fail or
            // produce black frames. Tear it down and build a matching encoder
            // before accepting the next frame.
            frame.Close().map_err(|e| error("close resized frame", e))?;
            self.pool
                .Recreate(
                    &self.device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    size,
                )
                .map_err(|e| error("resize frame pool", e))?;
            self.size = size;
            self.staging = None;
            if let Some(callback) = self.encoder_callback.clone() {
                let (width, height) = fit_dimensions_to_preset(
                    size.Width as u32,
                    size.Height as u32,
                    preset,
                );
                self.encoder = NativeTextureEncoder::new(
                    &self.native_device,
                    size.Width as u32,
                    size.Height as u32,
                    width,
                    height,
                    preset,
                    callback,
                );
                if self.encoder.is_none() {
                    if let Ok(mut d) = self.diagnostics.lock() {
                        d.active = false;
                        d.input_path = None;
                        d.encoder_backend = None;
                        d.cpu_fallback_active = true;
                    }
                    return Err(LlError::with_detail(
                        ErrorCode::InvalidState,
                        "native encoder recreation failed after capture resize",
                    ));
                }
                if let Ok(mut d) = self.diagnostics.lock() {
                    d.active = true;
                    d.input_path = Some("d3d11_nv12".into());
                    d.encoder_backend = self.encoder.as_ref().map(|e| e.backend().into());
                    d.nvenc_stage = self.encoder.as_ref().and_then(|e| e.nvenc_stage());
                    d.source_width = Some(size.Width as u32);
                    d.source_height = Some(size.Height as u32);
                    d.target_width = Some(width);
                    d.target_height = Some(height);
                    d.cpu_fallback_active = false;
                }
            }
            return Ok(());
        }
        let surface = frame.Surface().map_err(|e| error("frame surface", e))?;
        let accessor: IDirect3DDxgiInterfaceAccess =
            surface.cast().map_err(|e| error("DXGI surface", e))?;
        let texture: ID3D11Texture2D =
            unsafe { accessor.GetInterface() }.map_err(|e| error("texture", e))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if let Ok(mut d) = self.diagnostics.lock() {
            d.source_format = Some(desc.Format.0 as u32);
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            warn!(
                texture_format = desc.Format.0,
                "WGC desktop frame format is not BGRA8; refusing implicit HDR/format conversion"
            );
            let _ = frame.Close();
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!(
                    "unsupported WGC desktop texture format 0x{:08x}; expected BGRA8",
                    desc.Format.0
                ),
            ));
        }
        let (sw, sh) = (size.Width as u32, size.Height as u32);
        if desc.Width < sw || desc.Height < sh || desc.Width > 8192 || desc.Height > 8192 {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "frame texture does not match captured source",
            ));
        }
        if !self.staging.as_ref().is_some_and(|staging| {
            staging.width == desc.Width
                && staging.height == desc.Height
                && staging.format == desc.Format
        }) {
            let staged = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..desc
            };
            let mut staging_a = None;
            let mut staging_b = None;
            unsafe {
                self.native_device
                    .CreateTexture2D(&staged, None, Some(&mut staging_a))
                    .and_then(|_| {
                        self.native_device
                            .CreateTexture2D(&staged, None, Some(&mut staging_b))
                    })
            }
            .map_err(|e| error("staging texture", e))?;
            self.staging = Some(StagingTextures {
                width: desc.Width,
                height: desc.Height,
                format: desc.Format,
                textures: [
                    staging_a.ok_or_else(|| LlError::new(ErrorCode::Internal))?,
                    staging_b.ok_or_else(|| LlError::new(ErrorCode::Internal))?,
                ],
                order: StagingOrder::default(),
            });
        }
        // WinRT gives this frame's QPC-based SystemRelativeTime in 100ns
        // units. Preserve it in the staging slot, even if it is mapped on a
        // later poll. Do not substitute the time of the *next* poll.
        let capture_ticks = frame
            .SystemRelativeTime()
            .map_err(|e| error("capture timestamp", e))?
            .Duration;
        let timestamp_us =
            (u64::try_from(capture_ticks).map_err(|_| LlError::new(ErrorCode::InvalidState))? / 10)
                .max(1);
        if let Some(encoder) = self.encoder.as_mut() {
            let (force_keyframe, rate) = self
                .feedback_callback
                .as_ref()
                .map(|callback| callback())
                .unwrap_or((false, None));
            let bitrate_bps = rate
                .map(|(bitrate, _)| bitrate)
                .unwrap_or(encoder.bitrate_bps);
            let started = Instant::now();
            let submitted = encoder.submit(&texture, timestamp_us, force_keyframe, bitrate_bps);
            let pending = encoder.pending();
            if let Ok(mut d) = self.diagnostics.lock() {
                d.submit_count = d.submit_count.saturating_add(1);
                d.submit_last_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                d.pending_frames = pending;
            }
            if submitted {
                self.native_encoder_failures = 0;
                if let Ok(mut d) = self.diagnostics.lock() {
                    d.cpu_fallback_active = false;
                }
                self.encoded_since_poll = true;
                let preview_due = self
                    .last_preview_readback
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(200));
                if preview_due {
                    let state = self.staging.as_mut().expect("created staging");
                    let index = state.order.stage(timestamp_us);
                    unsafe { self.context.CopyResource(&state.textures[index], &texture) };
                    self.last_preview_readback = Some(Instant::now());
                }
                let _ = frame.Close();
                return Ok(());
            }
            self.native_encoder_failures = self.native_encoder_failures.saturating_add(1);
            if let Ok(mut d) = self.diagnostics.lock() {
                d.submit_failures = d.submit_failures.saturating_add(1);
                d.last_hresult = Some(encoder.error());
                d.nvenc_stage = encoder.nvenc_stage();
                d.cpu_fallback_active = true;
            }
            if self.native_encoder_failures == 1
                || self.native_encoder_failures.is_multiple_of(30)
            {
                warn!(
                    failures = self.native_encoder_failures,
                    hresult = encoder.error(),
                    texture_width = desc.Width,
                    texture_height = desc.Height,
                    texture_format = desc.Format.0,
                    "WGC native texture encoder failed for a frame; retrying GPU path and using CPU fallback for this frame"
                );
            }
        }
        let state = self.staging.as_mut().expect("created staging");
        let index = state.order.stage(timestamp_us);
        unsafe { self.context.CopyResource(&state.textures[index], &texture) };
        let _ = frame.Close();
        Ok(())
    }

    fn read_ready_frame(
        &mut self,
        preset: QualityPresetId,
    ) -> Result<Option<CapturedRawFrame>, LlError> {
        let Some(state) = self.staging.as_mut() else {
            return Ok(None);
        };
        let (sw, sh) = (self.size.Width as u32, self.size.Height as u32);
        for (index, timestamp_us) in state.order.pending().into_iter().flatten() {
            let staging = &state.textures[index];
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // Try the newest copy first, with the exact same DO_NOT_WAIT flag
            // as before. If the GPU is busy, try the previous pending copy;
            // never synchronously wait for readback, and never replay a stale
            // frame after a newer one has already been delivered.
            unsafe {
                if let Err(e) = self.context.Map(
                    staging,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                ) {
                    if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING {
                        continue;
                    }
                    return Err(error("map texture", e));
                }
            }
            let out = if mapped.pData.is_null() || mapped.RowPitch < sw * 4 {
                Err(LlError::new(ErrorCode::Internal))
            } else {
                let pitch = mapped.RowPitch as usize;
                let source = unsafe {
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * sh as usize)
                };
                let (w, h) = fit_dimensions_to_preset(sw, sh, preset);
                let pixels = resize_bgra(source, pitch, sw, sh, w, h);
                Ok(Some(CapturedRawFrame {
                    width: w,
                    height: h,
                    timestamp_us,
                    format: RawFrameFormat::Bgra,
                    i420_or_bgra: pixels,
                }))
            };
            unsafe {
                self.context.Unmap(staging, 0);
            }
            if out.is_ok() {
                state.order.emitted(timestamp_us);
            }
            return out;
        }
        Ok(None)
    }
}
impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn resize_bgra(src: &[u8], stride: usize, sw: u32, sh: u32, w: u32, h: u32) -> Vec<u8> {
    let (sw, sh, w, h) = (sw as usize, sh as usize, w as usize, h as usize);
    // WGC's 4K BGRA texture has a tightly packed row in practice
    // (`3840 * 4 = 15360`, already aligned to the D3D11 staging pitch).  Avoid
    // 2160 per-row Rust slice operations in this common no-scale path and let
    // the allocator/memcpy use the optimized bulk copy.  Keep the row-wise
    // path below for padded rows and all scaled presets.
    if sw == w && sh == h && stride == sw.saturating_mul(4) {
        return src[..w.saturating_mul(h).saturating_mul(4)].to_vec();
    }
    let mut dst = vec![0u8; w * h * 4];
    // Preserve exact pixels for equal dimensions and use nearest-neighbor downsampling
    // for the selected preset without copying row padding into the encoded payload.
    for y in 0..h {
        let sy = y * sh / h;
        let dst_row = &mut dst[y * w * 4..(y + 1) * w * 4];
        if sw == w {
            dst_row.copy_from_slice(&src[sy * stride..sy * stride + w * 4]);
        } else {
            for x in 0..w {
                let s = sy * stride + (x * sw / w) * 4;
                dst_row[x * 4..x * 4 + 4].copy_from_slice(&src[s..s + 4]);
            }
        }
        // Preserve the texture's alpha byte. The video sender converts BGRA
        // to I420 (which has no alpha), and local preview explicitly emits
        // opaque RGBA. No second per-pixel pass is needed here.
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn padded_source_rows_do_not_escape_to_video() {
        let input = [
            1, 2, 3, 4, 5, 6, 7, 8, 99, 99, 99, 99, 9, 10, 11, 12, 13, 14, 15, 16, 99, 99, 99, 99,
        ];
        assert_eq!(
            resize_bgra(&input, 12, 2, 2, 2, 2),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        assert_eq!(resize_bgra(&input, 12, 2, 2, 1, 1), vec![1, 2, 3, 4]);
    }

    #[test]
    fn tight_native_dimensions_use_bulk_copy() {
        let input: Vec<u8> = (0..32).collect();
        assert_eq!(resize_bgra(&input, 8, 2, 4, 2, 4), input);
    }

    #[test]
    fn idle_frame_error_matches_empty_and_e_pointer_only() {
        assert!(is_idle_frame_error(&windows::core::Error::empty()));
        assert!(is_idle_frame_error(&windows::core::Error::from_hresult(
            windows::core::HRESULT(E_POINTER_CODE),
        )));
        assert!(!is_idle_frame_error(&windows::core::Error::from_hresult(
            windows::core::HRESULT(0x8007_0005_u32 as i32),
        )));
    }
}
