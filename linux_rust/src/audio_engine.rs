//! Playback control for native files and cancellable FFmpeg PCM streams.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::audio_ffmpeg::{self, FfmpegPcmStream, StreamError, StreamHeaders};
use crate::audio_miniaudio::{self, FP_MA_MODE_FILE, FP_MA_MODE_PCM};
use crate::types::{trim_allocator, RepeatMode};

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
        self.stop();
        self.duration = known_duration
            .filter(|duration| *duration > 0.0)
            .unwrap_or(0.0);
        *self.resolved_stream.lock().unwrap() = cached;
        self.use_pipe_fallback.store(false, Ordering::Release);
        self.current_url = source_url.to_string();
        self.autoplay_on_load = true;
        self.is_playing = false;
        self.paused = false;
        if let Err(error) = self.initialize_backend() {
            self.load_events()
                .send(EngineEvent::Update(AudioUpdate::Error(error)));
            return;
        }

        if !audio_ffmpeg::is_http_url(source_url)
            && audio_ffmpeg::is_native_miniaudio_ext(source_url)
        {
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
                    if error.is_http_forbidden()
                        && matches!(tier, LoadTier::Fast | LoadTier::FreshYtdlp)
                        && audio_ffmpeg::needs_ytdlp_resolve(&source_url)
                    {
                        error_events.send(EngineEvent::HttpForbidden {
                            tier: tier_num,
                            message: error.message(),
                        });
                    } else {
                        error_events.send(EngineEvent::Update(AudioUpdate::Error(error.message())));
                    }
                };
                let stream = if tier == LoadTier::YtdlpPipe {
                    FfmpegPcmStream::spawn_ytdlp_piped_ffmpeg(
                        input, start_sec, push_pcm, on_ready, on_eof, on_error,
                    )
                } else {
                    let stream = resolved.unwrap();
                    FfmpegPcmStream::spawn_with_headers(
                        stream.url,
                        start_sec,
                        Some(StreamHeaders {
                            user_agent: stream.user_agent,
                            referer: stream.referer,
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
        if let Some(backend) = &self.backend {
            let mut backend = backend.lock().unwrap();
            let _ = backend.stop();
            backend.unload_file();
        }
        self.resolved_stream.lock().unwrap().take();
        self.use_pipe_fallback.store(false, Ordering::Release);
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
        assert_eq!(wakeups.load(Ordering::Relaxed), 0);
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
