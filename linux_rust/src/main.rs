#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod art;
mod audio_engine;
mod audio_ffmpeg;
mod audio_miniaudio;
mod autostart;
mod cache;
mod child_guard;
mod config;
mod discord_rpc;
mod download;
mod offline;
mod eq;
// Both platform parsers are compiled, but only one is used on each OS.
#[allow(dead_code)]
mod fonts;
mod fs_safe;
#[cfg(test)]
mod fixture_parity;
mod jam;
mod local;
mod local_tag_write;
mod local_tags;
mod lyrics;
mod mp4_extract;
mod mpris;
mod playlist_share;
mod qr;
mod remote;
mod search;
mod smtc;
mod spotify_port;
mod stats;
mod storage;
mod tiktok;
mod tray;
mod types;
mod updater;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use slint::winit_030::WinitWindowAccessor;
use slint::{
    Color, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode,
    VecModel,
};

use crate::art::{ArtManager, ArtResult};
use crate::audio_engine::{AudioEngine, AudioUpdate};
use crate::cache::TrackCache;
use crate::config::{
    normalize_hex_color, parse_hex_rgb, AppConfig, BackgroundMode, ConfigWatcher, FontScale,
    UiDensity, GLASS_THEME_PRESETS,
};
use crate::playlist_share::ExtractedPlaylist;
use crate::search::{SearchEvent, SearchManager};
use crate::storage::{AddTrackStatus, Storage};
use crate::types::{
    format_duration, hide_window, matches_filter, sort_tracks, trim_allocator, Playlist,
    PlaylistSortMode, RepeatMode, ShuffleState, SourceMode, Track, UpNextQueue,
};

slint::include_modules!();

const STREAM_URL_TTL_SECS: u64 = 2 * 3600;
const ART_CACHE_MAX: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SleepMode {
    Off,
    Minutes15,
    Minutes30,
    Minutes60,
    EndOfTrack,
}

impl SleepMode {
    fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::Minutes15,
            2 => Self::Minutes30,
            3 => Self::Minutes60,
            4 => Self::EndOfTrack,
            _ => Self::Off,
        }
    }

    fn as_i32(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Minutes15 => 1,
            Self::Minutes30 => 2,
            Self::Minutes60 => 3,
            Self::EndOfTrack => 4,
        }
    }

    fn duration_secs(self) -> Option<u64> {
        match self {
            Self::Minutes15 => Some(15 * 60),
            Self::Minutes30 => Some(30 * 60),
            Self::Minutes60 => Some(60 * 60),
            Self::Off | Self::EndOfTrack => None,
        }
    }
}

const SLEEP_FADE_SECS: u64 = 3;
const SLEEP_FADE_STEP_MS: u64 = 150;
const SLEEP_FADE_STEPS: u8 = 20;

struct AppState {
    tray: tray::TrayHandle,
    tray_enabled: bool,
    window_hidden: bool,
    shutting_down: bool,
    shutdown_timers: [Rc<Timer>; 3],
    auto_sleep_timer: Rc<Timer>,
    auto_sleep_gen: u64,
    auto_sleep_signature: Option<(bool, bool, bool, bool, bool, u64)>,
    auto_sleep_preview: Option<bool>,
    config: AppConfig,
    watcher: ConfigWatcher,
    storage: Storage,
    cache: TrackCache,
    offline: offline::OfflineStore,
    offline_download: offline::OfflineDownloadManager,
    search: SearchManager,
    art: ArtManager,
    audio: AudioEngine,
    discord_rpc: discord_rpc::DiscordRpc,
    remote_status: Arc<std::sync::Mutex<remote::RemoteStatus>>,
    remote_server: remote::RemoteServer,
    mpris: mpris::MprisHandle,
    smtc: smtc::SmtcHandle,
    mp4_extractor: Arc<mp4_extract::Mp4Extractor>,
    tiktok_manager: Arc<tiktok::TiktokManager>,
    downloader: Arc<download::SaveToLocalManager>,
    prewarm: cache::PrewarmManager,
    jam: jam::JamClient,
    jam_suppress_publish: bool,
    jam_pending_seek: Option<f64>,
    saved_session: Option<cache::SavedSession>,
    pending_resume_seek: Option<f64>,
    sleep_mode: SleepMode,
    sleep_deadline: Option<std::time::Instant>,
    sleep_fade_active: bool,
    sleep_pre_fade_vol: Option<i32>,
    sleep_fade_step: u8,
    sleep_gen: u64,
    radio_played_ids: HashSet<String>,
    radio_fetching: bool,
    radio_gen: u64,
    prewarm_triggered_url: String,
    tiktok_ready_track: Option<local::ConfirmedFile>,
    pending_rename: Option<local::ConfirmedFile>,
    pending_delete: Option<local::ConfirmedFile>,
    local_scan: Option<Arc<()>>,
    spotify_cancel: Option<Arc<AtomicBool>>,
    track_model: Rc<VecModel<TrackItem>>,
    up_next_model: Rc<VecModel<TrackItem>>,
    artist_tracks_model: Rc<VecModel<TrackItem>>,
    artist_tracks: Vec<Track>,
    artist_browser_url: Option<String>,
    artist_gen: Arc<AtomicU64>,
    suggestion_model: Rc<VecModel<SharedString>>,
    suggestion_gen: Arc<AtomicU64>,
    recent_queries: Vec<String>,
    last_hovered_track_key: String,
    speculative_batch_keys: HashSet<String>,
    speculative_batch_started: Option<std::time::Instant>,
    lyrics_model: Rc<VecModel<LyricLineItem>>,
    settings_local_folders_model: Rc<VecModel<SharedString>>,
    settings_draft_folders: Vec<String>,
    available_fonts: Vec<String>,
    home_top_tracks: Vec<stats::WrappedTrack>,
    home_recent_tracks: Vec<Track>,
    playlist_model: Rc<VecModel<SharedString>>,
    playlist_cards_model: Rc<VecModel<PlaylistCardItem>>,
    playlist_sort_modes: HashMap<String, PlaylistSortMode>,
    expanded_playlists: HashSet<String>,
    queue: Vec<Track>,
    up_next: UpNextQueue,
    last_main_queue_index: Option<usize>,
    shuffle: ShuffleState,
    local_tracks: Vec<Track>,
    active_source: SourceMode,
    playing_index: Option<usize>,
    playing_playlist_id: Option<String>,
    current_track: Option<Track>,
    search_gen: u64,
    pending_query: String,
    loaded_wallpaper_path: String,
    art_cache: HashMap<String, (Image, (u8, u8, u8))>,
    volume_dirty: bool,
    latest_release_url: Option<String>,
    lyrics_lines: Vec<lyrics::LyricLine>,
    lyrics_synced: bool,
    lyrics_gen: Arc<AtomicU64>,
    saved_full_size: Option<slint::LogicalSize>,
    play_tracker: stats::ActivePlayTracker,
    stats_tracks_model: Rc<VecModel<StatsTrackItem>>,
    stats_artists_model: Rc<VecModel<StatsArtistItem>>,
    tag_editor_path: Option<PathBuf>,
    tag_editor_cover_path: Option<PathBuf>,
}

fn format_plays_label(plays: u64) -> String {
    if plays == 1 {
        "1 play".to_string()
    } else {
        format!("{plays} plays")
    }
}

fn sync_saved_session_to_ui(ui: &AppWindow, session: Option<&cache::SavedSession>) {
    if let Some(session) = session {
        ui.set_has_saved_session(true);
        ui.set_saved_session_title(session.track.title.as_str().into());
        ui.set_saved_session_artist(session.track.artist.as_str().into());
        ui.set_saved_session_pos_str(format_duration(session.position_secs.max(0.0) as i32).into());
    } else {
        ui.set_has_saved_session(false);
        ui.set_saved_session_title(SharedString::default());
        ui.set_saved_session_artist(SharedString::default());
        ui.set_saved_session_pos_str("0:00".into());
    }
}

fn save_current_session(state: &AppState) {
    if let Some(track) = state.current_track.as_ref() {
        if !track.url.trim().is_empty() {
            let _ = cache::save_session(track, state.audio.position);
        }
    }
}

fn radio_intent_unchanged(
    audio: &AudioEngine, generation: u64, expected: u64, deadline: Option<std::time::Instant>,
) -> bool {
    generation == expected && !audio.is_light_sleeping() && !audio.paused && !audio.is_playing && !audio.autoplay_on_load
        && deadline.is_none_or(|end| std::time::Instant::now() < end)
}

fn format_sleep_remaining(deadline: Option<std::time::Instant>, mode: SleepMode) -> String {
    match mode {
        SleepMode::Off => String::new(),
        SleepMode::EndOfTrack => "End of track".to_string(),
        SleepMode::Minutes15 | SleepMode::Minutes30 | SleepMode::Minutes60 => {
            let Some(deadline) = deadline else {
                return String::new();
            };
            let rem = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_secs();
            let mins = rem / 60;
            let secs = rem % 60;
            format!("{mins}:{secs:02} left")
        }
    }
}

fn restore_sleep_fade_volume(state: &mut AppState, ui: &AppWindow) {
    if let Some(prev) = state.sleep_pre_fade_vol.take() {
        state.audio.set_volume(prev);
        ui.set_volume(prev as f32);
    }
    state.sleep_fade_active = false;
    state.sleep_fade_step = 0;
}

fn cancel_sleep_fade_if_active(state: &mut AppState, ui: &AppWindow) {
    if !state.sleep_fade_active {
        return;
    }
    state.sleep_gen = state.sleep_gen.wrapping_add(1);
    restore_sleep_fade_volume(state, ui);
    state.sleep_mode = SleepMode::Off;
    state.sleep_deadline = None;
    ui.set_sleep_mode(0);
    ui.set_sleep_remaining_text(SharedString::default());
}

fn jam_role_to_i32(role: jam::JamRole) -> i32 {
    match role {
        jam::JamRole::Idle => 0,
        jam::JamRole::Host => 1,
        jam::JamRole::Guest => 2,
    }
}

fn build_jam_payload(state: &AppState) -> jam::JamPayload {
    let (track_url, title, artist, source) = match state.current_track.as_ref() {
        Some(t) => (t.url.clone(), t.title.clone(), t.artist.clone(), t.source.clone()),
        None => (String::new(), String::new(), String::new(), String::new()),
    };
    let paused = state.current_track.is_none() || !state.audio.is_playing;
    let host_name =
        config::resolve_welcome_name(&state.config.display_name).unwrap_or_else(|| "Host".into());
    jam::JamPayload {
        track_url,
        title,
        artist,
        source,
        paused,
        pos_secs: state.audio.position.max(0.0),
        updated_at_ms: jam::now_unix_ms(),
        host_name,
    }
}

fn publish_jam_state(state: &AppState) {
    if state.jam.role() == jam::JamRole::Host && !state.jam_suppress_publish {
        state.jam.publish(build_jam_payload(state));
    }
}

fn sync_paused_guest(audio: &mut AudioEngine, ui: &AppWindow, target: f64) {
    audio.set_paused(true);
    if audio.position != target {
        // seek_absolute also restarts an in-flight PCM load at the host offset.
        audio.seek_absolute(target);
    }
    update_playback_position(ui, audio.position);
    ui.set_is_playing(false);
}

fn apply_guest_jam_state(state: &mut AppState, ui: &AppWindow, payload: jam::JamPayload) {
    if state.jam.role() != jam::JamRole::Guest {
        return;
    }
    let target_pos = jam::compute_target_position(&payload, jam::now_unix_ms());
    let prev_suppress = state.jam_suppress_publish;
    state.jam_suppress_publish = true;

    if payload.track_url.trim().is_empty() {
        if state.current_track.is_some()
            && (state.audio.is_playing || state.audio.autoplay_on_load)
        {
            state.audio.set_paused(true);
            ui.set_is_playing(false);
            sync_external_media_state(state);
        }
        state.jam_suppress_publish = prev_suppress;
        return;
    }

    let same_track = state
        .current_track
        .as_ref()
        .is_some_and(|t| t.url == payload.track_url);

    if !same_track {
        let track = Track {
            id: payload.track_url.clone(),
            title: payload.title,
            artist: payload.artist,
            url: payload.track_url,
            source: if payload.source.trim().is_empty() {
                "Web".into()
            } else {
                payload.source
            },
            ..Default::default()
        };
        play_track(state, ui, track, None);
    }
    if payload.paused {
        state.jam_pending_seek = None;
        state.pending_resume_seek = None;
        sync_paused_guest(&mut state.audio, ui, target_pos);
        sync_external_media_state(state);
    } else if !same_track {
        if target_pos > 0.5 {
            state.jam_pending_seek = Some(target_pos);
        }
    } else {
        if !state.audio.is_playing && !state.audio.autoplay_on_load {
            state.audio.set_paused(false);
            ui.set_is_playing(state.audio.is_playing);
            sync_external_media_state(state);
        }
        if jam::should_nudge_seek(state.audio.position, target_pos) {
            state.jam_pending_seek = None;
            state.audio.seek_absolute(target_pos);
            update_playback_position(ui, state.audio.position);
        }
    }

    state.jam_suppress_publish = prev_suppress;
}

fn make_jam_event_handler(
    weak: slint::Weak<AppWindow>,
) -> impl Fn(jam::JamEvent) + Send + Sync + 'static {
    move |event: jam::JamEvent| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                match event {
                    jam::JamEvent::Connected { code, role } => {
                        ui.set_jam_role(jam_role_to_i32(role));
                        ui.set_jam_room_code(code.as_str().into());
                        ui.set_jam_status_text(
                            match role {
                                jam::JamRole::Host => "Hosting",
                                jam::JamRole::Guest => "Connected",
                                jam::JamRole::Idle => "Not connected",
                            }
                            .into(),
                        );
                        ui.set_jam_status_is_error(false);
                    }
                    jam::JamEvent::State(payload) => {
                        apply_guest_jam_state(&mut s, &ui, payload);
                    }
                    jam::JamEvent::Status(msg) => {
                        ui.set_jam_status_text(msg.into());
                        ui.set_jam_status_is_error(false);
                    }
                    jam::JamEvent::Error(err) => {
                        ui.set_jam_status_text(err.into());
                        ui.set_jam_status_is_error(true);
                    }
                    jam::JamEvent::Left => {
                        ui.set_jam_role(0);
                        ui.set_jam_room_code(SharedString::default());
                        ui.set_jam_status_text("Not connected".into());
                        ui.set_jam_status_is_error(false);
                    }
                }
            });
        });
    }
}

fn start_jam_join(state: &mut AppState, ui: &AppWindow, input: &str) {
    let relay = jam::normalize_relay_url(&state.config.jam_relay_url);
    let handler = make_jam_event_handler(ui.as_weak());
    match state.jam.join(input, &relay, handler) {
        Ok(code) => {
            ui.set_jam_role(jam_role_to_i32(jam::JamRole::Guest));
            ui.set_jam_room_code(code.as_str().into());
            ui.set_jam_join_input(SharedString::default());
            ui.set_jam_status_text("Connecting...".into());
            ui.set_jam_status_is_error(false);
            set_status(ui, &format!("Joining Jam {code}..."), false);
        }
        Err(err) => {
            ui.set_jam_status_text(err.as_str().into());
            ui.set_jam_status_is_error(true);
            set_status(ui, &err, true);
        }
    }
}

fn list_model<T: Clone + 'static>(rows: impl Iterator<Item = T>) -> ModelRc<T> {
    Rc::new(VecModel::from(rows.collect::<Vec<_>>())).into()
}

#[cfg(unix)]
fn home_hour() -> u32 {
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    // localtime_r initializes our private buffer only on success.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        if libc::localtime_r(&now, local.as_mut_ptr()).is_null() {
            return 12;
        }
        local.assume_init().tm_hour as u32
    }
}

#[cfg(not(unix))]
fn home_hour() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    (elapsed.as_secs() / 3600 % 24) as u32
}

fn home_thumb(state: &AppState, track: &Track) -> Option<Image> {
    if track.art_url.is_empty() {
        return None;
    }
    if let Some((img, _)) = state.art_cache.get(&track.art_url) {
        return Some(img.clone());
    }
    let art = state.art.get_cached(&track.art_url)?;
    (!art.thumb_rgba.is_empty()).then(|| rgba_to_slint_image(&art.thumb_rgba, art.thumb_w, art.thumb_h))
}

fn matches_wrapped(track: &Track, top: &stats::WrappedTrack) -> bool {
    track.title.eq_ignore_ascii_case(&top.title)
        && track.artist.eq_ignore_ascii_case(&top.artist)
        && (top.source.is_empty() || track.source.eq_ignore_ascii_case(&top.source))
}

fn find_wrapped<'a>(state: &'a AppState, top: &stats::WrappedTrack) -> Option<&'a Track> {
    state
        .cache
        .entries()
        .iter()
        .filter(|e| !e.track.url.is_empty() && matches_wrapped(&e.track, top))
        .min_by_key(|e| std::cmp::Reverse((e.last_used_ts, e.play_count)))
        .map(|e| &e.track)
        .or_else(|| {
            state
                .storage
                .favorites()
                .iter()
                .chain(state.storage.playlists().iter().flat_map(|pl| &pl.tracks))
                .chain(&state.local_tracks)
                .find(|t| !t.url.is_empty() && matches_wrapped(t, top))
        })
}

fn sync_home_greeting(ui: &AppWindow, cfg: &AppConfig) {
    let name = config::resolve_welcome_name(&cfg.display_name);
    ui.set_home_greeting(config::format_welcome_greeting(home_hour(), name.as_deref()).into());
}

fn refresh_home(state: &mut AppState, ui: &AppWindow) {
    sync_home_greeting(ui, &state.config);
    let summary = stats::load_wrapped_summary(&stats::default_stats_path());
    ui.set_home_stats_summary(format!(
        "{} | {}h {}m", format_plays_label(summary.total_plays),
        summary.total_minutes / 60, summary.total_minutes % 60
    ).into());
    state.home_top_tracks = summary.top_tracks.into_iter().take(6).collect();
    state.home_recent_tracks = state.cache.recent_tracks(4);
    ui.set_home_top_tracks(list_model(state.home_top_tracks.iter().map(|top| {
        let track = find_wrapped(state, top);
        let art = track.and_then(|t| home_thumb(state, t));
        HomeTrackItem {
            id: track.map_or("", |t| t.id.as_str()).into(),
            title: top.title.as_str().into(),
            artist: top.artist.as_str().into(),
            source: top.source.as_str().into(),
            play_count: top.plays.min(i32::MAX as u64) as i32,
            is_rtl: search::is_rtl_text(&top.title),
            has_art: art.is_some(),
            art: art.unwrap_or_default(),
            is_playing: state.current_track.as_ref().is_some_and(|t| matches_wrapped(t, top)),
            ..Default::default()
        }
    })));
    ui.set_home_playlists(list_model(state.storage.playlists().iter().take(5).map(|pl| {
        let art = pl.tracks.first().and_then(|t| home_thumb(state, t));
        HomePlaylistItem {
            id: pl.id.as_str().into(),
            name: pl.name.as_str().into(),
            track_count: pl.tracks.len() as i32,
            has_art: art.is_some(),
            art: art.unwrap_or_default(),
        }
    })));
    ui.set_home_recent_tracks(list_model(state.home_recent_tracks.iter().map(|t| {
        let art = home_thumb(state, t);
        HomeTrackItem {
            id: t.id.as_str().into(),
            title: t.title.as_str().into(),
            artist: t.artist.as_str().into(),
            source: t.source.as_str().into(),
            duration_str: format_duration(t.duration).into(),
            is_rtl: search::is_rtl_text(&t.title),
            has_art: art.is_some(),
            art: art.unwrap_or_default(),
            is_playing: state.current_track.as_ref().is_some_and(|cur| cur.identity_eq(t)),
            ..Default::default()
        }
    })));
}

fn clear_home_models(state: &mut AppState, ui: &AppWindow) {
    ui.set_home_top_tracks(ModelRc::default());
    ui.set_home_playlists(ModelRc::default());
    ui.set_home_recent_tracks(ModelRc::default());
    state.home_top_tracks = Vec::new();
    state.home_recent_tracks = Vec::new();
}

fn play_home_track(state: &mut AppState, ui: &AppWindow, track: Track) {
    state.playing_playlist_id = None;
    ui.set_playing_playlist_index(-1);
    let idx = state.queue.iter().position(|t| t.identity_eq(&track));
    if let Some(i) = idx {
        state.shuffle.on_user_select(i, state.queue.len());
    }
    play_track(state, ui, track, idx);
}

fn play_home_collection(state: &mut AppState, ui: &AppWindow, id: Option<&str>, shuffle: bool) {
    let (tracks, index) = if let Some(id) = id {
        let Some((i, pl)) = state.storage.playlists().iter().enumerate().find(|(_, pl)| pl.id == id) else {
            return;
        };
        (pl.tracks.clone(), i as i32)
    } else {
        (state.storage.favorites().to_vec(), -1)
    };
    if tracks.is_empty() {
        set_status(ui, if id.is_some() { "Empty playlist" } else { "No favorites" }, false);
        return;
    }
    state.playing_playlist_id = id.map(str::to_owned);
    ui.set_playing_playlist_index(index);
    state.queue = tracks;
    let idx = if shuffle {
        state.shuffle.start_shuffled(state.queue.len()).unwrap_or(0)
    } else {
        state.shuffle = ShuffleState::default();
        0
    };
    ui.set_shuffle_enabled(shuffle);
    play_track_at(state, ui, idx);
}

fn populate_stats_modal(state: &AppState, ui: &AppWindow) {
    let summary = stats::load_wrapped_summary(&stats::default_stats_path());
    ui.set_stats_total_plays(summary.total_plays.to_string().into());
    ui.set_stats_total_time(summary.formatted_time.into());
    let track_items: Vec<StatsTrackItem> = summary
        .top_tracks
        .into_iter()
        .enumerate()
        .map(|(idx, item)| StatsTrackItem {
            rank: format!("{}.", idx + 1).into(),
            title: item.title.into(),
            artist: item.artist.into(),
            plays_str: format_plays_label(item.plays).into(),
            is_rtl: item.is_rtl,
        })
        .collect();
    let artist_items: Vec<StatsArtistItem> = summary
        .top_artists
        .into_iter()
        .enumerate()
        .map(|(idx, item)| StatsArtistItem {
            rank: format!("{}.", idx + 1).into(),
            name: item.name.into(),
            plays_str: format_plays_label(item.plays).into(),
            is_rtl: item.is_rtl,
        })
        .collect();
    state.stats_tracks_model.set_vec(track_items);
    state.stats_artists_model.set_vec(artist_items);
}

fn clear_stats_modal(state: &AppState, ui: &AppWindow) {
    ui.set_show_stats_modal(false);
    ui.set_stats_confirm_reset(false);
    state.stats_tracks_model.set_vec(Vec::new());
    state.stats_artists_model.set_vec(Vec::new());
    trim_allocator();
}

fn decode_tag_editor_preview(bytes: &[u8]) -> Option<Image> {
    let img = image::load_from_memory(bytes).ok()?;
    let thumb = img.thumbnail(144, 144).to_rgba8();
    drop(img);
    let image = rgba_to_slint_image(thumb.as_raw(), thumb.width(), thumb.height());
    drop(thumb);
    trim_allocator();
    Some(image)
}

fn apply_refreshed_local_metadata(
    state: &mut AppState,
    ui: &AppWindow,
    target_str: &str,
    refreshed: &Track,
) {
    let update_entry = |entry: &mut Track| {
        if entry.url == target_str || entry.id == target_str {
            entry.title.clone_from(&refreshed.title);
            entry.artist.clone_from(&refreshed.artist);
            entry.art_url.clone_from(&refreshed.art_url);
        }
    };
    for entry in &mut state.local_tracks {
        update_entry(entry);
    }
    for entry in state.queue.iter_mut().chain(state.up_next.tracks_mut()) {
        update_entry(entry);
    }
    refresh_up_next_ui(state, ui);
    if let Some(cur) = state.current_track.as_mut() {
        if cur.url == target_str || cur.id == target_str {
            cur.title.clone_from(&refreshed.title);
            cur.artist.clone_from(&refreshed.artist);
            cur.art_url.clone_from(&refreshed.art_url);
            ui.set_current_title(if cur.title.is_empty() {
                "Unknown Title".into()
            } else {
                cur.title.as_str().into()
            });
            ui.set_current_artist(if cur.artist.is_empty() {
                "Unknown Artist".into()
            } else {
                cur.artist.as_str().into()
            });
            ui.set_current_is_rtl(search::is_rtl_track(&cur.title, &cur.artist));
            sync_external_media_state(state);
        }
    }
}

fn rgba_to_slint_image(rgba: &[u8], w: u32, h: u32) -> Image {
    let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(rgba, w, h);
    Image::from_rgba8(buf)
}

fn generate_frosted_grain_image() -> Image {
    const SIZE: u32 = 128;
    // One shared base texture, at full alpha range. Intensity is an Image opacity.
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(SIZE, SIZE);
    let mut seed: u32 = 0x9E37_79B9;
    for pixel in pixels.make_mut_slice() {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let lum = if (seed & 1) == 0 { 255 } else { 180 };
        let alpha = ((seed >> 8) & 0xFF) as u8;
        *pixel = Rgba8Pixel {
            r: lum,
            g: lum,
            b: lum,
            a: alpha,
        };
    }
    Image::from_rgba8(pixels)
}

fn ensure_frosted_grain_image(ui: &AppWindow) {
    let theme = ui.global::<Theme>();
    if theme.get_grain_image().size().width == 0 {
        theme.set_grain_image(generate_frosted_grain_image());
    }
}

fn preview_seek(ui: &AppWindow, seconds: f32) {
    let duration = ui.get_duration_sec();
    let seconds = if duration > 0.0 { seconds.clamp(0.0, duration) } else { seconds.max(0.0) };
    // Format only when the displayed second changes, not on every pointer move.
    let text = ui.get_position_str();
    let displayed_second = text.split_once(':').and_then(|(minutes, seconds)| {
        Some(minutes.parse::<i32>().ok()? * 60 + seconds.parse::<i32>().ok()?)
    });
    if displayed_second != Some(seconds as i32) {
        ui.set_position_str(slint::format!(
            "{}:{:02}",
            seconds as i32 / 60,
            seconds as i32 % 60
        ));
    }
    ui.set_position_sec(seconds);
}

fn update_playback_position(ui: &AppWindow, seconds: f64) {
    if !ui.get_seek_dragging() {
        preview_seek(ui, seconds as f32);
    }
}

fn color_from_rgb((r, g, b): (u8, u8, u8)) -> Color {
    Color::from_rgb_u8(r, g, b)
}

fn is_local_track_source(source: &str) -> bool {
    source.eq_ignore_ascii_case("Local") || source.eq_ignore_ascii_case("TikTok")
}

fn load_wallpaper_image(path: &str) -> Option<Image> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = if let Some(rest) = trimmed.strip_prefix("~/") {
        std::env::var_os("HOME")
            .map(|h| std::path::PathBuf::from(h).join(rest))
            .unwrap_or_else(|| std::path::PathBuf::from(trimmed))
    } else {
        std::path::PathBuf::from(trimmed)
    };
    let img = image::open(&resolved).ok()?;
    let img = if img.width() > 1280 || img.height() > 800 {
        img.resize(1280, 800, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.into_rgba8();
    let (w, h) = rgba.dimensions();
    Some(rgba_to_slint_image(rgba.as_raw(), w, h))
}

fn apply_theme(
    ui: &AppWindow,
    cfg: &AppConfig,
    ambient: Option<(u8, u8, u8)>,
    loaded_wallpaper_path: &mut String,
) {
    let theme = ui.global::<Theme>();
    theme.set_font_family(cfg.font_family.as_str().into());
    theme.set_font_scale(cfg.font_scale.factor());
    theme.set_compact_density(cfg.ui_density.is_compact());
    theme.set_opacity(cfg.opacity);
    theme.set_bg_mode(cfg.background_mode as i32);
    theme.set_bg_color(color_from_rgb(parse_hex_rgb(&cfg.bg_hex)));
    theme.set_card_color(color_from_rgb(parse_hex_rgb(&cfg.card_hex)));
    theme.set_border_color(color_from_rgb(parse_hex_rgb(&cfg.border_hex)));
    let accent = parse_hex_rgb(&cfg.accent_hex);
    theme.set_accent_color(color_from_rgb(accent));
    theme.set_ambient_color(color_from_rgb(ambient.unwrap_or(accent)));
    theme.set_grain_alpha(cfg.frosted_grain);
    if cfg.frosted_grain > 0.001 {
        ensure_frosted_grain_image(ui);
    }
    theme.set_slider_center_out(cfg.slider_center_out);

    if cfg.background_mode == BackgroundMode::Wallpaper {
        if cfg.wallpaper_path != *loaded_wallpaper_path {
            if let Some(img) = load_wallpaper_image(&cfg.wallpaper_path) {
                theme.set_wallpaper_image(img);
                theme.set_has_wallpaper(true);
                *loaded_wallpaper_path = cfg.wallpaper_path.clone();
            } else {
                theme.set_wallpaper_image(Image::default());
                theme.set_has_wallpaper(false);
                loaded_wallpaper_path.clear();
            }
            trim_allocator();
        }
    } else if !loaded_wallpaper_path.is_empty() || theme.get_has_wallpaper() {
        theme.set_wallpaper_image(Image::default());
        trim_allocator();
        theme.set_has_wallpaper(false);
        loaded_wallpaper_path.clear();
    }
}

fn track_to_item(
    t: &Track,
    is_fav: bool,
    art_cache: &HashMap<String, (Image, (u8, u8, u8))>,
) -> TrackItem {
    let cached_thumb = if !t.art_url.is_empty() {
        art_cache.get(&t.art_url).map(|(thumb, _)| thumb.clone())
    } else {
        None
    };
    TrackItem {
        id: t.id.as_str().into(),
        url: t.url.as_str().into(),
        title: t.title.as_str().into(),
        artist: if t.artist.is_empty() {
            "Unknown Artist".into()
        } else {
            t.artist.as_str().into()
        },
        duration_str: format_duration(t.duration).into(),
        source: t.source.as_str().into(),
        has_art: cached_thumb.is_some(),
        art: cached_thumb.unwrap_or_default(),
        is_favorite: is_fav,
        is_mp4: t.url.to_ascii_lowercase().ends_with(".mp4"),
        can_rename: is_local_track_source(&t.source),
        is_rtl: search::is_rtl_track(&t.title, &t.artist),
    }
}

fn ensure_track_art(
    t: &Track,
    art_cache: &mut HashMap<String, (Image, (u8, u8, u8))>,
    art: &ArtManager,
) {
    if t.art_url.is_empty() || art_cache.contains_key(&t.art_url) {
        return;
    }
    if let Some(res) = art.get_cached(&t.art_url) {
        let thumb = rgba_to_slint_image(&res.thumb_rgba, res.thumb_w, res.thumb_h);
        art_cache.insert(res.url.clone(), (thumb, res.ambient_rgb));
    } else {
        art.request(&t.art_url);
    }
}

fn prune_art_cache(state: &mut AppState) {
    if state.art_cache.len() <= ART_CACHE_MAX {
        return;
    }
    let mut keep: HashSet<&str> = HashSet::new();
    if let Some(cur) = &state.current_track {
        if !cur.art_url.is_empty() {
            keep.insert(&cur.art_url);
        }
    }
    for t in state
        .queue
        .iter()
        .chain(state.up_next.tracks())
        .chain(&state.home_recent_tracks)
    {
        if !t.art_url.is_empty() {
            keep.insert(&t.art_url);
        }
    }
    for pl in state.storage.playlists() {
        if state.expanded_playlists.contains(&pl.id) {
            for t in &pl.tracks {
                if !t.art_url.is_empty() {
                    keep.insert(&t.art_url);
                }
            }
        }
    }
    let before = state.art_cache.len();
    state.art_cache.retain(|k, _| keep.contains(k.as_str()));
    if state.art_cache.len() < before {
        state.art_cache.shrink_to_fit();
    }
}

fn playlist_storage_index(state: &AppState, card_idx: i32) -> Option<usize> {
    let idx = usize::try_from(card_idx).ok()?;
    let card = state.playlist_cards_model.row_data(idx)?;
    state
        .storage
        .playlists()
        .iter()
        .position(|p| p.id == card.id.as_str())
}

fn filtered_playlist_tracks(pl: &Playlist, query: &str, sort_mode: PlaylistSortMode) -> Vec<Track> {
    let q = query.trim();
    let name_matches = !q.is_empty() && matches_filter(&pl.name, q);
    let filtered: Vec<Track> = pl
        .tracks
        .iter()
        .filter(|t| {
            q.is_empty()
                || name_matches
                || matches_filter(&t.title, q)
                || matches_filter(&t.artist, q)
        })
        .cloned()
        .collect();
    sort_tracks(&filtered, sort_mode)
}

fn current_ambient_rgb(state: &AppState) -> Option<(u8, u8, u8)> {
    state
        .current_track
        .as_ref()
        .and_then(|t| state.art_cache.get(&t.art_url))
        .map(|(_, rgb)| *rgb)
}

fn sync_settings_previews(ui: &AppWindow, cfg: &AppConfig) {
    sync_home_greeting(ui, cfg);
    ui.set_cfg_bg_preview(color_from_rgb(parse_hex_rgb(&cfg.bg_hex)));
    ui.set_cfg_card_preview(color_from_rgb(parse_hex_rgb(&cfg.card_hex)));
    ui.set_cfg_border_preview(color_from_rgb(parse_hex_rgb(&cfg.border_hex)));
    ui.set_cfg_accent_preview(color_from_rgb(parse_hex_rgb(&cfg.accent_hex)));
}

fn sync_settings_folders_model(
    model: &Rc<VecModel<SharedString>>,
    folders: &[String],
) {
    let items: Vec<SharedString> = folders.iter().map(|s| SharedString::from(s.as_str())).collect();
    model.set_vec(items);
}

fn sync_settings_to_ui(ui: &AppWindow, cfg: &AppConfig) {
    ui.set_start_on_home(cfg.start_on_home);
    ui.set_cfg_start_on_home(cfg.start_on_home);
    ui.set_cfg_launch_on_startup(cfg.launch_on_startup);
    ui.set_cfg_minimize_to_tray(cfg.minimize_to_tray);
    ui.set_cfg_display_name(cfg.display_name.as_str().into());
    ui.set_cfg_os_user(config::resolve_welcome_name("").unwrap_or_default().into());
    ui.set_cfg_font_family(cfg.font_family.as_str().into());
    ui.set_cfg_font_filter(SharedString::default());
    ui.set_cfg_font_scale(cfg.font_scale as i32);
    ui.set_cfg_ui_density(cfg.ui_density as i32);
    ui.set_updater_current_version(format!("v{}", updater::CURRENT_VERSION).into());
    ui.set_cfg_opacity(cfg.opacity);
    ui.set_cfg_bg_mode(cfg.background_mode as i32);
    ui.set_cfg_wallpaper_path(cfg.wallpaper_path.as_str().into());
    ui.set_cfg_bg_hex(cfg.bg_hex.as_str().into());
    ui.set_cfg_card_hex(cfg.card_hex.as_str().into());
    ui.set_cfg_border_hex(cfg.border_hex.as_str().into());
    ui.set_cfg_accent_hex(cfg.accent_hex.as_str().into());
    sync_settings_previews(ui, cfg);
    ui.set_cfg_frosted_grain(cfg.frosted_grain);
    ui.set_cfg_prefetch_count(cfg.startup_prefetch_count as i32);
    ui.set_cfg_discord_rpc(cfg.discord_rpc);
    ui.set_cfg_discord_rpc_show_song(cfg.discord_rpc_show_song);
    ui.set_cfg_discord_client_id(cfg.discord_client_id.as_str().into());
    ui.set_cfg_slider_center_out(cfg.slider_center_out);
    ui.set_cfg_loudness_norm(cfg.loudness_norm);
    ui.set_cfg_auto_sleep(cfg.auto_sleep);
    ui.set_cfg_radio_autoplay(cfg.radio_autoplay);
    ui.set_cfg_jam_relay_url(cfg.jam_relay_url.as_str().into());
}

fn clear_settings_fonts(state: &mut AppState, ui: &AppWindow) {
    state.available_fonts = Vec::new();
    ui.set_cfg_font_list(ModelRc::default());
}

fn apply_saved_settings(state: &mut AppState, ui: &AppWindow) {
    set_tray_enabled(state, ui, state.config.minimize_to_tray);
    state.auto_sleep_preview = None;
    state.audio.set_eq(&state.config.eq_config());
    sync_eq_ui(ui, &state.config);
    state.audio.set_loudness_norm(state.config.loudness_norm);
    if !state.config.start_on_home && ui.get_active_tab() == "home" {
        ui.set_active_tab("library".into());
        clear_home_models(state, ui);
        refresh_view_for_source(state, ui, &ui.get_search_query());
        trim_allocator();
    }
    let ambient = current_ambient_rgb(state);
    apply_theme(ui, &state.config, ambient, &mut state.loaded_wallpaper_path);
    sync_settings_to_ui(ui, &state.config);
}

fn cancel_settings(
    ui: &AppWindow,
    cfg: &AppConfig,
    ambient: Option<(u8, u8, u8)>,
    loaded_wallpaper_path: &mut String,
) {
    apply_theme(ui, cfg, ambient, loaded_wallpaper_path);
    sync_settings_to_ui(ui, cfg);
    ui.set_show_settings_modal(false);
    trim_allocator();
}

fn read_settings_from_ui(ui: &AppWindow, config: &AppConfig) -> AppConfig {
    let bg_mode = match ui.get_cfg_bg_mode() {
        1 => BackgroundMode::Wallpaper,
        2 => BackgroundMode::Color,
        _ => BackgroundMode::Transparent,
    };
    let mut cfg = AppConfig {
        opacity: ui.get_cfg_opacity(),
        background_mode: bg_mode,
        wallpaper_path: ui.get_cfg_wallpaper_path().to_string(),
        bg_hex: normalize_hex_color(&ui.get_cfg_bg_hex(), &config.bg_hex),
        card_hex: normalize_hex_color(&ui.get_cfg_card_hex(), &config.card_hex),
        border_hex: normalize_hex_color(&ui.get_cfg_border_hex(), &config.border_hex),
        accent_hex: normalize_hex_color(&ui.get_cfg_accent_hex(), &config.accent_hex),
        font_family: ui.get_cfg_font_family().to_string(),
        font_scale: FontScale::from_index(ui.get_cfg_font_scale()),
        ui_density: UiDensity::from_index(ui.get_cfg_ui_density()),
        start_on_home: ui.get_cfg_start_on_home(),
        launch_on_startup: ui.get_cfg_launch_on_startup(),
        minimize_to_tray: ui.get_cfg_minimize_to_tray(),
        display_name: ui.get_cfg_display_name().to_string(),
        frosted_grain: ui.get_cfg_frosted_grain(),
        startup_prefetch_count: ui.get_cfg_prefetch_count().max(0) as usize,
        discord_rpc: ui.get_cfg_discord_rpc(),
        discord_rpc_show_song: ui.get_cfg_discord_rpc_show_song(),
        discord_client_id: ui.get_cfg_discord_client_id().trim().to_string(),
        slider_center_out: ui.get_cfg_slider_center_out(),
        loudness_norm: ui.get_cfg_loudness_norm(),
        auto_sleep: ui.get_cfg_auto_sleep(),
        radio_autoplay: ui.get_cfg_radio_autoplay(),
        jam_relay_url: ui.get_cfg_jam_relay_url().trim().to_string(),
        ..config.clone()
    };
    cfg.clamp();
    cfg
}

fn set_status(ui: &AppWindow, msg: &str, is_error: bool) {
    ui.set_status_text(msg.into());
    ui.set_status_is_error(is_error);
}

fn set_user_volume(state: &mut AppState, percent: i32) {
    if state.sleep_fade_active {
        state.sleep_pre_fade_vol = Some(percent.clamp(0, 100));
    } else {
        state.audio.set_volume(percent);
    }
    state.volume_dirty = true;
}

fn flush_dirty_volume(state: &mut AppState) {
    if state.volume_dirty {
        let volume = state.sleep_pre_fade_vol.unwrap_or(state.audio.volume);
        let _ = config::save_volume(config::mpv_to_volume(volume));
        sync_external_media_state(state);
        state.volume_dirty = false;
    }
}

fn push_discord_rpc(state: &AppState) {
    let playing = state.audio.is_playing;
    state.discord_rpc.update(discord_rpc::PlaybackSnapshot {
        track: state.current_track.clone().filter(|_| playing || state.audio.paused),
        playing,
        paused: state.audio.paused,
        position_secs: state.audio.position,
        duration_secs: state.audio.duration,
        show_song: state.config.discord_rpc_show_song,
        icon_key: state.config.discord_rpc_icon_key.clone(),
    });
}

fn sync_external_media_state(state: &AppState) {
    push_discord_rpc(state);

    let playing = state.audio.is_playing;
    let status_str = if state.current_track.is_some() && playing {
        "Playing"
    } else if state.current_track.is_some() && state.audio.paused {
        "Paused"
    } else {
        "Stopped"
    };

    let (title, artist, source, art_url, track_id_seed) = match state.current_track.as_ref() {
        Some(t) => (
            t.title.clone(),
            t.artist.clone(),
            t.source.clone(),
            if t.art_url.starts_with("http://") || t.art_url.starts_with("https://") {
                t.art_url.clone()
            } else {
                String::new()
            },
            t.key(),
        ),
        None => (String::new(), String::new(), String::new(), String::new(), String::new()),
    };

    if let Ok(mut st) = state.remote_status.lock() {
        st.status = status_str;
        st.title = title.clone();
        st.artist = artist.clone();
        st.source = source;
        st.position = state.audio.position;
        st.duration = state.audio.duration;
    }

    state.tray.update_state(!state.window_hidden, state.audio.is_playing);
    state.mpris.update(mpris::MprisSnapshot {
        status: status_str,
        title: title.clone(),
        artist: artist.clone(),
        art_url,
        track_id_seed,
        duration_us: (state.audio.duration.max(0.0) * 1_000_000.0).round() as i64,
        position_us: (state.audio.position.max(0.0) * 1_000_000.0).round() as i64,
        volume: (state.sleep_pre_fade_vol.unwrap_or(state.audio.volume) as f64 / 100.0).clamp(0.0, 1.0),
        can_go_next: !state.queue.is_empty() || !state.up_next.is_empty(),
        can_go_previous: !state.queue.is_empty(),
        can_play: state.current_track.is_some() || !state.queue.is_empty(),
        can_pause: state.current_track.is_some(),
    });

    state.smtc.update(smtc::SmtcSnapshot {
        status: status_str,
        title,
        artist,
    });
}

fn track_to_reload<'a>(
    cmd: &remote::MediaCommand,
    audio: &AudioEngine,
    selected: Option<&'a Track>,
) -> Option<&'a Track> {
    selected.filter(|_| {
        audio.current_url.is_empty()
            && matches!(cmd, remote::MediaCommand::Play | remote::MediaCommand::Toggle)
    })
}

fn handle_media_command(state: &mut AppState, ui: &AppWindow, cmd: remote::MediaCommand) {
    if state.shutting_down { return; }
    if matches!(cmd, remote::MediaCommand::Activate | remote::MediaCommand::JoinJam(_)) {
        show_from_tray(state, ui);
    }
    if let Some(track) = track_to_reload(&cmd, &state.audio, state.current_track.as_ref()) {
        play_track(state, ui, track.clone(), state.playing_index);
        return;
    }
    match cmd {
        remote::MediaCommand::Activate => {}
        #[cfg(target_os = "linux")]
        remote::MediaCommand::SetVolume(percent) => {
            ui.set_volume(percent.into());
            set_user_volume(state, percent.into());
            flush_dirty_volume(state);
        }
        remote::MediaCommand::Toggle => {
            if state.current_track.is_none() && !state.queue.is_empty() {
                let queue_len = state.queue.len();
                let idx = state.shuffle.current_or_first(queue_len).unwrap_or(0);
                play_track_at(state, ui, idx);
            } else {
                let paused = state.audio.paused;
                state.audio.toggle_play_pause();
                ui.set_is_playing(state.audio.is_playing);
                if state.audio.paused != paused {
                    if state.audio.paused {
                        cancel_sleep_fade_if_active(state, ui);
                        save_current_session(state);
                    }
                    sync_external_media_state(state);
                    publish_jam_state(state);
                }
            }
        }
        remote::MediaCommand::Play => {
            if state.current_track.is_none() && !state.queue.is_empty() {
                let queue_len = state.queue.len();
                let idx = state.shuffle.current_or_first(queue_len).unwrap_or(0);
                play_track_at(state, ui, idx);
            } else if state.audio.paused || !state.audio.is_playing {
                state.audio.set_paused(false);
                ui.set_is_playing(state.audio.is_playing);
                sync_external_media_state(state);
                publish_jam_state(state);
            }
        }
        remote::MediaCommand::Pause => {
            state.radio_gen = state.radio_gen.wrapping_add(1);
            if state.current_track.is_some()
                && (state.audio.is_playing || state.audio.autoplay_on_load)
            {
                state.audio.set_paused(true);
                ui.set_is_playing(false);
                cancel_sleep_fade_if_active(state, ui);
                save_current_session(state);
                sync_external_media_state(state);
                publish_jam_state(state);
            }
        }
        remote::MediaCommand::Stop => {
            state.radio_gen = state.radio_gen.wrapping_add(1);
            cancel_sleep_fade_if_active(state, ui);
            state.audio.stop();
            state.current_track = None;
            state.playing_index = None;
            ui.set_playing_index(-1);
            ui.set_is_playing(false);
            ui.set_is_buffering(false);
            ui.set_position_sec(0.0);
            ui.set_position_str("0:00".into());
            sync_external_media_state(state);
            publish_jam_state(state);
        }
        remote::MediaCommand::Next => {
            if let Some(next_track) = state.up_next.pop_front() {
                refresh_up_next_ui(state, ui);
                play_track(state, ui, next_track, None);
                return;
            }
            let queue_len = state.queue.len();
            let current =
                effective_queue_index(state.playing_index, state.last_main_queue_index, queue_len);
            if let Some(idx) = state.shuffle.manual_next(current, queue_len) {
                play_track_at(state, ui, idx);
            }
        }
        remote::MediaCommand::Previous => {
            let current = state.playing_index;
            let queue_len = state.queue.len();
            if let Some(idx) = state.shuffle.manual_prev(current, queue_len) {
                play_track_at(state, ui, idx);
            }
        }
        remote::MediaCommand::JoinJam(code) => {
            ui.set_show_jam_modal(true);
            start_jam_join(state, ui, &code);
        }
    }
}

fn track_dedupe_key(t: &Track) -> &str {
    if !t.id.is_empty() {
        t.id.as_str()
    } else {
        t.url.as_str()
    }
}

fn apply_queue_to_ui(state: &mut AppState, ui: &AppWindow, tracks: Vec<Track>, append: bool) -> usize {
    if !append {
        state.audio.cancel_gapless();
        state.queue.clear();
        state.track_model.set_vec(Vec::new());
    }

    let mut seen: HashSet<String> = if append {
        state
            .queue
            .iter()
            .map(|t| track_dedupe_key(t).to_string())
            .filter(|k| !k.is_empty())
            .collect()
    } else {
        HashSet::new()
    };

    let mut added = 0usize;
    for t in tracks {
        let key = track_dedupe_key(&t);
        if append && !key.is_empty() && !seen.insert(key.to_string()) {
            continue;
        }
        if append && added == 0 {
            state.audio.cancel_gapless();
        }
        let is_fav = state.storage.is_favorite(&t);
        ensure_track_art(&t, &mut state.art_cache, &state.art);
        let item = track_to_item(&t, is_fav, &state.art_cache);
        state.track_model.push(item);
        state.queue.push(t);
        added += 1;
    }

    // Recompute active playing highlight if current track is in the visible list
    let playing_idx = state.current_track.as_ref().and_then(|cur| state.queue.iter().position(|t| t.identity_eq(cur)));
    state.playing_index = playing_idx;
    state.prewarm_triggered_url.clear();
    if append {
        state.shuffle.sync_appended(state.queue.len(), playing_idx);
    } else {
        state.shuffle.sync_replaced(state.queue.len(), playing_idx);
    }
    ui.set_playing_index(playing_idx.map(|i| i as i32).unwrap_or(-1));
    prune_art_cache(state);
    added
}

fn refresh_playlist_names(state: &mut AppState, ui: &AppWindow) {
    refresh_offline_summary(state, ui);
    let names: Vec<SharedString> = state
        .storage
        .playlists()
        .iter()
        .map(|p| format!("{} ({})", p.name, p.tracks.len()).into())
        .collect();
    state.playlist_model.set_vec(names);
    let len = state.storage.playlists().len() as i32;
    if ui.get_active_playlist_index() >= len {
        ui.set_active_playlist_index(len - 1);
    }
}

fn build_playlist_card_item(
    pl: &Playlist,
    filtered: &[Track],
    expanded: bool,
    sort_mode: PlaylistSortMode,
    can_reorder: bool,
    storage: &Storage,
    art_cache: &mut HashMap<String, (Image, (u8, u8, u8))>,
    art: &ArtManager,
) -> PlaylistCardItem {
    let tracks_model = if expanded {
        let mut items = Vec::with_capacity(filtered.len());
        for t in filtered {
            let is_fav = storage.is_favorite(t);
            ensure_track_art(t, art_cache, art);
            items.push(track_to_item(t, is_fav, art_cache));
        }
        ModelRc::from(Rc::new(VecModel::from(items)))
    } else {
        ModelRc::default()
    };
    PlaylistCardItem {
        id: pl.id.as_str().into(),
        name: pl.name.as_str().into(),
        count: filtered.len() as i32,
        expanded,
        sort_label: sort_mode.label().into(),
        can_reorder,
        tracks: tracks_model,
        ..Default::default()
    }
}

fn refresh_offline_summary(state: &AppState, ui: &AppWindow) {
    ui.set_offline_cache_summary(
        format!(
            "{} ({} tracks)",
            offline::format_bytes(state.offline.total_cache_bytes()),
            state.offline.cached_track_count()
        )
        .into(),
    );
}

fn refresh_playlist_cards(state: &mut AppState, ui: &AppWindow, query: &str) {
    refresh_offline_summary(state, ui);
    let progress = state.offline_download.progress();
    let playlists = state.storage.playlists();
    let playing_pl_id = state.playing_playlist_id.as_deref();
    let current_track = state.current_track.as_ref();
    let sort_modes = &state.playlist_sort_modes;
    let expanded_playlists = &state.expanded_playlists;
    let art_cache = &mut state.art_cache;
    let art = &state.art;

    let mut cards = Vec::with_capacity(playlists.len());
    let mut playing_pl_card_idx: i32 = -1;
    let mut playing_row_idx: i32 = -1;
    let q = query.trim();
    for pl in playlists {
        let sort_mode = sort_modes.get(&pl.id).copied().unwrap_or_default();
        let filtered = filtered_playlist_tracks(pl, q, sort_mode);
        if !q.is_empty() && filtered.is_empty() && !matches_filter(&pl.name, q) {
            continue;
        }
        let card_idx = cards.len() as i32;
        if playing_pl_id == Some(pl.id.as_str()) {
            playing_pl_card_idx = card_idx;
            playing_row_idx = current_track
                .and_then(|cur| filtered.iter().position(|t| t.identity_eq(cur)))
                .map(|i| i as i32)
                .unwrap_or(-1);
        }
        let expanded = expanded_playlists.contains(&pl.id);
        let can_reorder = q.is_empty() && sort_mode == PlaylistSortMode::Added;
        let mut card = build_playlist_card_item(
            pl,
            &filtered,
            expanded,
            sort_mode,
            can_reorder,
            &state.storage,
            art_cache,
            art,
        );
        let stats = state.offline.playlist_stats(pl);
        card.offline_cached = stats.pinned > 0;
        card.offline_downloading = progress.is_busy && progress.active_playlist_id == pl.id;
        card.offline_status = if card.offline_downloading {
            format!("Downloading {}/{}...", progress.completed, progress.total).into()
        } else if card.offline_cached {
            format!("Offline {}/{}", stats.pinned, stats.downloadable).into()
        } else {
            "".into()
        };
        cards.push(card);
    }
    ui.set_playing_playlist_index(playing_pl_card_idx);
    if state.active_source == SourceMode::Playlists {
        ui.set_playing_index(playing_row_idx);
    }
    state.playlist_cards_model.set_vec(cards);
    prune_art_cache(state);
}

fn register_offline_callbacks(ui: &AppWindow) {
    let weak = ui.as_weak();
    ui.on_playlist_download_offline(move |pidx| {
        let Some(ui) = weak.upgrade() else { return };
        with_global_state(|rc| {
            let mut state = rc.borrow_mut();
            let Some(index) = playlist_storage_index(&state, pidx) else { return };
            let playlist = state.storage.playlists()[index].clone();
            let weak = ui.as_weak();
            let result = state.offline_download.start(
                state.offline.clone(),
                playlist,
                move || {
                    let weak = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = weak.upgrade() else { return };
                        with_global_state(|rc| {
                            let mut state = rc.borrow_mut();
                            if state.shutting_down {
                                return;
                            }
                            let progress = state.offline_download.progress();
                            set_status(&ui, &progress.status_text, progress.failed > 0);
                            refresh_playlist_cards(&mut state, &ui, ui.get_search_query().as_str());
                        });
                    });
                },
            );
            if let Err(error) = result {
                set_status(&ui, &error, true);
            }
            refresh_playlist_cards(&mut state, &ui, ui.get_search_query().as_str());
        });
    });

    let weak = ui.as_weak();
    ui.on_playlist_cancel_offline(move || {
        let Some(ui) = weak.upgrade() else { return };
        with_global_state(|rc| {
            let mut state = rc.borrow_mut();
            state.offline_download.cancel();
            refresh_playlist_cards(&mut state, &ui, ui.get_search_query().as_str());
        });
    });

    let weak = ui.as_weak();
    ui.on_playlist_remove_offline(move |pidx| {
        let Some(ui) = weak.upgrade() else { return };
        with_global_state(|rc| {
            let mut state = rc.borrow_mut();
            let Some(index) = playlist_storage_index(&state, pidx) else { return };
            let id = state.storage.playlists()[index].id.clone();
            if state.offline_download.progress().active_playlist_id == id {
                state.offline_download.cancel();
            }
            if let Err(error) = state.offline.remove_playlist(&id) {
                set_status(&ui, &format!("Offline cache: {error}"), true);
            }
            refresh_playlist_cards(&mut state, &ui, ui.get_search_query().as_str());
        });
    });

    let weak = ui.as_weak();
    ui.on_clear_offline_cache(move || {
        let Some(ui) = weak.upgrade() else { return };
        with_global_state(|rc| {
            let mut state = rc.borrow_mut();
            state.offline_download.cancel();
            let weak = ui.as_weak();
            state.offline.clear_background(move |result| {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    with_global_state(|rc| {
                        let mut state = rc.borrow_mut();
                        if state.shutting_down { return; }
                        if let Err(error) = result { set_status(&ui, &format!("Offline cache: {error}"), true); }
                        refresh_playlist_cards(&mut state, &ui, ui.get_search_query().as_str());
                    });
                });
            });
            refresh_playlist_cards(&mut state, &ui, ui.get_search_query().as_str());
        });
    });
}

fn should_clear_query_on_source_switch(prev: SourceMode, next: SourceMode) -> bool {
    prev != next && next == SourceMode::Playlists
}

fn resolve_picker_track(
    state: &AppState,
    src_pl_idx: i32,
    track_idx: i32,
    q: &str,
) -> Option<Track> {
    if track_idx < 0 {
        state.current_track.clone()
    } else if src_pl_idx == -2 {
        state.artist_tracks.get(track_idx as usize).cloned()
    } else if src_pl_idx == -3 {
        state
            .home_top_tracks
            .get(track_idx as usize)
            .and_then(|top| find_wrapped(state, top).cloned())
    } else if src_pl_idx == -4 {
        state.home_recent_tracks.get(track_idx as usize).cloned()
    } else if src_pl_idx >= 0 {
        playlist_storage_index(state, src_pl_idx).and_then(|spi| {
            state.storage.playlists().get(spi).and_then(|pl| {
                let sort_mode = state
                    .playlist_sort_modes
                    .get(&pl.id)
                    .copied()
                    .unwrap_or_default();
                filtered_playlist_tracks(pl, q, sort_mode)
                    .into_iter()
                    .nth(track_idx as usize)
            })
        })
    } else {
        state.queue.get(track_idx as usize).cloned()
    }
}

fn persistence_error(ui: &AppWindow, message: &str) {
    // Only Library has a status footer.
    if ui.get_active_tab() == "home" {
        ui.set_active_tab("library".into());
    }
    set_status(ui, message, true);
}

fn playlist_result<T>(ui: &AppWindow, result: std::io::Result<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(error) => {
            persistence_error(ui, &format!("Could not save playlists: {error}"));
            None
        }
    }
}

fn add_track_to_playlist_and_sync(
    state: &mut AppState,
    ui: &AppWindow,
    pidx: usize,
    track: Track,
    q: &str,
) {
    match state.storage.add_track_to_playlist_checked(pidx, &track) {
        Ok(AddTrackStatus::Added) => {
            if state
                .storage
                .playlists()
                .get(pidx)
                .is_some_and(|pl| state.playing_playlist_id.as_ref() == Some(&pl.id))
            {
                state.queue.push(track);
                let queue_len = state.queue.len();
                let current = state.playing_index;
                state.shuffle.sync_appended(queue_len, current);
                refresh_next_track(state);
            }
            refresh_playlist_names(state, ui);
            if state.active_source == SourceMode::Playlists {
                refresh_playlist_cards(state, ui, q);
            }
            if ui.get_active_tab() == "home" {
                refresh_home(state, ui);
            }
            set_status(ui, "Added to playlist", false);
        }
        Ok(AddTrackStatus::Duplicate) => {
            let pl_name = state
                .storage
                .playlists()
                .get(pidx)
                .map(|p| p.name.as_str())
                .unwrap_or("playlist");
            set_status(ui, &format!("Already in '{pl_name}'"), false);
        }
        Ok(AddTrackStatus::InvalidPlaylist) => persistence_error(ui, "Playlist unavailable"),
        Err(error) => persistence_error(ui, &format!("Could not save playlist: {error}")),
    }
}

// Match the same non-empty IDs or URLs as Storage, independent of row order,
// playlist filters, and whether the visible model is also the playback queue.
fn row_matches_track(row: &TrackItem, track: &Track) -> bool {
    (!track.id.is_empty() && row.id == track.id.as_str())
        || (!track.url.is_empty() && row.url == track.url.as_str())
}

fn sync_favorite_rows(model: &impl Model<Data = TrackItem>, track: &Track, favorite: bool) {
    for (index, mut row) in model.iter().enumerate() {
        if row.is_favorite != favorite && row_matches_track(&row, track) {
            row.is_favorite = favorite;
            model.set_row_data(index, row);
        }
    }
}

fn toggle_and_sync_favorite(state: &mut AppState, ui: &AppWindow, track: &Track) {
    let favorite = match state.storage.toggle_favorite(track) {
        Ok(favorite) => favorite,
        Err(error) => {
            persistence_error(ui, &format!("Could not update favorites: {error}"));
            return;
        }
    };
    for model in [&state.track_model, &state.artist_tracks_model, &state.up_next_model] {
        sync_favorite_rows(model.as_ref(), track, favorite);
    }
    for card in state.playlist_cards_model.iter().filter(|card| card.expanded) {
        sync_favorite_rows(&card.tracks, track, favorite);
    }
    if let Some(current) = &state.current_track {
        ui.set_current_is_fav(state.storage.is_favorite(current));
    }
    if state.active_source == SourceMode::Favorites {
        let query = ui.get_search_query();
        let q = query.trim();
        let membership_changed = if favorite {
            matches_filter(&track.title, q) || matches_filter(&track.artist, q)
        } else {
            state.track_model.iter().any(|row| row_matches_track(&row, track))
        };
        if membership_changed {
            refresh_view_for_source(state, ui, q);
        }
    }
}

fn refresh_up_next_ui(state: &AppState, ui: &AppWindow) {
    ui.set_up_next_count(state.up_next.len() as i32);
    if ui.get_show_queue_overlay() {
        let items: Vec<TrackItem> = state
            .up_next
            .tracks()
            .iter()
            .map(|t| track_to_item(t, state.storage.is_favorite(t), &state.art_cache))
            .collect();
        state.up_next_model.set_vec(items);
    }
}

fn schedule_speculative_for_queue(state: &mut AppState, source: SourceMode) -> bool {
    if !matches!(source, SourceMode::YouTube | SourceMode::SoundCloud) {
        return false;
    }
    let candidates: Vec<Track> = state
        .queue
        .iter()
        .filter(|t| {
            cache::is_remote_stream_track(t) && state.cache.get_fresh_resolved_stream(t).is_none()
                && state.offline.lookup_local_path(offline::track_key(t)).is_none()
        })
        .take(5)
        .cloned()
        .collect();
    if candidates.is_empty() {
        return false;
    }
    state.speculative_batch_keys = candidates.iter().map(Track::key).collect();
    state.speculative_batch_started = Some(std::time::Instant::now());
    state
        .prewarm
        .schedule_speculative(candidates, |track, resolved| {
            let _ = slint::invoke_from_event_loop(move || {
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    s.cache
                        .set_speculative_stream(&track, resolved, STREAM_URL_TTL_SECS);
                });
            });
        });
    true
}

fn effective_queue_index(
    playing_index: Option<usize>,
    last_main_queue_index: Option<usize>,
    queue_len: usize,
) -> Option<usize> {
    playing_index
        .or(last_main_queue_index)
        .filter(|&i| i < queue_len)
}

fn refresh_next_track(state: &mut AppState) {
    state.prewarm_triggered_url.clear();
    state.audio.cancel_gapless();
    schedule_next_prewarm(state);
}

fn schedule_next_prewarm(state: &AppState) {
    let Some(next_track) = cache::select_next_prewarm_track(
        state.up_next.tracks(),
        &state.queue,
        &state.shuffle,
        state.audio.repeat_mode,
        effective_queue_index(
            state.playing_index,
            state.last_main_queue_index,
            state.queue.len(),
        ),
        &state.cache,
    )
    .cloned() else {
        return;
    };

    if state.offline.lookup_local_path(offline::track_key(&next_track)).is_some() {
        return;
    }

    state
        .prewarm
        .schedule_resolved(next_track, |track, resolved| {
            let _ = slint::invoke_from_event_loop(move || {
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    s.cache
                        .set_resolved_stream(&track, resolved, STREAM_URL_TTL_SECS);
                    let _ = s.cache.save();
                });
            });
        });
}

fn maybe_speculative_prewarm(state: &mut AppState, track: Track) {
    if !cache::is_remote_stream_track(&track)
        || state.cache.get_fresh_resolved_stream(&track).is_some()
        || state.offline.lookup_local_path(offline::track_key(&track)).is_some()
    {
        return;
    }
    let key = track.key();
    if key.is_empty() || state.last_hovered_track_key == key {
        return;
    }
    // Don't cancel a fresh in-flight top-5 speculative batch on row hover.
    if state.speculative_batch_keys.contains(&key)
        && state
            .speculative_batch_started
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
    {
        return;
    }
    if state
        .speculative_batch_started
        .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
    {
        return;
    }
    state.last_hovered_track_key = key;
    state
        .prewarm
        .schedule_speculative(vec![track], |track, resolved| {
            let _ = slint::invoke_from_event_loop(move || {
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    s.cache
                        .set_speculative_stream(&track, resolved, STREAM_URL_TTL_SECS);
                });
            });
        });
}

fn open_url_in_browser(url: &str) {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") && !trimmed.starts_with("http://") {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        // Use rundll32 instead of cmd /C start so `&` in query URLs is never parsed by cmd.exe.
        let mut cmd = Command::new("rundll32");
        cmd.args(["url.dll,FileProtocolHandler", trimmed]);
        hide_window(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(trimmed).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(trimmed).spawn();
    }
}

fn clear_search_suggestions(state: &mut AppState, ui: &AppWindow, timer: &Timer) {
    timer.stop();
    state.suggestion_gen.fetch_add(1, Ordering::SeqCst);
    let had = ui.get_show_search_suggestions() || state.suggestion_model.row_count() > 0;
    state.suggestion_model.set_vec(Vec::new());
    ui.set_show_search_suggestions(false);
    if had {
        trim_allocator();
    }
}

fn push_unique_suggestion(out: &mut Vec<String>, seen: &mut HashSet<String>, cand: &str, max: usize) {
    if out.len() >= max {
        return;
    }
    let t = cand.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("Unknown Artist") {
        return;
    }
    let key = t.to_lowercase();
    if seen.insert(key) {
        out.push(t.to_string());
    }
}

fn classify_suggestion<'a>(
    raw: &'a str,
    q: &str,
    prefix: &mut Vec<&'a str>,
    substr: &mut Vec<&'a str>,
) {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("Unknown Artist") {
        return;
    }
    let lower = t.to_lowercase();
    if lower == q {
        return;
    }
    if lower.starts_with(q) {
        prefix.push(t);
    } else if lower.contains(q) {
        substr.push(t);
    }
}

fn compute_local_suggestions(state: &AppState, query: &str, max: usize) -> Vec<String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() || max == 0 {
        return Vec::new();
    }
    let mut prefix: Vec<&str> = Vec::new();
    let mut substr: Vec<&str> = Vec::new();
    for rq in &state.recent_queries {
        classify_suggestion(rq, &q, &mut prefix, &mut substr);
    }
    for t in &state.local_tracks {
        classify_suggestion(&t.title, &q, &mut prefix, &mut substr);
        classify_suggestion(&t.artist, &q, &mut prefix, &mut substr);
    }
    for e in state.cache.entries() {
        classify_suggestion(&e.track.title, &q, &mut prefix, &mut substr);
        classify_suggestion(&e.track.artist, &q, &mut prefix, &mut substr);
    }
    let mut out = Vec::with_capacity(max);
    let mut seen = HashSet::new();
    for s in prefix.into_iter().chain(substr) {
        push_unique_suggestion(&mut out, &mut seen, s, max);
        if out.len() >= max {
            break;
        }
    }
    out
}

fn merge_suggestions(local: Vec<String>, remote: Vec<String>, max: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(max);
    let mut seen = HashSet::new();
    for s in local.into_iter().chain(remote) {
        push_unique_suggestion(&mut out, &mut seen, &s, max);
        if out.len() >= max {
            break;
        }
    }
    out
}

fn close_artist_view(state: &mut AppState, ui: &AppWindow) {
    state.artist_gen.fetch_add(1, Ordering::SeqCst);
    let had = ui.get_show_artist_view() || !state.artist_tracks.is_empty();
    state.artist_tracks.clear();
    state.artist_browser_url = None;
    state.artist_tracks_model.set_vec(Vec::new());
    ui.set_show_artist_view(false);
    ui.set_artist_view_name("".into());
    ui.set_artist_view_source("".into());
    ui.set_artist_view_is_rtl(false);
    ui.set_artist_view_loading(false);
    ui.set_artist_view_status("".into());
    ui.set_artist_view_can_open_browser(false);
    if had {
        trim_allocator();
    }
}

fn populate_artist_tracks(state: &mut AppState, ui: &AppWindow, tracks: Vec<Track>) {
    let mut items = Vec::with_capacity(tracks.len());
    for t in &tracks {
        ensure_track_art(t, &mut state.art_cache, &state.art);
        items.push(track_to_item(t, state.storage.is_favorite(t), &state.art_cache));
    }
    let empty = tracks.is_empty();
    state.artist_tracks = tracks;
    state.artist_tracks_model.set_vec(items);
    ui.set_artist_view_loading(false);
    ui.set_artist_view_status(if empty {
        "No tracks found for this artist.".into()
    } else {
        "".into()
    });
}

fn open_artist_view(
    state: &mut AppState,
    ui: &AppWindow,
    artist_name: &str,
    channel_id: Option<&str>,
    channel_url: Option<&str>,
    source: SourceMode,
) {
    let name = artist_name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("Unknown Artist") {
        return;
    }
    let gen = state.artist_gen.fetch_add(1, Ordering::SeqCst) + 1;
    state.artist_tracks.clear();
    state.artist_tracks_model.set_vec(Vec::new());

    let effective_source = match source {
        SourceMode::YouTube | SourceMode::SoundCloud | SourceMode::Local => source,
        _ => SourceMode::YouTube,
    };
    let source_label = match effective_source {
        SourceMode::SoundCloud => "SoundCloud",
        SourceMode::Local => "Local",
        _ => "YouTube",
    };
    let browser_url =
        search::artist_browser_url(name, channel_id, channel_url, effective_source);
    state.artist_browser_url = browser_url.clone();

    ui.set_show_artist_view(true);
    ui.set_artist_view_name(name.into());
    ui.set_artist_view_source(source_label.into());
    ui.set_artist_view_is_rtl(search::is_rtl_text(name));
    ui.set_artist_view_can_open_browser(browser_url.is_some());

    if effective_source == SourceMode::Local {
        let mut matches: Vec<Track> = state
            .local_tracks
            .iter()
            .filter(|t| t.artist.trim().eq_ignore_ascii_case(name))
            .cloned()
            .collect();
        if matches.is_empty() {
            let needle = name.to_lowercase();
            matches = state
                .local_tracks
                .iter()
                .filter(|t| t.artist.to_lowercase().contains(&needle))
                .cloned()
                .collect();
        }
        populate_artist_tracks(state, ui, matches);
        return;
    }

    ui.set_artist_view_loading(true);
    ui.set_artist_view_status("".into());
    let agent_lock = state.search.http_agent();
    let gen_arc = Arc::clone(&state.artist_gen);
    let artist_owned = name.to_string();
    let cid_owned = channel_id.map(str::to_string);
    let curl_owned = channel_url.map(str::to_string);
    let weak = ui.as_weak();
    let _ = std::thread::Builder::new()
        .name("flyplayer-artist".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let res = search::fetch_artist_tracks(
                &agent_lock,
                &artist_owned,
                cid_owned.as_deref(),
                curl_owned.as_deref(),
                effective_source,
                gen,
                &gen_arc,
            );
            if gen_arc.load(Ordering::SeqCst) != gen {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    if s.artist_gen.load(Ordering::SeqCst) != gen || !ui.get_show_artist_view() {
                        return;
                    }
                    match res {
                        Ok(tracks) => populate_artist_tracks(&mut s, &ui, tracks),
                        Err(err) => {
                            s.artist_tracks.clear();
                            s.artist_tracks_model.set_vec(Vec::new());
                            ui.set_artist_view_loading(false);
                            ui.set_artist_view_status(err.into());
                        }
                    }
                });
            });
        });
}

fn open_artist_for_track(state: &mut AppState, ui: &AppWindow, track: &Track) {
    let source = if is_local_track_source(&track.source) {
        SourceMode::Local
    } else {
        SourceMode::from_str_lossy(&track.source)
    };
    open_artist_view(
        state,
        ui,
        &track.artist,
        track.channel_id.as_deref(),
        track.channel_url.as_deref(),
        source,
    );
}

fn sync_lyrics_position(ui: &AppWindow, lines: &[lyrics::LyricLine], position: f64) {
    let index = lyrics::active_line_index(lines, position).map_or(-1, |idx| idx as i32);
    if ui.get_lyrics_active_index() != index {
        ui.set_lyrics_active_index(index);
        ui.set_lyrics_scroll_y(-(index as f32 * 38.0 - 120.0).max(0.0));
    }
}

fn clear_lyrics_state(state: &mut AppState, ui: &AppWindow) {
    state.lyrics_gen.fetch_add(1, Ordering::SeqCst);
    state.lyrics_lines.clear();
    state.lyrics_lines.shrink_to_fit();
    state.lyrics_synced = false;
    state.lyrics_model.set_vec(Vec::new());
    ui.set_lyrics_active_index(-1);
    ui.set_lyrics_synced(false);
    ui.set_lyrics_loading(false);
    ui.set_lyrics_status("".into());
    ui.set_lyrics_scroll_y(0.0);
}

fn fetch_lyrics_for_current(state: &mut AppState, ui: &AppWindow) {
    if !ui.get_show_lyrics_drawer() {
        return;
    }
    let gen = state.lyrics_gen.fetch_add(1, Ordering::SeqCst) + 1;
    state.lyrics_lines.clear();
    state.lyrics_synced = false;
    state.lyrics_model.set_vec(Vec::new());
    ui.set_lyrics_active_index(-1);
    ui.set_lyrics_synced(false);
    ui.set_lyrics_scroll_y(0.0);

    let Some(track) = state.current_track.clone() else {
        ui.set_lyrics_loading(false);
        ui.set_lyrics_status("Play a track to load lyrics".into());
        return;
    };

    ui.set_lyrics_loading(true);
    ui.set_lyrics_status("".into());
    let agent_lock = state.search.http_agent();
    let gen_ref = Arc::clone(&state.lyrics_gen);
    let weak = ui.as_weak();

    let _ = std::thread::Builder::new()
        .name("lyrics-worker".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let agent = agent_lock.get_or_init(|| {
                ureq::AgentBuilder::new()
                    .timeout_connect(Duration::from_secs(4))
                    .timeout_read(Duration::from_secs(5))
                    .timeout(Duration::from_secs(5))
                    .build()
            });
            let res = lyrics::fetch_lyrics(agent, &track.title, &track.artist, track.duration);
            if gen_ref.load(Ordering::SeqCst) != gen {
                return;
            }
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    if s.lyrics_gen.load(Ordering::SeqCst) != gen || !ui.get_show_lyrics_drawer() {
                        return;
                    }
                    ui.set_lyrics_loading(false);
                    match res {
                        Ok(Some(found)) => {
                            let items: Vec<LyricLineItem> = found
                                .lines
                                .iter()
                                .map(|l| LyricLineItem {
                                    text: l.text.as_str().into(),
                                    is_rtl: l.is_rtl,
                                })
                                .collect();
                            s.lyrics_synced = found.synced;
                            s.lyrics_lines = found.lines;
                            s.lyrics_model.set_vec(items);
                            ui.set_lyrics_synced(found.synced);
                            if found.synced {
                                sync_lyrics_position(&ui, &s.lyrics_lines, s.audio.position);
                            } else {
                                ui.set_lyrics_status("Unsynced lyrics".into());
                            }
                        }
                        Ok(None) => {
                            ui.set_lyrics_status("No lyrics found".into());
                        }
                        Err(err) => {
                            ui.set_lyrics_status(err.into());
                        }
                    }
                });
            });
        });
}

fn clear_share_qr(ui: &AppWindow) {
    ui.set_share_qr_image(Image::default());
    ui.set_share_has_qr(false);
    ui.set_share_qr_note("".into());
}

fn start_save_to_local(state: &AppState, ui: &AppWindow, track: Track) {
    if is_local_track_source(&track.source) {
        set_status(ui, "Track is already in Local library", false);
        return;
    }
    let target_dir = state.config.primary_local_dir();
    let weak_status = ui.as_weak();
    let weak_done = ui.as_weak();
    ui.set_saving_to_local(true);
    set_status(ui, &format!("Saving '{}' to Local...", track.title), false);
    if let Err(err) = state.downloader.start(
        track,
        target_dir,
        move |msg| {
            let weak = weak_status.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    set_status(&ui, &msg, false);
                }
            });
        },
        move |res| {
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak_done.upgrade() else { return;
                };
                ui.set_saving_to_local(false);
                match res {
                    Ok(saved_track) => {
                        let title = saved_track.title.clone();
                        with_global_state(|rc| {
                            let mut s = rc.borrow_mut();
                            restart_pending_scan(&mut s, &ui);
                            if !s.local_tracks.iter().any(|t| t.url == saved_track.url) {
                                s.local_tracks.push(saved_track);
                                s.local_tracks.sort_by(|a, b| {
                                    a.title.to_lowercase().cmp(&b.title.to_lowercase())
                                });
                            }
                            if s.active_source == SourceMode::Local {
                                let q = ui.get_search_query().to_string();
                                refresh_view_for_source(&mut s, &ui, &q);
                            }
                        });
                        set_status(&ui, &format!("Saved to Local: {title}"), false);
                    }
                    Err(err) => {
                        set_status(&ui, &err, true);
                    }
                }
                trim_allocator();
            });
        },
    ) {
        ui.set_saving_to_local(false);
        set_status(ui, &err, true);
    }
}

fn reset_playlist_import(ui: &AppWindow, cancel: &mut Option<Arc<AtomicBool>>) {
    if let Some(cancel) = cancel.take() {
        cancel.store(true, Ordering::SeqCst);
    }
    ui.set_spotify_porting(false);
    ui.set_spotify_port_progress("".into());
    ui.set_share_text("".into());
    ui.set_share_status("".into());
    ui.set_share_is_import(true);
    clear_share_qr(ui);
    ui.set_show_share_modal(false);
    ui.set_show_spotify_done_modal(false);
    ui.set_spotify_done_summary("".into());
    ui.set_spotify_done_note("".into());
    ui.set_spotify_failed_tracks(ModelRc::default());
}

fn finish_playlist_import(state: &mut AppState, ui: &AppWindow, playlist: Playlist) -> bool {
    match state.storage.add_playlist(playlist) {
        Ok(idx) => {
            let pl = &state.storage.playlists()[idx];
            let name = pl.name.clone();
            state.expanded_playlists.insert(pl.id.clone());
            state.active_source = SourceMode::Playlists;
            if ui.get_active_tab() == "home" {
                ui.set_active_tab("library".into());
                clear_home_models(state, ui);
            }
            ui.set_active_source(SourceMode::Playlists as i32);
            ui.set_search_query("".into());
            ui.set_search_is_rtl(false);
            refresh_playlist_names(state, ui);
            refresh_view_for_source(state, ui, "");
            ui.set_share_text("".into());
            ui.set_share_status("".into());
            clear_share_qr(ui);
            ui.set_show_share_modal(false);
            set_status(ui, &format!("Imported playlist '{name}'"), false);
            trim_allocator();
            true
        }
        Err(err) => {
            let msg = format!("Failed to save playlist: {err}");
            ui.set_show_share_modal(true);
            ui.set_share_status(msg.clone().into());
            set_status(ui, &msg, true);
            false
        }
    }
}

fn refresh_view_for_source(state: &mut AppState, ui: &AppWindow, query: &str) {
    let q = query.trim();
    ui.set_show_retry(false);
    ui.set_show_load_more(false);

    match state.active_source {
        SourceMode::Favorites => {
            let favs: Vec<Track> = state
                .storage
                .favorites()
                .iter()
                .filter(|t| {
                    q.is_empty() || matches_filter(&t.title, q) || matches_filter(&t.artist, q)
                })
                .cloned()
                .collect();
            let count = favs.len();
            apply_queue_to_ui(state, ui, favs, false);
            set_status(ui, &format!("{count} favorites"), false);
        }
        SourceMode::Playlists => {
            refresh_playlist_cards(state, ui, q);
            let count = state.storage.playlists().len();
            if count == 0 {
                set_status(ui, "No playlists. Click '+ New' to create one.", false);
            } else {
                set_status(ui, &format!("{count} playlists"), false);
            }
        }
        SourceMode::Local => {
            let tracks: Vec<Track> = state
                .local_tracks
                .iter()
                .filter(|t| {
                    q.is_empty() || matches_filter(&t.title, q) || matches_filter(&t.artist, q)
                        || (q.contains(' ') && matches_filter(&format!("{} {}", t.title, t.artist), q))
                })
                .cloned()
                .collect();
            let count = tracks.len();
            apply_queue_to_ui(state, ui, tracks, false);
            set_status(ui, &format!("{count} local tracks"), false);
        }
        SourceMode::YouTube | SourceMode::SoundCloud => {
            if q.is_empty() {
                let mix = state.cache.recent_mix(state.active_source, 50);
                let count = mix.len();
                apply_queue_to_ui(state, ui, mix, false);
                if count > 0 {
                    set_status(ui, &format!("Recent & played ({count} cached)"), false);
                } else {
                    set_status(ui, "Search to discover tracks", false);
                }
            }
        }
    }
}

fn play_track_at(state: &mut AppState, ui: &AppWindow, idx: usize) {
    let Some(track) = state.queue.get(idx).cloned() else {
        return;
    };
    play_track(state, ui, track, Some(idx));
}

fn play_track(state: &mut AppState, ui: &AppWindow, track: Track, idx: Option<usize>) {
    if state.audio.file_is_mutating(&track.url) {
        set_status(ui, "This file is being changed. Try again shortly.", true);
        return;
    }
    if idx.is_some() {
        state.last_main_queue_index = idx;
    }
    state.playing_index = idx;
    state.current_track = Some(track.clone());
    state.prewarm_triggered_url.clear();
    state.pending_resume_seek = None;
    state.jam_pending_seek = None;
    state.radio_gen = state.radio_gen.wrapping_add(1);
    if let Some(vid) = search::extract_youtube_video_id_from_track(&track) {
        state.radio_played_ids.insert(vid);
    }
    if ui.get_active_tab() == "home" {
        for model in [ui.get_home_top_tracks(), ui.get_home_recent_tracks()] {
            for (i, mut row) in model.iter().enumerate() {
                let playing = row.title == track.title.as_str() && row.artist == track.artist.as_str()
                    && row.source.eq_ignore_ascii_case(&track.source);
                if row.is_playing != playing {
                    row.is_playing = playing;
                    model.set_row_data(i, row);
                }
            }
        }
    }
    state.audio.duration = 0.0;
    ui.set_playing_index(idx.map(|i| i as i32).unwrap_or(-1));

    ui.set_current_title(if track.title.is_empty() {
        "Unknown Title".into()
    } else {
        track.title.as_str().into()
    });
    ui.set_current_artist(if track.artist.is_empty() {
        "Unknown Artist".into()
    } else {
        track.artist.as_str().into()
    });
    ui.set_current_artist_clickable(
        !track.artist.trim().is_empty() && track.artist != "Unknown Artist",
    );
    ui.set_current_is_rtl(search::is_rtl_track(&track.title, &track.artist));
    ui.set_current_can_save_local(cache::is_remote_stream_track(&track));
    ui.set_current_is_fav(state.storage.is_favorite(&track));
    ui.set_position_sec(0.0);
    ui.set_position_str("0:00".into());
    ui.set_duration_sec(track.duration.max(0) as f32);
    ui.set_duration_str(format_duration(track.duration).into());

    ui.set_current_art(Image::default());
    ui.set_current_has_art(false);
    let theme = ui.global::<Theme>();
    theme.set_ambient_color(
        current_ambient_rgb(state)
            .map(color_from_rgb)
            .unwrap_or_else(|| theme.get_accent_color()),
    );
    if !track.art_url.is_empty() {
        state.art.request_cover(&track.art_url);
    }

    if track.source != "Local" {
        state.cache.record_play(&track);
        let _ = state.cache.save();
    }
    state
        .play_tracker
        .start_track(&track, &stats::default_stats_path());

    let is_native_local =
        !audio_ffmpeg::is_http_url(&track.url) && audio_ffmpeg::is_native_miniaudio_ext(&track.url);
    let will_buffer = !is_native_local && !track.url.trim().is_empty();
    ui.set_is_buffering(will_buffer);
    set_status(
        ui,
        &if will_buffer {
            format!("Buffering: {}", track.title)
        } else {
            format!("Loading: {}", track.title)
        },
        false,
    );

    let local_path = state.offline.lookup_local_path(offline::track_key(&track));
    let playback_url = local_path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| track.url.clone());
    let cached_stream = if local_path.is_some() {
        None
    } else {
        state.cache.get_fresh_resolved_stream(&track)
    };
    state.audio.play_with_cached(
        &playback_url,
        cached_stream,
        (track.duration > 0).then_some(track.duration as f64),
    );
    state.audio.remember_offline_source(&state.offline, &track.url);
    state.audio.allow_alternate(&track);
    ui.set_is_playing(state.audio.is_playing);

    sync_external_media_state(state);
    publish_jam_state(state);
    schedule_next_prewarm(state);
    if ui.get_show_lyrics_drawer() {
        fetch_lyrics_for_current(state, ui);
    }
}

fn spawn_search(state: &mut AppState, ui: &AppWindow, query: &str) {
    let q = query.trim();
    if q.is_empty() {
        state.search.cancel();
        refresh_view_for_source(state, ui, "");
        return;
    }
    if q.starts_with("http://") || q.starts_with("https://") {
        let direct = Track {
            id: q.to_string(),
            title: q.to_string(),
            artist: "Web Stream".into(),
            url: q.to_string(),
            art_url: String::new(),
            duration: 0,
            source: "Web".into(),
            ..Default::default()
        };
        apply_queue_to_ui(state, ui, vec![direct], false);
        play_track_at(state, ui, 0);
        return;
    }

    if let Some(pos) = state
        .recent_queries
        .iter()
        .position(|r| r.eq_ignore_ascii_case(q))
    {
        state.recent_queries.remove(pos);
    }
    state.recent_queries.insert(0, q.to_string());
    state.recent_queries.truncate(12);

    ui.set_is_loading(true);
    ui.set_show_retry(false);
    ui.set_show_load_more(false);
    set_status(ui, "Searching...", false);

    let weak = ui.as_weak();
    let source = state.active_source;
    let query_owned = q.to_string();
    let state_ptr = state as *mut AppState;
    let _ = state_ptr; // not passed across threads

    // Event callback delivered via slint::invoke_from_event_loop in main wiring below.
    let cb = make_search_callback(weak, source, query_owned);
    state.search_gen = state.search.search(q, source, cb);
}

thread_local! {
    static GLOBAL_STATE: RefCell<Option<Rc<RefCell<AppState>>>> = const { RefCell::new(None) };
}

fn with_global_state<F: FnOnce(&Rc<RefCell<AppState>>)>(f: F) {
    GLOBAL_STATE.with(|slot| {
        if let Some(rc) = slot.borrow().as_ref() {
            f(rc);
            reconcile_auto_sleep(rc);
        }
    });
}

pub fn should_arm_auto_sleep(
    enabled: bool,
    is_playing: bool,
    is_buffering: bool,
    jam_active: bool,
    already_sleeping: bool,
) -> bool {
    enabled && !is_playing && !is_buffering && !jam_active && !already_sleeping
}

fn reconcile_auto_sleep(rc: &Rc<RefCell<AppState>>) {
    let Ok(mut state) = rc.try_borrow_mut() else {
        return;
    };
    if state.shutting_down {
        return;
    }
    let signature = (
        state.auto_sleep_preview.unwrap_or(state.config.auto_sleep),
        state.audio.is_playing,
        state.audio.is_buffering(),
        state.jam.role() != jam::JamRole::Idle,
        state.audio.is_light_sleeping(),
        state.audio.activity_generation,
    );
    if state.auto_sleep_signature == Some(signature) {
        return;
    }
    state.auto_sleep_signature = Some(signature);
    state.auto_sleep_timer.stop();
    state.auto_sleep_gen = state.auto_sleep_gen.wrapping_add(1);
    if !should_arm_auto_sleep(
        signature.0,
        signature.1,
        signature.2,
        signature.3,
        signature.4,
    ) {
        return;
    }
    let generation = state.auto_sleep_gen;
    let weak = Rc::downgrade(rc);
    state
        .auto_sleep_timer
        .start(TimerMode::SingleShot, Duration::from_secs(30), move || {
            let Some(rc) = weak.upgrade() else { return };
            let mut state = rc.borrow_mut();
            if state.auto_sleep_gen != generation
                || !should_arm_auto_sleep(
                    state.auto_sleep_preview.unwrap_or(state.config.auto_sleep),
                    state.audio.is_playing,
                    state.audio.is_buffering(),
                    state.jam.role() != jam::JamRole::Idle,
                    state.audio.is_light_sleeping(),
                )
            {
                return;
            }
            save_current_session(&state);
            if state.audio.enter_light_sleep() {
                state.prewarm.cancel();
                state.radio_gen = state.radio_gen.wrapping_add(1);
                let keep = state
                    .current_track
                    .as_ref()
                    .map(|track| track.art_url.clone());
                state
                    .art_cache
                    .retain(|url, _| Some(url.as_str()) == keep.as_deref());
                state.art.evict_except(keep.as_deref());
                types::trim_allocator();
            }
        });
}

fn sync_eq_ui(ui: &AppWindow, config: &AppConfig) {
    let eq = config.eq_config();
    ui.set_eq_active(eq.is_active());
    ui.set_eq_enabled(eq.enabled);
    ui.set_eq_preset(eq.preset.as_str().into());
    ui.set_eq_bands(Rc::new(VecModel::from(eq.bands.to_vec())).into());
    ui.set_eq_bass_boost(eq.bass_boost);
    ui.set_eq_bass_amount(eq.bass_boost_amount as f32);
    ui.set_eq_preamp(eq.preamp_db());
}

fn edit_eq(ui: &AppWindow, edit: impl FnOnce(&mut AppConfig)) {
    with_global_state(|rc| {
        let mut state = rc.borrow_mut();
        let mut config = state.config.clone();
        edit(&mut config);
        config.clamp();
        match config.save(&state.watcher.path) {
            Ok(()) => {
                state.watcher.mark_synced();
                state.audio.set_eq(&config.eq_config());
                state.config = config;
                sync_eq_ui(ui, &state.config);
            }
            Err(error) => {
                sync_eq_ui(ui, &state.config);
                persistence_error(ui, &format!("Cannot save equalizer: {error}"));
            }
        }
    });
}

fn with_global_state_return_dir() -> PathBuf {
    let mut dir = None;
    with_global_state(|rc| {
        dir = Some(rc.borrow().config.primary_local_dir());
    });
    dir.unwrap_or_else(local::default_music_dir)
}

fn make_search_callback(
    weak: slint::Weak<AppWindow>,
    source: SourceMode,
    query: String,
) -> Arc<dyn Fn(SearchEvent) + Send + Sync> {
    let speculative_scheduled = Arc::new(AtomicBool::new(false));
    Arc::new(move |ev| {
        let weak = weak.clone();
        let query = query.clone();
        let speculative_scheduled = Arc::clone(&speculative_scheduled);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut state = rc.borrow_mut();
                match ev {
                    SearchEvent::Tracks {
                        gen,
                        tracks,
                        replace,
                        has_more,
                    } => {
                        if gen != state.search_gen {
                            return;
                        }
                        if !tracks.is_empty() {
                            state.cache.record_search_results(source, &query, &tracks);
                        }
                        let _added = apply_queue_to_ui(&mut state, &ui, tracks, !replace);
                        if replace && schedule_speculative_for_queue(&mut state, source) {
                            speculative_scheduled.store(true, Ordering::Release);
                        }
                        ui.set_show_load_more(has_more);
                        set_status(
                            &ui,
                            &format!(
                                "{} tracks{}",
                                state.queue.len(),
                                if has_more { " (more available)" } else { "" }
                            ),
                            false,
                        );
                    }
                    SearchEvent::Finished {
                        gen,
                        total,
                        has_more,
                    } => {
                        trim_allocator();
                        if gen != state.search_gen {
                            return;
                        }
                        ui.set_is_loading(false);
                        ui.set_show_load_more(has_more);
                        let _ = state.cache.save();
                        if !speculative_scheduled.load(Ordering::Acquire) && !state.queue.is_empty()
                        {
                            if schedule_speculative_for_queue(&mut state, source) {
                                speculative_scheduled.store(true, Ordering::Release);
                            }
                        }
                        if total == 0 && state.queue.is_empty() {
                            set_status(&ui, "No tracks found", false);
                        } else {
                            set_status(
                                &ui,
                                &format!(
                                    "{} tracks loaded{}",
                                    state.queue.len(),
                                    if has_more { " (Load more available)" } else { "" }
                                ),
                                false,
                            );
                        }
                    }
                    SearchEvent::Failed { gen, error } => {
                        trim_allocator();
                        if gen != state.search_gen {
                            return;
                        }
                        ui.set_is_loading(false);
                        ui.set_show_load_more(state.search.has_more());
                        ui.set_show_retry(true);
                        set_status(&ui, &format!("Search error: {error}"), true);
                    }
                }
            });
        });
    })
}

fn read_clipboard_text() -> Option<String> {
    let try_cmd = |bin: &str, args: &[&str]| -> Option<String> {
        let mut cmd = Command::new(bin);
        hide_window(&mut cmd);
        let out = cmd.args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    };
    #[cfg(unix)]
    {
        try_cmd("wl-paste", &["--no-newline"])
            .or_else(|| try_cmd("xclip", &["-o", "-selection", "clipboard"]))
    }
    #[cfg(windows)]
    {
        try_cmd(
            "powershell",
            &[
                "-NoProfile",
                "-STA",
                "-Command",
                "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Get-Clipboard -Raw",
            ],
        )
    }
}

fn rewrite_track_path(track: &mut Track, old_path: &str, new_path: &str, new_title: &str) -> bool {
    if track.url == old_path || track.id == old_path {
        track.id = new_path.into();
        track.url = new_path.into();
        track.title = new_title.into();
        let old_art = format!("local-art://{old_path}");
        if track.art_url == old_art {
            track.art_url = format!("local-art://{new_path}");
        }
        true
    } else {
        false
    }
}

fn capture_local_row(queue: &[Track], idx: i32, ui: &AppWindow) -> Option<local::ConfirmedFile> {
    let track = queue
        .get(idx as usize)
        .filter(|t| is_local_track_source(&t.source))?;
    local::ConfirmedFile::capture(track)
        .map_err(|e| {
            set_status(ui, &format!("Could not verify local file: {e}"), true);
        })
        .ok()
}

fn apply_local_delete(state: &mut AppState, ui: &AppWindow, track: Track) {
    state.local_tracks.retain(|local| local.url != track.url);
    state.up_next.remove_local_path(&track.url);
    refresh_up_next_ui(state, ui);
    // The user may have switched lists while the worker was closing the file.
    if let Some(i) = state.queue.iter().position(|t| t.url == track.url) {
        state.queue.retain(|queued| queued.url != track.url);
        state.playing_index = state.current_track.as_ref().and_then(|current| {
            state
                .queue
                .iter()
                .position(|queued| queued.identity_eq(current))
        });
        state
            .shuffle
            .sync_removed(i, state.queue.len(), state.playing_index);
        state.audio.cancel_gapless();
        state.prewarm_triggered_url.clear();
        ui.set_playing_index(
            state
                .playing_index
                .map(|playing| playing as i32)
                .unwrap_or(-1),
        );
        let selected = ui.get_selected_index();
        ui.set_selected_index(if selected == i as i32 {
            -1
        } else if selected > i as i32 {
            selected - 1
        } else {
            selected
        });
    }
    let path = Path::new(&track.url);
    let tiktok_dir = state.config.resolved_tiktok_dir();
    if path.parent() == Some(tiktok_dir.as_path()) {
        if let Some(filename) = path.file_name().and_then(|s| s.to_str()) {
            let _ =
                tiktok::TiktokIndex::load(&tiktok_dir).remove_by_filename(&tiktok_dir, filename);
        }
    }
    let saved = state.storage.remove_local_track_path(&track.url);
    let query = ui.get_search_query().to_string();
    refresh_view_for_source(state, ui, &query);
    refresh_playlist_names(state, ui);
    match saved {
        Ok(_) => set_status(ui, &format!("Deleted {}", track.title), false),
        Err(e) => set_status(
            ui,
            &format!("File deleted. Could not update library: {e}"),
            true,
        ),
    }
}

fn run_local_mutation<T: Send + 'static>(
    state: &mut AppState,
    ui: &AppWindow,
    path: &str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
    finish: impl FnOnce(&mut AppState, &AppWindow, Result<T, String>) + Send + 'static,
) -> Result<(), String> {
    let release = state.audio.begin_local_mutation(path)?;
    if state
        .current_track
        .as_ref()
        .is_some_and(|track| state.audio.file_is_mutating(&track.url))
    {
        state.current_track = None;
        state.playing_index = None;
        state.playing_playlist_id = None;
        ui.set_playing_playlist_index(-1);
        ui.set_playing_index(-1);
        ui.set_current_title("Nothing playing".into());
        ui.set_current_artist("Pick a track from the list".into());
        ui.set_current_has_art(false);
        ui.set_current_art(Image::default());
        ui.set_current_is_fav(false);
        ui.set_is_playing(false);
        ui.set_is_buffering(false);
        ui.set_position_sec(0.0);
        ui.set_duration_sec(0.0);
        ui.set_position_str("0:00".into());
        ui.set_duration_str("0:00".into());
        let theme = ui.global::<Theme>();
        theme.set_ambient_color(theme.get_accent_color());
        state.prewarm.cancel();
        state
            .play_tracker
            .flush_remaining(&stats::default_stats_path());
        sync_external_media_state(state);
    }
    let weak = ui.as_weak();
    std::thread::Builder::new()
        .name("local-mutation".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let result = release().and_then(|()| work());
            trim_allocator();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_global_state(|rc| {
                    let mut state = rc.borrow_mut();
                    state.audio.finish_local_mutation();
                    if result.is_ok() {
                        restart_pending_scan(&mut state, &ui);
                    }
                    finish(&mut state, &ui, result);
                });
            });
        })
        .map_err(|e| {
            state.audio.finish_local_mutation();
            format!("Could not start local file operation: {e}")
        })?;
    Ok(())
}

fn rename_local_track(
    state: &mut AppState,
    ui: &AppWindow,
    file: local::ConfirmedFile,
    new_title: String,
    play: bool,
) {
    let path = file.track.url.clone();
    let old = path.clone();
    let started = run_local_mutation(
        state,
        ui,
        &path,
        move || {
            file.rename(&new_title)
                .map_err(|e| format!("Rename failed: {e}"))
        },
        move |state, ui, result| match result {
            Ok((path, title)) => {
                let (track, saved) = apply_local_rename(state, ui, &old, path, title);
                if play {
                    play_tiktok_track(state, ui, track.clone());
                }
                match saved {
                    Ok(_) => set_status(ui, &format!("Renamed to {}", track.title), false),
                    Err(e) => set_status(
                        ui,
                        &format!("File renamed. Could not update library: {e}"),
                        true,
                    ),
                }
            }
            Err(e) => set_status(ui, &e, true),
        },
    );
    if let Err(e) = started {
        set_status(ui, &e, true);
    }
}

fn apply_local_rename(
    state: &mut AppState,
    ui: &AppWindow,
    old_path: &str,
    new_path: PathBuf,
    sanitized_title: String,
) -> (Track, std::io::Result<bool>) {
    let old = Path::new(old_path);
    let new_path_str = new_path.to_string_lossy().to_string();

    let mut updated_track = None;
    for t in state.local_tracks.iter_mut().chain(&mut state.queue).chain(state.up_next.tracks_mut()) {
        if rewrite_track_path(t, old_path, &new_path_str, &sanitized_title) && updated_track.is_none() {
            updated_track = Some(t.clone());
        }
    }
    if let Some(cur) = &mut state.current_track {
        if rewrite_track_path(cur, old_path, &new_path_str, &sanitized_title) {
            ui.set_current_title(sanitized_title.as_str().into());
            if updated_track.is_none() {
                updated_track = Some(cur.clone());
            }
        }
    }
    if state.audio.current_url == old_path {
        state.audio.current_url = new_path_str.clone();
    }

    if let (Some(old_name), Some(new_name)) = (
        old.file_name().and_then(|n| n.to_str()),
        new_path.file_name().and_then(|n| n.to_str()),
    ) {
        let tiktok_dir = state.config.resolved_tiktok_dir();
        if old.parent() == Some(tiktok_dir.as_path()) {
            let mut idx = tiktok::TiktokIndex::load(&tiktok_dir);
            let _ = idx.update_track(&tiktok_dir, old_name, new_name, &sanitized_title);
        }
    }

    let saved = state
        .storage
        .update_local_track_path(old_path, &new_path_str, &sanitized_title);
    refresh_up_next_ui(state, ui);

    let q = ui.get_search_query().to_string();
    match state.active_source {
        SourceMode::Playlists => {
            refresh_playlist_names(state, ui);
            refresh_playlist_cards(state, ui, &q);
        }
        SourceMode::Local | SourceMode::Favorites => {
            refresh_view_for_source(state, ui, &q);
        }
        SourceMode::YouTube | SourceMode::SoundCloud => {
            for (i, t) in state.queue.iter().enumerate() {
                if t.url == new_path_str {
                    let is_fav = state.storage.is_favorite(t);
                    state
                        .track_model
                        .set_row_data(i, track_to_item(t, is_fav, &state.art_cache));
                }
            }
            refresh_playlist_cards(state, ui, &q);
        }
    }

    (updated_track.unwrap_or_else(|| local::track_from_local_path(&new_path)), saved)
}

fn finalize_tiktok_ready_track(
    state: &mut AppState,
    ui: &AppWindow,
    edited_title: &str,
    play: bool,
) {
    let Some(file) = state.tiktok_ready_track.take() else {
        return;
    };
    let trimmed = edited_title.trim();
    if !trimmed.is_empty() && trimmed != file.track.title {
        rename_local_track(state, ui, file, trimmed.to_owned(), play);
    } else if play {
        play_tiktok_track(state, ui, file.track);
    }
}

fn play_tiktok_track(s: &mut AppState, ui: &AppWindow, track: Track) {
    s.playing_playlist_id = None;
    ui.set_playing_playlist_index(-1);
    let idx = if let Some(pos) = s.queue.iter().position(|t| t.url == track.url) {
        pos
    } else {
        let is_fav = s.storage.is_favorite(&track);
        ensure_track_art(&track, &mut s.art_cache, &s.art);
        s.track_model
            .push(track_to_item(&track, is_fav, &s.art_cache));
        s.queue.push(track.clone());
        s.shuffle.sync_appended(s.queue.len(), s.playing_index);
        s.prewarm_triggered_url.clear();
        s.queue.len() - 1
    };
    s.shuffle.on_user_select(idx, s.queue.len());
    play_track(s, ui, track, Some(idx));
}

fn restart_pending_scan(state: &mut AppState, ui: &AppWindow) {
    if state.local_scan.is_some() {
        spawn_local_scan(state, ui.as_weak());
    }
}

fn finish_local_scan(active: &mut Option<Arc<()>>, generation: &Arc<()>) -> bool {
    active
        .take_if(|current| Arc::ptr_eq(current, generation))
        .is_some()
}

fn spawn_local_scan(state: &mut AppState, weak: slint::Weak<AppWindow>) {
    let dirs = state.config.all_scan_dirs();
    let generation = Arc::new(());
    state.local_scan = Some(Arc::clone(&generation));
    let _ = std::thread::Builder::new()
        .name("local-scan".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut seen = HashSet::new();
            let mut tracks = Vec::new();
            for dir in dirs {
                for t in local::scan_folder(&dir) {
                    if seen.insert(t.url.clone()) {
                        tracks.push(t);
                    }
                }
            }
            trim_allocator();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_global_state(|rc| {
                    let mut state = rc.borrow_mut();
                    if !finish_local_scan(&mut state.local_scan, &generation) {
                        return;
                    }
                    state.local_tracks = tracks;
                    if state.active_source == SourceMode::Local {
                        let q = ui.get_search_query().to_string();
                        refresh_view_for_source(&mut state, &ui, &q);
                    }
                });
                trim_allocator();
            });
        });
}

fn spawn_startup_prefetch(candidates: Vec<Track>) {
    if candidates.is_empty() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("startup-prefetch".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            for t in candidates {
                if t.url.is_empty() {
                    continue;
                }
                if let Ok(resolved) = search::resolve_stream(&t.url) {
                    let _ = slint::invoke_from_event_loop(move || {
                        with_global_state(|rc| {
                            let mut state = rc.borrow_mut();
                            state
                                .cache
                                .set_resolved_stream(&t, resolved, STREAM_URL_TTL_SECS);
                            let _ = state.cache.save();
                        });
                    });
                }
            }
            trim_allocator();
        });
}

fn set_tray_enabled(state: &mut AppState, ui: &AppWindow, enabled: bool) {
    if !enabled && state.window_hidden {
        show_from_tray(state, ui);
    }
    state.tray_enabled = enabled;
    let weak = ui.as_weak();
    state.tray.set_enabled(enabled, move |command| {
        let weak = weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut state = rc.borrow_mut();
                if state.shutting_down || !state.tray_enabled {
                    return;
                }
                match command {
                    tray::TrayCommand::ToggleShowHide => {
                        if state.window_hidden {
                            show_from_tray(&mut state, &ui);
                        } else if state.tray.is_available() {
                            hide_to_tray(&mut state, &ui);
                        }
                    }
                    tray::TrayCommand::PlayPause => {
                        handle_media_command(&mut state, &ui, remote::MediaCommand::Toggle)
                    }
                    tray::TrayCommand::Next => {
                        handle_media_command(&mut state, &ui, remote::MediaCommand::Next)
                    }
                    tray::TrayCommand::Quit => perform_graceful_shutdown(&mut state, &ui),
                    #[cfg(any(windows, target_os = "linux"))]
                    tray::TrayCommand::HostLost => {
                        if state.window_hidden { show_from_tray(&mut state, &ui); }
                    }
                }
            });
        });
    });
    state
        .tray
        .update_state(!state.window_hidden, state.audio.is_playing);
}

fn hide_to_tray(state: &mut AppState, ui: &AppWindow) {
    if ui.hide().is_err() {
        return;
    }
    state.window_hidden = true;
    state.tray.update_state(false, state.audio.is_playing);
    state.art.evict_except(None);
    state.art_cache = HashMap::new();
    ui.set_current_art(Image::default());
    ui.set_current_has_art(false);
    for model in [
        &state.track_model,
        &state.up_next_model,
        &state.artist_tracks_model,
    ] {
        for index in 0..model.row_count() {
            if let Some(mut row) = model.row_data(index) {
                row.art = Image::default();
                row.has_art = false;
                model.set_row_data(index, row);
            }
        }
    }
    clear_home_models(state, ui);
    close_artist_view(state, ui);
    clear_share_qr(ui);
    clear_stats_modal(state, ui);
    // Keep an open Settings draft and its preview paired until Save or Cancel.
    state.suggestion_gen.fetch_add(1, Ordering::SeqCst);
    state.suggestion_model.set_vec(Vec::new());
    ui.set_show_search_suggestions(false);
    ui.set_show_share_modal(false);
    ui.set_show_eq_modal(false);
    ui.set_show_jam_modal(false);
    ui.set_show_sleep_popover(false);
    ui.set_show_lyrics_drawer(false);
    ui.set_show_queue_overlay(false);
    ui.set_show_playlist_picker(false);
    ui.set_show_tag_editor_modal(false);
    ui.set_tag_editor_cover_image(Image::default());
    ui.set_show_delete_modal(false);
    ui.set_show_name_modal(false);
    ui.set_show_spotify_done_modal(false);
    ui.set_show_tiktok_modal(false);
    state.playlist_cards_model.set_vec(Vec::new());
    types::trim_allocator();
}

fn show_from_tray(state: &mut AppState, ui: &AppWindow) {
    if ui.show().is_err() {
        return;
    }
    let was_hidden = std::mem::replace(&mut state.window_hidden, false);
    ui.window().set_minimized(false);
    ui.window().with_winit_window(|window| {
        window.set_minimized(false);
        window.focus_window();
    });
    state.tray.update_state(true, state.audio.is_playing);
    if !was_hidden {
        return;
    }
    for track in &state.queue {
        ensure_track_art(track, &mut state.art_cache, &state.art);
    }
    state.track_model.set_vec(
        state
            .queue
            .iter()
            .map(|track| track_to_item(track, state.storage.is_favorite(track), &state.art_cache))
            .collect::<Vec<_>>(),
    );
    if let Some(track) = &state.current_track {
        state.art.request_cover(&track.art_url);
    }
    if ui.get_active_tab() == "home" {
        refresh_home(state, ui);
    } else if state.active_source == SourceMode::Playlists {
        refresh_playlist_cards(state, ui, &ui.get_search_query());
    }
}

fn perform_graceful_shutdown(state: &mut AppState, ui: &AppWindow) {
    if state.shutting_down {
        return;
    }
    state.shutting_down = true;
    for timer in &state.shutdown_timers {
        timer.stop();
    }
    state.auto_sleep_timer.stop();
    restore_sleep_fade_volume(state, ui);
    save_current_session(state);
    state.jam.leave();
    state.search.cancel();
    state.prewarm.cancel();
    state.downloader.cancel();
    state.offline_download.cancel();
    if let Some(cancel) = state.spotify_cancel.take() {
        cancel.store(true, Ordering::SeqCst);
    }
    flush_dirty_volume(state);
    state
        .play_tracker
        .flush_remaining(&stats::default_stats_path());
    let _ = state.cache.save();
    state.discord_rpc.shutdown();
    state.remote_server.shutdown();
    state.mpris.shutdown();
    state.smtc.shutdown();
    state.tray.shutdown();
    child_guard::finish_cancellations();
    let _ = slint::quit_event_loop();
}

fn close_or_hide(state: &mut AppState, ui: &AppWindow) {
    if tray::should_hide(state.tray_enabled, state.tray.is_available()) {
        hide_to_tray(state, ui);
    } else {
        perform_graceful_shutdown(state, ui);
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        // Keep startup worker allocations from raising glibc's retention thresholds.
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 65_536);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 65_536);
    }

    let mut startup_join_jam: Option<String> = None;
    match remote::parse_cli_args(std::env::args().skip(1)) {
        remote::CliAction::RunApp => {
            #[cfg(target_os = "linux")]
            if remote::send_request_to(&remote::socket_path(), remote::RemoteRequest::Command(remote::MediaCommand::Activate)).is_ok() {
                return;
            }
        }
        remote::CliAction::Remote(req) => std::process::exit(remote::run_cli_remote(req)),
        remote::CliAction::JoinJam(code) => {
            #[cfg(not(windows))]
            if remote::try_send_join_jam(&code).is_ok() {
                return;
            }
            startup_join_jam = Some(code);
        }
        remote::CliAction::PrintHelp => {
            print!("{}", remote::help_text());
            return;
        }
        remote::CliAction::PrintVersion => {
            println!("FlyPlayer {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        remote::CliAction::Error(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    }

    #[cfg(target_os = "linux")]
    let _instance_lock = match remote::acquire_instance() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            for _ in 0..200 {
                let request = match &startup_join_jam {
                    Some(code) => remote::RemoteRequest::JoinJam(code.clone()),
                    None => remote::RemoteRequest::Command(remote::MediaCommand::Activate),
                };
                if remote::send_request_to(&remote::socket_path(), request).is_ok() { return; }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            eprintln!("Another FlyPlayer instance is starting; activation timed out.");
            return;
        }
        Err(error) => {
            eprintln!("Cannot acquire FlyPlayer instance lock: {error}");
            return;
        }
    };

    #[cfg(windows)]
    let mut instance = match remote::activation::Instance::claim(startup_join_jam.as_deref()) {
        Ok(Some(instance)) => instance,
        Ok(None) => return,
        Err(error) => {
            eprintln!("Could not activate FlyPlayer: {error}");
            std::process::exit(1);
        }
    };

    let config_path = config::find_config_path();
    let (config, config_error) = match AppConfig::load_or_create(&config_path) {
        Ok(config) => (config, None),
        Err(error) => {
            let message = format!("Cannot load config.config: {error}");
            eprintln!("{}: {message}", config_path.display());
            (AppConfig::default(), Some(message))
        }
    };
    autostart::sync_if_enabled(config.launch_on_startup);
    let watcher = ConfigWatcher::new(config_path);
    let storage = Storage::new_default();
    let cache = TrackCache::load_default();
    let saved_session = cache::load_session();

    let ui = AppWindow::new().expect("Failed to initialize Slint UI");
    let mut loaded_wallpaper_path = String::new();
    apply_theme(&ui, &config, None, &mut loaded_wallpaper_path);
    ui.set_active_tab(if config.start_on_home { "home" } else { "library" }.into());
    sync_saved_session_to_ui(&ui, saved_session.as_ref());

    let weak_audio = ui.as_weak();
    let mut audio = AudioEngine::new(move || {
        let weak = weak_audio.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut state = rc.borrow_mut();
                let updates = state.audio.drain_events();
                for upd in updates {
                    match upd {
                        AudioUpdate::Position(pos) => {
                            update_playback_position(&ui, pos);
                            let is_playing = state.audio.is_playing;
                            state.play_tracker.on_position(
                                pos,
                                is_playing,
                                &stats::default_stats_path(),
                            );
                            if is_playing
                                && audio_engine::should_trigger_prewarm(pos, state.audio.duration)
                                && state.prewarm_triggered_url != state.audio.current_url
                            {
                                state.prewarm_triggered_url = state.audio.current_url.clone();
                                schedule_next_prewarm(&state);
                            }
                            if is_playing
                                && state.sleep_mode != SleepMode::EndOfTrack
                                && audio_engine::should_trigger_gapless(pos, state.audio.duration)
                            {
                                let next_info = cache::peek_next_playback_track(
                                    state.up_next.tracks(),
                                    &state.queue,
                                    &state.shuffle,
                                    state.audio.repeat_mode,
                                    effective_queue_index(
                                        state.playing_index,
                                        state.last_main_queue_index,
                                        state.queue.len(),
                                    ),
                                )
                                .map(|next| {
                                    let local = state.offline.lookup_local_path(offline::track_key(next));
                                    (
                                        local.as_ref()
                                            .map(|path| path.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| next.url.clone()),
                                        if local.is_some() {
                                            None
                                        } else {
                                            state.cache.get_fresh_resolved_stream(next)
                                        },
                                        (next.duration > 0).then_some(next.duration as f64),
                                    )
                                });
                                if let Some((url, cached, dur)) = next_info {
                                    state.audio.prepare_gapless(&url, cached, dur);
                                } else {
                                    state.audio.cancel_gapless();
                                }
                            }
                            if let Ok(mut st) = state.remote_status.lock() {
                                st.position = pos;
                            }
                            state
                                .mpris
                                .set_position_us((pos.max(0.0) * 1_000_000.0).round() as i64);
                            if ui.get_show_lyrics_drawer() && state.lyrics_synced {
                                sync_lyrics_position(&ui, &state.lyrics_lines, pos);
                            }
                        }
                        AudioUpdate::Duration(dur) => {
                            state.play_tracker.set_duration(dur);
                            ui.set_duration_sec(dur.max(0.0) as f32);
                            ui.set_duration_str(format_duration(dur as i32).into());
                            if let Some(track) = state.current_track.as_mut() {
                                track.duration = dur.max(0.0) as i32;
                                sync_external_media_state(&state);
                            }
                        }
                        AudioUpdate::Buffering(buffering) => ui.set_is_buffering(buffering),
                        AudioUpdate::PlayState(playing) => {
                            ui.set_is_buffering(false);
                            ui.set_is_playing(playing);
                            if playing {
                                if let Some(pos) = state.pending_resume_seek.take() {
                                    if pos > 0.5 {
                                        state.audio.seek_absolute(pos);
                                        state.audio.position = pos;
                                        update_playback_position(&ui, pos);
                                    }
                                }
                                if let Some(target_pos) = state.jam_pending_seek.take() {
                                    if jam::should_nudge_seek(state.audio.position, target_pos) {
                                        state.audio.seek_absolute(target_pos);
                                        state.audio.position = target_pos;
                                        update_playback_position(&ui, target_pos);
                                    }
                                }
                            }
                            if playing {
                                publish_jam_state(&state);
                                if let Some(track) = &state.current_track {
                                    set_status(&ui, &format!("Playing: {}", track.title), false);
                                }
                            }
                            sync_external_media_state(&state);
                        }
                        AudioUpdate::Paused => {
                            ui.set_is_buffering(false);
                            sync_external_media_state(&state);
                        }
                        AudioUpdate::TrackFinished => {
                            ui.set_is_buffering(false);
                            state.play_tracker.on_finished(&stats::default_stats_path());
                            if state.sleep_mode == SleepMode::EndOfTrack {
                                state.radio_gen = state.radio_gen.wrapping_add(1);
                                state.sleep_mode = SleepMode::Off;
                                state.sleep_deadline = None;
                                ui.set_sleep_mode(0);
                                ui.set_sleep_remaining_text(SharedString::default());
                                state.audio.set_paused(true);
                                ui.set_is_playing(false);
                                save_current_session(&state);
                                set_status(&ui, "Sleep timer paused at end of track", false);
                                sync_external_media_state(&state);
                                publish_jam_state(&state);
                                continue;
                            }
                            let mode = state.audio.repeat_mode;
                            let queue_len = state.queue.len();
                            let current = effective_queue_index(
                                state.playing_index, state.last_main_queue_index, queue_len,
                            );
                            if mode == RepeatMode::One && state.playing_index.is_none() {
                                if let Some(track) = state.current_track.clone() {
                                    play_track(&mut state, &ui, track, None);
                                }
                            } else if mode != RepeatMode::One && !state.up_next.is_empty() {
                                if let Some(next_track) = state.up_next.pop_front() {
                                    refresh_up_next_ui(&state, &ui);
                                    play_track(&mut state, &ui, next_track, None);
                                }
                            } else {
                                match state.shuffle.on_track_finished(mode, current, queue_len) {
                                    Some(next) => play_track_at(&mut state, &ui, next),
                                    None => {
                                        let radio_ctx = if mode == RepeatMode::Off
                                            && state.config.radio_autoplay
                                            && !state.radio_fetching
                                            && state.jam.role() != jam::JamRole::Guest
                                        {
                                            state.current_track.as_ref().and_then(|t| {
                                                search::extract_youtube_video_id_from_track(t)
                                                    .map(|vid| (vid, t.url.clone(), state.radio_gen))
                                            })
                                        } else {
                                            None
                                        };
                                        if let Some((video_id, origin_url, expected_radio_gen)) = radio_ctx {
                                            state.radio_fetching = true;
                                            state.radio_played_ids.insert(video_id.clone());
                                            let played_ids = state.radio_played_ids.clone();
                                            let weak_radio = ui.as_weak();
                                            set_status(&ui, "Loading YouTube Radio...", false);
                                            let _ = std::thread::Builder::new()
                                                .name("fp-radio".into())
                                                .stack_size(128 * 1024)
                                                .spawn(move || {
                                                    let result = search::fetch_radio_tracks(
                                                        &video_id,
                                                        &played_ids,
                                                    );
                                                    trim_allocator();
                                                    let _ = slint::invoke_from_event_loop(move || {
                                                        let Some(ui) = weak_radio.upgrade() else {
                                                            return;
                                                        };
                                                        with_global_state(|rc| {
                                                            let mut s = rc.borrow_mut();
                                                            s.radio_fetching = false;
                                                            let still_eligible = radio_intent_unchanged(
                                                                &s.audio, s.radio_gen, expected_radio_gen, s.sleep_deadline,
                                                            )
                                                                && s.config.radio_autoplay
                                                                && s.audio.repeat_mode == RepeatMode::Off
                                                                && s.jam.role() != jam::JamRole::Guest
                                                                && s.sleep_mode != SleepMode::EndOfTrack
                                                                && s.up_next.is_empty()
                                                                && s.current_track
                                                                    .as_ref()
                                                                    .is_some_and(|t| t.url == origin_url);
                                                            if !still_eligible {
                                                                return;
                                                            }
                                                            match result {
                                                                Ok(tracks) => {
                                                                    let fresh: Vec<Track> = tracks
                                                                        .into_iter()
                                                                        .filter(|t| {
                                                                            search::extract_youtube_video_id_from_track(t)
                                                                                .is_none_or(|id| !s.radio_played_ids.contains(&id))
                                                                        })
                                                                        .collect();
                                                                    if fresh.is_empty() {
                                                                        set_status(&ui, "Queue finished.", false);
                                                                        sync_external_media_state(&s);
                                                                        return;
                                                                    }
                                                                    let start_idx = s.queue.len();
                                                                    apply_queue_to_ui(&mut s, &ui, fresh, true);
                                                                    play_track_at(&mut s, &ui, start_idx);
                                                                    set_status(
                                                                        &ui,
                                                                        "Radio: playing similar tracks",
                                                                        false,
                                                                    );
                                                                }
                                                                Err(_) => {
                                                                    set_status(&ui, "Queue finished.", false);
                                                                    sync_external_media_state(&s);
                                                                }
                                                            }
                                                        });
                                                    });
                                                });
                                        } else {
                                            if !state.queue.is_empty() {
                                                set_status(&ui, "Queue finished.", false);
                                            }
                                            sync_external_media_state(&state);
                                        }
                                    }
                                }
                            }
                        }
                        AudioUpdate::CacheInvalidated(url) => {
                            state.cache.invalidate(&url);
                            let _ = state.cache.save();
                        }
                        AudioUpdate::Error(msg) => {
                            ui.set_is_buffering(false);
                            set_status(&ui, &format!("Playback error: {msg}"), true);
                        }
                        AudioUpdate::Shutdown => {
                            ui.set_is_buffering(false);
                            ui.set_is_playing(false);
                            sync_external_media_state(&state);
                        }
                    }
                }
            });
        });
    })
    .expect("Failed to initialize audio engine");

    let initial_vol = config
        .volume
        .unwrap_or_else(|| config::volume_to_mpv(config::load_volume()));
    audio.set_volume(initial_vol);
    audio.set_loudness_norm(config.loudness_norm);
    audio.set_eq(&config.eq_config());
    sync_eq_ui(&ui, &config);
    ui.set_volume(initial_vol as f32);

    let weak_art = ui.as_weak();
    let art = ArtManager::new(Arc::new(move |res: ArtResult| {
        let weak = weak_art.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut state = rc.borrow_mut();
                if state.window_hidden {
                    state.art.evict_except(None);
                    return;
                }
                if !res.thumb_rgba.is_empty() {
                    let thumb = rgba_to_slint_image(&res.thumb_rgba, res.thumb_w, res.thumb_h);
                    state
                        .art_cache
                        .insert(res.url.clone(), (thumb.clone(), res.ambient_rgb));
                    prune_art_cache(&mut state);

                    for i in 0..state.queue.len() {
                        if state.queue[i].art_url == res.url {
                            if let Some(mut row) = state.track_model.row_data(i) {
                                row.art = thumb.clone();
                                row.has_art = true;
                                state.track_model.set_row_data(i, row);
                            }
                        }
                    }

                    if ui.get_show_artist_view() {
                        for i in 0..state.artist_tracks.len() {
                            if state.artist_tracks[i].art_url == res.url {
                                if let Some(mut row) = state.artist_tracks_model.row_data(i) {
                                    row.art = thumb.clone();
                                    row.has_art = true;
                                    state.artist_tracks_model.set_row_data(i, row);
                                }
                            }
                        }
                    }

                    if state.active_source == SourceMode::Playlists {
                        let q = ui.get_search_query().to_string();
                        let q = q.trim();
                        for ci in 0..state.playlist_cards_model.row_count() {
                            let Some(card) = state.playlist_cards_model.row_data(ci) else {
                                continue;
                            };
                            if !card.expanded {
                                continue;
                            }
                            let Some(pl) = state
                                .storage
                                .playlists()
                                .iter()
                                .find(|p| p.id == card.id.as_str())
                            else {
                                continue;
                            };
                            if !pl.tracks.iter().any(|t| t.art_url == res.url) {
                                continue;
                            }
                            let sort_mode = state
                                .playlist_sort_modes
                                .get(&pl.id)
                                .copied()
                                .unwrap_or_default();
                            let filtered = filtered_playlist_tracks(pl, q, sort_mode);
                            for (ti, t) in filtered.iter().enumerate() {
                                if t.art_url == res.url {
                                    if let Some(mut row) = card.tracks.row_data(ti) {
                                        row.art = thumb.clone();
                                        row.has_art = true;
                                        card.tracks.set_row_data(ti, row);
                                    }
                                }
                            }
                        }
                    }
                }

                if !res.cover_rgba.is_empty() {
                    if state
                        .current_track
                        .as_ref()
                        .is_some_and(|cur| cur.art_url == res.url)
                    {
                        let cover = rgba_to_slint_image(&res.cover_rgba, res.cover_w, res.cover_h);
                        ui.set_current_art(cover);
                        ui.set_current_has_art(true);
                        ui.global::<Theme>().set_ambient_color(color_from_rgb(res.ambient_rgb));
                    }
                }
            });
        });
    }));

    let track_model = Rc::new(VecModel::default());
    let up_next_model = Rc::new(VecModel::default());
    let artist_tracks_model = Rc::new(VecModel::default());
    let suggestion_model = Rc::new(VecModel::default());
    let lyrics_model = Rc::new(VecModel::default());
    let stats_tracks_model = Rc::new(VecModel::default());
    let stats_artists_model = Rc::new(VecModel::default());
    let settings_local_folders_model = Rc::new(VecModel::default());
    let playlist_model = Rc::new(VecModel::default());
    let playlist_cards_model = Rc::new(VecModel::default());
    ui.set_tracks(ModelRc::from(track_model.clone()));
    ui.set_up_next_tracks(ModelRc::from(up_next_model.clone()));
    ui.set_artist_tracks(ModelRc::from(artist_tracks_model.clone()));
    ui.set_search_suggestions(ModelRc::from(suggestion_model.clone()));
    ui.set_lyrics_lines(ModelRc::from(lyrics_model.clone()));
    ui.set_stats_top_tracks(ModelRc::from(stats_tracks_model.clone()));
    ui.set_stats_top_artists(ModelRc::from(stats_artists_model.clone()));
    ui.set_cfg_local_folders(ModelRc::from(settings_local_folders_model.clone()));
    ui.set_playlist_names(ModelRc::from(playlist_model.clone()));
    ui.set_playlist_cards(ModelRc::from(playlist_cards_model.clone()));
    sync_settings_to_ui(&ui, &config);
    sync_settings_folders_model(&settings_local_folders_model, &config.local_folders);

    let mut prefetch_list = Vec::new();
    if config.startup_prefetch_count > 0 {
        prefetch_list.extend(cache.top_prefetch_candidates(SourceMode::YouTube, config.startup_prefetch_count));
        prefetch_list.extend(cache.top_prefetch_candidates(SourceMode::SoundCloud, config.startup_prefetch_count));
    }

    let settings_draft_folders = config.local_folders.clone();
    let remote_status = Arc::new(std::sync::Mutex::new(remote::RemoteStatus::default()));
    let dispatch_media_cmd = {
        let weak = ui.as_weak();
        move |cmd: remote::MediaCommand| {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(ui) = weak.upgrade() else { return };
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    handle_media_command(&mut s, &ui, cmd);
                });
            });
        }
    };
    #[cfg(windows)]
    if let Err(error) = instance.listen(dispatch_media_cmd.clone()) {
        eprintln!("Could not listen for FlyPlayer activations: {error}");
    }
    let remote_server =
        remote::RemoteServer::start(Arc::clone(&remote_status), dispatch_media_cmd.clone());
    let mpris = mpris::MprisHandle::start(dispatch_media_cmd.clone());
    // Match the desktop entry/icon on Wayland & X11 (taskbar shows the app icon).
    let _ = slint::set_xdg_app_id("flyplayer");
    let _ = ui.show();
    let smtc = smtc::SmtcHandle::start(dispatch_media_cmd);

    let volume_timer = Rc::new(Timer::default());
    let sleep_timer = Rc::new(Timer::default());
    let sleep_fade_timer = Rc::new(Timer::default());
    let state = Rc::new(RefCell::new(AppState {
        tray: tray::TrayHandle::new_disabled(),
        tray_enabled: false,
        window_hidden: false,
        shutting_down: false,
        shutdown_timers: [volume_timer.clone(), sleep_timer.clone(), sleep_fade_timer.clone()],
        discord_rpc: discord_rpc::DiscordRpc::from_config(&config),
        remote_status,
        remote_server,
        mpris,
        smtc,
        config,
        watcher,
        storage,
        cache,
        offline: offline::OfflineStore::load(offline::default_offline_dir()),
        offline_download: offline::OfflineDownloadManager::default(),
        search: SearchManager::new(),
        art,
        audio,
        mp4_extractor: Arc::new(mp4_extract::Mp4Extractor::new()),
        tiktok_manager: Arc::new(tiktok::TiktokManager::new()),
        downloader: Arc::new(download::SaveToLocalManager::new()),
        prewarm: cache::PrewarmManager::new(),
        jam: jam::JamClient::new(),
        jam_suppress_publish: false,
        jam_pending_seek: None,
        saved_session,
        pending_resume_seek: None,
        sleep_mode: SleepMode::Off,
        sleep_deadline: None,
        sleep_fade_active: false,
        sleep_pre_fade_vol: None,
        sleep_fade_step: 0,
        sleep_gen: 0,
        auto_sleep_timer: Rc::new(Timer::default()),
        auto_sleep_gen: 0,
        auto_sleep_signature: None,
        auto_sleep_preview: None,
        radio_played_ids: HashSet::new(),
        radio_fetching: false,
        radio_gen: 0,
        prewarm_triggered_url: String::new(),
        tiktok_ready_track: None,
        pending_rename: None,
        pending_delete: None,
        local_scan: None,
        spotify_cancel: None,
        track_model,
        up_next_model,
        artist_tracks_model,
        artist_tracks: Vec::new(),
        artist_browser_url: None,
        artist_gen: Arc::new(AtomicU64::new(0)),
        suggestion_model,
        suggestion_gen: Arc::new(AtomicU64::new(0)),
        recent_queries: Vec::new(),
        last_hovered_track_key: String::new(),
        speculative_batch_keys: HashSet::new(),
        speculative_batch_started: None,
        lyrics_model,
        settings_local_folders_model,
        settings_draft_folders,
        available_fonts: Vec::new(),
        home_top_tracks: Vec::new(),
        home_recent_tracks: Vec::new(),
        playlist_model,
        playlist_cards_model,
        playlist_sort_modes: HashMap::new(),
        expanded_playlists: HashSet::new(),
        queue: Vec::new(),
        up_next: UpNextQueue::new(),
        last_main_queue_index: None,
        shuffle: ShuffleState::default(),
        local_tracks: Vec::new(),
        active_source: SourceMode::YouTube,
        playing_index: None,
        playing_playlist_id: None,
        current_track: None,
        search_gen: 0,
        pending_query: String::new(),
        loaded_wallpaper_path,
        art_cache: HashMap::new(),
        volume_dirty: false,
        latest_release_url: None,
        lyrics_lines: Vec::new(),
        lyrics_synced: false,
        lyrics_gen: Arc::new(AtomicU64::new(0)),
        saved_full_size: None,
        play_tracker: stats::ActivePlayTracker::new(),
        stats_tracks_model,
        stats_artists_model,
        tag_editor_path: None,
        tag_editor_cover_path: None,
    }));

    GLOBAL_STATE.with(|slot| *slot.borrow_mut() = Some(state.clone()));
    {
        let mut state = state.borrow_mut();
        let enabled = state.config.minimize_to_tray;
        set_tray_enabled(&mut state, &ui, enabled);
        sync_external_media_state(&state);
    }
    reconcile_auto_sleep(&state);

    {
        let mut s = state.borrow_mut();
        refresh_playlist_names(&mut s, &ui);
        if let Some(message) = config_error {
            persistence_error(&ui, &message);
        } else if s.config.start_on_home {
            refresh_home(&mut s, &ui);
        } else {
            refresh_view_for_source(&mut s, &ui, "");
        }
        if let Some(code) = startup_join_jam.take() {
            ui.set_show_jam_modal(true);
            start_jam_join(&mut s, &ui, &code);
        }
    }
    trim_allocator();
    spawn_startup_prefetch(prefetch_list);

    // Debounce timers for live search typing, search suggestions & volume persistence
    let debounce_timer = Rc::new(Timer::default());
    let suggestion_timer = Rc::new(Timer::default());
    // Install the callback once; drags only restart this existing single-shot timer.
    volume_timer.start(TimerMode::SingleShot, Duration::from_millis(350), || {
        with_global_state(|rc| flush_dirty_volume(&mut rc.borrow_mut()));
    });
    volume_timer.stop();

    // Window controls
    {
        let weak = ui.as_weak();
        ui.on_drag_window(move || {
            if let Some(ui) = weak.upgrade() {
                ui.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_minimize_window(move || {
            if let Some(ui) = weak.upgrade() {
                with_global_state(|rc| {
                    let mut state = rc.borrow_mut();
                    if tray::should_hide(state.tray_enabled, state.tray.is_available()) {
                        hide_to_tray(&mut state, &ui);
                    } else {
                        ui.window().set_minimized(true);
                    }
                });
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_maximize_window(move || {
            if let Some(ui) = weak.upgrade() {
                let max = ui.window().is_maximized();
                ui.window().set_maximized(!max);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_window(move || {
            if let Some(ui) = weak.upgrade() {
                with_global_state(|rc| close_or_hide(&mut rc.borrow_mut(), &ui));
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.window().on_close_requested(move || {
            if let Some(ui) = weak.upgrade() {
                with_global_state(|rc| close_or_hide(&mut rc.borrow_mut(), &ui));
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    // Home
    {
        let weak = ui.as_weak();
        let timer = debounce_timer.clone();
        let stimer = suggestion_timer.clone();
        ui.on_select_home_tab(move || {
            let Some(ui) = weak.upgrade() else { return };
            timer.stop();
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                clear_search_suggestions(&mut s, &ui, &stimer);
                s.search.cancel();
                ui.set_is_loading(false);
                ui.set_active_tab("home".into());
                refresh_home(&mut s, &ui);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_home_play_top(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(top) = s.home_top_tracks.get(idx as usize) else { return;
                };
                if let Some(track) = find_wrapped(&s, top).cloned() {
                    play_home_track(&mut s, &ui, track);
                    return;
                }
                let source = if is_local_track_source(&top.source) {
                    SourceMode::Local
                } else {
                    SourceMode::from_str_lossy(&top.source)
                };
                let query = format!("{} {}", top.title, top.artist);
                ui.set_search_is_rtl(search::is_rtl_text(&query));
                ui.set_search_query(query.trim().into());
                drop(s);
                ui.invoke_source_selected(source as i32);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_home_play_recent(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if let Some(track) = s.home_recent_tracks.get(idx as usize).cloned() {
                    play_home_track(&mut s, &ui, track);
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_home_resume(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if s.current_track.is_none() {
                    if let Some(session) = s.saved_session.take() {
                        sync_saved_session_to_ui(&ui, None);
                        let resume_pos = (session.position_secs > 0.5).then_some(session.position_secs);
                        play_track(&mut s, &ui, session.track, None);
                        s.pending_resume_seek = resume_pos;
                        return;
                    }
                }
                if s.current_track.is_some() || !s.queue.is_empty() {
                    handle_media_command(&mut s, &ui, remote::MediaCommand::Play);
                } else if let Some(track) = s.home_recent_tracks.first().cloned() {
                    play_home_track(&mut s, &ui, track);
                } else {
                    set_status(&ui, "No recent tracks to resume", false);
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_dismiss_saved_session(move || {
            let Some(ui) = weak.upgrade() else { return };
            let _ = cache::clear_session();
            with_global_state(|rc| {
                rc.borrow_mut().saved_session = None;
            });
            sync_saved_session_to_ui(&ui, None);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_home_open_wrapped(move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_open_stats_modal();
            }
        });
    }
    {
        let weak = ui.as_weak();
        let play = move |id: Option<SharedString>, shuffle| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                play_home_collection(&mut rc.borrow_mut(), &ui, id.as_deref(), shuffle);
            });
        };
        let play_list = play.clone();
        let shuffle_list = play.clone();
        ui.on_home_play_playlist(move |id| play_list(Some(id), false));
        ui.on_home_shuffle_playlist(move |id| shuffle_list(Some(id), true));
        ui.on_home_shuffle_favorites(move || play(None, true));
    }

    // Source selection
    {
        let weak = ui.as_weak();
        let timer = debounce_timer.clone();
        let stimer = suggestion_timer.clone();
        ui.on_source_selected(move |idx| {
            timer.stop();
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                clear_search_suggestions(&mut s, &ui, &stimer);
                ui.set_active_tab("library".into());
                ui.set_active_source(idx);
                clear_home_models(&mut s, &ui);
                trim_allocator();
                s.search.cancel();
                ui.set_is_loading(false);
                let prev_source = s.active_source;
                s.active_source = match idx {
                    1 => SourceMode::SoundCloud,
                    2 => SourceMode::Local,
                    3 => SourceMode::Favorites,
                    4 => SourceMode::Playlists,
                    _ => SourceMode::YouTube,
                };
                if should_clear_query_on_source_switch(prev_source, s.active_source) {
                    ui.set_search_query("".into());
                    ui.set_search_is_rtl(false);
                }
                if s.active_source == SourceMode::Local && s.local_tracks.is_empty() {
                    set_status(&ui, "Scanning local music folders...", false);
                    spawn_local_scan(&mut s, weak.clone());
                } else {
                    let q = ui.get_search_query().to_string();
                    if matches!(s.active_source, SourceMode::YouTube | SourceMode::SoundCloud) && !q.trim().is_empty() {
                        spawn_search(&mut s, &ui, &q);
                    } else {
                        refresh_view_for_source(&mut s, &ui, &q);
                    }
                }
            });
        });
    }

    // Search typing (debounced) & submit
    {
        let weak = ui.as_weak();
        let timer = debounce_timer.clone();
        let stimer = suggestion_timer.clone();
        ui.on_search_changed(move |text| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let q = text.to_string();
                ui.set_search_is_rtl(search::is_rtl_text(&q));
                if matches!(s.active_source, SourceMode::Favorites | SourceMode::Playlists) {
                    clear_search_suggestions(&mut s, &ui, &stimer);
                    refresh_view_for_source(&mut s, &ui, &q);
                    return;
                }
                if s.active_source == SourceMode::Local {
                    stimer.stop();
                    s.suggestion_gen.fetch_add(1, Ordering::SeqCst);
                    if q.trim().is_empty() {
                        clear_search_suggestions(&mut s, &ui, &stimer);
                    } else {
                        let hits = compute_local_suggestions(&s, &q, 6);
                        let has = !hits.is_empty();
                        s.suggestion_model
                            .set_vec(hits.into_iter().map(SharedString::from).collect::<Vec<_>>());
                        ui.set_show_search_suggestions(has);
                    }
                    refresh_view_for_source(&mut s, &ui, &q);
                    return;
                }
                if q.trim().is_empty() {
                    timer.stop();
                    clear_search_suggestions(&mut s, &ui, &stimer);
                    s.search.cancel();
                    ui.set_is_loading(false);
                    refresh_view_for_source(&mut s, &ui, "");
                    return;
                }
                if q.trim().starts_with("http") {
                    clear_search_suggestions(&mut s, &ui, &stimer);
                    return;
                }
                // Instant local/cached prefix/substring suggestions (<1 ms).
                let local_hits = compute_local_suggestions(&s, &q, 6);
                let has_local = !local_hits.is_empty();
                s.suggestion_model
                    .set_vec(local_hits.iter().cloned().map(SharedString::from).collect::<Vec<_>>());
                ui.set_show_search_suggestions(has_local);
                // Debounce online autocomplete (180 ms SingleShot, 0 idle timers).
                let sgen = s.suggestion_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let sgen_arc = Arc::clone(&s.suggestion_gen);
                let agent_lock = s.search.http_agent();
                let sq = q.clone();
                let weak_s = weak.clone();
                stimer.start(TimerMode::SingleShot, Duration::from_millis(180), move || {
                    let sq_t = sq.clone();
                    let sgen_t = Arc::clone(&sgen_arc);
                    let agent_t = Arc::clone(&agent_lock);
                    let weak_cb = weak_s.clone();
                    let _ = std::thread::Builder::new()
                        .name("flyplayer-suggest".into())
                        .stack_size(128 * 1024)
                        .spawn(move || {
                            let remote = search::fetch_search_suggestions(
                                &agent_t, &sq_t, sgen, &sgen_t,
                            );
                            if sgen_t.load(Ordering::SeqCst) != sgen {
                                return;
                            }
                            let _ = slint::invoke_from_event_loop(move || {
                                let Some(ui) = weak_cb.upgrade() else { return };
                                if ui.get_mini_mode() || ui.get_active_tab() == "home" {
                                    return;
                                }
                                with_global_state(|rc| {
                                    let s = rc.borrow();
                                    if s.suggestion_gen.load(Ordering::SeqCst) != sgen {
                                        return;
                                    }
                                    if ui.get_search_query().trim().is_empty()
                                        || ui.get_active_source() >= 2
                                    {
                                        return;
                                    }
                                    let merged = merge_suggestions(
                                        compute_local_suggestions(&s, &sq_t, 6),
                                        remote,
                                        6,
                                    );
                                    let show = !merged.is_empty();
                                    s.suggestion_model
                                        .set_vec(merged.into_iter().map(SharedString::from).collect::<Vec<_>>());
                                    ui.set_show_search_suggestions(show);
                                });
                            });
                        });
                });
                s.pending_query = q;
                let weak_t = weak.clone();
                timer.start(TimerMode::SingleShot, Duration::from_millis(300), move || {
                    let Some(ui) = weak_t.upgrade() else { return };
                    with_global_state(|rc| {
                        let mut s = rc.borrow_mut();
                        let pq = s.pending_query.clone();
                        if matches!(s.active_source, SourceMode::YouTube | SourceMode::SoundCloud) {
                            spawn_search(&mut s, &ui, &pq);
                        }
                    });
                });
            });
        });
    }

    {
        let weak = ui.as_weak();
        let timer = debounce_timer.clone();
        let stimer = suggestion_timer.clone();
        ui.on_search_submitted(move |text| {
            timer.stop();
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                clear_search_suggestions(&mut s, &ui, &stimer);
                let q = text.to_string();
                ui.set_search_is_rtl(search::is_rtl_text(&q));
                if matches!(s.active_source, SourceMode::YouTube | SourceMode::SoundCloud) {
                    spawn_search(&mut s, &ui, &q);
                } else {
                    refresh_view_for_source(&mut s, &ui, &q);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        let timer = debounce_timer.clone();
        let stimer = suggestion_timer.clone();
        ui.on_search_suggestion_clicked(move |sug| {
            timer.stop();
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                clear_search_suggestions(&mut s, &ui, &stimer);
                let q = sug.to_string();
                ui.set_search_is_rtl(search::is_rtl_text(&q));
                ui.set_search_query(sug);
                if matches!(s.active_source, SourceMode::YouTube | SourceMode::SoundCloud) {
                    spawn_search(&mut s, &ui, &q);
                } else {
                    refresh_view_for_source(&mut s, &ui, &q);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_dismiss_search_suggestions(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                clear_search_suggestions(&mut rc.borrow_mut(), &ui, &stimer);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_retry_search(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let q = ui.get_search_query().to_string();
                spawn_search(&mut s, &ui, &q);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_load_more(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if s.search.is_loading() || !s.search.has_more() {
                    return;
                }
                let q = ui.get_search_query().to_string();
                let cb = make_search_callback(weak.clone(), s.active_source, q);
                if let Some(gen) = s.search.load_more(cb) {
                    s.search_gen = gen;
                    ui.set_show_load_more(true);
                    ui.set_is_loading(true);
                    set_status(&ui, "Loading more tracks...", false);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_browse_local(move || {
            let start = with_global_state_return_dir();
            if let Some(dir) = local::pick_folder_dialog(&start) {
                if let Some(ui) = weak.upgrade() {
                    set_status(&ui, "Scanning selected folder...", false);
                }
                let dir_str = dir.to_string_lossy().to_string();
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    if !s.config.local_folders.iter().any(|f| f == &dir_str) {
                        let mut config = s.config.clone();
                        config.local_folders.push(dir_str);
                        config.clamp();
                        if let Err(error) = config.save(&s.watcher.path) {
                            if let Some(ui) = weak.upgrade() {
                                persistence_error(&ui, &format!("Cannot save folder: {error}"));
                            }
                            return;
                        }
                        s.config = config;
                        s.watcher.mark_synced();
                    }
                    spawn_local_scan(&mut s, weak.clone());
                });
            }
        });
    }

    // Track actions
    {
        ui.on_track_selected(move |idx| {
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(idx) = usize::try_from(idx) else { return;
                };
                let Some(track) = s.queue.get(idx).cloned() else { return;
                };
                maybe_speculative_prewarm(&mut s, track);
            });
        });
    }

    {
        ui.on_track_hovered(move |idx| {
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(idx) = usize::try_from(idx) else { return;
                };
                let Some(track) = s.queue.get(idx).cloned() else { return;
                };
                maybe_speculative_prewarm(&mut s, track);
            });
        });
    }

    // Clickable Artist Names & In-App Artist View
    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_track_artist_clicked(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let Some(track) = s.queue.get(i).cloned() else { return;
                };
                clear_search_suggestions(&mut s, &ui, &stimer);
                open_artist_for_track(&mut s, &ui, &track);
            });
        });
    }
    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_playlist_track_artist_clicked(move |pidx, tidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let (Some(pi), Ok(ti)) = (playlist_storage_index(&s, pidx), usize::try_from(tidx))
                else {
                    return;
                };
                let q = ui.get_search_query().to_string();
                let Some(track) = s.storage.playlists().get(pi).and_then(|pl| {
                    let sort_mode = s
                        .playlist_sort_modes
                        .get(&pl.id)
                        .copied()
                        .unwrap_or_default();
                    filtered_playlist_tracks(pl, &q, sort_mode).into_iter().nth(ti)
                }) else {
                    return;
                };
                clear_search_suggestions(&mut s, &ui, &stimer);
                open_artist_for_track(&mut s, &ui, &track);
            });
        });
    }
    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_home_top_artist_clicked(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(top) = s.home_top_tracks.get(idx as usize) else { return;
                };
                let matched = find_wrapped(&s, top).cloned();
                let artist = top.artist.clone();
                let source = if is_local_track_source(&top.source) {
                    SourceMode::Local
                } else {
                    SourceMode::from_str_lossy(&top.source)
                };
                clear_search_suggestions(&mut s, &ui, &stimer);
                if let Some(track) = matched {
                    open_artist_for_track(&mut s, &ui, &track);
                } else {
                    open_artist_view(&mut s, &ui, &artist, None, None, source);
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_home_recent_artist_clicked(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(track) = s.home_recent_tracks.get(idx as usize).cloned() else { return;
                };
                clear_search_suggestions(&mut s, &ui, &stimer);
                open_artist_for_track(&mut s, &ui, &track);
            });
        });
    }
    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_current_artist_clicked(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(track) = s.current_track.clone() else { return;
                };
                clear_search_suggestions(&mut s, &ui, &stimer);
                open_artist_for_track(&mut s, &ui, &track);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_artist_view(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                close_artist_view(&mut rc.borrow_mut(), &ui);
            });
        });
    }
    {
        ui.on_artist_open_browser(move || {
            with_global_state(|rc| {
                let s = rc.borrow();
                if let Some(url) = s.artist_browser_url.as_deref() {
                    open_url_in_browser(url);
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_artist_play_all(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if s.artist_tracks.is_empty() {
                    return;
                }
                let tracks = s.artist_tracks.clone();
                s.playing_playlist_id = None;
                ui.set_playing_playlist_index(-1);
                s.shuffle.enabled = false;
                ui.set_shuffle_enabled(false);
                apply_queue_to_ui(&mut s, &ui, tracks, false);
                play_track_at(&mut s, &ui, 0);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_artist_shuffle_all(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if s.artist_tracks.is_empty() {
                    return;
                }
                let tracks = s.artist_tracks.clone();
                let len = tracks.len();
                s.playing_playlist_id = None;
                ui.set_playing_playlist_index(-1);
                apply_queue_to_ui(&mut s, &ui, tracks, false);
                let start_idx = s.shuffle.start_shuffled(len).unwrap_or(0);
                ui.set_shuffle_enabled(true);
                play_track_at(&mut s, &ui, start_idx);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_artist_track_activated(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                if i >= s.artist_tracks.len() {
                    return;
                }
                let tracks = s.artist_tracks.clone();
                let len = tracks.len();
                s.playing_playlist_id = None;
                ui.set_playing_playlist_index(-1);
                apply_queue_to_ui(&mut s, &ui, tracks, false);
                s.shuffle.on_user_select(i, len);
                play_track_at(&mut s, &ui, i);
            });
        });
    }
    {
        ui.on_artist_track_hovered(move |idx| {
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let Some(track) = s.artist_tracks.get(i).cloned() else { return;
                };
                maybe_speculative_prewarm(&mut s, track);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_artist_track_fav_toggled(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let Some(track) = s.artist_tracks.get(i).cloned() else { return;
                };
                toggle_and_sync_favorite(&mut s, &ui, &track);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_artist_track_queued(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let Some(track) = s.artist_tracks.get(i).cloned() else { return;
                };
                let title = track.title.clone();
                s.up_next.push_back(track);
                refresh_up_next_ui(&s, &ui);
                refresh_next_track(&mut s);
                set_status(&ui, &format!("Queued: {title}"), false);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_track_activated(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(idx) = usize::try_from(idx) else { return;
                };
                let queue_len = s.queue.len();
                if idx < queue_len {
                    s.playing_playlist_id = None;
                    ui.set_playing_playlist_index(-1);
                    s.shuffle.on_user_select(idx, queue_len);
                    play_track_at(&mut s, &ui, idx);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_track_fav_toggled(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let Some(track) = s.queue.get(i).cloned() else { return;
                };
                toggle_and_sync_favorite(&mut s, &ui, &track);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_extract_mp3(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let (input_path, extractor) = {
                let mut found = None;
                with_global_state(|rc| {
                    let s = rc.borrow();
                    if let Ok(i) = usize::try_from(idx) {
                        if let Some(track) = s.queue.get(i) {
                            if track.url.to_ascii_lowercase().ends_with(".mp4") {
                                found = Some((
                                    std::path::PathBuf::from(&track.url),
                                    Arc::clone(&s.mp4_extractor),
                                ));
                            }
                        }
                    }
                });
                let Some(pair) = found else { return };
                pair
            };

            ui.set_mp4_extracting(true);
            set_status(&ui, "Extracting MP3...", false);
            let weak_done = weak.clone();
            if let Err(err) = extractor.start(input_path, move |res| {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak_done.upgrade() else { return;
                    };
                    ui.set_mp4_extracting(false);
                    match res {
                        Ok(mp3_track) => {
                            let title = mp3_track.title.clone();
                            with_global_state(|rc| {
                                let mut s = rc.borrow_mut();
                                restart_pending_scan(&mut s, &ui);
                                let already = s.local_tracks.iter().any(|t| t.url == mp3_track.url || t.identity_eq(&mp3_track));
                                if !already {
                                    s.local_tracks.push(mp3_track);
                                }
                                if s.active_source == SourceMode::Local {
                                    let q = ui.get_search_query().to_string();
                                    refresh_view_for_source(&mut s, &ui, &q);
                                }
                            });
                            set_status(&ui, &format!("Extracted MP3: {title}"), false);
                        }
                        Err(err) => {
                            set_status(&ui, &err, true);
                        }
                    }
                });
            }) {
                ui.set_mp4_extracting(false);
                set_status(&ui, &err, true);
            }
        });
    }

    // Stacked playlist card actions
    {
        let weak = ui.as_weak();
        ui.on_playlist_toggle_expanded(move |pidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(pi) = playlist_storage_index(&s, pidx) else { return;
                };
                let Some(id) = s.storage.playlists().get(pi).map(|p| p.id.clone()) else {
                    return;
                };
                let expanded = if s.expanded_playlists.remove(&id) {
                    false
                } else {
                    s.expanded_playlists.insert(id.clone());
                    true
                };
                let q = ui.get_search_query().to_string();
                let qt = q.trim();
                let sort_mode = s.playlist_sort_modes.get(&id).copied().unwrap_or_default();
                let can_reorder = qt.is_empty() && sort_mode == PlaylistSortMode::Added;
                if let Ok(card_idx) = usize::try_from(pidx) {
                    let s = &mut *s;
                    if let Some(pl) = s.storage.playlists().get(pi) {
                        let filtered = filtered_playlist_tracks(pl, qt, sort_mode);
                        let card = build_playlist_card_item(
                            pl,
                            &filtered,
                            expanded,
                            sort_mode,
                            can_reorder,
                            &s.storage,
                            &mut s.art_cache,
                            &s.art,
                        );
                        s.playlist_cards_model.set_row_data(card_idx, card);
                        prune_art_cache(s);
                        return;
                    }
                }
                refresh_playlist_cards(&mut s, &ui, &q);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_playlist_track_activated(move |pidx, tidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let (Some(pi), Ok(ti)) = (playlist_storage_index(&s, pidx), usize::try_from(tidx))
                else {
                    return;
                };
                let q = ui.get_search_query().to_string();
                let Some((pl_id, tracks)) = s.storage.playlists().get(pi).map(|pl| {
                    let sort_mode = s
                        .playlist_sort_modes
                        .get(&pl.id)
                        .copied()
                        .unwrap_or_default();
                    (pl.id.clone(), filtered_playlist_tracks(pl, &q, sort_mode))
                }) else {
                    return;
                };
                if ti >= tracks.len() {
                    return;
                }
                s.playing_playlist_id = Some(pl_id);
                s.queue = tracks;
                let queue_len = s.queue.len();
                s.shuffle.sync_replaced(queue_len, Some(ti));
                s.prewarm_triggered_url.clear();
                ui.set_playing_playlist_index(pidx);
                play_track_at(&mut s, &ui, ti);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_playlist_track_fav_toggled(move |pidx, tidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let (Ok(pi), Ok(ti)) = (usize::try_from(pidx), usize::try_from(tidx)) else {
                    return;
                };
                let Some(card) = s.playlist_cards_model.row_data(pi) else { return;
                };
                let Some(row) = card.tracks.row_data(ti) else { return;
                };
                let Some(track) = s.storage.playlists().iter()
                    .find(|pl| pl.id == card.id.as_str())
                    .and_then(|pl| pl.tracks.iter().find(|t| row_matches_track(&row, t)))
                    .cloned()
                else {
                    return;
                };
                toggle_and_sync_favorite(&mut s, &ui, &track);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_playlist_track_remove(move |pidx, tidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let (Some(pi), Ok(ti)) = (playlist_storage_index(&s, pidx), usize::try_from(tidx))
                else {
                    return;
                };
                let q = ui.get_search_query().to_string();
                let removal = s.storage.playlists().get(pi).and_then(|pl| {
                    let sort_mode = s
                        .playlist_sort_modes
                        .get(&pl.id)
                        .copied()
                        .unwrap_or_default();
                    let target = filtered_playlist_tracks(pl, &q, sort_mode).into_iter().nth(ti)?;
                    let pos = pl.tracks.iter().position(|t| t.identity_eq(&target))?;
                    Some((pl.id.clone(), pos, target))
                });
                if let Some((pl_id, pos, target)) = removal {
                    if let Some(true) = playlist_result(&ui, s.storage.remove_track_from_playlist(pi, pos)) {
                        if s.offline_download.progress().active_playlist_id == pl_id {
                            s.offline_download.cancel();
                        }
                        let key = offline::track_key(&target);
                        if !s.storage.playlists()[pi].tracks.iter().any(|track| offline::track_key(track) == key) {
                            if let Err(error) = s.offline.prune_playlist_track(&pl_id, key) {
                                set_status(&ui, &format!("Offline cache: {error}"), true);
                            }
                        }
                        if s.playing_playlist_id.as_ref() == Some(&pl_id) {
                            if let Some(idx) = s.queue.iter().position(|t| t.identity_eq(&target)) {
                                s.queue.remove(idx);
                                s.playing_index = s.playing_index.and_then(|current| {
                                    (current != idx).then_some(if current > idx {
                                        current - 1
                                    } else {
                                        current
                                    })
                                });
                                let current = s.playing_index;
                                let queue_len = s.queue.len();
                                s.shuffle.sync_removed(idx, queue_len, current);
                                refresh_next_track(&mut s);
                                ui.set_playing_index(current.map(|i| i as i32).unwrap_or(-1));
                            }
                        }
                        refresh_playlist_names(&mut s, &ui);
                        refresh_view_for_source(&mut s, &ui, &q);
                    }
                }
            });
        });
    }

    // Playlist reorder & sort
    {
        let weak = ui.as_weak();
        ui.on_playlist_track_move(move |pidx, tidx, delta| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let (Some(pi), Ok(ti)) = (playlist_storage_index(&s, pidx), usize::try_from(tidx))
                else {
                    return;
                };
                let to_i64 = tidx as i64 + delta as i64;
                if to_i64 < 0 {
                    return;
                }
                let to = to_i64 as usize;
                let pl_id = s.storage.playlists().get(pi).map(|p| p.id.clone());
                if let Some(true) = playlist_result(&ui, s.storage.move_track_in_playlist(pi, ti, to)) {
                    if let Some(pid) = pl_id {
                        if s.playing_playlist_id.as_ref() == Some(&pid) {
                            if let Some(pl) = s.storage.playlists().get(pi) {
                                s.queue = pl.tracks.clone();
                                let playing_idx = s.current_track.as_ref().and_then(|cur| {
                                    s.queue.iter().position(|t| t.identity_eq(cur))
                                });
                                s.playing_index = playing_idx;
                                let q_len = s.queue.len();
                                s.shuffle.sync_replaced(q_len, playing_idx);
                                refresh_next_track(&mut s);
                                ui.set_playing_index(playing_idx.map(|i| i as i32).unwrap_or(-1));
                            }
                        }
                    }
                    let q = ui.get_search_query().to_string();
                    refresh_playlist_cards(&mut s, &ui, &q);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_playlist_cycle_sort(move |pidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(pi) = playlist_storage_index(&s, pidx) else { return;
                };
                let Some(pl_id) = s.storage.playlists().get(pi).map(|p| p.id.clone()) else {
                    return;
                };
                let next = s
                    .playlist_sort_modes
                    .get(&pl_id)
                    .copied()
                    .unwrap_or_default()
                    .next();
                s.playlist_sort_modes.insert(pl_id, next);
                let q = ui.get_search_query().to_string();
                refresh_playlist_cards(&mut s, &ui, &q);
                set_status(&ui, &format!("Playlist sort: {}", next.label()), false);
            });
        });
    }

    // Playback transport
    {
        let weak = ui.as_weak();
        ui.on_toggle_shuffle(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let queue_len = s.queue.len();
                let current =
                    effective_queue_index(s.playing_index, s.last_main_queue_index, queue_len);
                let enabled = s.shuffle.toggle(queue_len, current);
                ui.set_shuffle_enabled(enabled);
                refresh_next_track(&mut s);
                set_status(
                    &ui,
                    if enabled { "Shuffle: On" } else { "Shuffle: Off" },
                    false,
                );
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_shuffle_favorites(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if s.active_source != SourceMode::Favorites || s.queue.is_empty() {
                    return;
                }
                s.playing_playlist_id = None;
                ui.set_playing_playlist_index(-1);
                let queue_len = s.queue.len();
                if let Some(idx) = s.shuffle.start_shuffled(queue_len) {
                    ui.set_shuffle_enabled(true);
                    play_track_at(&mut s, &ui, idx);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_shuffle_playlist(move |pidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(pi) = playlist_storage_index(&s, pidx) else { return;
                };
                let q = ui.get_search_query().to_string();
                let Some((pl_id, tracks)) = s.storage.playlists().get(pi).map(|pl| {
                    let sort_mode = s
                        .playlist_sort_modes
                        .get(&pl.id)
                        .copied()
                        .unwrap_or_default();
                    (pl.id.clone(), filtered_playlist_tracks(pl, &q, sort_mode))
                }) else {
                    return;
                };
                if tracks.is_empty() {
                    return;
                }
                s.playing_playlist_id = Some(pl_id);
                s.queue = tracks;
                ui.set_playing_playlist_index(pidx);
                let queue_len = s.queue.len();
                if let Some(idx) = s.shuffle.start_shuffled(queue_len) {
                    ui.set_shuffle_enabled(true);
                    play_track_at(&mut s, &ui, idx);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_play_pause(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                handle_media_command(&mut rc.borrow_mut(), &ui, remote::MediaCommand::Toggle);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_prev_track(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                handle_media_command(&mut rc.borrow_mut(), &ui, remote::MediaCommand::Previous);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_next_track(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                handle_media_command(&mut rc.borrow_mut(), &ui, remote::MediaCommand::Next);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_cycle_repeat(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let mode = s.audio.cycle_repeat();
                ui.set_repeat_label(mode.label().into());
                refresh_next_track(&mut s);
                set_status(
                    &ui,
                    match mode {
                        RepeatMode::Off => "Repeat: Off",
                        RepeatMode::All => "Repeat: Playlist",
                        RepeatMode::One => "Repeat: Song",
                    },
                    false,
                );
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_toggle_current_fav(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(cur) = s.current_track.clone() else { return;
                };
                toggle_and_sync_favorite(&mut s, &ui, &cur);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_seek_preview(move |sec| {
            if let Some(ui) = weak.upgrade() {
                preview_seek(&ui, sec);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_seek_to(move |sec| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_duration_sec() <= 0.0 { return; }
            preview_seek(&ui, sec);
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let previous = s.audio.position;
                s.audio.seek_absolute(ui.get_position_sec() as f64);
                s.audio.position = ui.get_position_sec() as f64;
                publish_jam_state(&s);
                if (s.audio.position - previous).abs() > 2.0 {
                    sync_external_media_state(&s);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_cancel_seek(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                update_playback_position(&ui, rc.borrow().audio.position);
            });
        });
    }

    {
        let vtimer = volume_timer.clone();
        ui.on_volume_changed(move |vol| {
            let vol_i = vol.round() as i32;
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                set_user_volume(&mut s, vol_i);
            });
            vtimer.restart();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_key_shortcut(move |cmd| {
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let delta = match cmd.as_str() {
                    "seek_back" => -5.0,
                    "seek_fwd" => 5.0,
                    _ => return,
                };
                let previous = s.audio.position;
                s.audio.seek_relative(delta);
                s.audio.position = (previous + delta).max(0.0);
                if s.audio.duration > 0.0 {
                    s.audio.position = s.audio.position.min(s.audio.duration);
                }
                if let Some(ui) = weak.upgrade() {
                    preview_seek(&ui, s.audio.position as f32);
                }
                publish_jam_state(&s);
                if (s.audio.position - previous).abs() > 2.0 {
                    push_discord_rpc(&s);
                }
            });
        });
    }

    register_offline_callbacks(&ui);

    // Playlist actions
    {
        let weak = ui.as_weak();
        ui.on_new_playlist(move |name| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if let Some(idx) = playlist_result(&ui, s.storage.create_playlist(name.as_str())) {
                    let id = s.storage.playlists()[idx].id.clone();
                    s.expanded_playlists.insert(id);
                    refresh_playlist_names(&mut s, &ui);
                    if s.active_source == SourceMode::Playlists {
                        ui.set_search_query("".into());
                        ui.set_search_is_rtl(false);
                        refresh_view_for_source(&mut s, &ui, "");
                    }
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_rename_playlist(move |pidx, name| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(idx) = playlist_storage_index(&s, pidx) else { return;
                };
                if let Some(true) = playlist_result(&ui, s.storage.rename_playlist(idx, name.as_str())) {
                    refresh_playlist_names(&mut s, &ui);
                    if s.active_source == SourceMode::Playlists {
                        let q = ui.get_search_query().to_string();
                        refresh_view_for_source(&mut s, &ui, &q);
                    }
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_open_rename_track(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.pending_rename = capture_local_row(&s.queue, idx, &ui);
                let Some(file) = &s.pending_rename else { return;
                };
                ui.set_rename_track_mode(true);
                ui.set_modal_is_rename(false);
                ui.set_rename_track_index(idx);
                ui.set_modal_input(file.track.title.as_str().into());
                ui.set_show_name_modal(true);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_rename_local_track(move |idx, new_title| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(file) = s.pending_rename.take() else { return;
                };
                if !file.matches_row(s.queue.get(idx as usize)) || file.revalidate().is_err() {
                    set_status(&ui, local::FILE_CHANGED, true);
                    return;
                }
                rename_local_track(&mut s, &ui, file, new_title.to_string(), false);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_open_delete_track(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.pending_delete = capture_local_row(&s.queue, idx, &ui);
                let Some(file) = &s.pending_delete else { return;
                };
                ui.set_delete_track_index(idx);
                ui.set_delete_track_title(file.track.title.as_str().into());
                ui.set_show_delete_modal(true);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_confirm_delete_local_track(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut state = rc.borrow_mut();
                let Some(file) = state.pending_delete.take() else {
                    return;
                };
                if !file.matches_row(state.queue.get(idx as usize)) || file.revalidate().is_err() {
                    set_status(&ui, local::FILE_CHANGED, true);
                    return;
                }
                let path = file.track.url.clone();
                let started = run_local_mutation(
                    &mut state,
                    &ui,
                    &path,
                    move || {
                        file.delete()
                            .map_err(|e| format!("Failed to delete track: {e}"))?;
                        Ok(file.track)
                    },
                    |state, ui, result| match result {
                        Ok(track) => apply_local_delete(state, ui, track),
                        Err(e) => set_status(ui, &e, true),
                    },
                );
                if let Err(e) = started {
                    set_status(&ui, &e, true);
                }
            });
        });
    }

    // TikTok sound extraction modal
    {
        let weak = ui.as_weak();
        ui.on_tiktok_paste_clipboard(move || {
            let Some(ui) = weak.upgrade() else { return };
            if let Some(text) = read_clipboard_text() {
                ui.set_tiktok_url_input(text.into());
                ui.set_tiktok_status("".into());
            } else {
                ui.set_tiktok_status("Clipboard is empty or unavailable".into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_tiktok_start_extract(move |url_text| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(url) = tiktok::extract_tiktok_url(url_text.as_str()) else {
                ui.set_tiktok_status("Enter a valid TikTok URL".into());
                return;
            };
            ui.set_tiktok_modal_state(1);
            ui.set_tiktok_status("Resolving link...".into());

            let mut params = None;
            with_global_state(|rc| {
                let s = rc.borrow();
                params = Some((
                    s.tiktok_manager.clone(),
                    s.config.resolved_tiktok_dir(),
                    s.config.tiktok_fallback_api.clone(),
                ));
            });
            let Some((manager, tiktok_dir, fallback_api)) = params else {
                return;
            };

            let weak_status = weak.clone();
            let weak_done = weak.clone();
            if let Err(err) = manager.start_extract(
                url,
                tiktok_dir,
                fallback_api,
                move |status| {
                    let weak = weak_status.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_tiktok_status(status.into());
                        }
                    });
                },
                move |outcome| {
                    let weak = weak_done.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(ui) = weak.upgrade() else { return };
                        match outcome {
                            tiktok::TiktokExtractOutcome::Ready {
                                track,
                                video_id: _,
                                already_in_library,
                            } => {
                                let Ok(file) = local::ConfirmedFile::capture(&track) else {
                                    ui.set_tiktok_modal_state(0);
                                    ui.set_tiktok_status(local::FILE_CHANGED.into());
                                    return;
                                };
                                with_global_state(|rc| {
                                    let mut s = rc.borrow_mut();
                                    restart_pending_scan(&mut s, &ui);
                                    s.tiktok_ready_track = Some(file);
                                    if !s.local_tracks.iter().any(|t| t.url == track.url) {
                                        s.local_tracks.push(track.clone());
                                        if s.active_source == SourceMode::Local {
                                            let q = ui.get_search_query().to_string();
                                            refresh_view_for_source(&mut s, &ui, &q);
                                        }
                                    }
                                });
                                ui.set_tiktok_modal_state(2);
                                ui.set_tiktok_ready_title(track.title.as_str().into());
                                ui.set_tiktok_already_in_library(already_in_library);
                                ui.set_tiktok_status("".into());
                            }
                            tiktok::TiktokExtractOutcome::Error(e) => {
                                ui.set_tiktok_modal_state(0);
                                ui.set_tiktok_status(e.into());
                            }
                            tiktok::TiktokExtractOutcome::Canceled => {
                                ui.set_tiktok_modal_state(0);
                                ui.set_tiktok_status("Canceled".into());
                            }
                        }
                    });
                },
            ) {
                ui.set_tiktok_modal_state(0);
                ui.set_tiktok_status(err.into());
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_tiktok_cancel_extract(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                rc.borrow().tiktok_manager.cancel();
            });
            ui.set_tiktok_modal_state(0);
            ui.set_tiktok_status("Canceled".into());
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_tiktok_play_now(move |edited_title| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                finalize_tiktok_ready_track(&mut s, &ui, edited_title.as_str(), true);
            });
            ui.set_show_tiktok_modal(false);
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_tiktok_finish_ready(move |edited_title| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                finalize_tiktok_ready_track(&mut s, &ui, edited_title.as_str(), false);
            });
            ui.set_show_tiktok_modal(false);
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_delete_playlist(move |pidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(idx) = playlist_storage_index(&s, pidx) else { return;
                };
                let deleted_id = s.storage.playlists().get(idx).map(|p| p.id.clone());
                if let Some(true) = playlist_result(&ui, s.storage.delete_playlist(idx)) {
                    if let Some(id) = deleted_id {
                        if s.offline_download.progress().active_playlist_id == id {
                            s.offline_download.cancel();
                        }
                        if let Err(error) = s.offline.remove_playlist(&id) {
                            set_status(&ui, &format!("Offline cache: {error}"), true);
                        }
                        s.expanded_playlists.remove(&id);
                        if s.playing_playlist_id.as_deref() == Some(&id) {
                            s.playing_playlist_id = None;
                            ui.set_playing_playlist_index(-1);
                        }
                    }
                    refresh_playlist_names(&mut s, &ui);
                    refresh_playlist_cards(&mut s, &ui, ui.get_search_query().as_str());
                    if s.active_source == SourceMode::Playlists {
                        let q = ui.get_search_query().to_string();
                        refresh_view_for_source(&mut s, &ui, &q);
                    }
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_assign_to_playlist(move |pl_idx, src_pl_idx, track_idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(pidx) = usize::try_from(pl_idx) else { return;
                };
                let q = if s.active_source == SourceMode::Playlists {
                    ui.get_search_query().to_string()
                } else {
                    String::new()
                };
                if let Some(track) = resolve_picker_track(&s, src_pl_idx, track_idx, &q) {
                    add_track_to_playlist_and_sync(&mut s, &ui, pidx, track, &q);
                } else {
                    set_status(&ui, "Track unavailable to add", true);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_create_playlist_and_add(move |name, src_pl_idx, track_idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let q = if s.active_source == SourceMode::Playlists {
                    ui.get_search_query().to_string()
                } else {
                    String::new()
                };
                let Some(track) = resolve_picker_track(&s, src_pl_idx, track_idx, &q) else {
                    set_status(&ui, "Track unavailable to add", true);
                    return;
                };
                let result = s.storage.create_playlist_with_tracks(name.as_str(), vec![track]);
                if let Some(new_idx) = playlist_result(&ui, result) {
                    let (id, pl_name) = {
                        let pl = &s.storage.playlists()[new_idx];
                        (pl.id.clone(), pl.name.clone())
                    };
                    s.expanded_playlists.insert(id);
                    if s.active_source == SourceMode::Playlists {
                        ui.set_search_query("".into());
                        ui.set_search_is_rtl(false);
                    }
                    refresh_playlist_names(&mut s, &ui);
                    if s.active_source == SourceMode::Playlists {
                        refresh_playlist_cards(&mut s, &ui, "");
                    }
                    if ui.get_active_tab() == "home" {
                        refresh_home(&mut s, &ui);
                    }
                    set_status(&ui, &format!("Created '{pl_name}' and added track"), false);
                }
            });
            ui.set_picker_new_playlist_name("".into());
            ui.set_picker_playlist_index(-1);
            ui.set_picker_track_index(-1);
            ui.set_show_playlist_picker(false);
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_playlist_picker(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_picker_new_playlist_name("".into());
            ui.set_picker_playlist_index(-1);
            ui.set_picker_track_index(-1);
            ui.set_show_playlist_picker(false);
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_share_playlist(move |pidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                let Some(pl) = playlist_storage_index(&s, pidx)
                    .and_then(|i| s.storage.playlists().get(i))
                else {
                    set_status(&ui, "Select a playlist to share", true);
                    return;
                };
                let code = playlist_share::encode_playlist(pl);
                let copied = playlist_share::copy_to_clipboard(&code);
                if code.len() <= qr::MAX_QR_CHARS {
                    if let Some(qr_rgba) = qr::encode_qr_rgba(&code, 220) {
                        let img = rgba_to_slint_image(&qr_rgba.rgba, qr_rgba.width, qr_rgba.height);
                        drop(qr_rgba);
                        ui.set_share_qr_image(img);
                        ui.set_share_has_qr(true);
                        ui.set_share_qr_note("Scan with FlyPlayer".into());
                        trim_allocator();
                    } else {
                        clear_share_qr(&ui);
                        ui.set_share_qr_note("Playlist too large for QR — use Copy Code".into());
                    }
                } else {
                    clear_share_qr(&ui);
                    ui.set_share_qr_note("Playlist too large for QR — use Copy Code".into());
                }
                ui.set_share_text(code.into());
                ui.set_share_playlist_index(pidx);
                ui.set_share_is_import(false);
                ui.set_share_status(
                    if copied {
                        format!("Share code for '{}' copied to clipboard", pl.name)
                    } else {
                        format!("Share code ready for '{}' (copy manually)", pl.name)
                    }
                    .into(),
                );
                ui.set_show_share_modal(true);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_share_modal(move || {
            let Some(ui) = weak.upgrade() else { return };
            clear_share_qr(&ui);
            ui.set_share_text("".into());
            ui.set_share_status("".into());
            ui.set_share_playlist_index(-1);
            ui.set_show_share_modal(false);
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_copy_playlist_links(move |pidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                let Some(pl) = playlist_storage_index(&s, pidx)
                    .and_then(|i| s.storage.playlists().get(i))
                else {
                    ui.set_share_status("Select a playlist to export links".into());
                    return;
                };
                let links = playlist_share::encode_playlist_links(pl);
                if links.is_empty() {
                    ui.set_share_status("No online track links to copy".into());
                    return;
                }
                let count = links.lines().count();
                let copied = playlist_share::copy_to_clipboard(&links);
                ui.set_share_status(
                    if copied {
                        format!("Copied {count} track links to clipboard")
                    } else {
                        "Clipboard copy failed; use Copy for GP1: code".to_string()
                    }
                    .into(),
                );
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_copy_share_code(move |code| {
            let Some(ui) = weak.upgrade() else { return };
            let copied = playlist_share::copy_to_clipboard(code.as_str());
            ui.set_share_status(
                if copied {
                    "Copied share code to clipboard"
                } else {
                    "Clipboard copy failed; select and copy manually"
                }
                .into(),
            );
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_cancel_spotify_port(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                reset_playlist_import(&ui, &mut s.spotify_cancel);
                set_status(&ui, "Spotify import cancelled", false);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_import_playlist(move |raw| {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_spotify_porting() {
                return;
            }
            with_global_state(|rc| {
                reset_playlist_import(&ui, &mut rc.borrow_mut().spotify_cancel);
            });
            ui.set_share_text(raw.clone());
            ui.set_show_share_modal(true);
            match playlist_share::extract_from_text(raw.as_str()) {
                Ok(ExtractedPlaylist::ShareCode(decoded)) => {
                    with_global_state(|rc| {
                        let mut s = rc.borrow_mut();
                        if s.local_tracks.is_empty() {
                            let mut seen = HashSet::new();
                            let mut scanned = Vec::new();
                            for dir in s.config.all_scan_dirs() {
                                for t in local::scan_folder(&dir) {
                                    if seen.insert(t.url.clone()) {
                                        scanned.push(t);
                                    }
                                }
                            }
                            s.local_scan = None;
                            s.local_tracks = scanned;
                        }
                        let mut local_index = local::LocalIndex::from_tracks(&s.local_tracks);
                        let resolved =
                            playlist_share::resolve_decoded_playlist(decoded, &mut local_index);
                        let skipped = resolved.skipped_notices;
                        finish_playlist_import(&mut s, &ui, resolved.playlist);
                        if !skipped.is_empty() {
                            set_status(&ui, &skipped.join("\n"), false);
                        }
                    });
                }
                Ok(ExtractedPlaylist::Tracks(tracks)) => {
                    with_global_state(|rc| {
                        let mut s = rc.borrow_mut();
                        finish_playlist_import(
                            &mut s,
                            &ui,
                            Playlist {
                                id: String::new(),
                                name: "Imported Playlist".into(),
                                tracks,
                            },
                        );
                    });
                }
                Ok(ExtractedPlaylist::UrlList(urls)) => {
                    let count = urls.len();
                    ui.set_share_text("".into());
                    ui.set_share_status("".into());
                    ui.set_show_share_modal(false);
                    ui.set_is_loading(true);
                    set_status(&ui, &format!("Importing {count} links..."), false);
                    let weak_bg = weak.clone();
                    let _ = std::thread::Builder::new()
                        .name("playlist-url-list-import".into())
                        .stack_size(256 * 1024)
                        .spawn(move || {
                            let (tracks, notices) = search::resolve_track_urls(&urls);
                            let _ = slint::invoke_from_event_loop(move || {
                                let Some(ui) = weak_bg.upgrade() else { return };
                                ui.set_is_loading(false);
                                with_global_state(|rc| {
                                    let mut s = rc.borrow_mut();
                                    if tracks.is_empty() {
                                        let msg = if notices.is_empty() {
                                            "No playable links found".to_string()
                                        } else {
                                            notices.join(" | ")
                                        };
                                        set_status(&ui, &msg, true);
                                    } else {
                                        let imported = tracks.len();
                                        finish_playlist_import(
                                            &mut s,
                                            &ui,
                                            Playlist {
                                                id: String::new(),
                                                name: "Imported Links".into(),
                                                tracks,
                                            },
                                        );
                                        if !notices.is_empty() {
                                            set_status(
                                                &ui,
                                                &format!(
                                                    "Imported {imported} tracks ({} skipped)",
                                                    notices.len()
                                                ),
                                                false,
                                            );
                                        }
                                    }
                                });
                            });
                        });
                }
                Ok(ExtractedPlaylist::Url(url)) => {
                    // Spotify must never be sent to yt-dlp, even if extraction regresses.
                    if spotify_port::contains_spotify_link(&url) {
                        ui.set_share_status(spotify_port::UNSUPPORTED_SPOTIFY_MSG.into());
                        set_status(&ui, spotify_port::UNSUPPORTED_SPOTIFY_MSG, true);
                        return;
                    }
                    ui.set_share_text("".into());
                    ui.set_share_status("".into());
                    ui.set_show_share_modal(false);
                    ui.set_is_loading(true);
                    set_status(&ui, "Extracting playlist from URL...", false);
                    let cancel = Arc::new(AtomicBool::new(false));
                    with_global_state(|rc| {
                        let mut state = rc.borrow_mut();
                        if let Some(previous) = state.spotify_cancel.replace(cancel.clone()) {
                            previous.store(true, Ordering::SeqCst);
                        }
                    });
                    let weak_bg = weak.clone();
                    let _ = std::thread::Builder::new()
                        .name("playlist-url-import".into())
                        .stack_size(256 * 1024)
                        .spawn(move || {
                        let result = search::resolve_playlist_url(&url, &cancel);
                        let _ = slint::invoke_from_event_loop(move || {
                            if cancel.load(Ordering::SeqCst) { return; }
                            let Some(ui) = weak_bg.upgrade() else { return };
                            ui.set_is_loading(false);
                            with_global_state(|rc| {
                                let mut s = rc.borrow_mut();
                                match result {
                                    Ok((name, tracks)) => {
                                        finish_playlist_import(
                                            &mut s,
                                            &ui,
                                            Playlist {
                                                id: String::new(),
                                                name,
                                                tracks,
                                            },
                                        );
                                    }
                                    Err(err) => set_status(&ui, &err, true),
                                }
                            });
                        });
                    });
                }
                Ok(
                    extracted @ (ExtractedPlaylist::YouTubePlaylist(_)
                    | ExtractedPlaylist::SoundCloudSet(_)),
                ) => {
                    let (input, youtube) = match extracted {
                        ExtractedPlaylist::YouTubePlaylist(id) => (id, true),
                        ExtractedPlaylist::SoundCloudSet(url) => (url, false),
                        _ => unreachable!(),
                    };
                    let platform = if youtube {
                        "YouTube playlist"
                    } else {
                        "SoundCloud set"
                    };
                    let cancel = Arc::new(AtomicBool::new(false));
                    let mut agent_lock = None;
                    with_global_state(|rc| {
                        let mut state = rc.borrow_mut();
                        state.spotify_cancel = Some(cancel.clone());
                        agent_lock = Some(state.search.http_agent());
                    });
                    let Some(agent_lock) = agent_lock else { return };
                    ui.set_spotify_porting(true);
                    ui.set_spotify_port_progress(format!("Importing {platform}...").into());
                    let weak_progress = weak.clone();
                    let weak_done = weak.clone();
                    let done_cancel = cancel.clone();
                    let worker = move || {
                        let progress_cancel = cancel.clone();
                        let mut progress = move |found, skipped| {
                            let weak = weak_progress.clone();
                            let cancel = progress_cancel.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if cancel.load(Ordering::SeqCst) {
                                    return;
                                }
                                if let Some(ui) = weak.upgrade() {
                                    ui.set_spotify_port_progress(
                                        format!(
                                            "Importing {platform}... ({found} tracks, {skipped} skipped)"
                                        )
                                        .into(),
                                    );
                                }
                            });
                        };
                        let result = if youtube {
                            search::import_youtube_playlist(
                                &agent_lock,
                                &input,
                                &cancel,
                                Some(&mut progress),
                            )
                        } else {
                            search::import_soundcloud_set(&agent_lock, &input, &cancel, Some(&mut progress))
                        };
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = weak_done.upgrade() else {
                                return;
                            };
                            with_global_state(|rc| {
                                let mut state = rc.borrow_mut();
                                if done_cancel.load(Ordering::SeqCst)
                                    || !state
                                        .spotify_cancel
                                        .as_ref()
                                        .is_some_and(|active| Arc::ptr_eq(active, &done_cancel))
                                {
                                    return;
                                }
                                reset_playlist_import(&ui, &mut state.spotify_cancel);
                                match result {
                                    Ok(result) => {
                                        let names = state
                                            .storage
                                            .playlists()
                                            .iter()
                                            .map(|playlist| playlist.name.clone())
                                            .collect::<Vec<_>>();
                                        let name =
                                            spotify_port::unique_playlist_name(&result.title, &names);
                                        let count = result.tracks.len();
                                        if finish_playlist_import(
                                            &mut state,
                                            &ui,
                                            Playlist {
                                                id: String::new(),
                                                name,
                                                tracks: result.tracks,
                                            },
                                        ) {
                                            let message = if result.skipped_count == 0 {
                                                format!("Imported {count} tracks")
                                            } else {
                                                format!(
                                                    "Imported {count} tracks ({} unavailable skipped)",
                                                    result.skipped_count
                                                )
                                            };
                                            ui.set_share_status(message.clone().into());
                                            set_status(&ui, &message, false);
                                        }
                                    }
                                    Err(error) => {
                                        ui.set_show_share_modal(true);
                                        ui.set_share_status(error.clone().into());
                                        set_status(&ui, &error, true);
                                    }
                                }
                            });
                        });
                    };
                    let spawned = std::thread::Builder::new()
                        .name("playlist-url-import".into())
                        .stack_size(128 * 1024)
                        .spawn(worker);
                    if let Err(error) = spawned {
                        with_global_state(|rc| {
                            reset_playlist_import(&ui, &mut rc.borrow_mut().spotify_cancel)
                        });
                        ui.set_show_share_modal(true);
                        ui.set_share_status(format!("Unable to start playlist import: {error}").into());
                    }
                }
                Ok(ExtractedPlaylist::SpotifyUrl(input)) => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    with_global_state(|rc| {
                        rc.borrow_mut().spotify_cancel = Some(cancel.clone());
                    });
                    ui.set_spotify_porting(true);
                    ui.set_spotify_port_progress("Fetching from Spotify...".into());
                    ui.set_share_status("".into());

                    let weak_progress = weak.clone();
                    let weak_done = weak.clone();
                    let progress_cancel = cancel.clone();
                    let done_cancel = cancel.clone();
                    let _ = std::thread::Builder::new()
                        .name("spotify-port".into())
                        .stack_size(256 * 1024)
                        .spawn(move || {
                        let result = spotify_port::port_spotify_playlist(
                            &input,
                            cancel,
                            move |name, done, total| {
                                let weak = weak_progress.clone();
                                let progress_cancel = progress_cancel.clone();
                                let name = name.to_owned();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = weak.upgrade() {
                                        if ui.get_spotify_porting()
                                            && !progress_cancel.load(Ordering::SeqCst)
                                        {
                                            ui.set_spotify_port_progress(
                                                format!("Porting \"{name}\": {done} / {total}...")
                                                    .into(),
                                            );
                                        }
                                    }
                                });
                            },
                        );

                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = weak_done.upgrade() else { return };
                            with_global_state(|rc| {
                                let mut s = rc.borrow_mut();
                                // A cancelled worker can finish after the next import starts.
                                if !s.spotify_cancel.as_ref().is_some_and(|active| {
                                    Arc::ptr_eq(active, &done_cancel)
                                }) {
                                    return;
                                }
                                reset_playlist_import(&ui, &mut s.spotify_cancel);
                                match result {
                                    Err(err) => {
                                        ui.set_show_share_modal(true);
                                        ui.set_share_status(err.clone().into());
                                        set_status(&ui, &err, true);
                                    }
                                    Ok(res) if res.cancelled => {
                                        ui.set_show_share_modal(false);
                                        set_status(&ui, "Spotify import cancelled", false);
                                    }
                                    Ok(res) => {
                                        let existing_names = s
                                            .storage
                                            .playlists()
                                            .iter()
                                            .map(|playlist| playlist.name.clone())
                                            .collect::<Vec<_>>();
                                        let final_name = spotify_port::unique_playlist_name(
                                            &res.playlist_name,
                                            &existing_names,
                                        );
                                        let matched_count = res.tracks.len();
                                        let total = res.total;
                                        let note = if res.truncated_at_100 {
                                            "Note: Spotify's public embed caps playlists and albums at 100 tracks."
                                        } else {
                                            ""
                                        };
                                        if !finish_playlist_import(
                                            &mut s,
                                            &ui,
                                            Playlist {
                                                id: String::new(),
                                                name: final_name.clone(),
                                                tracks: res.tracks,
                                            },
                                        ) {
                                            return;
                                        }
                                        ui.set_spotify_done_summary(
                                            format!(
                                                "Ported {matched_count}/{total} songs into \"{final_name}\""
                                            )
                                            .into(),
                                        );
                                        ui.set_spotify_done_note(note.into());
                                        ui.set_spotify_failed_tracks(
                                            Rc::new(VecModel::from(
                                                res.failed
                                                    .into_iter()
                                                    .map(SharedString::from)
                                                    .collect::<Vec<_>>(),
                                            ))
                                            .into(),
                                        );
                                        ui.set_show_spotify_done_modal(true);
                                    }
                                }
                            });
                        });
                    });
                }
                Err(err) => {
                    ui.set_share_status(err.clone().into());
                    set_status(&ui, &err, true);
                }
            }
        });
    }

    // Up-Next Queue, Save to Local, Synced Lyrics, and Mini Mode
    {
        let weak = ui.as_weak();
        ui.on_queue_track(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let Some(track) = s.queue.get(i).cloned() else { return;
                };
                let title = track.title.clone();
                s.up_next.push_back(track);
                refresh_up_next_ui(&s, &ui);
                refresh_next_track(&mut s);
                set_status(&ui, &format!("Queued: {title}"), false);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_playlist_queue_track(move |pidx, tidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let (Some(pi), Ok(ti)) = (playlist_storage_index(&s, pidx), usize::try_from(tidx))
                else {
                    return;
                };
                let q = ui.get_search_query().to_string();
                let Some(track) = s.storage.playlists().get(pi).and_then(|pl| {
                    let sort_mode = s
                        .playlist_sort_modes
                        .get(&pl.id)
                        .copied()
                        .unwrap_or_default();
                    filtered_playlist_tracks(pl, &q, sort_mode).into_iter().nth(ti)
                }) else {
                    return;
                };
                let title = track.title.clone();
                s.up_next.push_back(track);
                refresh_up_next_ui(&s, &ui);
                refresh_next_track(&mut s);
                set_status(&ui, &format!("Queued: {title}"), false);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_toggle_queue_overlay(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                let open = !ui.get_show_queue_overlay();
                ui.set_show_queue_overlay(open);
                if open {
                    refresh_up_next_ui(&s, &ui);
                } else {
                    s.up_next_model.set_vec(Vec::new());
                    trim_allocator();
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_queue_overlay(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_show_queue_overlay(false);
            with_global_state(|rc| {
                rc.borrow().up_next_model.set_vec(Vec::new());
            });
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_up_next_move(move |idx, delta| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                let moved = if delta < 0 {
                    s.up_next.move_up(i)
                } else {
                    s.up_next.move_down(i)
                };
                if moved {
                    refresh_up_next_ui(&s, &ui);
                    refresh_next_track(&mut s);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_up_next_remove(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                if s.up_next.remove(i).is_some() {
                    refresh_up_next_ui(&s, &ui);
                    refresh_next_track(&mut s);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_up_next_clear(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.up_next.clear();
                refresh_up_next_ui(&s, &ui);
                refresh_next_track(&mut s);
                trim_allocator();
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_up_next_activate(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Ok(i) = usize::try_from(idx) else { return };
                if let Some(track) = s.up_next.remove(i) {
                    refresh_up_next_ui(&s, &ui);
                    play_track(&mut s, &ui, track, None);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_save_track_to_local(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                let Ok(i) = usize::try_from(idx) else { return };
                if let Some(track) = s.queue.get(i).cloned() {
                    start_save_to_local(&s, &ui, track);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_playlist_save_track_to_local(move |pidx, tidx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                let (Some(pi), Ok(ti)) = (playlist_storage_index(&s, pidx), usize::try_from(tidx))
                else {
                    return;
                };
                let q = ui.get_search_query().to_string();
                let Some(track) = s.storage.playlists().get(pi).and_then(|pl| {
                    let sort_mode = s
                        .playlist_sort_modes
                        .get(&pl.id)
                        .copied()
                        .unwrap_or_default();
                    filtered_playlist_tracks(pl, &q, sort_mode).into_iter().nth(ti)
                }) else {
                    return;
                };
                start_save_to_local(&s, &ui, track);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_save_current_to_local(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                if let Some(track) = s.current_track.clone() {
                    start_save_to_local(&s, &ui, track);
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_toggle_lyrics(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let open = !ui.get_show_lyrics_drawer();
                ui.set_show_lyrics_drawer(open);
                if open {
                    fetch_lyrics_for_current(&mut s, &ui);
                } else {
                    clear_lyrics_state(&mut s, &ui);
                    trim_allocator();
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_close_lyrics(move || {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_show_lyrics_drawer(false);
            with_global_state(|rc| {
                clear_lyrics_state(&mut rc.borrow_mut(), &ui);
            });
            trim_allocator();
        });
    }

    {
        let weak = ui.as_weak();
        let stimer = suggestion_timer.clone();
        ui.on_toggle_mini_mode(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let entering = !ui.get_mini_mode();
                if entering {
                    let scale = ui.window().scale_factor().max(1.0);
                    let phys = ui.window().size();
                    s.saved_full_size = Some(slint::LogicalSize::new(
                        phys.width as f32 / scale,
                        phys.height as f32 / scale,
                    ));
                    if ui.window().is_maximized() {
                        ui.window().set_maximized(false);
                    }
                    clear_search_suggestions(&mut s, &ui, &stimer);
                    close_artist_view(&mut s, &ui);
                    ui.set_show_queue_overlay(false);
                    s.up_next_model.set_vec(Vec::new());
                    ui.set_show_lyrics_drawer(false);
                    clear_lyrics_state(&mut s, &ui);
                    clear_share_qr(&ui);
                    ui.set_show_share_modal(false);
                    if ui.get_active_tab() == "home" {
                        clear_home_models(&mut s, &ui);
                    }
                    if !ui.get_show_settings_modal() {
                        clear_settings_fonts(&mut s, &ui);
                    }
                    if !ui.get_show_stats_modal() {
                        s.stats_tracks_model.set_vec(Vec::new());
                        s.stats_artists_model.set_vec(Vec::new());
                    }
                    if !ui.get_show_tag_editor_modal() {
                        ui.set_tag_editor_cover_image(Image::default());
                    }
                    ui.set_mini_mode(true);
                    ui.window().set_size(slint::LogicalSize::new(400.0, 92.0));
                    trim_allocator();
                } else {
                    ui.set_mini_mode(false);
                    if ui.get_active_tab() == "home" {
                        refresh_home(&mut s, &ui);
                    }
                    let target = s
                        .saved_full_size
                        .take()
                        .unwrap_or_else(|| slint::LogicalSize::new(1020.0, 660.0));
                    ui.window().set_size(target);
                    trim_allocator();
                }
            });
        });
    }

    // Settings modal actions
    {
        let weak = ui.as_weak();
        ui.on_check_updates(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_updater_checking() {
                return;
            }
            ui.set_updater_checking(true);
            ui.set_updater_has_update(false);
            ui.set_updater_status_text("Checking...".into());
            with_global_state(|rc| rc.borrow_mut().latest_release_url = None);
            let weak = weak.clone();
            let _ = std::thread::Builder::new()
                .name("update-check".into())
                .stack_size(256 * 1024)
                .spawn(move || {
                let result = updater::check_latest();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else { return };
                    ui.set_updater_checking(false);
                    with_global_state(|rc| {
                        let mut s = rc.borrow_mut();
                        match result {
                            updater::UpdateCheckResult::UpToDate { current } => {
                                ui.set_updater_status_text(format!("v{current} is up to date.").into());
                            }
                            updater::UpdateCheckResult::Available {
                                current,
                                latest,
                                release_url,
                            } => {
                                s.latest_release_url = Some(release_url);
                                ui.set_updater_has_update(true);
                                ui.set_updater_status_text(
                                    format!("v{current} → {latest} available.").into(),
                                );
                            }
                            updater::UpdateCheckResult::Error(err) => {
                                ui.set_updater_status_text(err.into());
                            }
                        }
                    });
                });
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_apply_update(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_updater_checking() || !ui.get_updater_has_update() {
                return;
            }
            #[cfg(windows)]
            {
                use std::io::Write;
                ui.set_updater_checking(true);
                ui.set_updater_status_text("Downloading and checking update...".into());
                let weak = weak.clone();
                if let Err(err) = std::thread::Builder::new()
                    .name("update-stage".into())
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        let result = updater::stage_windows_update();
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(ui) = weak.upgrade() else { return };
                            // Dropping the pipe without approval cancels the staged update.
                            match result.and_then(|mut input| {
                                input.write_all(b"APPLY\n").map_err(|err| err.to_string())
                            }) {
                                Ok(()) => with_global_state(|rc| perform_graceful_shutdown(&mut rc.borrow_mut(), &ui)),
                                Err(err) => {
                                    ui.set_updater_checking(false);
                                    ui.set_updater_status_text(err.into());
                                }
                            }
                        });
                    })
                {
                    ui.set_updater_checking(false);
                    ui.set_updater_status_text(format!("Cannot start updater: {err}").into());
                }
            }
            #[cfg(not(windows))]
            with_global_state(|rc| {
                if let Some(url) = rc.borrow().latest_release_url.as_deref() {
                    ui.set_updater_status_text(updater::open_linux_update_hint(url).into());
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_open_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            // The grain slider previews directly through Theme before settings are saved.
            ensure_frosted_grain_image(&ui);
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let os_autostart = autostart::is_enabled();
                refresh_offline_summary(&s, &ui);
                s.config.launch_on_startup = os_autostart;
                s.settings_draft_folders = s.config.local_folders.clone();
                sync_settings_folders_model(&s.settings_local_folders_model, &s.settings_draft_folders);
                sync_settings_to_ui(&ui, &s.config);
                s.available_fonts = fonts::list_system_fonts();
                ui.set_cfg_font_list(list_model(s.available_fonts.iter().map(|f| f.as_str().into())));
                ui.set_cfg_discord_rpc_status(s.discord_rpc.state() as i32);
                ui.set_show_settings_modal(true);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_cfg_font_filter_changed(move |q| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let filtered = fonts::filter_fonts(&rc.borrow().available_fonts, &q);
                ui.set_cfg_font_filter(q);
                ui.set_cfg_font_list(list_model(filtered.into_iter().map(SharedString::from)));
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cfg_select_font(move |font| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_cfg_font_family(font.clone());
            ui.global::<Theme>().set_font_family(font);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cfg_select_font_scale(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let scale = FontScale::from_index(idx);
            ui.set_cfg_font_scale(scale as i32);
            ui.global::<Theme>().set_font_scale(scale.factor());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cfg_select_ui_density(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let density = UiDensity::from_index(idx);
            ui.set_cfg_ui_density(density as i32);
            ui.global::<Theme>().set_compact_density(density.is_compact());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cfg_select_start_on_home(move |val| {
            if let Some(ui) = weak.upgrade() {
                ui.set_cfg_start_on_home(val);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cfg_toggle_launch_on_startup(move |val| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let prev = s.config.launch_on_startup;
                match autostart::set_enabled(val) {
                    Ok(()) => {
                        s.config.launch_on_startup = val;
                        let path = s.watcher.path.clone();
                        match s.config.save(&path) {
                            Ok(()) => {
                                s.watcher.mark_synced();
                                ui.set_cfg_launch_on_startup(val);
                                set_status(
                                    &ui,
                                    if val {
                                        "Launch on startup enabled"
                                    } else {
                                        "Launch on startup disabled"
                                    },
                                    false,
                                );
                            }
                            Err(err) => {
                                let _ = autostart::set_enabled(prev);
                                s.config.launch_on_startup = prev;
                                ui.set_cfg_launch_on_startup(prev);
                                set_status(
                                    &ui,
                                    &format!("Failed to save startup setting: {err}"),
                                    true,
                                );
                            }
                        }
                    }
                    Err(err) => {
                        ui.set_cfg_launch_on_startup(prev);
                        set_status(
                            &ui,
                            &format!("Failed to update startup setting: {err}"),
                            true,
                        );
                    }
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_cfg_apply_theme_preset(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            let Some(preset) = GLASS_THEME_PRESETS.get(idx as usize) else { return;
            };
            ui.set_cfg_bg_hex(preset.bg_hex.into());
            ui.set_cfg_card_hex(preset.card_hex.into());
            ui.set_cfg_border_hex(preset.border_hex.into());
            ui.set_cfg_accent_hex(preset.accent_hex.into());
            ui.invoke_preview_settings();
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_settings_add_local_folder(move || {
            let Some(ui) = weak.upgrade() else { return };
            let start = with_global_state_return_dir();
            if let Some(dir) = local::pick_folder_dialog(&start) {
                let dir_str = dir.to_string_lossy().to_string();
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    if !s.settings_draft_folders.iter().any(|f| f == &dir_str) {
                        s.settings_draft_folders.push(dir_str);
                        sync_settings_folders_model(
                            &s.settings_local_folders_model,
                            &s.settings_draft_folders,
                        );
                    }
                });
            }
            let _ = ui;
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_settings_remove_local_folder(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                if let Ok(i) = usize::try_from(idx) {
                    if i < s.settings_draft_folders.len() {
                        s.settings_draft_folders.remove(i);
                        sync_settings_folders_model(
                            &s.settings_local_folders_model,
                            &s.settings_draft_folders,
                        );
                    }
                }
            });
            let _ = ui;
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_cfg_toggle_minimize_to_tray(move |enabled| {
            if let Some(ui) = weak.upgrade() {
                with_global_state(|rc| set_tray_enabled(&mut rc.borrow_mut(), &ui, enabled));
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_preview_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let preview = read_settings_from_ui(&ui, &s.config);
                s.auto_sleep_preview = Some(preview.auto_sleep);
                set_tray_enabled(&mut s, &ui, preview.minimize_to_tray);
                sync_settings_previews(&ui, &preview);
                let ambient = current_ambient_rgb(&s);
                apply_theme(&ui, &preview, ambient, &mut s.loaded_wallpaper_path);
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_browse_wallpaper(move || {
            let Some(ui) = weak.upgrade() else { return };
            let current_path = ui.get_cfg_wallpaper_path().to_string();
            let start_dir = std::path::Path::new(current_path.trim())
                .parent()
                .filter(|p| p.is_dir())
                .map(std::path::Path::to_path_buf)
                .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from))
                .unwrap_or_else(|| std::path::PathBuf::from("."));
            if let Some(chosen) = local::pick_image_dialog(&start_dir) {
                ui.set_cfg_wallpaper_path(chosen.to_string_lossy().as_ref().into());
                ui.set_cfg_bg_mode(BackgroundMode::Wallpaper as i32);
                with_global_state(|rc| {
                    let mut s = rc.borrow_mut();
                    let preview = read_settings_from_ui(&ui, &s.config);
                    sync_settings_previews(&ui, &preview);
                    let ambient = current_ambient_rgb(&s);
                    apply_theme(&ui, &preview, ambient, &mut s.loaded_wallpaper_path);
                });
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_save_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let mut new_cfg = read_settings_from_ui(&ui, &s.config);
                new_cfg.local_folders = s.settings_draft_folders.clone();
                new_cfg.clamp();
                let autostart_changed = s.config.launch_on_startup != new_cfg.launch_on_startup;
                if autostart_changed {
                    if let Err(err) = autostart::set_enabled(new_cfg.launch_on_startup) {
                        new_cfg.launch_on_startup = s.config.launch_on_startup;
                        ui.set_cfg_launch_on_startup(s.config.launch_on_startup);
                        set_status(&ui, &format!("Failed to update startup setting: {err}"), true);
                        return;
                    }
                }
                let folders_changed = s.config.all_scan_dirs() != new_cfg.all_scan_dirs();
                let restart_rpc = s.config.discord_rpc != new_cfg.discord_rpc
                    || s.config.discord_client_id != new_cfg.discord_client_id;
                let path = s.watcher.path.clone();
                match new_cfg.save(&path) {
                    Ok(()) => {
                        s.watcher.mark_synced();
                        s.config = new_cfg;
                        if folders_changed {
                            spawn_local_scan(&mut s, weak.clone());
                        }
                        if restart_rpc {
                            s.discord_rpc = discord_rpc::DiscordRpc::from_config(&s.config);
                        }
                        push_discord_rpc(&s);
                        clear_settings_fonts(&mut s, &ui);
                        apply_saved_settings(&mut s, &ui);
                        ui.set_show_settings_modal(false);
                        trim_allocator();
                        set_status(&ui, "Settings saved", false);
                    }
                    Err(err) => {
                        if autostart_changed {
                            let _ = autostart::set_enabled(s.config.launch_on_startup);
                        }
                        set_status(&ui, &format!("Failed to save settings: {err}"), true);
                    }
                }
            });
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_cancel_settings(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.auto_sleep_preview = None;
                let enabled = s.config.minimize_to_tray;
                set_tray_enabled(&mut s, &ui, enabled);
                clear_settings_fonts(&mut s, &ui);
                let ambient = current_ambient_rgb(&s);
                let s = &mut *s;
                cancel_settings(&ui, &s.config, ambient, &mut s.loaded_wallpaper_path);
            });
        });
    }

    // Reload external edits on focus, with no background polling or idle wakeups.
    let weak_ui = ui.as_weak();
    ui.window().on_winit_window_event(move |_, event| {
        use slint::winit_030::{winit::event::WindowEvent, EventResult};
        if !matches!(event, WindowEvent::Focused(true)) {
            return EventResult::Propagate;
        }
        let Some(ui) = weak_ui.upgrade() else {
            return EventResult::Propagate;
        };
        if ui.get_show_settings_modal() {
            return EventResult::Propagate;
        }
        with_global_state(|rc| {
            let mut s = rc.borrow_mut();
            let new_cfg = match s.watcher.poll_changed() {
                Ok(config) => config,
                Err(error) => {
                    persistence_error(&ui, &format!("Cannot reload config.config: {error}"));
                    return;
                }
            };
            if let Some(new_cfg) = new_cfg {
                if s.config.launch_on_startup != new_cfg.launch_on_startup {
                    let _ = autostart::set_enabled(new_cfg.launch_on_startup);
                }
                let restart_rpc = s.config.discord_rpc != new_cfg.discord_rpc
                    || s.config.discord_client_id != new_cfg.discord_client_id;
                let folders_changed = s.config.all_scan_dirs() != new_cfg.all_scan_dirs();
                s.config = new_cfg;
                if folders_changed {
                    spawn_local_scan(&mut s, ui.as_weak());
                }
                if restart_rpc {
                    s.discord_rpc = discord_rpc::DiscordRpc::from_config(&s.config);
                }
                push_discord_rpc(&s);
                apply_saved_settings(&mut s, &ui);
            }
        });
        EventResult::Propagate
    });

    {
        let weak = ui.as_weak();
        ui.on_open_eq_modal(move || {
            if let Some(ui) = weak.upgrade() {
                with_global_state(|rc| sync_eq_ui(&ui, &rc.borrow().config));
                ui.set_show_eq_modal(true);
            }
        });
        let weak = ui.as_weak();
        ui.on_close_eq_modal(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_eq_modal(false);
            }
            types::trim_allocator();
        });
        let weak = ui.as_weak();
        ui.on_eq_toggle_enabled(move |enabled| {
            if let Some(ui) = weak.upgrade() {
                edit_eq(&ui, |config| config.eq_enabled = enabled);
            }
        });
        let weak = ui.as_weak();
        ui.on_eq_select_preset(move |name| {
            if let Some(ui) = weak.upgrade() {
                edit_eq(&ui, |config| {
                    let preset = eq::EqPreset::from_name(&name);
                    config.eq_enabled = true;
                    config.eq_preset = preset.name().into();
                    config.eq_bands = preset.bands();
                });
            }
        });
        let weak = ui.as_weak();
        ui.on_eq_band_changed(move |band, gain| {
            if let Some(ui) = weak.upgrade() {
                edit_eq(&ui, |config| {
                    if let Some(value) = config.eq_bands.get_mut(band as usize) {
                        *value = eq::clamp_db(gain);
                        config.eq_enabled = true;
                        config.eq_preset = eq::EqPreset::Custom.name().into();
                    }
                });
            }
        });
        let weak = ui.as_weak();
        ui.on_eq_toggle_bass_boost(move |enabled| {
            if let Some(ui) = weak.upgrade() {
                edit_eq(&ui, |config| {
                    config.eq_bass_boost = enabled;
                    config.eq_enabled |= enabled;
                });
            }
        });
        let weak = ui.as_weak();
        ui.on_eq_bass_boost_changed(move |amount| {
            if let Some(ui) = weak.upgrade() {
                edit_eq(&ui, |config| {
                    config.eq_bass_boost_amount = amount.round() as i32;
                    if config.eq_bass_boost_amount > 0 {
                        config.eq_enabled = true;
                        config.eq_bass_boost = true;
                    }
                });
            }
        });
        let weak = ui.as_weak();
        ui.on_eq_reset(move || {
            if let Some(ui) = weak.upgrade() {
                edit_eq(&ui, |config| {
                    config.eq_enabled = false;
                    config.eq_preset = "Flat".into();
                    config.eq_bands = [0.0; 5];
                    config.eq_bass_boost = false;
                    config.eq_bass_boost_amount = 0;
                });
            }
        });
    }

    // Listening Stats (Mini-Wrapped) modal
    {
        let weak = ui.as_weak();
        ui.on_open_stats_modal(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                if ui.get_show_stats_modal() {
                    clear_stats_modal(&s, &ui);
                } else {
                    populate_stats_modal(&s, &ui);
                    ui.set_stats_confirm_reset(false);
                    ui.set_show_stats_modal(true);
                }
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_stats_modal(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                clear_stats_modal(&rc.borrow(), &ui);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_reset_stats(move || {
            let Some(ui) = weak.upgrade() else { return };
            if !ui.get_stats_confirm_reset() {
                ui.set_stats_confirm_reset(true);
                return;
            }
            if let Err(err) = stats::reset_stats(&stats::default_stats_path()) {
                set_status(&ui, &format!("Failed to reset stats: {err}"), true);
            }
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                populate_stats_modal(&s, &ui);
                if ui.get_active_tab() == "home" {
                    refresh_home(&mut s, &ui);
                }
            });
            ui.set_stats_confirm_reset(false);
            trim_allocator();
        });
    }

    // Local Metadata & Cover Art Editor modal
    {
        let weak = ui.as_weak();
        ui.on_open_tag_editor(move |idx| {
            let Some(ui) = weak.upgrade() else { return };
            if idx < 0 {
                return;
            }
            let mut track = None;
            with_global_state(|rc| {
                track = rc.borrow().queue.get(idx as usize).cloned();
            });
            let Some(track) = track else { return };
            if !track.source.eq_ignore_ascii_case("Local") {
                return;
            }
            let path = PathBuf::from(&track.url);
            if let Err(error) = local_tag_write::check_edit_support(&path, None) {
                set_status(&ui, &error, true);
                return;
            }
            let tags = local_tag_write::read_editable_tags(&path);
            let title = if tags.title.trim().is_empty() {
                track.title.clone()
            } else {
                tags.title
            };
            let artist = if tags.artist.trim().is_empty() {
                track.artist.clone()
            } else {
                tags.artist
            };
            let preview = if tags.has_cover {
                local_tags::extract_cover_bytes(&path)
                    .and_then(|bytes| decode_tag_editor_preview(&bytes))
            } else {
                None
            };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.tag_editor_path = Some(path.clone());
                s.tag_editor_cover_path = None;
            });
            ui.set_tag_editor_path(track.url.into());
            ui.set_tag_editor_title(title.into());
            ui.set_tag_editor_artist(artist.into());
            ui.set_tag_editor_album(tags.album.into());
            ui.set_tag_editor_cover_path("".into());
            ui.set_tag_editor_saving(false);
            ui.set_tag_editor_status("".into());
            if let Some(img) = preview {
                ui.set_tag_editor_cover_image(img);
                ui.set_tag_editor_has_cover(true);
            } else {
                ui.set_tag_editor_cover_image(Image::default());
                ui.set_tag_editor_has_cover(false);
            }
            ui.set_show_tag_editor_modal(true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_tag_editor_choose_cover(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_tag_editor_saving() {
                return;
            }
            let mut start_dir_opt = None;
            with_global_state(|rc| {
                start_dir_opt = rc
                    .borrow()
                    .tag_editor_path
                    .as_deref()
                    .and_then(|p| p.parent())
                    .filter(|p| p.is_dir())
                    .map(Path::to_path_buf);
            });
            let start_dir = start_dir_opt
                .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("."));
            let Some(chosen) = local::pick_image_dialog(&start_dir) else {
                return;
            };
            let preview = std::fs::read(&chosen)
                .ok()
                .and_then(|bytes| decode_tag_editor_preview(&bytes));
            let Some(img) = preview else {
                ui.set_tag_editor_status("Selected file is not a valid image.".into());
                return;
            };
            with_global_state(|rc| {
                rc.borrow_mut().tag_editor_cover_path = Some(chosen.clone());
            });
            ui.set_tag_editor_cover_image(img);
            ui.set_tag_editor_has_cover(true);
            ui.set_tag_editor_cover_path(chosen.to_string_lossy().as_ref().into());
            ui.set_tag_editor_status("".into());
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_tag_editor(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_tag_editor_saving() {
                return;
            }
            ui.set_show_tag_editor_modal(false);
            ui.set_tag_editor_saving(false);
            ui.set_tag_editor_cover_image(Image::default());
            ui.set_tag_editor_has_cover(false);
            ui.set_tag_editor_cover_path("".into());
            ui.set_tag_editor_status("".into());
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.tag_editor_path = None;
                s.tag_editor_cover_path = None;
            });
            trim_allocator();
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_save_tag_editor(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.get_tag_editor_saving() {
                return;
            }
            let title = ui.get_tag_editor_title().to_string();
            let artist = ui.get_tag_editor_artist().to_string();
            let album = ui.get_tag_editor_album().to_string();
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let Some(path) = s.tag_editor_path.clone() else {
                    ui.set_tag_editor_status("No local track selected.".into());
                    return;
                };
                let cover = s.tag_editor_cover_path.clone();
                let target = path.to_string_lossy().into_owned();
                ui.set_tag_editor_saving(true);
                ui.set_tag_editor_status("".into());
                let started = run_local_mutation(
                    &mut s,
                    &ui,
                    &target,
                    move || {
                        local_tag_write::write_local_metadata(
                            &path,
                            &title,
                            &artist,
                            &album,
                            cover.as_deref(),
                        )?;
                        Ok(local::track_from_local_path(&path))
                    },
                    |s, ui, result| {
                        ui.set_tag_editor_saving(false);
                        let refreshed = match result {
                            Ok(track) => track,
                            Err(e) => {
                                ui.set_tag_editor_status(e.into());
                                return;
                            }
                        };
                        let target = &refreshed.url;
                        let art_url = format!("local-art://{target}");
                        s.art.invalidate(&art_url);
                        s.art_cache.remove(&art_url);
                        apply_refreshed_local_metadata(s, ui, target, &refreshed);
                        let saved = s.storage.update_local_track_metadata(
                            target,
                            &refreshed.title,
                            &refreshed.artist,
                            &refreshed.art_url,
                        );
                        let q = ui.get_search_query().to_string();
                        refresh_view_for_source(s, ui, &q);
                        if !refreshed.art_url.is_empty() {
                            s.art.request(&refreshed.art_url);
                        }
                        s.tag_editor_path = None;
                        s.tag_editor_cover_path = None;
                        ui.set_show_tag_editor_modal(false);
                        ui.set_tag_editor_cover_image(Image::default());
                        ui.set_tag_editor_has_cover(false);
                        ui.set_tag_editor_cover_path("".into());
                        ui.set_tag_editor_status("".into());
                        match saved {
                            Ok(_) => set_status(ui, "Metadata saved.", false),
                            Err(e) => set_status(
                                ui,
                                &format!("Metadata saved. Could not update library: {e}"),
                                true,
                            ),
                        }
                        trim_allocator();
                    },
                );
                if let Err(e) = started {
                    ui.set_tag_editor_saving(false);
                    ui.set_tag_editor_status(e.into());
                }
            });
        });
    }

    // Jam session modal callbacks
    {
        let weak = ui.as_weak();
        ui.on_open_jam_modal(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let s = rc.borrow();
                ui.set_jam_role(jam_role_to_i32(s.jam.role()));
                ui.set_jam_room_code(s.jam.room_code().unwrap_or_default().into());
            });
            ui.set_show_jam_modal(true);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_jam_modal(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_jam_modal(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_jam_host(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                let relay = jam::normalize_relay_url(&s.config.jam_relay_url);
                let handler = make_jam_event_handler(weak.clone());
                let code = s.jam.host(&relay, handler);
                ui.set_jam_role(jam_role_to_i32(jam::JamRole::Host));
                ui.set_jam_room_code(code.as_str().into());
                ui.set_jam_status_text("Hosting".into());
                ui.set_jam_status_is_error(false);
                publish_jam_state(&s);
                set_status(&ui, &format!("Hosting Jam {code}"), false);
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_jam_join(move |input| {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                start_jam_join(&mut s, &ui, input.as_str());
            });
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_jam_leave(move || {
            let Some(ui) = weak.upgrade() else { return };
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.jam.leave();
                s.jam_pending_seek = None;
            });
            ui.set_jam_role(0);
            ui.set_jam_room_code(SharedString::default());
            ui.set_jam_status_text("Not connected".into());
            ui.set_jam_status_is_error(false);
            set_status(&ui, "Left Jam session", false);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_jam_copy_code(move || {
            let Some(ui) = weak.upgrade() else { return };
            let code = ui.get_jam_room_code().to_string();
            if code.is_empty() {
                return;
            }
            let copied = playlist_share::copy_to_clipboard(&code);
            let msg = if copied {
                "Room code copied"
            } else {
                "Clipboard unavailable"
            };
            ui.set_jam_status_text(msg.into());
            ui.set_jam_status_is_error(!copied);
            set_status(&ui, msg, !copied);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_jam_copy_invite(move || {
            let Some(ui) = weak.upgrade() else { return };
            let code = ui.get_jam_room_code().to_string();
            if code.is_empty() {
                return;
            }
            let link = jam::jam_invite_link(&code);
            let copied = playlist_share::copy_to_clipboard(&link);
            let msg = if copied {
                "Invite link copied"
            } else {
                "Clipboard unavailable"
            };
            ui.set_jam_status_text(msg.into());
            ui.set_jam_status_is_error(!copied);
            set_status(&ui, msg, !copied);
        });
    }

    // Sleep timer popover callbacks (0.00% idle CPU when Off or waiting)
    {
        let weak = ui.as_weak();
        ui.on_toggle_sleep_popover(move || {
            let Some(ui) = weak.upgrade() else { return };
            let open = !ui.get_show_sleep_popover();
            if open {
                with_global_state(|rc| {
                    let s = rc.borrow();
                    ui.set_sleep_remaining_text(
                        format_sleep_remaining(s.sleep_deadline, s.sleep_mode).into(),
                    );
                });
            }
            ui.set_show_sleep_popover(open);
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_close_sleep_popover(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_show_sleep_popover(false);
            }
        });
    }
    {
        let weak = ui.as_weak();
        let stimer = sleep_timer.clone();
        let ftimer = sleep_fade_timer.clone();
        ui.on_set_sleep_mode(move |mode_idx| {
            let Some(ui) = weak.upgrade() else { return };
            stimer.stop();
            ftimer.stop();
            let mode = SleepMode::from_index(mode_idx);
            with_global_state(|rc| {
                let mut s = rc.borrow_mut();
                s.sleep_gen = s.sleep_gen.wrapping_add(1);
                let expected_sleep_gen = s.sleep_gen;
                restore_sleep_fade_volume(&mut s, &ui);
                s.sleep_mode = mode;
                if mode == SleepMode::EndOfTrack {
                    s.audio.cancel_gapless();
                }
                if let Some(total_secs) = mode.duration_secs() {
                    let deadline = std::time::Instant::now() + Duration::from_secs(total_secs);
                    s.sleep_deadline = Some(deadline);
                    let wait_secs = total_secs.saturating_sub(SLEEP_FADE_SECS);
                    let weak_fade = weak.clone();
                    let ftimer_arm = ftimer.clone();
                    stimer.start(
                        TimerMode::SingleShot,
                        Duration::from_secs(wait_secs),
                        move || {
                            let Some(ui) = weak_fade.upgrade() else { return };
                            with_global_state(|rc| {
                                let mut s = rc.borrow_mut();
                                if s.sleep_gen != expected_sleep_gen
                                    || s.sleep_mode.duration_secs().is_none()
                                {
                                    return;
                                }
                                let pre_vol = s.audio.volume;
                                s.sleep_pre_fade_vol = Some(pre_vol);
                                s.sleep_fade_active = true;
                                s.sleep_fade_step = 0;
                                let weak_step = ui.as_weak();
                                let ftimer_stop = ftimer_arm.clone();
                                ftimer_arm.start(
                                    TimerMode::Repeated,
                                    Duration::from_millis(SLEEP_FADE_STEP_MS),
                                    move || {
                                        let Some(ui) = weak_step.upgrade() else {
                                            ftimer_stop.stop();
                                            return;
                                        };
                                        let mut done = false;
                                        with_global_state(|rc| {
                                            let mut s = rc.borrow_mut();
                                            if !s.sleep_fade_active {
                                                done = true;
                                                return;
                                            }
                                            let pre = s.sleep_pre_fade_vol.unwrap_or(s.audio.volume);
                                            s.sleep_fade_step = s.sleep_fade_step.saturating_add(1);
                                            if s.sleep_fade_step < SLEEP_FADE_STEPS {
                                                let remain = (SLEEP_FADE_STEPS - s.sleep_fade_step) as i32;
                                                let vol = (pre * remain) / (SLEEP_FADE_STEPS as i32);
                                                s.audio.set_volume(vol);
                                            } else {
                                                done = true;
                                                s.radio_gen = s.radio_gen.wrapping_add(1);
                                                if s.current_track.is_some()
                                                    && (s.audio.is_playing || s.audio.autoplay_on_load)
                                                {
                                                    s.audio.set_paused(true);
                                                    ui.set_is_playing(false);
                                                    save_current_session(&s);
                                                    sync_external_media_state(&s);
                                                    publish_jam_state(&s);
                                                }
                                                restore_sleep_fade_volume(&mut s, &ui);
                                                s.sleep_mode = SleepMode::Off;
                                                s.sleep_deadline = None;
                                                ui.set_sleep_mode(0);
                                                ui.set_sleep_remaining_text(SharedString::default());
                                                set_status(&ui, "Sleep timer paused playback", false);
                                            }
                                        });
                                        if done {
                                            ftimer_stop.stop();
                                        }
                                    },
                                );
                            });
                        },
                    );
                } else {
                    s.sleep_deadline = None;
                }
                ui.set_sleep_mode(mode.as_i32());
                ui.set_sleep_remaining_text(
                    format_sleep_remaining(s.sleep_deadline, mode).into(),
                );
            });
            ui.set_show_sleep_popover(false);
        });
    }

    let startup_trim_timer = Rc::new(Timer::default());
    startup_trim_timer.start(TimerMode::SingleShot, Duration::from_millis(400), || {
        trim_allocator();
    });

    let run_result = slint::run_event_loop_until_quit();
    with_global_state(|rc| perform_graceful_shutdown(&mut rc.borrow_mut(), &ui));
    run_result.expect("Slint event loop exited with error");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn auto_sleep_suppression_and_generation_cancellation() {
        for enabled in [false, true] {
            for playing in [false, true] {
                for buffering in [false, true] {
                    for jam in [false, true] {
                        for sleeping in [false, true] {
                            assert_eq!(
                                should_arm_auto_sleep(enabled, playing, buffering, jam, sleeping),
                                enabled && !playing && !buffering && !jam && !sleeping
                            );
                        }
                    }
                }
            }
        }
        let generation = 5_u64;
        let mut current_generation = generation;
        assert!(
            current_generation == generation
                && should_arm_auto_sleep(true, false, false, false, false)
        );
        current_generation = current_generation.wrapping_add(1);
        assert!(
            !(current_generation == generation
                && should_arm_auto_sleep(true, false, false, false, false))
        );
    }

    fn init_test_platform() -> Rc<Cell<Duration>> {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

        struct TestPlatform(Rc<Cell<Duration>>);
        impl slint::platform::Platform for TestPlatform {
            fn create_window_adapter(
                &self,
            ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }

            fn duration_since_start(&self) -> Duration {
                self.0.get()
            }
        }
        let clock = Rc::new(Cell::new(Duration::ZERO));
        slint::platform::set_platform(Box::new(TestPlatform(clock.clone()))).unwrap();
        clock
    }

    #[test]
    fn play_and_toggle_retry_an_unloaded_selection_only() {
        use remote::MediaCommand::{Pause, Play, Stop, Toggle};
        let mut audio = AudioEngine::new(|| {}).unwrap();
        let selected = Track { url: "song.mp3".into(), ..Default::default() };
        for cmd in [Play, Toggle] {
            assert_eq!(track_to_reload(&cmd, &audio, Some(&selected)).unwrap().url, selected.url);
            assert!(track_to_reload(&cmd, &audio, None).is_none());
        }
        for cmd in [Pause, Stop] {
            assert!(track_to_reload(&cmd, &audio, Some(&selected)).is_none());
        }
        audio.current_url = selected.url.clone();
        audio.set_paused(true);
        assert!(track_to_reload(&Play, &audio, Some(&selected)).is_none());
    }

    #[test]
    fn pending_radio_cannot_restart_after_idle_sleep_expiry_or_new_play() {
        let mut audio = AudioEngine::new(|| {}).unwrap();
        assert!(radio_intent_unchanged(&audio, 1, 1, None));
        assert!(audio.enter_light_sleep());
        assert!(!radio_intent_unchanged(&audio, 1, 1, None));
        audio.wake_from_light_sleep(false, None);
        assert!(!radio_intent_unchanged(&audio, 1, 1, Some(std::time::Instant::now())));
        assert!(!radio_intent_unchanged(&audio, 2, 1, None));
        audio.autoplay_on_load = true;
        assert!(!radio_intent_unchanged(&audio, 1, 1, None));
    }

    #[test]
    fn up_next_prewarm_uses_last_main_index_and_shuffle_order() {
        let current = effective_queue_index(None, Some(1), 3);
        assert_eq!(current, Some(1));
        assert_eq!(effective_queue_index(Some(0), Some(1), 3), Some(0));
        assert_eq!(effective_queue_index(Some(3), Some(1), 3), None);
        assert_eq!(effective_queue_index(None, Some(3), 3), None);
        let queue = ["a", "b", "c"].map(|id| Track {
            id: id.into(),
            url: format!("https://example.test/{id}"),
            ..Default::default()
        });
        let shuffle = ShuffleState {
            enabled: true,
            order: vec![1, 0, 2],
            pos: 0,
        };
        let cache = cache::TrackCache::new_in_dir(Default::default());
        let pick = |up: &[Track], mode| {
            cache::select_next_prewarm_track(up, &queue, &shuffle, mode, current, &cache)
                .map(|track| track.id.clone())
        };
        assert_eq!(pick(&[], RepeatMode::All).as_deref(), Some("a"));
        assert_eq!(pick(&queue[2..], RepeatMode::Off).as_deref(), Some("c"));
        assert_eq!(pick(&queue[2..], RepeatMode::One), None);
    }

    #[test]
    fn frosted_grain_is_a_nonempty_normalized_base_texture() {
        let image = generate_frosted_grain_image();
        assert_eq!((image.size().width, image.size().height), (128, 128));
        let pixels = image.to_rgba8().expect("grain must be an RGBA image");
        assert_eq!((pixels.width(), pixels.height()), (128, 128));
        assert_eq!(pixels.as_slice().len(), 128 * 128);
        assert_eq!(pixels.as_slice().iter().map(|p| p.a).min(), Some(0));
        assert_eq!(pixels.as_slice().iter().map(|p| p.a).max(), Some(255));
        assert!(pixels
            .as_slice()
            .iter()
            .all(|p| p.r == p.g && p.g == p.b && matches!(p.r, 180 | 255)));
        assert!(pixels.as_slice().iter().any(|p| p.a > 0));
    }

    #[test]
    fn minimize_to_tray_round_trips_settings_ui_without_enabling_itself() {
        let _clock = init_test_platform();
        let ui = AppWindow::new().unwrap();
        let base = AppConfig::default();
        assert!(!ui.get_cfg_minimize_to_tray());
        sync_settings_to_ui(&ui, &base);
        assert!(!read_settings_from_ui(&ui, &base).minimize_to_tray);
        let enabled = AppConfig { minimize_to_tray: true, ..base.clone() };
        sync_settings_to_ui(&ui, &enabled);
        assert!(read_settings_from_ui(&ui, &base).minimize_to_tray);
        cancel_settings(&ui, &base, None, &mut String::new());
        assert!(!ui.get_cfg_minimize_to_tray());
        assert!(!read_settings_from_ui(&ui, &enabled).minimize_to_tray);
    }

    #[test]
    fn launch_on_startup_defaults_false_and_round_trips_ui() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        assert!(!ui.get_cfg_launch_on_startup());

        let base = AppConfig::default();
        assert!(!base.launch_on_startup);
        sync_settings_to_ui(&ui, &base);
        assert!(!ui.get_cfg_launch_on_startup());
        assert!(!read_settings_from_ui(&ui, &base).launch_on_startup);

        let enabled = AppConfig {
            launch_on_startup: true,
            ..base.clone()
        };
        sync_settings_to_ui(&ui, &enabled);
        assert!(ui.get_cfg_launch_on_startup());
        assert!(read_settings_from_ui(&ui, &base).launch_on_startup);

        ui.set_cfg_launch_on_startup(false);
        assert!(!read_settings_from_ui(&ui, &enabled).launch_on_startup);
    }

    #[test]
    fn welcome_name_preview_and_cancel_restore_saved_greeting() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        let saved = AppConfig {
            display_name: "Ada".into(),
            ..AppConfig::default()
        };
        sync_settings_to_ui(&ui, &saved);
        ui.set_show_settings_modal(true);
        ui.set_cfg_display_name("  Sam  ".into());
        let draft = read_settings_from_ui(&ui, &saved);
        sync_settings_previews(&ui, &draft);
        assert_eq!(draft.display_name, "Sam");
        assert!(ui.get_home_greeting().ends_with(", Sam"));

        ui.set_cfg_display_name("".into());
        let auto = read_settings_from_ui(&ui, &saved);
        sync_settings_previews(&ui, &auto);
        assert!(auto.display_name.is_empty());
        assert_eq!(
            ui.get_home_greeting().as_str(),
            config::format_welcome_greeting(home_hour(), Some(&ui.get_cfg_os_user()))
        );

        cancel_settings(&ui, &saved, None, &mut String::new());
        assert_eq!(ui.get_cfg_display_name(), "Ada");
        assert!(ui.get_home_greeting().ends_with(", Ada"));
    }

    #[test]
    fn glass_preview_and_cancel_reuse_the_grain_texture() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        let saved = AppConfig::default();
        let mut wallpaper = String::new();
        let disabled = AppConfig {
            frosted_grain: 0.0,
            ..saved.clone()
        };
        apply_theme(&ui, &disabled, None, &mut wallpaper);
        assert_eq!(ui.global::<Theme>().get_grain_image().size().width, 0);
        ensure_frosted_grain_image(&ui);
        let pixels = ui.global::<Theme>().get_grain_image().to_rgba8().unwrap();
        assert_eq!((pixels.width(), pixels.height()), (128, 128));
        let startup_ui = AppWindow::new().unwrap();
        apply_theme(&startup_ui, &saved, None, &mut String::new());
        assert_eq!(
            startup_ui.global::<Theme>().get_grain_image().size().width,
            128
        );
        apply_theme(&ui, &saved, None, &mut wallpaper);
        sync_settings_to_ui(&ui, &saved);

        for (opacity, alpha) in [(0.0, 0.0), (1.0, 0.25), (0.35, 0.001), (0.6, 0.12)] {
            ui.set_show_settings_modal(true);
            ui.set_cfg_opacity(opacity);
            ui.set_cfg_frosted_grain(alpha);
            let theme = ui.global::<Theme>();
            theme.set_opacity(opacity);
            theme.set_grain_alpha(alpha);
            assert_eq!(
                theme.get_grain_image().to_rgba8().unwrap().as_slice().as_ptr(),
                pixels.as_slice().as_ptr()
            );

            cancel_settings(&ui, &saved, None, &mut wallpaper);

            assert!(!ui.get_show_settings_modal());
            assert_eq!(theme.get_opacity(), saved.opacity);
            assert_eq!(theme.get_grain_alpha(), saved.frosted_grain);
            assert_eq!(ui.get_cfg_opacity(), saved.opacity);
            assert_eq!(ui.get_cfg_frosted_grain(), saved.frosted_grain);
            assert_eq!(
                theme.get_grain_image().to_rgba8().unwrap().as_slice().as_ptr(),
                pixels.as_slice().as_ptr()
            );
        }
    }

    #[test]
    fn volume_debounce_restarts_after_firing_and_stays_idle_when_stopped() {
        let clock = init_test_platform();
        let timer = Timer::default();
        let writes = Rc::new(Cell::new(0));
        let count = writes.clone();
        timer.start(TimerMode::SingleShot, Duration::from_millis(350), move || {
            count.set(count.get() + 1);
        });
        timer.stop();
        clock.set(Duration::from_secs(1));
        slint::platform::update_timers_and_animations();
        assert_eq!(writes.get(), 0);

        timer.restart();
        clock.set(Duration::from_millis(1200));
        slint::platform::update_timers_and_animations();
        timer.restart();
        clock.set(Duration::from_millis(1549));
        slint::platform::update_timers_and_animations();
        assert_eq!(writes.get(), 0);
        clock.set(Duration::from_millis(1550));
        slint::platform::update_timers_and_animations();
        assert_eq!(writes.get(), 1);
        assert!(!timer.running());

        timer.restart();
        clock.set(Duration::from_millis(1900));
        slint::platform::update_timers_and_animations();
        assert_eq!(writes.get(), 2);
        assert!(!timer.running());
        clock.set(Duration::from_secs(60));
        slint::platform::update_timers_and_animations();
        assert_eq!(writes.get(), 2);
    }

    #[test]
    fn unknown_duration_still_shows_elapsed_time() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        update_playback_position(&ui, 125.75);
        assert_eq!(ui.get_duration_sec(), 0.0);
        assert_eq!(ui.get_position_sec(), 125.75);
        assert_eq!(ui.get_position_str(), "2:05");
    }

    #[test]
    fn paused_jam_join_seeks_engine_and_preserves_pause() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        let mut audio = AudioEngine::new(|| {}).unwrap();
        audio.current_url = "https://example.test/stream".into();
        audio.autoplay_on_load = true;
        sync_paused_guest(&mut audio, &ui, 42.5);
        assert_eq!(audio.drain_events(), [AudioUpdate::Position(42.5)]);
        assert_eq!(ui.get_position_str(), "0:42");
        assert!(!audio.resolve_file_loaded_autoplay());
        assert!(audio.paused);
    }

    #[test]
    fn seeking_before_first_lyric_clears_highlight_and_scroll() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        let lines = lyrics::parse_lrc("[00:05]a\n[00:06]b\n[00:07]c\n[00:08]d\n[00:09]e");
        sync_lyrics_position(&ui, &lines, 9.0);
        assert_eq!(ui.get_lyrics_active_index(), 4);
        assert!(ui.get_lyrics_scroll_y() < 0.0);
        sync_lyrics_position(&ui, &lines, 4.0);
        assert_eq!(ui.get_lyrics_active_index(), -1);
        assert_eq!(ui.get_lyrics_scroll_y(), 0.0);
    }

    #[test]
    fn escape_closes_picker_before_parent_artist_view() {
        use slint::platform::{Key, WindowEvent};
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        ui.show().unwrap();
        ui.set_show_artist_view(true);
        ui.set_show_playlist_picker(true);
        let weak = ui.as_weak();
        ui.on_close_playlist_picker(move || weak.unwrap().set_show_playlist_picker(false));
        let weak = ui.as_weak();
        ui.on_close_artist_view(move || weak.unwrap().set_show_artist_view(false));
        let escape = || {
            ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
            ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Escape.into() });
        };
        escape();
        assert!(!ui.get_show_playlist_picker());
        assert!(ui.get_show_artist_view());
        escape();
        assert!(!ui.get_show_artist_view());
    }

    #[test]
    fn favorites_match_ids_and_urls_across_sorted_and_duplicate_rows() {
        let track = Track { id: "id".into(), url: "url".into(), ..Default::default() };
        let row = |id: &str, url: &str| TrackItem {
            id: id.into(), url: url.into(), title: "Same title".into(), ..Default::default()
        };
        let rows = Rc::new(VecModel::from(vec![
            row("", "url"), row("different", "other"), row("id", ""), row("id", "url"),
        ]));
        let card = PlaylistCardItem { tracks: ModelRc::from(rows.clone()), ..Default::default() };
        sync_favorite_rows(&card.tracks, &track, true);
        assert_eq!(rows.iter().map(|row| row.is_favorite).collect::<Vec<_>>(), [true, false, true, true]);
        sync_favorite_rows(rows.as_ref(), &track, false);
        assert!(card.tracks.iter().all(|row| !row.is_favorite));
    }

    #[test]
    fn playback_ticks_cannot_overwrite_a_seek_preview() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        ui.set_duration_sec(240.0);
        update_playback_position(&ui, 12.5);
        assert_eq!(ui.get_position_str(), "0:12");

        ui.set_seek_dragging(true);
        // The slider's two-way value binding is updated before the preview callback.
        ui.set_position_sec(125.75);
        preview_seek(&ui, 125.75);
        assert_eq!(ui.get_position_sec(), 125.75);
        assert_eq!(ui.get_position_str(), "2:05");
        update_playback_position(&ui, 13.0);
        assert_eq!(ui.get_position_sec(), 125.75);
        assert_eq!(ui.get_position_str(), "2:05");

        preview_seek(&ui, -1.0);
        assert_eq!(ui.get_position_sec(), 0.0);
        assert_eq!(ui.get_position_str(), "0:00");
        preview_seek(&ui, 300.0);
        assert_eq!(ui.get_position_sec(), 240.0);
        assert_eq!(ui.get_position_str(), "4:00");

        ui.set_seek_dragging(false);
        update_playback_position(&ui, 14.0);
        assert_eq!(ui.get_position_sec(), 14.0);
        assert_eq!(ui.get_position_str(), "0:14");
    }

    mod slider_harness {
        slint::slint! {
            #[edition = "1.19"]
            import { FluidSlider } from "ui/fluid-slider.slint";
            export component SliderHarness inherits Window {
                width: 200px;
                height: 40px;
                in-out property <float> value: 0;
                in-out property <float> maximum: 100;
                in-out property <bool> center-out: false;
                out property <bool> dragging: slider.dragging;
                callback moved(float);
                callback released(float);
                callback cancelled();
                slider := FluidSlider {
                    x: 0px;
                    y: 9px;
                    width: 200px;
                    value <=> root.value;
                    maximum: root.maximum;
                    center-out: root.center-out;
                    moved(v) => { root.moved(v); }
                    released(v) => { root.released(v); }
                    cancelled => { root.cancelled(); }
                }
            }
        }
    }

    #[test]
    fn fluid_slider_tracks_moves_clamps_and_releases_once() {
        use slint::platform::{PointerEventButton, WindowEvent};

        let clock = init_test_platform();
        let ui = slider_harness::SliderHarness::new().unwrap();
        ui.show().unwrap();
        let releases = Rc::new(Cell::new(0));
        let moves = Rc::new(Cell::new(0));
        let cancellations = Rc::new(Cell::new(0));
        let count = releases.clone();
        ui.on_released(move |_| count.set(count.get() + 1));
        let count = moves.clone();
        ui.on_moved(move |_| count.set(count.get() + 1));
        let count = cancellations.clone();
        ui.on_cancelled(move || count.set(count.get() + 1));

        let press = |x| {
            ui.window().dispatch_event(WindowEvent::PointerPressed {
            position: slint::LogicalPosition::new(x, 20.0),
            button: PointerEventButton::Left,
        })
        };
        let move_to = |x| {
            ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(x, 20.0),
        })
        };
        let release = |x| {
            ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(x, 20.0),
            button: PointerEventButton::Left,
        })
        };

        press(6.0);
        assert!(ui.get_dragging());
        assert_eq!(ui.get_value(), 0.0);
        move_to(100.0); // A move event has no left-button field.
        assert_eq!(ui.get_value(), 50.0);
        move_to(250.0);
        assert_eq!(ui.get_value(), 100.0);
        assert_eq!(releases.get(), 0);
        release(-20.0);
        assert_eq!(ui.get_value(), 0.0);
        assert!(!ui.get_dragging());
        assert_eq!(releases.get(), 1);
        assert_eq!(moves.get(), 4);
        move_to(100.0);
        assert_eq!(moves.get(), 4);

        press(100.0);
        ui.window().dispatch_event(WindowEvent::PointerExited);
        assert!(!ui.get_dragging());
        assert_eq!(cancellations.get(), 1);
        assert_eq!(releases.get(), 1);
        release(100.0);
        assert_eq!(releases.get(), 1);

        ui.set_maximum(0.0);
        ui.set_value(17.0);
        press(100.0);
        assert!(!ui.get_dragging());
        release(100.0);
        assert_eq!(ui.get_value(), 17.0);
        assert_eq!(releases.get(), 1);
        clock.set(Duration::from_millis(80));
        slint::platform::update_timers_and_animations();
        assert!(!ui.window().has_active_animations());
    }

    #[test]
    fn playlist_import_reset_clears_worker_and_modal_state() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        let worker_cancel = Arc::new(AtomicBool::new(false));
        let mut active_cancel = Some(worker_cancel.clone());
        ui.set_spotify_porting(true);
        ui.set_spotify_port_progress("Porting...".into());
        ui.set_share_text("https://spotify.link/previous".into());
        ui.set_share_status("Previous error".into());
        ui.set_share_is_import(false);
        ui.set_show_share_modal(true);
        ui.set_show_spotify_done_modal(true);
        ui.set_spotify_done_summary("Previous import".into());
        ui.set_spotify_done_note("Previous note".into());
        ui.set_spotify_failed_tracks(Rc::new(VecModel::from(vec!["Failed song".into()])).into());

        reset_playlist_import(&ui, &mut active_cancel);

        assert!(active_cancel.is_none());
        assert!(worker_cancel.load(Ordering::SeqCst));
        assert!(!ui.get_spotify_porting());
        assert!(ui.get_spotify_port_progress().is_empty());
        assert!(ui.get_share_text().is_empty());
        assert!(ui.get_share_status().is_empty());
        assert!(ui.get_share_is_import());
        assert!(!ui.get_show_share_modal());
        assert!(!ui.get_show_spotify_done_modal());
        assert!(ui.get_spotify_done_summary().is_empty());
        assert!(ui.get_spotify_done_note().is_empty());
        assert_eq!(ui.get_spotify_failed_tracks().row_count(), 0);
    }

    #[test]
    fn recognizes_local_track_sources_case_insensitively() {
        assert!(is_local_track_source("Local"));
        assert!(is_local_track_source("tiktok"));
        assert!(!is_local_track_source("YouTube"));
    }

    #[test]
    fn late_local_scans_cannot_overwrite_a_newer_generation() {
        let old = Arc::new(());
        let current = Arc::new(());
        let mut active = Some(current.clone());
        assert!(!finish_local_scan(&mut active, &old));
        assert!(finish_local_scan(&mut active, &current));
        assert!(!finish_local_scan(&mut active, &old));
    }

    #[test]
    fn rewrite_track_path_updates_playing_track_for_repeat_one() {
        let old_path = "/tmp/music/old_song.mp3";
        let new_path = "/tmp/music/New Song.mp3";
        let mut queue = vec![Track {
            id: old_path.into(),
            title: "old_song".into(),
            artist: "Local".into(),
            url: old_path.into(),
            art_url: String::new(),
            duration: 120,
            source: "local".into(),
            ..Default::default()
        }];

        let mut up_next = UpNextQueue::new();
        up_next.push_back(queue[0].clone());
        up_next.push_back(Track { url: "other.mp3".into(), ..Default::default() });
        up_next.push_back(queue[0].clone());
        for track in queue.iter_mut().chain(up_next.tracks_mut()) {
            rewrite_track_path(track, old_path, new_path, "New Song");
        }
        assert_eq!(up_next.tracks()[0].url, new_path);
        up_next.remove_local_path(new_path);
        assert_eq!(up_next.len(), 1);
        assert_eq!(up_next.tracks()[0].url, "other.mp3");
        let repeat_idx = RepeatMode::One
            .next_index_on_finish(Some(0), queue.len())
            .expect("RepeatMode::One should replay current index");
        assert_eq!(queue[repeat_idx].id, new_path);
        assert_eq!(queue[repeat_idx].url, new_path);
        assert_eq!(queue[repeat_idx].title, "New Song");
    }

    #[test]
    fn search_and_track_rows_follow_rtl_direction() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();

        for (query, expected) in [
            ("עומר אדם 2025", true),
            ("Daft Punk", false),
            ("", false),
        ] {
            ui.set_search_is_rtl(search::is_rtl_text(query));
            assert_eq!(ui.get_search_is_rtl(), expected);
        }

        let track = |title: &str, artist: &str| Track {
            title: title.to_string(),
            artist: artist.to_string(),
            ..Track::default()
        };
        let art_cache = HashMap::new();
        assert!(track_to_item(&track("🔥 עומר אדם", "Omer Adam"), false, &art_cache).is_rtl);
        assert!(!track_to_item(&track("Daft Punk", "דאפט פאנק"), false, &art_cache).is_rtl);
    }

    #[test]
    fn merge_suggestions_dedupes_and_caps_at_six() {
        let local = vec![
            "Daft Punk".to_string(),
            "daft punk alive".to_string(),
            "Daft Punk".to_string(),
            "Daft Punk One More Time".to_string(),
        ];
        let remote = vec![
            "daft punk alive".to_string(),
            "Daft Punk Harder Better".to_string(),
            "Daft Punk Get Lucky".to_string(),
            "Daft Punk Around the World".to_string(),
            "Daft Punk Instant Crush".to_string(),
        ];
        let merged = merge_suggestions(local, remote, 6);
        assert_eq!(merged.len(), 6);
        assert_eq!(merged[0], "Daft Punk");
        assert_eq!(merged[1], "daft punk alive");
        assert_eq!(merged[2], "Daft Punk One More Time");
        assert_eq!(merged[3], "Daft Punk Harder Better");
        assert_eq!(merged[4], "Daft Punk Get Lucky");
        assert_eq!(merged[5], "Daft Punk Around the World");
    }

    #[test]
    fn artist_view_and_suggestions_default_hidden() {
        init_test_platform();
        let ui = AppWindow::new().unwrap();
        assert!(!ui.get_show_artist_view());
        assert!(!ui.get_show_search_suggestions());
        assert!(!ui.get_current_artist_clickable());
        ui.set_show_artist_view(true);
        ui.set_artist_view_name("עומר אדם".into());
        ui.set_artist_view_is_rtl(search::is_rtl_text("עומר אדם"));
        assert!(ui.get_artist_view_is_rtl());
    }

    #[test]
    fn fluid_slider_center_out_and_rtl_title_keep_ltr_mapping() {
        use slint::platform::{PointerEventButton, WindowEvent};

        let _clock = init_test_platform();
        let ui = AppWindow::new().unwrap();
        ui.global::<Theme>().set_slider_center_out(true);
        ui.set_current_title("עומר אדם - תל אביב".into());
        ui.set_current_is_rtl(true);
        assert!(ui.get_current_is_rtl());

        let harness = slider_harness::SliderHarness::new().unwrap();
        harness.set_center_out(true);
        harness.show().unwrap();
        let press = |x| {
            harness.window().dispatch_event(WindowEvent::PointerPressed {
            position: slint::LogicalPosition::new(x, 20.0),
            button: PointerEventButton::Left,
        })
        };
        let release = |x| {
            harness.window().dispatch_event(WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(x, 20.0),
            button: PointerEventButton::Left,
        })
        };
        harness.set_maximum(200.0);
        press(6.0);
        release(6.0);
        assert_eq!(harness.get_value(), 0.0);
        press(100.0);
        release(100.0);
        assert_eq!(harness.get_value(), 100.0);
        press(194.0);
        release(194.0);
        assert_eq!(harness.get_value(), 200.0);
    }

    #[test]
    fn playlist_create_add_and_expand_matches_count_without_stale_filter() {
        assert!(should_clear_query_on_source_switch(
            SourceMode::YouTube,
            SourceMode::Playlists
        ));
        assert!(should_clear_query_on_source_switch(
            SourceMode::SoundCloud,
            SourceMode::Playlists
        ));
        assert!(!should_clear_query_on_source_switch(
            SourceMode::Playlists,
            SourceMode::Playlists
        ));

        init_test_platform();
        let dir = std::env::temp_dir().join(format!(
            "flyplayer_pl_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let mut storage = Storage::new_in_dir(dir.clone());
        let pidx = storage.create_playlist("Road Trip").unwrap();
        let t1 = Track {
            id: "yt_1".into(),
            title: "Sunrise".into(),
            artist: "Artist A".into(),
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            source: "YouTube".into(),
            duration: 180,
            ..Default::default()
        };
        let t2 = Track {
            id: "yt_2".into(),
            title: "Night Drive".into(),
            artist: "Artist B".into(),
            url: "https://www.youtube.com/watch?v=9bZkp7q19f0".into(),
            source: "YouTube".into(),
            duration: 210,
            ..Default::default()
        };
        assert_eq!(
            storage.add_track_to_playlist_checked(pidx, &t1).unwrap(),
            AddTrackStatus::Added
        );
        assert_eq!(
            storage.add_track_to_playlist_checked(pidx, &t2).unwrap(),
            AddTrackStatus::Added
        );

        let pl = &storage.playlists()[pidx];
        // A stale search query from YouTube would have hidden both tracks.
        let filtered_stale = filtered_playlist_tracks(pl, "unrelated lofi query", PlaylistSortMode::Added);
        assert!(filtered_stale.is_empty());

        // With cleared query on entering Playlists, card count and visible tracks match 1:1.
        let filtered = filtered_playlist_tracks(pl, "", PlaylistSortMode::Added);
        assert_eq!(filtered.len(), pl.tracks.len());
        let mut art_cache = HashMap::new();
        let art = ArtManager::new(Arc::new(|_| {}));
        let card = build_playlist_card_item(
            pl,
            &filtered,
            true,
            PlaylistSortMode::Added,
            true,
            &storage,
            &mut art_cache,
            &art,
        );
        assert_eq!(card.count, 2);
        assert!(card.expanded);
        assert_eq!(card.tracks.row_count(), 2);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn track_dedupe_key_prefers_id_then_url() {
        let with_id = Track {
            id: "abc".into(),
            url: "https://example.com/1".into(),
            ..Default::default()
        };
        let no_id = Track {
            id: String::new(),
            url: "https://example.com/2".into(),
            ..Default::default()
        };
        assert_eq!(track_dedupe_key(&with_id), "abc");
        assert_eq!(track_dedupe_key(&no_id), "https://example.com/2");
    }
}
