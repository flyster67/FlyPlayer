//! Playback control for native files and cancellable FFmpeg PCM streams.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::audio_ffmpeg::{self, FfmpegPcmStream, StreamError, StreamHeaders};
use crate::audio_miniaudio::{self, FP_MA_MODE_FILE, FP_MA_MODE_PCM};
use crate::types::{trim_allocator, RepeatMode};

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
    Paused,
    TrackFinished,
    Error(String),
    CacheInvalidated(String),
    #[allow(dead_code)]
    Shutdown,
}

enum EngineEvent {
    FileLoaded,
    Update(AudioUpdate),
    HttpForbidden { tier: u8, message: String },
    ContainerFmtRetry { message: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadTier {
    Fast,
    FreshYtdlp,
    YtdlpPipe,
}

#[derive(Default)]
struct TickState {
    playing: bool,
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
    state: GaplessSinkState,
    eof: bool,
    error: Option<StreamError>,
    saw_pcm: bool,
    had_container_fmt: bool,
}

struct GaplessSink {
    inner: Mutex<GaplessSinkInner>,
    wake: Condvar,
}

impl GaplessSink {
    fn new(had_container_fmt: bool) -> Self {
        Self {
            inner: Mutex::new(GaplessSinkInner {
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
        let inner = self.inner.lock().unwrap();
        if inner.error.is_some() {
            return false;
        }
        match &inner.state {
            GaplessSinkState::Prebuffering { buf } => !buf.is_empty() || inner.eof,
            GaplessSinkState::Attached(_) | GaplessSinkState::Cancelled => false,
        }
    }

    /// Transitions from `Prebuffering` to `Attached`, returning any buffered PCM and early-EOF flag.
    fn attach(&self, target: AttachedTarget) -> Option<(Vec<f32>, bool, bool)> {
        let mut inner = self.inner.lock().unwrap();
        if inner.error.is_some() {
            return None;
        }
        let GaplessSinkState::Prebuffering { .. } = &inner.state else {
            return None;
        };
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
        if events.is_current() {
            backend.pcm_push(samples).unwrap_or(0)
        } else {
            0
        }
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
            if events.is_current() {
                backend.pcm_mark_eof();
            }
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

fn dispatch_stream_error(
    events: &LoadEvents,
    error: StreamError,
    tier_num: u8,
    source_url: &str,
    saw_pcm: bool,
    had_container_fmt: bool,
) {
    if error.is_http_forbidden()
        && tier_num <= 1
        && audio_ffmpeg::needs_ytdlp_resolve(source_url)
    {
        events.send(EngineEvent::HttpForbidden {
            tier: tier_num,
            message: error.message(),
        });
    } else if should_retry_without_container_fmt(&error, saw_pcm, had_container_fmt, false) {
        events.send(EngineEvent::ContainerFmtRetry {
            message: error.message(),
        });
    } else {
        events.send(EngineEvent::Update(AudioUpdate::Error(error.message())));
    }
}

struct GaplessPrebuffer {
    source_url: String,
    cancel: Arc<AtomicBool>,
    cancel_gen: Arc<AtomicU64>,
    sink: Arc<GaplessSink>,
    stream: Arc<Mutex<Option<FfmpegPcmStream>>>,
    resolved: Arc<Mutex<Option<crate::search::ResolvedStream>>>,
    worker: Option<JoinHandle<()>>,
}

impl GaplessPrebuffer {
    fn stop_and_free(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.cancel_gen.fetch_add(1, Ordering::AcqRel);
        self.sink.cancel();
        let stream = self.stream.lock().unwrap().take();
        if let Some(mut stream) = stream {
            stream.stop();
        }
        // Detach worker instead of blocking the UI thread if it is inside a
        // synchronous HTTP call; worker checks `cancel` before/after spawning.
        drop(self.worker.take());
        trim_allocator();
    }
}

#[derive(Clone)]
struct LoadEvents {
    generation: Arc<AtomicU64>,
    expected: u64,
    sender: mpsc::Sender<(u64, EngineEvent)>,
    on_wakeup: Arc<dyn Fn() + Send + Sync>,
}

impl LoadEvents {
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

pub struct AudioEngine {
    backend: Option<Arc<Mutex<audio_miniaudio::AudioEngine>>>,
    generation: Arc<AtomicU64>,
    active_pid: Arc<Mutex<Option<u32>>>,
    stream: Arc<Mutex<Option<FfmpegPcmStream>>>,
    resolved_stream: Arc<Mutex<Option<crate::search::ResolvedStream>>>,
    use_pipe_fallback: Arc<AtomicBool>,
    container_fmt_retried: bool,
    loudness_norm: bool,
    gapless: Option<GaplessPrebuffer>,
    event_tx: mpsc::Sender<(u64, EngineEvent)>,
    event_rx: mpsc::Receiver<(u64, EngineEvent)>,
    on_wakeup: Arc<dyn Fn() + Send + Sync>,
    tick: TickControl,
    tick_thread: Option<JoinHandle<()>>,
    loader: Option<JoinHandle<()>>,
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
            backend: None,
            generation: Arc::new(AtomicU64::new(0)),
            active_pid: Arc::new(Mutex::new(None)),
            stream: Arc::new(Mutex::new(None)),
            resolved_stream: Arc::new(Mutex::new(None)),
            use_pipe_fallback: Arc::new(AtomicBool::new(false)),
            container_fmt_retried: false,
            loudness_norm: false,
            gapless: None,
            event_tx,
            event_rx,
            on_wakeup: Arc::new(on_wakeup),
            tick: Arc::new((Mutex::new(TickState::default()), Condvar::new())),
            tick_thread: None,
            loader: None,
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
            generation: Arc::clone(&self.generation),
            expected: self.generation.load(Ordering::Acquire),
            sender: self.event_tx.clone(),
            on_wakeup: Arc::clone(&self.on_wakeup),
        }
    }

    fn set_ticking(&self, playing: bool) {
        let (state, wake) = &*self.tick;
        state.lock().unwrap().playing = playing;
        // PCM producers share this wakeup and block indefinitely while paused.
        wake.notify_all();
    }

    fn initialize_backend(&mut self) -> Result<(), String> {
        if self.backend.is_some() {
            return Ok(());
        }
        let mut backend = audio_miniaudio::AudioEngine::new()?;
        backend.set_volume(self.volume as f32 / 100.0);
        let tick = Arc::clone(&self.tick);
        let on_wakeup = Arc::clone(&self.on_wakeup);
        let tick_thread = thread::Builder::new()
            .name("fp-audio-tick".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let (state_lock, wake) = &*tick;
                let mut state = state_lock.lock().unwrap();
                loop {
                    while !state.playing && !state.shutdown {
                        state = wake.wait(state).unwrap();
                    }
                    if state.shutdown {
                        break;
                    }
                    let (next, timeout) = wake
                        .wait_timeout(state, Duration::from_millis(200))
                        .unwrap();
                    state = next;
                    if timeout.timed_out() && state.playing && !state.shutdown {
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

    pub fn cancel_gapless(&mut self) {
        if let Some(mut prebuf) = self.gapless.take() {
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
        if trimmed.is_empty() {
            self.cancel_gapless();
            return;
        }
        // miniaudio shim is a singleton; native local files load in <1 ms without pre-buffering.
        if !self.loudness_norm && audio_ffmpeg::is_native_miniaudio_ext(trimmed) {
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
            cached.as_ref().and_then(|s| s.container_fmt.as_deref()).is_some(),
        ));
        let stream_slot = Arc::new(Mutex::new(None));
        let resolved_slot = Arc::new(Mutex::new(cached.clone()));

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

                let mut slot = worker_stream.lock().unwrap();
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
            prebuf.stream.lock().unwrap().is_some() && prebuf.sink.is_ready_for_handoff()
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

    pub fn play_with_cached(
        &mut self,
        source_url: &str,
        cached: Option<crate::search::ResolvedStream>,
        known_duration: Option<f64>,
    ) {
        if source_url.trim().is_empty() {
            return;
        }
        let gapless_handoff = self.take_ready_gapless(source_url);
        self.stop();
        self.duration = known_duration
            .filter(|duration| *duration > 0.0)
            .unwrap_or(0.0);
        *self.resolved_stream.lock().unwrap() = cached;
        self.use_pipe_fallback.store(false, Ordering::Release);
        self.container_fmt_retried = false;
        self.current_url = source_url.to_string();
        self.autoplay_on_load = true;
        self.is_playing = false;
        self.paused = false;
        if let Err(error) = self.initialize_backend() {
            if let Some(mut prebuf) = gapless_handoff {
                prebuf.stop_and_free();
            }
            self.load_events()
                .send(EngineEvent::Update(AudioUpdate::Error(error)));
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
                let res = prebuf.sink.attach(target);
                if let Some((buf, eof, _had_container_fmt)) = res {
                    guard.pcm_reset();
                    let mut offset = 0;
                    while offset < buf.len() {
                        let pushed = guard.pcm_push(&buf[offset..]).unwrap_or(0);
                        if pushed == 0 {
                            break;
                        }
                        offset += pushed;
                    }
                    if eof {
                        guard.pcm_mark_eof();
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
                if let Some(stream) = prebuf.stream.lock().unwrap().take() {
                    *self.stream.lock().unwrap() = Some(stream);
                }
                if let Some(worker) = prebuf.worker.take() {
                    let _ = worker.join();
                }
                events.send(EngineEvent::FileLoaded);
                return;
            }
            prebuf.stop_and_free();
        }

        if !self.loudness_norm && audio_ffmpeg::is_native_miniaudio_ext(source_url) {
            let result = {
                let mut backend = self.backend.as_ref().unwrap().lock().unwrap();
                backend.load_file(source_url).map(|()| backend.duration())
            };
            let events = self.load_events();
            match result {
                Ok(duration) => {
                    events.send(EngineEvent::FileLoaded);
                    events.send(EngineEvent::Update(AudioUpdate::Duration(duration)));
                }
                Err(error) => events.send(EngineEvent::Update(AudioUpdate::Error(error))),
            }
        } else {
            self.spawn_loader(0.0, true, LoadTier::Fast);
        }
    }

    fn spawn_loader(&mut self, start_sec: f64, probe: bool, tier: LoadTier) {
        let Some(backend) = self.backend.as_ref().map(Arc::clone) else {
            return;
        };
        let input = self.current_url.clone();
        let source_url = input.clone();
        let cached = self.resolved_stream.lock().unwrap().clone();
        let resolved_cache = Arc::clone(&self.resolved_stream);
        let active_pid = Arc::clone(&self.active_pid);
        let stream_slot = Arc::clone(&self.stream);
        let tick = Arc::clone(&self.tick);
        let events = self.load_events();
        let has_duration = self.duration > 0.0;
        let loudness_norm = self.loudness_norm;
        let loader = thread::Builder::new()
            .name("fp-loader".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                if !events.is_current() {
                    return;
                }
                let resolved = match tier {
                    LoadTier::Fast => match cached {
                        Some(stream) => Some(stream),
                        None if audio_ffmpeg::needs_ytdlp_resolve(&input) => {
                            let result = crate::search::resolve_stream_with_generation(
                                &input,
                                &active_pid,
                                Some((&events.generation, events.expected)),
                            );
                            trim_allocator();
                            match result {
                                Ok(stream) => Some(stream),
                                Err(error) => {
                                    events.send(EngineEvent::Update(AudioUpdate::Error(error)));
                                    return;
                                }
                            }
                        }
                        None => Some(crate::search::ResolvedStream {
                            url: input.clone(),
                            ..Default::default()
                        }),
                    },
                    LoadTier::FreshYtdlp => {
                        let result = crate::search::resolve_stream_via_ytdlp_with_generation(
                            &input,
                            &active_pid,
                            Some((&events.generation, events.expected)),
                        );
                        trim_allocator();
                        match result {
                            Ok(stream) => Some(stream),
                            Err(error) => {
                                events.send(EngineEvent::Update(AudioUpdate::Error(error)));
                                return;
                            }
                        }
                    }
                    LoadTier::YtdlpPipe => None,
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
                        return;
                    }
                    *cache = Some(stream.clone());
                }

                // Hold the slot through spawn/install so cancellation cannot miss a stream.
                let mut slot = stream_slot.lock().unwrap();
                if !events.is_current() {
                    return;
                }
                {
                    let mut backend = backend.lock().unwrap();
                    if !events.is_current() {
                        return;
                    }
                    backend.pcm_reset();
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
                    if push_events.is_current() {
                        backend.pcm_push(samples).unwrap_or(0)
                    } else {
                        0
                    }
                };
                let on_ready = move || {
                    ready_sent.store(true, Ordering::Release);
                    ready_events.send(EngineEvent::FileLoaded);
                };
                let on_eof = move || {
                    let mut backend = eof_backend.lock().unwrap();
                    if eof_events.is_current() {
                        backend.pcm_mark_eof();
                    }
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
                    Ok(stream) => *slot = Some(stream),
                    Err(error) => events.send(EngineEvent::Update(AudioUpdate::Error(error))),
                }
            });
        match loader {
            Ok(loader) => self.loader = Some(loader),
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
        if self.current_url.is_empty() {
            return;
        }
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
            self.set_ticking(false);
        }
        let events = self.load_events();
        if was_paused != self.paused {
            events.send(EngineEvent::Update(AudioUpdate::Paused));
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
        self.set_ticking(self.is_playing);
        self.is_playing
    }

    fn cancel_pending(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.set_ticking(false);
        audio_ffmpeg::kill_active_pid(&self.active_pid);
        let stream = self.stream.lock().unwrap().take();
        if let Some(mut stream) = stream {
            stream.stop();
        }
        if let Some(loader) = self.loader.take() {
            let _ = loader.join();
        }
    }

    pub fn stop(&mut self) {
        self.cancel_pending();
        self.cancel_gapless();
        if let Some(backend) = &self.backend {
            let mut backend = backend.lock().unwrap();
            let _ = backend.stop();
            backend.unload_file();
        }
        self.resolved_stream.lock().unwrap().take();
        self.use_pipe_fallback.store(false, Ordering::Release);
        self.container_fmt_retried = false;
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
                .seek_seconds(target);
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
        self.loudness_norm = enabled;
    }

    pub fn set_volume(&mut self, vol: i32) {
        self.volume = vol.clamp(0, 100);
        if let Some(backend) = &self.backend {
            backend
                .lock()
                .unwrap()
                .set_volume(self.volume as f32 / 100.0);
        }
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat_mode = self.repeat_mode.next();
        self.repeat_mode
    }

    pub fn drain_events(&mut self) -> Vec<AudioUpdate> {
        let mut updates = Vec::new();
        while let Ok((generation, event)) = self.event_rx.try_recv() {
            if generation != self.generation.load(Ordering::Acquire) {
                continue;
            }
            match event {
                EngineEvent::FileLoaded => {
                    let playing = self.resolve_file_loaded_autoplay();
                    updates.push(AudioUpdate::PlayState(playing));
                }
                EngineEvent::Update(AudioUpdate::Duration(duration)) => {
                    self.duration = duration;
                    updates.push(AudioUpdate::Duration(duration));
                }
                EngineEvent::Update(AudioUpdate::Error(error)) => {
                    self.stop();
                    updates.push(AudioUpdate::PlayState(false));
                    updates.push(AudioUpdate::Error(error));
                }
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
                    let source_url = self.current_url.clone();
                    let resume_at = if self.file_loaded {
                        self.position
                    } else {
                        self.pcm_seek_offset
                    };
                    let autoplay = self.autoplay_on_load;
                    let paused = self.paused;
                    let duration = self.duration;
                    let use_pipe = self.use_pipe_fallback.load(Ordering::Acquire);

                    self.cancel_pending();
                    if let Some(resolved) = self.resolved_stream.lock().unwrap().as_mut() {
                        resolved.container_fmt = None;
                    }
                    self.container_fmt_retried = true;
                    self.file_loaded = false;
                    self.is_playing = false;
                    self.current_url = source_url;
                    self.position = resume_at;
                    self.pcm_seek_offset = resume_at;
                    self.duration = duration;
                    self.autoplay_on_load = autoplay;
                    self.paused = paused;
                    if let Some(backend) = &self.backend {
                        backend.lock().unwrap().pcm_reset();
                    }
                    self.spawn_loader(
                        resume_at,
                        duration <= 0.0,
                        if use_pipe {
                            LoadTier::YtdlpPipe
                        } else {
                            LoadTier::Fast
                        },
                    );
                }
                EngineEvent::HttpForbidden { tier, message } => {
                    if tier > 1 {
                        self.stop();
                        updates.push(AudioUpdate::PlayState(false));
                        updates.push(AudioUpdate::Error(message));
                        continue;
                    }

                    let source_url = self.current_url.clone();
                    let resume_at = if self.file_loaded {
                        self.position
                    } else {
                        self.pcm_seek_offset
                    };
                    let autoplay = self.autoplay_on_load;
                    let paused = self.paused;
                    let duration = self.duration;

                    self.cancel_pending();
                    self.file_loaded = false;
                    self.is_playing = false;
                    self.current_url = source_url.clone();
                    self.position = resume_at;
                    self.pcm_seek_offset = resume_at;
                    self.duration = duration;
                    self.autoplay_on_load = autoplay;
                    self.paused = paused;
                    self.resolved_stream.lock().unwrap().take();
                    self.use_pipe_fallback.store(tier == 1, Ordering::Release);
                    if let Some(backend) = &self.backend {
                        backend.lock().unwrap().pcm_reset();
                    }

                    updates.push(AudioUpdate::CacheInvalidated(source_url));
                    self.spawn_loader(
                        resume_at,
                        duration <= 0.0,
                        if tier == 0 {
                            LoadTier::FreshYtdlp
                        } else {
                            LoadTier::YtdlpPipe
                        },
                    );
                }
            }
        }
        if !self.file_loaded {
            return updates;
        }
        let Some(backend) = &self.backend else {
            return updates;
        };
        let (position, eof) = {
            let backend = backend.lock().unwrap();
            let offset = if backend.mode() == FP_MA_MODE_PCM {
                self.pcm_seek_offset
            } else {
                0.0
            };
            (offset + backend.position(), backend.take_eof())
        };
        if position != self.position {
            self.position = position;
            updates.push(AudioUpdate::Position(position));
        }
        if eof {
            self.cancel_pending();
            let _ = self.backend.as_ref().unwrap().lock().unwrap().stop();
            self.is_playing = false;
            self.paused = false;
            self.autoplay_on_load = false;
            trim_allocator();
            updates.push(AudioUpdate::PlayState(false));
            updates.push(AudioUpdate::TrackFinished);
        }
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
mod tests {
    use super::*;

    // Model an in-flight load without opening a device or starting subprocesses.
    fn loading_engine() -> AudioEngine {
        let mut engine = AudioEngine::new(|| {}).unwrap();
        engine.current_url = "https://www.youtube.com/watch?v=abcdefghijk".into();
        engine.autoplay_on_load = true;
        engine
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
        assert!(engine.stream.lock().unwrap().is_none());
        assert!(engine.gapless.is_none());
        assert_eq!(wakeups.load(Ordering::Relaxed), 0);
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
        assert!(sink.is_ready_for_handoff());
        sink.on_eof();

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
    fn gapless_cancelled_on_stop_seek_and_native_prepare() {
        let mut engine = loading_engine();
        engine.prepare_gapless("/music/local.mp3", None, None);
        assert!(engine.gapless.is_none());

        let make_prebuf = |url: &str| {
            let sink = Arc::new(GaplessSink::new(false));
            let mut target = None;
            sink.push_pcm(&[0.5_f32; 8], &mut target);
            GaplessPrebuffer {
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
        assert!(engine.take_ready_gapless("https://cdn.test/other").is_none());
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
