use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int, c_void};
use std::ptr;
use std::sync::Arc;

use crate::types::RepeatMode;

#[repr(C)]
struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct MpvEvent {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventEndFile {
    reason: c_int,
    error: c_int,
    playlist_entry_id: i64,
    playlist_insert_id: i64,
    playlist_insert_num_entries: c_int,
}

const MPV_EVENT_NONE: c_int = 0;
const MPV_EVENT_SHUTDOWN: c_int = 1;
const MPV_EVENT_END_FILE: c_int = 7;
const MPV_EVENT_FILE_LOADED: c_int = 8;
const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;

const MPV_FORMAT_FLAG: c_int = 3;
const MPV_FORMAT_INT64: c_int = 4;
const MPV_FORMAT_DOUBLE: c_int = 5;

const MPV_END_FILE_REASON_EOF: c_int = 0;
const MPV_END_FILE_REASON_ERROR: c_int = 4;

extern "C" {
    fn mpv_create() -> *mut MpvHandle;
    fn mpv_initialize(ctx: *mut MpvHandle) -> c_int;
    fn mpv_terminate_destroy(ctx: *mut MpvHandle);
    fn mpv_set_option_string(ctx: *mut MpvHandle, name: *const c_char, data: *const c_char) -> c_int;
    fn mpv_observe_property(ctx: *mut MpvHandle, reply_userdata: u64, name: *const c_char, format: c_int) -> c_int;
    fn mpv_get_property(ctx: *mut MpvHandle, name: *const c_char, format: c_int, data: *mut c_void) -> c_int;
    fn mpv_set_property(ctx: *mut MpvHandle, name: *const c_char, format: c_int, data: *mut c_void) -> c_int;
    fn mpv_command_async(ctx: *mut MpvHandle, reply_userdata: u64, args: *const *const c_char) -> c_int;
    fn mpv_wait_event(ctx: *mut MpvHandle, timeout: c_double) -> *mut MpvEvent;
    fn mpv_set_wakeup_callback(ctx: *mut MpvHandle, cb: extern "C" fn(*mut c_void), d: *mut c_void);
    fn mpv_error_string(error: c_int) -> *const c_char;
}

#[derive(Debug, Clone)]
pub enum MpvUpdate {
    Position(f64),
    Duration(f64),
    PlayState(bool),
    Paused,
    TrackFinished,
    Error(String),
    Shutdown,
}

extern "C" fn wakeup_trampoline(userdata: *mut c_void) {
    if userdata.is_null() {
        return;
    }
    let cb = unsafe { &*(userdata as *const Arc<dyn Fn() + Send + Sync>) };
    cb();
}

pub struct AudioEngine {
    ctx: *mut MpvHandle,
    wakeup_box: *mut Arc<dyn Fn() + Send + Sync>,
    pub repeat_mode: RepeatMode,
    pub current_url: String,
    pub position: f64,
    pub duration: f64,
    pub is_playing: bool,
    pub paused: bool,
    pub autoplay_on_load: bool,
    pub volume: i32,
}

fn has_audio_track(status: c_int, aid: i64) -> bool {
    status >= 0 && aid > 0
}

impl AudioEngine {
    pub fn new<F>(on_wakeup: F) -> Result<Self, String>
    where
        F: Fn() + Send + Sync + 'static,
    {
        unsafe {
            #[cfg(unix)]
            {
                let c_locale = CString::new("C").unwrap();
                libc::setlocale(libc::LC_NUMERIC, c_locale.as_ptr());
            }

            let ctx = mpv_create();
            if ctx.is_null() {
                return Err("Failed to create libmpv instance".into());
            }

            for (k, v) in [
                ("vo", "null"),
                ("vid", "no"),
                ("audio-display", "no"),
                ("load-scripts", "yes"),
                ("ytdl", "yes"),
                ("ytdl-format", "bestaudio/best"),
                ("cache", "yes"),
                ("demuxer-max-bytes", "2MiB"),
                ("demuxer-max-back-bytes", "512KiB"),
                ("osc", "no"),
                ("osd-level", "0"),
                ("load-console", "no"),
                ("load-osd-console", "no"),
                ("load-stats-overlay", "no"),
                ("load-auto-profiles", "no"),
                ("load-select", "no"),
                ("load-positioning", "no"),
                ("load-commands", "no"),
                ("load-context-menu", "no"),
                ("config", "no"),
                ("terminal", "no"),
                ("input-builtin-bindings", "no"),
                ("input-default-bindings", "no"),
                ("input-vo-keyboard", "no"),
                ("sub-auto", "no"),
                ("cache-secs", "30"),
            ] {
                let ck = CString::new(k).unwrap();
                let cv = CString::new(v).unwrap();
                mpv_set_option_string(ctx, ck.as_ptr(), cv.as_ptr());
            }

            for (prop, fmt) in [
                ("time-pos", MPV_FORMAT_DOUBLE),
                ("duration", MPV_FORMAT_DOUBLE),
                ("pause", MPV_FORMAT_FLAG),
            ] {
                let cp = CString::new(prop).unwrap();
                mpv_observe_property(ctx, 0, cp.as_ptr(), fmt);
            }

            let status = mpv_initialize(ctx);
            if status < 0 {
                let msg = CStr::from_ptr(mpv_error_string(status)).to_string_lossy().into_owned();
                mpv_terminate_destroy(ctx);
                return Err(msg);
            }

            let mut vol: f64 = 100.0;
            let cv = CString::new("volume").unwrap();
            mpv_set_property(ctx, cv.as_ptr(), MPV_FORMAT_DOUBLE, &mut vol as *mut f64 as *mut c_void);

            let arc_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(on_wakeup);
            let wakeup_box = Box::into_raw(Box::new(arc_cb));
            mpv_set_wakeup_callback(ctx, wakeup_trampoline, wakeup_box as *mut c_void);

            Ok(Self {
                ctx,
                wakeup_box,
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
    }

    pub fn play(&mut self, url: &str) {
        if url.trim().is_empty() {
            return;
        }
        self.current_url = url.to_string();
        self.position = 0.0;
        self.autoplay_on_load = true;
        self.is_playing = false;
        self.paused = false;
        self.set_pause_flag(false);

        if !self.ctx.is_null() {
            if let (Ok(cmd), Ok(arg)) = (CString::new("loadfile"), CString::new(url)) {
                let args = [cmd.as_ptr(), arg.as_ptr(), ptr::null()];
                unsafe {
                    mpv_command_async(self.ctx, 0, args.as_ptr());
                }
            }
        }
    }

    pub fn toggle_play_pause(&mut self) {
        if self.current_url.is_empty() {
            return;
        }
        let pause = self.is_playing || self.autoplay_on_load;
        self.set_paused(pause);
    }

    pub fn set_paused(&mut self, paused: bool) {
        if self.current_url.is_empty() {
            return;
        }
        if paused {
            self.autoplay_on_load = false;
            self.paused = true;
            self.set_pause_flag(true);
            self.is_playing = false;
        } else {
            self.autoplay_on_load = true;
            self.paused = false;
            self.set_pause_flag(false);
        }
    }

    pub fn resolve_file_loaded_autoplay(&mut self) -> bool {
        self.paused = !self.autoplay_on_load;
        if self.autoplay_on_load {
            self.set_pause_flag(false);
            self.is_playing = true;
            true
        } else {
            self.set_pause_flag(true);
            self.is_playing = false;
            false
        }
    }

    #[allow(dead_code)]
    pub fn stop(&mut self) {
        if self.ctx.is_null() {
            return;
        }
        if let Ok(cmd) = CString::new("stop") {
            let args = [cmd.as_ptr(), ptr::null()];
            unsafe {
                mpv_command_async(self.ctx, 0, args.as_ptr());
            }
        }
        self.current_url.clear();
        self.position = 0.0;
        self.duration = 0.0;
        self.autoplay_on_load = false;
        self.is_playing = false;
        self.paused = false;
    }

    pub fn seek_absolute(&self, seconds: f64) {
        if self.ctx.is_null() {
            return;
        }
        let s = format!("{:.2}", seconds.max(0.0));
        if let (Ok(cmd), Ok(val), Ok(mode)) = (
            CString::new("seek"),
            CString::new(s),
            CString::new("absolute"),
        ) {
            let args = [cmd.as_ptr(), val.as_ptr(), mode.as_ptr(), ptr::null()];
            unsafe {
                mpv_command_async(self.ctx, 0, args.as_ptr());
            }
        }
    }

    pub fn seek_relative(&self, delta: f64) {
        if self.ctx.is_null() {
            return;
        }
        let s = format!("{delta:.2}");
        if let (Ok(cmd), Ok(val), Ok(mode)) = (
            CString::new("seek"),
            CString::new(s),
            CString::new("relative"),
        ) {
            let args = [cmd.as_ptr(), val.as_ptr(), mode.as_ptr(), ptr::null()];
            unsafe {
                mpv_command_async(self.ctx, 0, args.as_ptr());
            }
        }
    }

    pub fn set_volume(&mut self, vol: i32) {
        self.volume = vol.clamp(0, 100);
        if self.ctx.is_null() {
            return;
        }
        let mut v = self.volume as f64;
        unsafe {
            mpv_set_property(self.ctx, c"volume".as_ptr(), MPV_FORMAT_DOUBLE, &mut v as *mut f64 as *mut c_void);
        }
    }

    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat_mode = self.repeat_mode.next();
        self.repeat_mode
    }

    fn set_pause_flag(&self, paused: bool) {
        if self.ctx.is_null() {
            return;
        }
        let mut flag: c_int = if paused { 1 } else { 0 };
        let name = CString::new("pause").unwrap();
        unsafe {
            mpv_set_property(self.ctx, name.as_ptr(), MPV_FORMAT_FLAG, &mut flag as *mut c_int as *mut c_void);
        }
    }

    pub fn drain_events(&mut self) -> Vec<MpvUpdate> {
        let mut updates = Vec::new();
        if self.ctx.is_null() {
            return updates;
        }

        loop {
            let ev = unsafe { mpv_wait_event(self.ctx, 0.0) };
            if ev.is_null() {
                break;
            }
            let event = unsafe { &*ev };
            if event.event_id == MPV_EVENT_NONE {
                break;
            }
            match event.event_id {
                MPV_EVENT_PROPERTY_CHANGE if !event.data.is_null() => {
                    let prop = unsafe { &*(event.data as *const MpvEventProperty) };
                    if prop.name.is_null() || prop.data.is_null() {
                        continue;
                    }
                    let name = unsafe { CStr::from_ptr(prop.name) }.to_string_lossy();
                    match name.as_ref() {
                        "time-pos" if prop.format == MPV_FORMAT_DOUBLE => {
                            let pos = unsafe { *(prop.data as *const f64) };
                            self.position = pos;
                            updates.push(MpvUpdate::Position(pos));
                        }
                        "duration" if prop.format == MPV_FORMAT_DOUBLE => {
                            let dur = unsafe { *(prop.data as *const f64) };
                            self.duration = dur;
                            updates.push(MpvUpdate::Duration(dur));
                        }
                        "pause" if prop.format == MPV_FORMAT_FLAG => {
                            let paused = unsafe { *(prop.data as *const c_int) } != 0;
                            if self.paused != paused {
                                self.paused = paused;
                                updates.push(MpvUpdate::Paused);
                            }
                            if paused {
                                self.autoplay_on_load = false;
                            }
                            let playing = !paused && !self.current_url.is_empty();
                            if self.is_playing != playing {
                                self.is_playing = playing;
                                updates.push(MpvUpdate::PlayState(playing));
                            }
                        }
                        _ => {}
                    }
                }
                MPV_EVENT_FILE_LOADED => {
                    let mut aid: i64 = 0;
                    let aid_name = CString::new("aid").unwrap();
                    let status = unsafe {
                        mpv_get_property(
                            self.ctx,
                            aid_name.as_ptr(),
                            MPV_FORMAT_INT64,
                            &mut aid as *mut i64 as *mut c_void,
                        )
                    };
                    if !has_audio_track(status, aid) {
                        self.stop();
                        updates.push(MpvUpdate::PlayState(false));
                        updates.push(MpvUpdate::Error("No audio stream in file".into()));
                    } else {
                        let playing = self.resolve_file_loaded_autoplay();
                        updates.push(MpvUpdate::PlayState(playing));
                    }
                }
                MPV_EVENT_END_FILE => {
                    self.autoplay_on_load = false;
                    self.paused = false;
                    if event.data.is_null() {
                        continue;
                    }
                    let ef = unsafe { &*(event.data as *const MpvEventEndFile) };
                    if ef.reason == MPV_END_FILE_REASON_ERROR || ef.error < 0 {
                        self.is_playing = false;
                        updates.push(MpvUpdate::PlayState(false));
                        let msg = if ef.error != 0 {
                            unsafe { CStr::from_ptr(mpv_error_string(ef.error)) }
                                .to_string_lossy()
                                .into_owned()
                        } else {
                            "Playback error: unable to load track.".into()
                        };
                        updates.push(MpvUpdate::Error(msg));
                    } else if ef.reason == MPV_END_FILE_REASON_EOF {
                        if self.is_playing {
                            self.is_playing = false;
                            updates.push(MpvUpdate::PlayState(false));
                        }
                        updates.push(MpvUpdate::TrackFinished);
                    }
                }
                MPV_EVENT_SHUTDOWN => {
                    self.autoplay_on_load = false;
                    self.is_playing = false;
                    self.paused = false;
                    self.current_url.clear();
                    updates.push(MpvUpdate::Shutdown);
                }
                _ => {}
            }
        }
        updates
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            unsafe {
                mpv_set_wakeup_callback(self.ctx, wakeup_trampoline, ptr::null_mut());
                mpv_terminate_destroy(self.ctx);
            }
            self.ctx = ptr::null_mut();
        }
        if !self.wakeup_box.is_null() {
            unsafe {
                drop(Box::from_raw(self.wakeup_box));
            }
            self.wakeup_box = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn null_engine() -> AudioEngine {
        AudioEngine {
            ctx: ptr::null_mut(),
            wakeup_box: ptr::null_mut(),
            repeat_mode: RepeatMode::Off,
            current_url: String::new(),
            position: 0.0,
            duration: 0.0,
            is_playing: false,
            paused: false,
            autoplay_on_load: false,
            volume: 100,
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
        let mut engine = match AudioEngine::new(|| {}) {
            Ok(e) => e,
            Err(_) => null_engine(),
        };

        assert_eq!(engine.volume, 100);
        assert!(!engine.is_playing);
        assert_eq!(engine.repeat_mode, RepeatMode::Off);

        engine.set_volume(150);
        assert_eq!(engine.volume, 100);
        engine.set_volume(-10);
        assert_eq!(engine.volume, 0);
        engine.set_volume(42);
        assert_eq!(engine.volume, 42);

        assert_eq!(engine.cycle_repeat(), RepeatMode::All);
        assert_eq!(engine.cycle_repeat(), RepeatMode::One);
        assert_eq!(engine.cycle_repeat(), RepeatMode::Off);

        engine.set_pause_flag(false);
        engine.play("   ");
        assert!(!engine.is_playing);
        assert!(engine.current_url.is_empty());
    }

    #[test]
    fn mid_load_pause_overrides_autoplay() {
        let mut engine = null_engine();
        engine.play("https://example.com/track.mp3");
        assert!(engine.autoplay_on_load);
        assert!(!engine.is_playing);

        engine.toggle_play_pause();
        assert!(!engine.autoplay_on_load);
        assert!(!engine.is_playing);
        assert!(engine.paused);

        assert!(!engine.resolve_file_loaded_autoplay());
        assert!(!engine.is_playing);
        assert!(engine.paused);

        engine.toggle_play_pause();
        assert!(!engine.paused);
        assert!(engine.autoplay_on_load);
    }

    #[test]
    fn autoplay_starts_playing_on_file_loaded() {
        let mut engine = null_engine();
        engine.play("https://example.com/track.mp3");
        assert!(engine.autoplay_on_load);
        assert!(!engine.is_playing);

        assert!(engine.resolve_file_loaded_autoplay());
        assert!(engine.is_playing);
    }

    #[test]
    fn has_audio_track_checks_status_and_id() {
        assert!(has_audio_track(0, 1));
        assert!(has_audio_track(0, 2));
        assert!(!has_audio_track(0, 0));
        assert!(!has_audio_track(-1, 1));
        assert!(!has_audio_track(-10, 0));
    }
}
