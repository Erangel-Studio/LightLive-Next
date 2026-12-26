//! Virtual gamepad injector abstraction (`GamepadInjector`), deterministic
//! `MockGamepadInjector`, and `PlatformGamepadInjector` (Windows ViGEmBus probe +
//! macOS/Linux host unsupported status).

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use ll_proto::{ErrorCode, LlError};

use super::types::GamepadStateFrame;

/// Friendly Chinese install hint when Windows host lacks ViGEmBus.
pub const VIGEM_MISSING_HINT_ZH: &str =
    "未检测到 ViGEmBus 虚拟手柄驱动，请先安装 ViGEmBus 驱动后再启用虚拟手柄注入（安装完成后通常无需重启系统）";

/// Friendly Chinese hint when a non-Windows host attempts virtual Xbox gamepad injection.
pub const UNSUPPORTED_HOST_OS_HINT_ZH: &str =
    "当前主机系统暂不支持创建虚拟 Xbox 手柄（仅 Windows 主机配合 ViGEmBus 支持作为被控端接收手柄；macOS 端仍可连接本机手柄协助控制 Windows 主机）";

/// Host virtual gamepad driver availability status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GamepadDriverStatus {
    /// Virtual gamepad injection is ready on this host.
    Ready,
    /// Windows host does not have ViGEmBus installed.
    VigemMissing {
        hint: String,
    },
    DriverUnavailable {
        hint: String,
    },
    /// Host OS (e.g. macOS or Linux) does not support virtual Xbox gamepad injection.
    UnsupportedHostOs {
        host_os: String,
        hint: String,
    },
}

impl GamepadDriverStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    pub fn user_hint_zh(&self) -> Option<&str> {
        match self {
            Self::Ready => None,
            Self::VigemMissing { hint }
            | Self::DriverUnavailable { hint }
            | Self::UnsupportedHostOs { hint, .. } => Some(hint.as_str()),
        }
    }

    pub fn vigem_missing_default() -> Self {
        Self::VigemMissing {
            hint: VIGEM_MISSING_HINT_ZH.to_owned(),
        }
    }

    pub fn unsupported_host_default(host_os: impl Into<String>) -> Self {
        Self::UnsupportedHostOs {
            host_os: host_os.into(),
            hint: UNSUPPORTED_HOST_OS_HINT_ZH.to_owned(),
        }
    }
}

/// Port for plugging/unplugging virtual Xbox 360 controllers and submitting state frames.
pub trait GamepadInjector: Send + Sync {
    fn plug_in(&self, slot: u8) -> Result<(), LlError>;
    fn unplug(&self, slot: u8) -> Result<(), LlError>;
    fn submit_report(&self, frame: &GamepadStateFrame) -> Result<(), LlError>;
    fn driver_status(&self) -> GamepadDriverStatus;
}

/// Flushes watchdog-emitted neutral/centered frames without aborting on a single slot error.
pub fn apply_watchdog_frames(
    injector: &dyn GamepadInjector,
    frames: &[GamepadStateFrame],
) -> Vec<LlError> {
    let mut errors = Vec::new();
    for frame in frames {
        if let Err(err) = injector.submit_report(frame) {
            errors.push(err);
        }
    }
    errors
}

#[derive(Debug, Default)]
struct MockGamepadState {
    plugged_slots: BTreeSet<u8>,
    submitted_frames: Vec<GamepadStateFrame>,
    latest_by_slot: HashMap<u8, GamepadStateFrame>,
}

/// Deterministic in-memory [`GamepadInjector`] recording all plugged slots and submitted frames
/// for unit and E2E tests.
pub struct MockGamepadInjector {
    status: Mutex<GamepadDriverStatus>,
    state: Mutex<MockGamepadState>,
}

impl Default for MockGamepadInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl MockGamepadInjector {
    pub fn new() -> Self {
        Self::with_status(GamepadDriverStatus::Ready)
    }

    pub fn with_status(status: GamepadDriverStatus) -> Self {
        Self {
            status: Mutex::new(status),
            state: Mutex::new(MockGamepadState::default()),
        }
    }

    pub fn set_driver_status(&self, status: GamepadDriverStatus) {
        *self.status.lock().expect("mock status lock poisoned") = status;
    }

    pub fn plugged_slots(&self) -> Vec<u8> {
        self.state
            .lock()
            .expect("mock state lock poisoned")
            .plugged_slots
            .iter()
            .copied()
            .collect()
    }

    pub fn submitted_frames(&self) -> Vec<GamepadStateFrame> {
        self.state
            .lock()
            .expect("mock state lock poisoned")
            .submitted_frames
            .clone()
    }

    pub fn frames_for_slot(&self, slot: u8) -> Vec<GamepadStateFrame> {
        self.state
            .lock()
            .expect("mock state lock poisoned")
            .submitted_frames
            .iter()
            .copied()
            .filter(|f| f.slot == slot)
            .collect()
    }

    pub fn latest_frame(&self, slot: u8) -> Option<GamepadStateFrame> {
        self.state
            .lock()
            .expect("mock state lock poisoned")
            .latest_by_slot
            .get(&slot)
            .copied()
    }

    pub fn clear(&self) {
        let mut guard = self.state.lock().expect("mock state lock poisoned");
        guard.plugged_slots.clear();
        guard.submitted_frames.clear();
        guard.latest_by_slot.clear();
    }

    fn ensure_ready(&self) -> Result<(), LlError> {
        let status = self.driver_status();
        match status {
            GamepadDriverStatus::Ready => Ok(()),
            GamepadDriverStatus::VigemMissing { hint }
            | GamepadDriverStatus::DriverUnavailable { hint }
            | GamepadDriverStatus::UnsupportedHostOs { hint, .. } => {
                Err(LlError::with_detail(ErrorCode::InvalidState, hint))
            }
        }
    }
}

impl GamepadInjector for MockGamepadInjector {
    fn plug_in(&self, slot: u8) -> Result<(), LlError> {
        self.ensure_ready()?;
        if !GamepadStateFrame::is_valid_slot(slot) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("gamepad slot {} out of range 0..=3", slot),
            ));
        }
        let mut guard = self.state.lock().expect("mock state lock poisoned");
        guard.plugged_slots.insert(slot);
        guard
            .latest_by_slot
            .entry(slot)
            .or_insert_with(|| GamepadStateFrame::neutral(slot, 0));
        Ok(())
    }

    fn unplug(&self, slot: u8) -> Result<(), LlError> {
        if !GamepadStateFrame::is_valid_slot(slot) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("gamepad slot {} out of range 0..=3", slot),
            ));
        }
        let mut guard = self.state.lock().expect("mock state lock poisoned");
        guard.plugged_slots.remove(&slot);
        guard.latest_by_slot.remove(&slot);
        Ok(())
    }

    fn submit_report(&self, frame: &GamepadStateFrame) -> Result<(), LlError> {
        self.ensure_ready()?;
        if !GamepadStateFrame::is_valid_slot(frame.slot) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("gamepad slot {} out of range 0..=3", frame.slot),
            ));
        }
        let mut guard = self.state.lock().expect("mock state lock poisoned");
        if !guard.plugged_slots.contains(&frame.slot) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                format!("gamepad slot {} is not plugged in", frame.slot),
            ));
        }
        guard.submitted_frames.push(*frame);
        guard.latest_by_slot.insert(frame.slot, *frame);
        Ok(())
    }

    fn driver_status(&self) -> GamepadDriverStatus {
        self.status
            .lock()
            .expect("mock status lock poisoned")
            .clone()
    }
}

/// The Windows backend opens the bus and keeps a device handle per logical slot.
/// No controller is plugged when probing availability or constructing this object.
#[derive(Default)]
pub struct PlatformGamepadInjector {
    #[cfg(target_os = "windows")]
    devices: Mutex<HashMap<u8, vigem_client::Xbox360Wired<vigem_client::Client>>>,
}

impl PlatformGamepadInjector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requires a reachable driver of a compatible version, not a file on disk.
    pub fn is_vigem_driver_installed() -> bool {
        #[cfg(target_os = "windows")]
        {
            vigem_client::Client::connect().is_ok()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn validate(slot: u8) -> Result<(), LlError> {
        if !GamepadStateFrame::is_valid_slot(slot) {
            return Err(LlError::with_detail(
                ErrorCode::InvalidState,
                "gamepad slot outside 0..=3",
            ));
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(LlError::with_detail(
                ErrorCode::InvalidState,
                UNSUPPORTED_HOST_OS_HINT_ZH,
            ))
        }
        #[cfg(target_os = "windows")]
        {
            Ok(())
        }
    }
}

#[cfg(target_os = "windows")]
fn driver_error(err: vigem_client::Error) -> LlError {
    LlError::with_detail(ErrorCode::InvalidState, format!("ViGEmBus: {err}"))
}

impl GamepadInjector for PlatformGamepadInjector {
    fn plug_in(&self, slot: u8) -> Result<(), LlError> {
        Self::validate(slot)?;
        #[cfg(target_os = "windows")]
        {
            let mut devices = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            if let std::collections::hash_map::Entry::Vacant(entry) = devices.entry(slot) {
                let client = vigem_client::Client::connect().map_err(driver_error)?;
                let mut device =
                    vigem_client::Xbox360Wired::new(client, vigem_client::TargetId::XBOX360_WIRED);
                device.plugin().map_err(driver_error)?;
                // Never wait indefinitely for hardware readiness under this lock.
                // Until it is ready, update returns a driver error, not fake success.
                entry.insert(device);
            }
        }
        Ok(())
    }

    fn unplug(&self, slot: u8) -> Result<(), LlError> {
        Self::validate(slot)?;
        #[cfg(target_os = "windows")]
        {
            let mut devices = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(device) = devices.get_mut(&slot) {
                device.unplug().map_err(driver_error)?;
                devices.remove(&slot);
            }
        }
        Ok(())
    }

    fn submit_report(&self, frame: &GamepadStateFrame) -> Result<(), LlError> {
        Self::validate(frame.slot)?;
        #[cfg(target_os = "windows")]
        {
            let mut devices = self.devices.lock().unwrap_or_else(|e| e.into_inner());
            let device = devices.get_mut(&frame.slot).ok_or_else(|| {
                LlError::with_detail(ErrorCode::InvalidState, "gamepad slot not plugged")
            })?;
            device
                .update(&vigem_client::XGamepad {
                    buttons: vigem_client::XButtons { raw: frame.buttons },
                    left_trigger: frame.lt,
                    right_trigger: frame.rt,
                    thumb_lx: frame.lx,
                    thumb_ly: frame.ly,
                    thumb_rx: frame.rx,
                    thumb_ry: frame.ry,
                })
                .map_err(driver_error)?;
        }
        Ok(())
    }

    fn driver_status(&self) -> GamepadDriverStatus {
        #[cfg(target_os = "windows")]
        {
            match vigem_client::Client::connect() {
                Ok(_) => GamepadDriverStatus::Ready,
                Err(vigem_client::Error::BusNotFound) => {
                    GamepadDriverStatus::vigem_missing_default()
                }
                Err(e) => GamepadDriverStatus::DriverUnavailable {
                    hint: format!("无法使用 ViGEmBus 驱动：{e}"),
                },
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            GamepadDriverStatus::unsupported_host_default(std::env::consts::OS)
        }
    }
}

/// Constructs the host platform's virtual [`GamepadInjector`].
pub fn create_platform_gamepad_injector() -> Box<dyn GamepadInjector> {
    Box::new(PlatformGamepadInjector::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gamepad::types::buttons;

    #[test]
    fn mock_injector_records_slots_and_reports_deterministically() {
        let mock = MockGamepadInjector::new();
        assert_eq!(mock.driver_status(), GamepadDriverStatus::Ready);

        // Submitting before plug_in fails cleanly.
        let frame0 = GamepadStateFrame {
            slot: 0,
            seq: 1,
            buttons: buttons::A,
            lx: 10_000,
            ..GamepadStateFrame::default()
        };
        assert!(mock.submit_report(&frame0).is_err());

        mock.plug_in(0).unwrap();
        mock.plug_in(2).unwrap();
        assert_eq!(mock.plugged_slots(), vec![0, 2]);

        mock.submit_report(&frame0).unwrap();
        assert_eq!(mock.latest_frame(0), Some(frame0));
        assert_eq!(mock.frames_for_slot(0), vec![frame0]);
        assert!(mock.frames_for_slot(2).is_empty());

        mock.unplug(0).unwrap();
        assert_eq!(mock.plugged_slots(), vec![2]);
        assert_eq!(mock.latest_frame(0), None);
    }

    #[test]
    fn mock_injector_surfaces_vigem_missing_hint() {
        let mock = MockGamepadInjector::with_status(GamepadDriverStatus::vigem_missing_default());
        assert!(!mock.driver_status().is_ready());
        assert!(mock
            .driver_status()
            .user_hint_zh()
            .unwrap()
            .contains("ViGEmBus"));
        assert!(mock.plug_in(0).is_err());
    }

    #[test]
    fn platform_injector_reports_expected_host_status() {
        let platform = PlatformGamepadInjector::new();
        #[cfg(not(target_os = "windows"))]
        {
            match platform.driver_status() {
                GamepadDriverStatus::UnsupportedHostOs { host_os, hint } => {
                    assert_eq!(host_os, std::env::consts::OS);
                    assert!(hint.contains("Windows"));
                }
                other => panic!("expected UnsupportedHostOs on non-Windows, got {other:?}"),
            }
            assert!(platform.plug_in(0).is_err());
        }
        #[cfg(target_os = "windows")]
        {
            let status = platform.driver_status();
            assert!(matches!(
                status,
                GamepadDriverStatus::Ready
                    | GamepadDriverStatus::VigemMissing { .. }
                    | GamepadDriverStatus::DriverUnavailable { .. }
            ));
        }
    }
}
