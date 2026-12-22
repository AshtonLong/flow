//! The Linux implementation of `Platform`. Input is simulated through a virtual
//! keyboard (uinput) and key state is read from `/dev/input`, both below the
//! display server, so they work the same on every Wayland compositor and on X11.
//! Window lookups exist on X11 only: Wayland keeps what other apps do to itself.

mod keyboard;
mod x11;

use std::time::{Duration, Instant};
use std::{io, thread};

use evdev::raw_stream::RawDevice;
use evdev::{AttributeSet, KeyCode, LedCode};
use flow_core::hotkeys::SIDED_MODIFIERS;
use flow_core::types::FocusedApp;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use self::keyboard::{Layout, Stroke, VirtualKeyboard, shortcut_codes, strokes_for};
use self::x11::X11;
use super::{Platform, PlatformError};
use crate::clipboard::write_text_excluded;
use crate::input_devices::{Node, event_nodes, open_device};
use crate::keymap::evdev_codes;

/// What the virtual keyboard calls itself. The input hook skips the device of this name.
pub const VIRTUAL_KEYBOARD_NAME: &str = "Flow virtual keyboard";

/// Characters per burst when typing, and the pause between bursts. The kernel
/// buffers 64 events for a keyboard's reader and drops the rest; a character is
/// up to 8 of them (Shift down, key down, key up, Shift up, a report after each),
/// so a burst must fit even if the compositor reads nothing meanwhile.
pub const TYPE_CHUNK_CHARS: usize = 6;
const _: () = assert!(TYPE_CHUNK_CHARS * 8 < 64);
pub const TYPE_CHUNK_DELAY: Duration = Duration::from_millis(8);
const MODIFIER_POLL: Duration = Duration::from_millis(15);

/// How long a window manager gets to act on a focus request.
const FOCUS_WAIT: Duration = Duration::from_millis(250);
const FOCUS_POLL: Duration = Duration::from_millis(10);

/// Shown when `/dev/uinput` cannot be used.
const UINPUT_ERROR: &str =
    "Flow can't simulate key presses. Allow access to /dev/uinput (see the README's Linux section).";

/// A key without a meaning, tapped to stop the desktop's overview from opening.
const MASK_KEY: KeyCode = KeyCode::KEY_UNKNOWN;

fn cancelled(cancel: Option<&CancellationToken>) -> bool {
    cancel.is_some_and(CancellationToken::is_cancelled)
}

/// Every keyboard and mouse that can be read, kept open between queries.
#[derive(Default)]
struct KeyStates {
    locked: bool,
    /// `None` for a device of no interest, so that it is not opened again.
    devices: Vec<(Node, Option<RawDevice>)>,
}

impl KeyStates {
    fn set_locked(&mut self, locked: bool) {
        self.locked = locked;
        if locked {
            self.devices.clear();
        }
    }

    /// Picks up devices that came and went. Nodes that cannot be opened are tried again each time.
    fn refresh(&mut self) {
        if self.locked {
            return;
        }
        let nodes = event_nodes();
        self.devices.retain(|(node, _)| nodes.contains(node));
        for node in nodes {
            if self.devices.iter().all(|(known, _)| *known != node)
                && let Ok(device) = open_device(&node.path)
            {
                self.devices.push((node, device));
            }
        }
    }

    /// The keys down on any device. `None` when no device can be read.
    fn down(&mut self) -> Option<AttributeSet<KeyCode>> {
        self.refresh();
        let mut all: Option<AttributeSet<KeyCode>> = None;
        for state in self.devices.iter().filter_map(|(_, device)| device.as_ref()?.get_key_state().ok()) {
            let all = all.get_or_insert_default();
            state.iter().for_each(|code| all.insert(code));
        }
        all
    }

    /// Whether Caps Lock is on, as far as the keyboards' lights tell.
    fn caps_lock(&mut self) -> bool {
        self.refresh();
        self.devices
            .iter()
            .filter_map(|(_, device)| device.as_ref()?.get_led_state().ok())
            .any(|leds| leds.contains(LedCode::LED_CAPSL))
    }
}

fn any_down(state: &AttributeSet<KeyCode>, key: &str) -> bool {
    evdev_codes(key).any(|code| state.contains(code))
}

pub struct LinuxPlatform {
    self_elevated: bool,
    keyboard: Mutex<VirtualKeyboard>,
    keys: Mutex<KeyStates>,
    /// Set on an X11 session only.
    x11: Option<X11>,
}

impl LinuxPlatform {
    /// Creates the virtual keyboard. Fails when `/dev/uinput` cannot be used.
    ///
    /// Done up front rather than on first use: the compositor needs a moment to
    /// pick the device up, and the first use is masking Super at the start of a
    /// dictation, which must not be held up.
    pub fn new() -> Result<Self, PlatformError> {
        let keyboard = VirtualKeyboard::create().map_err(|error| {
            log::warn!(target: "platform", "cannot create a virtual keyboard: {error}");
            PlatformError::Init(UINPUT_ERROR.into())
        })?;
        Ok(Self {
            // SAFETY: geteuid has no preconditions and cannot fail.
            self_elevated: unsafe { libc::geteuid() } == 0,
            keyboard: Mutex::new(keyboard),
            keys: Mutex::default(),
            x11: x11::is_x11_session().then(X11::default),
        })
    }

    fn any_modifier_down(&self) -> bool {
        self.keys.lock().down().is_some_and(|state| SIDED_MODIFIERS.iter().any(|key| any_down(&state, key)))
    }

    fn send(&self, strokes: &[Stroke]) -> io::Result<()> {
        let mut keyboard = self.keyboard.lock();
        keyboard.wait_until_ready();
        // A lock can arrive while looking up the layout or waiting to send.
        // Serialize each burst with the lock notification, including Super masking.
        let keys = self.keys.lock();
        if keys.locked {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        keyboard.send(strokes)
    }
}

impl Platform for LinuxPlatform {
    fn set_session_locked(&self, locked: bool) {
        self.keys.lock().set_locked(locked);
    }

    fn available(&self) -> bool {
        true
    }

    fn self_elevated(&self) -> bool {
        self.self_elevated
    }

    // ── Focused window ───────────────────────────────────────────────────────

    /// Always `None` on Wayland, so per-app profiles do not apply there.
    fn get_focused_app(&self) -> Option<FocusedApp> {
        self.x11.as_ref()?.focused_app()
    }

    fn is_window_alive(&self, window_id: &str) -> bool {
        self.x11.as_ref().is_none_or(|x11| x11.is_alive(window_id))
    }

    fn focus_window(&self, window_id: &str) -> bool {
        let Some(x11) = &self.x11 else { return false };
        if x11.is_active(window_id) {
            return true;
        }
        if !x11.is_alive(window_id) || !x11.activate(window_id) {
            return false;
        }
        // The window manager answers in its own time.
        let deadline = Instant::now() + FOCUS_WAIT;
        while !x11.is_active(window_id) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(FOCUS_POLL);
        }
        true
    }

    fn is_text_target(&self, app: Option<&FocusedApp>) -> bool {
        match (&self.x11, app) {
            (Some(x11), Some(app)) => !x11.is_shell_window(&app.window_id),
            // X11 would have named the window: nothing has focus.
            (Some(_), None) => false,
            (None, _) => true,
        }
    }

    // ── Simulated input ──────────────────────────────────────────────────────

    /// Types through the key codes of the current keyboard layout. Characters it
    /// has no plain or shifted key for (most non-ASCII text, but tabs too: the Tab
    /// key would move focus out of a form field) make the whole call
    /// `Unavailable` before anything is typed, and the inserter pastes instead.
    ///
    /// The layout is the first one configured; with several, typing while another
    /// is active produces that one's characters. Pasting has no such limit.
    fn type_text(&self, text: &str, cancel: Option<&CancellationToken>) -> Result<(), PlatformError> {
        if text.is_empty() || cancelled(cancel) {
            return Ok(());
        }
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let layout = Layout::current();
        let caps_lock = self.keys.lock().caps_lock();
        let chars: Vec<Vec<Stroke>> = text
            .chars()
            .map(|ch| strokes_for(ch, &layout, caps_lock))
            .collect::<Option<_>>()
            .ok_or(PlatformError::Unavailable)?;
        for (index, chunk) in chars.chunks(TYPE_CHUNK_CHARS).enumerate() {
            if index > 0 {
                thread::sleep(TYPE_CHUNK_DELAY);
            }
            if cancelled(cancel) {
                return Ok(());
            }
            self.send(&chunk.concat()).map_err(|_| PlatformError::Blocked)?;
        }
        Ok(())
    }

    fn send_shortcut(&self, binding: &str) -> bool {
        let Some(codes) = shortcut_codes(binding, Layout::current) else { return false };
        let downs = codes.iter().map(|code| Stroke::down(*code));
        let ups = codes.iter().rev().map(|code| Stroke::up(*code));
        self.send(&downs.chain(ups).collect::<Vec<_>>()).is_ok()
    }

    fn wait_for_modifiers_up(&self, timeout: Duration, cancel: Option<&CancellationToken>) {
        let deadline = Instant::now() + timeout;
        while self.any_modifier_down() && Instant::now() < deadline && !cancelled(cancel) {
            thread::sleep(MODIFIER_POLL);
        }
    }

    fn is_key_down(&self, key: &str) -> Option<bool> {
        evdev_codes(key).next()?;
        self.keys.lock().down().map(|state| any_down(&state, key))
    }

    /// GNOME and KDE open their overview or menu when Super is pressed and
    /// released with no other key in between. Any key counts, whatever it means,
    /// so one that no app or layout gives a meaning to is tapped.
    fn mask_start_menu(&self) {
        let _ = self.send(&[Stroke::down(MASK_KEY), Stroke::up(MASK_KEY)]);
    }

    // ── Clipboard ────────────────────────────────────────────────────────────

    /// Marks the text as a secret (`x-kde-passwordManagerHint`), which KDE's
    /// Klipper and most other clipboard managers leave out of their history.
    fn write_clipboard_excluded(&self, text: &str) -> bool {
        write_text_excluded(text).is_ok()
    }
}

#[cfg(test)]
mod tests {
    //! Nothing here creates a virtual keyboard, sends input or reads the real keyboard.

    use super::*;

    #[test]
    fn locking_drops_cached_devices_and_stops_key_queries() {
        let mut keys = KeyStates::default();
        keys.devices.push((Node { path: "/dev/input/event0".into(), inode: 1 }, None));
        keys.set_locked(true);
        assert!(keys.devices.is_empty());
        assert!(keys.down().is_none());
        assert!(!keys.caps_lock());
        keys.set_locked(false);
        assert!(!keys.locked);
    }

    #[test]
    fn the_mask_key_is_not_one_the_user_can_bind() {
        assert_eq!(crate::keymap::key_id_from_evdev(MASK_KEY), None);
        assert!(keyboard::is_registered(MASK_KEY));
    }

    #[test]
    fn a_key_is_down_when_any_of_its_codes_is() {
        let state: AttributeSet<KeyCode> = [KeyCode::KEY_KPENTER, KeyCode::KEY_RIGHTALT].into_iter().collect();
        assert!(any_down(&state, "Enter"));
        assert!(any_down(&state, "RAlt"));
        assert!(!any_down(&state, "LAlt"));
        assert!(!any_down(&state, "NotAKey"));
    }
}
