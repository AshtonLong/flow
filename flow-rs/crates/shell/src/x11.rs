//! X11 helpers for the overlay on Linux: the pill's window and where it goes.
//!
//! Wayland gives clients no way to place a window or keep it on top, so on
//! Wayland sessions this talks to XWayland, whose override-redirect windows
//! the compositor stacks above everything else and leaves where they are.

use std::time::Duration;

use flow_core::config::OverlayPosition;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::{ConnectError, ConnectionError, ReplyOrIdError};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, BackingStore, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, Gcontext, ImageFormat, ImageOrder, PropMode, Screen, StackMode, VisualClass, Visualid,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// The window's margin from the work-area edge, in CSS pixels.
const MARGIN: f32 = 28.0;
/// Kept free at the bottom for a panel when the window manager publishes no
/// work area (wlroots compositors), in CSS pixels.
const PANEL: f32 = 40.0;
const DEFAULT_REFRESH: f64 = 60.0;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CURRENT_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_ABOVE,
        _NET_WM_STATE_SKIP_PAGER,
        _NET_WM_STATE_SKIP_TASKBAR,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NOTIFICATION,
        _NET_WORKAREA,
        UTF8_STRING,
    }
}

/// Why there is no overlay window.
#[derive(Debug)]
pub(crate) enum HostError {
    /// No X server (on Wayland: no XWayland).
    Connect(ConnectError),
    /// The server has no 32-bit visual, so nothing could be see-through.
    NoAlphaVisual,
    X11(ReplyOrIdError),
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(err) => write!(f, "no X display: {err}"),
            Self::NoAlphaVisual => write!(f, "the X server has no 32-bit visual"),
            Self::X11(err) => write!(f, "{err}"),
        }
    }
}

/// A rectangle in root-window pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn intersect(self, other: Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let width = (self.x + self.width).min(other.x + other.width) - x;
        let height = (self.y + self.height).min(other.y + other.height) - y;
        (width > 0 && height > 0).then_some(Rect { x, y, width, height })
    }

    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }
}

/// Where the pill goes, how large it is drawn and how often it is redrawn.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Placement {
    pub origin: (i32, i32),
    pub size: (u32, u32),
    pub dpr: f32,
    pub period: Duration,
}

/// The connection to the X server and the pill's (unmapped) window.
pub(crate) struct Host {
    conn: RustConnection,
    atoms: Atoms,
    root: u32,
    root_area: Rect,
    window: u32,
    gc: Gcontext,
    /// The server wants the least significant byte first (every PC).
    little_endian: bool,
    /// The pixels in the server's layout, kept between frames.
    pixels: Vec<u8>,
}

impl Host {
    /// Connects and creates the window: per-pixel alpha, click-through, never
    /// focused, not in the taskbar.
    pub(crate) fn connect() -> Result<Self, HostError> {
        let (conn, screen) = x11rb::connect(None).map_err(HostError::Connect)?;
        let screen = conn.setup().roots.get(screen).ok_or(HostError::NoAlphaVisual)?.clone();
        let visual = alpha_visual(&screen).ok_or(HostError::NoAlphaVisual)?;
        Self::create(conn, &screen, visual).map_err(HostError::X11)
    }

    fn create(conn: RustConnection, screen: &Screen, visual: Visualid) -> Result<Self, ReplyOrIdError> {
        let atoms = Atoms::new(&conn)?.reply()?;

        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual)?;
        let window = conn.generate_id()?;
        let look = CreateWindowAux::new()
            // Transparent; a border colour is required when the depth differs from the root's.
            .background_pixel(0)
            .border_pixel(0)
            .colormap(colormap)
            .backing_store(BackingStore::WHEN_MAPPED)
            // The window manager neither moves, decorates nor focuses it.
            .override_redirect(1);
        conn.create_window(32, window, screen.root, 0, 0, 1, 1, 0, WindowClass::INPUT_OUTPUT, visual, &look)?
            .check()?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new().graphics_exposures(0))?.check()?;

        let atom = u32::from(AtomEnum::ATOM);
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_WINDOW_TYPE,
            atom,
            &[atoms._NET_WM_WINDOW_TYPE_NOTIFICATION],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_STATE,
            atom,
            &[atoms._NET_WM_STATE_ABOVE, atoms._NET_WM_STATE_SKIP_TASKBAR, atoms._NET_WM_STATE_SKIP_PAGER],
        )?;
        conn.change_property8(PropMode::REPLACE, window, atoms._NET_WM_NAME, atoms.UTF8_STRING, b"Flow overlay")?;
        conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, b"Flow overlay")?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"flow-overlay\0Flow\0",
        )?;

        let host = Self {
            little_endian: conn.setup().image_byte_order == ImageOrder::LSB_FIRST,
            root: screen.root,
            root_area: Rect {
                x: 0,
                y: 0,
                width: i32::from(screen.width_in_pixels),
                height: i32::from(screen.height_in_pixels),
            },
            conn,
            atoms,
            window,
            gc,
            pixels: Vec::new(),
        };
        host.let_clicks_through()?;
        host.conn.flush()?;
        Ok(host)
    }

    /// An empty input shape: every click goes to whatever is underneath.
    fn let_clicks_through(&self) -> Result<(), ReplyOrIdError> {
        let conn = &self.conn;
        let region = || -> Result<(), ReplyOrIdError> {
            // XFixes wants its version negotiated before anything else.
            conn.xfixes_query_version(5, 0)?.reply()?;
            let region = conn.generate_id()?;
            conn.xfixes_create_region(region, &[])?;
            conn.xfixes_set_window_shape_region(self.window, SK::INPUT, 0, 0, region)?.check()?;
            conn.xfixes_destroy_region(region)?;
            Ok(())
        };
        if let Err(err) = region() {
            log::debug!(target: "overlay", "XFixes input region failed ({err}); using the Shape extension");
            conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, self.window, 0, 0, &[])?.check()?;
        }
        Ok(())
    }

    /// Works out where the pill goes right now: the display, its work area and
    /// its scale can all have changed since the last time.
    /// `size` gives the window's size in device pixels for a scale.
    pub(crate) fn placement(&self, position: OverlayPosition, size: impl FnOnce(f32) -> (u32, u32)) -> Placement {
        let dpr = self.scale();
        let (monitor, refresh) = self.monitor();
        let area = work_area(monitor, self.published_work_area(), dpr);
        let size = size(dpr);
        let origin = place(area, position, size, dpr);
        Placement { origin, size, dpr, period: Duration::from_secs_f64(1.0 / refresh) }
    }

    /// `Xft.dpi` from the X resources: where desktops publish their scale.
    fn scale(&self) -> f32 {
        let resources = self
            .conn
            .get_property(false, self.root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 1 << 18)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| String::from_utf8_lossy(&reply.value).into_owned());
        scale_from_resources(&resources.unwrap_or_default())
    }

    /// The display to show the pill on and its refresh rate.
    ///
    /// On X11 that is the one with the pointer, as on Windows. XWayland only
    /// learns where the pointer is while it is over an X11 window, so on
    /// Wayland it is the primary display.
    fn monitor(&self) -> (Rect, f64) {
        let fallback = (self.root_area, DEFAULT_REFRESH);
        let Some(reply) = self.conn.randr_get_monitors(self.root, true).ok().and_then(|c| c.reply().ok()) else {
            return fallback;
        };
        let area = |m: &x11rb::protocol::randr::MonitorInfo| Rect {
            x: i32::from(m.x),
            y: i32::from(m.y),
            width: i32::from(m.width),
            height: i32::from(m.height),
        };
        let pointer = if on_wayland() {
            None
        } else {
            self.conn
                .query_pointer(self.root)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|p| (i32::from(p.root_x), i32::from(p.root_y)))
        };
        let monitors = &reply.monitors;
        let chosen = pointer
            .and_then(|(x, y)| monitors.iter().find(|m| area(m).contains(x, y)))
            .or_else(|| monitors.iter().find(|m| m.primary))
            .or_else(|| monitors.first());
        match chosen {
            Some(m) => {
                (area(m), m.outputs.first().and_then(|&output| self.refresh_rate(output)).unwrap_or(DEFAULT_REFRESH))
            }
            None => fallback,
        }
    }

    fn refresh_rate(&self, output: u32) -> Option<f64> {
        let resources = self.conn.randr_get_screen_resources_current(self.root).ok()?.reply().ok()?;
        let crtc = self.conn.randr_get_output_info(output, resources.config_timestamp).ok()?.reply().ok()?.crtc;
        let mode = self.conn.randr_get_crtc_info(crtc, resources.config_timestamp).ok()?.reply().ok()?.mode;
        let mode = resources.modes.iter().find(|m| m.id == mode)?;
        let total = f64::from(mode.htotal) * f64::from(mode.vtotal);
        let hz = f64::from(mode.dot_clock) / total;
        (24.0..=1000.0).contains(&hz).then_some(hz)
    }

    /// `_NET_WORKAREA` for the current desktop: the whole screen less its panels.
    fn published_work_area(&self) -> Option<Rect> {
        let numbers = |property| -> Vec<u32> {
            self.conn
                .get_property(false, self.root, property, AtomEnum::CARDINAL, 0, 1024)
                .ok()
                .and_then(|c| c.reply().ok())
                .and_then(|reply| reply.value32().map(Iterator::collect))
                .unwrap_or_default()
        };
        let desktop = numbers(self.atoms._NET_CURRENT_DESKTOP).first().copied().unwrap_or(0) as usize;
        let areas = numbers(self.atoms._NET_WORKAREA);
        let areas = areas.as_chunks::<4>().0;
        let area = areas.get(desktop).or_else(|| areas.first())?;
        let side = |v: u32| i32::try_from(v).unwrap_or(i32::MAX / 2);
        Some(Rect { x: side(area[0]), y: side(area[1]), width: side(area[2]), height: side(area[3]) })
    }

    /// Puts the window at `origin`, above everything else, and maps it.
    pub(crate) fn show(&self, origin: (i32, i32), size: (u32, u32)) -> Result<(), ConnectionError> {
        let place =
            ConfigureWindowAux::new().x(origin.0).y(origin.1).width(size.0).height(size.1).stack_mode(StackMode::ABOVE);
        self.conn.configure_window(self.window, &place)?;
        self.conn.map_window(self.window)?;
        Ok(())
    }

    pub(crate) fn hide(&mut self) -> Result<(), ConnectionError> {
        self.pixels = Vec::new();
        self.conn.unmap_window(self.window)?;
        self.conn.flush()
    }

    /// Draws a frame of premultiplied RGBA (tiny-skia) with a constant
    /// `opacity` on top of the per-pixel alpha.
    pub(crate) fn present(&mut self, rgba: &[u8], size: (u32, u32), opacity: f32) -> Result<(), ConnectionError> {
        encode(rgba, opacity, self.little_endian, &mut self.pixels);
        let stride = size.0 as usize * 4;
        if stride == 0 || self.pixels.len() != stride * size.1 as usize {
            return Ok(());
        }
        // One request holds the whole frame, except on servers with a small limit.
        let rows = (self.conn.maximum_request_bytes().saturating_sub(64) / stride).max(1);
        for (i, band) in self.pixels.chunks(stride * rows).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                size.0 as u16,
                (band.len() / stride) as u16,
                0,
                (i * rows) as i16,
                0,
                32,
                band,
            )?;
        }
        self.conn.flush()
    }

    /// Empties the event queue; only errors ever arrive in it. Fails once the
    /// server is gone.
    pub(crate) fn drain_events(&self) -> Result<(), ConnectionError> {
        while let Some(event) = self.conn.poll_for_event()? {
            if let Event::Error(err) = event {
                log::debug!(target: "overlay", "X11 error: {err:?}");
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn window(&self) -> u32 {
        self.window
    }
}

fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
}

/// The 32-bit TrueColor visual: the one with an alpha channel.
fn alpha_visual(screen: &Screen) -> Option<Visualid> {
    let depth = screen.allowed_depths.iter().find(|d| d.depth == 32)?;
    depth.visuals.iter().find(|v| v.class == VisualClass::TRUE_COLOR).map(|v| v.visual_id)
}

/// `Xft.dpi` as a scale factor, 1 when it is missing.
fn scale_from_resources(resources: &str) -> f32 {
    resources
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim() == "Xft.dpi")
        .and_then(|(_, dpi)| dpi.trim().parse::<f32>().ok())
        .filter(|dpi| dpi.is_finite())
        .map_or(1.0, |dpi| dpi.clamp(48.0, 768.0) / 96.0)
}

/// The part of `monitor` free of panels. `published` covers all displays at once.
fn work_area(monitor: Rect, published: Option<Rect>, dpr: f32) -> Rect {
    let without_panel = || {
        let panel = (PANEL * dpr).round() as i32;
        Rect { height: (monitor.height - panel).max(1), ..monitor }
    };
    published.and_then(|area| monitor.intersect(area)).unwrap_or_else(without_panel)
}

/// The window's top-left corner for `position` in the work area `area`.
fn place(area: Rect, position: OverlayPosition, (w, h): (u32, u32), dpr: f32) -> (i32, i32) {
    let (w, h) = (w as i32, h as i32);
    let margin = (MARGIN * dpr).round() as i32;
    let x = match position {
        OverlayPosition::BottomLeft | OverlayPosition::TopLeft => area.x + margin,
        OverlayPosition::BottomRight | OverlayPosition::TopRight => area.x + area.width - w - margin,
        OverlayPosition::BottomCenter | OverlayPosition::TopCenter => {
            area.x + ((area.width - w) as f32 / 2.0).round() as i32
        }
    };
    let y = match position {
        OverlayPosition::TopLeft | OverlayPosition::TopCenter | OverlayPosition::TopRight => area.y + margin,
        _ => area.y + area.height - h - margin,
    };
    (x, y)
}

/// Premultiplied RGBA to the server's ARGB32 (premultiplied too), scaled by `opacity`.
fn encode(rgba: &[u8], opacity: f32, little_endian: bool, out: &mut Vec<u8>) {
    let o = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    let fade = |v: u8| ((u32::from(v) * o + 127) / 255) as u8;
    out.clear();
    out.reserve(rgba.len());
    for p in rgba.as_chunks::<4>().0 {
        let [r, g, b, a] = p.map(fade);
        out.extend_from_slice(&if little_endian { [b, g, r, a] } else { [a, r, g, b] });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect { x: 0, y: 0, width: 1920, height: 1200 };

    #[test]
    fn places_the_pill_like_the_windows_overlay() {
        let area = Rect { x: 0, y: 32, width: 1920, height: 1168 };
        // 460 × 84 with a 28 px margin.
        assert_eq!(place(area, OverlayPosition::BottomCenter, (460, 84), 1.0), (730, 1088));
        assert_eq!(place(area, OverlayPosition::BottomLeft, (460, 84), 1.0), (28, 1088));
        assert_eq!(place(area, OverlayPosition::BottomRight, (460, 84), 1.0), (1432, 1088));
        assert_eq!(place(area, OverlayPosition::TopLeft, (460, 84), 1.0), (28, 60));
        assert_eq!(place(area, OverlayPosition::TopCenter, (460, 84), 1.0), (730, 60));
        assert_eq!(place(area, OverlayPosition::TopRight, (460, 84), 1.0), (1432, 60));
        // Twice the size and margin at 200 %.
        assert_eq!(place(area, OverlayPosition::BottomRight, (920, 168), 2.0), (944, 976));
        // A taller one keeps its margin.
        assert_eq!(place(area, OverlayPosition::BottomCenter, (460, 184), 1.0), (730, 988));
        // On a display to the right of the first one.
        let second = Rect { x: 1920, y: 0, width: 1000, height: 700 };
        assert_eq!(place(second, OverlayPosition::TopLeft, (460, 84), 1.0), (1948, 28));
    }

    #[test]
    fn work_area_is_the_displays_share_of_the_published_one() {
        let published = Rect { x: 0, y: 32, width: 3840, height: 1168 };
        assert_eq!(work_area(SCREEN, Some(published), 1.0), Rect { x: 0, y: 32, width: 1920, height: 1168 });
        let second = Rect { x: 1920, ..SCREEN };
        assert_eq!(work_area(second, Some(published), 1.0), Rect { x: 1920, y: 32, width: 1920, height: 1168 });
    }

    #[test]
    fn work_area_without_one_leaves_room_for_a_panel() {
        assert_eq!(work_area(SCREEN, None, 1.0), Rect { height: 1160, ..SCREEN });
        assert_eq!(work_area(SCREEN, None, 1.5), Rect { height: 1140, ..SCREEN });
        // A work area that misses the display altogether is no use either.
        let elsewhere = Rect { x: 5000, y: 0, width: 100, height: 100 };
        assert_eq!(work_area(SCREEN, Some(elsewhere), 1.0), Rect { height: 1160, ..SCREEN });
    }

    #[test]
    fn reads_the_scale_from_the_x_resources() {
        assert_eq!(scale_from_resources("Xcursor.size:\t24\nXft.antialias:\t1\nXft.dpi:\t96\nXft.rgba:\trgb\n"), 1.0);
        assert_eq!(scale_from_resources("Xft.dpi: 144"), 1.5);
        assert_eq!(scale_from_resources("Xft.dpi:\t192"), 2.0);
        assert_eq!(scale_from_resources(""), 1.0);
        assert_eq!(scale_from_resources("Xft.dpi:\tlots"), 1.0);
        assert_eq!(scale_from_resources("Xft.dpi:\t0"), 0.5);
    }

    #[test]
    fn encodes_pixels_in_the_servers_byte_order() {
        let mut out = Vec::new();
        encode(&[10, 20, 30, 40, 1, 2, 3, 4], 1.0, true, &mut out);
        assert_eq!(out, [30, 20, 10, 40, 3, 2, 1, 4]);
        encode(&[10, 20, 30, 40], 1.0, false, &mut out);
        assert_eq!(out, [40, 10, 20, 30]);
    }

    #[test]
    fn encoding_fades_colour_and_alpha_together() {
        let mut out = Vec::new();
        encode(&[200, 100, 0, 255], 0.5, true, &mut out);
        assert_eq!(out, [0, 50, 100, 128]);
        encode(&[200, 100, 0, 255], 0.0, true, &mut out);
        assert_eq!(out, [0, 0, 0, 0]);
    }
}
