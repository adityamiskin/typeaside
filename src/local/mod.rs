mod assets;
mod catalog;
mod cleanup;
pub use cleanup::{CleanupModel, CleanupSettings};
mod gguf;
mod vad;
pub use catalog::ModelId;

use anyhow::{Context, Result, ensure};
use assets::SILERO_VAD;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

pub const AVAILABLE: bool = cfg!(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows"
));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    NotInstalled,
    Downloading(u8),
    Installed,
    Failed,
}

impl Status {
    pub fn current(model: ModelId) -> Self {
        if model.installed() {
            Self::Installed
        } else {
            Self::NotInstalled
        }
    }
}

fn models_directory() -> Result<PathBuf> {
    Ok(crate::paths::AppPaths::discover()?.data_dir.join("models"))
}
fn inventory(model: ModelId, dir: &Path) -> Result<String> {
    inventory_assets(
        dir,
        model
            .assets()
            .iter()
            .map(|asset| asset.name)
            .chain([SILERO_VAD.name]),
    )
}

fn inventory_assets(dir: &Path, names: impl Iterator<Item = &'static str>) -> Result<String> {
    let mut entries = Vec::new();
    for name in names {
        let path = dir.join(name);
        let metadata = fs::metadata(path)?;
        entries.push((
            name,
            metadata.len(),
            metadata
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
        ));
    }
    Ok(serde_json::to_string(&entries)?)
}

/// Deletes what older versions left behind: retired models, the ONNX runtime, and files an
/// installed model no longer uses.
pub fn remove_outdated() {
    if let Ok(models) = models_directory() {
        remove_outdated_in(&models);
    }
}

fn remove_outdated_in(models: &Path) {
    for retired in [
        "runtime",
        "bark-3",
        "bark-3-clean",
        "bark-3-plus",
        "cohere",
        "moonshine-base",
        "parakeet-v2",
    ] {
        let _ = fs::remove_dir_all(models.join(retired));
    }
    for model in ModelId::ALL {
        let dir = models.join(model.key());
        if !model.installed_in(&dir) {
            continue;
        }
        for file in fs::read_dir(dir).into_iter().flatten().flatten() {
            let used = model
                .assets()
                .iter()
                .map(|asset| asset.name)
                .chain([SILERO_VAD.name, "installed"])
                .any(|name| file.file_name() == name);
            if !used {
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

pub fn installed() -> bool {
    ModelId::ALL.into_iter().any(ModelId::installed)
}

fn verify(path: &Path, expected: &str, cancel: &AtomicBool) -> Result<()> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut chunk = [0; 65536];
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Download cancelled");
        let n = file.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "Download checksum mismatch"
    );
    Ok(())
}

pub fn download(model: ModelId, cancel: &AtomicBool, progress: impl Fn(u8)) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(download_async(model, cancel, progress))
}

async fn cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn download_async(model: ModelId, cancel: &AtomicBool, progress: impl Fn(u8)) -> Result<()> {
    let dir = model.directory()?;
    let assets: Vec<_> = model
        .assets()
        .iter()
        .chain([&SILERO_VAD])
        .copied()
        .collect();
    download_assets(&dir, &assets, cancel, progress).await
}

async fn download_assets(
    dir: &Path,
    assets: &[assets::Asset],
    cancel: &AtomicBool,
    progress: impl Fn(u8),
) -> Result<()> {
    fs::create_dir_all(dir)?;
    let _ = fs::remove_file(dir.join("installed"));
    let total: u64 = assets.iter().map(|a| a.size).sum();
    let mut completed = 0;
    let mut last = std::time::Instant::now() - Duration::from_secs(1);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(1800))
        .build()?;
    for asset in assets {
        let target = &dir;
        ensure!(!cancel.load(Ordering::Relaxed), "Download cancelled");
        let final_path = target.join(asset.name);
        if verify(&final_path, asset.sha256, cancel).is_ok() {
            completed += asset.size;
            continue;
        }
        ensure!(!cancel.load(Ordering::Relaxed), "Download cancelled");
        let part = target.join(format!("{}.part", asset.name));
        let mut output = File::create(&part)?;
        let mut response = tokio::select! {
            result = client.get(asset.url).send() => result?.error_for_status()?,
            _ = cancelled(cancel) => anyhow::bail!("Download cancelled"),
        };
        loop {
            let chunk = tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(15), response.chunk()) => result.context("Download stalled")??,
                _ = cancelled(cancel) => anyhow::bail!("Download cancelled"),
            };
            let Some(chunk) = chunk else {
                break;
            };
            output.write_all(&chunk)?;
            completed += chunk.len() as u64;
            if last.elapsed() >= Duration::from_millis(250) {
                progress(((completed * 100 / total).min(99)) as u8);
                last = std::time::Instant::now();
            }
        }
        output.sync_all()?;
        drop(output);
        ensure!(
            fs::metadata(&part)?.len() == asset.size,
            "Download size mismatch"
        );
        verify(&part, asset.sha256, cancel)?;
        fs::rename(part, final_path)?;
    }
    fs::write(
        dir.join("installed.part"),
        inventory_assets(dir, assets.iter().map(|a| a.name))?,
    )?;
    fs::rename(dir.join("installed.part"), dir.join("installed"))?;
    progress(100);
    Ok(())
}

/// A speech model and its language; a worker without one only hosts cleanup.
type Speech = (ModelId, Option<String>);

struct Worker {
    child: Child,
    speech: Option<Speech>,
    requests: Option<mpsc::Sender<Job>>,
    responses: mpsc::Receiver<Result<String, String>>,
    io: Option<std::thread::JoinHandle<()>>,
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.requests.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}
impl Worker {
    fn start(speech: Option<Speech>) -> Result<Self> {
        let started = std::time::Instant::now();
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut executable = std::env::current_exe()?;
        // An upgrade can replace the program while it runs, and its path then names a missing file.
        // This link still opens the running version.
        #[cfg(target_os = "linux")]
        if !executable.exists() {
            executable = "/proc/self/exe".into();
        }
        let mut child = Command::new(executable)
            .arg("--local-worker")
            .args(speech.iter().flat_map(|(model, language)| {
                ["--local-model", model.key()].into_iter().chain(
                    language
                        .iter()
                        .flat_map(|lang| ["--local-language", lang.as_str()]),
                )
            }))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let (requests, input) = mpsc::channel::<Job>();
        let (output, responses) = mpsc::channel();
        let mut stdin = child.stdin.take().context("worker stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("worker stdout")?);
        let io = std::thread::spawn(move || {
            let response = |stdout: &mut BufReader<std::process::ChildStdout>| -> Result<String> {
                let mut line = String::new();
                ensure!(
                    stdout.read_line(&mut line)? > 0,
                    "On-device transcription process exited"
                );
                let response: std::result::Result<String, String> = serde_json::from_str(&line)?;
                response.map_err(anyhow::Error::msg)
            };
            let ready = response(&mut stdout).map_err(|e| e.to_string());
            let failed = ready.is_err();
            if output.send(ready).is_err() || failed {
                return;
            }
            for job in input {
                let answered = matches!(job, Job::Transcribe(_) | Job::End | Job::Clean(..));
                let result = (|| -> Result<String> {
                    job.write(&mut stdin)?;
                    stdin.flush()?;
                    if answered {
                        response(&mut stdout)
                    } else {
                        Ok(String::new())
                    }
                })()
                .map_err(|e| e.to_string());
                if (answered || result.is_err()) && output.send(result).is_err() {
                    break;
                }
            }
        });
        let worker = Self {
            child,
            speech,
            requests: Some(requests),
            responses,
            io: Some(io),
        };
        worker.response(Duration::from_secs(120))?;
        if std::env::var_os("TYPEASIDE_TRACE").is_some_and(|value| value == "1") {
            eprintln!(
                "typeaside local: loaded {} in {} ms",
                worker
                    .speech
                    .as_ref()
                    .map_or(CleanupModel::LABEL, |(model, _)| model.key()),
                started.elapsed().as_millis()
            );
        }
        Ok(worker)
    }
    fn response(&self, timeout: Duration) -> Result<String> {
        self.answer(timeout)?.map_err(anyhow::Error::msg)
    }
    /// The outer error means the worker is gone or out of step; the inner one is its answer.
    fn answer(&self, timeout: Duration) -> Result<Result<String, String>> {
        self.responses
            .recv_timeout(timeout)
            .context("On-device transcription worker timed out or disconnected")
    }
    fn send(&self, job: Job) -> Result<()> {
        self.requests
            .as_ref()
            .context("worker requests unavailable")?
            .send(job)?;
        Ok(())
    }
    fn transcribe(&mut self, audio: &[f32]) -> Result<String> {
        self.send(Job::Transcribe(audio.to_vec()))?;
        self.response(transcription_timeout(audio.len()))
    }
}

fn transcription_timeout(samples: usize) -> Duration {
    Duration::from_secs(30 + (samples as u64).div_ceil(16_000) * 2)
}

const TRANSCRIBE: u8 = 0;
const BEGIN: u8 = 1;
const FEED: u8 = 2;
const END: u8 = 3;
const CANCEL: u8 = 4;
const CLEAN: u8 = 5;
const WARM_CLEANUP: u8 = 6;

/// One message to the worker. Transcription, stream end and cleanup are answered.
enum Job {
    Transcribe(Vec<f32>),
    Begin,
    Feed(Vec<f32>),
    End,
    Cancel,
    Clean(String, CleanupSettings),
    WarmCleanup,
}
impl Job {
    fn write(&self, output: &mut impl Write) -> Result<()> {
        let (tag, samples) = match self {
            Self::Transcribe(samples) => (TRANSCRIBE, Some(samples)),
            Self::Begin => (BEGIN, None),
            Self::Feed(samples) => (FEED, Some(samples)),
            Self::End => (END, None),
            Self::Cancel => (CANCEL, None),
            Self::WarmCleanup => (WARM_CLEANUP, None),
            Self::Clean(text, settings) => {
                let bytes = serde_json::to_vec(&(text, settings))?;
                ensure!(bytes.len() <= 1024 * 1024, "Cleanup request too large");
                output.write_all(&[CLEAN])?;
                output.write_all(&(bytes.len() as u64).to_le_bytes())?;
                output.write_all(&bytes)?;
                return Ok(());
            }
        };
        output.write_all(&[tag])?;
        if let Some(samples) = samples {
            output.write_all(&(samples.len() as u64).to_le_bytes())?;
            let bytes: Vec<_> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            output.write_all(&bytes)?;
        }
        Ok(())
    }

    /// `None` once the app has closed the pipe.
    fn read(input: &mut impl Read) -> Result<Option<Self>> {
        let mut tag = [0];
        if input.read_exact(&mut tag).is_err() {
            return Ok(None);
        }
        let mut size = || -> Result<usize> {
            let mut size = [0; 8];
            input.read_exact(&mut size)?;
            Ok(usize::try_from(u64::from_le_bytes(size))?)
        };
        Ok(Some(match tag[0] {
            BEGIN => Self::Begin,
            END => Self::End,
            CANCEL => Self::Cancel,
            WARM_CLEANUP => Self::WarmCleanup,
            CLEAN => {
                let size = size()?;
                ensure!(size <= 1024 * 1024, "Cleanup request too large");
                let mut bytes = vec![0; size];
                input.read_exact(&mut bytes)?;
                let (text, settings) = serde_json::from_slice(&bytes)?;
                Self::Clean(text, settings)
            }
            tag @ (TRANSCRIBE | FEED) => {
                let size = size()?;
                ensure!(size <= 16_000 * 60 * 60, "Recording exceeds one hour");
                let mut bytes = vec![0; size * 4];
                input.read_exact(&mut bytes)?;
                let samples = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b))
                    .collect();
                if tag == FEED {
                    Self::Feed(samples)
                } else {
                    Self::Transcribe(samples)
                }
            }
            tag => anyhow::bail!("Unknown message {tag}"),
        }))
    }
}

type Reply = mpsc::SyncSender<std::result::Result<String, String>>;
enum Request {
    Idle(Option<Duration>),
    Warm(Option<Speech>),
    Transcribe(Speech, Vec<f32>, Reply),
    Begin(Speech),
    Feed(Vec<f32>),
    End(Reply),
    Cancel,
    Clean(String, CleanupSettings, Arc<AtomicBool>, Reply),
    WarmCleanup,
    Unload(Option<mpsc::SyncSender<()>>),
}
fn ensure(worker: &mut Option<Worker>, speech: Option<Speech>) -> Result<&mut Worker> {
    if worker.as_ref().is_none_or(|w| w.speech != speech) {
        drop(worker.take());
        *worker = Some(Worker::start(speech)?);
    }
    worker.as_mut().context("missing worker")
}
fn sender() -> &'static mpsc::Sender<Request> {
    static SENDER: OnceLock<mpsc::Sender<Request>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut worker: Option<Worker> = None;
            let mut streaming = false;
            let mut fed = 0;
            // A dictation stream cannot be interrupted, so meeting segments wait for it to end.
            let mut deferred = Vec::new();
            let mut idle = crate::config::LocalUnload::default().after();
            let transcribe =
                |worker: &mut Option<Worker>, speech: Speech, audio: Vec<f32>, reply: Reply| {
                    let result =
                        ensure(worker, Some(speech)).and_then(|worker| worker.transcribe(&audio));
                    if result.is_err() {
                        *worker = None;
                    }
                    let _ = reply.send(result.map_err(|e: anyhow::Error| e.to_string()));
                };
            loop {
                if !streaming {
                    for (speech, audio, reply) in deferred.drain(..) {
                        transcribe(&mut worker, speech, audio, reply);
                    }
                }
                let request = match idle.filter(|_| worker.is_some() && !streaming) {
                    Some(idle) => rx.recv_timeout(idle),
                    None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                };
                match request {
                    Ok(Request::Idle(after)) => idle = after,
                    Ok(Request::Warm(speech)) => {
                        if !streaming && ensure(&mut worker, speech).is_err() {
                            worker = None;
                        }
                    }
                    Ok(Request::Transcribe(speech, audio, reply)) if streaming => {
                        deferred.push((speech, audio, reply));
                    }
                    Ok(Request::Transcribe(speech, audio, reply)) => {
                        transcribe(&mut worker, speech, audio, reply);
                    }
                    Ok(Request::Begin(speech)) => {
                        fed = 0;
                        streaming = ensure(&mut worker, Some(speech))
                            .and_then(|worker| worker.send(Job::Begin))
                            .is_ok();
                    }
                    Ok(Request::Feed(audio)) => {
                        fed += audio.len();
                        if streaming && let Some(worker) = &worker {
                            let _ = worker.send(Job::Feed(audio));
                        }
                    }
                    Ok(Request::End(reply)) => {
                        let result = match worker.as_ref().filter(|_| streaming).map(|live| {
                            live.send(Job::End)
                                .and_then(|()| live.answer(transcription_timeout(fed)))
                        }) {
                            Some(Ok(answer)) => answer,
                            // The worker is gone or still mid-stream, out of step with its answers.
                            Some(Err(error)) => {
                                worker = None;
                                Err(error.to_string())
                            }
                            None => Err("No stream".into()),
                        };
                        streaming = false;
                        let _ = reply.send(result);
                    }
                    Ok(Request::Cancel) => {
                        if streaming && let Some(worker) = &worker {
                            let _ = worker.send(Job::Cancel);
                        }
                        streaming = false;
                    }
                    Ok(Request::Clean(text, settings, cancel, reply)) => {
                        let result = (|| -> Result<Result<String, String>> {
                            ensure!(!cancel.load(Ordering::Relaxed), "Cleanup cancelled");
                            // Any loaded worker can clean; otherwise start one without speech.
                            if worker.is_none() {
                                worker = Some(Worker::start(None)?);
                            }
                            let live = worker.as_ref().context("missing worker")?;
                            live.send(Job::Clean(text, settings))?;
                            let started = std::time::Instant::now();
                            loop {
                                ensure!(!cancel.load(Ordering::Relaxed), "Cleanup cancelled");
                                ensure!(
                                    started.elapsed() < Duration::from_secs(30),
                                    "Cleanup timed out"
                                );
                                match live.responses.recv_timeout(Duration::from_millis(20)) {
                                    Ok(result) => return Ok(result),
                                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                                    Err(error) => return Err(error.into()),
                                }
                            }
                        })();
                        if result.is_err() {
                            worker = None;
                            streaming = false;
                        }
                        let _ = reply.send(result.unwrap_or_else(|e| Err(e.to_string())));
                    }
                    Ok(Request::WarmCleanup) => {
                        if let Some(live) = &worker {
                            let _ = live.send(Job::WarmCleanup);
                        }
                    }
                    Ok(Request::Unload(reply)) => {
                        worker = None;
                        streaming = false;
                        if let Some(reply) = reply {
                            let _ = reply.send(());
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        worker = None;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        tx
    })
}

/// Loads what the configured stages run on this computer: the speech model, or only Word Fixer
/// when speech uses a key.
pub fn prewarm(config: &crate::config::AppConfig) {
    let warm = match config.transcription {
        crate::config::SpeechSource::Local => config
            .local_model
            .available()
            .map(|model| Some((model, config.language.clone()))),
        crate::config::SpeechSource::OwnKey | crate::config::SpeechSource::Wispr => {
            (config.local_editing() && CleanupModel::installed()).then_some(None)
        }
    };
    if let Some(speech) = warm {
        let _ = sender().send(Request::Warm(speech));
    }
}
/// Loads Word Fixer beside the speech model while the user speaks, so cleanup does not wait for
/// it after release. Startup leaves it unloaded to keep idle memory low.
pub fn prewarm_cleanup(config: &crate::config::AppConfig, app_id: Option<&str>) {
    if config.local_editing() && CleanupSettings::may_apply(config, app_id) {
        let _ = sender().send(Request::WarmCleanup);
    }
}
pub fn apply(config: &crate::config::AppConfig) {
    let _ = sender().send(Request::Idle(config.local_unload.after()));
    if config.transcription == crate::config::SpeechSource::Local
        || (config.local_editing() && CleanupModel::installed())
    {
        prewarm(config);
    } else {
        let _ = sender().send(Request::Unload(None));
    }
}
pub fn unload() {
    let (tx, rx) = mpsc::sync_channel(1);
    if sender().send(Request::Unload(Some(tx))).is_ok() {
        let _ = rx.recv();
    }
}
pub fn remove(model: ModelId) -> Result<()> {
    unload();
    let dir = model.directory()?;
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}
pub fn transcribe(config: &crate::config::AppConfig, audio: &[f32]) -> Result<String> {
    let model = config
        .local_model
        .available()
        .context(crate::pipeline::NO_SPEECH_MODEL)?;
    transcribe_model(model, config.language.clone(), audio)
}
pub fn transcribe_model(model: ModelId, language: Option<String>, audio: &[f32]) -> Result<String> {
    ensure!(model.installed(), "Model is not installed");
    let (tx, rx) = mpsc::sync_channel(1);
    sender().send(Request::Transcribe((model, language), audio.to_vec(), tx))?;
    rx.recv()?.map_err(anyhow::Error::msg)
}

/// Feeds the recorder's audio to the worker while the shortcut is held. Dropping it before
/// `release` abandons the stream.
pub struct Stream {
    released: Option<mpsc::Receiver<std::result::Result<String, String>>>,
}

type Feed = Arc<dyn Fn(&[f32]) + Send + Sync>;

/// Sends recorder samples to a live consumer in fixed-size blocks.
#[derive(Clone)]
pub struct AudioSink {
    pub block: usize,
    send: Feed,
}

impl AudioSink {
    pub(crate) fn new(block: usize, send: impl Fn(&[f32]) + Send + Sync + 'static) -> Self {
        Self {
            block,
            send: Arc::new(send),
        }
    }

    pub fn send(&self, samples: &[f32]) {
        (self.send)(samples);
    }
}

impl Stream {
    pub fn start(config: &crate::config::AppConfig) -> Option<Self> {
        let model = config.local_model.available()?;
        sender()
            .send(Request::Begin((model, config.language.clone())))
            .ok()?;
        Some(Self { released: None })
    }
    pub fn audio(&self) -> AudioSink {
        AudioSink::new(16_000 * 160 / 1000, |samples| {
            let _ = sender().send(Request::Feed(samples.to_vec()));
        })
    }
    /// Finalizes at release, so this stream ends before a later capture begins its own.
    pub fn release(&mut self) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.released.is_none() && sender().send(Request::End(tx)).is_ok() {
            self.released = Some(rx);
        }
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        if self.released.is_none() {
            let _ = sender().send(Request::Cancel);
        }
    }
}

/// The stream's text, or the whole clip offline when the stream failed, heard nothing or
/// missed its finalize deadline. True when the stream's text is used.
pub fn finish(
    config: &crate::config::AppConfig,
    audio: &[f32],
    stream: Option<Stream>,
) -> Result<(String, bool)> {
    let started = std::time::Instant::now();
    let streamed = stream.and_then(|mut stream| {
        stream.release();
        stream.released.as_ref()?.recv().ok()
    });
    if std::env::var_os("TYPEASIDE_TRACE").is_some_and(|value| value == "1") {
        eprintln!(
            "typeaside local: stream={} finish={} ms",
            match &streamed {
                Some(Ok(text)) if !text.is_empty() => "text".to_owned(),
                Some(Ok(_)) => "empty".to_owned(),
                Some(Err(error)) => error.clone(),
                None => "none".to_owned(),
            },
            started.elapsed().as_millis()
        );
    }
    match streamed {
        Some(Ok(text)) if !text.is_empty() => Ok((text, true)),
        _ => Ok((transcribe(config, audio)?, false)),
    }
}

/// Applies the same on-device cleanup policy used by the dictation pipeline.
pub fn cleanup_text(
    config: &crate::config::AppConfig,
    text: &str,
    app_id: Option<&str>,
    cancel: Arc<AtomicBool>,
) -> String {
    // Filler-only input becomes empty; Word Fixer would keep a line it deletes entirely.
    let stripped = crate::cleanup::remove_fillers(text, config.language.as_deref());
    if stripped.is_empty() {
        return stripped;
    }
    match CleanupSettings::for_app(config, app_id, &stripped) {
        // Word Fixer reads the punctuation around fillers to repair the seams they leave.
        Some(settings) => {
            let cleaned =
                crate::cleanup::checked_output(text, clean(text, settings, cancel), false);
            if cleaned == text { stripped } else { cleaned }
        }
        None => stripped,
    }
}

fn clean(text: &str, settings: CleanupSettings, cancel: Arc<AtomicBool>) -> Result<String> {
    let (tx, rx) = mpsc::sync_channel(1);
    sender().send(Request::Clean(text.to_owned(), settings, cancel, tx))?;
    rx.recv()?.map_err(anyhow::Error::msg)
}

pub fn worker_main() -> Result<()> {
    let option = |flag: &str| std::env::args().skip_while(|arg| arg != flag).nth(1);
    let mut speech = option("--local-model")
        .map(|key| load_speech(key.parse()?, option("--local-language")))
        .transpose()?;
    let mut cleanup = match speech {
        Some(_) => None,
        None => Some(cleanup::Model::load()?),
    };
    let mut output = std::io::stdout().lock();
    writeln!(
        output,
        "{}",
        serde_json::to_string(&Ok::<_, String>("ready"))?
    )?;
    output.flush()?;
    // Read ahead, so a stream can see what is already waiting before it starts slow work.
    let (sender, jobs) = mpsc::channel();
    std::thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        while let Some(job) = Job::read(&mut input).transpose() {
            if sender.send(job).is_err() {
                break;
            }
        }
    });
    while let Ok(job) = jobs.recv() {
        let result = match (job?, &mut speech) {
            (Job::Transcribe(samples), Some((model, vad))) => {
                Some(transcribe_speech(model, vad, &samples))
            }
            (Job::Begin, Some((model, vad))) => {
                stream(model, vad, &jobs, &mut cleanup, &mut output)
            }
            (Job::Clean(text, settings), _) => Some(clean_job(&text, settings, &mut cleanup)),
            (Job::WarmCleanup, _) => {
                warm_cleanup(&mut cleanup);
                None
            }
            _ => anyhow::bail!("Unexpected message outside a stream"),
        };
        if let Some(result) = result {
            let result = result.map_err(|e| e.to_string());
            writeln!(output, "{}", serde_json::to_string(&result)?)?;
            output.flush()?;
        }
    }
    Ok(())
}

fn load_speech(model: ModelId, language: Option<String>) -> Result<(gguf::Model, vad::Vad)> {
    let dir = model.directory()?;
    ensure!(
        model.installed(),
        "On-device model is missing or has changed; download it again"
    );
    let speech = gguf::Model::load(&dir.join(model.assets()[0].name), language.as_deref())?;
    if std::env::var_os("TYPEASIDE_TRACE").is_some_and(|value| value == "1") {
        eprintln!("typeaside local: device {}", speech.device());
    }
    Ok((speech, vad::Vad::load(&dir.join(SILERO_VAD.name))?))
}

// No speech yields no chunks and an empty transcript, which the engine discards quietly.
fn transcribe_speech(
    model: &mut gguf::Model,
    vad: &mut vad::Vad,
    samples: &[f32],
) -> Result<String> {
    let started = std::time::Instant::now();
    let chunks = vad.chunks(samples)?;
    if std::env::var_os("TYPEASIDE_TRACE").is_some_and(|value| value == "1") {
        eprintln!(
            "typeaside: VAD samples={} chunks={chunks:?} elapsed={} ms",
            samples.len(),
            started.elapsed().as_millis()
        );
    }
    let mut parts = Vec::new();
    for chunk in chunks {
        let text = model.transcribe(&samples[chunk])?;
        let text = text.trim();
        if !text.is_empty() {
            parts.push(text.to_owned());
        }
    }
    Ok(parts.join(" "))
}

// A load failure surfaces from the dictation's own cleanup request instead.
fn warm_cleanup(model: &mut Option<cleanup::Model>) {
    if model.is_none() {
        *model = cleanup::Model::load().ok();
    }
}

fn clean_job(
    text: &str,
    settings: CleanupSettings,
    model: &mut Option<cleanup::Model>,
) -> Result<String> {
    if model.is_none() {
        *model = Some(cleanup::Model::load()?);
    }
    model
        .as_ref()
        .context("Missing cleanup model")?
        .clean(text, settings)
}

/// Runs one stream to its end; `None` when it was cancelled and owes no answer.
fn stream(
    model: &mut gguf::Model,
    vad: &mut vad::Vad,
    jobs: &mpsc::Receiver<Result<Job>>,
    cleanup: &mut Option<cleanup::Model>,
    output: &mut impl Write,
) -> Option<Result<String>> {
    // Without `wait`, `None` means nothing has arrived yet.
    let mut next = |wait: bool| -> Result<Option<gguf::StreamInput>> {
        loop {
            let job = if wait {
                jobs.recv()?
            } else {
                match jobs.try_recv() {
                    Ok(job) => job,
                    Err(mpsc::TryRecvError::Empty) => return Ok(None),
                    Err(error) => return Err(error.into()),
                }
            };
            return Ok(Some(match job? {
                Job::Feed(samples) => gguf::StreamInput::Feed(samples),
                Job::End => gguf::StreamInput::End,
                Job::Cancel => gguf::StreamInput::Cancel,
                // The next capture may already be streaming when the previous dictation cleans up.
                Job::Clean(text, settings) => {
                    let result = clean_job(&text, settings, cleanup).map_err(|e| e.to_string());
                    writeln!(output, "{}", serde_json::to_string(&result)?)?;
                    output.flush()?;
                    continue;
                }
                Job::WarmCleanup => {
                    warm_cleanup(cleanup);
                    continue;
                }
                Job::Transcribe(_) | Job::Begin => anyhow::bail!("Stream interrupted"),
            }));
        }
    };
    if model.streams() {
        model
            .stream(|| next(true)?.context("stream ended"))
            .transpose()
    } else {
        transcribe_live(model, vad, next).transpose()
    }
}

/// The longest a slow computer works on speech that may still continue, since a release waits
/// for it.
const AHEAD: Duration = Duration::from_secs(1);

/// Transcribes the chunks `transcribe_speech` would, each as soon as its bounds are settled, so
/// little is left at release. `None` when it was cancelled.
fn transcribe_live(
    model: &mut gguf::Model,
    vad: &mut vad::Vad,
    mut next: impl FnMut(bool) -> Result<Option<gguf::StreamInput>>,
) -> Result<Option<String>> {
    let mut live = vad.live();
    let mut samples = Vec::new();
    let mut done: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut per_sample = Duration::ZERO;
    let mut idle = true;
    let mut ended = false;
    let mut failed = None;
    loop {
        let heard = samples.len();
        let mut input = next(idle)?;
        while let Some(received) = input {
            match received {
                gguf::StreamInput::Feed(audio) => samples.extend(audio),
                gguf::StreamInput::Cancel => return Ok(None),
                gguf::StreamInput::End => {
                    ended = true;
                    break;
                }
            }
            input = next(false)?;
        }
        idle = true;
        // The app reads an answer only after the end, so an error waits for it too.
        if failed.is_none() {
            let step = (|| -> Result<bool> {
                let mut chunks = live.settled(&samples[heard..])?;
                if ended {
                    chunks = live.finish(&samples)?;
                }
                let same = done
                    .iter()
                    .zip(&chunks)
                    .take_while(|((range, _), chunk)| range == *chunk)
                    .count();
                // Speech resumed after the last pause, so that chunk grew.
                if ended || chunks.len() > same {
                    done.truncate(same);
                }
                let last = chunks.len();
                for (index, chunk) in chunks.into_iter().enumerate().skip(done.len()) {
                    let may_grow = !ended && index + 1 == last;
                    if may_grow && per_sample * chunk.len() as u32 > AHEAD {
                        break;
                    }
                    let started = std::time::Instant::now();
                    let text = model.transcribe(&samples[chunk.clone()])?;
                    per_sample = started.elapsed() / chunk.len().max(1) as u32;
                    done.push((chunk, text.trim().to_owned()));
                    if !ended {
                        return Ok(false);
                    }
                }
                Ok(true)
            })();
            match step {
                Ok(finished) => idle = finished,
                Err(error) => failed = Some(error),
            }
        }
        if ended {
            if let Some(error) = failed {
                return Err(error);
            }
            let texts: Vec<_> = done
                .into_iter()
                .map(|(_, text)| text)
                .filter(|text| !text.is_empty())
                .collect();
            return Ok(Some(texts.join(" ")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outdated_files_go_and_everything_in_use_stays() {
        let models = std::env::temp_dir().join(format!("typeaside-models-{}", std::process::id()));
        let write = |path: &str| {
            let path = models.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        };
        let asset = ModelId::ParakeetV3.assets()[0].name;
        for file in [asset, SILERO_VAD.name, "vocab.txt"] {
            write(&format!("parakeet-v3/{file}"));
        }
        let current = models.join("parakeet-v3");
        let inventory = inventory(ModelId::ParakeetV3, &current).unwrap();
        fs::write(current.join("installed"), inventory).unwrap();
        write("runtime/libonnxruntime.so");
        write("whisper-turbo/half-downloaded.part");
        write("word-fixer/model.onnx");

        remove_outdated_in(&models);

        assert!(ModelId::ParakeetV3.installed_in(&current));
        assert!(!current.join("vocab.txt").exists() && !models.join("runtime").exists());
        assert!(models.join("whisper-turbo/half-downloaded.part").exists());
        assert!(models.join("word-fixer/model.onnx").exists());
        fs::remove_dir_all(models).unwrap();
    }
}
