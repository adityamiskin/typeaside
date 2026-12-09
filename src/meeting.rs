//! Records the mic and, where the OS allows it, the computer's audio, cutting each at pauses
//! and transcribing as it goes, so a long meeting ends with a ready Markdown transcript.

use crate::{
    audio::AudioRecorder,
    config::{AppConfig, SpeechSource},
    engine::{Event, MeetingStatus},
    paths::AppPaths,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Local};
use std::{
    fmt::Write as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

const RATE: usize = 16_000;
const WINDOW: usize = RATE / 10;
const PAUSE_WINDOWS: usize = 7;
const LONGEST_SEGMENT: usize = RATE * 30;
const LONGEST_MEETING: Duration = Duration::from_secs(3 * 60 * 60);

pub struct Meeting {
    stopped: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    started: SystemTime,
    events: async_channel::Sender<Event>,
    thread: JoinHandle<()>,
}

impl Meeting {
    pub fn start(
        config: &AppConfig,
        paths: &AppPaths,
        events: async_channel::Sender<Event>,
    ) -> Result<Self> {
        let started = Local::now();
        let path = transcript_path(paths, started)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let (stopping, pausing, sender) = (stopped.clone(), paused.clone(), events.clone());
        let config = config.clone();
        let (opened, ready) = mpsc::sync_channel(1);
        // cpal streams are not Send, so captures are opened on the thread that owns them.
        let thread = thread::Builder::new()
            .name("typeaside-meeting".into())
            .spawn(move || {
                let tracks = match open_tracks(&config) {
                    Ok(tracks) => tracks,
                    Err(error) => {
                        let _ = opened.send(Err(error));
                        return;
                    }
                };
                let transcript = Transcript {
                    path,
                    started,
                    others: tracks.len() > 1,
                    lines: Vec::new(),
                };
                let _ = opened.send(Ok(()));
                let _ = sender.try_send(Event::Meeting(Some(MeetingStatus {
                    started: started.into(),
                    paused: false,
                })));
                record(config, tracks, transcript, &stopping, &pausing, sender);
            })?;
        ready.recv().context("Meeting recorder stopped")??;
        Ok(Self {
            stopped,
            paused,
            started: started.into(),
            events,
            thread,
        })
    }

    pub fn toggle_pause(&self) {
        let paused = !self.paused.fetch_xor(true, Ordering::AcqRel);
        let _ = self.events.try_send(Event::Meeting(Some(MeetingStatus {
            started: self.started,
            paused,
        })));
        self.thread.thread().unpark();
    }

    pub fn active(&self) -> bool {
        !self.stopped.load(Ordering::Acquire) && !self.thread.is_finished()
    }

    /// Returns at once; the last segments are transcribed and saved in the background.
    pub fn stop(self) {
        self.stopped.store(true, Ordering::Release);
        self.thread.thread().unpark();
    }
}

struct Segment {
    speaker: &'static str,
    at: usize,
    audio: Vec<f32>,
}

enum Item {
    Speech(Segment),
    Paused { at: usize, until: usize },
}

struct Track {
    speaker: &'static str,
    capture: Capture,
    pending: Vec<f32>,
    start: usize,
}

impl Track {
    fn new(speaker: &'static str, capture: Capture) -> Self {
        Self {
            speaker,
            capture,
            pending: Vec::new(),
            start: 0,
        }
    }

    fn take(&mut self, end: usize) -> Option<Segment> {
        let audio: Vec<f32> = self.pending.drain(..end).collect();
        let start = self.start;
        self.start += end;
        segment(self.speaker, start, audio)
    }

    /// Drops what was captured while paused, keeping later timestamps on the meeting's clock.
    fn skip(&mut self) -> Result<()> {
        let audio = self.capture.drain()?;
        self.start += self.pending.len() + audio.len();
        self.pending.clear();
        Ok(())
    }
}

/// Skips silence and stamps the segment where its speech begins, not where the pause before it did.
fn segment(speaker: &'static str, start: usize, audio: Vec<f32>) -> Option<Segment> {
    if !crate::transcribe::has_speech(&audio) {
        return None;
    }
    let levels = levels(&audio);
    let peak = levels.iter().copied().fold(0., f32::max);
    let lead = levels.iter().position(|level| *level >= peak * 0.25)?;
    Some(Segment {
        speaker,
        at: start + lead * WINDOW,
        audio,
    })
}

enum Capture {
    Device(AudioRecorder),
    #[cfg(target_os = "linux")]
    Monitor(Monitor),
}

impl Capture {
    fn drain(&mut self) -> Result<Vec<f32>> {
        match self {
            Self::Device(recorder) => match recorder.take_error() {
                Some(error) => anyhow::bail!(error),
                None => Ok(recorder.drain()),
            },
            #[cfg(target_os = "linux")]
            Self::Monitor(monitor) => monitor.drain(),
        }
    }
}

fn open_tracks(config: &AppConfig) -> Result<Vec<Track>> {
    let mut tracks = vec![Track::new(
        "You",
        Capture::Device(AudioRecorder::start(config)?),
    )];
    match system_audio() {
        Ok(capture) => tracks.push(Track::new("Others", capture)),
        Err(error) => eprintln!("typeaside: meeting records the mic only: {error:#}"),
    }
    Ok(tracks)
}

#[cfg(target_os = "linux")]
fn system_audio() -> Result<Capture> {
    Monitor::start().map(Capture::Monitor)
}

#[cfg(target_os = "windows")]
fn system_audio() -> Result<Capture> {
    AudioRecorder::system_audio().map(Capture::Device)
}

#[cfg(target_os = "macos")]
fn system_audio() -> Result<Capture> {
    anyhow::bail!("computer audio is not supported on macOS yet")
}

/// The default output's PulseAudio monitor, which PipeWire also provides.
#[cfg(target_os = "linux")]
struct Monitor {
    child: std::process::Child,
    samples: Arc<std::sync::Mutex<Vec<f32>>>,
}

#[cfg(target_os = "linux")]
impl Monitor {
    fn start() -> Result<Self> {
        use std::io::Read;
        let mut child = std::process::Command::new("parec")
            .args([
                "--device=@DEFAULT_MONITOR@",
                "--format=float32le",
                "--rate=16000",
                "--channels=1",
                "--raw",
                "--latency-msec=200",
                "--client-name=TypeAside",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .context("parec is not installed")?;
        let mut stdout = child.stdout.take().context("parec has no output")?;
        let samples = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = samples.clone();
        thread::Builder::new()
            .name("typeaside-meeting-monitor".into())
            .spawn(move || {
                let mut bytes = vec![0; 16 * 1024];
                let mut carry = Vec::new();
                while let Ok(read) = stdout.read(&mut bytes) {
                    if read == 0 {
                        break;
                    }
                    carry.extend_from_slice(&bytes[..read]);
                    let (frames, _) = carry.as_chunks::<4>();
                    let whole = frames.len() * 4;
                    if let Ok(mut samples) = writer.lock() {
                        samples.extend(frames.iter().map(|frame| f32::from_le_bytes(*frame)));
                    }
                    carry.drain(..whole);
                }
            })?;
        Ok(Self { child, samples })
    }

    fn drain(&mut self) -> Result<Vec<f32>> {
        if let Some(status) = self.child.try_wait()? {
            anyhow::bail!("computer audio capture stopped ({status})");
        }
        let mut samples = self
            .samples
            .lock()
            .map_err(|_| anyhow::anyhow!("computer audio buffer poisoned"))?;
        Ok(std::mem::take(&mut *samples))
    }
}

#[cfg(target_os = "linux")]
impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn record(
    config: AppConfig,
    mut tracks: Vec<Track>,
    transcript: Transcript,
    stopped: &AtomicBool,
    paused: &AtomicBool,
    events: async_channel::Sender<Event>,
) {
    let started = Instant::now();
    let now = || (started.elapsed().as_secs_f64() * RATE as f64) as usize;
    let (segments, queue) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("typeaside-meeting-transcribe".into())
        .spawn(move || transcribe_all(&config, queue, transcript, events));
    let send = |segment: Option<Segment>| {
        if let Some(segment) = segment {
            let _ = segments.send(Item::Speech(segment));
        }
    };
    let drain = |track: &mut Track| match track.capture.drain() {
        Ok(audio) => {
            track.pending.extend(audio);
            while let Some(end) = segment_end(&track.pending) {
                send(track.take(end));
            }
            true
        }
        Err(error) => {
            eprintln!("typeaside: meeting lost {}: {error:#}", track.speaker);
            send(track.take(track.pending.len()));
            false
        }
    };
    let flush = |track: &mut Track| {
        let open = drain(track);
        if open {
            send(track.take(track.pending.len()));
        }
        open
    };
    let mut paused_at = None;
    while !stopped.load(Ordering::Acquire)
        && started.elapsed() < LONGEST_MEETING
        && !tracks.is_empty()
    {
        thread::park_timeout(Duration::from_millis(250));
        match (paused_at, paused.load(Ordering::Acquire)) {
            (None, true) => {
                tracks.retain_mut(&flush);
                paused_at = Some(now());
            }
            (Some(at), false) => {
                let _ = segments.send(Item::Paused { at, until: now() });
                paused_at = None;
            }
            (Some(_), true) => tracks.retain_mut(|track| track.skip().is_ok()),
            (None, false) => tracks.retain_mut(&drain),
        }
    }
    match paused_at {
        Some(at) => {
            let _ = segments.send(Item::Paused { at, until: now() });
        }
        None => tracks.retain_mut(&flush),
    }
    drop(tracks);
    drop(segments);
    if let Ok(worker) = worker {
        let _ = worker.join();
    }
}

fn transcribe_all(
    config: &AppConfig,
    queue: mpsc::Receiver<Item>,
    mut transcript: Transcript,
    events: async_channel::Sender<Event>,
) {
    for item in queue {
        let segment = match item {
            Item::Speech(segment) => segment,
            Item::Paused { at, until } => {
                transcript.lines.push(Line {
                    at,
                    speaker: None,
                    text: format!("Paused for {} min", (until - at).div_ceil(RATE * 60)),
                });
                continue;
            }
        };
        let text = transcribe(config, &segment.audio).or_else(|_| {
            thread::sleep(Duration::from_secs(2));
            transcribe(config, &segment.audio)
        });
        let text = match text {
            Ok(text) if text.is_empty() => continue,
            Ok(text) => text,
            Err(error) => format!("(Could not transcribe this part: {error})"),
        };
        transcript.lines.push(Line {
            at: segment.at,
            speaker: Some(segment.speaker),
            text,
        });
        if let Err(error) = transcript.write(None) {
            eprintln!("typeaside: could not save meeting transcript: {error:#}");
        }
    }
    let ended = Local::now();
    if let Err(error) = transcript.write(Some(ended)) {
        let _ = events.try_send(Event::Notice(format!(
            "Could not save meeting transcript: {error}"
        )));
    } else {
        let _ = events.try_send(Event::MeetingSaved {
            path: transcript.path.clone(),
            note: transcript.note(ended),
        });
    }
    let _ = events.try_send(Event::Meeting(None));
}

fn transcribe(config: &AppConfig, audio: &[f32]) -> Result<String> {
    let raw = match config.transcription {
        SpeechSource::Local => crate::local::transcribe(config, audio)?,
        SpeechSource::Wispr => crate::wispr::transcribe(config, audio, &[], None)?,
        SpeechSource::OwnKey => crate::transcribe::transcribe(config, audio, &[])?,
    };
    Ok(crate::replacements::apply(&raw, &config.replacements)
        .trim()
        .to_owned())
}

fn levels(audio: &[f32]) -> Vec<f32> {
    audio
        .chunks_exact(WINDOW)
        .map(|window| (window.iter().map(|x| x * x).sum::<f32>() / WINDOW as f32).sqrt())
        .collect()
}

/// Where the next segment ends: after a 700 ms pause that follows speech, or, when someone talks
/// for 30 s without one, at the quietest moment of the last 5 s so no word is cut in half.
fn segment_end(audio: &[f32]) -> Option<usize> {
    let levels = levels(audio);
    let peak = levels.iter().copied().fold(0., f32::max);
    // Relative to the loudest moment, so mic gain and room noise matter less than a fixed level.
    let quiet = (peak * 0.1).max(0.002);
    let pause = levels
        .iter()
        .rev()
        .take_while(|level| **level < quiet)
        .count();
    if pause >= PAUSE_WINDOWS && pause < levels.len() {
        return Some((levels.len() - pause + 2) * WINDOW);
    }
    if audio.len() < LONGEST_SEGMENT {
        return None;
    }
    let windows = LONGEST_SEGMENT / WINDOW;
    let quietest =
        (windows - 5 * RATE / WINDOW..windows).min_by(|a, b| levels[*a].total_cmp(&levels[*b]))?;
    Some((quietest + 1) * WINDOW)
}

fn transcript_path(paths: &AppPaths, started: DateTime<Local>) -> Result<PathBuf> {
    std::fs::create_dir_all(&paths.meetings_dir)
        .with_context(|| format!("Could not create {}", paths.meetings_dir.to_string_lossy()))?;
    let name = started.format("%Y-%m-%d %H-%M").to_string();
    (1..)
        .map(|n| match n {
            1 => paths.meetings_dir.join(format!("{name}.md")),
            n => paths.meetings_dir.join(format!("{name} ({n}).md")),
        })
        .find(|path| !path.exists())
        .context("No free transcript name")
}

struct Line {
    at: usize,
    /// None marks a pause.
    speaker: Option<&'static str>,
    text: String,
}

struct Transcript {
    path: PathBuf,
    started: DateTime<Local>,
    others: bool,
    lines: Vec<Line>,
}

impl Transcript {
    /// Consecutive lines from one speaker read as one turn.
    fn turns(&self) -> Vec<(usize, Option<&'static str>, String)> {
        let mut lines: Vec<_> = self.lines.iter().collect();
        lines.sort_by_key(|line| line.at);
        let mut turns: Vec<(usize, Option<&'static str>, String)> = Vec::new();
        for line in lines {
            match turns.last_mut() {
                Some((_, speaker @ Some(_), text)) if *speaker == line.speaker => {
                    text.push(' ');
                    text.push_str(&line.text);
                }
                _ => turns.push((line.at, line.speaker, line.text.clone())),
            }
        }
        turns
    }

    fn label(&self, at: usize, speaker: Option<&str>) -> String {
        let seconds = at / RATE;
        let time = match seconds / 3600 {
            0 => format!("{:02}:{:02}", seconds / 60, seconds % 60),
            hours => format!("{hours}:{:02}:{:02}", seconds / 60 % 60, seconds % 60),
        };
        match speaker {
            Some(speaker) if self.others => format!("{time} {speaker}"),
            _ => time,
        }
    }

    fn title(&self) -> String {
        format!("Meeting, {}", self.started.format("%a %-d %b %Y %H:%M"))
    }

    fn summary(&self, ended: Option<DateTime<Local>>) -> String {
        let sources = if self.others {
            "your mic and computer audio"
        } else {
            "your mic only"
        };
        match ended {
            Some(ended) => format!(
                "{} to {}, {} min. Recorded {sources}.",
                self.started.format("%H:%M"),
                ended.format("%H:%M"),
                (ended - self.started).num_minutes().max(1)
            ),
            None => format!("Still recording {sources}."),
        }
    }

    fn markdown(&self, ended: Option<DateTime<Local>>) -> String {
        let mut text = format!("# {}\n\n{}\n", self.title(), self.summary(ended));
        for (at, speaker, line) in self.turns() {
            let label = self.label(at, speaker);
            let _ = match speaker {
                Some(_) => write!(text, "\n**{label}:** {line}\n"),
                None => write!(text, "\n*{label} {line}.*\n"),
            };
        }
        text
    }

    fn note(&self, ended: DateTime<Local>) -> String {
        let mut text = format!("{} #meeting\n{}\n", self.title(), self.summary(Some(ended)));
        for (at, speaker, line) in self.turns() {
            let label = self.label(at, speaker);
            let _ = match speaker {
                Some(_) => write!(text, "\n{label}: {line}\n"),
                None => write!(text, "\n{label} {line}.\n"),
            };
        }
        text
    }

    fn write(&self, ended: Option<DateTime<Local>>) -> Result<()> {
        let temp = self.path.with_extension("md.tmp");
        std::fs::write(&temp, self.markdown(ended))?;
        std::fs::rename(&temp, &self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(seconds: f32, level: f32) -> Vec<f32> {
        (0..(seconds * RATE as f32) as usize)
            .map(|i| level * (i as f32 * 0.07).sin() * std::f32::consts::SQRT_2)
            .collect()
    }

    fn joined(parts: &[(f32, f32)]) -> Vec<f32> {
        parts
            .iter()
            .flat_map(|(seconds, level)| tone(*seconds, *level))
            .collect()
    }

    #[test]
    fn waits_for_a_pause_after_speech() {
        assert_eq!(segment_end(&joined(&[(2., 0.1), (0.5, 0.)])), None);
        assert_eq!(segment_end(&tone(10., 0.)), None);
        let end = segment_end(&joined(&[(2., 0.1), (0.8, 0.)])).unwrap();
        assert_eq!(end, (20 + 2) * WINDOW);
    }

    #[test]
    fn quiet_room_noise_still_counts_as_a_pause() {
        let audio = joined(&[(2., 0.1), (0.8, 0.005)]);
        assert_eq!(segment_end(&audio), Some(22 * WINDOW));
    }

    #[test]
    fn long_speech_splits_at_the_quietest_moment_of_the_last_five_seconds() {
        let audio = joined(&[(27., 0.1), (0.3, 0.03), (2.7, 0.1)]);
        let end = segment_end(&audio).unwrap();
        assert!((270 * WINDOW..=273 * WINDOW).contains(&end), "{end}");
        assert_eq!(segment_end(&audio[..LONGEST_SEGMENT - WINDOW]), None);
    }

    #[test]
    fn silent_segments_are_skipped_and_timestamps_start_at_speech() {
        assert!(segment("You", 0, tone(30., 0.)).is_none());
        let speech = segment("You", LONGEST_SEGMENT, joined(&[(1.5, 0.), (2., 0.1)])).unwrap();
        assert_eq!(speech.at, LONGEST_SEGMENT + 15 * WINDOW);
    }

    #[test]
    fn transcript_interleaves_speakers_by_time_and_merges_turns() {
        let line = |seconds: usize, speaker, text: &str| Line {
            at: seconds * RATE,
            speaker,
            text: text.into(),
        };
        let (you, others) = (Some("You"), Some("Others"));
        let started = Local::now();
        let mut transcript = Transcript {
            path: PathBuf::new(),
            started,
            others: true,
            lines: vec![
                line(9, others, "Friday works."),
                line(0, you, "Can we ship"),
                line(3, you, "this week?"),
                line(60, None, "Paused for 4 min"),
                line(301, you, "Back."),
                line(3725, you, "Thanks."),
            ],
        };
        let text = transcript.markdown(None);
        let body = text.split_once("\n\n**").unwrap().1;
        assert_eq!(
            body,
            "00:00 You:** Can we ship this week?\n\n**00:09 Others:** Friday works.\n\n*01:00 Paused for 4 min.*\n\n**05:01 You:** Back. Thanks.\n"
        );
        transcript.others = false;
        assert!(
            transcript
                .note(started)
                .contains("\n00:00: Can we ship this week?\n")
        );
    }
}
