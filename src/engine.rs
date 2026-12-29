//! Contract between the dictation engine (background threads) and the GPUI app.
//! The UI only depends on what is declared here.

use crate::{
    audio::AudioRecorder,
    config::{HistoryRetention, RecordingMode},
    hotkeys::{HotkeyEvent, HotkeyService},
    paths::AppPaths,
    text_injector::{FocusedApp, TextInjector, focused_app},
};
use crate::{config::AppConfig, pipeline::Delivery};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command as ProcessCommand, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const RELEASE_TAIL: Duration = Duration::from_millis(200);
/// The tail when the speaker had already stopped; it covers audio the system still buffers.
const QUIET_RELEASE_TAIL: Duration = Duration::from_millis(80);

struct ReleaseTail {
    earliest: Instant,
    deadline: Instant,
    samples: usize,
}

impl ReleaseTail {
    fn new(now: Instant, samples: usize) -> Self {
        Self {
            earliest: now + QUIET_RELEASE_TAIL,
            deadline: now + RELEASE_TAIL,
            samples,
        }
    }

    fn ready(&self, now: Instant, quiet: impl FnOnce() -> bool) -> bool {
        now >= self.deadline || (now >= self.earliest && quiet())
    }

    fn wait(&self, now: Instant) -> Duration {
        let next = if now < self.earliest {
            self.earliest
        } else {
            self.deadline
        };
        next.saturating_duration_since(now)
    }
}

/// Ctrl+C with a Ctrl dictation key is a shortcut, so its recording is dropped. After a second of
/// holding the key it is speech, and a stray key press must not throw that away.
const SHORTCUT_SAMPLES: usize = 16_000;

const READY_CHECK: Duration = Duration::from_secs(2);

fn held_audio(audio: &[f32], preroll: usize, held: usize) -> &[f32] {
    let start = preroll.min(audio.len());
    &audio[start..start.saturating_add(held).min(audio.len())]
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Dictate,
    /// Voice instruction or question, optionally applied to selected text.
    Command,
    Translate,
    File,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    Listening(Mode),
    Paused(Mode),
    Transcribing,
    Cleaning,
    Error(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dictation {
    pub at: SystemTime,
    pub raw: String,
    pub cleaned: String,
    /// App ID captured when recording started.
    pub app_id: Option<String>,
    pub audio_ms: u32,
    pub latency_ms: u32,
    #[serde(default)]
    pub mode: Mode,
}

#[derive(Debug, Clone)]
pub struct FailedRecording {
    pub at: SystemTime,
    pub audio_ms: u32,
    pub retrying: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeetingStatus {
    pub started: SystemTime,
    pub paused: bool,
}

#[derive(Debug, Clone)]
pub enum Event {
    #[cfg(target_os = "linux")]
    ShowCapture,
    Capture {
        selection: String,
        app: Option<String>,
    },
    CaptureText(String),
    CloseCapture,
    Phase(Phase),
    /// Mic level in 0.0..=1.0, sent at ~30 Hz while listening.
    Level(f32),
    Done(Dictation),
    Copied(String),
    Reply {
        prompt: String,
        text: String,
        open: bool,
    },
    Open(String),
    Notice(String),
    DismissReply,
    FileStarted(String),
    Edited {
        inserted: String,
        edited: String,
    },
    Failed(Vec<FailedRecording>),
    /// The running meeting, or None once it has ended.
    Meeting(Option<MeetingStatus>),
    MeetingSaved {
        path: PathBuf,
        note: String,
    },
}

#[derive(Debug, Clone)]
pub enum Command {
    CloseCapture,
    Start,
    Toggle,
    PasteLast,
    Stop,
    RetryFailed(SystemTime),
    TranscribeFile(PathBuf),
    DiscardFailed(SystemTime),
    Cancel,
    Reload(Box<AppConfig>),
    Learn(Vec<String>),
    Unlearn(Vec<String>),
    Insert(String),
    DismissReply,
    /// Streams Event::Level from the mic without recording, for settings and onboarding.
    MicTest(bool),
    MicPreview,
    /// Starts a meeting transcript, or stops the running one.
    Meeting,
    /// Pauses the running meeting, or resumes it.
    PauseMeeting,
}

pub struct Engine {
    commands: async_channel::Sender<Command>,
}

impl Engine {
    /// Starts hotkey listening and the pipeline on background threads.
    pub fn spawn(config: AppConfig) -> anyhow::Result<(Self, async_channel::Receiver<Event>)> {
        let (commands, incoming) = async_channel::unbounded();
        let (events, receiver) = async_channel::unbounded();
        let (tx, rx) = mpsc::channel();
        let commands_tx = tx.clone();
        thread::Builder::new()
            .name("typeaside-commands".into())
            .spawn(move || {
                while let Ok(command) = incoming.recv_blocking() {
                    if commands_tx.send(Message::Command(command)).is_err() {
                        return;
                    }
                }
                let _ = commands_tx.send(Message::Shutdown);
            })?;
        thread::Builder::new()
            .name("typeaside-engine".into())
            .spawn(move || {
                match AppPaths::discover().and_then(|paths| {
                    paths.ensure()?;
                    Ok(paths)
                }) {
                    Ok(paths) => {
                        crate::media::recover();
                        run(config, paths, tx, rx, events);
                    }
                    Err(error) => report_error(&events, error),
                }
            })?;
        Ok((Self { commands }, receiver))
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.try_send(command);
    }
}

const HISTORY_ENTRIES: usize = 2_000;
const HISTORY_TEXT_BYTES: usize = 16 * 1024;
const HISTORY_BYTES: usize = 4 * 1024 * 1024;
static HISTORY_LOCK: Mutex<()> = Mutex::new(());

pub fn load_history(paths: &AppPaths) -> Vec<Dictation> {
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    read_history(paths).unwrap_or_else(|error| {
        eprintln!("typeaside: cannot read history: {error:#}");
        Vec::new()
    })
}

/// Fails instead of returning part of the file, because callers write the result back.
fn read_history(paths: &AppPaths) -> Result<Vec<Dictation>> {
    let file = match std::fs::File::open(&paths.history_file) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("cannot open history"),
    };
    let mut history = Vec::new();
    let mut changed = false;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        match serde_json::from_slice::<Dictation>(&line) {
            Ok(mut entry) => {
                changed |= truncate_entry(&mut entry);
                history.push(entry);
            }
            Err(_) => changed = true,
        }
        if history.len() % 100 == 0 {
            changed |= prune_history(&mut history, HistoryRetention::Forever, SystemTime::now());
        }
    }
    changed |= prune_history(&mut history, HistoryRetention::Forever, SystemTime::now());
    if changed && let Err(error) = write_history(paths, &history) {
        eprintln!("typeaside: cannot bound history: {error:#}");
    }
    Ok(history)
}

fn truncate_text(text: &mut String, bytes: usize) -> bool {
    if text.len() <= bytes {
        return false;
    }
    let mut end = bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

fn truncate_entry(entry: &mut Dictation) -> bool {
    let mut changed = truncate_text(&mut entry.cleaned, HISTORY_TEXT_BYTES / 2);
    changed |= truncate_text(&mut entry.raw, HISTORY_TEXT_BYTES - entry.cleaned.len());
    if let Some(app) = &mut entry.app_id {
        changed |= truncate_text(app, 1024);
    }
    changed
}

pub fn prune_history(
    history: &mut Vec<Dictation>,
    retention: HistoryRetention,
    now: SystemTime,
) -> bool {
    let days = match retention {
        HistoryRetention::Forever | HistoryRetention::Off => None,
        HistoryRetention::Month => Some(30),
        HistoryRetention::Week => Some(7),
    };
    let cutoff = days.and_then(|days| now.checked_sub(Duration::from_secs(days * 86400)));
    let before = history.len();
    history.retain(|entry| cutoff.is_none_or(|cutoff| entry.at >= cutoff));
    let mut changed = before != history.len();
    let mut sizes = Vec::with_capacity(history.len());
    for (index, entry) in history.iter_mut().enumerate() {
        changed |= truncate_entry(entry);
        sizes.push((
            entry.at,
            index,
            serde_json::to_vec(entry)
                .expect("serializable dictation")
                .len()
                + 1,
        ));
    }
    sizes.sort_by_key(|(at, _, _)| *at);
    let mut bytes: usize = sizes.iter().map(|(_, _, size)| size).sum();
    let mut count = sizes.len();
    let mut remove = vec![false; count];
    for (_, index, size) in sizes {
        if count <= HISTORY_ENTRIES && bytes <= HISTORY_BYTES {
            break;
        }
        remove[index] = true;
        bytes -= size;
        count -= 1;
        changed = true;
    }
    let mut index = 0;
    history.retain(|_| {
        let keep = !remove[index];
        index += 1;
        keep
    });
    changed
}

pub fn save_history(paths: &AppPaths, history: &[Dictation]) -> Result<()> {
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut history = history.to_vec();
    prune_history(&mut history, HistoryRetention::Forever, SystemTime::now());
    write_history(paths, &history)
}

pub fn delete_history(paths: &AppPaths, at: Option<SystemTime>) -> Result<()> {
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut history = read_history(paths)?;
    history.retain(|entry| at.is_some_and(|at| entry.at != at));
    write_history(paths, &history)
}

fn write_history(paths: &AppPaths, history: &[Dictation]) -> Result<()> {
    let temporary = paths.history_file.with_extension("jsonl.tmp");
    let mut bytes = Vec::new();
    for dictation in history {
        serde_json::to_writer(&mut bytes, dictation)?;
        bytes.push(b'\n');
    }
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(temporary, &paths.history_file).context("failed to save history")
}

fn failed_path(paths: &AppPaths, at: SystemTime) -> Result<PathBuf> {
    let stamp = at.duration_since(SystemTime::UNIX_EPOCH)?.as_nanos();
    Ok(paths.data_dir.join("failed").join(format!("{stamp}.wav")))
}

fn failed_recordings(paths: &AppPaths, retrying: Option<SystemTime>) -> Vec<FailedRecording> {
    let mut recordings = Vec::new();
    if let Ok(entries) = std::fs::read_dir(paths.data_dir.join("failed")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "tmp") {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if path.extension().is_none_or(|extension| extension != "wav") {
                continue;
            }
            let Some(stamp) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u64>().ok())
            else {
                let _ = std::fs::remove_file(&path);
                continue;
            };
            let Some(at) = SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(stamp)) else {
                continue;
            };
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            recordings.push(FailedRecording {
                at,
                audio_ms: (metadata.len().saturating_sub(44) / 32).min(u64::from(u32::MAX)) as u32,
                retrying: retrying == Some(at),
            });
        }
    }
    recordings.sort_by_key(|recording| recording.at);
    let sizes: Vec<_> = recordings
        .iter()
        .map(|recording| {
            failed_path(paths, recording.at)
                .ok()
                .and_then(|path| std::fs::metadata(path).ok())
                .map_or(0, |meta| meta.len())
        })
        .collect();
    let evict = failed_evictions(&sizes, 20, 200 * 1024 * 1024);
    for recording in &recordings[..evict] {
        if let Err(error) = discard_failed(paths, recording.at) {
            eprintln!("typeaside: cannot evict failed audio: {error:#}");
        }
    }
    recordings.drain(..evict);
    recordings.reverse();
    recordings
}

fn save_failed(paths: &AppPaths, audio: &[f32]) -> Result<()> {
    let path = failed_path(paths, SystemTime::now())?;
    std::fs::create_dir_all(paths.data_dir.join("failed"))?;
    let temporary = path.with_extension("wav.tmp");
    std::fs::write(&temporary, crate::transcribe::encode_wav(audio)?)?;
    std::fs::rename(temporary, path)?;
    failed_recordings(paths, None);
    Ok(())
}

fn idle_reload<T>(pending: &mut Option<T>, recording: bool, transcribing: bool) -> Option<T> {
    if recording || transcribing {
        None
    } else {
        pending.take()
    }
}

fn failed_evictions(sizes: &[u64], max_count: usize, max_bytes: u64) -> usize {
    let mut bytes: u64 = sizes.iter().sum();
    let mut evict = 0;
    while sizes.len() - evict > max_count || bytes > max_bytes {
        bytes -= sizes[evict];
        evict += 1;
    }
    evict
}

fn append_history(paths: &AppPaths, dictation: &Dictation) -> Result<()> {
    let _guard = HISTORY_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut history = read_history(paths)?;
    history.push(dictation.clone());
    prune_history(&mut history, HistoryRetention::Forever, SystemTime::now());
    write_history(paths, &history)
}

fn deliver_and_record(
    paths: &AppPaths,
    dictation: &Dictation,
    retention: HistoryRetention,
    events: &async_channel::Sender<Event>,
    deliver: impl FnOnce(),
) {
    deliver();
    if retention != HistoryRetention::Off
        && let Err(error) = append_history(paths, dictation)
    {
        eprintln!("typeaside: cannot save history: {error:#}");
        let _ = events.try_send(Event::Notice("Couldn't save transcript history".into()));
    }
}

fn spawn_dictation_hook(
    command: &str,
    dictation: &Dictation,
) -> std::io::Result<thread::JoinHandle<()>> {
    #[cfg(unix)]
    let mut process = ProcessCommand::new("sh");
    #[cfg(unix)]
    process.arg("-c");
    #[cfg(windows)]
    let mut process = ProcessCommand::new("cmd");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // TypeAside has no console, so cmd.exe would otherwise open a window of its own.
        process
            .arg("/C")
            .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0);
    }
    let mut child = process
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let input = serde_json::to_vec(dictation)?;
    thread::Builder::new()
        .name("typeaside-dictation-hook".into())
        .spawn(move || {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&input);
            }
            match child.wait() {
                Ok(status) if !status.success() => {
                    eprintln!("typeaside: dictation hook exited with {status}");
                }
                Err(error) => eprintln!("typeaside: dictation hook failed: {error}"),
                _ => {}
            }
        })
}

fn discard_failed(paths: &AppPaths, at: SystemTime) -> Result<()> {
    match std::fs::remove_file(failed_path(paths, at)?) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.context("cannot discard failed recording"),
    }
}

enum Message {
    Command(Command),
    Hotkey(u64, HotkeyEvent),
    Recorded(Recorded),
    Cleaning(u64),
    Finished(u64, Result<(Dictation, Delivery)>),
    Shutdown,
}

struct Recorded {
    captured_at: Instant,
    audio: Arc<[f32]>,
    context: (Mode, Option<FocusedApp>, String),
    names: Option<mpsc::Receiver<Vec<String>>>,
    caret: Option<(String, String)>,
    stream: Option<crate::local::Stream>,
    retrying: Option<SystemTime>,
}

#[derive(Default)]
struct PendingDictations {
    recordings: VecDeque<Recorded>,
    finished: Option<Message>,
}

impl PendingDictations {
    fn next(&mut self, busy: bool, recording: bool, held: bool) -> Option<Message> {
        if !recording && !held && self.finished.is_some() {
            self.finished.take()
        } else if !busy {
            self.recordings.pop_front().map(Message::Recorded)
        } else {
            None
        }
    }
}

fn phase(events: &async_channel::Sender<Event>, phase: Phase) {
    let _ = events.try_send(Event::Phase(phase));
}

fn report_error(events: &async_channel::Sender<Event>, error: impl std::fmt::Display) {
    phase(events, Phase::Error(error.to_string()));
    phase(events, Phase::Idle);
}

fn open_hotkeys(
    config: &AppConfig,
    tx: &mpsc::Sender<Message>,
    epoch: u64,
    events: &async_channel::Sender<Event>,
) -> Option<HotkeyService> {
    let tx = tx.clone();
    match HotkeyService::start(config, move |event| {
        let _ = tx.send(Message::Hotkey(epoch, event));
    }) {
        Ok(service) => Some(service),
        Err(error) => {
            phase(events, Phase::Error(error.to_string()));
            if config.sounds {
                crate::cues::play(crate::cues::Cue::Error);
            }
            None
        }
    }
}

fn run(
    mut config: AppConfig,
    paths: AppPaths,
    tx: mpsc::Sender<Message>,
    rx: mpsc::Receiver<Message>,
    events: async_channel::Sender<Event>,
) {
    phase(&events, Phase::Idle);
    crate::local::apply(&config);
    let _ = events.try_send(Event::Failed(failed_recordings(&paths, None)));
    let mut epoch = 0;
    let mut hotkeys = open_hotkeys(&config, &tx, epoch, &events);
    #[cfg(target_os = "linux")]
    if config.auto_learn {
        crate::learn::enable();
    }
    let mut recorder: Option<AudioRecorder> = None;
    let mut ready: Option<AudioRecorder> = None;
    let mut ready_check = Instant::now() - READY_CHECK;
    let mut ready_error = String::new();
    let mut release_tail: Option<ReleaseTail> = None;
    let mut cut_short = false;
    let mut stream = None;
    let mut generation = 0u64;
    let mut busy_cancel: Option<Arc<AtomicBool>> = None;
    let mut busy = None;
    let mut pending = PendingDictations::default();
    let mut busy_phase = Phase::Transcribing;
    let mut busy_captured_at = Instant::now();
    let mut busy_context = (Mode::Dictate, None, String::new());
    let mut pending_audio: Option<Arc<[f32]>> = None;
    let mut retrying = None;
    let mut pending_reload = None;
    let mut injector: Option<TextInjector> = None;
    let mut watch = None;
    let mut context = (Mode::Dictate, None, String::new());
    let mut screen_names = None;
    let mut cursor: Option<mpsc::Receiver<Option<(String, String)>>> = None;
    let mut around: Option<(String, String)> = None;
    let mut last_dictation = load_history(&paths)
        .into_iter()
        .rev()
        .find(|dictation| !dictation.cleaned.is_empty())
        .map(|dictation| dictation.cleaned);
    let mut last_paste: Option<(Option<FocusedApp>, Instant, char)> = None;
    let mut start_mode = Mode::Dictate;
    let mut restart = false;
    let mut held = None;
    let mut held_modes = Vec::new();
    let mut monitor: Option<(AudioRecorder, Option<Instant>)> = None;
    let mut effects = None;
    let mut meeting: Option<crate::meeting::Meeting> = None;
    let mut restoring = Vec::new();
    let mut reply_visible = false;
    let mut capture_open = false;
    let mut tick = Instant::now();
    loop {
        if events.is_closed() {
            break;
        }
        if recorder.is_none() && monitor.is_none() && ready_check.elapsed() >= READY_CHECK {
            ready_check = Instant::now();
            if ready
                .as_ref()
                .is_some_and(|r| r.error().is_some() || !r.matches_device(&config))
            {
                ready = None;
            }
            if config.keep_microphone_ready && ready.is_none() {
                match AudioRecorder::ready(&config) {
                    Ok(capture) => {
                        ready = Some(capture);
                        ready_error.clear();
                    }
                    Err(error) => {
                        let error = error.to_string();
                        if error != ready_error {
                            eprintln!("typeaside: microphone not kept ready: {error}");
                            ready_error = error;
                        }
                    }
                }
            }
        }
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        crate::hotkeys::set_cancelable(
            reply_visible || (capture_open && recorder.is_some()),
            recorder.is_some(),
        );
        restoring.retain(|thread: &thread::JoinHandle<()>| !thread.is_finished());
        if tick.elapsed() >= Duration::from_millis(33) {
            tick = Instant::now();
            if monitor
                .as_ref()
                .is_some_and(|(_, deadline)| deadline.is_some_and(|until| Instant::now() >= until))
            {
                monitor = None;
            }
            if let Some(capture) = recorder
                .as_ref()
                .or_else(|| monitor.as_ref().map(|(capture, _)| capture))
            {
                let _ = events.try_send(Event::Level(capture.current_level()));
                if (recorder.is_none() || !cut_short)
                    && let Some(error) = capture.error()
                {
                    eprintln!("typeaside: microphone stopped: {error}");
                    if recorder.is_some() && capture.sample_count() > 0 {
                        // End the recording here and transcribe what the microphone did capture.
                        let samples = capture.sample_count();
                        release_tail
                            .get_or_insert_with(|| ReleaseTail::new(Instant::now(), samples))
                            .deadline = Instant::now();
                        cut_short = true;
                        stop_effects(&mut effects, &mut restoring);
                    } else {
                        recorder = None;
                        release_tail = None;
                        stream = None;
                        monitor = None;
                        stop_effects(&mut effects, &mut restoring);
                        report_error(&events, error);
                        if config.sounds {
                            crate::cues::play(crate::cues::Cue::Error);
                        }
                    }
                }
            }
        }
        let message = if recorder.is_none() && std::mem::take(&mut restart) {
            Message::Command(Command::Start)
        } else if let Some(message) =
            pending.next(busy.is_some(), recorder.is_some(), !held_modes.is_empty())
        {
            message
        } else if let Some(next) =
            idle_reload(&mut pending_reload, recorder.is_some(), busy.is_some())
        {
            Message::Command(Command::Reload(next))
        } else if release_tail.as_ref().is_some_and(|tail| {
            tail.ready(Instant::now(), || {
                recorder.as_ref().is_some_and(AudioRecorder::is_quiet)
            })
        }) || (release_tail.is_none()
            && recorder.as_ref().is_some_and(AudioRecorder::limit_reached))
        {
            Message::Command(Command::Stop)
        } else {
            let received = if recorder.is_some() || monitor.is_some() {
                let mut timeout = Duration::from_millis(33).saturating_sub(tick.elapsed());
                if let Some(tail) = &release_tail {
                    timeout = timeout.min(tail.wait(Instant::now()));
                }
                rx.recv_timeout(timeout)
            } else if config.keep_microphone_ready {
                rx.recv_timeout(READY_CHECK.saturating_sub(ready_check.elapsed()))
            } else {
                rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
            };
            match received {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        let command = match message {
            Message::Shutdown => break,
            Message::Command(command) => {
                let command = match command {
                    Command::Toggle if recorder.is_some() && release_tail.is_none() => {
                        Command::Stop
                    }
                    Command::Toggle => Command::Start,
                    command => command,
                };
                if std::env::var("TYPEASIDE_TRACE").as_deref() == Ok("1")
                    && matches!(
                        command,
                        Command::Start | Command::Stop | Command::Cancel | Command::PasteLast
                    )
                {
                    eprintln!(
                        "typeaside engine: {command:?}, recording={}",
                        recorder.is_some()
                    );
                }
                if matches!(command, Command::Start) {
                    start_mode = Mode::Dictate;
                }
                command
            }
            // Setting a new shortcut must not trigger the ones it is made of.
            Message::Hotkey(_, event)
                if crate::hotkeys::shortcut_recording()
                    && recorder.is_none()
                    && !matches!(
                        event,
                        HotkeyEvent::Main(false)
                            | HotkeyEvent::Command(false)
                            | HotkeyEvent::Translate(false)
                    ) =>
            {
                continue;
            }
            Message::Hotkey(source, event) if source == epoch => match event {
                HotkeyEvent::PasteLast(true) => Command::PasteLast,
                HotkeyEvent::Meeting(true) => Command::Meeting,
                HotkeyEvent::Note(true) => {
                    if capture_open {
                        capture_open = false;
                        let _ = events.try_send(Event::CloseCapture);
                    } else {
                        capture_open = true;
                        #[cfg(target_os = "linux")]
                        let _ = events.try_send(Event::ShowCapture);
                        let focused = focused_app();
                        let selection = crate::text_injector::selected_text(
                            focused.as_ref().and_then(|app| app.id.as_deref()),
                        );
                        let app = focused.and_then(|app| app.name);
                        let _ = events.try_send(Event::Capture { selection, app });
                    }
                    continue;
                }
                HotkeyEvent::Cancel(true) => {
                    // Escape also reaches the focused app, where it leaves full screen or closes a
                    // menu, so it never discards a dictation there. The pill has a button for that.
                    if capture_open {
                        capture_open = false;
                        let _ = events.try_send(Event::CloseCapture);
                        Command::Cancel
                    } else if reply_visible {
                        Command::DismissReply
                    } else {
                        continue;
                    }
                }
                HotkeyEvent::Pause(true) => {
                    if let Some(capture) = &recorder
                        && release_tail.is_none()
                    {
                        let paused = capture.toggle_paused();
                        let _ = events.try_send(Event::Level(0.));
                        phase(
                            &events,
                            if paused {
                                Phase::Paused(context.0)
                            } else {
                                Phase::Listening(context.0)
                            },
                        );
                    }
                    continue;
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                HotkeyEvent::Interrupt
                    if release_tail.is_none()
                        && recorder
                            .as_ref()
                            .is_some_and(|capture| capture.sample_count() < SHORTCUT_SAMPLES) =>
                {
                    Command::Cancel
                }
                HotkeyEvent::Main(pressed)
                | HotkeyEvent::Command(pressed)
                | HotkeyEvent::Translate(pressed) => {
                    let mode = match event {
                        HotkeyEvent::Command(_) => Mode::Command,
                        HotkeyEvent::Translate(_) => Mode::Translate,
                        _ => Mode::Dictate,
                    };
                    if pressed {
                        if !held_modes.contains(&mode) {
                            held_modes.push(mode);
                        }
                    } else {
                        held_modes.retain(|held| *held != mode);
                    }
                    if !pressed && held == Some(mode) {
                        held = None;
                    }
                    if recorder.is_some() && release_tail.is_none() && context.0 != mode {
                        // A chord that extends the held shortcut, like Right Alt then Shift.
                        if pressed && held == Some(context.0) {
                            if mode != Mode::Dictate && context.2.is_empty() {
                                context.2 = crate::text_injector::primary_selection();
                            }
                            context.0 = mode;
                            held = Some(mode);
                            phase(
                                &events,
                                if recorder.as_ref().is_some_and(AudioRecorder::is_paused) {
                                    Phase::Paused(mode)
                                } else {
                                    Phase::Listening(mode)
                                },
                            );
                        }
                        continue;
                    }
                    if pressed {
                        held = Some(mode);
                        start_mode = mode;
                        match config.mode {
                            RecordingMode::Hold => Command::Start,
                            RecordingMode::Toggle
                                if recorder.is_some() && release_tail.is_none() =>
                            {
                                Command::Stop
                            }
                            RecordingMode::Toggle => Command::Start,
                        }
                    } else if config.mode == RecordingMode::Hold {
                        Command::Stop
                    } else {
                        continue;
                    }
                }
                _ => continue,
            },
            Message::Hotkey(_, _) => continue,
            Message::Recorded(recorded) => {
                let Recorded {
                    captured_at,
                    audio,
                    context,
                    names,
                    caret,
                    stream,
                    retrying: retry,
                } = recorded;
                busy_captured_at = captured_at;
                busy_context = context;
                around = caret;
                retrying = retry;
                pending_audio = Some(audio.clone());
                generation = generation.wrapping_add(1);
                let id = generation;
                busy = Some(id);
                busy_phase = Phase::Transcribing;
                if recorder.is_none() {
                    phase(&events, Phase::Transcribing);
                }
                let cancel = Arc::new(AtomicBool::new(false));
                busy_cancel = Some(cancel.clone());
                let pipeline_config = config.clone();
                let pipeline_tx = tx.clone();
                let (mode, app, selection) = busy_context.clone();
                let spawned = thread::Builder::new()
                    .name("typeaside-transcription".into())
                    .spawn(move || {
                        let tx = pipeline_tx;
                        let result = (|| -> Result<(Dictation, Delivery)> {
                            let started = Instant::now();
                            let names = names
                                .and_then(|names| names.try_recv().ok())
                                .unwrap_or_default();
                            let output = crate::pipeline::run_cancellable(
                                &pipeline_config,
                                &audio,
                                app.as_ref(),
                                mode,
                                &selection,
                                &names,
                                stream,
                                || {
                                    let _ = tx.send(Message::Cleaning(id));
                                },
                                cancel,
                            )?;
                            Ok((
                                Dictation {
                                    at: SystemTime::now(),
                                    raw: output.raw,
                                    cleaned: output.text,
                                    app_id: app.and_then(|app| app.id),
                                    audio_ms: (audio.len() as u64 / 16).min(u64::from(u32::MAX))
                                        as u32,
                                    latency_ms: started
                                        .elapsed()
                                        .as_millis()
                                        .min(u128::from(u32::MAX))
                                        as u32,
                                    mode,
                                },
                                output.delivery,
                            ))
                        })();
                        let _ = tx.send(Message::Finished(id, result));
                    });
                if let Err(error) = spawned {
                    let _ = tx.send(Message::Finished(id, Err(error.into())));
                }
                continue;
            }
            Message::Cleaning(id) => {
                if busy == Some(id) {
                    busy_phase = Phase::Cleaning;
                    if recorder.is_none() {
                        phase(&events, busy_phase.clone());
                    }
                }
                continue;
            }
            Message::Finished(id, result) => {
                if busy != Some(id) {
                    continue;
                }
                if recorder.is_some() || !held_modes.is_empty() {
                    pending.finished = Some(Message::Finished(id, result));
                    continue;
                }
                busy = None;
                busy_cancel = None;
                let audio = pending_audio.take();
                match result {
                    Ok((dictation, delivery))
                        if dictation.cleaned.is_empty() && delivery != Delivery::Submit =>
                    {
                        if let Some(at) = retrying {
                            if let Err(error) = discard_failed(&paths, at) {
                                report_error(&events, error);
                            }
                            let _ = events.try_send(Event::Failed(failed_recordings(&paths, None)));
                        }
                    }
                    Ok((dictation, delivery)) => {
                        last_dictation = Some(dictation.cleaned.clone());
                        deliver_and_record(
                            &paths,
                            &dictation,
                            config.history_retention,
                            &events,
                            || {
                                let _ = events.try_send(Event::Done(dictation.clone()));
                                if dictation.mode == Mode::File {
                                    match crate::text_injector::set_clipboard(&dictation.cleaned) {
                                        Ok(()) => {
                                            let _ = events
                                                .try_send(Event::Copied(dictation.cleaned.clone()));
                                        }
                                        Err(error) => report_error(&events, error),
                                    }
                                } else if capture_open
                                    && dictation.mode == Mode::Dictate
                                    && retrying.is_none()
                                {
                                    let _ = events
                                        .try_send(Event::CaptureText(dictation.cleaned.clone()));
                                } else if let Some(at) = retrying {
                                    match crate::text_injector::set_clipboard(&dictation.cleaned) {
                                        Ok(()) => {
                                            let _ = events
                                                .try_send(Event::Copied(dictation.cleaned.clone()));
                                            if let Err(error) = discard_failed(&paths, at) {
                                                report_error(&events, error);
                                            }
                                        }
                                        Err(error) => report_error(&events, error),
                                    }
                                    let _ = events
                                        .try_send(Event::Failed(failed_recordings(&paths, None)));
                                } else if delivery == Delivery::Reply
                                    || (delivery == Delivery::Open && !busy_context.2.is_empty())
                                {
                                    reply_visible = true;
                                    let _ = events.try_send(Event::Reply {
                                        prompt: dictation.raw.clone(),
                                        text: dictation.cleaned.clone(),
                                        open: delivery == Delivery::Open,
                                    });
                                } else if delivery == Delivery::Open {
                                    let _ = events.try_send(Event::Open(dictation.cleaned.clone()));
                                } else {
                                    let last = last_paste
                                        .take()
                                        .filter(|(app, ..)| *app == busy_context.1)
                                        .filter(|_| !crate::hotkeys::key_since_paste());
                                    let (before, after) = match around.take() {
                                        Some((before, after)) => {
                                            // An older queued dictation may have pasted since this caret snapshot.
                                            let before = last
                                                .filter(|(_, at, _)| *at > busy_captured_at)
                                                .map(|(.., last)| last)
                                                .or_else(|| before.chars().last());
                                            (before, after.chars().next())
                                        }
                                        // Without caret access, assume the caret still follows the last paste.
                                        None => (
                                            last.filter(|(_, at, _)| {
                                                at.elapsed() < Duration::from_secs(300)
                                            })
                                            .map(|(.., last)| last),
                                            None,
                                        ),
                                    };
                                    let text = spaced(&dictation.cleaned, before, after);
                                    let submit = config.auto_submit || delivery == Delivery::Submit;
                                    crate::hotkeys::set_key_since_paste(false);
                                    let delivered = deliver(
                                        &mut injector,
                                        &mut watch,
                                        &text,
                                        dictation.app_id.as_deref(),
                                        &config,
                                        submit,
                                        &events,
                                    );
                                    last_paste = if delivered && !submit {
                                        text.chars().last().map(|last| {
                                            (busy_context.1.clone(), Instant::now(), last)
                                        })
                                    } else {
                                        None
                                    };
                                }
                            },
                        );
                        if std::mem::take(&mut cut_short) {
                            let _ = events.try_send(Event::Notice(
                                "Microphone stopped. Some speech is missing.".into(),
                            ));
                        }
                        if let Some(command) = &config.on_dictation
                            && let Err(error) = spawn_dictation_hook(command, &dictation)
                        {
                            eprintln!("typeaside: cannot run dictation hook: {error}");
                        }
                    }
                    Err(error) => {
                        if retrying.is_none()
                            && busy_context.0 == Mode::Dictate
                            && let Some(audio) = audio
                            && let Err(error) = save_failed(&paths, &audio)
                        {
                            eprintln!("typeaside: cannot save failed recording: {error:#}");
                        }
                        let _ = events.try_send(Event::Failed(failed_recordings(&paths, None)));
                        report_error(&events, error);
                        if config.sounds {
                            crate::cues::play(crate::cues::Cue::Error);
                        }
                        continue;
                    }
                }
                phase(&events, Phase::Idle);
                continue;
            }
        };
        match command {
            Command::Start if let Some(tail) = &mut release_tail => {
                tail.deadline = Instant::now();
                restart = true;
            }
            Command::Start if recorder.is_none() => {
                reply_visible = false;
                let _ = events.try_send(Event::DismissReply);
                watch = None;
                if let Some(error) = crate::pipeline::unavailable(&config, start_mode) {
                    report_error(&events, error);
                    continue;
                }
                monitor = None;
                stream = match config.transcription {
                    crate::config::SpeechSource::Local => crate::local::Stream::start(&config),
                    crate::config::SpeechSource::OwnKey | crate::config::SpeechSource::Wispr => {
                        None
                    }
                };
                let capture = ready
                    .take()
                    .filter(|capture| capture.error().is_none())
                    .and_then(|capture| {
                        capture
                            .begin(stream.as_ref().map(|stream| stream.audio()))
                            .ok()
                            .map(|()| capture)
                    })
                    .map(Ok)
                    .unwrap_or_else(|| match &stream {
                        Some(stream) => AudioRecorder::start_streaming(&config, stream.audio()),
                        None => AudioRecorder::start(&config),
                    });
                screen_names = None;
                if config.screen_context && start_mode == Mode::Dictate {
                    let (names_tx, names_rx) = std::sync::mpsc::sync_channel(1);
                    if thread::Builder::new()
                        .name("typeaside-screen-context".into())
                        .spawn(move || {
                            let _ = names_tx.send(crate::context::names());
                        })
                        .is_ok()
                    {
                        screen_names = Some(names_rx);
                    }
                }
                let (cursor_tx, cursor_rx) = mpsc::sync_channel(1);
                cursor = thread::Builder::new()
                    .name("typeaside-cursor".into())
                    .spawn(move || {
                        let _ = cursor_tx.send(crate::learn::cursor());
                    })
                    .is_ok()
                    .then_some(cursor_rx);
                match capture {
                    Ok(capture) => {
                        recorder = Some(capture);
                        cut_short = false;
                        let app = focused_app();
                        let selection = if start_mode != Mode::Dictate {
                            crate::text_injector::primary_selection()
                        } else {
                            String::new()
                        };
                        crate::local::prewarm(&config);
                        if start_mode == Mode::Dictate {
                            crate::local::prewarm_cleanup(
                                &config,
                                app.as_ref().and_then(|app| app.id.as_deref()),
                            );
                        }
                        context = (start_mode, app, selection);
                        crate::http::prewarm(&config);
                        // A meeting is audible to everyone on the call, so dictating during one
                        // must not pause, duck or chime.
                        let quiet = meeting
                            .as_ref()
                            .is_some_and(crate::meeting::Meeting::active);
                        effects = crate::media::ListeningEffects::start(
                            config.sounds && !quiet,
                            if quiet {
                                crate::config::MediaControl::Off
                            } else {
                                config.media_control
                            },
                        );
                        phase(&events, Phase::Listening(start_mode));
                    }
                    Err(error) => {
                        stream = None;
                        report_error(&events, error);
                        if config.sounds {
                            crate::cues::play(crate::cues::Cue::Error);
                        }
                    }
                }
            }
            Command::DiscardFailed(at) if busy.is_none() => {
                if let Err(error) = discard_failed(&paths, at) {
                    report_error(&events, error);
                }
                let _ = events.try_send(Event::Failed(failed_recordings(&paths, None)));
            }
            Command::TranscribeFile(path) if busy.is_none() && recorder.is_none() => {
                monitor = None;
                watch = None;
                retrying = None;
                busy_context = (Mode::File, None, String::new());
                busy_phase = Phase::Transcribing;
                generation = generation.wrapping_add(1);
                let id = generation;
                busy = Some(id);
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let _ = events.try_send(Event::FileStarted(name.clone()));
                phase(&events, Phase::Transcribing);
                let config = config.clone();
                let worker_tx = tx.clone();
                let spawned = thread::Builder::new()
                    .name("typeaside-file-transcription".into())
                    .spawn(move || {
                        let started = Instant::now();
                        let result =
                            crate::transcribe::transcribe_file(&config, &path).and_then(|raw| {
                                anyhow::ensure!(!raw.is_empty(), "No speech found");
                                Ok((
                                    Dictation {
                                        at: SystemTime::now(),
                                        cleaned: raw.clone(),
                                        raw,
                                        app_id: Some(name),
                                        audio_ms: 0,
                                        latency_ms: started
                                            .elapsed()
                                            .as_millis()
                                            .min(u128::from(u32::MAX))
                                            as u32,
                                        mode: Mode::File,
                                    },
                                    Delivery::Insert,
                                ))
                            });
                        let _ = worker_tx.send(Message::Finished(id, result));
                    });
                if let Err(error) = spawned {
                    let _ = tx.send(Message::Finished(id, Err(error.into())));
                }
            }
            Command::Stop | Command::RetryFailed(_)
                if matches!(command, Command::Stop)
                    || (busy.is_none() && pending.recordings.is_empty()) =>
            {
                if recorder.is_some() && matches!(command, Command::RetryFailed(_)) {
                    continue;
                }
                let recording_retry = match command {
                    Command::RetryFailed(at) => Some(at),
                    _ => None,
                };
                let audio = if let Some(at) = recording_retry {
                    watch = None;
                    let loaded = failed_path(&paths, at)
                        .and_then(|path| Ok(std::fs::read(path)?))
                        .context("cannot read failed recording")
                        .and_then(|wav| crate::transcribe::decode_wav(&wav));
                    match loaded {
                        Ok(audio) => {
                            context = (Mode::Dictate, None, String::new());
                            let _ = events.try_send(Event::Failed(failed_recordings(
                                &paths,
                                recording_retry,
                            )));
                            audio
                        }
                        Err(error) => {
                            report_error(&events, error);
                            let _ = events.try_send(Event::Failed(failed_recordings(&paths, None)));
                            if config.sounds {
                                crate::cues::play(crate::cues::Cue::Error);
                            }
                            continue;
                        }
                    }
                } else {
                    let Some(capture) = recorder.as_ref() else {
                        continue;
                    };
                    if let Some(tail) = &release_tail {
                        if !tail.ready(Instant::now(), || capture.is_quiet()) {
                            continue;
                        }
                    } else {
                        release_tail =
                            Some(ReleaseTail::new(Instant::now(), capture.sample_count()));
                        stop_effects(&mut effects, &mut restoring);
                        phase(&events, Phase::Transcribing);
                        continue;
                    }
                    let held_samples = release_tail.take().unwrap().samples;
                    let capture = recorder.take().unwrap();
                    let preroll = capture.preroll_samples();
                    let audio = match capture.stop(config.keep_microphone_ready) {
                        Ok((audio, next)) => {
                            ready = next;
                            audio
                        }
                        Err(error) => {
                            stream = None;
                            report_error(&events, error);
                            if config.sounds {
                                crate::cues::play(crate::cues::Cue::Error);
                            }
                            continue;
                        }
                    };
                    let held_audio = held_audio(&audio, preroll, held_samples);
                    if std::env::var_os("TYPEASIDE_TRACE").is_some_and(|value| value == "1") {
                        eprintln!(
                            "typeaside: pre-roll samples={preroll} release samples={held_samples} stopped samples={} tail samples={} gate samples={}",
                            audio.len(),
                            audio.len().saturating_sub(preroll + held_samples),
                            held_audio.len()
                        );
                    }
                    let tap = crate::transcribe::is_tap(held_audio);
                    let silent = tap || !crate::transcribe::has_speech(held_audio);
                    if silent && context.0 == Mode::Translate && !context.2.trim().is_empty() {
                        // Tapping Translate over a selection translates it in place.
                        stream = None;
                        Vec::new()
                    } else if tap {
                        stream = None;
                        phase(&events, busy.map_or(Phase::Idle, |_| busy_phase.clone()));
                        continue;
                    } else if silent && config.transcription != crate::config::SpeechSource::Local {
                        // The local worker's VAD hears quiet speech this energy gate rejects.
                        stream = None;
                        report_error(&events, "No speech detected");
                        if config.sounds {
                            crate::cues::play(crate::cues::Cue::Error);
                        }
                        continue;
                    } else {
                        audio
                    }
                };
                if let Some(stream) = &mut stream {
                    stream.release();
                }
                pending.recordings.push_back(Recorded {
                    captured_at: Instant::now(),
                    audio: audio.into(),
                    context: context.clone(),
                    names: if recording_retry.is_some() {
                        None
                    } else {
                        screen_names.take()
                    },
                    caret: cursor.take().and_then(|rx| rx.try_recv().ok()).flatten(),
                    stream: stream.take(),
                    retrying: recording_retry,
                });
                phase(&events, Phase::Transcribing);
            }
            Command::Cancel => {
                if reply_visible {
                    reply_visible = false;
                    let _ = events.try_send(Event::DismissReply);
                }
                let recording = recorder.take().is_some();
                ready_check = Instant::now() - READY_CHECK;
                release_tail = None;
                stream = None;
                monitor = None;
                stop_effects(&mut effects, &mut restoring);
                if !recording {
                    if let Some(cancel) = busy_cancel.take() {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    busy = None;
                    pending_audio = None;
                    pending = PendingDictations::default();
                }
                let _ = events.try_send(Event::Failed(failed_recordings(&paths, None)));
                phase(&events, Phase::Idle);
            }
            Command::Learn(words) => {
                for word in words {
                    config.add_word(word);
                }
            }
            Command::Unlearn(words) => {
                for word in words {
                    config.remove_word(&word);
                }
            }
            Command::Reload(next) => {
                if recorder.is_some() || busy.is_some() {
                    pending_reload = Some(next);
                    continue;
                }
                if next.history_retention != config.history_retention {
                    let mut history = load_history(&paths);
                    if prune_history(&mut history, next.history_retention, SystemTime::now())
                        && let Err(error) = save_history(&paths, &history)
                    {
                        report_error(&events, error);
                    }
                }
                monitor = None;
                ready = None;
                ready_check = Instant::now() - READY_CHECK;
                drop(hotkeys.take());
                epoch = epoch.wrapping_add(1);
                held = None;
                held_modes.clear();
                config = *next;
                crate::local::apply(&config);
                if !config.auto_learn {
                    watch = None;
                }
                #[cfg(target_os = "linux")]
                if config.auto_learn {
                    crate::learn::enable();
                }
                phase(&events, Phase::Idle);
                hotkeys = open_hotkeys(&config, &tx, epoch, &events);
            }
            Command::CloseCapture => {
                capture_open = false;
            }
            Command::DismissReply => {
                reply_visible = false;
                let _ = events.try_send(Event::DismissReply);
            }
            Command::PasteLast => {
                if let Some(text) = &last_dictation {
                    deliver(
                        &mut injector,
                        &mut watch,
                        text,
                        focused_app().and_then(|app| app.id).as_deref(),
                        &config,
                        config.auto_submit,
                        &events,
                    );
                }
            }
            Command::Insert(text) => {
                deliver(
                    &mut injector,
                    &mut watch,
                    &text,
                    focused_app().and_then(|app| app.id).as_deref(),
                    &config,
                    config.auto_submit,
                    &events,
                );
            }
            Command::MicTest(false) => {
                monitor = None;
            }
            Command::Meeting => match meeting.as_mut() {
                Some(running) if running.active() => running.stop(),
                Some(saving) if !saving.finished() => {}
                _ => match crate::meeting::Meeting::start(&config, &paths, events.clone()) {
                    Ok(started) => meeting = Some(started),
                    Err(error) => report_error(&events, error),
                },
            },
            Command::PauseMeeting => {
                if let Some(running) = meeting.as_ref().filter(|running| running.active()) {
                    running.toggle_pause();
                }
            }
            Command::MicTest(true) | Command::MicPreview if recorder.is_none() => {
                ready = None;
                match AudioRecorder::monitor(&config) {
                    Ok(capture) => {
                        monitor = Some((
                            capture,
                            matches!(command, Command::MicTest(true))
                                .then(|| Instant::now() + Duration::from_secs(10)),
                        ))
                    }
                    Err(error) => {
                        report_error(&events, error);
                        if config.sounds {
                            crate::cues::play(crate::cues::Cue::Error);
                        }
                    }
                }
            }
            Command::Start
            | Command::Toggle
            | Command::Stop
            | Command::RetryFailed(_)
            | Command::TranscribeFile(_)
            | Command::DiscardFailed(_)
            | Command::MicTest(true)
            | Command::MicPreview => {}
        }
        if recorder.is_none() && busy.is_some() {
            phase(&events, busy_phase.clone());
        }
    }
    drop(recorder);
    drop(monitor);
    if let Some(mut meeting) = meeting {
        meeting.stop();
    }
    stop_effects(&mut effects, &mut restoring);
    for thread in restoring {
        let _ = thread.join();
    }
}

fn stop_effects(
    effects: &mut Option<crate::media::ListeningEffects>,
    restoring: &mut Vec<thread::JoinHandle<()>>,
) {
    if let Some(effects) = effects.take() {
        restoring.push(effects.finish());
    }
}

/// Consecutive dictations would otherwise run together ("first.Second").
fn spaced(text: &str, before: Option<char>, after: Option<char>) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lead = before.is_some_and(|c| !c.is_whitespace() && !"([{“‘/@#".contains(c))
        && text.starts_with(char::is_alphanumeric);
    let trail = after.is_some_and(char::is_alphanumeric) && !text.ends_with(char::is_whitespace);
    format!(
        "{}{text}{}",
        if lead { " " } else { "" },
        if trail { " " } else { "" }
    )
}

fn deliver(
    injector: &mut Option<TextInjector>,
    watch: &mut Option<crate::learn::Watch>,
    text: &str,
    app_id: Option<&str>,
    config: &AppConfig,
    submit: bool,
    events: &async_channel::Sender<Event>,
) -> bool {
    use crate::text_injector::{Delivery, deliver_text};
    *watch = None;
    // Unknown focus on either side is not evidence the window changed.
    if let (Some(started), Some(now)) = (app_id, focused_app().and_then(|app| app.id))
        && started != now
    {
        return match crate::text_injector::set_clipboard(text) {
            Ok(()) => {
                let _ = events.try_send(Event::Copied(text.to_owned()));
                false
            }
            Err(error) => {
                report_error(events, format!("Couldn't copy transcript: {error}"));
                false
            }
        };
    }
    // Auto-submit sends the text before anyone can edit it.
    let pending = (config.auto_learn && !submit)
        .then(|| crate::learn::watch(text.to_owned(), events.clone()))
        .flatten();
    match deliver_text(injector, text, app_id, submit) {
        Ok(Delivery::Pasted) => {
            *watch = pending;
            true
        }
        Ok(Delivery::Copied) => {
            let _ = events.try_send(Event::Copied(text.to_owned()));
            false
        }
        Err(error) => {
            eprintln!("typeaside: delivery failed: {error:#}");
            report_error(
                events,
                if config.history_retention == HistoryRetention::Off {
                    "Couldn't paste. History is off."
                } else {
                    "Couldn't paste. Check Home for the transcript."
                },
            );
            if config.sounds {
                crate::cues::play(crate::cues::Cue::Error);
            }
            false
        }
    }
}

#[cfg(test)]
mod queue_tests {
    #[test]
    fn gates_exclude_preroll_and_release_tail() {
        let mut audio = vec![0.8; 7200];
        audio.extend(vec![0.; 1600]);
        audio.extend(vec![0.8; 3200]);
        let held = super::held_audio(&audio, 7200, 1600);
        assert_eq!(held.len(), 1600);
        assert!(crate::transcribe::is_tap(held));
        assert!(!crate::transcribe::has_speech(held));
        assert!(super::held_audio(&audio[..100], 7200, 1600).is_empty());
    }

    #[test]
    fn release_tail_keeps_gates_on_held_samples() {
        let now = std::time::Instant::now();
        let tail = super::ReleaseTail::new(now, 1600);
        let after = |ms, quiet| tail.ready(now + Duration::from_millis(ms), || quiet);
        assert!(!after(199, false) && after(200, false));
        assert!(!after(79, true) && after(80, true));
        let mut audio = vec![0.0; tail.samples];
        audio.extend(vec![0.1; 3200]);
        assert_eq!(audio.len() - tail.samples, 3200);
        assert!(!crate::transcribe::is_tap(&audio));
        assert!(crate::transcribe::is_tap(&audio[..tail.samples]));
        assert!(crate::transcribe::has_speech(&audio));
        assert!(!crate::transcribe::has_speech(&audio[..tail.samples]));
        let speech = vec![0.0035; 4000];
        let mut with_tail = speech.clone();
        with_tail.extend(vec![0.0; 3200]);
        assert!(crate::transcribe::has_speech(&speech));
        assert!(!crate::transcribe::has_speech(&with_tail));
    }

    use super::*;

    fn recorded(sample: f32) -> Recorded {
        Recorded {
            captured_at: Instant::now(),
            audio: vec![sample].into(),
            context: (Mode::Dictate, None, String::new()),
            names: None,
            caret: None,
            stream: None,
            retrying: None,
        }
    }

    #[test]
    fn delivers_after_release_before_processing_queued_recordings() {
        let mut pending = PendingDictations::default();
        pending.recordings.push_back(recorded(1.));
        pending.recordings.push_back(recorded(2.));
        pending.finished = Some(Message::Finished(7, Err(anyhow::anyhow!("test result"))));
        assert!(pending.next(true, true, true).is_none());
        assert!(pending.next(true, false, true).is_none());
        assert!(pending.next(true, true, false).is_none());
        assert!(matches!(
            pending.next(true, false, false),
            Some(Message::Finished(7, _))
        ));
        for sample in [1., 2.] {
            let Some(Message::Recorded(recorded)) = pending.next(false, false, false) else {
                panic!("queued recording missing");
            };
            assert_eq!(recorded.audio.as_ref(), &[sample]);
            assert!(pending.next(true, false, false).is_none());
        }
        assert!(pending.next(false, false, false).is_none());
    }
}

#[cfg(test)]
#[path = "history_tests.rs"]
mod history_tests;
