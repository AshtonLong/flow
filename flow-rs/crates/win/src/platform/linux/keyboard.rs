//! The virtual keyboard, and which keys to press on it.

use std::io;
use std::thread;
use std::time::{Duration, Instant};

use evdev::uinput::VirtualDevice;
use evdev::{AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::ConnectionExt;

use super::VIRTUAL_KEYBOARD_NAME;
use crate::injected::shortcut_keys;
use crate::keymap::evdev_codes;

/// A compositor needs this long to notice a new keyboard; keys sent sooner are lost.
const DEVICE_SETTLE: Duration = Duration::from_millis(200);

/// X key codes are the kernel's plus 8.
const X_KEYCODE_OFFSET: u16 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stroke {
    pub code: KeyCode,
    pub down: bool,
}

impl Stroke {
    pub fn down(code: KeyCode) -> Self {
        Self { code, down: true }
    }

    pub fn up(code: KeyCode) -> Self {
        Self { code, down: false }
    }
}

/// Keys the virtual keyboard has: the typing keys of any layout, F13–F24 and the
/// mask key. Having the whole main block is what makes udev class it as a
/// keyboard; no power key, or logind would watch it as a power button.
pub(super) fn is_registered(code: KeyCode) -> bool {
    matches!(code.0, 1..=127 | 183..=194) && code != KeyCode::KEY_POWER || code == KeyCode::KEY_UNKNOWN
}

pub(super) struct VirtualKeyboard {
    device: VirtualDevice,
    ready_at: Instant,
}

impl VirtualKeyboard {
    pub fn create() -> io::Result<Self> {
        let keys: AttributeSet<KeyCode> = (0..=0xff).map(KeyCode).filter(|code| is_registered(*code)).collect();
        // "FL", "OW".
        let id = InputId::new(BusType::BUS_VIRTUAL, 0x464c, 0x4f57, 1);
        let device = VirtualDevice::builder()?.name(VIRTUAL_KEYBOARD_NAME).input_id(id).with_keys(&keys)?.build()?;
        Ok(Self { device, ready_at: Instant::now() + DEVICE_SETTLE })
    }

    /// Wait before checking the session lock, so a lock during startup wins.
    pub fn wait_until_ready(&self) {
        thread::sleep(self.ready_at.saturating_duration_since(Instant::now()));
    }

    /// Sends key events, each as a report of its own: a press and a release in
    /// one report would be simultaneous.
    pub fn send(&mut self, strokes: &[Stroke]) -> io::Result<()> {
        let mut result = Ok(());
        let mut held: Vec<KeyCode> = Vec::new();
        for stroke in strokes {
            result = self.emit(*stroke);
            if result.is_err() {
                break;
            }
            held.retain(|code| *code != stroke.code);
            if stroke.down {
                held.push(stroke.code);
            }
        }
        // A key left down would repeat for ever.
        for code in held {
            let _ = self.emit(Stroke::up(code));
        }
        result
    }

    fn emit(&mut self, stroke: Stroke) -> io::Result<()> {
        self.device.emit(&[InputEvent::new(EventType::KEY.0, stroke.code.0, i32::from(stroke.down))])
    }
}

/// The US layout: each key with its plain and shifted character.
#[rustfmt::skip]
const US: [(KeyCode, char, char); 48] = [
    (KeyCode::KEY_A, 'a', 'A'), (KeyCode::KEY_B, 'b', 'B'), (KeyCode::KEY_C, 'c', 'C'), (KeyCode::KEY_D, 'd', 'D'),
    (KeyCode::KEY_E, 'e', 'E'), (KeyCode::KEY_F, 'f', 'F'), (KeyCode::KEY_G, 'g', 'G'), (KeyCode::KEY_H, 'h', 'H'),
    (KeyCode::KEY_I, 'i', 'I'), (KeyCode::KEY_J, 'j', 'J'), (KeyCode::KEY_K, 'k', 'K'), (KeyCode::KEY_L, 'l', 'L'),
    (KeyCode::KEY_M, 'm', 'M'), (KeyCode::KEY_N, 'n', 'N'), (KeyCode::KEY_O, 'o', 'O'), (KeyCode::KEY_P, 'p', 'P'),
    (KeyCode::KEY_Q, 'q', 'Q'), (KeyCode::KEY_R, 'r', 'R'), (KeyCode::KEY_S, 's', 'S'), (KeyCode::KEY_T, 't', 'T'),
    (KeyCode::KEY_U, 'u', 'U'), (KeyCode::KEY_V, 'v', 'V'), (KeyCode::KEY_W, 'w', 'W'), (KeyCode::KEY_X, 'x', 'X'),
    (KeyCode::KEY_Y, 'y', 'Y'), (KeyCode::KEY_Z, 'z', 'Z'),
    (KeyCode::KEY_1, '1', '!'), (KeyCode::KEY_2, '2', '@'), (KeyCode::KEY_3, '3', '#'), (KeyCode::KEY_4, '4', '$'),
    (KeyCode::KEY_5, '5', '%'), (KeyCode::KEY_6, '6', '^'), (KeyCode::KEY_7, '7', '&'), (KeyCode::KEY_8, '8', '*'),
    (KeyCode::KEY_9, '9', '('), (KeyCode::KEY_0, '0', ')'),
    (KeyCode::KEY_MINUS, '-', '_'), (KeyCode::KEY_EQUAL, '=', '+'),
    (KeyCode::KEY_LEFTBRACE, '[', '{'), (KeyCode::KEY_RIGHTBRACE, ']', '}'), (KeyCode::KEY_BACKSLASH, '\\', '|'),
    (KeyCode::KEY_SEMICOLON, ';', ':'), (KeyCode::KEY_APOSTROPHE, '\'', '"'), (KeyCode::KEY_GRAVE, '`', '~'),
    (KeyCode::KEY_COMMA, ',', '<'), (KeyCode::KEY_DOT, '.', '>'), (KeyCode::KEY_SLASH, '/', '?'),
    (KeyCode::KEY_SPACE, ' ', ' '),
];

/// Which character each key produces, alone and with Shift.
pub(super) struct Layout(Vec<(KeyCode, char, char)>);

impl Layout {
    pub fn us() -> Self {
        Self(US.to_vec())
    }

    /// The user's layout as the X server (XWayland included) knows it, else US.
    pub fn current() -> Self {
        read_x_layout().unwrap_or_else(Self::us)
    }

    /// From the X server's keyboard mapping: `width` keysyms per key, the first
    /// two being the plain and shifted ones. `None` when it is empty.
    fn from_keysyms(first: u8, width: usize, keysyms: &[u32]) -> Option<Self> {
        let keys: Vec<_> = keysyms
            .chunks_exact(width.max(1))
            .zip(u16::from(first)..)
            .filter_map(|(keysyms, keycode)| {
                let code = KeyCode(keycode.checked_sub(X_KEYCODE_OFFSET)?);
                let plain = char_from_keysym(*keysyms.first()?);
                let shifted = match keysyms.get(1) {
                    // X's shorthand for a letter: the shifted one is its capital.
                    None | Some(0) => plain.map(|ch| ch.to_uppercase().next().unwrap_or(ch)),
                    Some(keysym) => char_from_keysym(*keysym),
                };
                // NUL stands for "no character": it is never looked up.
                (is_registered(code) && plain.or(shifted).is_some()).then_some((
                    code,
                    plain.unwrap_or_default(),
                    shifted.unwrap_or_default(),
                ))
            })
            .collect();
        (!keys.is_empty()).then_some(Self(keys))
    }

    /// The key for a character, and whether it needs Shift.
    fn key(&self, ch: char) -> Option<(KeyCode, bool)> {
        if ch == '\0' {
            return None;
        }
        let plain = self.0.iter().find(|(_, plain, _)| *plain == ch).map(|(code, ..)| (*code, false));
        plain.or_else(|| self.0.iter().find(|(.., shifted)| *shifted == ch).map(|(code, ..)| (*code, true)))
    }
}

/// Latin-1 keysyms are the character itself; the rest of Unicode has an offset.
/// Older keysyms outside Latin-1 (Greek, Cyrillic, the euro sign) are left out: that text is pasted.
fn char_from_keysym(keysym: u32) -> Option<char> {
    match keysym {
        0x20..=0x7e | 0xa0..=0xff => char::from_u32(keysym),
        0x0100_0100..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
        _ => None,
    }
}

fn read_x_layout() -> Option<Layout> {
    let (connection, _) = x11rb::connect(None).ok()?;
    let (first, last) = (connection.setup().min_keycode, connection.setup().max_keycode);
    let count = last.checked_sub(first)?.checked_add(1)?;
    let mapping = connection.get_keyboard_mapping(first, count).ok()?.reply().ok()?;
    Layout::from_keysyms(first, usize::from(mapping.keysyms_per_keycode), &mapping.keysyms)
}

/// The key presses that type a character; a newline is Enter. `None` when no key produces it.
pub(super) fn strokes_for(ch: char, layout: &Layout, caps_lock: bool) -> Option<Vec<Stroke>> {
    let (code, shift) = if ch == '\n' { (KeyCode::KEY_ENTER, false) } else { layout.key(ch)? };
    // Caps Lock swaps the two cases of a letter, and only that.
    let shift = shift != (caps_lock && (ch.is_lowercase() || ch.is_uppercase()));
    let tap = [Stroke::down(code), Stroke::up(code)];
    if !shift {
        return Some(tap.to_vec());
    }
    let shift = KeyCode::KEY_LEFTSHIFT;
    Some(vec![Stroke::down(shift), tap[0], tap[1], Stroke::up(shift)])
}

/// The keys of a shortcut such as `Ctrl+Shift+V`, in press order. Letters are
/// looked up in the layout, which is asked for only then: apps go by the letter,
/// and V is not where a US keyboard has it on, say, Dvorak.
pub(super) fn shortcut_codes(binding: &str, layout: impl FnOnce() -> Layout) -> Option<Vec<KeyCode>> {
    let keys = shortcut_keys(binding)?;
    let letter = |key: &str| match key.as_bytes() {
        [b @ b'A'..=b'Z'] => Some(char::from(b.to_ascii_lowercase())),
        _ => None,
    };
    let layout = keys.iter().any(|key| letter(key).is_some()).then(layout);
    let codes: Vec<KeyCode> = keys
        .iter()
        .map(|key| {
            let by_letter = letter(key).and_then(|ch| layout.as_ref()?.key(ch)).map(|(code, _)| code);
            by_letter.or_else(|| evdev_codes(key).next())
        })
        .collect::<Option<_>>()?;
    (!codes.is_empty()).then_some(codes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: KeyCode = KeyCode::KEY_LEFTSHIFT;

    fn us(ch: char) -> Option<Vec<Stroke>> {
        strokes_for(ch, &Layout::us(), false)
    }

    fn tap(code: KeyCode) -> Vec<Stroke> {
        vec![Stroke::down(code), Stroke::up(code)]
    }

    fn shifted(code: KeyCode) -> Vec<Stroke> {
        vec![Stroke::down(SHIFT), Stroke::down(code), Stroke::up(code), Stroke::up(SHIFT)]
    }

    #[test]
    fn the_us_layout_types_every_printable_ascii_character() {
        for ch in ' '..='~' {
            assert!(us(ch).is_some(), "{ch:?}");
        }
        assert_eq!(us('a'), Some(tap(KeyCode::KEY_A)));
        assert_eq!(us('A'), Some(shifted(KeyCode::KEY_A)));
        assert_eq!(us('1'), Some(tap(KeyCode::KEY_1)));
        assert_eq!(us('!'), Some(shifted(KeyCode::KEY_1)));
        assert_eq!(us('?'), Some(shifted(KeyCode::KEY_SLASH)));
        assert_eq!(us('"'), Some(shifted(KeyCode::KEY_APOSTROPHE)));
        assert_eq!(us(' '), Some(tap(KeyCode::KEY_SPACE)));
        assert_eq!(us('\n'), Some(tap(KeyCode::KEY_ENTER)));
    }

    #[test]
    fn has_no_keys_for_other_characters() {
        // A tab would move focus out of a form field; curly quotes and dashes have no key.
        for ch in ['\t', '\0', '\r', 'é', '’', '—', '…', '👋'] {
            assert_eq!(us(ch), None, "{ch:?}");
        }
    }

    #[test]
    fn caps_lock_inverts_shift_for_letters_only() {
        let caps = |ch| strokes_for(ch, &Layout::us(), true);
        assert_eq!(caps('a'), Some(shifted(KeyCode::KEY_A)));
        assert_eq!(caps('A'), Some(tap(KeyCode::KEY_A)));
        assert_eq!(caps('1'), Some(tap(KeyCode::KEY_1)));
        assert_eq!(caps('!'), Some(shifted(KeyCode::KEY_1)));
        assert_eq!(caps('\n'), Some(tap(KeyCode::KEY_ENTER)));
    }

    #[test]
    fn the_virtual_keyboard_has_every_key_that_can_be_sent() {
        for (code, ..) in US {
            assert!(is_registered(code), "{code:?}");
        }
        for key in flow_core::hotkeys::KEY_IDS.iter().filter(|key| !key.starts_with("Mouse")) {
            assert!(evdev_codes(key).all(is_registered), "{key}");
        }
        // udev wants all of 1..=31 to call it a keyboard.
        assert!((1..32).map(KeyCode).all(is_registered));
        assert!(!is_registered(KeyCode::KEY_RESERVED));
        assert!(!is_registered(KeyCode::KEY_POWER));
        assert!(!is_registered(KeyCode::BTN_LEFT));
    }

    /// A mapping of two keysyms per key, starting at key code 8 (evdev 0).
    fn layout(keys: &[(KeyCode, u32, u32)]) -> Option<Layout> {
        let mut keysyms = vec![0; 256];
        for (code, plain, shifted) in keys {
            let index = usize::from(code.0) * 2;
            keysyms[index] = *plain;
            keysyms[index + 1] = *shifted;
        }
        Layout::from_keysyms(8, 2, &keysyms)
    }

    #[test]
    fn follows_the_users_layout() {
        // German: Y and Z swapped, ß on the key right of 0, ^ a dead key.
        let german = layout(&[
            (KeyCode::KEY_Y, 0x7a, 0x5a),
            (KeyCode::KEY_Z, 0x79, 0),
            (KeyCode::KEY_MINUS, 0xdf, 0x3f),
            (KeyCode::KEY_GRAVE, 0xfe52, 0xb0),
            (KeyCode::KEY_X, 0x78, 0x0100_1e9e),
        ])
        .unwrap();
        let strokes = |ch| strokes_for(ch, &german, false);
        assert_eq!(strokes('z'), Some(tap(KeyCode::KEY_Y)));
        assert_eq!(strokes('y'), Some(tap(KeyCode::KEY_Z)));
        assert_eq!(strokes('Y'), Some(shifted(KeyCode::KEY_Z)));
        assert_eq!(strokes('ß'), Some(tap(KeyCode::KEY_MINUS)));
        assert_eq!(strokes('?'), Some(shifted(KeyCode::KEY_MINUS)));
        assert_eq!(strokes('°'), Some(shifted(KeyCode::KEY_GRAVE)));
        assert_eq!(strokes('ẞ'), Some(shifted(KeyCode::KEY_X)));
        assert_eq!(strokes('^'), None);
        assert_eq!(strokes('\0'), None);
    }

    #[test]
    fn a_layout_without_latin_letters_cannot_type_them_but_keeps_shortcuts() {
        let cyrillic = || layout(&[(KeyCode::KEY_V, 0x6cd, 0x6ed), (KeyCode::KEY_1, 0x31, 0x21)]).unwrap();
        assert_eq!(strokes_for('v', &cyrillic(), false), None);
        assert_eq!(strokes_for('1', &cyrillic(), false), Some(tap(KeyCode::KEY_1)));
        assert_eq!(shortcut_codes("Ctrl+V", cyrillic), Some(vec![KeyCode::KEY_LEFTCTRL, KeyCode::KEY_V]));
        assert!(Layout::from_keysyms(8, 0, &[]).is_none());
    }

    #[test]
    fn turns_shortcuts_into_key_codes() {
        let codes = |binding: &str| shortcut_codes(binding, Layout::us);
        assert_eq!(codes("Ctrl+V"), Some(vec![KeyCode::KEY_LEFTCTRL, KeyCode::KEY_V]));
        assert_eq!(codes("Ctrl+Shift+V"), Some(vec![KeyCode::KEY_LEFTCTRL, SHIFT, KeyCode::KEY_V]));
        assert_eq!(codes("Shift+Insert"), Some(vec![SHIFT, KeyCode::KEY_INSERT]));
        assert_eq!(codes("RCtrl+Enter"), Some(vec![KeyCode::KEY_RIGHTCTRL, KeyCode::KEY_ENTER]));
        for binding in ["", "Ctrl+Nope", "Ctrl+Mouse4"] {
            assert_eq!(codes(binding), None, "{binding}");
        }
    }

    #[test]
    fn shortcuts_press_the_letter_of_the_layout() {
        // Dvorak has V on the US full stop key.
        let dvorak = || layout(&[(KeyCode::KEY_DOT, 0x76, 0x56), (KeyCode::KEY_V, 0x6b, 0x4b)]).unwrap();
        assert_eq!(shortcut_codes("Ctrl+V", dvorak), Some(vec![KeyCode::KEY_LEFTCTRL, KeyCode::KEY_DOT]));
        // The layout is not even read for a shortcut without a letter.
        assert_eq!(shortcut_codes("Shift+Insert", || panic!("not needed")).map(|codes| codes.len()), Some(2));
    }
}
