//! Windows on an X11 session, through the EWMH properties every window manager keeps.

use std::error::Error;
use std::fs;

use flow_core::types::FocusedApp;
use parking_lot::Mutex;
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, Window};
use x11rb::rust_connection::RustConnection;

/// Longest window title read, in 4-byte units.
const TITLE_LENGTH: u32 = 512;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        UTF8_STRING,
    }
}

/// Whether the session is X11 rather than Wayland with XWayland, whose X server
/// knows nothing of native Wayland windows.
pub(super) fn is_x11_session() -> bool {
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    session_is_x11(var("XDG_SESSION_TYPE").as_deref(), var("WAYLAND_DISPLAY").is_some(), var("DISPLAY").is_some())
}

fn session_is_x11(session_type: Option<&str>, wayland_display: bool, display: bool) -> bool {
    match session_type {
        Some("x11") => display,
        Some("wayland") => false,
        _ => display && !wayland_display,
    }
}

/// A window id is the X window as a decimal string; anything else is not a window.
fn parse_window(window_id: &str) -> Option<Window> {
    if !window_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    window_id.parse().ok().filter(|window| *window != x11rb::NONE)
}

/// The executable's name, e.g. `slack`. Empty when the process is gone or out of reach.
fn process_name(pid: u32) -> String {
    let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
    let name = exe.as_ref().and_then(|path| path.file_name()).map(|name| exe_name(&name.to_string_lossy()));
    // The link of another user's process is private; its (truncated) name is not.
    name.or_else(|| Some(fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim_end().to_string()))
        .unwrap_or_default()
}

/// The kernel marks an executable that was replaced by an update while running.
fn exe_name(name: &str) -> String {
    name.strip_suffix(" (deleted)").unwrap_or(name).to_string()
}

struct Session {
    connection: RustConnection,
    root: Window,
    atoms: Atoms,
}

impl Session {
    fn open() -> Result<Self, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots.get(screen).ok_or("no such screen")?.root;
        let atoms = Atoms::new(&connection)?.reply()?;
        Ok(Self { connection, root, atoms })
    }

    fn property(&self, window: Window, property: u32, length: u32) -> Result<Vec<u8>, ReplyError> {
        let any = u32::from(AtomEnum::ANY);
        Ok(self.connection.get_property(false, window, property, any, 0, length)?.reply()?.value)
    }

    /// A property made of 32-bit values: windows, atoms, numbers.
    fn values(&self, window: Window, property: u32) -> Result<Vec<u32>, ReplyError> {
        let any = u32::from(AtomEnum::ANY);
        let reply = self.connection.get_property(false, window, property, any, 0, 32)?.reply()?;
        Ok(reply.value32().map(Iterator::collect).unwrap_or_default())
    }

    fn active_window(&self) -> Result<Option<Window>, ReplyError> {
        let window = self.values(self.root, self.atoms._NET_ACTIVE_WINDOW)?.first().copied();
        Ok(window.filter(|window| *window != x11rb::NONE))
    }

    fn title(&self, window: Window) -> Result<String, ReplyError> {
        let title = self.property(window, self.atoms._NET_WM_NAME, TITLE_LENGTH)?;
        if !title.is_empty() {
            return Ok(String::from_utf8_lossy(&title).into_owned());
        }
        // The old property is Latin-1.
        let title = self.property(window, AtomEnum::WM_NAME.into(), TITLE_LENGTH)?;
        Ok(title.into_iter().map(char::from).collect())
    }

    fn focused_app(&self) -> Result<Option<FocusedApp>, ReplyError> {
        let Some(window) = self.active_window()? else { return Ok(None) };
        // A few old apps do not say which process they are; text can still go to them.
        let pid = self.values(window, self.atoms._NET_WM_PID)?.first().copied().unwrap_or(0);
        let mut name = if pid == 0 { String::new() } else { process_name(pid) };
        if name.is_empty() {
            // `WM_CLASS` is two NUL-terminated names, the program's first.
            let class = self.property(window, AtomEnum::WM_CLASS.into(), TITLE_LENGTH)?;
            name = class.split(|b| *b == 0).next().map(String::from_utf8_lossy).unwrap_or_default().into_owned();
        }
        Ok(Some(FocusedApp {
            window_id: window.to_string(),
            process_name: name,
            title: self.title(window)?,
            pid,
            // The virtual keyboard reaches every window, whoever runs it.
            elevated: false,
        }))
    }

    /// Asks the window manager to raise and focus a window, as a taskbar would.
    fn activate(&self, window: Window) -> Result<(), ReplyError> {
        const FROM_PAGER: u32 = 2;
        let message = ClientMessageEvent::new(32, window, self.atoms._NET_ACTIVE_WINDOW, [FROM_PAGER, 0, 0, 0, 0]);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        self.connection.send_event(false, self.root, mask, message)?.check()
    }
}

/// The X server, connected to on first use. An idle connection costs nothing.
#[derive(Default)]
pub(super) struct X11 {
    session: Mutex<Option<Session>>,
}

impl X11 {
    /// `None` when the server cannot be asked; `Some(Err)` when it refused, which means a closed window.
    fn ask<T>(&self, question: impl FnOnce(&Session) -> Result<T, ReplyError>) -> Option<Result<T, ()>> {
        let mut slot = self.session.lock();
        let session = match &mut *slot {
            Some(session) => session,
            empty => match Session::open() {
                Ok(session) => empty.insert(session),
                Err(error) => {
                    log::warn!(target: "platform", "cannot connect to the X server: {error}");
                    return None;
                }
            },
        };
        match question(session) {
            Ok(answer) => Some(Ok(answer)),
            Err(ReplyError::X11Error(_)) => Some(Err(())),
            Err(ReplyError::ConnectionError(_)) => {
                *slot = None;
                None
            }
        }
    }

    pub fn focused_app(&self) -> Option<FocusedApp> {
        self.ask(Session::focused_app)?.ok()?
    }

    pub fn is_active(&self, window_id: &str) -> bool {
        let window = parse_window(window_id);
        window.is_some() && matches!(self.ask(Session::active_window), Some(Ok(active)) if active == window)
    }

    /// A server that cannot be asked is no reason to call a window closed.
    pub fn is_alive(&self, window_id: &str) -> bool {
        let Some(window) = parse_window(window_id) else { return false };
        self.ask(|x| x.connection.get_window_attributes(window)?.reply()).is_none_or(|answer| answer.is_ok())
    }

    pub fn activate(&self, window_id: &str) -> bool {
        let Some(window) = parse_window(window_id) else { return false };
        matches!(self.ask(|x| x.activate(window)), Some(Ok(())))
    }

    /// The desktop or a panel. A closed window is neither: that is "target closed", not "no target".
    pub fn is_shell_window(&self, window_id: &str) -> bool {
        let Some(window) = parse_window(window_id) else { return true };
        let shell = |x: &Session| {
            let shell_types = [x.atoms._NET_WM_WINDOW_TYPE_DESKTOP, x.atoms._NET_WM_WINDOW_TYPE_DOCK];
            Ok(x.values(window, x.atoms._NET_WM_WINDOW_TYPE)?.iter().any(|kind| shell_types.contains(kind)))
        };
        matches!(self.ask(shell), Some(Ok(true)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_an_x11_session_from_wayland() {
        assert!(session_is_x11(Some("x11"), false, true));
        assert!(!session_is_x11(Some("wayland"), true, true));
        // Started outside a login session: go by the displays.
        assert!(session_is_x11(None, false, true));
        assert!(session_is_x11(Some("tty"), false, true));
        assert!(!session_is_x11(None, true, true));
        assert!(!session_is_x11(None, false, false));
    }

    #[test]
    fn parses_window_ids() {
        assert_eq!(parse_window("58720263"), Some(58_720_263));
        for id in ["", "0", "abc", "-5", "+1", "1e3", " 12", "99999999999999999999999"] {
            assert_eq!(parse_window(id), None, "{id}");
        }
    }

    #[test]
    fn names_the_process() {
        assert!(!process_name(std::process::id()).is_empty());
        assert_eq!(process_name(u32::MAX), "");
        assert_eq!(exe_name("slack"), "slack");
        assert_eq!(exe_name("firefox (deleted)"), "firefox");
    }
}
