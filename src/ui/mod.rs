mod assets;
mod capture;
mod clock;
mod demo;
mod dictionary;
mod home;
pub(crate) mod instance;
mod meeting_pill;
mod motion;
mod notes;
mod onboarding;
mod overlay;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod permissions;
mod settings;
mod snippets;
mod style;
mod theme;
mod toast;
mod tray;
mod update;
mod window;

use gpui::{App, AppContext, QuitMode, WindowHandle};
use typeaside::engine::{Command, Dictation, Engine, Event, FailedRecording, Phase};
use typeaside::{config::AppConfig, credentials, paths::AppPaths};

pub struct AppState {
    models: [typeaside::local::Status; typeaside::local::ModelId::ALL.len()],
    cleanup_model: typeaside::local::Status,
    model_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    download_queue: Vec<settings::DownloadTarget>,
    update: Option<typeaside::update::Release>,
    update_status: update::Toast,
    update_dismissed: bool,
    update_check: update::Check,
    config: AppConfig,
    paths: AppPaths,
    engine: Option<Engine>,
    pending_commands: Vec<Command>,
    is_demo: bool,
    key_hint: String,
    editing_key_hint: String,
    wispr_account: Option<String>,
    wispr_login: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    devices: Vec<String>,
    history: Vec<Dictation>,
    notes: typeaside::notes::Store,
    note_draft: String,
    note_source: Option<String>,
    capture_window: Option<WindowHandle<capture::Capture>>,
    failed: Vec<FailedRecording>,
    file_transcribing: Option<String>,
    meeting: Option<typeaside::engine::MeetingStatus>,
    phase: Phase,
    save_error: Option<String>,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    permission_notice: Option<String>,
    #[cfg(target_os = "macos")]
    permission_help: bool,
    trace_started: Option<std::time::Instant>,
    initial_page: window::Page,
    expanded: Option<std::time::SystemTime>,
    search: String,
    mic_testing: bool,
    mic_generation: u64,
    level: f32,
    onboarding_step: onboarding::Step,
    onboarding_steps: Vec<onboarding::Step>,
    onboarding_raw: Option<String>,
    onboarding_transcript: Option<String>,
}

impl AppState {
    fn persist(&mut self) {
        if self.is_demo {
            return;
        }
        self.save_error = self
            .config
            .save(&self.paths)
            .err()
            .map(|e| format!("Could not save: {e}"));
        if self.save_error.is_none() {
            #[cfg(target_os = "macos")]
            typeaside::hotkeys::globe::follow(&self.config);
            if let Some(engine) = &self.engine {
                engine.send(Command::Reload(Box::new(self.config.clone())));
            }
        }
    }
    fn command(&self, command: Command) {
        if let Some(engine) = &self.engine {
            engine.send(command);
        }
    }
}

pub fn run(is_demo: bool, hidden: bool, started: std::time::Instant) -> anyhow::Result<()> {
    let paths = AppPaths::discover()?;
    let socket = if is_demo {
        "typeaside-demo.sock"
    } else {
        "typeaside.sock"
    };
    let listener = match instance::claim(socket, !hidden) {
        instance::Claim::Handed => return Ok(()),
        instance::Claim::Primary(listener) => listener,
    };
    let actions = async_channel::unbounded();
    if let Some(listener) = listener {
        instance::serve(listener, actions.0.clone());
    }
    if !hidden {
        let _ = actions.0.try_send(tray::Action::Open);
    }
    gpui_platform::application()
        .with_assets(assets::Assets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
            trace("application ready", started);
            // Most systems do not have Inter installed, so the app ships its own.
            if let Err(error) = cx.text_system().add_fonts(vec![
                include_bytes!("../../assets/fonts/Inter-Regular.ttf")
                    .as_slice()
                    .into(),
                include_bytes!("../../assets/fonts/Inter-Medium.ttf")
                    .as_slice()
                    .into(),
                include_bytes!("../../assets/fonts/Inter-SemiBold.ttf")
                    .as_slice()
                    .into(),
            ]) {
                eprintln!("typeaside: cannot load Inter: {error:#}");
            }
            #[cfg(target_os = "macos")]
            {
                window::show_in_dock(false);
                cx.on_app_quit(|_| async { typeaside::hotkeys::globe::hold(false) })
                    .detach();
            }
            let load_paths = paths.clone();
            let load = cx.background_executor().spawn(async move {
                let (mut config, config_notice) = if is_demo {
                    (demo::config(), None)
                } else {
                    AppConfig::load(&load_paths)?
                };
                // Rewrites the entry so it follows a moved app and replaces older formats.
                if !is_demo
                    && !cfg!(debug_assertions)
                    && config.launch_at_login
                    && let Err(error) = typeaside::autostart::set_enabled(true)
                {
                    eprintln!("typeaside: cannot register login launch: {error:#}");
                }
                if is_demo {
                    match std::env::var("TYPEASIDE_THEME").as_deref() {
                        Ok("light") => config.theme = typeaside::config::Theme::Light,
                        Ok("dark") => config.theme = typeaside::config::Theme::Dark,
                        _ => {}
                    }
                }
                let mut history = if is_demo {
                    demo::history()
                } else {
                    typeaside::engine::load_history(&load_paths)
                };
                if !is_demo
                    && typeaside::engine::prune_history(
                        &mut history,
                        config.history_retention,
                        std::time::SystemTime::now(),
                    )
                {
                    load_paths.ensure()?;
                    typeaside::engine::save_history(&load_paths, &history)?;
                }
                history.sort_by_key(|item| std::cmp::Reverse(item.at));
                let (wispr_account, wispr_notice) = if is_demo {
                    (None, None)
                } else {
                    match typeaside::wispr::account() {
                        Ok(account) => (account, None),
                        Err(error) => (None, Some(format!("Cannot load Wispr account: {error}"))),
                    }
                };
                let (notes, notes_notice) = if is_demo {
                    (demo::notes(), None)
                } else {
                    typeaside::notes::Store::load(&load_paths)?
                };
                Ok::<_, anyhow::Error>(Startup {
                    config,
                    history,
                    notes,
                    notice: config_notice.or(notes_notice).or(wispr_notice),
                    wispr_account,
                })
            });
            cx.spawn(async move |cx| {
                let loaded = load.await;
                cx.update(move |cx| match loaded {
                    Ok(startup) => {
                        trace("config and history ready", started);
                        if startup.notice.is_some() {
                            let _ = actions.0.try_send(tray::Action::Open);
                        }
                        start_ui(startup, paths, is_demo, hidden, actions, started, cx)
                    }
                    Err(error) => {
                        eprintln!("typeaside: cannot load configuration: {error:#}");
                        cx.quit();
                    }
                });
            })
            .detach();
        });
    Ok(())
}
type Actions = (
    async_channel::Sender<tray::Action>,
    async_channel::Receiver<tray::Action>,
);

struct Startup {
    notes: typeaside::notes::Store,
    config: AppConfig,
    history: Vec<Dictation>,
    notice: Option<String>,
    wispr_account: Option<String>,
}

fn start_ui(
    startup: Startup,
    paths: AppPaths,
    is_demo: bool,
    hidden: bool,
    actions: Actions,
    started: std::time::Instant,
    cx: &mut App,
) {
    let Startup {
        notes,
        config,
        history,
        notice,
        wispr_account,
    } = startup;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if !is_demo {
        #[cfg(target_os = "macos")]
        typeaside::hotkeys::globe::follow(&config);
        if config.onboarded {
            permissions::request();
        }
    }
    let initial_page = if is_demo {
        window::Page::from_demo()
    } else {
        window::Page::Home
    };
    trace("theme init begin", started);
    theme::init(config.theme, cx);
    trace("theme init end", started);
    let (update, update_status) = if is_demo {
        demo::update()
    } else {
        (None, update::Toast::Available)
    };
    let state = cx.new(|_| AppState {
        models: typeaside::local::ModelId::ALL.map(|id| {
            if is_demo {
                if id == typeaside::local::ModelId::default() {
                    demo::model()
                } else {
                    typeaside::local::Status::NotInstalled
                }
            } else {
                typeaside::local::Status::current(id)
            }
        }),
        cleanup_model: if is_demo {
            demo::cleanup_model()
        } else if typeaside::local::CleanupModel::installed() {
            typeaside::local::Status::Installed
        } else {
            typeaside::local::Status::NotInstalled
        },
        model_cancel: None,
        download_queue: Vec::new(),
        update,
        update_status,
        update_dismissed: false,
        update_check: update::Check::Idle,
        config,
        paths,
        engine: None,
        pending_commands: Vec::new(),
        is_demo,
        wispr_account,
        wispr_login: None,
        file_transcribing: None,
        meeting: None,
        key_hint: if is_demo {
            "Saved in keyring"
        } else {
            "Checking keyring…"
        }
        .into(),
        editing_key_hint: if is_demo {
            "Saved in keyring"
        } else {
            "Checking keyring…"
        }
        .into(),
        devices: if is_demo && initial_page == window::Page::Onboarding {
            vec!["MacBook Pro Microphone".into()]
        } else {
            Vec::new()
        },
        history,
        notes,
        note_draft: String::new(),
        note_source: None,
        capture_window: None,
        failed: Vec::new(),
        phase: Phase::Idle,
        save_error: notice.clone(),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        permission_notice: if is_demo { None } else { permissions::notice() },
        #[cfg(target_os = "macos")]
        permission_help: false,
        trace_started: (std::env::var("TYPEASIDE_TRACE").as_deref() == Ok("1")).then_some(started),
        initial_page,
        expanded: None,
        search: String::new(),
        mic_testing: false,
        mic_generation: 0,
        level: if is_demo { 0.7 } else { 0. },
        onboarding_step: onboarding::Step::initial(is_demo),
        onboarding_steps: onboarding::Onboarding::visible_steps(is_demo),
        onboarding_raw: None,
        onboarding_transcript: None,
    });
    if !is_demo {
        cx.background_executor()
            .spawn(async { typeaside::local::remove_outdated() })
            .detach();
    }
    if !is_demo
        && typeaside::local::CleanupModel::remove_previous()
        && state.read(cx).config.local_editing()
        && !typeaside::local::CleanupModel::installed()
    {
        settings::download(state.clone(), settings::DownloadTarget::Cleanup, cx);
    }
    if let Some(notice) = notice
        && let Ok(handle) = overlay::open(state.clone(), cx)
    {
        let _ = handle.update(cx, |view, window, cx| view.warning(&notice, window, cx));
    }
    #[cfg(target_os = "linux")]
    if hidden && !is_demo {
        prepare_graphics(state.clone(), cx);
    }
    let mut main_window: Option<gpui::AnyWindowHandle> = None;
    let (sender, actions) = actions;
    let paste_available = !is_demo
        && state
            .read(cx)
            .history
            .iter()
            .any(|entry| !entry.cleaned.is_empty());
    let tray_updates = sender.clone();
    #[cfg(target_os = "linux")]
    let tray = cx
        .background_executor()
        .spawn(async move { tray::spawn(sender, paste_available) });
    #[cfg(not(target_os = "linux"))]
    let tray = tray::spawn(sender, paste_available);
    // Tray registration waits on the status bar over D-Bus; a slow bar must not delay the window.
    let (tray_change, tray_changes) = async_channel::unbounded::<tray::Action>();
    cx.spawn(async move |_| {
        #[cfg(target_os = "linux")]
        let tray = tray.await;
        let tray = tray.inspect_err(|e| eprintln!("typeaside: tray unavailable: {e:#}"));
        while let Ok(change) = tray_changes.recv().await {
            match (&tray, change) {
                (Ok(tray), tray::Action::PasteAvailable) => tray.enable_paste(),
                (Ok(tray), tray::Action::Meeting(active)) => tray.set_meeting(active),
                _ => {}
            }
        }
    })
    .detach();
    let tray_state = state.clone();
    cx.spawn(async move |cx| {
        while let Ok(action) = actions.recv().await {
            cx.update(|cx| match action {
                tray::Action::Quit => cx.quit(),
                change @ (tray::Action::PasteAvailable | tray::Action::Meeting(_)) => {
                    let _ = tray_change.try_send(change);
                }
                tray::Action::Command(command) => {
                    tray_state.update(cx, |s, _| {
                        if let Some(command) = command.engine() {
                            if s.engine.is_some() {
                                s.command(command);
                            } else if !s.is_demo {
                                s.pending_commands.push(command);
                            }
                        }
                    });
                }
                tray::Action::Open => {
                    #[cfg(target_os = "macos")]
                    window::show_in_dock(true);
                    let activated = main_window.is_some_and(|handle| {
                        handle.update(cx, |_, w, _| w.activate_window()).is_ok()
                    });
                    if !activated {
                        match window::open(tray_state.clone(), cx) {
                            Ok(window) => main_window = Some(window),
                            Err(e) => eprintln!("typeaside: cannot open main window: {e:#}"),
                        }
                    }
                }
            });
        }
    })
    .detach();
    if !is_demo {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        permissions::watch(&state, cx);
        update::schedule(&state, cx);
        let config = state.read(cx).config.clone();
        let details = cx.background_executor().spawn(async move {
            (
                key_hint(&config.stt.base_url),
                key_hint(&config.cleanup.endpoint.base_url),
            )
        });
        let details_state = state.clone();
        cx.spawn(async move |cx| {
            let (stt, editing) = details.await;
            details_state.update(cx, |s, cx| {
                s.key_hint = stt;
                s.editing_key_hint = editing;
                cx.notify();
            });
        })
        .detach();
        refresh_devices(&state, cx);
    }
    let startup_config = state.read(cx).config.clone();
    let startup = cx.background_executor().spawn(async move {
        if is_demo {
            return Ok((None, demo::spawn()));
        }
        let (engine, events) = Engine::spawn(startup_config)?;
        Ok::<_, anyhow::Error>((Some(engine), events))
    });
    cx.spawn(async move |cx| {
        let events = match startup.await {
            Ok((engine, events)) => {
                state.update(cx, |s, cx| {
                    s.engine = engine;
                    for command in std::mem::take(&mut s.pending_commands) {
                        s.command(command);
                    }
                    s.command(Command::Reload(Box::new(s.config.clone())));
                    if s.mic_testing {
                        s.command(
                            if !s.config.onboarded
                                && s.onboarding_step == onboarding::Step::Microphone
                            {
                                Command::MicPreview
                            } else {
                                Command::MicTest(true)
                            },
                        );
                    }
                    cx.notify();
                });
                events
            }
            Err(e) => {
                state.update(cx, |s, cx| {
                    s.save_error = Some(format!("Engine startup failed: {e}"));
                    cx.notify();
                });
                return;
            }
        };
        let mut surface: Option<WindowHandle<overlay::Overlay>> = None;
        let mut answer: Option<WindowHandle<overlay::AnswerCard>> = None;
        let mut meeting_pill: Option<WindowHandle<meeting_pill::MeetingPill>> = None;
        while let Ok(event) = events.recv().await {
            cx.update(|cx| match event {
                #[cfg(target_os = "linux")]
                Event::ShowCapture => capture::show(&state, cx),
                Event::Capture { selection, app } => capture::toggle(&state, selection, app, cx),
                Event::CloseCapture => {
                    if let Some(handle) = state.read(cx).capture_window {
                        let _ = handle.update(cx, |view, window, cx| view.close(window, cx));
                    }
                }
                Event::CaptureText(text) => {
                    if let Some(handle) = state.read(cx).capture_window {
                        let _ = handle.update(cx, |view, window, cx| view.insert(text, window, cx));
                    }
                }
                Event::Level(level) => {
                    state.update(cx, |s, cx| {
                        if (s.mic_testing || s.onboarding_step == onboarding::Step::Practice)
                            && s.level != level
                        {
                            s.level = level;
                            cx.notify();
                        }
                    });
                    if let Some(surface) = surface {
                        let _ = surface.update(cx, |v, _, cx| v.level(level, cx));
                    }
                }
                Event::FileStarted(name) => {
                    state.update(cx, |s, cx| {
                        s.file_transcribing = Some(name);
                        cx.notify();
                    });
                }
                Event::Meeting(status) => {
                    if !is_demo {
                        let _ = tray_updates
                            .try_send(tray::Action::Meeting(status.map(|status| status.paused)));
                    }
                    let started = state.update(cx, |s, cx| {
                        let started = s.meeting.is_none() && status.is_some();
                        s.meeting = status;
                        cx.notify();
                        started
                    });
                    if started {
                        tick_meeting(state.clone(), cx);
                    }
                    if status.is_none() {
                        if let Some(handle) = meeting_pill.take() {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        }
                    } else if meeting_pill.is_none() {
                        match meeting_pill::open(state.clone(), cx) {
                            Ok(handle) => meeting_pill = Some(handle),
                            Err(e) => eprintln!("typeaside: cannot show meeting controls: {e:#}"),
                        }
                    }
                }
                Event::MeetingSaved { path, note } => {
                    if let Ok(note) = typeaside::notes::new_note(note) {
                        state.update(cx, |s, cx| {
                            s.change_note(typeaside::notes::Op::Put(note));
                            cx.notify();
                        });
                    }
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let updated = surface.is_some_and(|h| {
                        h.update(cx, |v, w, cx| v.meeting_saved(&name, w, cx))
                            .is_ok()
                    });
                    if !updated && let Ok(h) = overlay::open(state.clone(), cx) {
                        let _ = h.update(cx, |v, w, cx| v.meeting_saved(&name, w, cx));
                        surface = Some(h);
                    }
                }
                Event::Failed(failed) => {
                    state.update(cx, |s, cx| {
                        s.failed = failed;
                        cx.notify();
                    });
                }
                Event::Edited { inserted, edited } => {
                    let mut learned = Vec::new();
                    state.update(cx, |s, cx| {
                        if !s.config.auto_learn {
                            return;
                        }
                        let words = typeaside::corrections::learned(
                            &inserted,
                            &edited,
                            s.config.known_words(),
                        );
                        if words.is_empty() {
                            return;
                        }
                        for word in &words {
                            s.config.add_word(word.clone());
                        }
                        s.save_error = s
                            .config
                            .save(&s.paths)
                            .err()
                            .map(|error| format!("Could not save learned words: {error}"));
                        if s.save_error.is_some() {
                            cx.notify();
                            return;
                        }
                        s.command(Command::Learn(words.clone()));
                        cx.notify();
                        learned = words;
                    });
                    if !learned.is_empty() {
                        let updated = surface.is_some_and(|h| {
                            h.update(cx, |v, w, cx| v.learned(&learned, w, cx)).is_ok()
                        });
                        if !updated && let Ok(h) = overlay::open(state.clone(), cx) {
                            let _ = h.update(cx, |v, w, cx| v.learned(&learned, w, cx));
                            surface = Some(h);
                        }
                    }
                }
                Event::DismissReply => {
                    if let Some(handle) = answer.take() {
                        let _ = handle.update(cx, |_, window, _| {
                            #[cfg(target_os = "linux")]
                            window.set_input_region(Some(&[]));
                            window.remove_window();
                        });
                    }
                }
                Event::Reply { prompt, text, open } => {
                    if let Some(handle) = answer.take() {
                        let _ = handle.update(cx, |_, window, _| window.remove_window());
                    }
                    if let Some(surface) = surface {
                        let _ = surface.update(cx, |view, window, cx| view.exit(window, cx));
                    }
                    match overlay::open_answer(state.clone(), prompt, text, open, cx) {
                        Ok(handle) => answer = Some(handle),
                        Err(error) => state.update(cx, |state, cx| {
                            state.command(Command::DismissReply);
                            state.save_error = Some(format!("Could not show answer: {error}"));
                            cx.notify();
                        }),
                    }
                }
                Event::Open(url) => {
                    cx.open_url(&url);
                    let updated = surface
                        .is_some_and(|h| h.update(cx, |v, w, cx| v.opened(&url, w, cx)).is_ok());
                    if !updated && let Ok(h) = overlay::open(state.clone(), cx) {
                        let _ = h.update(cx, |v, w, cx| v.opened(&url, w, cx));
                        surface = Some(h);
                    }
                }
                Event::Notice(message) => {
                    state.update(cx, |s, cx| {
                        s.save_error = Some(message.clone());
                        cx.notify();
                    });
                    let updated = surface.is_some_and(|h| {
                        h.update(cx, |v, w, cx| v.warning(&message, w, cx)).is_ok()
                    });
                    if !updated && let Ok(h) = overlay::open(state.clone(), cx) {
                        let _ = h.update(cx, |v, w, cx| v.warning(&message, w, cx));
                        surface = Some(h);
                    }
                }
                Event::Copied(text) => {
                    let updated = surface.is_some_and(|h| {
                        h.update(cx, |v, w, cx| v.copied(text.clone(), w, cx))
                            .is_ok()
                    });
                    if !updated && let Ok(h) = overlay::open(state.clone(), cx) {
                        let _ = h.update(cx, |v, w, cx| v.copied(text, w, cx));
                        surface = Some(h);
                    }
                }
                Event::Done(dictation) => {
                    if !is_demo && !dictation.cleaned.is_empty() {
                        let _ = tray_updates.try_send(tray::Action::PasteAvailable);
                    }
                    state.update(cx, |s, cx| {
                        if !s.config.onboarded && s.onboarding_step == onboarding::Step::Practice {
                            s.onboarding_transcript = Some(dictation.cleaned.clone());
                            s.onboarding_raw = Some(dictation.raw.clone());
                        }
                        if s.config.history_retention != typeaside::config::HistoryRetention::Off {
                            s.history.insert(0, dictation);
                            typeaside::engine::prune_history(
                                &mut s.history,
                                s.config.history_retention,
                                std::time::SystemTime::now(),
                            );
                        }
                        cx.notify();
                    });
                    if !state.read(cx).config.onboarded {
                        return;
                    }
                    let updated =
                        surface.is_some_and(|h| h.update(cx, |v, w, cx| v.success(w, cx)).is_ok());
                    if !updated && let Ok(h) = overlay::open(state.clone(), cx) {
                        let _ = h.update(cx, |v, w, cx| v.success(w, cx));
                        surface = Some(h);
                    }
                }
                Event::Phase(phase) => {
                    state.update(cx, |s, cx| {
                        if !s.config.onboarded
                            && s.onboarding_step == onboarding::Step::Practice
                            && matches!(phase, Phase::Listening(_))
                        {
                            s.onboarding_transcript = None;
                            s.onboarding_raw = None;
                        }
                        if phase == Phase::Idle {
                            s.file_transcribing = None;
                        }
                        s.phase = phase.clone();
                        cx.notify();
                    });
                    if !state.read(cx).config.onboarded {
                        return;
                    }
                    let updated = surface.is_some_and(|h| {
                        h.update(cx, |v, w, cx| v.phase(phase.clone(), w, cx))
                            .is_ok()
                    });
                    if !updated
                        && phase != Phase::Idle
                        && let Ok(h) = overlay::open(state.clone(), cx)
                    {
                        let _ = h.update(cx, |v, w, cx| v.phase(phase, w, cx));
                        surface = Some(h);
                    }
                }
            });
        }
    })
    .detach();
}

/// Redraws the elapsed time once a second while a meeting runs.
fn tick_meeting(state: gpui::Entity<AppState>, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            let running = state.update(cx, |s, cx| {
                cx.notify();
                s.meeting.is_some()
            });
            if !running {
                break;
            }
        }
    })
    .detach();
}

fn key_hint(endpoint: &str) -> String {
    credentials::endpoint_host(endpoint)
        .ok()
        .and_then(|host| credentials::get_credential(&host).ok().flatten())
        .map_or_else(|| "Enter API key".into(), |_| "Saved in keyring".into())
}

/// Sets up the GPU device and shaders that every window shares, so the first dictation or window
/// after a hidden launch does not wait about 100 ms for them. Opening a window is GPUI's only way
/// to do that; the dictation pill's is transparent, ignores input and closes before it shows.
#[cfg(target_os = "linux")]
fn prepare_graphics(state: gpui::Entity<AppState>, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_secs(1))
            .await;
        cx.update(|cx| {
            // X11 would show it as an ordinary window for a moment.
            if !cx.windows().is_empty() || cx.compositor_name() != "Wayland" {
                return;
            }
            match overlay::open(state, cx) {
                Ok(handle) => {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                }
                Err(error) => eprintln!("typeaside: cannot prepare graphics: {error:#}"),
            }
        });
    })
    .detach();
}

fn trace(stage: &str, started: std::time::Instant) {
    if std::env::var("TYPEASIDE_TRACE").as_deref() == Ok("1") {
        eprintln!(
            "typeaside startup {stage}: {:.3} ms",
            started.elapsed().as_secs_f64() * 1000.
        );
    }
}

/// Re-enumerated when Settings opens so docked or unplugged mics show up without polling.
fn refresh_devices(state: &gpui::Entity<AppState>, cx: &mut App) {
    if state.read(cx).is_demo {
        return;
    }
    let devices = cx.background_executor().spawn(async {
        let mut names: Vec<_> = typeaside::audio::list_input_devices()
            .unwrap_or_default()
            .into_iter()
            .map(|input| input.name)
            .collect();
        names.dedup();
        names
    });
    let state = state.clone();
    cx.spawn(async move |cx| {
        let devices = devices.await;
        state.update(cx, |s, cx| {
            if s.devices != devices {
                s.devices = devices;
                cx.notify();
            }
        });
    })
    .detach();
}
