//! The keyboards and mice under `/dev/input`, opened read-only for the input
//! hook and the key-state query. Devices are never grabbed: every event still
//! reaches the compositor.

use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use evdev::KeyCode;
use evdev::raw_stream::RawDevice;

use crate::keymap::mapped_evdev_codes;
use crate::platform::VIRTUAL_KEYBOARD_NAME;

pub(crate) const INPUT_DIR: &str = "/dev/input";

/// An `eventN` node. The inode tells a node from a later one with the same name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Node {
    pub path: PathBuf,
    pub inode: u64,
}

fn is_event_node(name: &str) -> bool {
    name.strip_prefix("event").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The event nodes present right now.
pub(crate) fn event_nodes() -> Vec<Node> {
    let Ok(entries) = fs::read_dir(INPUT_DIR) else { return Vec::new() };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(is_event_node))
        .filter_map(|entry| Some(Node { path: entry.path(), inode: entry.metadata().ok()?.ino() }))
        .collect()
}

/// Opens a device for reading without blocking. `None` for one that has no key
/// Flow knows (a touchpad, the power button) and for Flow's own virtual
/// keyboard: skipping that is what keeps our simulated input out of the hook,
/// as the tag on injected events does on Windows.
pub(crate) fn open_device(path: &Path) -> io::Result<Option<RawDevice>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let device = RawDevice::from_fd(file.into())?;
    if device.name() == Some(VIRTUAL_KEYBOARD_NAME) {
        return Ok(None);
    }
    let useful = device.supported_keys().is_some_and(|keys| mapped_evdev_codes().any(|code| keys.contains(code)));
    Ok(useful.then_some(device))
}

/// Whether the device is a keyboard rather than a mouse or a remote control.
pub(crate) fn is_keyboard(device: &RawDevice) -> bool {
    device.supported_keys().is_some_and(|keys| keys.contains(KeyCode::KEY_A) && keys.contains(KeyCode::KEY_LEFTCTRL))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_event_nodes() {
        for name in ["event0", "event27"] {
            assert!(is_event_node(name), "{name}");
        }
        for name in ["event", "eventX", "mouse0", "mice", "js0", "by-id", "event1a"] {
            assert!(!is_event_node(name), "{name}");
        }
    }
}
