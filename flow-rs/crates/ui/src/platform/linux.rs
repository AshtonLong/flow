//! The Linux side of [`super`]: what the desktop says about its appearance,
//! asked through the XDG settings portal, and the clipboard.

use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use flow_core::types::ThemeInfo;

/// The portal's namespaces with anything about appearance. The GNOME ones are
/// absent on other desktops.
const NAMESPACES: &str =
    "['org.freedesktop.appearance', 'org.gnome.desktop.interface', 'org.gnome.desktop.a11y.interface']";

/// The desktop's appearance. Asked once: it stands in until the main process
/// answers, and changes arrive from there.
pub fn system_theme() -> ThemeInfo {
    static THEME: OnceLock<ThemeInfo> = OnceLock::new();
    THEME.get_or_init(|| from_portal().or_else(from_gsettings).unwrap_or_else(light)).clone()
}

fn light() -> ThemeInfo {
    ThemeInfo { dark: false, accent: "#0067c0".into(), high_contrast: false, reduced_motion: false }
}

/// Runs a short query and returns what it prints: `None` if it fails or has
/// not answered in half a second (the window is waiting to open).
fn query(program: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(500);
    // The answers (a few KB) fit in the pipe, so the process can exit before they are read.
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Ok(Some(_)) => return None,
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    std::io::read_to_string(child.stdout.take()?).ok()
}

fn from_portal() -> Option<ThemeInfo> {
    let reply = query(
        "gdbus",
        &[
            "call",
            "--session",
            "--dest",
            "org.freedesktop.portal.Desktop",
            "--object-path",
            "/org/freedesktop/portal/desktop",
            "--method",
            "org.freedesktop.portal.Settings.ReadAll",
            NAMESPACES,
        ],
    )?;
    parse_portal(&reply)
}

/// Reads the portal's answer, printed as a GVariant:
/// `({'org.freedesktop.appearance': {'color-scheme': <uint32 1>, …}, …},)`.
/// `None` when it says nothing about the colour scheme.
fn parse_portal(reply: &str) -> Option<ThemeInfo> {
    const APPEARANCE: &str = "org.freedesktop.appearance";
    let get = |namespace: &str, key: &str| {
        let section = reply.split_once(&format!("'{namespace}': {{"))?.1.split('}').next()?;
        Some(section.split_once(&format!("'{key}': <"))?.1.split('>').next()?.trim())
    };
    let number = |key: &str| get(APPEARANCE, key).map(|v| v.trim_start_matches("uint32 "));
    Some(ThemeInfo {
        // 0: no preference, 1: dark, 2: light.
        dark: number("color-scheme")? == "1",
        accent: get(APPEARANCE, "accent-color").and_then(parse_accent).unwrap_or(light().accent),
        high_contrast: number("contrast") == Some("1")
            || get("org.gnome.desktop.a11y.interface", "high-contrast") == Some("true"),
        reduced_motion: number("reduced-motion") == Some("1")
            || get("org.gnome.desktop.interface", "enable-animations") == Some("false"),
    })
}

/// `(0.2, 0.5, 0.9)` as `#rrggbb`. Out-of-range values mean that no accent is set.
fn parse_accent(value: &str) -> Option<String> {
    let mut rgb = value.trim_matches(['(', ')']).split(',').map(|v| v.trim().parse::<f64>().ok());
    let mut channel = || rgb.next().flatten().filter(|v| (0.0..=1.0).contains(v)).map(|v| (v * 255.0).round() as u8);
    let (r, g, b) = (channel()?, channel()?, channel()?);
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}

/// GNOME without a portal.
fn from_gsettings() -> Option<ThemeInfo> {
    let get = |schema: &str, key: &str| query("gsettings", &["get", schema, key]);
    let scheme = get("org.gnome.desktop.interface", "color-scheme")?;
    Some(ThemeInfo {
        dark: scheme.contains("prefer-dark"),
        high_contrast: get("org.gnome.desktop.a11y.interface", "high-contrast").is_some_and(|v| v.trim() == "true"),
        reduced_motion: get("org.gnome.desktop.interface", "enable-animations").is_some_and(|v| v.trim() == "false"),
        ..light()
    })
}

/// Whether this is a Wayland session, where apps cannot see each other's windows.
/// The same test `flow_win`'s Linux platform makes.
pub fn wayland_session() -> bool {
    match std::env::var("XDG_SESSION_TYPE").as_deref() {
        Ok("x11") => false,
        Ok("wayland") => true,
        _ => std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()),
    }
}

/// Plain-text clipboard. Wayland gives the clipboard only to the client with
/// the focus, so it goes through the window's own connection.
pub mod clipboard {
    use egui_winit::winit::window::Window;
    use parking_lot::Mutex;
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

    enum Backend {
        Wayland(smithay_clipboard::Clipboard),
        X11(arboard::Clipboard),
    }

    static BACKEND: Mutex<Option<Backend>> = Mutex::new(None);

    /// Connects to the clipboard of `window`'s display.
    pub fn connect(window: &Window) {
        let backend = match window.display_handle().map(|h| h.as_raw()) {
            // SAFETY: the display outlives the clipboard: `disconnect` runs before the event loop ends.
            Ok(RawDisplayHandle::Wayland(display)) => {
                Some(Backend::Wayland(unsafe { smithay_clipboard::Clipboard::new(display.display.as_ptr()) }))
            }
            _ => arboard::Clipboard::new()
                .map_err(|err| log::warn!(target: "settings", "no clipboard: {err}"))
                .ok()
                .map(Backend::X11),
        };
        *BACKEND.lock() = backend;
    }

    /// Lets go of the display. Call before the event loop ends.
    pub fn disconnect() {
        *BACKEND.lock() = None;
    }

    pub fn get_text() -> Option<String> {
        match BACKEND.lock().as_mut()? {
            Backend::Wayland(clipboard) => clipboard.load().ok(),
            Backend::X11(clipboard) => clipboard.get_text().ok(),
        }
    }

    pub fn set_text(text: &str) {
        match BACKEND.lock().as_mut() {
            Some(Backend::Wayland(clipboard)) => clipboard.store(text),
            Some(Backend::X11(clipboard)) => {
                if let Err(err) = clipboard.set_text(text) {
                    log::warn!(target: "settings", "could not copy: {err}");
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GNOME: &str = "({'org.gnome.desktop.interface': {'enable-animations': <true>, 'accent-color': <'blue'>, \
        'avatar-directories': <@as []>, 'color-scheme': <'prefer-dark'>}, 'org.freedesktop.appearance': \
        {'contrast': <uint32 0>, 'color-scheme': <uint32 1>, 'reduced-motion': <uint32 0>, 'accent-color': \
        <(0.20784313976764679, 0.51764708757400513, 0.89411765336990356)>}, 'org.gnome.desktop.a11y.interface': \
        {'high-contrast': <false>}},)";

    #[test]
    fn reads_the_portals_answer() {
        let theme = ThemeInfo { dark: true, accent: "#3584e4".into(), ..light() };
        assert_eq!(parse_portal(GNOME), Some(theme));
    }

    #[test]
    fn reads_contrast_and_motion_from_gnomes_own_settings() {
        let reply = GNOME.replace("'high-contrast': <false>", "'high-contrast': <true>");
        let reply = reply.replace("'enable-animations': <true>", "'enable-animations': <false>");
        let theme = parse_portal(&reply).unwrap_or_default();
        assert!(theme.high_contrast && theme.reduced_motion);
    }

    #[test]
    fn other_desktops_have_only_the_shared_namespace() {
        let reply =
            "({'org.freedesktop.appearance': {'color-scheme': <uint32 2>, 'accent-color': <(-1.0, -1.0, -1.0)>}},)";
        assert_eq!(parse_portal(reply), Some(light()));
        assert_eq!(parse_portal("(@a{sa{sv}} {},)"), None);
    }

    #[test]
    fn a_query_that_fails_or_hangs_is_given_up() {
        assert_eq!(query("flow-no-such-program", &[]), None);
        assert_eq!(query("false", &[]), None);
        let start = Instant::now();
        assert_eq!(query("sleep", &["30"]), None);
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
