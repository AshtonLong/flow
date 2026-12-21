//! Flow's desktop surfaces: the overlay pill (a native per-pixel-alpha window
//! drawn with tiny-skia: layered on Windows, X11 on Linux), the tray icon and
//! its menu, and the start and stop sounds. Ports
//! `src/main/windows/{overlay,tray}.ts` and the drawing half of
//! `src/renderer/overlay/*`.

pub mod anim;
mod blur;
pub mod color;
#[cfg(windows)]
mod overlay;
#[cfg(target_os = "linux")]
mod overlay_x11;
pub mod pill;
pub mod sounds;
pub mod svgpath;
pub mod text;
pub mod tray;
#[cfg(target_os = "linux")]
mod tray_sni;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(windows)]
pub use overlay::Overlay;
#[cfg(target_os = "linux")]
pub use overlay_x11::Overlay;
pub use pill::{PillLook, PillRenderer, PillStyle, render_pill};
pub use tray::{Tray, TrayAction, TrayModel, TrayState};
