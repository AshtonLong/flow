//! Presents the CPU-rendered frame on Linux, through softbuffer: shared-memory
//! buffers on Wayland, XShm on X11. The counterpart of `gdi.rs`.
//!
//! Wayland alternates between two buffers, so what a buffer holds is a frame or
//! more old, while the renderer repaints only the bands that changed since the
//! last frame. The renderer therefore paints into one frame of our own, and
//! `present` brings the buffer up to date with the rows changed since it was
//! last on screen.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use egui_winit::winit::window::Window;

/// Frames of damage to remember: more than any backend has buffers.
const HISTORY: usize = 4;

pub struct Surface {
    inner: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    window: Arc<Window>,
    frame: Vec<u32>,
    width: usize,
    height: usize,
    /// The rows earlier frames changed, newest first, since the last resize.
    history: VecDeque<Range<usize>>,
    /// The last frame did not get to the screen, so the next is shown whole.
    lost: bool,
}

impl Surface {
    pub fn new(window: &Arc<Window>) -> Result<Self, String> {
        let context = softbuffer::Context::new(Arc::clone(window)).map_err(|e| e.to_string())?;
        let inner = softbuffer::Surface::new(&context, Arc::clone(window)).map_err(|e| e.to_string())?;
        Ok(Self {
            inner,
            window: Arc::clone(window),
            frame: Vec::new(),
            width: 0,
            height: 0,
            history: VecDeque::with_capacity(HISTORY + 1),
            lost: false,
        })
    }

    /// Makes the buffer `width`×`height`: `None` if it could not be
    /// allocated, `Some(true)` when it is a new (blank) buffer.
    pub fn resize(&mut self, width: usize, height: usize) -> Option<bool> {
        if width == self.width && height == self.height && !self.frame.is_empty() {
            return Some(false);
        }
        let w = NonZeroU32::new(u32::try_from(width).ok()?)?;
        let h = NonZeroU32::new(u32::try_from(height).ok()?)?;
        if let Err(err) = self.inner.resize(w, h) {
            log::warn!(target: "settings", "could not resize the window's buffer: {err}");
            return None;
        }
        self.frame.clear();
        self.frame.resize(width * height, 0);
        self.width = width;
        self.height = height;
        self.history.clear();
        Some(true)
    }

    /// The pixels (`0xAARRGGBB`, top row first).
    pub fn pixels(&mut self) -> &mut [u32] {
        &mut self.frame
    }

    /// Shows the frame, of which `rows` changed since the last one.
    pub fn present(&mut self, rows: Range<usize>) {
        let rows = if self.lost { 0..self.height } else { rows.start.min(self.height)..rows.end.min(self.height) };
        let (Some(damage_w), Some(damage_h)) = (NonZeroU32::new(self.width as u32), NonZeroU32::new(rows.len() as u32))
        else {
            return;
        };
        let mut buffer = match self.inner.buffer_mut() {
            Ok(buffer) => buffer,
            Err(err) => {
                log::warn!(target: "settings", "could not get a buffer to draw to: {err}");
                self.lost = true;
                return;
            }
        };
        let stale = stale_rows(&rows, buffer.age(), &self.history, self.height);
        let span = stale.start * self.width..stale.end * self.width;
        if let (Some(to), Some(from)) = (buffer.get_mut(span.clone()), self.frame.get(span)) {
            // softbuffer wants the top byte clear. The window is opaque: there is no backdrop to blend with.
            for (to, from) in to.iter_mut().zip(from) {
                *to = from & 0x00ff_ffff;
            }
        }
        // Wayland: the next `RedrawRequested` waits until the compositor wants
        // a frame, so a covered window does not animate.
        self.window.pre_present_notify();
        let damage = softbuffer::Rect { x: 0, y: rows.start as u32, width: damage_w, height: damage_h };
        let shown = buffer.present_with_damage(&[damage]);
        if let Err(err) = &shown {
            log::warn!(target: "settings", "could not present a frame: {err}");
        }
        self.lost = shown.is_err();
        self.history.push_front(rows);
        self.history.truncate(HISTORY);
    }
}

/// The rows to copy into a buffer last shown `age` frames ago (1: it holds the
/// previous frame; 0: anything): this frame's and those of the frames it missed.
fn stale_rows(rows: &Range<usize>, age: u8, history: &VecDeque<Range<usize>>, height: usize) -> Range<usize> {
    let missed = match usize::from(age).checked_sub(1) {
        Some(missed) if missed <= history.len() => missed,
        // Contents unknown, or older than what we remember (a resize keeps softbuffer's ages).
        _ => return 0..height,
    };
    history.iter().take(missed).fold(rows.clone(), |all, r| all.start.min(r.start)..all.end.max(r.end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffer_gets_the_rows_it_missed() {
        let history = VecDeque::from([10..20, 40..50]);
        assert_eq!(stale_rows(&(30..32), 1, &history, 100), 30..32);
        assert_eq!(stale_rows(&(30..32), 2, &history, 100), 10..32);
        assert_eq!(stale_rows(&(30..32), 3, &history, 100), 10..50);
    }

    #[test]
    fn a_buffer_of_unknown_age_gets_everything() {
        let history = VecDeque::from([10..20, 40..50]);
        assert_eq!(stale_rows(&(30..32), 0, &history, 100), 0..100);
        assert_eq!(stale_rows(&(30..32), 4, &history, 100), 0..100);
        // Right after a resize nothing is remembered, whatever the age says.
        assert_eq!(stale_rows(&(0..100), 2, &VecDeque::new(), 100), 0..100);
    }
}
