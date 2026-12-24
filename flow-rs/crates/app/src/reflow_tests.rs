use flow_core::config::ReflowAgent;

use super::*;
use crate::session::BoxFuture;

#[derive(Default)]
struct World {
    config: Mutex<Config>,
    dictating: Mutex<bool>,
    field: Mutex<Option<Result<FieldText, InsertFailure>>>,
    reads: Mutex<Vec<ReadRequest>>,
    heard: Mutex<Option<Result<Option<String>, TranscribeFailure>>>,
    /// Samples given to the speech model.
    transcribed: Mutex<Vec<usize>>,
    /// What the agent answers; `None` leaves it thinking.
    answer: Mutex<Option<Result<Option<String>, AgentError>>>,
    tasks: Mutex<Vec<(Task, CancellationToken)>>,
    inserted: Mutex<Vec<String>>,
    insert_result: Mutex<Option<InsertResult>>,
    microphone: Mutex<Vec<&'static str>>,
    overlay: Mutex<Vec<OverlayState>>,
    armed: Mutex<bool>,
}

struct Microphone(Arc<World>);
impl SessionCapture for Microphone {
    fn start_capture(&self, _: CaptureStart) {
        self.0.microphone.lock().push("start");
    }
    fn stop_capture(&self) {
        self.0.microphone.lock().push("stop");
    }
}

struct Screen(Arc<World>);
impl SessionOverlay for Screen {
    fn set_state(&self, state: OverlayState) {
        self.0.overlay.lock().push(state);
    }
}

fn ready<T: Send + 'static>(value: T) -> BoxFuture<T> {
    Box::pin(async move { value })
}

fn setup() -> (Arc<World>, Arc<Reflow>) {
    let world = Arc::new(World::default());
    world.config.lock().reflow.enabled = true;
    world.config.lock().reflow.voice = false;
    *world.field.lock() = Some(Ok(FieldText { selection: None, before: "I had a look and".into() }));
    *world.answer.lock() = Some(Ok(Some(" it is fine.".into())));
    let w = || world.clone();
    let (config, start, read, hear, suggest, insert, armed) = (w(), w(), w(), w(), w(), w(), w());
    let reflow = Reflow::new(ReflowDeps {
        get_config: Arc::new(move || Arc::new(config.config.lock().clone())),
        get_focused_app: Arc::new(|| None),
        may_start: Arc::new(move || !*start.dictating.lock()),
        read: Arc::new(move |request| {
            read.reads.lock().push(request);
            ready(read.field.lock().clone().unwrap())
        }),
        warm_up: Arc::new(|_| {}),
        transcribe: Arc::new(move |audio, _, _| {
            hear.transcribed.lock().push(audio.len());
            ready(hear.heard.lock().clone().unwrap_or(Ok(None)))
        }),
        is_cloud: Arc::new(|_| false),
        suggest: Arc::new(move |task, _, cancel| {
            suggest.tasks.lock().push((task, cancel));
            match suggest.answer.lock().clone() {
                Some(answer) => ready(answer),
                None => Box::pin(std::future::pending()),
            }
        }),
        insert: Arc::new(move |text, _| {
            insert.inserted.lock().push(text);
            ready(insert.insert_result.lock().unwrap_or(InsertResult::ok(InsertOutcome::Pasted)))
        }),
        capture: Arc::new(Microphone(w())),
        overlay: Arc::new(Screen(w())),
        set_armed: Arc::new(move |on| *armed.armed.lock() = on),
    });
    (world, reflow)
}

/// Lets the spawned work run; the clock is paused, so no time passes for it.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

impl Reflow {
    fn tap(&self) {
        self.key_down();
        self.key_up(false, true);
    }
}

impl World {
    fn shown(&self) -> OverlayState {
        self.overlay.lock().last().cloned().unwrap_or_default()
    }
    fn phase(&self) -> OverlayPhase {
        self.shown().phase
    }
    fn task(&self) -> Task {
        self.tasks.lock().last().expect("the agent was asked").0.clone()
    }
}

#[tokio::test(start_paused = true)]
async fn suggests_on_the_first_press_and_inserts_on_the_second() {
    let (w, reflow) = setup();
    reflow.tap();
    assert_eq!(w.phase(), OverlayPhase::Transcribing);
    assert!(w.shown().reflow && w.shown().cloud && *w.armed.lock());
    settle().await;
    let shown = w.shown();
    assert_eq!((shown.phase, shown.message.as_deref()), (OverlayPhase::Suggestion, Some(" it is fine.")));
    let keys = if cfg!(windows) { "Alt+Win" } else { "Alt+Super" };
    assert_eq!(shown.hint.as_deref(), Some(format!("{keys} to insert · Esc to dismiss").as_str()));
    assert_eq!(w.task(), Task { before: "I had a look and".into(), ..Task::default() });
    assert_eq!(*w.inserted.lock(), Vec::<String>::new());

    reflow.tap();
    settle().await;
    assert_eq!(*w.inserted.lock(), [" it is fine."]);
    assert_eq!(w.phase(), OverlayPhase::Done);
    assert!(!*w.armed.lock());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(w.phase(), OverlayPhase::Hidden);
    assert_eq!(*w.microphone.lock(), Vec::<&str>::new());
}

#[tokio::test(start_paused = true)]
async fn rewords_highlighted_text() {
    let (w, reflow) = setup();
    *w.field.lock() = Some(Ok(FieldText { selection: Some("hey".into()), before: String::new() }));
    reflow.tap();
    settle().await;
    assert_eq!(w.task(), Task { selection: Some("hey".into()), ..Task::default() });
    reflow.cancel();
    *w.field.lock() = Some(Ok(FieldText { selection: Some("x".repeat(MAX_SELECTION + 1)), before: String::new() }));
    reflow.tap();
    settle().await;
    assert_eq!(w.phase(), OverlayPhase::Error);
    assert_eq!(w.tasks.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn with_voice_it_listens_first() {
    let (w, reflow) = setup();
    w.config.lock().reflow.voice = true;
    *w.heard.lock() = Some(Ok(Some("make it shorter".into())));
    reflow.tap();
    settle().await;
    assert!(reflow.capturing());
    assert_eq!(w.phase(), OverlayPhase::Hidden, "the microphone is not on yet");
    reflow.on_capture_started();
    assert_eq!(w.phase(), OverlayPhase::Listening);
    assert!(w.shown().locked, "no key is held");
    reflow.on_capture_chunk(&[0.1; 1000]);
    assert!(w.reads.lock().is_empty(), "presses keys only once the user is done");
    reflow.tap();
    assert_eq!(w.phase(), OverlayPhase::Transcribing);
    reflow.on_capture_chunk(&[0.1; 500]);
    reflow.on_capture_stopped();
    assert!(!reflow.capturing());
    settle().await;
    assert_eq!(*w.transcribed.lock(), [1500]);
    assert_eq!(w.task().instruction.as_deref(), Some("make it shorter"));
    assert_eq!(*w.inserted.lock(), [" it is fine."], "typed without another press");
    assert_eq!(w.phase(), OverlayPhase::Done);
    assert_eq!(*w.microphone.lock(), ["start", "stop"]);
}

#[tokio::test(start_paused = true)]
async fn records_while_held_and_types_after() {
    let (w, reflow) = setup();
    w.config.lock().reflow.voice = true;
    *w.heard.lock() = Some(Ok(Some("say thanks".into())));
    reflow.key_down();
    reflow.on_capture_started();
    assert_eq!((w.phase(), w.shown().locked), (OverlayPhase::Listening, false));
    // Held, it waits out any pause.
    reflow.on_capture_chunk(&[0.1; 16_000]);
    reflow.on_capture_chunk(&[0.0; 80_000]);
    assert!(reflow.capturing() && *w.microphone.lock() == ["start"]);
    reflow.key_up(false, false);
    reflow.on_capture_stopped();
    settle().await;
    assert_eq!(*w.inserted.lock(), [" it is fine."]);

    // A longer shortcut that starts with the same keys.
    reflow.key_down();
    reflow.key_up(true, false);
    settle().await;
    assert!(!reflow.capturing());
    assert_eq!((w.phase(), w.tasks.lock().len()), (OverlayPhase::Hidden, 1));
    assert_eq!(*w.microphone.lock(), ["start", "stop", "start", "stop"]);
}

#[tokio::test(start_paused = true)]
async fn after_a_tap_a_pause_ends_the_recording() {
    let (w, reflow) = setup();
    w.config.lock().reflow.voice = true;
    *w.heard.lock() = Some(Ok(Some("say thanks".into())));
    reflow.tap();
    reflow.on_capture_started();
    reflow.on_capture_chunk(&[0.0; 80_000]);
    reflow.on_capture_chunk(&[0.1; 16_000]);
    assert_eq!(*w.microphone.lock(), ["start"]);
    reflow.on_capture_chunk(&[0.0; 40_000]);
    assert_eq!(*w.microphone.lock(), ["start", "stop"]);
    reflow.on_capture_stopped();
    settle().await;
    assert_eq!(*w.inserted.lock(), [" it is fine."]);
}

#[tokio::test(start_paused = true)]
async fn commands_are_shown_before_they_go_into_a_terminal() {
    let (w, reflow) = setup();
    w.config.lock().reflow.voice = true;
    w.config.lock().insert.paste_shortcut = "Ctrl+Shift+V".into();
    *w.heard.lock() = Some(Ok(Some("list the files".into())));
    for (answer, phase) in [("ls", OverlayPhase::Done), ("ls\npwd", OverlayPhase::Suggestion)] {
        *w.answer.lock() = Some(Ok(Some(answer.into())));
        reflow.tap();
        reflow.tap();
        reflow.on_capture_stopped();
        settle().await;
        assert_eq!(w.phase(), phase, "{answer:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn silence_is_a_plain_suggestion_and_a_stuck_microphone_does_not_hold_it_up() {
    let (w, reflow) = setup();
    w.config.lock().reflow.voice = true;
    reflow.tap();
    settle().await;
    reflow.tap();
    // The microphone never says it stopped.
    tokio::time::sleep(FLUSH_TIMEOUT * 2).await;
    settle().await;
    assert_eq!(w.task(), Task { before: "I had a look and".into(), ..Task::default() });
    assert_eq!(w.phase(), OverlayPhase::Suggestion);
}

#[tokio::test(start_paused = true)]
async fn what_the_user_wants_is_enough_in_an_empty_field() {
    let (w, reflow) = setup();
    *w.field.lock() = Some(Ok(FieldText::default()));
    reflow.tap();
    settle().await;
    assert_eq!(w.phase(), OverlayPhase::Notice);
    assert!(w.tasks.lock().is_empty(), "no text, nothing to ask");
    w.config.lock().reflow.voice = true;
    *w.heard.lock() = Some(Ok(Some("write a thank you note".into())));
    reflow.tap();
    settle().await;
    reflow.tap();
    reflow.on_capture_stopped();
    settle().await;
    assert_eq!(w.phase(), OverlayPhase::Done);
}

#[tokio::test(start_paused = true)]
async fn cancelling_stops_the_agent_and_types_nothing() {
    let (w, reflow) = setup();
    assert!(!reflow.cancel(), "nothing to cancel");
    *w.answer.lock() = None;
    reflow.tap();
    settle().await;
    reflow.tap();
    assert_eq!(w.phase(), OverlayPhase::Transcribing, "a press while it thinks does nothing");
    assert!(reflow.cancel());
    assert!(w.tasks.lock()[0].1.is_cancelled());
    assert_eq!(w.phase(), OverlayPhase::Hidden);
    assert!(!*w.armed.lock());

    // A new run is not touched by the old one.
    *w.answer.lock() = Some(Ok(Some("new".into())));
    reflow.tap();
    settle().await;
    assert_eq!(w.shown().message.as_deref(), Some("new"));
    assert!(reflow.cancel());
    settle().await;
    assert_eq!(*w.inserted.lock(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_recording_releases_the_microphone() {
    let (w, reflow) = setup();
    w.config.lock().reflow.voice = true;
    reflow.tap();
    reflow.on_capture_started();
    settle().await;
    assert!(reflow.cancel());
    settle().await;
    assert_eq!(*w.microphone.lock(), ["start", "stop"]);
    assert!(w.tasks.lock().is_empty() && w.transcribed.lock().is_empty());
    assert_eq!(w.phase(), OverlayPhase::Hidden);
}

#[tokio::test(start_paused = true)]
async fn an_ignored_suggestion_goes_away() {
    let (w, reflow) = setup();
    reflow.tap();
    settle().await;
    tokio::time::sleep(SUGGESTION_LIFETIME + Duration::from_secs(1)).await;
    assert_eq!(w.phase(), OverlayPhase::Hidden);
    assert!(!*w.armed.lock());
}

#[tokio::test(start_paused = true)]
async fn failures_are_shown() {
    let (w, reflow) = setup();
    *w.answer.lock() = Some(Ok(None));
    reflow.tap();
    settle().await;
    assert_eq!((w.phase(), w.shown().message.as_deref()), (OverlayPhase::Notice, Some("Nothing to add")));

    *w.field.lock() = Some(Err(InsertFailure::NoTarget));
    reflow.tap();
    settle().await;
    let shown = w.shown();
    assert_eq!((shown.phase, shown.message.as_deref()), (OverlayPhase::Error, Some("No text field focused")));

    // A microphone that fails says so too.
    *w.field.lock() = Some(Ok(FieldText::default()));
    w.config.lock().reflow.voice = true;
    reflow.tap();
    reflow.on_capture_error(CaptureErrorReason::Permission, None);
    settle().await;
    assert_eq!(w.phase(), OverlayPhase::Error);

    // Text that has nowhere to go is not lost.
    let (w, reflow) = setup();
    *w.insert_result.lock() = Some(InsertResult::clipboard(InsertFailure::TargetClosed));
    reflow.tap();
    settle().await;
    reflow.tap();
    settle().await;
    assert_eq!(w.shown().message.as_deref(), Some("The window was closed — copied to clipboard"));
}

#[tokio::test(start_paused = true)]
async fn stays_out_of_the_way() {
    let (w, reflow) = setup();
    w.config.lock().reflow.enabled = false;
    reflow.tap();
    w.config.lock().reflow.enabled = true;
    *w.dictating.lock() = true;
    reflow.tap();
    settle().await;
    assert!(w.reads.lock().is_empty(), "off, or a dictation is going on");

    *w.dictating.lock() = false;
    w.config.lock().insert.paste_shortcut = "ctrl+shift+v".into();
    reflow.tap();
    settle().await;
    assert!(!w.reads.lock()[0].before, "selects nothing in a terminal");
}

#[tokio::test(start_paused = true)]
async fn the_cloud_shows_only_when_text_leaves_this_computer() {
    let (w, reflow) = setup();
    w.config.lock().reflow.agent = ReflowAgent::Local;
    reflow.tap();
    settle().await;
    assert!(w.overlay.lock().iter().all(|state| !state.cloud));
}
