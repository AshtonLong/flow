//! The overlay window on Linux: the same port of `src/main/windows/overlay.ts`
//! and `src/renderer/overlay/main.ts` as `overlay.rs`, on an X11 window (see
//! `x11.rs`; through XWayland on Wayland sessions).
//!
//! The window lives on its own thread, created at launch and kept unmapped so
//! it appears instantly. While it is visible and something moves the thread
//! draws at the display's refresh rate; otherwise it sleeps on the command
//! channel with no timers at all. Without an X server there is no pill, but
//! the thread still follows the state for the sounds.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, unbounded};
use flow_audio::{Analyser, FREQUENCY_BIN_COUNT};
use flow_core::config::{OverlayPosition, OverlayStyle};
use flow_core::types::{OverlayAppearance, OverlayPhase, OverlayState};
use parking_lot::Mutex;
use tiny_skia::Pixmap;
use x11rb::errors::ConnectionError;

use crate::anim::{CubicBezier, Transition};
use crate::color::SystemColors;
use crate::pill::{self, BARS, Motion, PillLook, PillRenderer, PillStyle};
use crate::sounds;
use crate::x11::Host;

/// Lets the fade-out finish before the window is hidden.
const HIDE_DELAY: Duration = Duration::from_millis(220);

enum Command {
    Configure(OverlayAppearance, OverlayPosition),
    State(OverlayState),
    Analyser(Option<Arc<Analyser>>),
    Destroy,
    /// Answers with the X11 window, if there is one, and whether it is shown.
    #[cfg(test)]
    Probe(Sender<(Option<u32>, bool)>),
}

/// The overlay pill. Every method only queues work for the window thread, so
/// all are cheap and safe to call from any thread.
pub struct Overlay {
    tx: Sender<Command>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Overlay {
    /// Creates the (hidden) window on its own thread.
    pub fn create() -> Self {
        let (tx, rx) = unbounded();
        let thread = std::thread::Builder::new()
            .name("flow-overlay".into())
            .spawn(move || run(rx))
            .map_err(|err| log::error!(target: "overlay", "could not start the overlay thread: {err}"))
            .ok();
        Self { tx, thread: Mutex::new(thread) }
    }

    fn send(&self, command: Command) {
        // Fails only once the thread has ended, when there is nothing to show.
        let _ = self.tx.send(command);
    }

    /// The pill's look and where it sits. `style = none` hides it for good.
    pub fn configure(&self, appearance: OverlayAppearance, position: OverlayPosition) {
        self.send(Command::Configure(appearance, position));
    }

    pub fn set_state(&self, state: OverlayState) {
        self.send(Command::State(state));
    }

    /// The waveform's source while listening (the capture's analyser).
    pub fn set_analyser(&self, analyser: Option<Arc<Analyser>>) {
        self.send(Command::Analyser(analyser));
    }

    /// Hides and destroys the window and ends its thread.
    pub fn destroy(&self) {
        self.send(Command::Destroy);
        if let Some(thread) = self.thread.lock().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn run(rx: Receiver<Command>) {
    let mut window = Window::new();
    window.connect();
    'outer: loop {
        loop {
            match rx.try_recv() {
                Ok(Command::Destroy) | Err(TryRecvError::Disconnected) => break 'outer,
                Ok(command) => window.handle(command),
                Err(TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        window.tick(now);
        let next = match window.next_wake(now) {
            Some(at) => rx.recv_deadline(at),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match next {
            Ok(Command::Destroy) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(command) => window.handle(command),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    // Closing the connection destroys the window.
    window.hide_now();
}

/// The window thread's state: overlay.ts's fields and the page's.
struct Window {
    /// `None` without an X server.
    host: Option<Host>,
    /// The missing display was reported; later attempts are quiet.
    warned: bool,
    renderer: PillRenderer,
    frame: Option<Pixmap>,
    // overlay.ts
    configured: bool,
    sounds: bool,
    position: OverlayPosition,
    state: OverlayState,
    hide_at: Option<Instant>,
    visible: bool,
    dpr: f32,
    /// In device pixels, as last placed.
    size: (u32, u32),
    period: Duration,
    // main.ts and styles.css
    look: PillLook,
    style: PillStyle,
    levels: [f32; BARS],
    analyser: Option<Arc<Analyser>>,
    spectrum: [u8; FREQUENCY_BIN_COUNT],
    dots_since: Instant,
    opacity: Transition,
    enter: Transition,
    next_frame: Instant,
    was_animating: bool,
    dirty: bool,
}

impl Window {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            host: None,
            warned: false,
            renderer: PillRenderer::new(),
            frame: None,
            configured: false,
            sounds: false,
            position: OverlayPosition::BottomCenter,
            state: OverlayState::hidden(),
            hide_at: None,
            visible: false,
            dpr: 1.0,
            size: (0, 0),
            period: Duration::from_micros(16_667),
            look: PillLook::default(),
            style: PillStyle::default(),
            levels: [0.0; BARS],
            analyser: None,
            spectrum: [0; FREQUENCY_BIN_COUNT],
            dots_since: now,
            opacity: Transition::settled(0.0, CubicBezier::EASE, now),
            enter: Transition::settled(0.0, pill::MOVE_EASING, now),
            next_frame: now,
            was_animating: false,
            dirty: false,
        }
    }

    fn connect(&mut self) {
        match Host::connect() {
            Ok(host) => self.host = Some(host),
            Err(err) if self.warned => log::debug!(target: "overlay", "still no overlay: {err}"),
            Err(err) => {
                self.warned = true;
                log::warn!(
                    target: "overlay",
                    "the overlay pill needs X11 (XWayland on Wayland) and is off; dictation works without it: {err}"
                );
            }
        }
    }

    /// Drops a connection that failed; the next dictation tries a new one.
    fn lost(&mut self, err: &ConnectionError) {
        log::warn!(target: "overlay", "lost the X display: {err}");
        self.host = None;
        self.visible = false;
        self.was_animating = false;
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Configure(appearance, position) => self.configure(appearance, position),
            Command::State(state) => self.set_state(state),
            Command::Analyser(analyser) => self.analyser = analyser,
            Command::Destroy => {}
            #[cfg(test)]
            Command::Probe(reply) => {
                let _ = reply.send((self.host.as_ref().map(Host::window), self.visible));
            }
        }
    }

    /// overlay.ts `configure` + the page's `applyAppearance`.
    fn configure(&mut self, appearance: OverlayAppearance, position: OverlayPosition) {
        self.position = position;
        let system = if appearance.theme.high_contrast { SystemColors::current() } else { SystemColors::default() };
        self.style = PillStyle::from_appearance(&appearance, system);
        self.sounds = appearance.sounds;
        self.configured = true;
        if self.style.reduced_motion {
            let now = Instant::now();
            self.opacity.snap(self.opacity.target(), now);
            self.enter.snap(self.enter.target(), now);
        }
        self.dirty = true;
        if self.style.style == OverlayStyle::None {
            self.hide_now();
        }
    }

    /// overlay.ts `setState` + the page's `applyState`.
    fn set_state(&mut self, state: OverlayState) {
        if state == self.state {
            return;
        }
        let now = Instant::now();
        let previous = self.look.phase;
        self.look.apply(&state);
        let phase = self.look.phase;
        if previous != phase {
            if self.configured && self.sounds {
                sounds::play_transition(previous, phase);
            }
            if phase == OverlayPhase::Transcribing {
                // The dots' animation restarts whenever they reappear.
                self.dots_since = now;
            }
        }
        if phase != OverlayPhase::Listening {
            self.levels = [0.0; BARS];
        }
        let target = if phase == OverlayPhase::Hidden { 0.0 } else { 1.0 };
        if self.style.reduced_motion {
            self.opacity.snap(target, now);
            self.enter.snap(target, now);
        } else {
            self.opacity.retarget(target, pill::FADE.as_secs_f64(), now);
            self.enter.retarget(target, pill::MOVE.as_secs_f64(), now);
        }
        self.dirty = true;
        self.state = state;

        if phase == OverlayPhase::Hidden {
            if self.hide_at.is_none() {
                self.hide_at = Some(now + HIDE_DELAY);
            }
            return;
        }
        self.hide_at = None;
        if self.style.style == OverlayStyle::None {
            return;
        }
        // Reflow's card is as tall as its text, and is placed anew.
        if !self.visible || self.renderer.size(&self.look, &self.style, self.dpr) != self.size {
            self.show(now);
        }
    }

    /// Maps the window on the display the user is working on and draws the first frame.
    fn show(&mut self, now: Instant) {
        // An idle connection can only be found dead by using it.
        if let Some(host) = &self.host
            && let Err(err) = host.drain_events()
        {
            self.lost(&err);
        }
        if self.host.is_none() {
            self.connect();
        }
        let Some(host) = &self.host else { return };
        let placement = host.placement(self.position, |dpr| self.renderer.size(&self.look, &self.style, dpr));
        self.dpr = placement.dpr;
        self.period = placement.period;
        self.size = placement.size;
        if let Err(err) = host.show(placement.origin, placement.size) {
            self.lost(&err);
            return;
        }
        self.visible = true;
        self.next_frame = now;
        self.draw(now);
    }

    fn hide_now(&mut self) {
        self.hide_at = None;
        if self.visible {
            self.visible = false;
            if let Some(host) = self.host.as_mut()
                && let Err(err) = host.hide()
            {
                self.lost(&err);
            }
        }
        let now = Instant::now();
        self.opacity.snap(self.opacity.target(), now);
        self.enter.snap(self.enter.target(), now);
        self.was_animating = false;
        // Nothing to keep while hidden: buffers come back on the next show.
        self.renderer.release();
        self.frame = None;
    }

    fn animating(&self, now: Instant) -> bool {
        if self.style.style == OverlayStyle::None {
            return false;
        }
        let moving = self.opacity.running(now) || self.enter.running(now);
        let wave = self.look.phase == OverlayPhase::Listening && self.style.show_waveform && self.analyser.is_some();
        let dots = self.look.phase == OverlayPhase::Transcribing && !self.style.reduced_motion;
        moving || wave || dots
    }

    fn tick(&mut self, now: Instant) {
        if self.hide_at.is_some_and(|at| now >= at) {
            self.hide_now();
        }
        if !self.visible {
            return;
        }
        let animating = self.animating(now);
        if self.was_animating && !animating {
            // One more frame at the end state.
            self.dirty = true;
        }
        self.was_animating = animating;
        if self.dirty || (animating && now >= self.next_frame) {
            self.draw(now);
            if now >= self.next_frame {
                self.next_frame += self.period;
                if self.next_frame <= now {
                    self.next_frame = now + self.period;
                }
            }
        }
    }

    fn next_wake(&self, now: Instant) -> Option<Instant> {
        let frame = (self.visible && self.animating(now)).then_some(self.next_frame);
        match (frame, self.hide_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn draw(&mut self, now: Instant) {
        let forced = std::mem::take(&mut self.dirty);
        if self.look.phase == OverlayPhase::Listening
            && self.style.show_waveform
            && let Some(analyser) = &self.analyser
        {
            let before = self.levels;
            analyser.byte_frequency_data(&mut self.spectrum);
            pill::update_levels(&mut self.levels, &self.spectrum);
            // A bar that moved less than a few hundredths of a pixel would draw the
            // same frame again (silence): skip it unless something else moves.
            let still = before.iter().zip(&self.levels).all(|(a, b)| (a - b).abs() < 0.002);
            let moving = self.opacity.running(now) || self.enter.running(now);
            if still && !moving && !forced {
                return;
            }
        }
        let motion = Motion {
            levels: &self.levels,
            dots_time: now.saturating_duration_since(self.dots_since).as_secs_f32(),
            enter: self.enter.value(now) as f32,
        };
        let (w, h) = self.renderer.size(&self.look, &self.style, self.dpr);
        if self.frame.as_ref().is_none_or(|f| f.width() != w || f.height() != h) {
            self.frame = Pixmap::new(w, h);
        }
        let Some(frame) = self.frame.as_mut() else { return };
        self.renderer.render(&self.look, &self.style, self.dpr, &motion, frame);
        let opacity = self.opacity.value(now) as f32;
        let Some(host) = self.host.as_mut() else { return };
        if let Err(err) = host.present(frame.data(), (w, h), opacity).and_then(|()| host.drain_events()) {
            self.lost(&err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::bounded;
    use flow_core::config::OverlaySize;
    use flow_core::types::ThemeInfo;
    use x11rb::protocol::xproto::{ConnectionExt as _, MapState};

    fn appearance() -> OverlayAppearance {
        OverlayAppearance {
            style: OverlayStyle::Pill,
            size: OverlaySize::Medium,
            show_waveform: true,
            sounds: false,
            theme: ThemeInfo::default(),
        }
    }

    fn probe(overlay: &Overlay) -> (Option<u32>, bool) {
        let (tx, rx) = bounded(1);
        overlay.send(Command::Probe(tx));
        rx.recv().expect("the overlay thread answers")
    }

    #[test]
    fn creates_a_hidden_window_and_destroys_it() {
        let overlay = Overlay::create();
        overlay.configure(appearance(), OverlayPosition::BottomCenter);
        overlay.set_analyser(Some(Arc::new(Analyser::new())));
        // Hidden stays hidden: no window appears.
        overlay.set_state(OverlayState::hidden());
        // The window itself is missing on machines without an X server.
        assert!(!probe(&overlay).1);
        overlay.destroy();
        overlay.destroy();
        overlay.set_state(OverlayState::hidden());
    }

    #[test]
    #[ignore = "shows the pill on screen for a moment; needs an X display"]
    fn shows_and_hides_the_pill() {
        let (conn, _) = x11rb::connect(None).expect("an X display");
        let map_state = |window| conn.get_window_attributes(window).unwrap().reply().unwrap();
        let overlay = Overlay::create();
        overlay.configure(appearance(), OverlayPosition::TopRight);
        overlay.set_state(OverlayState { phase: OverlayPhase::Done, ..OverlayState::default() });
        std::thread::sleep(Duration::from_millis(600));
        let (window, visible) = probe(&overlay);
        let window = window.expect("a window");
        assert!(visible);
        let shown = map_state(window);
        assert_eq!(shown.map_state, MapState::VIEWABLE);
        assert!(shown.override_redirect);
        let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
        assert_eq!(geometry.depth, 32);
        assert!(geometry.width >= 460 && geometry.height >= 84, "{geometry:?}");
        overlay.set_state(OverlayState::hidden());
        std::thread::sleep(Duration::from_millis(400));
        assert!(!probe(&overlay).1);
        assert_eq!(map_state(window).map_state, MapState::UNMAPPED);
    }
}
