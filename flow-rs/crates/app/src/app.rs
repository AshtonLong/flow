//! App startup: single-instance lock, services, tray, overlay, hotkeys.
//! Mirrors `src/main/index.ts`.
//!
//! Threads: the main thread runs the hidden system window's message loop; a
//! small tokio runtime runs the session, the engine client, downloads and
//! cloud calls; the shell thread owns the tray and the overlay pill; the input
//! hook and microphone capture have their own threads. Everything inbound is
//! funnelled through one channel to a dispatcher task, so no callback ever
//! calls back into the thread that produced it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use flow_audio::{CaptureEvent, DictationCapture};
use flow_cloud::CloudDeps;
use flow_core::config::{Config, ConfigSnapshot, ConfigStore, ReflowConfig, ThemeSetting};
use flow_core::matcher::HotkeyEvent;
use flow_core::protocol::engine::EngineModelRef;
use flow_core::protocol::settings::Event;
use flow_core::types::{
    CaptureStart, DegradedModule, FocusedApp, InsertFailure, InsertResult, OverlayAppearance, OverlayPhase,
    OverlayState, SessionState, ThemeInfo,
};
use flow_engine::{EngineClient, EngineOptions};
use flow_shell::{Overlay, Tray, TrayAction, TrayModel, TrayState};
use flow_store::{HistoryStore, ModelEvent, ModelManager, ModelManagerDeps, SecretStore};
use flow_win::{FieldText, InputHook, InputHookDeps, InsertOptions, Inserter, Platform, ReadOptions};
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::paths::Paths;
use crate::reflow::{ReadRequest, Reflow, ReflowDeps};
use crate::router::Router;
use crate::session::{
    BoxFuture, DictationSession, InsertRequest, SessionCapture, SessionDeps, SessionEvent, SessionOverlay,
    SessionRouter,
};
use crate::settings_host::SettingsHost;
use crate::system::{self, SystemEvent};
use crate::updater::Updater;

/// Everything that reaches the dispatcher. Variants are moved, not stored, so
/// their sizes needn't match.
#[allow(clippy::large_enum_variant)]
pub enum AppMsg {
    Hotkey(HotkeyEvent),
    Capture(CaptureEvent),
    Session(SessionEvent),
    Config(ConfigSnapshot),
    Models(ModelEvent),
    EngineLoaded,
    Tray(TrayAction),
    System(SystemEvent),
}

/// The services, shared by the dispatcher and the settings-window handlers.
pub struct App {
    pub paths: Paths,
    pub rt: tokio::runtime::Handle,
    pub http: reqwest::Client,
    pub config: Arc<ConfigStore>,
    pub secrets: Arc<SecretStore>,
    pub history: Option<Arc<HistoryStore>>,
    pub models: Arc<ModelManager>,
    pub engine: Arc<EngineClient>,
    pub router: Arc<Router>,
    pub session: Arc<DictationSession>,
    pub reflow: Arc<Reflow>,
    pub hook: Arc<InputHook>,
    pub hook_started: AtomicBool,
    /// Cancelled while locked. Each unlock starts a new session so a pending
    /// paste from before the lock cannot resume afterwards.
    #[cfg(target_os = "linux")]
    input_session: Arc<Mutex<CancellationToken>>,
    pub platform: Arc<dyn Platform>,
    pub inserter: Arc<Inserter>,
    /// Owned here: in test mode the session gets the fake microphone instead.
    #[allow(dead_code)]
    pub capture: Arc<DictationCapture>,
    pub overlay: Arc<Overlay>,
    pub tray: Arc<Tray>,
    pub settings: Arc<SettingsHost>,
    pub updater: Arc<Updater>,
    pub degraded: Mutex<Vec<DegradedModule>>,
    pub theme: Mutex<ThemeInfo>,
    pub bench_run: AtomicU64,
    pub tx: mpsc::UnboundedSender<AppMsg>,
    pub quitting: AtomicBool,
}

impl App {
    /// API keys for providers, decrypted on demand. Main process only.
    pub fn secret_getter(&self) -> Arc<dyn Fn(&str) -> Option<String> + Send + Sync> {
        let secrets = self.secrets.clone();
        Arc::new(move |id: &str| secrets.get(id))
    }

    pub fn cloud_deps(&self, config: Arc<Config>) -> CloudDeps {
        CloudDeps { catalog: self.models.catalog(), config, get_secret: self.secret_getter(), http: self.http.clone() }
    }

    pub fn theme(&self) -> ThemeInfo {
        self.theme.lock().clone()
    }

    fn tray_models(&self) -> Vec<TrayModel> {
        let snapshot = self.models.snapshot();
        let mut entries: Vec<(String, String, bool)> = Vec::new();
        for m in &snapshot.catalog.local {
            entries.push((m.id.clone(), m.name.clone(), false));
        }
        for m in &snapshot.catalog.cloud {
            entries.push((m.id.clone(), m.name.clone(), true));
        }
        for m in &snapshot.custom {
            entries.push((m.id().to_string(), m.name().to_string(), m.is_cloud()));
        }
        entries
            .into_iter()
            .filter(|(id, _, _)| snapshot.status.get(id).is_some_and(|s| s.ready))
            .map(|(id, name, cloud)| TrayModel { id, name, cloud })
            .collect()
    }

    pub fn update_tray(&self) {
        self.tray.update(TrayState {
            active_model_id: self.config.get().model.active.clone(),
            models: self.tray_models(),
            paused: self.session.is_paused(),
            has_last: self.session.last_text().is_some(),
            can_retry: self.session.can_retry(),
            hook_failed: !self.hook_started.load(Ordering::Relaxed),
        });
    }

    fn overlay_appearance(&self, cfg: &Config) -> OverlayAppearance {
        OverlayAppearance {
            style: cfg.overlay.style,
            size: cfg.overlay.size,
            show_waveform: cfg.overlay.show_waveform,
            sounds: cfg.audio.sounds,
            theme: self.theme(),
        }
    }

    pub fn apply_config(&self, cfg: &Config) {
        crate::logger::set_debug(cfg.general.debug_logging);
        *self.theme.lock() = system::system_theme(cfg.general.theme);
        let mut hotkeys = cfg.hotkeys.clone();
        if !cfg.reflow.enabled {
            hotkeys.reflow.clear();
            self.reflow.cancel();
        }
        self.hook.set_bindings(&hotkeys);
        self.engine.set_keep_loaded_minutes(cfg.model.keep_loaded_minutes);
        self.overlay.configure(self.overlay_appearance(cfg), cfg.overlay.position);
        // A test run (FLOW_TEST) of an installed copy leaves the real autostart entry alone.
        if self.paths.packaged
            && !crate::test_mode::enabled()
            && let Err(err) = system::set_launch_at_login(cfg.general.launch_at_login, &self.paths.exe)
        {
            log::warn!(target: "app", "launch at login: {err}");
        }
        if cfg.history.enabled
            && let Some(history) = &self.history
            && let Err(err) = history.prune(cfg.history.retention_days)
        {
            log::warn!(target: "history", "prune failed: {err}");
        }
        // "Always loaded" keeps the model in memory from launch.
        if cfg.model.keep_loaded_minutes < 0.0 {
            self.router.warm_up_config(Arc::new(cfg.clone()));
        }
        self.update_tray();
    }

    pub fn set_paused(&self, paused: bool) {
        if paused {
            self.reflow.cancel();
        }
        self.session.set_paused(paused);
    }

    fn on_hotkey(&self, event: HotkeyEvent) {
        match event {
            HotkeyEvent::ReflowStart => self.reflow.key_down(),
            HotkeyEvent::ReflowEnd { aborted, tapped } => self.reflow.key_up(aborted, tapped),
            HotkeyEvent::ReflowInterrupt => {
                self.reflow.cancel();
            }
            // Esc takes back one thing at a time.
            HotkeyEvent::Cancel if self.reflow.cancel() => {}
            HotkeyEvent::Cancel | HotkeyEvent::HoldEnd { .. } => self.session.handle_hotkey(event),
            HotkeyEvent::HoldStart | HotkeyEvent::Lock | HotkeyEvent::Toggle | HotkeyEvent::PasteLast => {
                // They share the microphone, the overlay and the text field.
                self.reflow.cancel();
                self.session.handle_hotkey(event);
            }
        }
    }

    fn on_theme_changed(&self) {
        let cfg = self.config.get();
        let next = system::system_theme(cfg.general.theme);
        let changed = *self.theme.lock() != next;
        *self.theme.lock() = next.clone();
        if changed {
            self.overlay.configure(self.overlay_appearance(&cfg), cfg.overlay.position);
            self.settings.send(Event::ThemeChanged(next));
        }
    }

    pub fn quit(&self) {
        if self.quitting.swap(true, Ordering::SeqCst) {
            return;
        }
        log::info!(target: "app", "quitting");
        self.hook.stop();
        self.engine.shutdown();
        self.settings.close();
        self.overlay.destroy();
        self.tray.destroy();
        if let Some(history) = &self.history {
            history.close();
        }
        self.config.close();
        system::quit();
    }

    /// Closes the keyboard while the session is locked. Unlike a Windows hook, the
    /// Linux one would hear the password being typed, and hotkeys would paste into it.
    #[cfg(target_os = "linux")]
    fn listen_while_unlocked(&self, locked: bool) {
        let mut session = self.input_session.lock();
        if locked {
            session.cancel();
            self.platform.set_session_locked(true);
            self.hook.stop();
        } else {
            *session = CancellationToken::new();
            self.platform.set_session_locked(false);
            if self.hook_started.load(Ordering::SeqCst) && !crate::test_mode::enabled() && !self.hook.start() {
                log::error!(target: "input", "the input hook did not come back after the lock screen");
            }
        }
    }

    async fn dispatch(self: Arc<Self>, msg: AppMsg) {
        match msg {
            // The hook can have queued more events while it was stopping.
            #[cfg(target_os = "linux")]
            AppMsg::Hotkey(_) if self.input_session.lock().is_cancelled() => {}
            AppMsg::Hotkey(event) => self.on_hotkey(event),
            AppMsg::Capture(event) if self.reflow.capturing() => match event {
                CaptureEvent::Started => self.reflow.on_capture_started(),
                CaptureEvent::Chunk(pcm) => self.reflow.on_capture_chunk(&pcm),
                CaptureEvent::Stopped => self.reflow.on_capture_stopped(),
                CaptureEvent::Error { reason, message } => self.reflow.on_capture_error(reason, Some(message)),
            },
            AppMsg::Capture(event) => match event {
                CaptureEvent::Started => self.session.on_capture_started(),
                CaptureEvent::Chunk(pcm) => self.session.on_capture_chunk(pcm),
                CaptureEvent::Stopped => self.session.on_capture_stopped(),
                CaptureEvent::Error { reason, message } => self.session.on_capture_error(reason, Some(message)),
            },
            AppMsg::Session(event) => match event {
                SessionEvent::Dictation(event) => {
                    if crate::test_mode::enabled() {
                        crate::test_mode::dictation(&event);
                    }
                    self.settings.send(Event::DictationEvent(event));
                    self.update_tray();
                }
                SessionEvent::Paused(_) => self.update_tray(),
                SessionEvent::State(_) => {}
            },
            AppMsg::Config(snapshot) => {
                self.apply_config(&snapshot.config);
                self.settings.send(Event::ConfigChanged(snapshot));
                self.settings.send(Event::ModelsChanged(self.models.snapshot()));
            }
            AppMsg::Models(ModelEvent::Progress(progress)) => self.settings.send(Event::ModelsProgress(progress)),
            AppMsg::Models(ModelEvent::Changed) => {
                self.settings.send(Event::ModelsChanged(self.models.snapshot()));
                self.update_tray();
            }
            AppMsg::EngineLoaded => self.settings.send(Event::ModelsChanged(self.models.snapshot())),
            AppMsg::Tray(action) => match action {
                TrayAction::ActivateModel(id) => {
                    let patch = flow_core::config::ConfigPatch::set(flow_core::path!["model", "active"], id);
                    if let Err(err) = self.config.set(&[patch]) {
                        log::warn!(target: "tray", "could not switch model: {err}");
                    }
                }
                TrayAction::SetPaused(paused) => self.set_paused(paused),
                TrayAction::CopyLast => {
                    self.session.copy_last();
                }
                TrayAction::RetryLast => {
                    self.session.retry_last();
                }
                TrayAction::OpenSettings => self.settings.open(None),
                TrayAction::Quit => self.quit(),
            },
            AppMsg::System(event) => match event {
                SystemEvent::SecondInstance(args) => {
                    let page = page_arg(&args);
                    self.settings.open(page.as_deref());
                }
                // Keys released while asleep never produce a key-up, so forget what was held.
                SystemEvent::Resumed => {
                    self.hook.reset();
                    self.reflow.cancel();
                    self.session.cancel();
                }
                SystemEvent::Locked => {
                    #[cfg(target_os = "linux")]
                    self.listen_while_unlocked(true);
                    self.reflow.cancel();
                    self.session.cancel();
                }
                #[cfg(target_os = "linux")]
                SystemEvent::Unlocked => self.listen_while_unlocked(false),
                SystemEvent::SettingsChanged => self.on_theme_changed(),
            },
        }
    }
}

/// `--page models` from a command line.
pub fn page_arg(args: &[String]) -> Option<String> {
    args.iter().position(|a| a == "--page").and_then(|i| args.get(i + 1)).cloned()
}

// ── Session adapters ───────────────────────────────────────────────────────

struct CaptureAdapter(Arc<DictationCapture>);
impl SessionCapture for CaptureAdapter {
    fn start_capture(&self, options: CaptureStart) {
        self.0.start(&options);
    }
    fn stop_capture(&self) {
        self.0.stop();
    }
}

/// The one overlay, shared by dictation and Reflow. Each says what it would
/// show; Reflow's is on top while it has something.
struct OverlayAdapter {
    overlay: Arc<Overlay>,
    /// What dictation and Reflow last asked for, and what is on screen.
    states: Mutex<[OverlayState; 3]>,
}

impl OverlayAdapter {
    fn new(overlay: Arc<Overlay>) -> Arc<Self> {
        Arc::new(Self { overlay, states: Mutex::default() })
    }

    fn set(&self, update: impl FnOnce(&mut [OverlayState; 3])) {
        let mut states = self.states.lock();
        update(&mut states);
        let [dictation, reflow, shown] = &mut *states;
        let next = if reflow.phase == OverlayPhase::Hidden { dictation } else { reflow };
        if next == shown {
            return;
        }
        *shown = next.clone();
        if crate::test_mode::enabled() {
            crate::test_mode::overlay(shown);
        }
        self.overlay.set_state(shown.clone());
    }
}

impl SessionOverlay for Arc<OverlayAdapter> {
    fn set_state(&self, state: OverlayState) {
        self.set(|states| states[0] = state);
    }
}

struct ReflowOverlay(Arc<OverlayAdapter>);
impl SessionOverlay for ReflowOverlay {
    fn set_state(&self, state: OverlayState) {
        self.0.set(|states| states[1] = state);
    }
}

/// Runs the main process. Returns the exit code.
pub fn run(args: Vec<String>) -> i32 {
    system::init_process();
    let paths = Paths::resolve();
    #[cfg(target_os = "linux")]
    if let Err(err) = system::create_private_dir(&paths.user_data) {
        eprintln!("Flow: cannot create {}: {err}", paths.user_data.display());
        return 1;
    }
    if !system::acquire_single_instance(&args, &paths.user_data) {
        return 0;
    }
    crate::logger::init(&paths.logs);
    log::info!(target: "app", "Flow {} starting (Rust)", env!("CARGO_PKG_VERSION"));
    let started = Instant::now();

    let runtime =
        match tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("flow-rt").enable_all().build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                log::error!(target: "app", "could not start the runtime: {err}");
                return 1;
            }
        };
    let rt = runtime.handle().clone();
    let (tx, mut rx) = mpsc::unbounded_channel::<AppMsg>();

    let app = match rt.block_on(build(paths, rt.clone(), tx.clone())) {
        Ok(app) => app,
        Err(err) => {
            log::error!(target: "app", "startup failed: {err:#}");
            return 1;
        }
    };

    // The dispatcher: one message at a time, in order.
    {
        let app = app.clone();
        rt.spawn(async move {
            while let Some(msg) = rx.recv().await {
                app.clone().dispatch(msg).await;
            }
        });
    }

    let window_tx = tx.clone();
    if let Err(err) = system::create_main_window(Arc::new(move |event| {
        let _ = window_tx.send(AppMsg::System(event));
    })) {
        log::error!(target: "app", "could not create the main window: {err}");
    }

    app.apply_config(&app.config.get());
    let test_mode = crate::test_mode::enabled();
    if test_mode {
        let commands = app.clone();
        crate::test_mode::spawn_reader(tx.clone(), move |command| match command {
            crate::test_mode::Command::OpenSettings(page) => commands.settings.open(page.as_deref()),
            crate::test_mode::Command::Ipc(envelope) => {
                let handler = crate::ipc::handler(Arc::downgrade(&commands));
                commands.rt.spawn(async move {
                    let id = envelope.id;
                    let reply = handler(envelope).await;
                    crate::test_mode::reply(id, &reply);
                });
            }
            crate::test_mode::Command::Quit => commands.quit(),
        });
    }
    // Tests drive the session directly: the real keyboard is left alone.
    let hook_started = {
        // Serialize startup with lock notifications. If already locked, defer
        // opening the devices until the first unlock.
        #[cfg(target_os = "linux")]
        let session = app.input_session.lock();
        #[cfg(target_os = "linux")]
        let defer = session.is_cancelled();
        #[cfg(windows)]
        let defer = false;
        let started = test_mode || defer || app.hook.start();
        app.hook_started.store(started, Ordering::SeqCst);
        started
    };
    if !hook_started {
        log::error!(target: "input", "the global input hook failed to start; hotkeys are unavailable");
        // On Linux this is a permission the user can grant, so show how.
        let effect = match app.hook.load_error() {
            Some(reason) if cfg!(target_os = "linux") => format!("Hotkeys are unavailable. {reason}"),
            _ => "Hotkeys are unavailable".into(),
        };
        app.degraded.lock().push(DegradedModule { module: "input hook".into(), effect });
    }
    app.update_tray();

    let hidden = args.iter().any(|a| a == "--hidden");
    if args.iter().any(|a| a == "--settings") || (!app.config.get().general.onboarded && !hidden) {
        app.settings.open(page_arg(&args).as_deref());
    }

    // Release CI launches the packaged app with this flag to prove the native parts load.
    if args.iter().any(|a| a == "--smoke-test") {
        let code = rt.block_on(async {
            match app.engine.probe().await {
                Ok(probe) => {
                    let ok = hook_started && app.platform.available() && app.history.is_some();
                    log::info!(target: "smoke", "engine {}, vad {:?}, ok={ok}", probe.version, probe.vad);
                    if ok { 0 } else { 1 }
                }
                Err(err) => {
                    log::error!(target: "smoke", "{err}");
                    1
                }
            }
        });
        app.quit();
        return code;
    }

    {
        let models = app.models.clone();
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            models.refresh_catalog().await;
        });
    }
    {
        // The cleanup rules compile their patterns on first use (~30 ms, more
        // with a long dictionary); do it now rather than in the first dictation.
        let config = app.config.get();
        rt.spawn_blocking(move || {
            flow_core::cleanup::apply_rules("warm up", &config, &flow_core::cleanup::RulesContext::default())
        });
    }
    app.updater.schedule_check(&rt);
    log::info!(target: "app", "tray ready in {} ms", started.elapsed().as_millis());
    if test_mode {
        crate::test_mode::ready();
    }

    system::run_message_loop();
    let pending_update = app.updater.take_pending_install();
    drop(app);
    runtime.shutdown_timeout(Duration::from_secs(2));
    if let Some(install) = pending_update {
        install();
    }
    0
}

async fn build(
    paths: Paths,
    rt: tokio::runtime::Handle,
    tx: mpsc::UnboundedSender<AppMsg>,
) -> anyhow::Result<Arc<App>> {
    let mut degraded = Vec::new();
    let http = reqwest::Client::builder().user_agent(concat!("Flow/", env!("CARGO_PKG_VERSION"))).no_proxy().build()?;

    // ── Services ─────────────────────────────────────────────────────────────
    let config = ConfigStore::new(paths.config_file());
    config.load();
    config.watch();

    let secrets =
        Arc::new(SecretStore::new(paths.user_data.join("secrets.bin"), flow_store::system_cipher(&paths.user_data)));
    secrets.load();

    let history = match HistoryStore::open(&paths.user_data.join("history.db")) {
        Ok(store) => Some(Arc::new(store)),
        Err(err) => {
            log::error!(target: "history", "unavailable: {err}");
            degraded.push(DegradedModule { module: "SQLite".into(), effect: "History is disabled".into() });
            None
        }
    };

    // Optional GPU pack: a CUDA build of the speech library plus the CUDA runtime,
    // dropped into this folder. Without it, GPUs are used through Vulkan.
    let gpu_library = paths.gpu_pack.join(crate::paths::ENGINE_LIBRARY);
    let has_gpu_pack = gpu_library.is_file();
    if has_gpu_pack {
        log::info!(target: "engine", "using the GPU pack at {}", paths.gpu_pack.display());
    }
    let engine = EngineClient::new(EngineOptions {
        exe: paths.exe.clone(),
        args: vec!["--engine".into()],
        library_path: Some(if has_gpu_pack { gpu_library } else { paths.engine_library.clone() }),
        cuda_runtime_dir: has_gpu_pack.then(|| paths.gpu_pack.clone()),
        debug: config.get().general.debug_logging,
    });
    {
        let tx = tx.clone();
        engine.on_loaded(move |_id| {
            let _ = tx.send(AppMsg::EngineLoaded);
        });
    }

    let models = {
        let get_config = {
            let config = config.clone();
            Arc::new(move || config.get())
        };
        let has_secret = {
            let secrets = secrets.clone();
            Arc::new(move |id: &str| secrets.has(id))
        };
        let loaded = {
            let engine = engine.clone();
            Arc::new(move || engine.loaded_model_id())
        };
        let tx = tx.clone();
        ModelManager::new(
            ModelManagerDeps {
                models_dir: paths.models.clone(),
                user_data_dir: paths.user_data.clone(),
                bundled_catalog_path: paths.resource("catalog.json"),
                get_config,
                has_secret,
                loaded_model_id: loaded,
                http: http.clone(),
                catalog_url: None,
                catalog_public_key: None,
                free_bytes: None,
            },
            Arc::new(move |event| {
                let _ = tx.send(AppMsg::Models(event));
            }),
        )
    };
    models.init().await;

    let platform = flow_win::create_platform();
    if !platform.available() {
        degraded.push(if cfg!(target_os = "linux") {
            DegradedModule {
                module: "uinput".into(),
                effect: "Transcripts are only copied to the clipboard. Flow needs access to /dev/uinput to paste them."
                    .into(),
            }
        } else {
            DegradedModule { module: "Win32".into(), effect: "Typing method and per-app profiles are disabled".into() }
        });
    }

    let hook = {
        let tx = tx.clone();
        let mask_platform = platform.clone();
        let key_platform = platform.clone();
        InputHook::new(
            InputHookDeps {
                mask_start_menu: Some(Arc::new(move || mask_platform.mask_start_menu())),
                // Key-ups that go to an elevated window are never seen by the hook; this lets it notice.
                is_key_down: Some(Arc::new(move |key: &str| key_platform.is_key_down(key))),
            },
            Arc::new(move |event| {
                let _ = tx.send(AppMsg::Hotkey(event));
            }),
        )
    };
    let inserter = Arc::new(Inserter::new(platform.clone(), flow_win::system_clipboard()));
    #[cfg(target_os = "linux")]
    let input_session = Arc::new(Mutex::new(CancellationToken::new()));

    let router = {
        let secrets = secrets.clone();
        Router::new(
            Arc::new(crate::router::EngineAdapter(engine.clone())),
            models.clone(),
            Arc::new(move |id: &str| secrets.get(id)),
            http.clone(),
        )
    };

    // ── Windows ──────────────────────────────────────────────────────────────
    let overlay = Arc::new(Overlay::create());
    let capture = {
        let tx = tx.clone();
        Arc::new(DictationCapture::new(Arc::new(move |event| {
            let _ = tx.send(AppMsg::Capture(event));
        })))
    };
    overlay.set_analyser(Some(capture.analyser()));
    let settings = SettingsHost::new(paths.exe.clone(), rt.clone());

    // Shared by dictation and Reflow.
    let get_config: Arc<dyn Fn() -> Arc<Config> + Send + Sync> = {
        let config = config.clone();
        Arc::new(move || config.get())
    };
    let get_catalog = {
        let models = models.clone();
        Arc::new(move || models.catalog())
    };
    let get_focused_app: Arc<dyn Fn() -> Option<FocusedApp> + Send + Sync> = {
        let platform = platform.clone();
        Arc::new(move || platform.get_focused_app())
    };
    let insert: Arc<dyn Fn(String, InsertRequest) -> BoxFuture<InsertResult> + Send + Sync> = {
        let inserter = inserter.clone();
        #[cfg(target_os = "linux")]
        let input_session = input_session.clone();
        Arc::new(move |text: String, request: InsertRequest| -> BoxFuture<InsertResult> {
            let inserter = inserter.clone();
            #[cfg(target_os = "linux")]
            let cancel = Some(input_session.lock().clone());
            #[cfg(windows)]
            let cancel = None;
            Box::pin(async move {
                if crate::test_mode::enabled() {
                    crate::test_mode::inserted(&text, request.target.as_ref().map(|t| t.process_name.as_str()));
                    if !crate::test_mode::real_insert() {
                        return InsertResult::ok(flow_core::types::InsertOutcome::Pasted);
                    }
                }
                let options = InsertOptions {
                    method: request.method,
                    paste_shortcut: request.paste_shortcut,
                    restore_clipboard: request.restore_clipboard,
                    target: request.target,
                    cancel,
                };
                // Insertion can wait seconds for modifiers to be released: keep it off the runtime.
                tokio::task::spawn_blocking(move || inserter.insert(&text, &options))
                    .await
                    .unwrap_or_else(|_| InsertResult::clipboard(flow_core::types::InsertFailure::Failed))
            })
        })
    };
    let microphone: Arc<dyn SessionCapture> = match crate::test_mode::FakeMic::from_env(tx.clone()) {
        Some(fake) if crate::test_mode::enabled() => Arc::new(fake),
        _ => Arc::new(CaptureAdapter(capture.clone())),
    };
    let overlay_adapter = OverlayAdapter::new(overlay.clone());

    let session = {
        let copy = {
            let inserter = inserter.clone();
            Arc::new(move |text: &str| inserter.copy(text))
        };
        let trim = {
            let engine = engine.clone();
            Arc::new(move |audio: Arc<Vec<f32>>| -> BoxFuture<Result<Option<Vec<f32>>, String>> {
                let engine = engine.clone();
                Box::pin(async move { engine.trim(&audio).await.map(|t| t.audio).map_err(|e| e.to_string()) })
            })
        };
        let cleanup_llm = {
            let secrets = secrets.clone();
            let http = http.clone();
            Arc::new(
                move |text: String,
                      config: Arc<Config>,
                      catalog: Arc<flow_core::catalog::Catalog>,
                      cancel: CancellationToken|
                      -> BoxFuture<Result<String, String>> {
                    let secrets = secrets.clone();
                    let http = http.clone();
                    Box::pin(async move {
                        let deps =
                            CloudDeps { catalog, config, get_secret: Arc::new(move |id: &str| secrets.get(id)), http };
                        flow_cloud::cleanup_with_llm(&text, &deps, Some(&cancel)).await.map_err(|e| e.to_string())
                    })
                },
            )
        };
        let set_cancel_armed = {
            let hook = hook.clone();
            Arc::new(move |armed: bool| hook.set_cancel_armed(armed))
        };
        let add_history = {
            let history = history.clone();
            Arc::new(move |entry: flow_core::types::NewHistoryEntry| {
                if let Some(history) = &history
                    && let Err(err) = history.add(&entry)
                {
                    log::warn!(target: "session", "history write failed: {err}");
                }
            })
        };
        let on_event = {
            let tx = tx.clone();
            Arc::new(move |event: SessionEvent| {
                let _ = tx.send(AppMsg::Session(event));
            })
        };
        let clock = Instant::now();
        DictationSession::new(SessionDeps {
            get_config: get_config.clone(),
            get_catalog,
            get_focused_app: get_focused_app.clone(),
            insert: insert.clone(),
            copy,
            router: router.clone(),
            trim,
            cleanup_llm,
            capture: microphone.clone(),
            overlay: Arc::new(overlay_adapter.clone()),
            set_cancel_armed,
            add_history,
            on_event,
            now: Arc::new(move || clock.elapsed().as_secs_f64() * 1000.0),
            epoch_ms: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        })
    };

    let reflow = {
        let may_start = {
            let session = session.clone();
            Arc::new(move || session.state() == SessionState::Idle && !session.is_paused())
        };
        let read = {
            let inserter = inserter.clone();
            Arc::new(move |request: ReadRequest| -> BoxFuture<Result<FieldText, InsertFailure>> {
                let inserter = inserter.clone();
                Box::pin(async move {
                    if crate::test_mode::enabled() && !crate::test_mode::real_insert() {
                        return Ok(crate::test_mode::field());
                    }
                    let ReadRequest { before, target, cancel } = request;
                    let options = ReadOptions { before, target, cancel };
                    let read = tokio::task::spawn_blocking(move || inserter.read(&options)).await;
                    read.unwrap_or(Err(InsertFailure::Failed))
                })
            })
        };
        let transcribe = {
            let session = session.clone();
            Arc::new(move |audio: Vec<f32>, config: Arc<Config>, cancel: CancellationToken| -> BoxFuture<_> {
                let session = session.clone();
                Box::pin(async move { session.instruction(audio, config, cancel).await })
            })
        };
        let suggest = {
            let http = http.clone();
            Arc::new(move |task: flow_agent::Task, config: ReflowConfig, cancel: CancellationToken| -> BoxFuture<_> {
                let http = http.clone();
                Box::pin(async move { flow_agent::suggest(&task, &config, &http, &cancel).await })
            })
        };
        let (warm_router, cloud_router, armed_hook) = (router.clone(), router.clone(), hook.clone());
        Reflow::new(ReflowDeps {
            get_config,
            get_focused_app,
            may_start,
            read,
            warm_up: Arc::new(move |config| warm_router.warm_up(config)),
            transcribe,
            is_cloud: Arc::new(move |id: &str| cloud_router.is_cloud(id)),
            suggest,
            insert,
            capture: microphone,
            overlay: Arc::new(ReflowOverlay(overlay_adapter)),
            set_armed: Arc::new(move |armed| armed_hook.set_reflow_armed(armed)),
        })
    };

    let tray = {
        let tx = tx.clone();
        Arc::new(Tray::create(Arc::new(move |action| {
            let _ = tx.send(AppMsg::Tray(action));
        })))
    };

    let updater = Updater::new(http.clone(), paths.packaged);
    let theme = system::system_theme(config.get().general.theme);

    let app = Arc::new(App {
        paths,
        rt: rt.clone(),
        http,
        config: config.clone(),
        secrets,
        history,
        models,
        engine,
        router,
        session,
        reflow,
        hook: hook.clone(),
        hook_started: AtomicBool::new(false),
        #[cfg(target_os = "linux")]
        input_session,
        platform,
        inserter,
        capture,
        overlay,
        tray,
        settings: settings.clone(),
        updater,
        degraded: Mutex::new(degraded),
        theme: Mutex::new(theme),
        bench_run: AtomicU64::new(0),
        tx: tx.clone(),
        quitting: AtomicBool::new(false),
    });

    // ── Wiring ───────────────────────────────────────────────────────────────
    {
        let tx = tx.clone();
        config.on_changed(move |snapshot| {
            let _ = tx.send(AppMsg::Config(snapshot.clone()));
        });
    }
    settings.set_handler(crate::ipc::handler(Arc::downgrade(&app)));
    {
        let hook = hook.clone();
        settings.on_closed(Arc::new(move || hook.cancel_capture()));
    }
    Ok(app)
}

#[allow(dead_code)]
fn _model_ref_used(_: EngineModelRef) {}

#[allow(dead_code)]
fn _theme_setting_used(_: ThemeSetting) {}
