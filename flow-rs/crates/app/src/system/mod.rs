//! The main process's link to the desktop: system events (resume, lock, theme
//! changes, a second instance), the single-instance lock, the system theme,
//! launch at login and shell opens. One implementation per OS, same functions.

use std::sync::Arc;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(windows)]
pub use windows::*;

#[derive(Debug, Clone, PartialEq)]
pub enum SystemEvent {
    /// Another Flow was started; these are its arguments.
    SecondInstance(Vec<String>),
    /// The machine woke from sleep.
    Resumed,
    /// The session was locked.
    Locked,
    /// The session was unlocked, or is on screen again after a user switch.
    /// Windows needs no such event: its lock screen is out of reach of hooks.
    #[cfg(target_os = "linux")]
    Unlocked,
    /// The colour scheme, accent, contrast or animation settings changed.
    SettingsChanged,
}

type Handler = Arc<dyn Fn(SystemEvent) + Send + Sync>;
