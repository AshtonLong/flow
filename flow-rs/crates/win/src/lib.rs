//! Flow's input and output on Windows and Linux: the global key hook, focused-app lookup,
//! simulated input and clipboard insertion. Ports `src/main/platform/*`,
//! `src/main/input/{hook,keymap}.ts` and `src/main/insert/*`.

pub mod clipboard;
pub mod hook;
pub mod injected;
#[cfg(target_os = "linux")]
mod input_devices;
pub mod inserter;
pub mod keymap;
pub mod platform;
pub mod vk;

#[cfg(target_os = "linux")]
pub use clipboard::LinuxClipboard;
#[cfg(windows)]
pub use clipboard::Win32Clipboard;
pub use clipboard::{Clipboard, ClipboardEntry, ClipboardError, ClipboardSnapshot, system_clipboard};
#[cfg(target_os = "linux")]
pub use hook::EvdevHookBackend;
#[cfg(windows)]
pub use hook::Win32HookBackend;
pub use hook::{HookBackend, InputEvent, InputHook, InputHookDeps, InputSink};
pub use injected::{INJECT_TAG, shortcut_keys};
pub use inserter::{FieldText, InsertOptions, Inserter, InserterOptions, ReadOptions};
#[cfg(target_os = "linux")]
pub use platform::LinuxPlatform;
#[cfg(windows)]
pub use platform::Win32Platform;
pub use platform::{NullPlatform, Platform, PlatformError, create_platform};
