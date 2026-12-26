//! Complete Web `KeyboardEvent.code` mapping to Windows hardware scan codes
//! (Set 1 with explicit `KEYEVENTF_EXTENDEDKEY` flags) and macOS `CGKeyCode`,
//! plus Win <-> Mac smart modifier remapping.

use ll_proto::Platform;

/// Windows PS/2 Set-1 hardware scan code paired with the `KEYEVENTF_EXTENDEDKEY` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinScanCode {
    pub scancode: u16,
    pub extended: bool,
}

impl WinScanCode {
    pub const fn new(scancode: u16, extended: bool) -> Self {
        Self { scancode, extended }
    }
}

/// Resolve the requested modifier mapping against the authenticated endpoints.
/// A matching OS or relative mouse mode always uses raw physical scancodes.
pub fn should_smart_map(
    controller: Platform,
    host: Platform,
    requested: bool,
    relative: bool,
) -> bool {
    requested && !relative && controller != host
}

/// Can this native platform inject the physical code? The modifier remapping
/// is a permutation of supported Ctrl/Meta codes and does not change support.
pub fn is_supported_key(code: &str, host: Platform) -> bool {
    match host {
        Platform::Macos => web_code_to_mac_keycode(code).is_some(),
        Platform::Windows => web_code_to_win_scancode(code).is_some(),
    }
}

/// Cross-OS smart modifier mapper (docs/06-Detailed-Design.md § 5.3.2).
///
/// - When `smart_cross_os_map == true` (cross-OS productivity / absolute cursor mode),
///   swaps `MetaLeft/Right` <-> `ControlLeft/Right` so Mac `Cmd+C/V` maps cleanly to
///   Windows `Ctrl+C/V` (preventing Windows Start Menu popups) and vice versa.
/// - When `smart_cross_os_map == false` (same-OS or game relative mouse lock mode),
///   passes the raw physical `code` untouched.
pub fn map_key_code_cross_os(
    code: &str,
    smart_cross_os_map: bool,
    _host_platform: Platform,
) -> &str {
    if !smart_cross_os_map {
        return code;
    }
    match code {
        "MetaLeft" => "ControlLeft",
        "MetaRight" => "ControlRight",
        "ControlLeft" => "MetaLeft",
        "ControlRight" => "MetaRight",
        _ => code,
    }
}

/// Maps a W3C `KeyboardEvent.code` string to a Windows Set-1 hardware scan code.
///
/// Explicitly sets `extended = true` (`KEYEVENTF_EXTENDEDKEY`) for:
/// - `ArrowUp`, `ArrowDown`, `ArrowLeft`, `ArrowRight`
/// - `Home`, `End`, `PageUp`, `PageDown`, `Insert`, `Delete`
/// - `ControlRight`, `AltRight`
/// - `MetaLeft`, `MetaRight`, `ContextMenu`
/// - `NumpadDivide`, `NumpadEnter`, `NumLock`, `PrintScreen`
pub fn web_code_to_win_scancode(code: &str) -> Option<WinScanCode> {
    let (scancode, extended) = match code {
        // Row 0: Escape & Function keys
        "Escape" => (0x01, false),
        "F1" => (0x3B, false),
        "F2" => (0x3C, false),
        "F3" => (0x3D, false),
        "F4" => (0x3E, false),
        "F5" => (0x3F, false),
        "F6" => (0x40, false),
        "F7" => (0x41, false),
        "F8" => (0x42, false),
        "F9" => (0x43, false),
        "F10" => (0x44, false),
        "F11" => (0x57, false),
        "F12" => (0x58, false),

        // Digits & top-row punctuation
        "Backquote" => (0x29, false),
        "Digit1" => (0x02, false),
        "Digit2" => (0x03, false),
        "Digit3" => (0x04, false),
        "Digit4" => (0x05, false),
        "Digit5" => (0x06, false),
        "Digit6" => (0x07, false),
        "Digit7" => (0x08, false),
        "Digit8" => (0x09, false),
        "Digit9" => (0x0A, false),
        "Digit0" => (0x0B, false),
        "Minus" => (0x0C, false),
        "Equal" => (0x0D, false),
        "Backspace" => (0x0E, false),

        // QWERTY row
        "Tab" => (0x0F, false),
        "KeyQ" => (0x10, false),
        "KeyW" => (0x11, false),
        "KeyE" => (0x12, false),
        "KeyR" => (0x13, false),
        "KeyT" => (0x14, false),
        "KeyY" => (0x15, false),
        "KeyU" => (0x16, false),
        "KeyI" => (0x17, false),
        "KeyO" => (0x18, false),
        "KeyP" => (0x19, false),
        "BracketLeft" => (0x1A, false),
        "BracketRight" => (0x1B, false),
        "Backslash" => (0x2B, false),

        // ASDF row
        "CapsLock" => (0x3A, false),
        "KeyA" => (0x1E, false),
        "KeyS" => (0x1F, false),
        "KeyD" => (0x20, false),
        "KeyF" => (0x21, false),
        "KeyG" => (0x22, false),
        "KeyH" => (0x23, false),
        "KeyJ" => (0x24, false),
        "KeyK" => (0x25, false),
        "KeyL" => (0x26, false),
        "Semicolon" => (0x27, false),
        "Quote" => (0x28, false),
        "Enter" => (0x1C, false),

        // ZXCV row
        "ShiftLeft" => (0x2A, false),
        "IntlBackslash" => (0x56, false),
        "KeyZ" => (0x2C, false),
        "KeyX" => (0x2D, false),
        "KeyC" => (0x2E, false),
        "KeyV" => (0x2F, false),
        "KeyB" => (0x30, false),
        "KeyN" => (0x31, false),
        "KeyM" => (0x32, false),
        "Comma" => (0x33, false),
        "Period" => (0x34, false),
        "Slash" => (0x35, false),
        "ShiftRight" => (0x36, false),

        // Bottom modifier row
        "ControlLeft" => (0x1D, false),
        "MetaLeft" => (0x5B, true),
        "AltLeft" => (0x38, false),
        "Space" => (0x39, false),
        "AltRight" => (0x38, true),
        "MetaRight" => (0x5C, true),
        "ContextMenu" => (0x5D, true),
        "ControlRight" => (0x1D, true),

        // System & navigation cluster (extended)
        "PrintScreen" => (0x37, true),
        "ScrollLock" => (0x46, false),
        "Pause" => (0x45, false),
        "Insert" => (0x52, true),
        "Home" => (0x47, true),
        "PageUp" => (0x49, true),
        "Delete" => (0x53, true),
        "End" => (0x4F, true),
        "PageDown" => (0x51, true),

        // Arrow keys (MUST be extended)
        "ArrowUp" => (0x48, true),
        "ArrowLeft" => (0x4B, true),
        "ArrowDown" => (0x50, true),
        "ArrowRight" => (0x4D, true),

        // Numpad
        "NumLock" => (0x45, true),
        "NumpadDivide" => (0x35, true),
        "NumpadMultiply" => (0x37, false),
        "NumpadSubtract" => (0x4A, false),
        "NumpadAdd" => (0x4E, false),
        "NumpadEnter" => (0x1C, true),
        "Numpad7" => (0x47, false),
        "Numpad8" => (0x48, false),
        "Numpad9" => (0x49, false),
        "Numpad4" => (0x4B, false),
        "Numpad5" => (0x4C, false),
        "Numpad6" => (0x4D, false),
        "Numpad1" => (0x4F, false),
        "Numpad2" => (0x50, false),
        "Numpad3" => (0x51, false),
        "Numpad0" => (0x52, false),
        "NumpadDecimal" => (0x53, false),

        _ => return None,
    };
    Some(WinScanCode::new(scancode, extended))
}

/// Maps a W3C `KeyboardEvent.code` string to a macOS Carbon / CoreGraphics `CGKeyCode`.
pub fn web_code_to_mac_keycode(code: &str) -> Option<u16> {
    let keycode = match code {
        // Letters (ANSI virtual keycodes from HIToolbox/Events.h)
        "KeyA" => 0x00,
        "KeyS" => 0x01,
        "KeyD" => 0x02,
        "KeyF" => 0x03,
        "KeyH" => 0x04,
        "KeyG" => 0x05,
        "KeyZ" => 0x06,
        "KeyX" => 0x07,
        "KeyC" => 0x08,
        "KeyV" => 0x09,
        "IntlBackslash" => 0x0A,
        "KeyB" => 0x0B,
        "KeyQ" => 0x0C,
        "KeyW" => 0x0D,
        "KeyE" => 0x0E,
        "KeyR" => 0x0F,
        "KeyY" => 0x10,
        "KeyT" => 0x11,
        "Digit1" => 0x12,
        "Digit2" => 0x13,
        "Digit3" => 0x14,
        "Digit4" => 0x15,
        "Digit6" => 0x16,
        "Digit5" => 0x17,
        "Equal" => 0x18,
        "Digit9" => 0x19,
        "Digit7" => 0x1A,
        "Minus" => 0x1B,
        "Digit8" => 0x1C,
        "Digit0" => 0x1D,
        "BracketRight" => 0x1E,
        "KeyO" => 0x1F,
        "KeyU" => 0x20,
        "BracketLeft" => 0x21,
        "KeyI" => 0x22,
        "KeyP" => 0x23,
        "Enter" => 0x24,
        "KeyL" => 0x25,
        "KeyJ" => 0x26,
        "Quote" => 0x27,
        "KeyK" => 0x28,
        "Semicolon" => 0x29,
        "Backslash" => 0x2A,
        "Comma" => 0x2B,
        "Slash" => 0x2C,
        "KeyN" => 0x2D,
        "KeyM" => 0x2E,
        "Period" => 0x2F,
        "Tab" => 0x30,
        "Space" => 0x31,
        "Backquote" => 0x32,
        "Backspace" => 0x33,
        "Escape" => 0x35,

        // Modifiers
        "MetaRight" => 0x36,
        "MetaLeft" => 0x37,
        "ShiftLeft" => 0x38,
        "CapsLock" => 0x39,
        "AltLeft" => 0x3A,
        "ControlLeft" => 0x3B,
        "ShiftRight" => 0x3C,
        "AltRight" => 0x3D,
        "ControlRight" => 0x3E,

        // Function keys
        "F1" => 0x7A,
        "F2" => 0x78,
        "F3" => 0x63,
        "F4" => 0x76,
        "F5" => 0x60,
        "F6" => 0x61,
        "F7" => 0x62,
        "F8" => 0x64,
        "F9" => 0x65,
        "F10" => 0x6D,
        "F11" => 0x67,
        "F12" => 0x6F,

        // Navigation & editing
        "Insert" => 0x72,
        "Home" => 0x73,
        "PageUp" => 0x74,
        "Delete" => 0x75,
        "End" => 0x77,
        "PageDown" => 0x79,
        "ArrowLeft" => 0x7B,
        "ArrowRight" => 0x7C,
        "ArrowDown" => 0x7D,
        "ArrowUp" => 0x7E,

        // Numpad
        "NumpadDecimal" => 0x41,
        "NumpadMultiply" => 0x43,
        "NumpadAdd" => 0x45,
        "NumLock" => 0x47,
        "NumpadDivide" => 0x4B,
        "NumpadEnter" => 0x4C,
        "NumpadSubtract" => 0x4E,
        "Numpad0" => 0x52,
        "Numpad1" => 0x53,
        "Numpad2" => 0x54,
        "Numpad3" => 0x55,
        "Numpad4" => 0x56,
        "Numpad5" => 0x57,
        "Numpad6" => 0x58,
        "Numpad7" => 0x59,
        "Numpad8" => 0x5B,
        "Numpad9" => 0x5C,

        _ => return None,
    };
    Some(keycode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_extended_keys_all_marked_extended() {
        let must_be_extended = [
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Insert",
            "Delete",
            "ControlRight",
            "AltRight",
            "MetaLeft",
            "MetaRight",
            "NumpadDivide",
            "NumpadEnter",
        ];

        for code in must_be_extended {
            let sc = web_code_to_win_scancode(code)
                .unwrap_or_else(|| panic!("missing win scancode for {code}"));
            assert!(
                sc.extended,
                "expected KEYEVENTF_EXTENDEDKEY (extended=true) for {code}, got {sc:?}"
            );
        }

        // Counter-checks: non-extended twin keys must NOT set extended=true
        let must_not_be_extended = [
            "Enter",
            "ControlLeft",
            "AltLeft",
            "ShiftLeft",
            "ShiftRight",
            "Slash",
            "KeyW",
            "KeyA",
            "KeyS",
            "KeyD",
            "Space",
            "Escape",
            "Numpad0",
            "Numpad5",
            "F1",
            "F12",
        ];
        for code in must_not_be_extended {
            let sc = web_code_to_win_scancode(code)
                .unwrap_or_else(|| panic!("missing win scancode for {code}"));
            assert!(
                !sc.extended,
                "expected extended=false for {code}, got {sc:?}"
            );
        }
    }

    #[test]
    fn all_letters_digits_function_keys_and_punctuation_mapped_on_both_os() {
        let mut codes: Vec<String> = Vec::new();
        for c in b'A'..=b'Z' {
            codes.push(format!("Key{}", c as char));
        }
        for d in 0..=9 {
            codes.push(format!("Digit{d}"));
            codes.push(format!("Numpad{d}"));
        }
        for f in 1..=12 {
            codes.push(format!("F{f}"));
        }
        for extra in [
            "Enter",
            "Escape",
            "Backspace",
            "Tab",
            "Space",
            "ShiftLeft",
            "ShiftRight",
            "ControlLeft",
            "ControlRight",
            "AltLeft",
            "AltRight",
            "MetaLeft",
            "MetaRight",
            "ArrowUp",
            "ArrowDown",
            "ArrowLeft",
            "ArrowRight",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Insert",
            "Delete",
            "NumpadEnter",
            "NumpadDivide",
            "Minus",
            "Equal",
            "BracketLeft",
            "BracketRight",
            "Backslash",
            "Semicolon",
            "Quote",
            "Backquote",
            "Comma",
            "Period",
            "Slash",
        ] {
            codes.push(extra.to_owned());
        }

        for code in &codes {
            assert!(
                web_code_to_win_scancode(code).is_some(),
                "missing Windows mapping for {code}"
            );
            assert!(
                web_code_to_mac_keycode(code).is_some(),
                "missing macOS mapping for {code}"
            );
        }
        assert!(web_code_to_win_scancode("UnknownKeyXYZ").is_none());
        assert!(web_code_to_mac_keycode("UnknownKeyXYZ").is_none());
    }

    #[test]
    fn smart_mapping_only_applies_to_cross_os_absolute_control() {
        for controller in [Platform::Macos, Platform::Windows] {
            for host in [Platform::Macos, Platform::Windows] {
                for requested in [false, true] {
                    for relative in [false, true] {
                        let map = should_smart_map(controller, host, requested, relative);
                        assert_eq!(map, requested && !relative && controller != host);
                        assert_eq!(
                            map_key_code_cross_os("MetaLeft", map, host),
                            if map { "ControlLeft" } else { "MetaLeft" }
                        );
                        assert_eq!(
                            map_key_code_cross_os("ControlRight", map, host),
                            if map { "MetaRight" } else { "ControlRight" }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn key_support_is_native_platform_specific() {
        for host in [Platform::Macos, Platform::Windows] {
            for supported in ["ControlLeft", "MetaRight", "KeyC", "Enter", "IntlBackslash"] {
                assert!(is_supported_key(supported, host));
            }
            assert!(!is_supported_key("UnknownKeyXYZ", host));
        }
        assert!(is_supported_key("ContextMenu", Platform::Windows));
        assert!(!is_supported_key("ContextMenu", Platform::Macos));
    }

    #[test]
    fn cross_os_modifier_mapping_vs_game_raw_passthrough() {
        // Productivity mode (smart_cross_os_map = true): Meta <-> Control swapped cleanly
        assert_eq!(
            map_key_code_cross_os("MetaLeft", true, Platform::Windows),
            "ControlLeft"
        );
        assert_eq!(
            map_key_code_cross_os("MetaRight", true, Platform::Windows),
            "ControlRight"
        );
        assert_eq!(
            map_key_code_cross_os("ControlLeft", true, Platform::Macos),
            "MetaLeft"
        );
        assert_eq!(
            map_key_code_cross_os("ControlRight", true, Platform::Macos),
            "MetaRight"
        );
        assert_eq!(
            map_key_code_cross_os("KeyC", true, Platform::Windows),
            "KeyC"
        );

        // Game relative mouse mode (smart_cross_os_map = false): raw passthrough untouched
        assert_eq!(
            map_key_code_cross_os("MetaLeft", false, Platform::Windows),
            "MetaLeft"
        );
        assert_eq!(
            map_key_code_cross_os("ControlLeft", false, Platform::Macos),
            "ControlLeft"
        );
        assert_eq!(
            map_key_code_cross_os("ControlRight", false, Platform::Windows),
            "ControlRight"
        );
    }
}
