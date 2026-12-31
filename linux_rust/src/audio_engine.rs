//! Playback control for native files and cancellable FFmpeg PCM streams.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::audio_ffmpeg::{self, FfmpegPcmStream, StreamError, StreamHeaders};
use crate::audio_miniaudio::{self, FP_MA_MODE_FILE, FP_MA_MODE_PCM};
use crate::types::{trim_allocator, RepeatMode};

pub const MAX_NETWORK_RETRIES: u8 = 2;
pub const STREAM_STALL_TIMEOUT_SECS: f64 = 8.0;
pub const PREMATURE_EOF_MARGIN_SECS: f64 = 3.0;
pub const GAPLESS_HANDOFF_PCM_TIMEOUT_SECS: f64 = 3.0;
pub const GAPLESS_MAX_AGE_SECS: f64 = 60.0;
pub const GAPLESS_TRIGGER_REMAINING_SECS: f64 = 12.0;
pub const PREWARM_TRIGGER_REMAINING_SECS: f64 = 30.0;
pub const GAPLESS_PREBUFFER_BYTES: usize = 128 * 1024;
const GAPLESS_PREBUFFER_SAMPLES: usize = GAPLESS_PREBUFFER_BYTES / std::mem::size_of::<f32>();

pub fn should_trigger_gapless(pos: f64, duration: f64) -> bool {
    in_trigger_window(pos, duration, GAPLESS_TRIGGER_REMAINING_SECS)
}

pub fn should_trigger_prewarm(pos: f64, duration: f64) -> bool {
    in_trigger_window(pos, duration, PREWARM_TRIGGER_REMAINING_SECS)
}

fn in_trigger_window(pos: f64, duration: f64, threshold: f64) -> bool {
    duration > 0.0
        && pos.is_finite()
        && duration.is_finite()
        && (duration - pos) <= threshold
        && (duration - pos) > 0.1
}

fn should_retry_without_container_fmt(
    error: &StreamError,
    saw_pcm: bool,
    had_container_fmt: bool,
    already_retried: bool,
) -> bool {
    matches!(error, StreamError::Other(_)) && !saw_pcm && had_container_fmt && !already_retried
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioUpdate {
    Position(f64),
    Duration(f64),
    PlayState(bool),
    Buffering(bool),
    Paused,
    TrackFinished,
    Error(String),
    CacheInvalidated(String),
    #[allow(dead_code)]
    Shutdown,
}

enum EngineEvent {
    FileLoaded,
    StreamError(String),
    Update(AudioUpdate),
    HttpForbidden { tier: u8, message: String },
    ContainerFmtRetry { message: String },
    PipeRetry(String),
    Alternate(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadTier {
    Fast,
    FreshYtdlp,
    YtdlpPipe,
}

fn retry_tier(url: &str, retries: u8) -> Option<LoadTier> {
    if !audio_ffmpeg::is_http_url(url) || retries >= MAX_NETWORK_RETRIES {
        None
    } else if !audio_ffmpeg::needs_ytdlp_resolve(url) {
        Some(LoadTier::Fast)
    } else if retries == 0 {
        Some(LoadTier::FreshYtdlp)
    } else {
        Some(LoadTier::YtdlpPipe)
    }
}

fn premature_eof(position: f64, duration: f64) -> bool {
    duration > 0.0 && position < duration - PREMATURE_EOF_MARGIN_SECS
}

#[derive(Default)]
struct TickState {
    playing: bool,
    buffering: bool,
    shutdown: bool,
}

type TickControl = Arc<(Mutex<TickState>, Condvar)>;

type AttachedTarget = (
    Arc<Mutex<audio_miniaudio::AudioEngine>>,
    LoadEvents,
    TickControl,
);

enum GaplessSinkState {
    Prebuffering { buf: Vec<f32> },
    Attached(AttachedTarget),
    Cancelled,
}

struct GaplessSinkInner {
    native: Option<audio_miniaudio::Decoder>,
    state: GaplessSinkState,
    eof: bool,
    error: Option<StreamError>,
    saw_pcm: bool,
    had_container_fmt: bool,
}

impl GaplessSinkInner {
    fn ready(&self) -> bool {
        self.error.is_none()
            && matches!(&self.state,
            GaplessSinkState::Prebuffering { buf } if !buf.is_empty() &&
                (buf.len() * std::mem::size_of::<f32>() >= audio_ffmpeg::READY_PREBUFFER_BYTES || self.eof))
    }
}

struct GaplessSink {
    inner: Mutex<GaplessSinkInner>,
    wake: Condvar,
}

impl GaplessSink {
    fn new(had_container_fmt: bool) -> Self {
        Self {
            inner: Mutex::new(GaplessSinkInner {
                native: None,
                state: GaplessSinkState::Prebuffering { buf: Vec::new() },
                eof: false,
                error: None,
                saw_pcm: false,
                had_container_fmt,
            }),
            wake: Condvar::new(),
        }
    }

    fn set_had_container_fmt(&self, had: bool) {
        self.inner.lock().unwrap().had_container_fmt = had;
    }

    fn is_ready_for_handoff(&self) -> bool {
        self.inner.lock().unwrap().ready()
    }

    /// Transitions from `Prebuffering` to `Attached`, returning any buffered PCM and early-EOF flag.
    fn attach(&self, target: AttachedTarget) -> Option<(Vec<f32>, bool, bool)> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.ready() {
            return None;
        }
        let prev = std::mem::replace(&mut inner.state, GaplessSinkState::Attached(target));
        let buf = match prev {
            GaplessSinkState::Prebuffering { buf } => buf,
            _ => unreachable!(),
        };
        let eof = inner.eof;
        let had_container_fmt = inner.had_container_fmt;
        self.wake.notify_all();
        Some((buf, eof, had_container_fmt))
    }

    fn cancel(&self) {
        let mut inner = self.inner.lock().unwrap();
        let prev = std::mem::replace(&mut inner.state, GaplessSinkState::Cancelled);
        drop(prev); // Drops any buffered Vec<f32> immediately.
        self.wake.notify_all();
    }

    fn push_pcm(&self, samples: &[f32], cached_target: &mut Option<AttachedTarget>) -> usize {
        let target = if let Some(target) = cached_target.as_ref() {
            target.clone()
        } else {
            let mut inner = self.inner.lock().unwrap();
            loop {
                match &mut inner.state {
                    GaplessSinkState::Prebuffering { buf } => {
                        let space = GAPLESS_PREBUFFER_SAMPLES.saturating_sub(buf.len());
                        if space > 0 {
                            let take = samples.len().min(space);
                            buf.extend_from_slice(&samples[..take]);
                            if !samples.is_empty() {
                                inner.saw_pcm = true;
                            }
                            return take;
                        }
                        inner = self.wake.wait(inner).unwrap();
                    }
                    GaplessSinkState::Attached(target) => {
                        let cloned = target.clone();
                        drop(inner);
                        *cached_target = Some(cloned.clone());
                        break cloned;
                    }
                    GaplessSinkState::Cancelled => return samples.len(),
                }
            }
        };
        let (backend, events, tick) = target;
        let (state, wake) = &*tick;
        let state = wake
            .wait_while(state.lock().unwrap(), |state| {
                !state.playing && !state.shutdown && events.is_current()
            })
            .unwrap();
        drop(state);
        let backend = backend.lock().unwrap();
        events.push_pcm(&backend, samples)
    }

    fn on_eof(&self) {
        let target = {
            let mut inner = self.inner.lock().unwrap();
            match &inner.state {
                GaplessSinkState::Prebuffering { .. } => {
                    inner.eof = true;
                    None
                }
                GaplessSinkState::Attached((backend, events, _)) => {
                    Some((Arc::clone(backend), events.clone()))
                }
                GaplessSinkState::Cancelled => None,
            }
        };
        if let Some((backend, events)) = target {
            let mut backend = backend.lock().unwrap();
            events.mark_eof(&mut backend);
            drop(backend);
            events.wakeup();
        }
    }

    fn on_error(&self, error: StreamError, source_url: &str) {
        let attached = {
            let mut inner = self.inner.lock().unwrap();
            match &inner.state {
                GaplessSinkState::Prebuffering { .. } => {
                    inner.error = Some(error);
                    return;
                }
                GaplessSinkState::Attached((_, events, _)) => {
                    Some((events.clone(), inner.saw_pcm, inner.had_container_fmt))
                }
                GaplessSinkState::Cancelled => None,
            }
        };
        if let Some((events, saw_pcm, had_container_fmt)) = attached {
            dispatch_stream_error(&events, error, 0, source_url, saw_pcm, had_container_fmt);
        }
    }
}

fn resolver_error(youtube: bool, message: String) -> EngineEvent {
    if youtube && audio_ffmpeg::retryable_ytdlp_error(&message) {
        EngineEvent::PipeRetry(message)
    } else {
        EngineEvent::Update(AudioUpdate::Error(message))
    }
}

fn dispatch_stream_error(
    events: &LoadEvents,
    error: StreamError,
    tier_num: u8,
    source_url: &str,
    saw_pcm: bool,
    had_container_fmt: bool,
) {
    if error.is_http_forbidden() && tier_num <= 1 && audio_ffmpeg::needs_ytdlp_resolve(source_url) {
        events.send(EngineEvent::HttpForbidden {
            tier: tier_num,
            message: error.message(),
        });
    } else if should_retry_without_container_fmt(&error, saw_pcm, had_container_fmt, false) {
        events.send(EngineEvent::ContainerFmtRetry {
            message: error.message(),
        });
    } else if tier_num == 2 && (error.is_http_forbidden() || matches!(error, StreamError::Ytdlp(_)))
    {
        events.send(EngineEvent::PipeRetry(error.message()));
    } else if let StreamError::Other(message) = error {
        events.send(EngineEvent::StreamError(message));
    } else {
        events.send(EngineEvent::Update(AudioUpdate::Error(error.message())));
    }
}

fn retire_stream(stream: Option<FfmpegPcmStream>) {
    if let Some(stream) = stream {
        // Killing and joining a reader can block on process teardown.
        let _ = thread::Builder::new()
            .name("fp-gapless-stop".into())
            .stack_size(128 * 1024)
            .spawn(move || drop(stream));
    }
}

struct GaplessPrebuffer {
    prepared_at: Instant,
    source_url: String,
    cancel: Arc<AtomicBool>,
    cancel_gen: Arc<AtomicU64>,
    sink: Arc<GaplessSink>,
    stream: Arc<Mutex<Option<FfmpegPcmStream>>>,
    resolved: Arc<Mutex<Option<crate::search::ResolvedStream>>>,
    worker: Option<JoinHandle<()>>,
}

impl GaplessPrebuffer {
    fn fresh(&self) -> bool {
        self.prepared_at.elapsed().as_secs_f64() <= GAPLESS_MAX_AGE_SECS
            && self
                .resolved
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|stream| crate::cache::is_stream_url_fresh(&stream.url))
    }

    fn stop_and_free(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.cancel_gen.fetch_add(1, Ordering::AcqRel);
        self.sink.cancel();
        retire_stream(self.stream.lock().unwrap().take());
        // Detach worker instead of blocking the UI thread if it is inside a
        // synchronous HTTP call; worker checks `cancel` before/after spawning.
        drop(self.worker.take());
        trim_allocator();
    }
}

#[derive(Clone)]
struct LoadEvents {
    pcm_bytes_seen: Arc<AtomicU64>,
    producer_eof: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    expected: u64,
    sender: mpsc::Sender<(u64, EngineEvent)>,
    on_wakeup: Arc<dyn Fn() + Send + Sync>,
}

impl LoadEvents {
    fn push_pcm(&self, backend: &audio_miniaudio::AudioEngine, samples: &[f32]) -> usize {
        if !self.is_current() {
            return 0;
        }
        let pushed = backend.pcm_push(samples).unwrap_or(0);
        self.pcm_bytes_seen.fetch_add(
            (pushed * std::mem::size_of::<f32>()) as u64,
            Ordering::Release,
        );
        pushed
    }

    fn mark_eof(&self, backend: &mut audio_miniaudio::AudioEngine) {
        if self.is_current() {
            self.producer_eof.store(true, Ordering::Release);
            backend.pcm_mark_eof();
        }
    }

    fn is_current(&self) -> bool {
        self.generation.load(Ordering::Acquire) == self.expected
    }

    fn send(&self, event: EngineEvent) {
        if self.is_current() {
            let _ = self.sender.send((self.expected, event));
            self.wakeup();
        }
    }

    fn wakeup(&self) {
        if self.is_current() {
            (self.on_wakeup)();
        }
    }
}

// At most two synchronous resolutions can be outstanding. If both are slow,
// retain only the newest request and let the first free worker pick it up.
type LoadJob = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct LoaderQueue {
    running: usize,
    pending: Option<LoadJob>,
}

impl LoaderQueue {
    fn submit(queue: &Arc<Mutex<Self>>, job: LoadJob) -> std::io::Result<()> {
        let mut state = queue.lock().unwrap();
        if state.running == 2 {
            state.pending = Some(job);
            return Ok(());
        }
        let workers = Arc::clone(queue);
        thread::Builder::new()
            .name("fp-loader-control".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut next = job;
                loop {
                    next();
                    let mut state = workers.lock().unwrap();
                    match state.pending.take() {
                        Some(job) => next = job,
                        None => {
                            state.running -= 1;
                            break;
                        }
                    }
                }
            })?;
        state.running += 1;
        Ok(())
    }
}

fn same_local_path(left: &str, right: &str) -> bool {
    left == right
        || (cfg!(windows)
            && left.replace('/', "\\").to_uppercase() == right.replace('/', "\\").to_uppercase())
}

pub struct AudioEngine {
    light_sleeping: bool,
    offline_source: Option<(crate::offline::OfflineStore, String)>,
    sleep_resume_url: String,
    sleep_resume_position: f64,
    sleep_resume_duration: f64,
    eq_config: crate::eq::EqConfig,
    pub activity_generation: u64,
    backend: Option<Arc<Mutex<audio_miniaudio::AudioEngine>>>,
    generation: Arc<AtomicU64>,
    loaders: Arc<Mutex<LoaderQueue>>,
    handoff_stream: Option<FfmpegPcmStream>,
    resolved_stream: Arc<Mutex<Option<crate::search::ResolvedStream>>>,
    use_pipe_fallback: Arc<AtomicBool>,
    container_fmt_retried: bool,
    pipe_retried: bool,
    alternate_target: Option<crate::types::Track>,
    alternate_url: Option<String>,
    rejected_clients: u8,
    network_retries: u8,
    pcm_bytes_seen: Arc<AtomicU64>,
    producer_eof: Arc<AtomicBool>,
    stream_spawned: Arc<AtomicBool>,
    seek_bytes: Arc<AtomicU64>,
    last_seek_bytes: u64,
    last_observed_pcm_bytes: u64,
    last_pcm_activity: Option<Instant>,
    gapless_handoff_deadline: Option<Instant>,
    gapless_handoff_baseline_bytes: u64,
    loudness_norm: bool,
    gapless: Option<GaplessPrebuffer>,
    mutating_file: Option<String>,
    native_reads: Arc<std::sync::RwLock<()>>,
    event_tx: mpsc::Sender<(u64, EngineEvent)>,
    event_rx: mpsc::Receiver<(u64, EngineEvent)>,
    on_wakeup: Arc<dyn Fn() + Send + Sync>,
    tick: TickControl,
    tick_thread: Option<JoinHandle<()>>,
    loader: Option<()>,
    loader_control: Option<mpsc::Sender<()>>,
    file_loaded: bool,
    pcm_seek_offset: f64,
    pub repeat_mode: RepeatMode,
    pub current_url: String,
    pub position: f64,
    pub duration: f64,
    pub is_playing: bool,
    pub paused: bool,
    pub autoplay_on_load: bool,
    pub volume: i32,
}

impl AudioEngine {
    pub fn new<F: Fn() + Send + Sync + 'static>(on_wakeup: F) -> Result<Self, String> {
        let (event_tx, event_rx) = mpsc::channel();
        Ok(Self {
            light_sleeping: false,
            offline_source: None,
            sleep_resume_url: String::new(),
            sleep_resume_position: 0.0,
            sleep_resume_duration: 0.0,
            eq_config: crate::eq::EqConfig::default(),
            activity_generation: 0,
            backend: None,
            generation: Arc::new(AtomicU64::new(0)),
            loaders: Arc::default(),
            handoff_stream: None,
            resolved_stream: Arc::new(Mutex::new(None)),
            use_pipe_fallback: Arc::new(AtomicBool::new(false)),
            container_fmt_retried: false,
            pipe_retried: false,
            alternate_target: None,
            alternate_url: None,
            rejected_clients: 0,
            network_retries: 0,
            pcm_bytes_seen: Arc::new(AtomicU64::new(0)),
            producer_eof: Arc::new(AtomicBool::new(false)),
            stream_spawned: Arc::new(AtomicBool::new(false)),
            seek_bytes: Arc::default(),
            last_seek_bytes: 0,
            last_observed_pcm_bytes: 0,
            last_pcm_activity: None,
            gapless_handoff_deadline: None,
            gapless_handoff_baseline_bytes: 0,
            loudness_norm: false,
            gapless: None,
            mutating_file: None,
            native_reads: Arc::default(),
            event_tx,
            event_rx,
            on_wakeup: Arc::new(on_wakeup),
            tick: Arc::new((Mutex::new(TickState::default()), Condvar::new())),
            tick_thread: None,
            loader: None,
            loader_control: None,
            file_loaded: false,
            pcm_seek_offset: 0.0,
            repeat_mode: RepeatMode::Off,
            current_url: String::new(),
            position: 0.0,
            duration: 0.0,
            is_playing: false,
            paused: false,
            autoplay_on_load: false,
            volume: 100,
        })
    }

    fn load_events(&self) -> LoadEvents {
        LoadEvents {
            pcm_bytes_seen: Arc::clone(&self.pcm_bytes_seen),
            producer_eof: Arc::clone(&self.producer_eof),
            generation: Arc::clone(&self.generation),
            expected: self.generation.load(Ordering::Acquire),
            sender: self.event_tx.clone(),
            on_wakeup: Arc::clone(&self.on_wakeup),
        }
    }

    fn set_ticking(&self, playing: bool, buffering: bool) {
        let (state, wake) = &*self.tick;
        let mut state = state.lock().unwrap();
        state.playing = playing;
        state.buffering = buffering;
        drop(state);
        // PCM producers share this wakeup and block indefinitely while paused.
        wake.notify_all();
    }

    fn initialize_backend(&mut self) -> Result<(), String> {
        if let Some(backend) = &self.backend {
            let mut backend = backend.lock().unwrap();
            backend.set_volume(crate::eq::perceptual_volume_gain(
                self.volume as f32 / 100.0,
            ));
            backend.initialize_device()?;
            backend.set_eq(&self.eq_config);
            return Ok(());
        }
        let mut backend = audio_miniaudio::AudioEngine::with_volume(
            crate::eq::perceptual_volume_gain(self.volume as f32 / 100.0),
        )?;
        backend.set_eq(&self.eq_config);
        let tick = Arc::clone(&self.tick);
        let on_wakeup = Arc::clone(&self.on_wakeup);
        let tick_thread = thread::Builder::new()
            .name("fp-audio-tick".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let (state_lock, wake) = &*tick;
                let mut state = state_lock.lock().unwrap();
                loop {
                    while !state.playing && !state.buffering && !state.shutdown {
                        state = wake.wait(state).unwrap();
                    }
                    if state.shutdown {
                        break;
                    }
                    let (next, timeout) = wake
                        .wait_timeout(state, Duration::from_millis(200))
                        .unwrap();
                    state = next;
                    if timeout.timed_out() && (state.playing || state.buffering) && !state.shutdown
                    {
                        drop(state);
                        on_wakeup();
                        state = state_lock.lock().unwrap();
                    }
                }
            })
            .map_err(|err| format!("Failed to start audio tick thread: {err}"))?;
        self.backend = Some(Arc::new(Mutex::new(backend)));
        self.tick_thread = Some(tick_thread);
        Ok(())
    }

    pub fn file_is_mutating(&self, path: &str) -> bool {
        self.mutating_file
            .as_deref()
            .is_some_and(|p| same_local_path(p, path))
    }

    pub fn set_eq(&mut self, config: &crate::eq::EqConfig) {
        self.eq_config = config.clone();
        if !self.light_sleeping {
            if let Some(backend) = &self.backend {
                backend.lock().unwrap().set_eq(config);
            }
        }
    }

    pub fn is_light_sleeping(&self) -> bool {
        self.light_sleeping
    }

    pub fn is_buffering(&self) -> bool {
        !self.paused && self.autoplay_on_load && self.loader.is_some()
    }

    pub fn remember_offline_source(&mut self, store: &crate::offline::OfflineStore, url: &str) {
        if !self.current_url.is_empty() && audio_ffmpeg::is_http_url(url) {
            self.offline_source = Some((store.clone(), url.to_owned()));
        }
    }

    pub(crate) fn wake_url(&self) -> String {
        if let Some((store, url)) = &self.offline_source {
            return store.lookup_local_path(url)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|| url.clone());
        }
        self.sleep_resume_url.clone()
    }

    pub fn enter_light_sleep(&mut self) -> bool {
        if self.light_sleeping || self.is_playing || self.autoplay_on_load || self.is_buffering() {
            return false;
        }
        self.sleep_resume_url = self.current_url.clone();
        self.sleep_resume_position = self.position;
        self.sleep_resume_duration = self.duration;
        self.cancel_pending();
        self.cancel_gapless();
        if let Some(backend) = &self.backend {
            backend.lock().unwrap().release_device();
        }
        self.file_loaded = false;
        self.is_playing = false;
        self.autoplay_on_load = false;
        self.light_sleeping = true;
        trim_allocator();
        true
    }

    pub fn wake_from_light_sleep(&mut self, resume_play: bool, seek_to: Option<f64>) -> bool {
        if !self.light_sleeping {
            return false;
        }
        self.light_sleeping = false;
        let url = self.wake_url();
        if url != self.current_url {
            self.resolved_stream.lock().unwrap().take();
            self.alternate_url = None;
            self.use_pipe_fallback.store(false, Ordering::Release);
        }
        self.current_url = url;
        self.position = self.sleep_resume_position;
        self.duration = self.sleep_resume_duration;
        if self.current_url.is_empty() {
            return true;
        }
        let target = seek_to
            .filter(|position| position.is_finite())
            .unwrap_or(self.position)
            .max(0.0);
        let target = if self.duration > 0.0 {
            target.min(self.duration)
        } else {
            target
        };
        self.position = target;
        self.paused = !resume_play;
        self.autoplay_on_load = resume_play;
        if let Err(error) = self.initialize_backend() {
            self.light_sleeping = true;
            self.paused = true;
            self.sleep_resume_position = target;
            self.autoplay_on_load = false;
            self.load_events()
                .send(EngineEvent::Update(AudioUpdate::Error(error)));
            return true;
        }
        let url = self.current_url.clone();
        if audio_ffmpeg::is_native_miniaudio_ext(&url) && !self.loudness_norm {
            let result = {
                let mut backend = self.backend.as_ref().unwrap().lock().unwrap();
                backend
                    .load_file(&url)
                    .and_then(|()| backend.seek_seconds(target, resume_play))
            };
            if let Err(error) = result {
                self.autoplay_on_load = false;
                self.load_events()
                    .send(EngineEvent::Update(AudioUpdate::Error(error)));
                return true;
            }
            self.file_loaded = true;
            self.is_playing = resume_play;
            self.set_ticking(resume_play, false);
            self.load_events()
                .send(EngineEvent::Update(AudioUpdate::PlayState(resume_play)));
            if !resume_play {
                self.load_events()
                    .send(EngineEvent::Update(AudioUpdate::Paused));
            }
        } else {
            self.pcm_seek_offset = target;
            self.backend.as_ref().unwrap().lock().unwrap().pcm_reset();
            self.spawn_loader(target, self.duration <= 0.0, LoadTier::Fast);
            if resume_play {
                self.load_events()
                    .send(EngineEvent::Update(AudioUpdate::Buffering(true)));
            }
        }
        self.load_events()
            .send(EngineEvent::Update(AudioUpdate::Position(target)));
        true
    }

    /// Disarm the matching slot on the UI thread. Its handles and worker are
    /// transferred to the file operation, which must run this closure first.
    pub fn begin_local_mutation(
        &mut self,
        path: &str,
    ) -> Result<impl FnOnce() -> Result<(), String> + Send + 'static, String> {
        if self.mutating_file.is_some() {
            return Err("Another local file operation is in progress.".into());
        }
        self.mutating_file = Some(path.to_owned());
        let mut prepared = None;
        if self
            .gapless
            .as_ref()
            .is_some_and(|slot| same_local_path(&slot.source_url, path))
        {
            if let Some(backend) = &self.backend {
                backend.lock().unwrap().cancel_prefix();
            }
            prepared = self.gapless.take();
            if let Some(slot) = &prepared {
                slot.cancel.store(true, Ordering::Release);
                slot.cancel_gen.fetch_add(1, Ordering::AcqRel);
                slot.sink.cancel();
            }
        }
        let current = same_local_path(&self.current_url, path);
        let handoff = if current {
            self.handoff_stream.take()
        } else {
            None
        };
        if current {
            // Invalidate events and stop ticking, deferring device teardown.
            self.reset_track(true);
        }
        let backend = self.backend.clone().filter(|_| current);
        let generation = Arc::clone(&self.generation);
        let expected = generation.load(Ordering::Acquire);
        let native_reads = Arc::clone(&self.native_reads);
        Ok(move || {
            if let Some(backend) = backend {
                let mut backend = backend.lock().unwrap();
                // A newer playback request has already unloaded the old file.
                if generation.load(Ordering::Acquire) == expected {
                    backend.stop()?;
                    backend.unload_file();
                }
            }
            drop(handoff);
            if let Some(mut slot) = prepared {
                if let Some(worker) = slot.worker.take() {
                    let _ = worker.join();
                }
                drop(slot);
            }
            // Wait out an already-running probe or detached prefix read. Queued
            // readers check their generation/cancel flag under the same lock.
            drop(native_reads.write().unwrap());
            Ok(())
        })
    }

    pub fn finish_local_mutation(&mut self) {
        self.mutating_file = None;
    }

    pub fn cancel_gapless(&mut self) {
        if let Some(mut prebuf) = self.gapless.take() {
            if let Some(backend) = &self.backend {
                backend.lock().unwrap().cancel_prefix();
            }
            prebuf.stop_and_free();
        }
    }

    pub fn prepare_gapless(
        &mut self,
        source_url: &str,
        cached: Option<crate::search::ResolvedStream>,
        _known_duration: Option<f64>,
    ) {
        let trimmed = source_url.trim();
        if trimmed.is_empty() || self.file_is_mutating(source_url) {
            self.cancel_gapless();
            return;
        }
        if !self.is_playing || self.paused {
            self.cancel_gapless();
            return;
        }
        if self
            .gapless
            .as_ref()
            .is_some_and(|prebuf| prebuf.source_url == source_url)
        {
            return;
        }
        self.cancel_gapless();

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_gen = Arc::new(AtomicU64::new(0));
        let sink = Arc::new(GaplessSink::new(
            cached
                .as_ref()
                .and_then(|s| s.container_fmt.as_deref())
                .is_some(),
        ));
        let stream_slot = Arc::new(Mutex::new(None));
        let resolved_slot = Arc::new(Mutex::new(cached.clone()));

        let native_reads = Arc::clone(&self.native_reads);
        let worker_url = source_url.to_string();
        let loudness_norm = self.loudness_norm;
        let worker_cancel = Arc::clone(&cancel);
        let worker_gen = Arc::clone(&cancel_gen);
        let worker_sink = Arc::clone(&sink);
        let worker_stream = Arc::clone(&stream_slot);
        let worker_resolved = Arc::clone(&resolved_slot);

        let worker = thread::Builder::new()
            .name("fp-gapless".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                if worker_cancel.load(Ordering::Acquire) {
                    return;
                }
                if !loudness_norm && audio_ffmpeg::is_native_miniaudio_ext(&worker_url) {
                    let _read = native_reads.read().unwrap();
                    if worker_cancel.load(Ordering::Acquire) {
                        return;
                    }
                    let Ok(mut decoder) = audio_miniaudio::Decoder::open(&worker_url) else {
                        return;
                    };
                    let mut buf = vec![0.0; GAPLESS_PREBUFFER_SAMPLES];
                    let count = decoder.read_prefix(&mut buf);
                    if count != 0 && !worker_cancel.load(Ordering::Acquire) {
                        buf.truncate(count);
                        let mut inner = worker_sink.inner.lock().unwrap();
                        if matches!(inner.state, GaplessSinkState::Prebuffering { .. }) {
                            inner.state = GaplessSinkState::Prebuffering { buf };
                            inner.native = Some(decoder);
                            inner.saw_pcm = true;
                            inner.eof = count < GAPLESS_PREBUFFER_SAMPLES;
                        }
                    }
                    // If cancellation detached this worker, release its last sink
                    // reference before leaving the native read barrier.
                    drop(worker_sink);
                    return;
                }
                let resolved = match cached {
                    Some(stream) => stream,
                    None if audio_ffmpeg::needs_ytdlp_resolve(&worker_url) => {
                        let res = crate::search::try_resolve_fast_only(
                            &worker_url,
                            Some((&worker_gen, 0)),
                        );
                        trim_allocator();
                        match res {
                            Some(stream) => stream,
                            None => return,
                        }
                    }
                    None => crate::search::ResolvedStream {
                        url: worker_url.clone(),
                        ..Default::default()
                    },
                };
                if worker_cancel.load(Ordering::Acquire) {
                    return;
                }
                worker_sink.set_had_container_fmt(resolved.container_fmt.is_some());
                *worker_resolved.lock().unwrap() = Some(resolved.clone());

                if worker_cancel.load(Ordering::Acquire) {
                    return;
                }
                let push_sink = Arc::clone(&worker_sink);
                let mut cached_target = None;
                let eof_sink = Arc::clone(&worker_sink);
                let err_sink = Arc::clone(&worker_sink);
                let err_url = worker_url.clone();
                let spawn_result = FfmpegPcmStream::spawn_with_headers(
                    resolved.url,
                    0.0,
                    Some(StreamHeaders {
                        is_live: resolved.is_live,
                        user_agent: resolved.user_agent,
                        referer: resolved.referer,
                        container_fmt: resolved.container_fmt,
                        loudness_norm,
                    }),
                    move |samples| push_sink.push_pcm(samples, &mut cached_target),
                    || {},
                    move || eof_sink.on_eof(),
                    move |error| err_sink.on_error(error, &err_url),
                );
                match spawn_result {
                    Ok(stream) => {
                        let mut slot = worker_stream.lock().unwrap();
                        if worker_cancel.load(Ordering::Acquire) {
                            drop(slot);
                            let mut s = stream;
                            s.stop();
                        } else {
                            *slot = Some(stream);
                        }
                    }
                    Err(error) => {
                        worker_sink.on_error(StreamError::Other(error), &worker_url);
                    }
                }
            })
            .ok();

        if worker.is_some() {
            self.gapless = Some(GaplessPrebuffer {
                prepared_at: Instant::now(),
                source_url: source_url.to_string(),
                cancel,
                cancel_gen,
                sink,
                stream: stream_slot,
                resolved: resolved_slot,
                worker,
            });
        }
    }

    fn arm_gapless(&self) {
        let (Some(slot), Some(backend)) = (&self.gapless, &self.backend) else {
            return;
        };
        // Until the recovery window closes, HTTP EOF must retry this track.
        if self.active_http()
            && self.network_retries < MAX_NETWORK_RETRIES
            && premature_eof(self.position, self.duration)
        {
            return;
        }
        let fresh = slot.fresh();
        let stream_ready = slot.stream.lock().unwrap().is_some();
        let inner = slot.sink.inner.lock().unwrap();
        if !fresh || inner.error.is_some() {
            backend.lock().unwrap().cancel_prefix();
            return;
        }
        if let GaplessSinkState::Prebuffering { buf } = &inner.state {
            // Freeze the exact prefix that attach() will skip. A partial buffer
            // can still grow unless the producer has finished.
            if (stream_ready || inner.native.is_some())
                && !buf.is_empty()
                && (buf.len() == GAPLESS_PREBUFFER_SAMPLES || inner.eof)
            {
                backend.lock().unwrap().prepare_prefix(buf);
            }
        }
    }

    fn transitioned(&self) -> bool {
        self.backend
            .as_ref()
            .is_some_and(|b| b.lock().unwrap().transitioned())
    }

    fn take_ready_gapless(&mut self, source_url: &str) -> Option<GaplessPrebuffer> {
        let matches = self
            .gapless
            .as_ref()
            .is_some_and(|prebuf| prebuf.source_url == source_url);
        if !matches {
            self.cancel_gapless();
            return None;
        }
        let ready = self.gapless.as_ref().is_some_and(|prebuf| {
            prebuf.fresh()
                && (prebuf.stream.lock().unwrap().is_some()
                    || (!self.file_loaded
                        && self.transitioned()
                        && prebuf.sink.inner.lock().unwrap().native.is_some()))
                && prebuf.sink.is_ready_for_handoff()
        });
        if ready {
            self.gapless.take()
        } else {
            self.cancel_gapless();
            None
        }
    }

    #[allow(dead_code)]
    pub fn play(&mut self, url: &str) {
        self.play_with_cached(url, None, None);
    }

    pub fn allow_alternate(&mut self, track: &crate::types::Track) {
        if track.url == self.current_url && !track.title.trim().is_empty()
            && crate::search::extract_youtube_video_id(&track.url).is_some()
        {
            self.alternate_target = Some(track.clone());
        }
    }

    fn take_alternate(&mut self, error: &str) -> Option<crate::types::Track> {
        let lower = error.to_ascii_lowercase();
        if audio_ffmpeg::retryable_ytdlp_error(error)
            || ["video unavailable", "video is unavailable", "not available in your country",
                "drm protected", "private video", "no playable formats"]
                .iter().any(|reason| lower.contains(reason))
        {
            return self.alternate_target.take();
        }
        None
    }

    pub fn play_with_cached(
        &mut self,
        source_url: &str,
        cached: Option<crate::search::ResolvedStream>,
        known_duration: Option<f64>,
    ) {
        if source_url.trim().is_empty() || self.file_is_mutating(source_url) {
            return;
        }
        self.light_sleeping = false;
        self.activity_generation = self.activity_generation.wrapping_add(1);
        // A failed prebuffer has no PCM to hand off, but its URL must not be reopened.
        let forbidden = self.gapless.as_ref().and_then(|slot| {
            if slot.source_url == source_url
                && audio_ffmpeg::needs_ytdlp_resolve(source_url)
                && slot
                    .sink
                    .inner
                    .lock()
                    .unwrap()
                    .error
                    .as_ref()
                    .is_some_and(StreamError::is_http_forbidden)
            {
                slot.resolved.lock().unwrap().clone()
            } else {
                None
            }
        });
        let gapless_handoff = self.take_ready_gapless(source_url);
        // A manual skip can race the callback before its old EOF has been
        // consumed. Only the TrackFinished path may adopt a running prefix.
        let continuing = !self.file_loaded && gapless_handoff.is_some() && self.transitioned();
        self.reset_track(continuing);
        self.duration = known_duration
            .filter(|duration| duration.is_finite() && *duration > 0.0)
            .unwrap_or(0.0);
        *self.resolved_stream.lock().unwrap() = cached;
        self.use_pipe_fallback.store(false, Ordering::Release);
        self.container_fmt_retried = false;
        self.current_url = source_url.to_string();
        self.autoplay_on_load = true;
        self.is_playing = false;
        self.paused = false;
        if let Err(error) = self.initialize_backend() {
            self.autoplay_on_load = false;
            self.current_url.clear();
            if let Some(mut prebuf) = gapless_handoff {
                prebuf.stop_and_free();
            }
            self.load_events()
                .send(EngineEvent::Update(AudioUpdate::Error(error)));
            return;
        }

        if let Some(stream) = forbidden {
            *self.resolved_stream.lock().unwrap() = Some(stream);
            self.load_events().send(EngineEvent::HttpForbidden {
                tier: 0,
                message: "Gapless stream forbidden".into(),
            });
            return;
        }

        if let Some(mut prebuf) = gapless_handoff {
            let backend = self.backend.as_ref().map(Arc::clone).unwrap();
            let events = self.load_events();
            let target = (Arc::clone(&backend), events.clone(), Arc::clone(&self.tick));
            // Hold `backend` across `pcm_reset` -> `attach` -> `pcm_push` so the woken
            // FFmpeg thread cannot race ahead of the pre-buffered samples or reset.
            let attached = {
                let mut guard = backend.lock().unwrap();
                let prepared = if continuing {
                    let native = prebuf.sink.inner.lock().unwrap().native.take();
                    guard.adopt_prefix(native)
                } else {
                    guard.pcm_reset();
                    guard.mode() == FP_MA_MODE_PCM
                };
                let res = prepared.then(|| prebuf.sink.attach(target)).flatten();
                if let Some((buf, eof, _had_container_fmt)) = res {
                    let mut offset = if continuing { buf.len() } else { 0 };
                    while offset < buf.len() {
                        let pushed = guard.pcm_push(&buf[offset..]).unwrap_or(0);
                        if pushed == 0 {
                            break;
                        }
                        offset += pushed;
                    }
                    self.stream_spawned.store(true, Ordering::Release);
                    if eof && guard.mode() == FP_MA_MODE_PCM {
                        events.mark_eof(&mut guard);
                    } else if audio_ffmpeg::is_http_url(source_url) {
                        self.gapless_handoff_baseline_bytes =
                            self.pcm_bytes_seen.load(Ordering::Acquire);
                        self.gapless_handoff_deadline = Some(
                            Instant::now()
                                + Duration::from_secs_f64(GAPLESS_HANDOFF_PCM_TIMEOUT_SECS),
                        );
                    }
                    drop(guard);
                    drop(buf);
                    trim_allocator();
                    true
                } else {
                    false
                }
            };
            if attached {
                if let Some(resolved) = prebuf.resolved.lock().unwrap().clone() {
                    if self.duration <= 0.0 {
                        if let Some(dur) = resolved.duration_secs.filter(|d| *d > 0) {
                            self.duration = dur as f64;
                            events.send(EngineEvent::Update(AudioUpdate::Duration(dur as f64)));
                        }
                    }
                    *self.resolved_stream.lock().unwrap() = Some(resolved);
                }
                self.handoff_stream = prebuf.stream.lock().unwrap().take();
                if continuing {
                    self.file_loaded = true;
                    self.is_playing = true;
                    self.last_pcm_activity = Some(Instant::now());
                    self.set_ticking(true, false);
                    if audio_ffmpeg::is_native_miniaudio_ext(source_url) && !self.loudness_norm {
                        self.probe_native_duration();
                    }
                    if let Some(idx) = self
                        .resolved_stream
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(|s| s.client_idx)
                    {
                        crate::search::confirm_yt_client(idx);
                    }
                    events.send(EngineEvent::Update(AudioUpdate::PlayState(true)));
                } else {
                    events.send(EngineEvent::FileLoaded);
                }
                return;
            }
            prebuf.stop_and_free();
        }

        if !self.loudness_norm && audio_ffmpeg::is_native_miniaudio_ext(source_url) {
            let result = {
                let mut backend = self.backend.as_ref().unwrap().lock().unwrap();
                backend.load_file(source_url)
            };
            let events = self.load_events();
            match result {
                Ok(()) => {
                    events.send(EngineEvent::FileLoaded);
                    self.probe_native_duration();
                }
                Err(error) => events.send(EngineEvent::Update(AudioUpdate::Error(error))),
            }
        } else {
            self.spawn_loader(0.0, true, LoadTier::Fast);
        }
    }

    fn probe_native_duration(&self) {
        if self.duration.is_finite() && self.duration > 0.0 {
            return;
        }
        let events = self.load_events();
        let path = self.current_url.clone();
        let native_reads = Arc::clone(&self.native_reads);
        let _ = LoaderQueue::submit(
            &self.loaders,
            Box::new(move || {
                let _read = native_reads.read().unwrap();
                if !events.is_current() {
                    return;
                }
                if let Ok(mut decoder) = audio_miniaudio::Decoder::open(&path) {
                    let duration = decoder.duration();
                    // Release the Windows file handle before notifying the UI.
                    drop(decoder);
                    if duration.is_finite() && duration > 0.0 {
                        events.send(EngineEvent::Update(AudioUpdate::Duration(duration)));
                    }
                }
            }),
        );
    }

    fn spawn_loader(&mut self, start_sec: f64, probe: bool, tier: LoadTier) {
        self.set_ticking(false, self.autoplay_on_load && !self.paused);
        let spawned = Arc::clone(&self.stream_spawned);
        let seek_progress = (start_sec > 0.0).then(|| Arc::clone(&self.seek_bytes));
        let Some(backend) = self.backend.as_ref().map(Arc::clone) else {
            return;
        };
        let input = self.alternate_url.as_ref().unwrap_or(&self.current_url).clone();
        let source_url = input.clone();
        let cached = self
            .resolved_stream
            .lock()
            .unwrap()
            .clone()
            .filter(|stream| crate::cache::is_stream_url_fresh(&stream.url));
        let resolved_cache = Arc::clone(&self.resolved_stream);
        let tick = Arc::clone(&self.tick);
        let events = self.load_events();
        let has_duration = self.duration > 0.0;
        let loudness_norm = self.loudness_norm;
        let pipe_retried = self.pipe_retried;
        let rejected = self.rejected_clients;
        self.start_loader(move |active_pid| {
            if !events.is_current() {
                return None;
            }
            let from_cache = cached.is_some();
            let youtube = crate::search::extract_youtube_video_id(&input).is_some();
            let resolved = match tier {
                LoadTier::YtdlpPipe => None,
                LoadTier::Fast if from_cache => cached,
                LoadTier::Fast if !audio_ffmpeg::needs_ytdlp_resolve(&input) => {
                    Some(crate::search::ResolvedStream {
                        url: input.clone(),
                        ..Default::default()
                    })
                }
                LoadTier::Fast | LoadTier::FreshYtdlp => {
                    let generation = Some((&*events.generation, events.expected));
                    let result = if tier == LoadTier::Fast {
                        crate::search::resolve_stream_with_generation(
                            rejected,
                            &input,
                            &active_pid,
                            generation,
                        )
                    } else {
                        crate::search::resolve_stream_via_ytdlp_with_generation(
                            &input,
                            &active_pid,
                            generation,
                        )
                    };
                    trim_allocator();
                    match result {
                        Ok(stream) => Some(stream),
                        Err(error) => {
                            events.send(resolver_error(youtube, error));
                            return None;
                        }
                    }
                }
            };
            if let Some(stream) = resolved.as_ref() {
                if let Some(duration) = stream
                    .duration_secs
                    .filter(|duration| *duration > 0 && (probe || !has_duration))
                {
                    events.send(EngineEvent::Update(AudioUpdate::Duration(duration as f64)));
                }
                if tier == LoadTier::Fast && probe && !audio_ffmpeg::is_http_url(&stream.url) {
                    if let Some(duration) = audio_ffmpeg::probe_duration_cancellable(
                        &stream.url,
                        &active_pid,
                        Some((&events.generation, events.expected)),
                    ) {
                        if duration > 0.0 {
                            events.send(EngineEvent::Update(AudioUpdate::Duration(duration)));
                        }
                    }
                }
                let mut cache = resolved_cache.lock().unwrap();
                if !events.is_current() {
                    return None;
                }
                *cache = Some(stream.clone());
            }

            // The worker owns its stream through teardown, even if cancelled during spawn.
            if !events.is_current() {
                return None;
            }
            {
                let mut backend = backend.lock().unwrap();
                if !events.is_current() {
                    return None;
                }
                backend.pcm_reset();
                if backend.mode() != FP_MA_MODE_PCM {
                    events.send(EngineEvent::Update(AudioUpdate::Error(
                        "Failed to initialize PCM buffer".into(),
                    )));
                    return None;
                }
            }
            let eof_backend = Arc::clone(&backend);
            let ready_sent = Arc::new(AtomicBool::new(false));
            let push_ready_sent = Arc::clone(&ready_sent);
            let saw_pcm = Arc::new(AtomicBool::new(false));
            let push_saw_pcm = Arc::clone(&saw_pcm);
            let err_saw_pcm = Arc::clone(&saw_pcm);
            let had_container_fmt = resolved
                .as_ref()
                .and_then(|s| s.container_fmt.as_deref())
                .is_some();
            let push_events = events.clone();
            let ready_events = events.clone();
            let eof_events = events.clone();
            let error_events = events.clone();
            let tier_num = match tier {
                LoadTier::Fast
                    if !from_cache
                        && youtube
                        && resolved.as_ref().is_some_and(|s| s.client_idx.is_none()) =>
                {
                    1
                }
                LoadTier::Fast => 0,
                LoadTier::FreshYtdlp => 1,
                LoadTier::YtdlpPipe => 2,
            };
            let push_pcm = move |samples: &[f32]| {
                if !samples.is_empty() {
                    push_saw_pcm.store(true, Ordering::Release);
                }
                if push_ready_sent.load(Ordering::Acquire) {
                    let (state, wake) = &*tick;
                    let state = wake
                        .wait_while(state.lock().unwrap(), |state| {
                            !state.playing && !state.shutdown && push_events.is_current()
                        })
                        .unwrap();
                    drop(state);
                }
                let backend = backend.lock().unwrap();
                push_events.push_pcm(&backend, samples)
            };
            let on_ready = move || {
                ready_sent.store(true, Ordering::Release);
                ready_events.send(EngineEvent::FileLoaded);
            };
            let on_eof = move || {
                let mut backend = eof_backend.lock().unwrap();
                eof_events.mark_eof(&mut backend);
                drop(backend);
                eof_events.wakeup();
            };
            let on_error = move |error: StreamError| {
                dispatch_stream_error(
                    &error_events,
                    error,
                    tier_num,
                    &source_url,
                    err_saw_pcm.load(Ordering::Acquire),
                    had_container_fmt,
                );
            };
            let stream = if tier == LoadTier::YtdlpPipe {
                FfmpegPcmStream::spawn_ytdlp_piped_ffmpeg_with_loudness(
                    input,
                    start_sec,
                    loudness_norm,
                    pipe_retried,
                    seek_progress,
                    push_pcm,
                    on_ready,
                    on_eof,
                    on_error,
                )
            } else {
                let stream = resolved.unwrap();
                FfmpegPcmStream::spawn_with_headers(
                    stream.url,
                    start_sec,
                    Some(StreamHeaders {
                        is_live: stream.is_live,
                        user_agent: stream.user_agent,
                        referer: stream.referer,
                        container_fmt: stream.container_fmt,
                        loudness_norm,
                    }),
                    push_pcm,
                    on_ready,
                    on_eof,
                    on_error,
                )
            };
            match stream {
                Ok(stream) if events.is_current() => {
                    spawned.store(true, Ordering::Release);
                    // The control worker joins us and owns teardown after cancellation.
                    return Some(stream);
                }
                Ok(_) => {}
                Err(error) => events.send(EngineEvent::Update(AudioUpdate::Error(error))),
            }
            None
        });
    }

    fn start_loader<F>(&mut self, load: F)
    where
        F: FnOnce(Arc<Mutex<Option<u32>>>) -> Option<FfmpegPcmStream> + Send + 'static,
    {
        let control_events = self.load_events();
        let (cancel, cancelled) = mpsc::channel();
        let job = Box::new(move || {
            if !control_events.is_current() {
                return;
            }
            let active_pid = Arc::new(Mutex::new(None));
            let cancel_pid = Arc::clone(&active_pid);
            let loader = thread::Builder::new()
                .name("fp-loader".into())
                .stack_size(512 * 1024)
                .spawn(move || load(active_pid));
            match loader {
                Ok(loader) => {
                    // Dropping the UI sender wakes us even during HTTP I/O. Process killing,
                    // loader join and the returned stream's reader join all stay off the UI.
                    let _ = cancelled.recv();
                    crate::child_guard::cancel_async(&cancel_pid);
                    drop(loader.join());
                }
                Err(error) => control_events.send(EngineEvent::Update(AudioUpdate::Error(
                    format!("Failed to start audio loader: {error}"),
                ))),
            }
        });
        match LoaderQueue::submit(&self.loaders, job) {
            Ok(()) => {
                self.loader = Some(());
                self.loader_control = Some(cancel);
            }
            Err(error) => self
                .load_events()
                .send(EngineEvent::Update(AudioUpdate::Error(format!(
                    "Failed to start audio loader: {error}"
                )))),
        }
    }

    pub fn toggle_play_pause(&mut self) {
        self.set_paused(self.is_playing || self.autoplay_on_load);
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.activity_generation = self.activity_generation.wrapping_add(1);
        if !paused && self.wake_from_light_sleep(true, None) {
            return;
        }
        if self.current_url.is_empty() {
            return;
        }
        if paused {
            self.cancel_gapless();
            self.gapless_handoff_deadline = None;
        }
        self.last_pcm_activity = (!paused).then(Instant::now);
        let was_paused = self.paused;
        let was_playing = self.is_playing;
        self.autoplay_on_load = !paused;
        self.paused = paused;
        if self.file_loaded {
            self.resolve_file_loaded_autoplay();
        } else {
            self.is_playing = false;
            if let Some(backend) = &self.backend {
                let result = backend.lock().unwrap().stop();
                if let Err(error) = result {
                    self.load_events()
                        .send(EngineEvent::Update(AudioUpdate::Error(error)));
                }
            }
            self.set_ticking(false, !paused && self.loader.is_some());
        }
        let events = self.load_events();
        if was_paused != self.paused {
            events.send(EngineEvent::Update(AudioUpdate::Paused));
            if !paused && !self.file_loaded && self.loader.is_some() {
                events.send(EngineEvent::Update(AudioUpdate::Buffering(true)));
            }
        }
        if was_playing != self.is_playing {
            events.send(EngineEvent::Update(AudioUpdate::PlayState(self.is_playing)));
        }
    }

    pub fn resolve_file_loaded_autoplay(&mut self) -> bool {
        self.file_loaded = true;
        self.paused = !self.autoplay_on_load;
        self.is_playing = self.autoplay_on_load;
        let result = if let Some(backend) = &self.backend {
            let mut backend = backend.lock().unwrap();
            if self.autoplay_on_load {
                backend.start()
            } else {
                backend.stop()
            }
        } else {
            Ok(())
        };
        if let Err(error) = result {
            self.is_playing = false;
            self.autoplay_on_load = false;
            self.load_events()
                .send(EngineEvent::Update(AudioUpdate::Error(error)));
        }
        self.last_pcm_activity = self.is_playing.then(Instant::now);
        self.set_ticking(self.is_playing, false);
        self.is_playing
    }

    fn cancel_pending(&mut self) {
        // Publish the generation change under the same lock as a resolved URL.
        // Seeks and retries can retain the last valid result, never a late one.
        let resolved = {
            let mut slot = self.resolved_stream.lock().unwrap();
            self.generation.fetch_add(1, Ordering::AcqRel);
            slot.take()
        };
        self.set_ticking(false, false);
        self.loaders.lock().unwrap().pending = None;
        self.loader = None;
        self.loader_control = None;
        retire_stream(self.handoff_stream.take());
        self.resolved_stream = Arc::new(Mutex::new(resolved));
        self.stream_spawned = Arc::new(AtomicBool::new(false));
        self.producer_eof = Arc::new(AtomicBool::new(false));
        self.pcm_bytes_seen = Arc::new(AtomicU64::new(0));
        self.seek_bytes = Arc::default();
        self.last_seek_bytes = 0;
        self.last_observed_pcm_bytes = 0;
        self.last_pcm_activity = None;
        self.gapless_handoff_deadline = None;
    }

    pub fn stop(&mut self) {
        self.activity_generation = self.activity_generation.wrapping_add(1);
        self.reset_track(false);
    }

    fn reset_track(&mut self, continuing: bool) {
        self.light_sleeping = false;
        self.sleep_resume_url.clear();
        self.offline_source = None;
        self.network_retries = 0;
        self.cancel_pending();
        self.cancel_gapless();
        if let Some(backend) = self.backend.as_ref().filter(|_| !continuing) {
            let mut backend = backend.lock().unwrap();
            let _ = backend.stop();
            backend.unload_file();
        }
        self.resolved_stream.lock().unwrap().take();
        self.use_pipe_fallback.store(false, Ordering::Release);
        self.container_fmt_retried = false;
        self.pipe_retried = false;
        self.alternate_target = None;
        self.alternate_url = None;
        self.rejected_clients = 0;
        self.file_loaded = false;
        self.pcm_seek_offset = 0.0;
        self.current_url.clear();
        self.position = 0.0;
        self.duration = 0.0;
        self.is_playing = false;
        self.paused = false;
        self.autoplay_on_load = false;
        trim_allocator();
    }

    pub fn seek_absolute(&mut self, seconds: f64) {
        if self.current_url.is_empty() || !seconds.is_finite() {
            return;
        }
        self.activity_generation = self.activity_generation.wrapping_add(1);
        if self.wake_from_light_sleep(!self.paused, Some(seconds)) {
            return;
        }
        self.cancel_gapless();
        let target = if self.duration > 0.0 {
            seconds.clamp(0.0, self.duration)
        } else {
            seconds.max(0.0)
        };
        let mode = self
            .backend
            .as_ref()
            .map(|backend| backend.lock().unwrap().mode());
        if mode == Some(FP_MA_MODE_FILE) {
            let result = self
                .backend
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .seek_seconds(target, self.autoplay_on_load && !self.paused);
            if let Err(error) = result {
                self.load_events()
                    .send(EngineEvent::Update(AudioUpdate::Error(error)));
                return;
            }
        } else {
            // This also cancels resolution/probing when seeking before the first PCM arrives.
            self.cancel_pending();
            self.file_loaded = false;
            self.is_playing = false;
            self.pcm_seek_offset = target;
            if let Some(backend) = &self.backend {
                backend.lock().unwrap().pcm_reset();
            }
            let tier = if self.use_pipe_fallback.load(Ordering::Acquire) {
                LoadTier::YtdlpPipe
            } else {
                LoadTier::Fast
            };
            self.spawn_loader(target, self.duration <= 0.0, tier);
        }
        self.position = target;
        self.load_events()
            .send(EngineEvent::Update(AudioUpdate::Position(target)));
    }

    pub fn seek_relative(&mut self, delta: f64) {
        self.seek_absolute(self.position + delta);
    }

    pub fn set_loudness_norm(&mut self, enabled: bool) {
        if self.loudness_norm != enabled {
            self.cancel_gapless();
        }
        self.loudness_norm = enabled;
    }

    pub fn set_volume(&mut self, vol: i32) {
        self.volume = vol.clamp(0, 100);
        if let Some(backend) = &self.backend {
            backend
                .lock()
                .unwrap()
                .set_volume(crate::eq::perceptual_volume_gain(
                    self.volume as f32 / 100.0,
                ));
        }
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat_mode = self.repeat_mode.next();
        self.repeat_mode
    }

    fn active_http(&self) -> bool {
        !self.paused && self.autoplay_on_load && audio_ffmpeg::is_http_url(&self.current_url)
    }

    fn reload_pcm(&mut self, resume_at: f64, tier: LoadTier) {
        self.cancel_gapless();
        self.use_pipe_fallback
            .store(tier == LoadTier::YtdlpPipe, Ordering::Release);
        if let Some(backend) = &self.backend {
            backend.lock().unwrap().pcm_reset();
        }
        self.position = resume_at;
        self.pcm_seek_offset = resume_at;
        self.file_loaded = false;
        self.is_playing = false;
        self.spawn_loader(resume_at, self.duration <= 0.0, tier);
    }

    fn restart_stream(&mut self, resume_at: f64, tier: LoadTier) -> Vec<AudioUpdate> {
        self.cancel_pending();
        self.resolved_stream.lock().unwrap().take();
        self.reload_pcm(resume_at, tier);
        vec![
            AudioUpdate::CacheInvalidated(self.current_url.clone()),
            AudioUpdate::Buffering(true),
        ]
    }

    fn recover_network_stream(&mut self, resume_at: f64, reason: &str) -> Vec<AudioUpdate> {
        if !self.active_http() {
            return Vec::new();
        }
        if let Some(tier) = retry_tier(&self.current_url, self.network_retries) {
            self.network_retries += 1;
            self.restart_stream(resume_at, tier)
        } else {
            self.stop();
            vec![
                AudioUpdate::PlayState(false),
                AudioUpdate::Error(reason.into()),
            ]
        }
    }

    fn check_stream_progress(&mut self, now: Instant) -> Vec<AudioUpdate> {
        if !self.active_http() {
            return Vec::new();
        }
        let bytes = self.pcm_bytes_seen.load(Ordering::Acquire);
        let eof = self.producer_eof.load(Ordering::Acquire);
        // pipe:0 must decode and discard the prefix before producing PCM. Bound
        // credit to 1 MiB per requested second and stop at the first PCM frame.
        if bytes == 0 && self.pcm_seek_offset > 0.0 {
            let limit = (self.pcm_seek_offset.ceil() * 1_048_576.0) as u64;
            let seek = self.seek_bytes.load(Ordering::Acquire).min(limit);
            if seek > self.last_seek_bytes {
                self.last_seek_bytes = seek;
                self.last_pcm_activity = Some(now);
            }
        }
        if bytes > self.last_observed_pcm_bytes {
            self.last_observed_pcm_bytes = bytes;
            self.last_pcm_activity = Some(now);
        }
        if eof || bytes > self.gapless_handoff_baseline_bytes {
            self.gapless_handoff_deadline = None;
        } else if self
            .gapless_handoff_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            return self.restart_stream(self.position, LoadTier::Fast);
        }
        if !eof && (self.file_loaded || self.stream_spawned.load(Ordering::Acquire)) {
            let last = *self.last_pcm_activity.get_or_insert(now);
            if now.saturating_duration_since(last).as_secs_f64() > STREAM_STALL_TIMEOUT_SECS {
                return self.recover_network_stream(self.position, "Stream stalled");
            }
        }
        Vec::new()
    }

    fn handle_eof(&mut self) -> Vec<AudioUpdate> {
        if self.transitioned() {
            // The UI selects the actual next track and play_with_cached adopts
            // only an exact match. Do not stop or flush the callback here.
            self.file_loaded = false;
            self.is_playing = false;
            return vec![AudioUpdate::TrackFinished];
        }
        if self.active_http()
            && premature_eof(self.position, self.duration)
            && self.network_retries < MAX_NETWORK_RETRIES
        {
            return self.recover_network_stream(self.position, "Premature EOF");
        }
        self.cancel_pending();
        if let Some(backend) = &self.backend {
            backend.lock().unwrap().unload_file();
        }
        self.file_loaded = false;
        self.is_playing = false;
        self.paused = false;
        self.autoplay_on_load = false;
        self.current_url.clear();
        trim_allocator();
        vec![AudioUpdate::PlayState(false), AudioUpdate::TrackFinished]
    }

    pub fn drain_events(&mut self) -> Vec<AudioUpdate> {
        if self.backend.as_ref().is_some_and(|b| b.lock().unwrap().device_lost()) {
            self.stop();
            self.backend.as_ref().unwrap().lock().unwrap().release_device();
            return vec![AudioUpdate::PlayState(false), AudioUpdate::Error(
                "Audio output disconnected. Reconnect it and press Play to retry.".into(),
            )];
        }
        let mut updates = Vec::new();
        while let Ok((generation, event)) = self.event_rx.try_recv() {
            if generation != self.generation.load(Ordering::Acquire) {
                continue;
            }
            match event {
                EngineEvent::FileLoaded => {
                    self.loader = None;
                    if let Some(idx) = self
                        .resolved_stream
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(|s| s.client_idx)
                    {
                        crate::search::confirm_yt_client(idx);
                    }
                    let playing = self.resolve_file_loaded_autoplay();
                    updates.push(AudioUpdate::PlayState(playing));
                }
                EngineEvent::Update(AudioUpdate::Duration(duration)) => {
                    self.duration = duration;
                    updates.push(AudioUpdate::Duration(duration));
                }
                EngineEvent::StreamError(error) if self.active_http() => {
                    let resume_at = if self.file_loaded {
                        self.position
                    } else {
                        self.pcm_seek_offset
                    };
                    updates.extend(self.recover_network_stream(resume_at, &error));
                }
                EngineEvent::PipeRetry(_) if !self.pipe_retried => {
                    let resume_at = if self.file_loaded {
                        self.position
                    } else {
                        self.pcm_seek_offset
                    };
                    self.cancel_pending();
                    if !self.use_pipe_fallback.load(Ordering::Acquire) {
                        // A failed resolver goes straight to the alternate-client pipe.
                        self.resolved_stream.lock().unwrap().take();
                        updates.push(AudioUpdate::CacheInvalidated(self.current_url.clone()));
                    }
                    self.pipe_retried = true;
                    self.reload_pcm(resume_at, LoadTier::YtdlpPipe);
                }
                EngineEvent::Alternate(url) => {
                    self.cancel_pending();
                    self.alternate_url = Some(url);
                    self.rejected_clients = 0;
                    self.pipe_retried = false;
                    self.container_fmt_retried = false;
                    self.reload_pcm(self.pcm_seek_offset, LoadTier::Fast);
                }
                EngineEvent::Update(AudioUpdate::Error(error)) if self.light_sleeping => {
                    // A failed device initialization must leave Play retryable at the saved cursor.
                    updates.push(AudioUpdate::PlayState(false));
                    updates.push(AudioUpdate::Error(error));
                }
                EngineEvent::PipeRetry(error)
                | EngineEvent::StreamError(error)
                | EngineEvent::Update(AudioUpdate::Error(error)) => {
                    if let Some(track) = self.take_alternate(&error) {
                        self.cancel_pending();
                        self.resolved_stream.lock().unwrap().take();
                        updates.push(AudioUpdate::CacheInvalidated(self.current_url.clone()));
                        let events = self.load_events();
                        self.start_loader(move |_| {
                            let url = crate::search::alternate_upload(
                                &track, &events.generation, events.expected,
                            );
                            events.send(match url {
                                Some(url) => EngineEvent::Alternate(url),
                                None => EngineEvent::Update(AudioUpdate::Error(error)),
                            });
                            None
                        });
                        continue;
                    }
                    self.stop();
                    updates.push(AudioUpdate::PlayState(false));
                    updates.push(AudioUpdate::Error(error));
                }
                // FileLoaded may have been queued just before a resume request.
                EngineEvent::Update(AudioUpdate::Buffering(true))
                    if self.file_loaded || self.paused => {}
                EngineEvent::Update(update) => updates.push(update),
                EngineEvent::ContainerFmtRetry { message } => {
                    let had_fmt = self
                        .resolved_stream
                        .lock()
                        .unwrap()
                        .as_ref()
                        .and_then(|s| s.container_fmt.as_deref())
                        .is_some();
                    if self.container_fmt_retried || !had_fmt {
                        self.stop();
                        updates.push(AudioUpdate::PlayState(false));
                        updates.push(AudioUpdate::Error(message));
                        continue;
                    }
                    let resume_at = if self.file_loaded {
                        self.position
                    } else {
                        self.pcm_seek_offset
                    };
                    self.cancel_pending();
                    if let Some(resolved) = self.resolved_stream.lock().unwrap().as_mut() {
                        resolved.container_fmt = None;
                    }
                    self.container_fmt_retried = true;
                    let tier = if self.use_pipe_fallback.load(Ordering::Acquire) {
                        LoadTier::YtdlpPipe
                    } else {
                        LoadTier::Fast
                    };
                    self.reload_pcm(resume_at, tier);
                }
                EngineEvent::HttpForbidden { tier, message } => {
                    if tier > 1 {
                        self.stop();
                        updates.push(AudioUpdate::PlayState(false));
                        updates.push(AudioUpdate::Error(message));
                        continue;
                    }

                    let resume_at = if self.file_loaded {
                        self.position
                    } else {
                        self.pcm_seek_offset
                    };
                    self.cancel_pending();
                    let failed = self.resolved_stream.lock().unwrap().take();
                    updates.push(AudioUpdate::CacheInvalidated(self.current_url.clone()));
                    let next = if let Some(idx) = failed.and_then(|s| s.client_idx) {
                        crate::search::reject_yt_client(idx, &mut self.rejected_clients);
                        LoadTier::Fast
                    } else if tier == 0
                        && crate::search::extract_youtube_video_id(&self.current_url).is_some()
                    {
                        // Older caches did not record the client. Start a fresh rotation.
                        LoadTier::Fast
                    } else if tier == 0 {
                        LoadTier::FreshYtdlp
                    } else {
                        LoadTier::YtdlpPipe
                    };
                    self.reload_pcm(resume_at, next);
                }
            }
        }
        if self.file_loaded {
            if let Some(backend) = &self.backend {
                let (position, eof) = {
                    let backend = backend.lock().unwrap();
                    let offset = if backend.mode() == FP_MA_MODE_PCM {
                        self.pcm_seek_offset
                    } else {
                        0.0
                    };
                    (offset + backend.position(), backend.take_eof(self.paused))
                };
                if position != self.position {
                    self.position = position;
                    updates.push(AudioUpdate::Position(position));
                }
                if eof {
                    updates.extend(self.handle_eof());
                    return updates;
                }
            }
        }
        self.arm_gapless();
        updates.extend(self.check_stream_progress(Instant::now()));
        updates
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
        let (state, wake) = &*self.tick;
        state.lock().unwrap().shutdown = true;
        wake.notify_all();
        if let Some(tick) = self.tick_thread.take() {
            if tick.thread().id() != thread::current().id() {
                let _ = tick.join();
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn light_sleep_native_wake() {
        extern "C" {
            fn fp_ma_eq_is_allocated() -> i32;
        }
        let path = std::env::temp_dir().join(format!("fp-sleep-{}.wav", std::process::id()));
        std::fs::write(&path, short_wav()).unwrap();
        let mut engine = AudioEngine::new(|| {}).unwrap();
        engine.current_url = path.to_string_lossy().into_owned();
        engine.duration = 0.01;
        engine.position = 0.005;
        engine.paused = true;
        engine.repeat_mode = RepeatMode::All;
        let eq = crate::eq::EqConfig {
            enabled: true,
            bands: crate::eq::EqPreset::Rock.bands(),
            ..Default::default()
        };
        engine.set_eq(&eq);
        let has_audio_device = match engine.initialize_backend() {
            Ok(()) => {
                engine
                    .backend
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .load_file(path.to_str().unwrap())
                    .unwrap();
                engine.file_loaded = true;
                true
            }
            Err(_) => {
                engine.backend = Some(Arc::new(Mutex::new(
                    audio_miniaudio::AudioEngine::headless(),
                )));
                engine.set_eq(&eq);
                false
            }
        };
        assert_eq!(unsafe { fp_ma_eq_is_allocated() }, 1);
        assert!(engine.enter_light_sleep());
        assert!(engine.is_light_sleeping());
        assert_eq!(unsafe { fp_ma_eq_is_allocated() }, 0);
        assert_eq!(engine.position, 0.005);
        assert_eq!(engine.duration, 0.01);
        assert_eq!(engine.repeat_mode, RepeatMode::All);
        assert!(!engine.enter_light_sleep());
        if has_audio_device {
            engine.seek_absolute(27.0 / 48000.0);
            assert_eq!(engine.backend.as_ref().unwrap().lock().unwrap().position(), 27.0 / 48000.0);
            engine.seek_absolute(0.007);
            assert!(!engine.is_light_sleeping());
            assert!(engine.file_loaded);
            assert!(engine.paused);
            assert!(!engine.is_playing);
            assert_eq!(engine.position, 0.007);
            assert_eq!(unsafe { fp_ma_eq_is_allocated() }, 1);
            assert!(
                (engine.backend.as_ref().unwrap().lock().unwrap().position() - 0.007).abs()
                    < 1.0 / 48000.0
            );
            assert!(engine.enter_light_sleep());
        }
        engine.stop();
        assert!(!engine.is_light_sleeping());
        assert!(engine.current_url.is_empty());
        drop(engine);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn failed_device_wake_retains_snapshot_until_current_file_is_removed() {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        engine.current_url = "/tmp/paused.wav".into();
        engine.position = 3.125;
        engine.paused = true;
        assert!(engine.enter_light_sleep());
        engine.load_events().send(EngineEvent::Update(AudioUpdate::Error("device unavailable".into())));
        assert!(matches!(engine.drain_events().last(), Some(AudioUpdate::Error(_))));
        assert_eq!(engine.position, 3.125);
        assert!(engine.is_light_sleeping());
        engine.begin_local_mutation("/tmp/paused.wav").unwrap()().unwrap();
        assert!(!engine.wake_from_light_sleep(true, None));
        assert!(engine.current_url.is_empty());
    }

    #[test]
    fn sleep_suppression_and_stopped_wake_are_lazy() {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        engine.is_playing = true;
        assert!(!engine.enter_light_sleep());
        engine.is_playing = false;
        engine.autoplay_on_load = true;
        assert!(!engine.enter_light_sleep());
        engine.autoplay_on_load = false;
        assert!(engine.enter_light_sleep());
        assert!(engine.backend.is_none());
        assert!(engine.wake_from_light_sleep(false, None));
        assert!(engine.backend.is_none());
        assert!(!engine.wake_from_light_sleep(false, None));
    }

    #[test]
    fn light_sleep_cancels_paused_loader_but_not_active_buffering() {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        engine.paused = false;
        engine.autoplay_on_load = true;
        engine.loader = Some(());
        let generation = engine.generation.load(Ordering::Acquire);
        assert!(engine.is_buffering());
        assert!(!engine.enter_light_sleep());
        assert!(engine.loader.is_some());
        assert_eq!(engine.generation.load(Ordering::Acquire), generation);

        engine.paused = true;
        engine.autoplay_on_load = false;
        assert!(!engine.is_buffering());
        assert!(engine.enter_light_sleep());
        assert!(engine.loader.is_none());
        assert_eq!(engine.generation.load(Ordering::Acquire), generation + 1);
    }

    // Model an in-flight load without opening a device or starting subprocesses.
    fn loading_engine() -> AudioEngine {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        engine.current_url = "https://www.youtube.com/watch?v=abcdefghijk".into();
        engine.autoplay_on_load = true;
        engine
    }

    #[test]
    fn pipe_seek_progress_credits_only_the_prefix_and_keeps_the_stall_limit() {
        let mut engine = loading_engine();
        engine.pcm_seek_offset = 300.0;
        engine.stream_spawned.store(true, Ordering::Release);
        let start = Instant::now();
        for i in 0..4 {
            engine.seek_bytes.store(i * 1024, Ordering::Release);
            assert!(engine.check_stream_progress(start + Duration::from_secs(i * 7)).is_empty());
        }
        assert!(!engine.check_stream_progress(start + Duration::from_secs(30)).is_empty());
        assert_eq!(engine.network_retries, 1);
        assert_eq!(engine.seek_bytes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn stalled_loading_and_playing_streams_retry_twice_then_stop() {
        let mut engine = loading_engine();
        let url = engine.current_url.clone();
        let now = Instant::now();
        engine.position = 42.5;
        engine.duration = 180.0;
        assert_eq!(MAX_NETWORK_RETRIES, 2);
        assert_eq!(retry_tier(&url, 0), Some(LoadTier::FreshYtdlp));
        assert_eq!(retry_tier(&url, 1), Some(LoadTier::YtdlpPipe));
        assert_eq!(retry_tier(&url, 2), None);
        assert_eq!(
            retry_tier("https://cdn.test/a.mp3", 1),
            Some(LoadTier::Fast)
        );
        assert_eq!(retry_tier("/local/song.mp3", 0), None);
        for attempt in 0..=2 {
            engine.file_loaded = attempt > 0;
            engine.stream_spawned.store(true, Ordering::Release);
            engine.last_pcm_activity = Some(now);
            assert!(engine
                .check_stream_progress(now + Duration::from_secs(8))
                .is_empty());
            let updates = engine.check_stream_progress(now + Duration::from_millis(8001));
            if attempt == 2 {
                assert_eq!(
                    updates,
                    [
                        AudioUpdate::PlayState(false),
                        AudioUpdate::Error("Stream stalled".into())
                    ]
                );
                assert!(engine.current_url.is_empty());
                assert!(!engine.tick.0.lock().unwrap().buffering);
                assert_eq!(engine.network_retries, 0);
            } else {
                assert_eq!(
                    updates,
                    [
                        AudioUpdate::CacheInvalidated(url.clone()),
                        AudioUpdate::Buffering(true)
                    ]
                );
                assert_eq!(engine.network_retries, attempt + 1);
                assert_eq!(engine.pcm_seek_offset, 42.5);
                assert_eq!(engine.duration, 180.0);
                assert!(engine.tick.0.lock().unwrap().buffering);
                assert_eq!(
                    engine.use_pipe_fallback.load(Ordering::Acquire),
                    attempt == 1
                );
                let args = if attempt == 1 {
                    audio_ffmpeg::build_piped_ffmpeg_args(engine.pcm_seek_offset)
                } else {
                    audio_ffmpeg::build_ffmpeg_args(&url, engine.pcm_seek_offset)
                };
                assert!(args.windows(2).any(|w| w == ["-ss", "42.500"]));
            }
        }
    }

    #[test]
    fn pcm_progress_pause_resume_and_producer_eof_suspend_stall_detection() {
        let mut engine = loading_engine();
        engine.spawn_loader(0.0, true, LoadTier::Fast);
        assert!(engine.tick.0.lock().unwrap().buffering);
        engine.set_paused(true);
        assert!(!engine.tick.0.lock().unwrap().buffering);
        engine.set_paused(false);
        engine.resolve_file_loaded_autoplay();
        let later = Instant::now() + Duration::from_secs(20);
        engine.pcm_bytes_seen.store(8, Ordering::Release);
        assert!(engine.check_stream_progress(later).is_empty());
        assert_eq!(engine.last_pcm_activity, Some(later));
        engine.set_paused(true);
        assert!(engine.last_pcm_activity.is_none());
        assert!(engine
            .check_stream_progress(later + Duration::from_secs(30))
            .is_empty());
        assert!(!engine.tick.0.lock().unwrap().playing);
        assert!(!engine.tick.0.lock().unwrap().buffering);
        engine.set_paused(false);
        assert!(engine.last_pcm_activity.is_some());
        engine.producer_eof.store(true, Ordering::Release);
        assert!(engine.check_stream_progress(later).is_empty());
        assert_eq!(engine.network_retries, 0);
    }

    #[test]
    fn premature_eof_resumes_then_advances_at_retry_cap() {
        assert!(!premature_eof(0.0, 0.0));
        assert!(!premature_eof(97.0, 100.0));
        let mut engine = loading_engine();
        engine.position = 96.99;
        engine.duration = 100.0;
        for retry in 1..=2 {
            assert_eq!(
                engine.handle_eof(),
                [
                    AudioUpdate::CacheInvalidated(engine.current_url.clone()),
                    AudioUpdate::Buffering(true)
                ]
            );
            assert_eq!(engine.pcm_seek_offset, 96.99);
            assert_eq!(engine.network_retries, retry);
        }
        assert_eq!(
            engine.handle_eof(),
            [AudioUpdate::PlayState(false), AudioUpdate::TrackFinished]
        );
        assert!(!engine.tick.0.lock().unwrap().buffering);
    }

    #[test]
    fn youtube_resolver_retries_unavailable_format_like_forbidden() {
        for error in [
            "ERROR: [youtube] my1Sr0vNAPE: Requested format is not available. Use --list-formats",
            "HTTP Error 403: Forbidden",
        ] {
            let mut engine = loading_engine();
            engine.pcm_seek_offset = 23.5;
            engine.load_events().send(resolver_error(true, error.into()));
            assert_eq!(
                engine.drain_events(),
                [AudioUpdate::CacheInvalidated(engine.current_url.clone())]
            );
            assert!(engine.use_pipe_fallback.load(Ordering::Acquire));
            assert!(engine.pipe_retried);
            assert_eq!(engine.pcm_seek_offset, 23.5);
            assert!(matches!(
                resolver_error(false, error.into()),
                EngineEvent::Update(AudioUpdate::Error(_))
            ));
        }
    }

    #[test]
    fn alternate_budget_survives_retries_and_resets_for_new_play() {
        let mut engine = loading_engine();
        let track = crate::types::Track {
            url: engine.current_url.clone(), title: "Song".into(), ..Default::default()
        };
        engine.allow_alternate(&track);
        assert!(engine.take_alternate("Failed to run yt-dlp").is_none());
        assert!(engine.take_alternate("Requested format is not available").is_some());
        engine.cancel_pending();
        assert!(engine.take_alternate("Video unavailable").is_none());
        engine.stop();
        engine.current_url = track.url.clone();
        engine.allow_alternate(&track);
        assert!(engine.take_alternate("DRM protected").is_some());
    }

    #[test]
    fn pipe_failure_retries_once_at_seek_offset() {
        for message in [
            "ERROR: Requested format is not available",
            "ERROR: unable to download video data: HTTP Error 403: Forbidden",
            "yt-dlp exited with code 1",
        ] {
            let mut engine = loading_engine();
            engine.use_pipe_fallback.store(true, Ordering::Release);
            engine.pcm_seek_offset = 23.5;
            let fail = |engine: &mut AudioEngine| {
                dispatch_stream_error(
                    &engine.load_events(),
                    StreamError::Ytdlp(message.into()),
                    2,
                    &engine.current_url,
                    false,
                    false,
                );
                engine.drain_events()
            };
            assert!(fail(&mut engine).is_empty());
            assert!(engine.pipe_retried);
            assert!(engine.use_pipe_fallback.load(Ordering::Acquire));
            assert_eq!(engine.pcm_seek_offset, 23.5);
            assert_eq!(engine.network_retries, 0);
            assert!(fail(&mut engine).contains(&AudioUpdate::Error(message.into())));
            assert!(!engine.pipe_retried);
        }
    }

    #[test]
    fn other_http_error_retries_but_no_audio_is_terminal() {
        let mut engine = loading_engine();
        engine.current_url = "https://cdn.test/song.mp3".into();
        engine.file_loaded = true;
        engine.position = 18.0;
        dispatch_stream_error(
            &engine.load_events(),
            StreamError::Other("reset".into()),
            0,
            &engine.current_url,
            true,
            true,
        );
        assert!(engine
            .drain_events()
            .contains(&AudioUpdate::Buffering(true)));
        assert_eq!(engine.pcm_seek_offset, 18.0);
        assert_eq!(engine.network_retries, 1);
        dispatch_stream_error(
            &engine.load_events(),
            StreamError::NoAudioStream,
            0,
            &engine.current_url,
            false,
            false,
        );
        assert!(engine
            .drain_events()
            .contains(&AudioUpdate::Error("No audio stream in file".into())));
    }

    #[test]
    fn gapless_requires_nonempty_clean_pcm_and_fresh_socket() {
        let sink = Arc::new(GaplessSink::new(false));
        sink.on_eof();
        assert!(!sink.is_ready_for_handoff());
        let sink = Arc::new(GaplessSink::new(false));
        sink.push_pcm(
            &vec![0.5; audio_ffmpeg::READY_PREBUFFER_BYTES / 4],
            &mut None,
        );
        assert!(sink.is_ready_for_handoff());
        let mut engine = loading_engine();
        let mut slot = GaplessPrebuffer {
            prepared_at: Instant::now(),
            source_url: engine.current_url.clone(),
            cancel: Arc::new(AtomicBool::new(false)),
            cancel_gen: Arc::new(AtomicU64::new(0)),
            sink: sink.clone(),
            stream: Arc::new(Mutex::new(None)),
            resolved: Arc::new(Mutex::new(None)),
            worker: None,
        };
        assert!(slot.fresh());
        slot.prepared_at -= Duration::from_secs(61);
        assert!(!slot.fresh());
        slot.prepared_at = Instant::now();
        *slot.resolved.lock().unwrap() = Some(crate::search::ResolvedStream {
            url: "https://cdn.test/?expire=1".into(),
            ..Default::default()
        });
        assert!(!slot.fresh());
        sink.on_error(StreamError::Other("reset".into()), "");
        assert!(!sink.is_ready_for_handoff());
        let cancel = slot.cancel.clone();
        engine.gapless = Some(slot);
        engine.set_paused(true);
        assert!(engine.gapless.is_none());
        assert!(cancel.load(Ordering::Acquire));
    }

    #[test]
    fn gapless_deadline_falls_back_only_without_post_handoff_pcm_or_eof() {
        let now = Instant::now();
        for (bytes, eof) in [(0, false), (8, false), (0, true)] {
            let mut engine = loading_engine();
            engine.resolve_file_loaded_autoplay();
            engine.position = 0.25;
            let old = engine.load_events();
            *engine.resolved_stream.lock().unwrap() = Some(Default::default());
            engine.gapless_handoff_deadline =
                Some(now + Duration::from_secs_f64(GAPLESS_HANDOFF_PCM_TIMEOUT_SECS));
            old.pcm_bytes_seen.store(bytes, Ordering::Release);
            old.producer_eof.store(eof, Ordering::Release);
            assert!(engine
                .check_stream_progress(now + Duration::from_millis(2999))
                .is_empty());
            let updates = engine.check_stream_progress(now + Duration::from_secs(3));
            assert!(engine.gapless_handoff_deadline.is_none());
            if bytes == 0 && !eof {
                assert!(!old.is_current());
                assert!(engine.resolved_stream.lock().unwrap().is_none());
                assert_eq!(engine.pcm_seek_offset, 0.25);
                assert_eq!(engine.network_retries, 0);
                assert_eq!(
                    updates,
                    [
                        AudioUpdate::CacheInvalidated(engine.current_url.clone()),
                        AudioUpdate::Buffering(true)
                    ]
                );
                engine.load_events().send(EngineEvent::FileLoaded);
                assert_eq!(engine.drain_events(), [AudioUpdate::PlayState(true)]);
                assert!(!engine.tick.0.lock().unwrap().buffering);
            } else {
                assert!(updates.is_empty());
                assert!(old.is_current());
            }
        }
    }

    #[test]
    fn repeat_mode_cycles_and_labels() {
        let mode = RepeatMode::Off;
        assert_eq!(mode.label(), "Off");
        let mode = mode.next();
        assert_eq!(mode, RepeatMode::All);
        assert_eq!(mode.label(), "All");
        let mode = mode.next();
        assert_eq!(mode, RepeatMode::One);
        assert_eq!(mode.label(), "1");
        assert_eq!(mode.next(), RepeatMode::Off);
    }

    #[test]
    fn audio_engine_volume_clamping_and_state() {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        assert_eq!(engine.volume, 100);
        assert!(!engine.is_playing);
        assert_eq!(engine.repeat_mode, RepeatMode::Off);
        for (input, expected) in [(150, 100), (-10, 0), (42, 42)] {
            engine.set_volume(input);
            assert_eq!(engine.volume, expected);
        }
        assert_eq!(engine.cycle_repeat(), RepeatMode::All);
        assert_eq!(engine.cycle_repeat(), RepeatMode::One);
        assert_eq!(engine.cycle_repeat(), RepeatMode::Off);
        engine.play("   ");
        assert!(!engine.is_playing);
        assert!(engine.current_url.is_empty());
        assert!(engine.backend.is_none());
    }

    #[test]
    fn play_reloads_after_failure_or_finish_but_resumes_a_paused_load() {
        let mut engine = loading_engine();
        engine.set_paused(true);
        assert!(!engine.current_url.is_empty());
        engine.set_paused(false);
        engine.handle_eof();
        assert!(engine.current_url.is_empty());
        engine.stop();
        assert!(engine.current_url.is_empty());
    }

    #[test]
    fn mid_load_pause_overrides_autoplay() {
        let mut engine = loading_engine();
        assert!(engine.autoplay_on_load);
        assert!(!engine.is_playing);
        engine.toggle_play_pause();
        assert!(!engine.autoplay_on_load);
        assert!(!engine.is_playing);
        assert!(engine.paused);
        engine.load_events().send(EngineEvent::FileLoaded);
        assert!(engine
            .drain_events()
            .contains(&AudioUpdate::PlayState(false)));
        assert!(!engine.is_playing);
        assert!(engine.paused);
        assert!(!engine.tick.0.lock().unwrap().playing);
        engine.toggle_play_pause();
        assert!(!engine.paused);
        assert!(engine.autoplay_on_load);
        assert!(engine.is_playing);
    }

    #[test]
    fn autoplay_starts_playing_on_file_loaded() {
        let mut engine = loading_engine();
        assert!(!engine.is_playing);
        engine.load_events().send(EngineEvent::FileLoaded);
        assert_eq!(engine.drain_events(), vec![AudioUpdate::PlayState(true)]);
        assert!(engine.is_playing);
        assert!(!engine.paused);
        assert!(engine.tick.0.lock().unwrap().playing);
    }

    #[test]
    fn new_and_controls_leave_backend_and_threads_uninitialized() {
        let wakeups = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&wakeups);
        let mut engine = AudioEngine::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        })
        .unwrap();
        engine.set_volume(42);
        engine.toggle_play_pause();
        engine.seek_absolute(5.0);
        engine.seek_relative(-1.0);
        engine.stop();
        assert!(engine.backend.is_none());
        assert!(engine.tick_thread.is_none());
        assert!(engine.loader.is_none());
        assert!(engine.handoff_stream.is_none());
        assert!(engine.gapless.is_none());
        assert_eq!(wakeups.load(Ordering::Relaxed), 0);
    }

    fn short_wav() -> Vec<u8> {
        // A 10 ms 48 kHz, mono, signed 16-bit WAV.
        let mut wav = b"RIFF".to_vec();
        wav.extend(996u32.to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1, 0, 1, 0]);
        wav.extend(48000u32.to_le_bytes());
        wav.extend(96000u32.to_le_bytes());
        wav.extend([2, 0, 16, 0]);
        wav.extend(b"data");
        wav.extend(960u32.to_le_bytes());
        wav.resize(1004, 0);
        wav
    }

    #[test]
    fn native_duration_probe_skips_known_and_discards_superseded_results() {
        let path = std::env::temp_dir().join(format!("fp-duration-{}.wav", std::process::id()));
        std::fs::write(&path, short_wav()).unwrap();
        let (notify, wake) = mpsc::channel();
        let mut engine = AudioEngine::new(move || {
            let _ = notify.send(());
        })
        .unwrap();
        engine.current_url = path.to_string_lossy().into_owned();
        engine.duration = 12.0;
        engine.probe_native_duration();
        assert_eq!(engine.loaders.lock().unwrap().running, 0);
        engine.duration = 0.0;
        engine.probe_native_duration();
        wake.recv_timeout(Duration::from_secs(3)).unwrap();
        engine.cancel_pending();
        assert!(engine.drain_events().is_empty());
        engine.probe_native_duration();
        wake.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(engine.drain_events(), [AudioUpdate::Duration(0.01)]);
        assert!(engine.backend.is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn gapless_trigger_window_checks_bounds() {
        assert_eq!(GAPLESS_TRIGGER_REMAINING_SECS, 12.0);
        assert_eq!(GAPLESS_PREBUFFER_BYTES, 128 * 1024);
        assert!(should_trigger_gapless(168.0, 180.0));
        assert!(should_trigger_gapless(179.5, 180.0));
        assert!(!should_trigger_gapless(167.9, 180.0));
        assert!(!should_trigger_gapless(179.95, 180.0));
        assert!(!should_trigger_gapless(180.0, 180.0));
        assert!(!should_trigger_gapless(0.0, 0.0));
        assert!(!should_trigger_gapless(f64::NAN, 180.0));
    }

    #[test]
    fn prewarm_trigger_window_checks_bounds() {
        assert_eq!(PREWARM_TRIGGER_REMAINING_SECS, 30.0);
        assert!(!should_trigger_prewarm(149.9, 180.0));
        assert!(should_trigger_prewarm(150.0, 180.0));
        assert!(should_trigger_prewarm(179.5, 180.0));
        assert!(!should_trigger_prewarm(0.0, 0.1));
        assert!(!should_trigger_prewarm(180.0, 180.0));
        assert!(!should_trigger_prewarm(-1.0, 0.0));
        assert!(!should_trigger_prewarm(f64::NAN, 180.0));
        assert!(!should_trigger_prewarm(0.0, f64::INFINITY));
    }

    #[test]
    fn set_loudness_norm_toggles_from_off() {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        assert!(!engine.loudness_norm);
        engine.set_loudness_norm(true);
        assert!(engine.loudness_norm);
        engine.set_loudness_norm(false);
        assert!(!engine.loudness_norm);
        assert!(engine.backend.is_none());
    }

    #[test]
    fn container_fmt_retry_helper_and_state_prevent_loops() {
        assert!(should_retry_without_container_fmt(
            &StreamError::Other("Invalid data".into()),
            false,
            true,
            false
        ));
        assert!(!should_retry_without_container_fmt(
            &StreamError::Other("Invalid data".into()),
            true,
            true,
            false
        ));
        assert!(!should_retry_without_container_fmt(
            &StreamError::Other("Invalid data".into()),
            false,
            false,
            false
        ));
        assert!(!should_retry_without_container_fmt(
            &StreamError::Other("Invalid data".into()),
            false,
            true,
            true
        ));
        assert!(!should_retry_without_container_fmt(
            &StreamError::HttpForbidden("HTTP 403".into()),
            false,
            true,
            false
        ));
        assert!(!should_retry_without_container_fmt(
            &StreamError::NoAudioStream,
            false,
            true,
            false
        ));

        let mut engine = loading_engine();
        let source_url = engine.current_url.clone();
        engine.duration = 120.0;
        engine.pcm_seek_offset = 10.0;
        *engine.resolved_stream.lock().unwrap() = Some(crate::search::ResolvedStream {
            url: "https://cdn.test/audio".into(),
            container_fmt: Some("matroska".into()),
            ..Default::default()
        });
        let generation = engine.generation.load(Ordering::Acquire);
        engine.load_events().send(EngineEvent::ContainerFmtRetry {
            message: "FFmpeg failed: invalid data".into(),
        });
        assert!(engine.drain_events().is_empty());
        assert_eq!(engine.current_url, source_url);
        assert!(engine.container_fmt_retried);
        assert_eq!(
            engine
                .resolved_stream
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .container_fmt,
            None
        );
        assert_eq!(engine.generation.load(Ordering::Acquire), generation + 1);

        // Second retry attempt must fail cleanly instead of looping.
        engine.load_events().send(EngineEvent::ContainerFmtRetry {
            message: "still bad".into(),
        });
        assert_eq!(
            engine.drain_events(),
            vec![
                AudioUpdate::PlayState(false),
                AudioUpdate::Error("still bad".into()),
            ]
        );
        assert!(engine.current_url.is_empty());
    }

    #[test]
    fn gapless_sink_handoff_and_early_eof_and_cancel() {
        let sink = GaplessSink::new(true);
        let mut target = None;
        let samples = vec![0.25_f32; 16];
        assert_eq!(sink.push_pcm(&samples, &mut target), 16);
        assert!(!sink.is_ready_for_handoff());
        sink.on_eof();
        assert!(sink.is_ready_for_handoff());

        let engine = AudioEngine::new(|| {}).unwrap();
        let dummy_backend = {
            // Skip real miniaudio device; test GaplessSink state transition directly.
            let mut inner = sink.inner.lock().unwrap();
            assert!(inner.eof);
            assert!(inner.saw_pcm);
            assert!(inner.had_container_fmt);
            let prev = std::mem::replace(&mut inner.state, GaplessSinkState::Cancelled);
            match prev {
                GaplessSinkState::Prebuffering { buf } => {
                    assert_eq!(buf, samples);
                }
                _ => panic!("expected Prebuffering"),
            }
            drop(inner);
            assert!(!sink.is_ready_for_handoff());
            assert_eq!(sink.push_pcm(&[1.0, 2.0], &mut target), 2);
            engine
        };
        drop(dummy_backend);
    }

    #[test]
    fn local_mutation_retires_only_matching_decoders_and_blocks_reprepare() {
        let mut engine = loading_engine();
        engine.current_url = "/music/current.wav".into();
        engine.is_playing = true;
        let next = std::env::temp_dir().join(format!("fp-next-{}.wav", std::process::id()));
        std::fs::write(&next, short_wav()).unwrap();
        let path = next.to_str().unwrap();
        engine.prepare_gapless(path, None, None);
        let slot = engine.gapless.as_mut().unwrap();
        slot.worker.take().unwrap().join().unwrap();
        let sink = Arc::downgrade(&slot.sink);
        let cancel = Arc::clone(&slot.cancel);
        let release = engine.begin_local_mutation(path).unwrap();
        assert!(cancel.load(Ordering::Acquire));
        assert!(engine.is_playing);
        assert!(engine.gapless.is_none());
        engine.prepare_gapless(path, None, None);
        assert!(engine.gapless.is_none());
        engine.play(path);
        assert_eq!(engine.current_url, "/music/current.wav");
        assert!(sink
            .upgrade()
            .unwrap()
            .inner
            .lock()
            .unwrap()
            .native
            .is_some());
        thread::spawn(release).join().unwrap().unwrap();
        assert!(sink.upgrade().is_none());
        std::fs::remove_file(&next).unwrap();
        engine.finish_local_mutation();
        engine.prepare_gapless(path, None, None);
        assert!(engine.gapless.is_some());
        let release = engine.begin_local_mutation("/music/current.wav").unwrap();
        assert!(!engine.is_playing);
        assert!(engine.current_url.is_empty());
        thread::spawn(release).join().unwrap().unwrap();
        engine.finish_local_mutation();
    }

    #[test]
    fn gapless_cancelled_on_stop_seek_and_inactive_prepare() {
        let mut engine = loading_engine();
        engine.prepare_gapless("/music/local.mp3", None, None);
        assert!(engine.gapless.is_none());

        let make_prebuf = |url: &str| {
            let sink = Arc::new(GaplessSink::new(false));
            let mut target = None;
            sink.push_pcm(&[0.5_f32; 8], &mut target);
            GaplessPrebuffer {
                prepared_at: Instant::now(),
                source_url: url.into(),
                cancel: Arc::new(AtomicBool::new(false)),
                cancel_gen: Arc::new(AtomicU64::new(0)),
                sink,
                stream: Arc::new(Mutex::new(None)),
                resolved: Arc::new(Mutex::new(None)),
                worker: None,
            }
        };

        // Stop cancels gapless
        let prebuf = make_prebuf("https://cdn.test/next1");
        let cancel_flag = Arc::clone(&prebuf.cancel);
        engine.gapless = Some(prebuf);
        engine.stop();
        assert!(engine.gapless.is_none());
        assert!(cancel_flag.load(Ordering::Acquire));

        // Seek cancels gapless
        engine.current_url = "https://cdn.test/current".into();
        let prebuf = make_prebuf("https://cdn.test/next2");
        let cancel_flag = Arc::clone(&prebuf.cancel);
        engine.gapless = Some(prebuf);
        engine.seek_absolute(12.0);
        assert!(engine.gapless.is_none());
        assert!(cancel_flag.load(Ordering::Acquire));

        // Non-matching take_ready_gapless cancels gapless
        let prebuf = make_prebuf("https://cdn.test/next3");
        let cancel_flag = Arc::clone(&prebuf.cancel);
        engine.gapless = Some(prebuf);
        assert!(engine
            .take_ready_gapless("https://cdn.test/other")
            .is_none());
        assert!(engine.gapless.is_none());
        assert!(cancel_flag.load(Ordering::Acquire));
    }

    #[test]
    fn seek_absolute_and_relative_clamp_and_preserve_pause_intent() {
        let mut engine = loading_engine();
        engine.duration = 120.0;
        for (input, expected) in [(-1.0, 0.0), (35.5, 35.5), (999.0, 120.0)] {
            engine.seek_absolute(input);
            assert_eq!(engine.position, expected);
            assert_eq!(engine.pcm_seek_offset, expected);
        }
        engine.seek_relative(-5.0);
        assert_eq!(engine.position, 115.0);
        engine.seek_relative(10.0);
        assert_eq!(engine.position, 120.0);
        engine.seek_relative(-999.0);
        assert_eq!(engine.position, 0.0);
        engine.set_paused(true);
        engine.seek_absolute(30.0);
        assert!(engine.paused);
        assert!(!engine.autoplay_on_load);
        assert!(!engine.is_playing);
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            engine.seek_absolute(invalid);
            engine.seek_relative(invalid);
            assert_eq!(engine.position, 30.0);
        }
        engine.duration = 0.0;
        engine.seek_absolute(240.0);
        assert_eq!(engine.position, 240.0);
        assert!(engine.backend.is_none());
    }

    #[test]
    fn cancelling_blocked_loaders_is_nonblocking_and_only_newest_request_survives() {
        let mut engine = loading_engine();
        let timeout = Duration::from_secs(3);
        let (started, starts) = mpsc::channel();
        let mut releases = Vec::new();
        let mut pids = Vec::new();
        for _ in 0..2 {
            let (release, held) = mpsc::channel::<()>();
            releases.push(release);
            let started = started.clone();
            let stale = engine.load_events();
            engine.start_loader(move |pid| {
                started.send(pid).unwrap();
                let _ = held.recv_timeout(timeout);
                stale.send(EngineEvent::FileLoaded);
                None
            });
            pids.push(starts.recv_timeout(timeout).unwrap());
            let start = Instant::now();
            engine.cancel_pending();
            assert!(start.elapsed() < Duration::from_secs(1));
        }
        assert!(!Arc::ptr_eq(&pids[0], &pids[1]));
        let start = Instant::now();
        let (sent, received) = mpsc::channel();
        for i in 0..100 {
            engine.cancel_pending();
            let sent = sent.clone();
            engine.start_loader(move |_| {
                sent.send(i).unwrap();
                None
            });
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(engine.loaders.lock().unwrap().running, 2);
        assert!(received.try_recv().is_err());
        drop(releases);
        assert_eq!(received.recv_timeout(timeout).unwrap(), 99);
        assert!(engine.drain_events().is_empty());
    }

    #[test]
    fn stop_and_seek_cancel_generations_and_discard_stale_events() {
        let mut engine = loading_engine();
        let old = engine.load_events();
        old.send(EngineEvent::FileLoaded);
        old.send(EngineEvent::Update(AudioUpdate::Duration(200.0)));
        engine.stop();
        assert!(!old.is_current());
        old.send(EngineEvent::Update(AudioUpdate::Error(
            "stale error".into(),
        )));
        assert!(engine.drain_events().is_empty());
        assert!(engine.current_url.is_empty());
        assert_eq!(engine.position, 0.0);
        assert_eq!(engine.duration, 0.0);
        assert!(!engine.paused);
        assert!(!engine.autoplay_on_load);

        engine.current_url = "replacement.m4a".into();
        engine.autoplay_on_load = true;
        let old = engine.load_events();
        old.send(EngineEvent::FileLoaded);
        engine.seek_absolute(15.0);
        assert!(!old.is_current());
        assert_eq!(engine.drain_events(), vec![AudioUpdate::Position(15.0)]);
        engine.load_events().send(EngineEvent::FileLoaded);
        assert_eq!(engine.drain_events(), vec![AudioUpdate::PlayState(true)]);
    }

    #[test]
    fn streamless_errors_stop_playback_and_keep_the_exact_message() {
        let mut engine = loading_engine();
        engine
            .load_events()
            .send(EngineEvent::Update(AudioUpdate::Error(
                "No audio stream in file".into(),
            )));
        assert_eq!(
            engine.drain_events(),
            vec![
                AudioUpdate::PlayState(false),
                AudioUpdate::Error("No audio stream in file".into()),
            ]
        );
        assert!(!engine.is_playing);
        assert!(!engine.autoplay_on_load);
        assert!(engine.current_url.is_empty());
    }

    #[test]
    fn forbidden_innertube_stream_invalidates_and_excludes_client_until_stop() {
        let mut engine = loading_engine();
        for idx in [0, 1] {
            *engine.resolved_stream.lock().unwrap() = Some(crate::search::ResolvedStream {
                client_idx: Some(idx),
                ..Default::default()
            });
            dispatch_stream_error(
                &engine.load_events(),
                audio_ffmpeg::classify_stream_error("HTTP 403", 0, Some(1)),
                0,
                &engine.current_url,
                false,
                true,
            );
            assert_eq!(
                engine.drain_events(),
                [AudioUpdate::CacheInvalidated(engine.current_url.clone())]
            );
            assert!(engine.resolved_stream.lock().unwrap().is_none());
            assert_eq!(engine.rejected_clients, (2 << idx) - 1);
        }
        engine.stop();
        assert_eq!(engine.rejected_clients, 0);
    }

    #[test]
    fn fast_forbidden_invalidates_cache_and_retries_without_losing_loaded_state() {
        let mut engine = loading_engine();
        let source_url = engine.current_url.clone();
        engine.file_loaded = true;
        engine.position = 42.5;
        engine.pcm_seek_offset = 8.0;
        engine.duration = 180.0;
        engine.is_playing = true;
        let generation = engine.generation.load(Ordering::Acquire);

        engine.load_events().send(EngineEvent::HttpForbidden {
            tier: 0,
            message: "HTTP 403".into(),
        });
        let updates = engine.drain_events();

        assert_eq!(
            updates,
            vec![AudioUpdate::CacheInvalidated(source_url.clone())]
        );
        assert!(!updates.contains(&AudioUpdate::Error("HTTP 403".into())));
        assert_eq!(engine.current_url, source_url);
        assert!(engine.autoplay_on_load);
        assert!(!engine.paused);
        assert_eq!(engine.duration, 180.0);
        assert_eq!(engine.position, 42.5);
        assert_eq!(engine.pcm_seek_offset, 42.5);
        assert!(!engine.file_loaded);
        assert!(!engine.is_playing);
        assert_eq!(engine.generation.load(Ordering::Acquire), generation + 1);
        assert!(!engine.use_pipe_fallback.load(Ordering::Acquire));
    }

    #[test]
    fn fast_forbidden_preserves_mid_load_pause_and_resumes_from_seek_offset() {
        let mut engine = loading_engine();
        let source_url = engine.current_url.clone();
        engine.duration = 120.0;
        engine.position = 11.0;
        engine.pcm_seek_offset = 27.0;
        engine.set_paused(true);
        assert_eq!(engine.drain_events(), vec![AudioUpdate::Paused]);
        let generation = engine.generation.load(Ordering::Acquire);

        engine.load_events().send(EngineEvent::HttpForbidden {
            tier: 0,
            message: "HTTP 403".into(),
        });
        assert_eq!(
            engine.drain_events(),
            vec![AudioUpdate::CacheInvalidated(source_url.clone())]
        );

        assert_eq!(engine.current_url, source_url);
        assert!(!engine.autoplay_on_load);
        assert!(engine.paused);
        assert_eq!(engine.duration, 120.0);
        assert_eq!(engine.position, 27.0);
        assert_eq!(engine.pcm_seek_offset, 27.0);
        assert_eq!(engine.generation.load(Ordering::Acquire), generation + 1);
    }

    #[test]
    fn stale_forbidden_event_does_not_retry_or_invalidate_cache() {
        let mut engine = loading_engine();
        let source_url = engine.current_url.clone();
        let stale_generation = engine.generation.load(Ordering::Acquire);
        let _ = engine.event_tx.send((
            stale_generation,
            EngineEvent::HttpForbidden {
                tier: 0,
                message: "stale HTTP 403".into(),
            },
        ));
        engine.generation.fetch_add(1, Ordering::AcqRel);

        assert!(engine.drain_events().is_empty());
        assert_eq!(engine.current_url, source_url);
        assert!(engine.autoplay_on_load);
        assert!(!engine.use_pipe_fallback.load(Ordering::Acquire));
        assert_eq!(
            engine.generation.load(Ordering::Acquire),
            stale_generation + 1
        );
    }

    #[test]
    fn fresh_forbidden_switches_to_pipe_fallback() {
        let mut engine = loading_engine();
        let source_url = engine.current_url.clone();
        engine.duration = 90.0;

        engine.load_events().send(EngineEvent::HttpForbidden {
            tier: 1,
            message: "HTTP 403".into(),
        });

        assert_eq!(
            engine.drain_events(),
            vec![AudioUpdate::CacheInvalidated(source_url.clone())]
        );
        assert_eq!(engine.current_url, source_url);
        assert_eq!(engine.duration, 90.0);
        assert!(engine.autoplay_on_load);
        assert!(engine.use_pipe_fallback.load(Ordering::Acquire));
    }
}
