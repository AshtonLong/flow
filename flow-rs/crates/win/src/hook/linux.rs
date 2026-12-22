//! The Linux hook: key events read straight from the kernel (`/dev/input/event*`),
//! which works the same on every Wayland compositor and on X11. Neither offers
//! applications a global key hook that reports releases and lone modifiers.
//!
//! One thread sleeps in `poll` on every keyboard and mouse, on an inotify watch
//! that reports devices being plugged in, and on an eventfd that `stop` signals.
//! The kernel is told to deliver only keys Flow has an id for, so moving the
//! mouse does not wake the thread.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::thread::{self, JoinHandle};

use evdev::raw_stream::RawDevice;
use evdev::{AttributeSetRef, EventType, KeyCode, SynchronizationCode};
use parking_lot::Mutex;

use super::{HookBackend, InputEvent, InputSink};
use crate::input_devices::{INPUT_DIR, Node, event_nodes, is_keyboard, open_device};
use crate::keymap::{key_id_from_evdev, mapped_evdev_codes};

/// Shown when `/dev/input` is there but the user may not read it.
pub const INPUT_PERMISSION_ERROR: &str = "Flow can't read the keyboard. Add yourself to the input group \
     (sudo usermod -aG input $USER), then restart the computer.";

/// What a device reported, and what that means for the held keys.
#[derive(Debug, Default)]
struct KeyTracker {
    /// Keys this device holds down, so they can be released if it goes away.
    down: Vec<KeyCode>,
    /// The kernel's buffer overflowed: events are unreliable until the next report.
    dropped: bool,
}

impl KeyTracker {
    /// Maps one kernel event. Auto-repeat (value 2) counts as another key-down,
    /// as Windows reports it.
    fn event(&mut self, kind: EventType, code: u16, value: i32) -> Option<InputEvent> {
        if kind == EventType::SYNCHRONIZATION && code == SynchronizationCode::SYN_DROPPED.0 {
            self.dropped = true;
        }
        if kind != EventType::KEY || self.dropped {
            return None;
        }
        let code = KeyCode(code);
        let key = key_id_from_evdev(code)?;
        let down = value != 0;
        if !down {
            self.down.retain(|c| *c != code);
        } else if !self.down.contains(&code) {
            self.down.push(code);
        }
        Some(InputEvent { key, down })
    }

    /// Whether the report that ends a stretch of dropped events has arrived.
    fn needs_resync(&mut self, kind: EventType, code: u16) -> bool {
        let ended = self.dropped && kind == EventType::SYNCHRONIZATION && code == SynchronizationCode::SYN_REPORT.0;
        if ended {
            self.dropped = false;
        }
        ended
    }

    /// Key-ups for held keys that are no longer down (`None`: the device is gone).
    fn release_missing(&mut self, state: Option<&AttributeSetRef<KeyCode>>) -> Vec<InputEvent> {
        let still_down = |code: &KeyCode| state.is_some_and(|state| state.contains(*code));
        let (kept, gone) = self.down.iter().copied().partition::<Vec<_>, _>(still_down);
        self.down = kept;
        gone.into_iter().filter_map(key_id_from_evdev).map(|key| InputEvent { key, down: false }).collect()
    }
}

struct Source {
    node: Node,
    device: RawDevice,
    keys: KeyTracker,
}

impl Source {
    /// Delivers everything waiting to be read. False once the device is gone;
    /// the keys it held are released then, as it sends no key-ups for them.
    fn drain(&mut self, sink: &InputSink) -> bool {
        loop {
            let mut resync = false;
            match self.device.fetch_events() {
                Ok(events) => {
                    for event in events {
                        resync |= self.keys.needs_resync(event.event_type(), event.code());
                        if let Some(input) = self.keys.event(event.event_type(), event.code(), event.value()) {
                            sink(input);
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            if resync && let Ok(state) = self.device.get_key_state() {
                self.keys.release_missing(Some(&state)).into_iter().for_each(|input| sink(input));
            }
        }
        self.keys.release_missing(None).into_iter().for_each(|input| sink(input));
        false
    }
}

/// The devices being listened to.
#[derive(Default)]
struct Sources {
    open: Vec<Source>,
}

impl Sources {
    /// Opens the devices that are not open yet. True when some could not be, for lack of permission.
    fn scan(&mut self) -> bool {
        let mut denied = false;
        for node in event_nodes() {
            if self.open.iter().any(|source| source.node == node) {
                continue;
            }
            match open_device(&node.path) {
                Ok(Some(device)) => {
                    listen_to_mapped_keys_only(&device);
                    log::debug!(target: "input", "listening to {}", device.name().unwrap_or("an unnamed device"));
                    self.open.push(Source { node, device, keys: KeyTracker::default() });
                }
                Ok(None) => {}
                // A node that was just plugged in is readable only once udev has set
                // its permissions; the inotify watch reports that change as well.
                Err(error) => denied |= error.kind() == io::ErrorKind::PermissionDenied,
            }
        }
        denied
    }

    fn has_keyboard(&self) -> bool {
        self.open.iter().any(|source| is_keyboard(&source.device))
    }
}

/// `struct input_mask` (linux/input.h).
#[repr(C)]
struct InputMask {
    kind: u32,
    codes_size: u32,
    codes_ptr: u64,
}

/// `EVIOCSMASK`: `_IOW('E', 0x93, struct input_mask)`.
const EVIOCSMASK: u32 = 0x4010_4593;

/// Has the kernel drop everything but the mapped keys for this reader, so that
/// moving the mouse or a stylus costs nothing. Best effort: unmapped events are
/// ignored anyway.
fn listen_to_mapped_keys_only(device: &RawDevice) {
    let mut keys = [0u64; 0x300 / 64];
    for code in mapped_evdev_codes() {
        keys[usize::from(code.0) / 64] |= 1 << (code.0 % 64);
    }
    let masks: [(EventType, &[u64]); 4] =
        [(EventType::KEY, &keys), (EventType::RELATIVE, &[]), (EventType::ABSOLUTE, &[]), (EventType::MISC, &[])];
    for (kind, codes) in masks {
        let mask = InputMask {
            kind: u32::from(kind.0),
            codes_size: size_of_val(codes) as u32,
            codes_ptr: codes.as_ptr() as u64,
        };
        // SAFETY: the kernel reads `codes_size` bytes at `codes_ptr`, which outlives the call.
        unsafe { libc::ioctl(device.as_raw_fd(), EVIOCSMASK as _, &mask) };
    }
}

/// Wraps a descriptor just returned by a system call; negative means it failed.
fn owned(fd: RawFd) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is open and nothing else owns it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Reports device nodes appearing, and changing permissions once udev has seen them.
fn watch_input_dir() -> io::Result<File> {
    let watch = owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) })?;
    let path = std::ffi::CString::new(std::ffi::OsStr::new(INPUT_DIR).as_bytes())?;
    // SAFETY: `path` is NUL-terminated and outlives the call.
    let added = unsafe { libc::inotify_add_watch(watch.as_raw_fd(), path.as_ptr(), libc::IN_CREATE | libc::IN_ATTRIB) };
    if added < 0 { Err(io::Error::last_os_error()) } else { Ok(watch) }
}

/// Listens until `stop` is signalled.
fn listen(sink: &InputSink, mut watch: File, stop: &File, mut sources: Sources) {
    let mut polled: Vec<libc::pollfd> = Vec::new();
    loop {
        let fds = [stop.as_raw_fd(), watch.as_raw_fd()].into_iter();
        polled.clear();
        polled.extend(fds.chain(sources.open.iter().map(|source| source.device.as_raw_fd())).map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }));
        // SAFETY: `polled` is a valid array of `polled.len()` entries.
        if unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            log::error!(target: "input", "the input hook stopped: {error}");
            return;
        }
        if polled[0].revents != 0 {
            return;
        }
        let mut ready = polled[2..].iter().map(|entry| entry.revents != 0);
        sources.open.retain_mut(|source| !ready.next().unwrap_or(false) || source.drain(sink));
        if polled[1].revents != 0 {
            // What changed does not matter: every node not open yet is tried again.
            let mut buffer = [0u8; 4096];
            while watch.read(&mut buffer).is_ok_and(|n| n > 0) {}
            sources.scan();
        }
    }
}

struct HookThread {
    /// An eventfd: one write ends the thread.
    stop: File,
    handle: JoinHandle<()>,
}

/// Reads every keyboard and mouse under `/dev/input` on a dedicated thread.
#[derive(Default)]
pub struct EvdevHookBackend {
    thread: Mutex<Option<HookThread>>,
}

impl HookBackend for EvdevHookBackend {
    fn start(&self, sink: InputSink) -> Result<(), String> {
        let mut slot = self.thread.lock();
        if slot.is_some() {
            return Ok(());
        }
        // Watched before the first scan, so a device plugged in meanwhile is not missed.
        let watch = watch_input_dir().map_err(|e| format!("Flow can't watch {INPUT_DIR}: {e}"))?;
        let mut sources = Sources::default();
        let denied = sources.scan();
        if !sources.has_keyboard() {
            if denied {
                log::warn!(target: "input", "{INPUT_PERMISSION_ERROR}");
                return Err(INPUT_PERMISSION_ERROR.into());
            }
            log::warn!(target: "input", "no keyboard found; waiting for one to be plugged in");
        }
        let stop = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }).map_err(|e| e.to_string())?;
        let stop_reader = stop.try_clone().map_err(|e| e.to_string())?;
        let handle = thread::Builder::new()
            .name("flow-input-hook".into())
            .spawn(move || listen(&sink, watch, &stop_reader, sources))
            .map_err(|e| e.to_string())?;
        *slot = Some(HookThread { stop, handle });
        Ok(())
    }

    fn stop(&self) {
        let Some(mut hook) = self.thread.lock().take() else { return };
        if hook.stop.write_all(&1u64.to_ne_bytes()).is_ok() {
            let _ = hook.handle.join();
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use evdev::AttributeSet;

    use super::*;

    /// Maps one kernel event the way the hook thread does.
    pub(crate) fn map_key(code: KeyCode, value: i32) -> Option<InputEvent> {
        KeyTracker::default().event(EventType::KEY, code.0, value)
    }

    #[test]
    fn maps_downs_ups_and_auto_repeat() {
        assert_eq!(map_key(KeyCode::KEY_A, 1), Some(InputEvent { key: "A", down: true }));
        assert_eq!(map_key(KeyCode::KEY_A, 2), Some(InputEvent { key: "A", down: true }));
        assert_eq!(map_key(KeyCode::KEY_A, 0), Some(InputEvent { key: "A", down: false }));
        assert_eq!(map_key(KeyCode::BTN_LEFT, 1), None);
        // Mouse movement and scan codes share numbers with keys.
        assert_eq!(KeyTracker::default().event(EventType::RELATIVE, 1, 1), None);
        assert_eq!(KeyTracker::default().event(EventType::MISC, 4, 30), None);
    }

    #[test]
    fn releases_the_held_keys_of_a_device_that_goes_away() {
        let mut keys = KeyTracker::default();
        keys.event(EventType::KEY, KeyCode::KEY_LEFTCTRL.0, 1);
        keys.event(EventType::KEY, KeyCode::KEY_LEFTMETA.0, 1);
        keys.event(EventType::KEY, KeyCode::KEY_LEFTMETA.0, 2);
        keys.event(EventType::KEY, KeyCode::KEY_A.0, 1);
        keys.event(EventType::KEY, KeyCode::KEY_A.0, 0);
        let released = keys.release_missing(None);
        assert_eq!(released, [InputEvent { key: "LCtrl", down: false }, InputEvent { key: "LWin", down: false }]);
        assert_eq!(keys.release_missing(None), []);
    }

    #[test]
    fn resyncs_after_the_kernel_dropped_events() {
        let syn = EventType::SYNCHRONIZATION;
        let mut keys = KeyTracker::default();
        keys.event(EventType::KEY, KeyCode::KEY_LEFTCTRL.0, 1);
        keys.event(EventType::KEY, KeyCode::KEY_A.0, 1);
        assert!(!keys.needs_resync(syn, SynchronizationCode::SYN_REPORT.0));
        assert_eq!(keys.event(syn, SynchronizationCode::SYN_DROPPED.0, 0), None);
        // Unreliable until the next report.
        assert_eq!(keys.event(EventType::KEY, KeyCode::KEY_B.0, 1), None);
        assert!(keys.needs_resync(syn, SynchronizationCode::SYN_REPORT.0));
        let state: AttributeSet<KeyCode> = [KeyCode::KEY_LEFTCTRL].into_iter().collect();
        assert_eq!(keys.release_missing(Some(&state)), [InputEvent { key: "A", down: false }]);
        assert_eq!(map_key(KeyCode::KEY_B, 1), Some(InputEvent { key: "B", down: true }));
    }

    /// The listening thread's lifecycle, with no device open.
    #[test]
    fn the_listener_ends_when_stop_is_signalled() {
        let sink: InputSink = Arc::new(|_| {});
        let watch = owned(unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) }).unwrap();
        let mut stop = owned(unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) }).unwrap();
        let reader = stop.try_clone().unwrap();
        let thread = thread::spawn(move || listen(&sink, watch, &reader, Sources::default()));
        stop.write_all(&1u64.to_ne_bytes()).unwrap();
        thread.join().unwrap();
    }

    #[test]
    fn stop_without_start_is_harmless() {
        let backend = EvdevHookBackend::default();
        backend.stop();
        backend.stop();
    }

    #[test]
    fn the_permission_error_says_what_to_do() {
        assert_eq!(
            INPUT_PERMISSION_ERROR,
            "Flow can't read the keyboard. Add yourself to the input group (sudo usermod -aG input $USER), \
             then restart the computer."
        );
    }
}
