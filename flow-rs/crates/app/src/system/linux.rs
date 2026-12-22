//! Linux: a lock file and a socket for the single instance, D-Bus for sleep,
//! screen lock and appearance changes (logind, the screen saver, the desktop
//! portal), an XDG autostart entry, and `xdg-open`.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use flow_core::config::ThemeSetting;
use flow_core::types::ThemeInfo;
use futures_util::StreamExt as _;
use parking_lot::{Condvar, Mutex};
use zbus::zvariant::OwnedValue;

use super::{Handler, SystemEvent};

/// The desktop entry's id, also the name of the autostart entry.
const APP_ID: &str = "computer.flow.dictation";

// ── Single instance ────────────────────────────────────────────────────────

/// Listens for the arguments of later instances; taken by [`create_main_window`].
static LISTENER: Mutex<Option<UnixListener>> = Mutex::new(None);

/// The lock and socket of the instance using `user_data`. Like the Windows lock it
/// is per user-data folder, so test instances with their own folder coexist.
fn instance_path(user_data: &Path, extension: &str) -> PathBuf {
    let folder = user_data.as_os_str().as_encoded_bytes();
    let hash = folder.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100_0000_01b3));
    let dir = match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir,
        _ => user_data.to_path_buf(),
    };
    dir.join(format!("{APP_ID}.{hash:016x}.{extension}"))
}

/// Create private directories before the logger and history database open
/// files. Leave the permissions of existing, possibly user-supplied paths alone.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Takes the single-instance lock for `user_data`. On failure, forwards `args`
/// to the running instance and returns false.
pub fn acquire_single_instance(args: &[String], user_data: &Path) -> bool {
    let socket = instance_path(user_data, "sock");
    let lock_path = instance_path(user_data, "lock");
    let _ = lock_path.parent().map(create_private_dir);
    let lock = match OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path) {
        Ok(lock) => lock,
        // Without a lock two copies could run, but refusing to start would be worse.
        Err(err) => {
            eprintln!("Flow: no single-instance lock at {}: {err}", lock_path.display());
            return true;
        }
    };
    if matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)) {
        if let Err(err) = send_args(&socket, args) {
            eprintln!("Flow is already running but did not answer: {err}");
        }
        return false;
    }
    // Deliberately leaked: the lock lives as long as the process.
    std::mem::forget::<File>(lock);
    // We hold the lock, so a socket still there was left by a crash.
    let _ = fs::remove_file(&socket);
    match UnixListener::bind(&socket) {
        Ok(listener) => *LISTENER.lock() = Some(listener),
        Err(err) => eprintln!("Flow: later launches cannot reach this one: {err}"),
    }
    true
}

fn send_args(socket: &Path, args: &[String]) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(args.join("\u{1f}").as_bytes())
}

fn read_args(stream: UnixStream) -> io::Result<Vec<String>> {
    // One stuck or oversized client must not hold up the next.
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut bytes = Vec::new();
    stream.take(64 * 1024).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).split('\u{1f}').filter(|a| !a.is_empty()).map(str::to_string).collect())
}

// ── System events ──────────────────────────────────────────────────────────

/// Starts the listeners behind [`SystemEvent`]. (On Windows a hidden window
/// receives these; Linux has no such window, only two blocked threads.)
pub fn create_main_window(handler: Handler) -> io::Result<()> {
    if let Some(listener) = LISTENER.lock().take() {
        let handler = handler.clone();
        std::thread::Builder::new().name("flow-instances".into()).spawn(move || {
            for stream in listener.incoming() {
                match stream.and_then(read_args) {
                    Ok(args) => handler(SystemEvent::SecondInstance(args)),
                    Err(err) => log::warn!(target: "app", "a second instance could not be read: {err}"),
                }
            }
        })?;
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    std::thread::Builder::new().name("flow-system".into()).spawn(move || {
        runtime.block_on(async {
            // A desktop without one of these services only loses that service's events.
            tokio::join!(
                report("sleep", watch_sleep(&handler)),
                report("screen lock", watch_lock(&handler)),
                report("appearance", watch_appearance(&handler)),
            );
        });
    })?;
    Ok(())
}

async fn report(what: &str, watch: impl Future<Output = zbus::Result<()>>) {
    if let Err(err) = watch.await {
        log::info!(target: "app", "no {what} notifications: {err}");
    }
}

/// logind sends `PrepareForSleep(true)` before sleeping and `(false)` on waking.
async fn watch_sleep(handler: &Handler) -> zbus::Result<()> {
    let bus = zbus::Connection::system().await?;
    let manager =
        zbus::Proxy::new(&bus, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager")
            .await?;
    let mut signals = manager.receive_signal("PrepareForSleep").await?;
    while let Some(signal) = signals.next().await {
        if let Ok(false) = signal.body().deserialize::<bool>() {
            handler(SystemEvent::Resumed);
        }
    }
    Ok(())
}

/// Why the session is out of the user's hands, by who says so.
#[derive(Default)]
struct Away {
    logind: bool,
    screen_saver: bool,
}

impl Away {
    /// Applies `change`; the event to send when that changes the outcome.
    fn update(&mut self, change: impl FnOnce(&mut Self)) -> Option<SystemEvent> {
        let before = self.logind || self.screen_saver;
        change(self);
        match (before, self.logind || self.screen_saver) {
            (false, true) => Some(SystemEvent::Locked),
            (true, false) => Some(SystemEvent::Unlocked),
            _ => None,
        }
    }
}

/// Reports the session being locked, or replaced on screen by another user's.
/// Keyboards are read below the desktop, so nothing but this keeps Flow from
/// hearing what is typed there and pasting into it.
async fn watch_lock(handler: &Handler) -> zbus::Result<()> {
    let away = Mutex::new(Away::default());
    let update = |change: &dyn Fn(&mut Away)| {
        if let Some(event) = away.lock().update(change) {
            handler(event);
        }
    };
    tokio::join!(
        report("logind session", watch_session(|value| update(&|away| away.logind = value))),
        report("screen saver", watch_screen_saver(|value| update(&|away| away.screen_saver = value))),
    );
    Ok(())
}

/// logind knows which session is on screen, and GNOME and KDE tell it about their lock screens.
async fn watch_session(away: impl Fn(bool)) -> zbus::Result<()> {
    const LOGIND: &str = "org.freedesktop.login1";
    const SESSION: &str = "org.freedesktop.login1.Session";
    let bus = zbus::Connection::system().await?;
    // "auto" is the caller's session, or its user's graphical one, but signals come from the real path.
    let own = zbus::Proxy::new(&bus, LOGIND, "/org/freedesktop/login1/session/auto", SESSION).await?;
    let id: String = own.get_property("Id").await?;
    let manager = zbus::Proxy::new(&bus, LOGIND, "/org/freedesktop/login1", "org.freedesktop.login1.Manager").await?;
    let path: zbus::zvariant::OwnedObjectPath = manager.call("GetSession", &(id,)).await?;
    let changes = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIND)?
        .path(path.clone())?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .build();
    let mut changes = zbus::MessageStream::for_match_rule(changes, &bus, None).await?;
    let session: zbus::Proxy<'_> = zbus::proxy::Builder::new(&bus)
        .destination(LOGIND)?
        .path(path)?
        .interface(SESSION)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    loop {
        let locked: bool = session.get_property("LockedHint").await?;
        let active: bool = session.get_property("Active").await?;
        away(locked || !active);
        if changes.next().await.is_none() {
            return Ok(());
        }
    }
}

/// Desktops announce the lock screen as a screen saver: GNOME under its own name,
/// KDE and others under the freedesktop one.
async fn watch_screen_saver(away: impl Fn(bool)) -> zbus::Result<()> {
    let bus = zbus::Connection::session().await?;
    let rule = |interface: &'static str| {
        zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(interface)
            .and_then(|rule| rule.member("ActiveChanged"))
            .map(|rule| rule.build())
    };
    let gnome = zbus::MessageStream::for_match_rule(rule("org.gnome.ScreenSaver")?, &bus, None).await?;
    let others = zbus::MessageStream::for_match_rule(rule("org.freedesktop.ScreenSaver")?, &bus, None).await?;
    let mut signals = futures_util::stream::select(gnome, others);
    while let Some(message) = signals.next().await {
        if let Ok(message) = message
            && let Ok(active) = message.body().deserialize::<bool>()
        {
            away(active);
        }
    }
    Ok(())
}

async fn settings_portal(bus: &zbus::Connection) -> zbus::Result<zbus::Proxy<'static>> {
    zbus::Proxy::new(
        bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await
}

async fn watch_appearance(handler: &Handler) -> zbus::Result<()> {
    let bus = zbus::Connection::session().await?;
    let portal = settings_portal(&bus).await?;
    let mut signals = portal.receive_signal("SettingChanged").await?;
    while let Some(signal) = signals.next().await {
        let body = signal.body();
        let Ok((namespace, _key, _value)) = body.deserialize::<(String, String, OwnedValue)>() else { continue };
        if !NAMESPACES.contains(&namespace.as_str()) {
            continue;
        }
        match read_appearance(&portal).await {
            Ok(next) if *appearance().lock() != next => {
                *appearance().lock() = next;
                handler(SystemEvent::SettingsChanged);
            }
            Ok(_) => {}
            Err(err) => log::warn!(target: "app", "could not read the desktop's appearance: {err}"),
        }
    }
    Ok(())
}

static QUIT: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Holds the main thread until [`quit`].
pub fn run_message_loop() {
    let mut quit = QUIT.0.lock();
    while !*quit {
        QUIT.1.wait(&mut quit);
    }
}

/// Lets [`run_message_loop`] return. Any thread.
pub fn quit() {
    *QUIT.0.lock() = true;
    QUIT.1.notify_all();
}

// ── Theme ──────────────────────────────────────────────────────────────────

/// The accent when the desktop does not name one, the same as on Windows.
const FALLBACK_ACCENT: &str = "#0067c0";
const APPEARANCE: &str = "org.freedesktop.appearance";
const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
const NAMESPACES: [&str; 2] = [APPEARANCE, GNOME_INTERFACE];
/// How long startup waits for the portal before going with the defaults.
const PORTAL_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq)]
struct Appearance {
    dark: bool,
    accent: String,
    high_contrast: bool,
    reduced_motion: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self { dark: false, accent: FALLBACK_ACCENT.into(), high_contrast: false, reduced_motion: false }
    }
}

type Settings = HashMap<String, HashMap<String, OwnedValue>>;

fn parse_appearance(settings: &Settings) -> Appearance {
    let get = |namespace: &str, key: &str| settings.get(namespace)?.get(key);
    let number = |key: &str| get(APPEARANCE, key).and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
    let accent = get(APPEARANCE, "accent-color")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <(f64, f64, f64)>::try_from(v).ok())
        // Out-of-range components mean "no accent colour".
        .filter(|(r, g, b)| [r, g, b].iter().all(|c| (0.0..=1.0).contains(*c)))
        .map(|(r, g, b)| {
            let byte = |c: f64| (c * 255.0).round() as u8;
            format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b))
        });
    let animations = get(GNOME_INTERFACE, "enable-animations").and_then(|v| bool::try_from(v).ok()).unwrap_or(true);
    Appearance {
        dark: number("color-scheme") == 1,
        accent: accent.unwrap_or_else(|| FALLBACK_ACCENT.into()),
        high_contrast: number("contrast") == 1,
        reduced_motion: number("reduced-motion") == 1 || !animations,
    }
}

async fn read_appearance(portal: &zbus::Proxy<'_>) -> zbus::Result<Appearance> {
    let settings: Settings = portal.call("ReadAll", &(NAMESPACES.as_slice(),)).await?;
    Ok(parse_appearance(&settings))
}

/// The desktop's appearance, read once and then kept current by [`watch_appearance`],
/// so asking for the theme never waits on D-Bus.
fn appearance() -> &'static Mutex<Appearance> {
    static CURRENT: OnceLock<Mutex<Appearance>> = OnceLock::new();
    CURRENT.get_or_init(|| Mutex::new(first_appearance().unwrap_or_default()))
}

fn first_appearance() -> Option<Appearance> {
    let (tx, rx) = std::sync::mpsc::channel();
    // Its own thread and runtime: this may be called from inside the app's runtime.
    std::thread::Builder::new()
        .name("flow-appearance".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
            let read = async {
                let bus = zbus::Connection::session().await?;
                read_appearance(&settings_portal(&bus).await?).await
            };
            let result = runtime.block_on(async { tokio::time::timeout(PORTAL_TIMEOUT, read).await.ok() })?;
            tx.send(result).ok()
        })
        .ok()?;
    match rx.recv_timeout(PORTAL_TIMEOUT * 2).ok()? {
        Ok(appearance) => Some(appearance),
        Err(err) => {
            log::info!(target: "app", "no desktop portal, using the default appearance: {err}");
            None
        }
    }
}

/// The system theme with `general.theme` applied on top.
pub fn system_theme(setting: ThemeSetting) -> ThemeInfo {
    let current = appearance().lock().clone();
    let dark = match setting {
        ThemeSetting::System => current.dark,
        ThemeSetting::Light => false,
        ThemeSetting::Dark => true,
    };
    ThemeInfo {
        dark,
        accent: current.accent,
        high_contrast: current.high_contrast,
        reduced_motion: current.reduced_motion,
    }
}

// ── Launch at login ────────────────────────────────────────────────────────

/// Quotes one `Exec` argument as the Desktop Entry Specification asks.
fn exec_quote(arg: &str) -> String {
    let mut out = String::from("\"");
    for c in arg.chars() {
        match c {
            // Escaped once for the quoted argument and once more for the string value.
            '"' | '`' | '$' => out.extend(['\\', '\\', c]),
            '\\' => out.push_str(r"\\\\"),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn autostart_entry(exe: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Flow\nComment=Push-to-talk dictation\nExec={} --hidden\nIcon={APP_ID}\nTerminal=false\n",
        exec_quote(&exe.to_string_lossy())
    )
}

/// Adds or removes the autostart entry that starts Flow hidden in the tray.
pub fn set_launch_at_login(enabled: bool, exe: &Path) -> io::Result<()> {
    set_autostart(enabled, exe, &crate::paths::xdg_config_home().join("autostart"))
}

fn set_autostart(enabled: bool, exe: &Path, dir: &Path) -> io::Result<()> {
    let file = dir.join(format!("{APP_ID}.desktop"));
    if !enabled {
        return match fs::remove_file(&file) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        };
    }
    let entry = autostart_entry(exe);
    if fs::read_to_string(&file).is_ok_and(|current| current == entry) {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    fs::write(file, entry)
}

// ── Shell ──────────────────────────────────────────────────────────────────

/// Opens a file, folder or URL with its default handler.
pub fn shell_open(target: &str) -> bool {
    use std::process::{Command, Stdio};
    let spawned =
        Command::new("xdg-open").arg(target).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    match spawned {
        Ok(mut child) => {
            // Reaps the process; some handlers keep xdg-open running as long as they are.
            std::thread::spawn(move || child.wait());
            true
        }
        Err(err) => {
            log::warn!(target: "app", "xdg-open: {err}");
            false
        }
    }
}

/// Windows needs permission to hand over the foreground; Linux has no counterpart.
pub fn allow_set_foreground(_pid: u32) {}

/// Nothing to set up: winit handles scaling and the desktop entry the identity.
pub fn init_process() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use zbus::zvariant::Value;

    fn owned(value: Value<'_>) -> OwnedValue {
        value.try_to_owned().unwrap()
    }

    #[test]
    fn new_history_directories_are_private() {
        let home = tempfile::tempdir().unwrap();
        let data = home.path().join(".config/flow");
        create_private_dir(&data).unwrap();
        assert_eq!(fs::metadata(&data).unwrap().permissions().mode() & 0o077, 0);
    }

    #[test]
    fn reads_the_portal_settings() {
        assert_eq!(parse_appearance(&Settings::new()), Appearance::default());
        let settings = Settings::from([
            (
                APPEARANCE.into(),
                HashMap::from([
                    ("color-scheme".into(), owned(Value::from(1u32))),
                    ("contrast".into(), owned(Value::from(1u32))),
                    ("accent-color".into(), owned(Value::from((0.2, 1.0, 0.0)))),
                ]),
            ),
            (GNOME_INTERFACE.into(), HashMap::from([("enable-animations".into(), owned(Value::from(false)))])),
        ]);
        assert_eq!(
            parse_appearance(&settings),
            Appearance { dark: true, accent: "#33ff00".into(), high_contrast: true, reduced_motion: true }
        );
    }

    #[test]
    fn ignores_an_accent_that_is_out_of_range() {
        let settings = Settings::from([(
            APPEARANCE.into(),
            HashMap::from([("accent-color".into(), owned(Value::from((-1.0, -1.0, -1.0))))]),
        )]);
        assert_eq!(parse_appearance(&settings).accent, FALLBACK_ACCENT);
    }

    #[test]
    fn stays_locked_until_nobody_says_so() {
        let mut away = Away::default();
        assert_eq!(away.update(|a| a.logind = false), None);
        assert_eq!(away.update(|a| a.screen_saver = true), Some(SystemEvent::Locked));
        assert_eq!(away.update(|a| a.logind = true), None);
        assert_eq!(away.update(|a| a.screen_saver = false), None);
        assert_eq!(away.update(|a| a.logind = false), Some(SystemEvent::Unlocked));
    }

    #[test]
    fn forwards_arguments_between_instances() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let args = vec!["--page".to_string(), "models".to_string()];
        send_args(&socket, &args).unwrap();
        assert_eq!(read_args(listener.accept().unwrap().0).unwrap(), args);
        send_args(&socket, &[]).unwrap();
        assert!(read_args(listener.accept().unwrap().0).unwrap().is_empty());
    }

    #[test]
    fn writes_and_removes_the_autostart_entry() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = dir.path().join("autostart");
        let file = autostart.join("computer.flow.dictation.desktop");
        let exe = Path::new("/home/me/my apps/Flow");
        set_autostart(false, exe, &autostart).unwrap();
        set_autostart(true, exe, &autostart).unwrap();
        set_autostart(true, exe, &autostart).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.contains("\nExec=\"/home/me/my apps/Flow\" --hidden\n"), "{text}");
        set_autostart(false, exe, &autostart).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn quotes_exec_arguments() {
        assert_eq!(exec_quote("/a b/100%"), "\"/a b/100%%\"");
        assert_eq!(exec_quote("/a$b"), r#""/a\\$b""#);
    }
}
