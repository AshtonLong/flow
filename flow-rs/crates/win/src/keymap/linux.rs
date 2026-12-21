//! evdev key codes (`linux/input-event-codes.h`) ↔ `KeyId`. The kernel reports
//! physical keys, so the ids follow the US names of the positions, whatever the
//! layout, and NumLock never changes what a numpad key reports. Keys that have
//! no id on Windows (the numpad's operators and decimal point, media keys, the
//! extra ISO key, left and right click) have none here either.

use evdev::KeyCode;

/// Every key the hook reports. Where two codes share an id (the main and the
/// numpad Enter), the first is the one that gets injected.
#[rustfmt::skip]
const KEYS: [(KeyCode, &str); 113] = [
    // Sided modifiers.
    (KeyCode::KEY_LEFTCTRL, "LCtrl"), (KeyCode::KEY_RIGHTCTRL, "RCtrl"),
    (KeyCode::KEY_LEFTALT, "LAlt"), (KeyCode::KEY_RIGHTALT, "RAlt"),
    (KeyCode::KEY_LEFTSHIFT, "LShift"), (KeyCode::KEY_RIGHTSHIFT, "RShift"),
    (KeyCode::KEY_LEFTMETA, "LWin"), (KeyCode::KEY_RIGHTMETA, "RWin"),
    // Letters.
    (KeyCode::KEY_A, "A"), (KeyCode::KEY_B, "B"), (KeyCode::KEY_C, "C"), (KeyCode::KEY_D, "D"),
    (KeyCode::KEY_E, "E"), (KeyCode::KEY_F, "F"), (KeyCode::KEY_G, "G"), (KeyCode::KEY_H, "H"),
    (KeyCode::KEY_I, "I"), (KeyCode::KEY_J, "J"), (KeyCode::KEY_K, "K"), (KeyCode::KEY_L, "L"),
    (KeyCode::KEY_M, "M"), (KeyCode::KEY_N, "N"), (KeyCode::KEY_O, "O"), (KeyCode::KEY_P, "P"),
    (KeyCode::KEY_Q, "Q"), (KeyCode::KEY_R, "R"), (KeyCode::KEY_S, "S"), (KeyCode::KEY_T, "T"),
    (KeyCode::KEY_U, "U"), (KeyCode::KEY_V, "V"), (KeyCode::KEY_W, "W"), (KeyCode::KEY_X, "X"),
    (KeyCode::KEY_Y, "Y"), (KeyCode::KEY_Z, "Z"),
    // Digits.
    (KeyCode::KEY_0, "0"), (KeyCode::KEY_1, "1"), (KeyCode::KEY_2, "2"), (KeyCode::KEY_3, "3"),
    (KeyCode::KEY_4, "4"), (KeyCode::KEY_5, "5"), (KeyCode::KEY_6, "6"), (KeyCode::KEY_7, "7"),
    (KeyCode::KEY_8, "8"), (KeyCode::KEY_9, "9"),
    // Function keys.
    (KeyCode::KEY_F1, "F1"), (KeyCode::KEY_F2, "F2"), (KeyCode::KEY_F3, "F3"), (KeyCode::KEY_F4, "F4"),
    (KeyCode::KEY_F5, "F5"), (KeyCode::KEY_F6, "F6"), (KeyCode::KEY_F7, "F7"), (KeyCode::KEY_F8, "F8"),
    (KeyCode::KEY_F9, "F9"), (KeyCode::KEY_F10, "F10"), (KeyCode::KEY_F11, "F11"), (KeyCode::KEY_F12, "F12"),
    (KeyCode::KEY_F13, "F13"), (KeyCode::KEY_F14, "F14"), (KeyCode::KEY_F15, "F15"), (KeyCode::KEY_F16, "F16"),
    (KeyCode::KEY_F17, "F17"), (KeyCode::KEY_F18, "F18"), (KeyCode::KEY_F19, "F19"), (KeyCode::KEY_F20, "F20"),
    (KeyCode::KEY_F21, "F21"), (KeyCode::KEY_F22, "F22"), (KeyCode::KEY_F23, "F23"), (KeyCode::KEY_F24, "F24"),
    // Numpad digits.
    (KeyCode::KEY_KP0, "Numpad0"), (KeyCode::KEY_KP1, "Numpad1"), (KeyCode::KEY_KP2, "Numpad2"),
    (KeyCode::KEY_KP3, "Numpad3"), (KeyCode::KEY_KP4, "Numpad4"), (KeyCode::KEY_KP5, "Numpad5"),
    (KeyCode::KEY_KP6, "Numpad6"), (KeyCode::KEY_KP7, "Numpad7"), (KeyCode::KEY_KP8, "Numpad8"),
    (KeyCode::KEY_KP9, "Numpad9"),
    // Named keys.
    (KeyCode::KEY_SPACE, "Space"), (KeyCode::KEY_ESC, "Esc"),
    (KeyCode::KEY_ENTER, "Enter"), (KeyCode::KEY_KPENTER, "Enter"),
    (KeyCode::KEY_TAB, "Tab"), (KeyCode::KEY_BACKSPACE, "Backspace"),
    (KeyCode::KEY_DELETE, "Delete"), (KeyCode::KEY_INSERT, "Insert"),
    (KeyCode::KEY_HOME, "Home"), (KeyCode::KEY_END, "End"),
    (KeyCode::KEY_PAGEUP, "PageUp"), (KeyCode::KEY_PAGEDOWN, "PageDown"),
    (KeyCode::KEY_UP, "Up"), (KeyCode::KEY_DOWN, "Down"),
    (KeyCode::KEY_LEFT, "Left"), (KeyCode::KEY_RIGHT, "Right"),
    (KeyCode::KEY_CAPSLOCK, "CapsLock"), (KeyCode::KEY_SCROLLLOCK, "ScrollLock"),
    (KeyCode::KEY_NUMLOCK, "NumLock"), (KeyCode::KEY_SYSRQ, "PrintScreen"), (KeyCode::KEY_PAUSE, "Pause"),
    (KeyCode::KEY_MINUS, "Minus"), (KeyCode::KEY_EQUAL, "Equal"),
    (KeyCode::KEY_LEFTBRACE, "BracketLeft"), (KeyCode::KEY_RIGHTBRACE, "BracketRight"),
    (KeyCode::KEY_BACKSLASH, "Backslash"), (KeyCode::KEY_SEMICOLON, "Semicolon"),
    (KeyCode::KEY_APOSTROPHE, "Quote"), (KeyCode::KEY_COMMA, "Comma"), (KeyCode::KEY_DOT, "Period"),
    (KeyCode::KEY_SLASH, "Slash"), (KeyCode::KEY_GRAVE, "Backquote"),
    // Mouse buttons: the wheel, "back" and "forward".
    (KeyCode::BTN_MIDDLE, "Mouse3"), (KeyCode::BTN_SIDE, "Mouse4"), (KeyCode::BTN_EXTRA, "Mouse5"),
];

/// The key for an evdev key code.
pub fn key_id_from_evdev(code: KeyCode) -> Option<&'static str> {
    KEYS.iter().find(|(c, _)| *c == code).map(|(_, key)| *key)
}

/// The evdev codes that report a key id, the one to inject first. Empty for an unknown id.
pub fn evdev_codes(key: &str) -> impl Iterator<Item = KeyCode> + '_ {
    KEYS.iter().filter(move |(_, k)| *k == key).map(|(code, _)| *code)
}

/// Every evdev code that has a key id.
pub fn mapped_evdev_codes() -> impl Iterator<Item = KeyCode> {
    KEYS.iter().map(|(code, _)| *code)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use flow_core::hotkeys::{KEY_IDS, SIDED_MODIFIERS, parse_binding};

    use super::*;

    #[test]
    fn round_trips_every_key_id_through_its_evdev_code() {
        for key in KEY_IDS {
            let codes: Vec<KeyCode> = evdev_codes(key).collect();
            assert!(!codes.is_empty(), "{key} has no evdev code");
            for code in codes {
                assert_eq!(key_id_from_evdev(code), Some(key), "{key}");
            }
        }
    }

    #[test]
    fn lists_each_code_once_and_only_ids_the_binding_grammar_understands() {
        assert_eq!(mapped_evdev_codes().collect::<HashSet<_>>().len(), KEYS.len());
        for code in 0..=0x2ff {
            let Some(key) = key_id_from_evdev(KeyCode(code)) else { continue };
            assert!(KEY_IDS.contains(&key), "{key}");
            assert_eq!(parse_binding(key).map(|b| b.tokens), Some(vec![key.to_string()]));
        }
    }

    #[test]
    fn matches_the_kernel_constants() {
        // linux/input-event-codes.h
        for (code, key) in [
            (1, "Esc"),
            (28, "Enter"),
            (29, "LCtrl"),
            (30, "A"),
            (42, "LShift"),
            (47, "V"),
            (54, "RShift"),
            (56, "LAlt"),
            (57, "Space"),
            (87, "F11"),
            (97, "RCtrl"),
            (99, "PrintScreen"),
            (100, "RAlt"),
            (110, "Insert"),
            (125, "LWin"),
            (126, "RWin"),
            (183, "F13"),
            (194, "F24"),
        ] {
            assert_eq!(key_id_from_evdev(KeyCode(code)), Some(key), "{code}");
        }
    }

    #[test]
    fn reports_sided_modifiers_never_generic_ones() {
        for key in SIDED_MODIFIERS {
            assert_eq!(evdev_codes(key).count(), 1, "{key}");
        }
        for key in ["Ctrl", "Alt", "Shift", "Win", "toString", "", "a", "F25", "Mouse6"] {
            assert_eq!(evdev_codes(key).count(), 0, "{key}");
        }
    }

    #[test]
    fn maps_mouse_buttons_3_4_5_and_ignores_left_and_right_click() {
        assert_eq!(key_id_from_evdev(KeyCode::BTN_MIDDLE), Some("Mouse3"));
        assert_eq!(key_id_from_evdev(KeyCode::BTN_SIDE), Some("Mouse4"));
        assert_eq!(key_id_from_evdev(KeyCode::BTN_EXTRA), Some("Mouse5"));
        for code in [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_FORWARD, KeyCode::BTN_BACK] {
            assert_eq!(key_id_from_evdev(code), None);
        }
    }

    #[test]
    fn maps_the_numpad_digits_and_enter_but_no_operators() {
        assert_eq!(key_id_from_evdev(KeyCode::KEY_KP0), Some("Numpad0"));
        assert_eq!(key_id_from_evdev(KeyCode::KEY_KP9), Some("Numpad9"));
        // Both Enter keys are one id; the main one is injected.
        assert_eq!(key_id_from_evdev(KeyCode::KEY_KPENTER), Some("Enter"));
        assert_eq!(evdev_codes("Enter").collect::<Vec<_>>(), [KeyCode::KEY_ENTER, KeyCode::KEY_KPENTER]);
        for code in [KeyCode::KEY_KPDOT, KeyCode::KEY_KPASTERISK, KeyCode::KEY_KPPLUS, KeyCode::KEY_KPMINUS] {
            assert_eq!(key_id_from_evdev(code), None);
        }
    }

    #[test]
    fn returns_none_for_keys_without_an_id_including_the_mask_key() {
        for code in [
            KeyCode::KEY_RESERVED,
            KeyCode::KEY_UNKNOWN, // the Super mask key
            KeyCode::KEY_COMPOSE,
            KeyCode::KEY_MUTE,
            KeyCode::KEY_POWER,
            KeyCode::KEY_102ND,
            KeyCode(u16::MAX),
        ] {
            assert_eq!(key_id_from_evdev(code), None);
        }
    }
}
