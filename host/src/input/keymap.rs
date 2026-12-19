//! Maps a W3C `KeyboardEvent.code` (the physical key the browser reports,
//! e.g. `"KeyA"`, `"ArrowLeft"`) to the platform's raw keycode for
//! `enigo::Keyboard::raw` (see `docs/host-libs-api-notes.md`'s `enigo`
//! section and ARCHITECTURE.md §7): on macOS this is a `kVK_*` CGKeyCode, on
//! Windows a PS/2 Scan Code Set 1 scancode, and on Linux an X11 keycode
//! (Linux evdev keycode + 8). Layout (which character a key
//! produces) is not this module's concern -- `raw` sends the physical key,
//! and the OS applies whatever layout is active, exactly like a physical
//! keyboard would.

/// Translates a `KeyboardEvent.code` string to the current platform's raw
/// keycode. `None` for codes with no mapping on this platform (including
/// every code, always, on platforms other than macOS/Windows/Linux).
pub fn to_keycode(code: &str) -> Option<u16> {
    platform::to_keycode(code)
}

/// Splits a Windows PS/2 Scan Code Set 1 scancode (as produced by
/// `to_keycode` on Windows) into its base byte and whether it carries the
/// `0xE0` "extended key" prefix -- see `platform::windows::keyboard`, which
/// needs both parts to build the `SendInput` `KEYBDINPUT`.
pub fn scan_parts(scan: u16) -> (u16, bool) {
    if scan & 0xFF00 == 0xE000 {
        (scan & 0x00FF, true)
    } else {
        (scan, false)
    }
}

#[cfg(test)]
mod scan_parts_tests {
    use super::scan_parts;

    #[test]
    fn extended_scan_splits_off_the_e0_prefix() {
        assert_eq!(scan_parts(0xE04B), (0x4B, true));
    }

    #[test]
    fn plain_scan_is_returned_unchanged_with_no_extended_flag() {
        assert_eq!(scan_parts(0x4B), (0x4B, false));
        assert_eq!(scan_parts(0x1C), (0x1C, false));
    }
}

#[cfg(target_os = "macos")]
mod platform {
    /// `kVK_*` CGKeyCodes (see `HIToolbox/Events.h`). Values confirmed
    /// against the well-known Carbon keycode table; ARCHITECTURE.md's owner
    /// spot-checked `KeyA`/`Enter`/`ArrowLeft`/`MetaLeft`/`Numpad1` in
    /// `docs/host-libs-api-notes.md` before this table was written.
    pub(super) fn to_keycode(code: &str) -> Option<u16> {
        Some(match code {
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
            "MetaRight" => 0x36,
            "MetaLeft" => 0x37,
            "ShiftLeft" => 0x38,
            "CapsLock" => 0x39,
            "AltLeft" => 0x3A,
            "ControlLeft" => 0x3B,
            "ShiftRight" => 0x3C,
            "AltRight" => 0x3D,
            "ControlRight" => 0x3E,
            "NumpadDecimal" => 0x41,
            "NumpadMultiply" => 0x43,
            "NumpadAdd" => 0x45,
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
            "F5" => 0x60,
            "F6" => 0x61,
            "F7" => 0x62,
            "F3" => 0x63,
            "F8" => 0x64,
            "F9" => 0x65,
            "F11" => 0x67,
            "F13" => 0x69,
            "F16" => 0x6A,
            "F14" => 0x6B,
            "F10" => 0x6D,
            "F12" => 0x6F,
            "F15" => 0x71,
            "Insert" => 0x72, // kVK_Help; macOS keyboards have no true Insert key.
            "Home" => 0x73,
            "PageUp" => 0x74,
            "Delete" => 0x75, // kVK_ForwardDelete
            "F4" => 0x76,
            "End" => 0x77,
            "F2" => 0x78,
            "PageDown" => 0x79,
            "F1" => 0x7A,
            "ArrowLeft" => 0x7B,
            "ArrowRight" => 0x7C,
            "ArrowDown" => 0x7D,
            "ArrowUp" => 0x7E,
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::to_keycode;

        #[test]
        fn maps_the_spot_checked_keys() {
            assert_eq!(to_keycode("KeyA"), Some(0x00));
            assert_eq!(to_keycode("Enter"), Some(0x24));
            assert_eq!(to_keycode("ArrowLeft"), Some(0x7B));
            assert_eq!(to_keycode("MetaLeft"), Some(0x37));
            assert_eq!(to_keycode("Numpad1"), Some(0x53));
        }

        #[test]
        fn unknown_code_maps_to_none() {
            assert_eq!(to_keycode("Unknown"), None);
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    /// PS/2 Scan Code Set 1 scancodes (the set Windows `SendInput` with
    /// `KEYEVENTF_SCANCODE` expects). A handful of navigation/modifier keys
    /// share their base scan byte with a numpad key (e.g. `ArrowLeft` and
    /// `Numpad4` are both byte `0x4B`); on real hardware those are
    /// disambiguated by the "extended key" (`E0`) prefix, which this table
    /// encodes directly in the value's high byte (`0xE0xx`) for the
    /// navigation/modifier keys that carry it, leaving the corresponding
    /// numpad keys as plain `0x00xx`. `enigo::raw` does *not* honor an `E0`
    /// prefix -- on Windows it looks the scancode up in its own incomplete
    /// virtual-key table to decide the extended-key flag (see
    /// `docs/host-libs-api-notes.md`'s `enigo` section) -- so these values
    /// are sent by `crate::platform::windows::keyboard::send_scancode`
    /// (via `input::keymap::scan_parts`) instead of through `enigo`.
    /// `NumpadEnter` (`0xE01C`) and `Enter` (`0x1C`) are correctly
    /// distinguished this way.
    pub(super) fn to_keycode(code: &str) -> Option<u16> {
        Some(match code {
            "Escape" => 0x01,
            "Digit1" => 0x02,
            "Digit2" => 0x03,
            "Digit3" => 0x04,
            "Digit4" => 0x05,
            "Digit5" => 0x06,
            "Digit6" => 0x07,
            "Digit7" => 0x08,
            "Digit8" => 0x09,
            "Digit9" => 0x0A,
            "Digit0" => 0x0B,
            "Minus" => 0x0C,
            "Equal" => 0x0D,
            "Backspace" => 0x0E,
            "Tab" => 0x0F,
            "KeyQ" => 0x10,
            "KeyW" => 0x11,
            "KeyE" => 0x12,
            "KeyR" => 0x13,
            "KeyT" => 0x14,
            "KeyY" => 0x15,
            "KeyU" => 0x16,
            "KeyI" => 0x17,
            "KeyO" => 0x18,
            "KeyP" => 0x19,
            "BracketLeft" => 0x1A,
            "BracketRight" => 0x1B,
            "Enter" => 0x1C,
            "NumpadEnter" => 0xE01C,
            "ControlLeft" => 0x1D,
            "ControlRight" => 0xE01D,
            "KeyA" => 0x1E,
            "KeyS" => 0x1F,
            "KeyD" => 0x20,
            "KeyF" => 0x21,
            "KeyG" => 0x22,
            "KeyH" => 0x23,
            "KeyJ" => 0x24,
            "KeyK" => 0x25,
            "KeyL" => 0x26,
            "Semicolon" => 0x27,
            "Quote" => 0x28,
            "Backquote" => 0x29,
            "ShiftLeft" => 0x2A,
            "Backslash" => 0x2B,
            "KeyZ" => 0x2C,
            "KeyX" => 0x2D,
            "KeyC" => 0x2E,
            "KeyV" => 0x2F,
            "KeyB" => 0x30,
            "KeyN" => 0x31,
            "KeyM" => 0x32,
            "Comma" => 0x33,
            "Period" => 0x34,
            "Slash" => 0x35,
            "NumpadDivide" => 0xE035,
            "ShiftRight" => 0x36,
            "NumpadMultiply" => 0x37,
            "AltLeft" => 0x38,
            "AltRight" => 0xE038,
            "Space" => 0x39,
            "CapsLock" => 0x3A,
            "F1" => 0x3B,
            "F2" => 0x3C,
            "F3" => 0x3D,
            "F4" => 0x3E,
            "F5" => 0x3F,
            "F6" => 0x40,
            "F7" => 0x41,
            "F8" => 0x42,
            "F9" => 0x43,
            "F10" => 0x44,
            "Home" => 0xE047,
            "Numpad7" => 0x47,
            "ArrowUp" => 0xE048,
            "Numpad8" => 0x48,
            "PageUp" => 0xE049,
            "Numpad9" => 0x49,
            "NumpadSubtract" => 0x4A,
            "ArrowLeft" => 0xE04B,
            "Numpad4" => 0x4B,
            "Numpad5" => 0x4C,
            "ArrowRight" => 0xE04D,
            "Numpad6" => 0x4D,
            "NumpadAdd" => 0x4E,
            "End" => 0xE04F,
            "Numpad1" => 0x4F,
            "ArrowDown" => 0xE050,
            "Numpad2" => 0x50,
            "PageDown" => 0xE051,
            "Numpad3" => 0x51,
            "Insert" => 0xE052,
            "Numpad0" => 0x52,
            "Delete" => 0xE053,
            "NumpadDecimal" => 0x53,
            "IntlBackslash" => 0x56,
            "F11" => 0x57,
            "F12" => 0x58,
            "MetaLeft" => 0xE05B,
            "MetaRight" => 0xE05C,
            "ContextMenu" => 0xE05D,
            "PrintScreen" => 0xE037,
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::to_keycode;

        #[test]
        fn maps_the_spot_checked_keys() {
            assert_eq!(to_keycode("KeyA"), Some(0x1E));
            assert_eq!(to_keycode("Enter"), Some(0x1C));
            assert_eq!(to_keycode("ArrowLeft"), Some(0xE04B));
            assert_eq!(to_keycode("MetaLeft"), Some(0xE05B));
            assert_eq!(to_keycode("Numpad1"), Some(0x4F));
        }

        #[test]
        fn unknown_code_maps_to_none() {
            assert_eq!(to_keycode("Unknown"), None);
        }

        #[test]
        fn extended_keys_carry_e0_prefix_and_numpad_keys_do_not() {
            assert_eq!(to_keycode("Numpad4"), Some(0x4B));
            assert_eq!(to_keycode("ArrowLeft"), Some(0xE04B));
            assert_eq!(to_keycode("Enter"), Some(0x1C));
            assert_eq!(to_keycode("NumpadEnter"), Some(0xE01C));
            assert_eq!(to_keycode("NumpadDecimal"), Some(0x53));
            assert_eq!(to_keycode("Delete"), Some(0xE053));
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    /// X11 keycodes are Linux evdev keycodes + 8. The evdev values are the
    /// standard `KEY_*` constants from `linux/input-event-codes.h`.
    pub(super) fn to_keycode(code: &str) -> Option<u16> {
        Some(match code {
            "Escape" => 9,
            "Digit1" => 10,
            "Digit2" => 11,
            "Digit3" => 12,
            "Digit4" => 13,
            "Digit5" => 14,
            "Digit6" => 15,
            "Digit7" => 16,
            "Digit8" => 17,
            "Digit9" => 18,
            "Digit0" => 19,
            "Minus" => 20,
            "Equal" => 21,
            "Backspace" => 22,
            "Tab" => 23,
            "KeyQ" => 24,
            "KeyW" => 25,
            "KeyE" => 26,
            "KeyR" => 27,
            "KeyT" => 28,
            "KeyY" => 29,
            "KeyU" => 30,
            "KeyI" => 31,
            "KeyO" => 32,
            "KeyP" => 33,
            "BracketLeft" => 34,
            "BracketRight" => 35,
            "Enter" => 36,
            "ControlLeft" => 37,
            "KeyA" => 38,
            "KeyS" => 39,
            "KeyD" => 40,
            "KeyF" => 41,
            "KeyG" => 42,
            "KeyH" => 43,
            "KeyJ" => 44,
            "KeyK" => 45,
            "KeyL" => 46,
            "Semicolon" => 47,
            "Quote" => 48,
            "Backquote" => 49,
            "ShiftLeft" => 50,
            "Backslash" => 51,
            "KeyZ" => 52,
            "KeyX" => 53,
            "KeyC" => 54,
            "KeyV" => 55,
            "KeyB" => 56,
            "KeyN" => 57,
            "KeyM" => 58,
            "Comma" => 59,
            "Period" => 60,
            "Slash" => 61,
            "ShiftRight" => 62,
            "NumpadMultiply" => 63,
            "AltLeft" => 64,
            "Space" => 65,
            "CapsLock" => 66,
            "F1" => 67,
            "F2" => 68,
            "F3" => 69,
            "F4" => 70,
            "F5" => 71,
            "F6" => 72,
            "F7" => 73,
            "F8" => 74,
            "F9" => 75,
            "F10" => 76,
            "NumLock" => 77,
            "ScrollLock" => 78,
            "Numpad7" => 79,
            "Numpad8" => 80,
            "Numpad9" => 81,
            "NumpadSubtract" => 82,
            "Numpad4" => 83,
            "Numpad5" => 84,
            "Numpad6" => 85,
            "NumpadAdd" => 86,
            "Numpad1" => 87,
            "Numpad2" => 88,
            "Numpad3" => 89,
            "Numpad0" => 90,
            "NumpadDecimal" => 91,
            "IntlBackslash" => 94,
            "F11" => 95,
            "F12" => 96,
            "NumpadEnter" => 104,
            "ControlRight" => 105,
            "NumpadDivide" => 106,
            "PrintScreen" => 107,
            "AltRight" => 108,
            "Home" => 110,
            "ArrowUp" => 111,
            "PageUp" => 112,
            "ArrowLeft" => 113,
            "ArrowRight" => 114,
            "End" => 115,
            "ArrowDown" => 116,
            "PageDown" => 117,
            "Insert" => 118,
            "Delete" => 119,
            "NumpadEqual" => 125,
            "Pause" => 127,
            "MetaLeft" => 133,
            "MetaRight" => 134,
            "ContextMenu" => 135,
            "F13" => 191,
            "F14" => 192,
            "F15" => 193,
            "F16" => 194,
            "F17" => 195,
            "F18" => 196,
            "F19" => 197,
            "F20" => 198,
            "F21" => 199,
            "F22" => 200,
            "F23" => 201,
            "F24" => 202,
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::to_keycode;

        #[test]
        fn maps_the_spot_checked_keys() {
            assert_eq!(to_keycode("KeyA"), Some(38));
            assert_eq!(to_keycode("Enter"), Some(36));
            assert_eq!(to_keycode("Escape"), Some(9));
            assert_eq!(to_keycode("ArrowLeft"), Some(113));
            assert_eq!(to_keycode("Numpad1"), Some(87));
            assert_eq!(to_keycode("ControlLeft"), Some(37));
            assert_eq!(to_keycode("ControlRight"), Some(105));
            assert_eq!(to_keycode("MetaLeft"), Some(133));
            assert_eq!(to_keycode("Delete"), Some(119));
        }

        #[test]
        fn unknown_code_maps_to_none() {
            assert_eq!(to_keycode("Unknown"), None);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
mod platform {
    /// No real `Injector` backend exists on this platform (see
    /// `crate::input::NoopInjector`), so there's nothing meaningful to map
    /// to -- every code is unmapped.
    pub(super) fn to_keycode(_code: &str) -> Option<u16> {
        None
    }

    #[cfg(test)]
    mod tests {
        use super::to_keycode;

        #[test]
        fn every_code_is_unmapped() {
            assert_eq!(to_keycode("KeyA"), None);
            assert_eq!(to_keycode("Enter"), None);
        }
    }
}
