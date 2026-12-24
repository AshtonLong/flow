//! Reflow: an agent finishes the text at the cursor, or rewords the highlighted
//! text, and a second press of the shortcut puts its suggestion in.
//!
//!   Idle → (Recording →) Thinking → Ready → Inserting → Idle
//!
//! With `reflow.voice` the first press also records what the user wants, and the
//! press after that ends the recording. Nothing is typed until the user accepts,
//! and anything that would make the suggestion wrong cancels it: Esc, typing, a
//! dictation, the lock screen.
//!
//! Like the dictation session, state lives behind one mutex and outbound calls
//! never call back in synchronously.

use std::sync::{Arc, Weak};
use std::time::Duration;

use flow_agent::{AgentError, ErrorKind, Task};
use flow_core::config::{Config, ReflowConfig};
use flow_core::hotkeys::{display_tokens, normalize_binding};
use flow_core::profiles::resolve_profile;
use flow_core::types::{
    CaptureErrorReason, CaptureStart, FocusedApp, InsertFailure, InsertOutcome, InsertResult, OverlayPhase,
    OverlayState,
};
use flow_win::FieldText;
use parking_lot::Mutex;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::session::{BoxFuture, InsertRequest, SessionCapture, SessionOverlay, TranscribeFailure, flash_ms};

/// A suggestion nobody accepts goes away: by then the text has moved on.
const SUGGESTION_LIFETIME: Duration = Duration::from_secs(60);
/// How long to wait for the capture to flush its last audio chunk.
const FLUSH_TIMEOUT: Duration = Duration::from_millis(300);
/// More highlighted text than this is refused: agents take it as one argument on
/// some systems, and a rewrite this long cannot be checked on the card.
const MAX_SELECTION: usize = 12_000;

/// What to read, for [`ReflowDeps::read`].
#[derive(Debug, Clone)]
pub struct ReadRequest {
    pub before: bool,
    pub target: Option<FocusedApp>,
    pub cancel: CancellationToken,
}

/// Everything Reflow needs from the rest of the app.
pub struct ReflowDeps {
    pub get_config: Arc<dyn Fn() -> Arc<Config> + Send + Sync>,
    pub get_focused_app: Arc<dyn Fn() -> Option<FocusedApp> + Send + Sync>,
    /// No dictation is going on, and Flow is not paused.
    pub may_start: Arc<dyn Fn() -> bool + Send + Sync>,
    pub read: Arc<dyn Fn(ReadRequest) -> BoxFuture<Result<FieldText, InsertFailure>> + Send + Sync>,
    /// Loads the speech model while the user is speaking.
    pub warm_up: Arc<dyn Fn(Arc<Config>) + Send + Sync>,
    pub transcribe: Arc<
        dyn Fn(Vec<f32>, Arc<Config>, CancellationToken) -> BoxFuture<Result<Option<String>, TranscribeFailure>>
            + Send
            + Sync,
    >,
    /// Speech goes to a cloud model.
    pub is_cloud: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    pub suggest: Arc<
        dyn Fn(Task, ReflowConfig, CancellationToken) -> BoxFuture<Result<Option<String>, AgentError>> + Send + Sync,
    >,
    pub insert: Arc<dyn Fn(String, InsertRequest) -> BoxFuture<InsertResult> + Send + Sync>,
    pub capture: Arc<dyn SessionCapture>,
    pub overlay: Arc<dyn SessionOverlay>,
    /// Esc and typing are only listened for while there is something to cancel.
    pub set_armed: Arc<dyn Fn(bool) + Send + Sync>,
}

struct Recording {
    audio: Vec<f32>,
    /// Audio is flowing from the microphone.
    started: bool,
    done: oneshot::Sender<Vec<f32>>,
    /// Ends the recording at its maximum length, then the wait for its last chunk.
    timer: AbortHandle,
}

enum Stage {
    Recording(Recording),
    /// Stopped; the last audio is on its way.
    Flushing(Recording),
    Thinking,
    Ready(String),
    Inserting,
}

struct Run {
    id: u64,
    stage: Stage,
    cancel: CancellationToken,
    /// With the focused app's profile applied.
    config: Arc<Config>,
    target: Option<FocusedApp>,
}

#[derive(Default)]
struct State {
    run: Option<Run>,
    last_id: u64,
    flash: Option<OverlayState>,
    flash_timer: Option<AbortHandle>,
}

pub struct Reflow {
    deps: ReflowDeps,
    state: Mutex<State>,
    rt: Handle,
    me: Weak<Reflow>,
}

/// Why a run ended without a suggestion: what the overlay says.
enum Failure {
    /// The user stopped it.
    Cancelled,
    /// Nothing went wrong, but there is nothing to insert.
    Nothing(&'static str),
    Error(String),
}

fn read_failure(failure: InsertFailure) -> Failure {
    Failure::Error(match failure {
        InsertFailure::Failed => "Could not read the text field".into(),
        InsertFailure::Elevated => "Cannot read an administrator window".into(),
        other => other.describe().into(),
    })
}

/// Terminals: selecting to the start means nothing there, and some shells would
/// take the keys for text.
fn is_terminal(config: &Config) -> bool {
    normalize_binding(&config.insert.paste_shortcut).as_deref() == Some("Ctrl+Shift+V")
}

/// `Alt+Super to insert · Esc to dismiss`
fn hint(config: &Config) -> String {
    let keys = |binding: &str| display_tokens(binding).join("+");
    let (accept, dismiss) = (keys(&config.hotkeys.reflow), keys(&config.hotkeys.cancel));
    if dismiss.is_empty() {
        format!("{accept} to insert")
    } else {
        format!("{accept} to insert · {dismiss} to dismiss")
    }
}

impl Reflow {
    /// Must be called inside a tokio runtime: timers and runs use it.
    pub fn new(deps: ReflowDeps) -> Arc<Self> {
        let rt = Handle::current();
        Arc::new_cyclic(|me| Self { deps, state: Mutex::default(), rt, me: me.clone() })
    }

    /// The microphone is recording for Reflow, not for a dictation.
    pub fn capturing(&self) -> bool {
        let stage = |run: &Run| matches!(run.stage, Stage::Recording(_) | Stage::Flushing(_));
        self.state.lock().run.as_ref().is_some_and(stage)
    }

    // ── The shortcut ─────────────────────────────────────────────────────────

    /// The shortcut was pressed: starts, ends the recording, or accepts.
    pub fn press(&self) {
        let mut st = self.state.lock();
        match st.run.as_ref().map(|run| &run.stage) {
            None => self.start(&mut st),
            Some(Stage::Recording(_)) => self.stop_recording(&mut st),
            Some(Stage::Ready(_)) => self.accept(&mut st),
            Some(Stage::Flushing(_) | Stage::Thinking | Stage::Inserting) => {}
        }
    }

    /// Drops whatever is going on; nothing is typed. False when there was nothing.
    pub fn cancel(&self) -> bool {
        let mut st = self.state.lock();
        // Its keys are being sent: too late.
        if st.run.as_ref().is_none_or(|run| matches!(run.stage, Stage::Inserting)) {
            return false;
        }
        self.end(&mut st, None);
        true
    }

    fn start(&self, st: &mut State) {
        if !(self.deps.may_start)() {
            return;
        }
        let target = (self.deps.get_focused_app)();
        let resolved = resolve_profile(&(self.deps.get_config)(), target.as_ref());
        if resolved.disabled || !resolved.config.reflow.enabled {
            return;
        }
        let config = Arc::new(resolved.config);
        st.last_id += 1;
        let (id, cancel) = (st.last_id, CancellationToken::new());

        let (stage, speech) = if config.reflow.voice {
            let (done, speech) = oneshot::channel();
            let max = Duration::from_secs(config.audio.max_recording_seconds.max(0) as u64);
            let timer = self.after(max, id, Self::stop_recording);
            (Stage::Recording(Recording { audio: Vec::new(), started: false, done, timer }), Some(speech))
        } else {
            (Stage::Thinking, None)
        };
        self.clear_flash(st);
        if speech.is_some() {
            self.deps.capture.start_capture(CaptureStart {
                device_id: config.audio.input_device.clone(),
                keep_warm: config.audio.keep_mic_warm,
            });
            (self.deps.warm_up)(config.clone());
        }
        st.run = Some(Run { id, stage, cancel: cancel.clone(), config: config.clone(), target: target.clone() });
        self.refresh(st);

        let Some(me) = self.me.upgrade() else { return };
        self.rt.spawn(async move {
            let result = me.think(config, target, speech, cancel).await;
            me.finish(id, result);
        });
    }

    /// Reads the field, hears what the user wants, and asks the agent.
    async fn think(
        &self,
        config: Arc<Config>,
        target: Option<FocusedApp>,
        speech: Option<oneshot::Receiver<Vec<f32>>>,
        cancel: CancellationToken,
    ) -> Result<String, Failure> {
        let before = config.reflow.read_before_cursor && !is_terminal(&config);
        let field = (self.deps.read)(ReadRequest { before, target, cancel: cancel.clone() }).await;
        let field = field.map_err(read_failure)?;
        if field.selection.as_ref().is_some_and(|text| text.chars().count() > MAX_SELECTION) {
            return Err(Failure::Error("Too much text is highlighted".into()));
        }

        let instruction = match speech {
            None => None,
            Some(speech) => {
                // Dropped when the run is cancelled.
                let audio = speech.await.map_err(|_| Failure::Cancelled)?;
                let heard = (self.deps.transcribe)(audio, config.clone(), cancel.clone()).await;
                heard.map_err(|err| if err.aborted { Failure::Cancelled } else { Failure::Error(err.user_message) })?
            }
        };
        if cancel.is_cancelled() {
            return Err(Failure::Cancelled);
        }
        let selection = field.selection.filter(|text| !text.trim().is_empty());
        if selection.is_none() && field.before.trim().is_empty() && instruction.is_none() {
            return Err(Failure::Nothing("No text to work with — highlight some first"));
        }

        let task = Task { before: field.before, selection, instruction };
        match (self.deps.suggest)(task, config.reflow.clone(), cancel).await {
            Ok(Some(text)) => Ok(text),
            Ok(None) => Err(Failure::Nothing("Nothing to add")),
            Err(err) if err.kind == ErrorKind::Cancelled => Err(Failure::Cancelled),
            Err(err) => Err(Failure::Error(err.to_string())),
        }
    }

    fn finish(&self, id: u64, result: Result<String, Failure>) {
        let mut st = self.state.lock();
        let Some(run) = st.run.as_mut().filter(|run| run.id == id) else { return };
        match result {
            Ok(text) => {
                run.stage = Stage::Ready(text);
                self.after(SUGGESTION_LIFETIME, id, |me, st| {
                    if st.run.as_ref().is_some_and(|run| matches!(run.stage, Stage::Ready(_))) {
                        me.end(st, None);
                    }
                });
                self.refresh(&mut st);
            }
            Err(Failure::Cancelled) => self.end(&mut st, None),
            Err(Failure::Nothing(why)) => self.end(&mut st, Some((OverlayPhase::Notice, why.into()))),
            Err(Failure::Error(why)) => {
                log::error!(target: "reflow", "{why}");
                self.end(&mut st, Some((OverlayPhase::Error, why)));
            }
        }
    }

    fn accept(&self, st: &mut State) {
        let Some(run) = st.run.as_mut() else { return };
        let Stage::Ready(text) = std::mem::replace(&mut run.stage, Stage::Inserting) else { return };
        let insert = &run.config.insert;
        let request = InsertRequest {
            method: insert.method,
            paste_shortcut: insert.paste_shortcut.clone(),
            restore_clipboard: insert.restore_clipboard,
            target: run.target.clone(),
        };
        self.refresh(st);
        let inserted = (self.deps.insert)(text, request);
        let Some(me) = self.me.upgrade() else { return };
        self.rt.spawn(async move {
            let result = inserted.await;
            let flash = match result.outcome {
                InsertOutcome::Pasted | InsertOutcome::Typed => (OverlayPhase::Done, "Inserted".to_string()),
                InsertOutcome::Clipboard => {
                    let why = result.reason.unwrap_or(InsertFailure::Failed).describe();
                    (OverlayPhase::Notice, format!("{why} — copied to clipboard"))
                }
            };
            me.end(&mut me.state.lock(), Some(flash));
        });
    }

    // ── Recording ────────────────────────────────────────────────────────────

    fn stop_recording(&self, st: &mut State) {
        let Some(run) = st.run.as_mut() else { return };
        let id = run.id;
        match std::mem::replace(&mut run.stage, Stage::Thinking) {
            Stage::Recording(mut recording) => {
                recording.timer.abort();
                self.deps.capture.stop_capture();
                recording.timer = self.after(FLUSH_TIMEOUT, id, Self::flushed);
                run.stage = Stage::Flushing(recording);
                self.refresh(st);
            }
            other => run.stage = other,
        }
    }

    /// All audio is in, or was waited for long enough.
    fn flushed(&self, st: &mut State) {
        let Some(run) = st.run.as_mut() else { return };
        match std::mem::replace(&mut run.stage, Stage::Thinking) {
            Stage::Flushing(recording) => {
                recording.timer.abort();
                let _ = recording.done.send(recording.audio);
            }
            other => run.stage = other,
        }
    }

    pub fn on_capture_started(&self) {
        let mut st = self.state.lock();
        if let Some(Run { stage: Stage::Recording(recording), .. }) = st.run.as_mut() {
            recording.started = true;
            self.refresh(&mut st);
        }
    }

    pub fn on_capture_chunk(&self, pcm: &[f32]) {
        if let Some(Run { stage: Stage::Recording(recording) | Stage::Flushing(recording), .. }) =
            self.state.lock().run.as_mut()
        {
            recording.audio.extend_from_slice(pcm);
        }
    }

    pub fn on_capture_stopped(&self) {
        self.flushed(&mut self.state.lock());
    }

    pub fn on_capture_error(&self, reason: CaptureErrorReason, message: Option<String>) {
        let message = message.unwrap_or_else(|| reason.default_message().to_string());
        self.end(&mut self.state.lock(), Some((OverlayPhase::Error, message)));
    }

    // ── State and overlay ────────────────────────────────────────────────────

    /// Calls `then` after a delay, if the run is still the same one.
    fn after(&self, delay: Duration, id: u64, then: fn(&Self, &mut State)) -> AbortHandle {
        let me = self.me.clone();
        let task = self.rt.spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(me) = me.upgrade() {
                let mut st = me.state.lock();
                if st.run.as_ref().is_some_and(|run| run.id == id) {
                    then(&me, &mut st);
                }
            }
        });
        task.abort_handle()
    }

    /// Ends the run, saying why if there is something to say.
    fn end(&self, st: &mut State, flash: Option<(OverlayPhase, String)>) {
        if let Some(run) = st.run.take() {
            run.cancel.cancel();
            if let Stage::Recording(recording) | Stage::Flushing(recording) = &run.stage {
                recording.timer.abort();
            }
            if matches!(run.stage, Stage::Recording(_)) {
                self.deps.capture.stop_capture();
            }
        }
        self.clear_flash(st);
        if let Some((phase, message)) = flash {
            st.flash = Some(OverlayState { phase, message: Some(message), reflow: true, ..OverlayState::default() });
            let me = self.me.clone();
            let task = self.rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(flash_ms(phase))).await;
                if let Some(me) = me.upgrade() {
                    let mut st = me.state.lock();
                    st.flash = None;
                    st.flash_timer = None;
                    me.refresh(&mut st);
                }
            });
            st.flash_timer = Some(task.abort_handle());
        }
        self.refresh(st);
    }

    fn clear_flash(&self, st: &mut State) {
        if let Some(timer) = st.flash_timer.take() {
            timer.abort();
        }
        st.flash = None;
    }

    fn refresh(&self, st: &mut State) {
        let busy = st.run.as_ref().filter(|run| !matches!(run.stage, Stage::Inserting));
        (self.deps.set_armed)(busy.is_some());
        let Some(run) = &st.run else {
            self.deps.overlay.set_state(st.flash.clone().unwrap_or_else(OverlayState::hidden));
            return;
        };
        let leaves = flow_agent::leaves_this_computer(&run.config.reflow);
        let state = |phase, message: &str| OverlayState {
            phase,
            message: Some(message.into()),
            cloud: leaves,
            reflow: true,
            ..OverlayState::default()
        };
        self.deps.overlay.set_state(match &run.stage {
            // As in a dictation, "Listening" appears once it is true.
            Stage::Recording(recording) if !recording.started => OverlayState::hidden(),
            Stage::Recording(_) => OverlayState {
                locked: true,
                cloud: (self.deps.is_cloud)(&run.config.model.active),
                ..state(OverlayPhase::Listening, "Listening")
            },
            Stage::Flushing(_) | Stage::Thinking => state(OverlayPhase::Transcribing, "Thinking"),
            Stage::Ready(text) => {
                OverlayState { hint: Some(hint(&run.config)), ..state(OverlayPhase::Suggestion, text) }
            }
            Stage::Inserting => OverlayState::hidden(),
        });
    }
}

#[cfg(test)]
#[path = "reflow_tests.rs"]
mod tests;
