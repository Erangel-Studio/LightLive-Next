//! Cross-platform OS screen-lock & system-sleep monitor.
//!
//! Per docs/06-Detailed-Design.md § 7.1 & § 7.2:
//! Whenever the host locks the screen or enters system sleep, LightLive MUST
//! immediately execute an atomic L3 -> L1 transition (revoke remote control,
//! release all remote-held keys/buttons, and stop screen sharing).
//!
//! - macOS: CoreFoundation distributed notification (`com.apple.screenIsLocked`)
//!   + IOKit `IORegisterForSystemPower` (`kIOMessageSystemWillSleep`).
//! - Windows: message-only window (`HWND_MESSAGE`) + `WTSRegisterSessionNotification`
//!   (`WM_WTSSESSION_CHANGE` / `WTS_SESSION_LOCK`) + `WM_POWERBROADCAST` (`PBT_APMSUSPEND`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ll_proto::LlError;
use ll_room::RevokeReason;

/// Host OS session/power security event requiring atomic L3 -> L1 teardown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionPowerEvent {
    /// OS screen locked (Windows `WTS_SESSION_LOCK`, macOS `com.apple.screenIsLocked`).
    ScreenLocked,
    /// OS entering sleep / suspend (Windows `PBT_APMSUSPEND`, macOS `kIOMessageSystemWillSleep`).
    SystemSleep,
}

/// Maps any `SessionPowerEvent` to the canonical `RemoteGuard` revoke reason.
pub const fn revoke_reason_for_power_event(_event: SessionPowerEvent) -> RevokeReason {
    RevokeReason::HostLockOrSleep
}

/// Callback invoked synchronously from the OS monitor thread on lock or sleep.
pub type SessionPowerCallback = Arc<dyn Fn(SessionPowerEvent) + Send + Sync>;

/// Active monitor guard. Dropping stops and unregisters all native OS listeners cleanly.
pub struct SessionPowerMonitor {
    callback: SessionPowerCallback,
    stopped: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    native: Option<mac_native::MacSessionPowerHandle>,
    #[cfg(target_os = "windows")]
    native: Option<win_native::WinSessionPowerHandle>,
}

impl SessionPowerMonitor {
    /// Starts the native OS screen-lock and system-sleep listener on a dedicated background thread.
    pub fn start(callback: SessionPowerCallback) -> Result<Self, LlError> {
        let stopped = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "macos")]
        let native = Some(mac_native::MacSessionPowerHandle::start(
            Arc::clone(&callback),
            Arc::clone(&stopped),
        )?);
        #[cfg(target_os = "windows")]
        let native = Some(win_native::WinSessionPowerHandle::start(
            Arc::clone(&callback),
            Arc::clone(&stopped),
        )?);

        Ok(Self {
            callback,
            stopped,
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            native,
        })
    }

    /// Creates a deterministic test-only monitor without spawning OS listener threads.
    pub fn new_mock(callback: SessionPowerCallback) -> Self {
        Self {
            callback,
            stopped: Arc::new(AtomicBool::new(false)),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            native: None,
        }
    }

    /// Synthetically emits an event (useful for deterministic L3 -> L1 security tests).
    pub fn emit_for_test(&self, event: SessionPowerEvent) {
        if !self.stopped.load(Ordering::SeqCst) {
            (self.callback)(event);
        }
    }

    /// Explicitly stops the monitor (idempotent; also invoked on `Drop`).
    pub fn stop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        #[cfg(target_os = "macos")]
        if let Some(handle) = self.native.take() {
            handle.stop();
        }
        #[cfg(target_os = "windows")]
        if let Some(handle) = self.native.take() {
            handle.stop();
        }
    }
}

impl Drop for SessionPowerMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "macos")]
mod mac_native {
    use std::ffi::{c_char, c_void, CString};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};

    use ll_proto::{ErrorCode, LlError};

    use super::{SessionPowerCallback, SessionPowerEvent};

    type CFNotificationCenterRef = *mut c_void;
    type CFStringRef = *const c_void;
    type CFRunLoopRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFDictionaryRef = *const c_void;
    type IONotificationPortRef = *mut c_void;
    type IOObjectT = u32;
    type IOConnectT = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CF_NOTIFICATION_SUSPENSION_BEHAVIOR_DELIVER_IMMEDIATELY: isize = 4;
    // IOKit system power message: iokit_common_msg(0x280) = 0xE000_0280
    const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xE000_0280;
    const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xE000_0270;

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopDefaultMode: CFStringRef;
        fn CFNotificationCenterGetDistributedCenter() -> CFNotificationCenterRef;
        fn CFNotificationCenterAddObserver(
            center: CFNotificationCenterRef,
            observer: *const c_void,
            callback: extern "C" fn(
                CFNotificationCenterRef,
                *mut c_void,
                CFStringRef,
                *const c_void,
                CFDictionaryRef,
            ),
            name: CFStringRef,
            object: *const c_void,
            suspension_behavior: isize,
        );
        fn CFNotificationCenterRemoveObserver(
            center: CFNotificationCenterRef,
            observer: *const c_void,
            name: CFStringRef,
            object: *const c_void,
        );
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRunInMode(
            mode: CFStringRef,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            the_port_ref: *mut IONotificationPortRef,
            callback: extern "C" fn(*mut c_void, IOObjectT, u32, *mut c_void),
            notifier: *mut IOObjectT,
        ) -> IOConnectT;
        fn IONotificationPortGetRunLoopSource(notify: IONotificationPortRef) -> CFRunLoopSourceRef;
        fn IONotificationPortDestroy(notify: IONotificationPortRef);
        fn IODeregisterForSystemPower(notifier: *mut IOObjectT) -> i32;
        fn IOServiceClose(connect: IOConnectT) -> i32;
        fn IOAllowPowerChange(kernel_port: IOConnectT, notification_id: isize) -> i32;
    }

    struct CallbackContext {
        callback: SessionPowerCallback,
        stopped: Arc<AtomicBool>,
        root_port: IOConnectT,
    }

    extern "C" fn on_screen_locked(
        _center: CFNotificationCenterRef,
        observer: *mut c_void,
        _name: CFStringRef,
        _object: *const c_void,
        _user_info: CFDictionaryRef,
    ) {
        if observer.is_null() {
            return;
        }
        // SAFETY: `observer` points to `Box<CallbackContext>` alive for the runloop lifetime.
        let ctx = unsafe { &*(observer as *const CallbackContext) };
        if !ctx.stopped.load(Ordering::SeqCst) {
            (ctx.callback)(SessionPowerEvent::ScreenLocked);
        }
    }

    extern "C" fn on_power_message(
        refcon: *mut c_void,
        _service: IOObjectT,
        message_type: u32,
        message_arg: *mut c_void,
    ) {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` points to `Box<CallbackContext>` alive for the runloop lifetime.
        let ctx = unsafe { &*(refcon as *const CallbackContext) };
        match message_type {
            K_IO_MESSAGE_SYSTEM_WILL_SLEEP => {
                if !ctx.stopped.load(Ordering::SeqCst) {
                    (ctx.callback)(SessionPowerEvent::SystemSleep);
                }
                if ctx.root_port != 0 {
                    // Always acknowledge sleep promptly so we never stall macOS sleep.
                    unsafe {
                        IOAllowPowerChange(ctx.root_port, message_arg as isize);
                    }
                }
            }
            K_IO_MESSAGE_CAN_SYSTEM_SLEEP if ctx.root_port != 0 => unsafe {
                IOAllowPowerChange(ctx.root_port, message_arg as isize);
            },
            _ => {}
        }
    }

    pub struct MacSessionPowerHandle {
        thread: Option<JoinHandle<()>>,
    }

    impl MacSessionPowerHandle {
        pub fn start(
            callback: SessionPowerCallback,
            stopped: Arc<AtomicBool>,
        ) -> Result<Self, LlError> {
            let (tx, rx) = mpsc::channel::<bool>();

            let thread = thread::Builder::new()
                .name("ll-session-power-mac".into())
                .spawn(move || unsafe {
                    let run_loop = CFRunLoopGetCurrent();

                    let mut ctx = Box::new(CallbackContext {
                        callback,
                        stopped,
                        root_port: 0,
                    });
                    let ctx_ptr = &mut *ctx as *mut CallbackContext as *mut c_void;

                    // 1. Screen lock notification (NSWorkspace / distributed center)
                    let center = CFNotificationCenterGetDistributedCenter();
                    let lock_name_c = CString::new("com.apple.screenIsLocked").expect("valid cstr");
                    let lock_name = CFStringCreateWithCString(
                        ptr::null(),
                        lock_name_c.as_ptr(),
                        K_CF_STRING_ENCODING_UTF8,
                    );
                    if !center.is_null() && !lock_name.is_null() {
                        CFNotificationCenterAddObserver(
                            center,
                            ctx_ptr,
                            on_screen_locked,
                            lock_name,
                            ptr::null(),
                            K_CF_NOTIFICATION_SUSPENSION_BEHAVIOR_DELIVER_IMMEDIATELY,
                        );
                    }

                    // 2. System sleep notification via IOKit
                    let mut notify_port: IONotificationPortRef = ptr::null_mut();
                    let mut notifier: IOObjectT = 0;
                    let root_port = IORegisterForSystemPower(
                        ctx_ptr,
                        &mut notify_port,
                        on_power_message,
                        &mut notifier,
                    );
                    ctx.root_port = root_port;
                    let power_source = if root_port != 0 && !notify_port.is_null() {
                        let src = IONotificationPortGetRunLoopSource(notify_port);
                        if !src.is_null() {
                            CFRunLoopAddSource(run_loop, src, kCFRunLoopDefaultMode);
                        }
                        src
                    } else {
                        ptr::null_mut()
                    };

                    let ready =
                        !power_source.is_null() && !center.is_null() && !lock_name.is_null();
                    let consumer = tx.send(ready).is_ok();
                    // A CFRunLoopStop just before CFRunLoopRun is lost. A bounded
                    // run observes the durable stop flag within one slice, including
                    // when the consumer stops before the thread enters the loop.
                    while ready && consumer && !ctx.stopped.load(Ordering::SeqCst) {
                        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 0);
                    }

                    // Teardown
                    if !power_source.is_null() {
                        CFRunLoopRemoveSource(run_loop, power_source, kCFRunLoopDefaultMode);
                    }
                    if notifier != 0 {
                        IODeregisterForSystemPower(&mut notifier);
                    }
                    if !notify_port.is_null() {
                        IONotificationPortDestroy(notify_port);
                    }
                    if root_port != 0 {
                        IOServiceClose(root_port);
                    }
                    if !center.is_null() && !lock_name.is_null() {
                        CFNotificationCenterRemoveObserver(center, ctx_ptr, lock_name, ptr::null());
                    }
                    if !lock_name.is_null() {
                        CFRelease(lock_name);
                    }
                })
                .map_err(|e| {
                    LlError::with_detail(ErrorCode::Internal, format!("session monitor spawn: {e}"))
                })?;

            let ready = rx.recv().map_err(|_| {
                LlError::with_detail(
                    ErrorCode::Internal,
                    "mac session monitor failed to initialize",
                )
            })?;

            if !ready {
                let _ = thread.join();
                return Err(LlError::with_detail(
                    ErrorCode::Internal,
                    "mac session power notifications unavailable",
                ));
            }
            Ok(Self {
                thread: Some(thread),
            })
        }

        pub fn stop(mut self) {
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::upper_case_acronyms)]
mod win_native {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};

    use ll_proto::{ErrorCode, LlError};

    use super::{SessionPowerCallback, SessionPowerEvent};

    type HWND = *mut c_void;
    type HINSTANCE = *mut c_void;
    type WPARAM = usize;
    type LPARAM = isize;
    type LRESULT = isize;

    const WM_CLOSE: u32 = 0x0010;
    const WM_DESTROY: u32 = 0x0002;
    const WM_POWERBROADCAST: u32 = 0x0218;
    const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
    const PBT_APMSUSPEND: usize = 0x0004;
    const WTS_SESSION_LOCK: usize = 0x0007;
    const NOTIFY_FOR_THIS_SESSION: u32 = 0;
    const GWLP_USERDATA: i32 = -21;

    #[repr(C)]
    struct WndClassW {
        style: u32,
        lpfn_wnd_proc: Option<unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: HINSTANCE,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[allow(dead_code)]
    struct Msg {
        hwnd: HWND,
        message: u32,
        w_param: WPARAM,
        l_param: LPARAM,
        time: u32,
        pt: Point,
        l_private: u32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn RegisterClassW(wc: *const WndClassW) -> u16;
        fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: HWND,
            h_menu: *mut c_void,
            h_instance: HINSTANCE,
            lp_param: *mut c_void,
        ) -> HWND;
        fn DestroyWindow(hwnd: HWND) -> i32;
        fn DefWindowProcW(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> LRESULT;
        fn GetMessageW(lp_msg: *mut Msg, hwnd: HWND, min: u32, max: u32) -> i32;
        fn TranslateMessage(lp_msg: *const Msg) -> i32;
        fn DispatchMessageW(lp_msg: *const Msg) -> LRESULT;
        fn PostMessageW(hwnd: HWND, msg: u32, w_param: WPARAM, l_param: LPARAM) -> i32;
        fn PostQuitMessage(exit_code: i32);
        fn SetWindowLongPtrW(hwnd: HWND, n_index: i32, dw_new_long: isize) -> isize;
        fn GetWindowLongPtrW(hwnd: HWND, n_index: i32) -> isize;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> HINSTANCE;
    }

    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSRegisterSessionNotification(hwnd: HWND, dw_flags: u32) -> i32;
        fn WTSUnRegisterSessionNotification(hwnd: HWND) -> i32;
    }

    struct WinContext {
        callback: SessionPowerCallback,
        stopped: Arc<AtomicBool>,
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_WTSSESSION_CHANGE if w_param == WTS_SESSION_LOCK => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WinContext;
                if !ptr.is_null() {
                    let ctx = &*ptr;
                    if !ctx.stopped.load(Ordering::SeqCst) {
                        (ctx.callback)(SessionPowerEvent::ScreenLocked);
                    }
                }
                0
            }
            WM_POWERBROADCAST if w_param == PBT_APMSUSPEND => {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WinContext;
                if !ptr.is_null() {
                    let ctx = &*ptr;
                    if !ctx.stopped.load(Ordering::SeqCst) {
                        (ctx.callback)(SessionPowerEvent::SystemSleep);
                    }
                }
                1
            }
            WM_CLOSE => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    pub struct WinSessionPowerHandle {
        hwnd_addr: usize,
        thread: Option<JoinHandle<()>>,
    }

    impl WinSessionPowerHandle {
        pub fn start(
            callback: SessionPowerCallback,
            stopped: Arc<AtomicBool>,
        ) -> Result<Self, LlError> {
            let (tx, rx) = mpsc::channel::<Result<usize, String>>();

            let thread = thread::Builder::new()
                .name("ll-session-power-win".into())
                .spawn(move || unsafe {
                    let class_name: Vec<u16> =
                        "LightLiveSessionPowerMonitor\0".encode_utf16().collect();
                    let h_instance = GetModuleHandleW(ptr::null());
                    let wc = WndClassW {
                        style: 0,
                        lpfn_wnd_proc: Some(wnd_proc),
                        cb_cls_extra: 0,
                        cb_wnd_extra: 0,
                        h_instance,
                        h_icon: ptr::null_mut(),
                        h_cursor: ptr::null_mut(),
                        hbr_background: ptr::null_mut(),
                        lpsz_menu_name: ptr::null(),
                        lpsz_class_name: class_name.as_ptr(),
                    };
                    let _ = RegisterClassW(&wc);

                    let hwnd = CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        class_name.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        ptr::null_mut(), // message-only windows do not receive broadcast power events
                        ptr::null_mut(),
                        h_instance,
                        ptr::null_mut(),
                    );
                    if hwnd.is_null() {
                        let _ = tx.send(Err("CreateWindowExW failed".into()));
                        return;
                    }

                    let ctx = Box::new(WinContext { callback, stopped });
                    let ctx_ptr = Box::into_raw(ctx);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
                    if WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) == 0 {
                        let os_error = std::io::Error::last_os_error();
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        DestroyWindow(hwnd);
                        drop(Box::from_raw(ctx_ptr));
                        let _ = tx.send(Err(format!(
                            "WTSRegisterSessionNotification failed: {os_error}"
                        )));
                        return;
                    }

                    let _ = tx.send(Ok(hwnd as usize));

                    let mut msg: Msg = std::mem::zeroed();
                    while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    let _ = WTSUnRegisterSessionNotification(hwnd);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(ctx_ptr));
                })
                .map_err(|e| {
                    LlError::with_detail(ErrorCode::Internal, format!("session monitor spawn: {e}"))
                })?;

            let hwnd_addr = rx
                .recv()
                .map_err(|_| {
                    LlError::with_detail(ErrorCode::Internal, "win monitor channel dropped")
                })?
                .map_err(|msg| LlError::with_detail(ErrorCode::Internal, msg))?;

            Ok(Self {
                hwnd_addr,
                thread: Some(thread),
            })
        }

        pub fn stop(mut self) {
            if self.hwnd_addr != 0 {
                unsafe {
                    PostMessageW(self.hwnd_addr as HWND, WM_CLOSE, 0, 0);
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn mock_session_power_monitor_triggers_callback_and_stops_cleanly() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let mut monitor = SessionPowerMonitor::new_mock(Arc::new(move |ev| {
            events_cb.lock().unwrap().push(ev);
        }));

        monitor.emit_for_test(SessionPowerEvent::ScreenLocked);
        monitor.emit_for_test(SessionPowerEvent::SystemSleep);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                SessionPowerEvent::ScreenLocked,
                SessionPowerEvent::SystemSleep
            ]
        );
        assert_eq!(
            revoke_reason_for_power_event(SessionPowerEvent::ScreenLocked),
            RevokeReason::HostLockOrSleep
        );

        monitor.stop();
        monitor.emit_for_test(SessionPowerEvent::ScreenLocked);
        assert_eq!(events.lock().unwrap().len(), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_native_session_power_monitor_starts_and_stops_cleanly() {
        let mut monitor = SessionPowerMonitor::start(Arc::new(|_ev| {}))
            .expect("macOS CFRunLoop/IOKit monitor start");
        monitor.stop();
    }

    #[test]
    fn lock_or_sleep_event_drives_l3_to_l1_atomic_revoke_and_releases_keys() {
        use ll_proto::{CtrlReliableMsg, DisplayBounds, DisplayCoordSpace, Platform, SCOPE_KM};
        use ll_room::{GuardStatus, RemoteGuard};

        use crate::mock::{execute_guard_action, execute_releases, MockInputInjector};

        let guard = Arc::new(Mutex::new(RemoteGuard::new()));
        let injector = Arc::new(MockInputInjector::new(Platform::Macos));
        let share_stopped = Arc::new(AtomicBool::new(false));

        {
            let mut g = guard.lock().unwrap();
            g.set_hotkey_registered(true);
            let disp = DisplayBounds {
                x: 0,
                y: 0,
                width: 1728,
                height: 1117,
                coord_space: DisplayCoordSpace::MacGlobalPt,
            };
            let (ep, _) = g
                .activate("peerB".into(), SCOPE_KM, SCOPE_KM, Some(disp), 1_000)
                .unwrap();
            let down = CtrlReliableMsg::Key {
                control_epoch: ep,
                seq: 1,
                down: true,
                code: "KeyW".into(),
                repeat: false,
                smart_cross_os_map: false,
            };
            let act = g.handle_reliable(&"peerB".into(), &down, 1_050).unwrap();
            execute_guard_action(injector.as_ref(), &act).unwrap();
        }
        assert!(injector.has_any_held_input());

        let g_cb = Arc::clone(&guard);
        let inj_cb = Arc::clone(&injector);
        let stop_cb = Arc::clone(&share_stopped);
        let monitor = SessionPowerMonitor::new_mock(Arc::new(move |ev| {
            let reason = revoke_reason_for_power_event(ev);
            let (_ep, releases) = g_cb.lock().unwrap().revoke(reason);
            let errs = execute_releases(inj_cb.as_ref(), &releases);
            assert!(errs.is_empty());
            stop_cb.store(true, Ordering::SeqCst);
        }));

        monitor.emit_for_test(SessionPowerEvent::ScreenLocked);

        assert!(share_stopped.load(Ordering::SeqCst));
        assert_eq!(guard.lock().unwrap().status, GuardStatus::Idle);
        assert!(!injector.has_any_held_input());
    }
}
